//! Compare the Node-owned projection in two independently migrated databases.
//! Both reads take a repeatable snapshot. Run with writers drained for a
//! cutover comparison. Only counts and digests leave the database sessions.
mod stage;

use super::{Owners, owners, roles, rows};
use crate::apps::identity::models::AuthorizationBundle;
use crate::database::{
	classification::node::{self, Ownership},
	native::Pool,
};
use crate::{Error, Result};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::nodes::NodeName;
use reinhardt::commands::{
	CapabilityCommand, CapabilityContext, CapabilityRequirement, CommandError, CommandResult,
};
use reinhardt::db::{
	backends::{QueryValue, TransactionExecutor},
	orm::execution::convert_values,
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};
use sha2::{Digest, Sha256};

fn selection(table: &'static str, owners: &Owners<'_>) -> Result<Option<SimpleExpr>> {
	if table == "nodes" {
		return Ok(Some(
			Expr::col("tenant")
				.eq(owners.tenant)
				.and(Expr::col("name").eq(owners.node)),
		));
	}
	// Catalog Approvals, even when addressed to a Node, live at Tenant home.
	if matches!(table, "authorization_catalog" | "catalog_approval_requests")
		|| matches!(
			node::ownership(table)?,
			Ownership::Shared | Ownership::Audit | Ownership::Recovery
		) {
		return Ok(None);
	}
	Ok(Some(owners.predicate(table)?))
}

#[derive(PartialEq, Eq, serde::Serialize)]
struct Summary {
	rows: u64,
	sha256: String,
}

async fn digest(
	tx: &mut dyn TransactionExecutor,
	table: &'static str,
	predicate: SimpleExpr,
) -> Result<Summary> {
	// The table identifier comes from the installed build's table inventory.
	let hash = Expr::cust(format!(
		"sha256(convert_to(to_jsonb(\"{table}\")::text, 'UTF8'))"
	));
	let (sql, values) = Query::select()
		.expr_as(hash, Alias::new("digest"))
		.from(Alias::new(table))
		.and_where(predicate)
		.order_by(Alias::new("digest"), Order::Asc)
		.build(PostgresQueryBuilder);
	// Reinhardt has no server-side cursor API. Fetch fixed-size digests in
	// batches so the client never materializes a table or its payloads.
	tx.execute(
		&format!("DECLARE cell_rows NO SCROLL CURSOR FOR {sql}"),
		convert_values(values),
	)
	.await?;
	let mut combined = Sha256::new();
	let mut rows = 0;
	loop {
		let page = tx
			.fetch_all("FETCH FORWARD 512 FROM cell_rows", vec![])
			.await?;
		if page.is_empty() {
			break;
		}
		rows += page.len() as u64;
		for row in page {
			let Some(QueryValue::Bytes(hash)) = row.data.get("digest") else {
				return Err(Error::Invalid("missing PostgreSQL row digest".into()));
			};
			combined.update(hash);
		}
	}
	tx.execute("CLOSE cell_rows", vec![]).await?;
	Ok(Summary {
		rows,
		sha256: format!("{:x}", combined.finalize()),
	})
}

pub(crate) enum Command {
	Check,
	Stage,
}
#[async_trait::async_trait]
impl CapabilityCommand for Command {
	fn cli(&self) -> clap::Command {
		let cmd = match self {
			Self::Check => clap::Command::new("check-node-copy")
				.about("Compare a drained Node's owned rows across two Cells"),
			Self::Stage => clap::Command::new("stage-node-copy")
				.about("Stage and verify a Node; retain its original placement")
				.arg(
					clap::Arg::new("writers-fenced")
						.long("writers-fenced")
						.action(clap::ArgAction::SetTrue)
						.help("All source and destination writers have been stopped"),
				),
		};
		cmd.args(
			["tenant", "node", "source", "target"]
				.map(|name| clap::Arg::new(name).long(name).required(true)),
		)
	}
	fn requirements(&self, _: &clap::ArgMatches) -> Vec<CapabilityRequirement> {
		Vec::new()
	}
	async fn execute(&self, args: &clap::ArgMatches, _: &CapabilityContext) -> CommandResult<()> {
		check(args, matches!(self, Self::Stage))
			.await
			.map_err(|error| CommandError::ExecutionError(error.to_string()))
	}
}

async fn check(args: &clap::ArgMatches, stage: bool) -> Result<()> {
	let arg = |name| {
		args.get_one::<String>(name)
			.expect("required argument")
			.as_str()
	};
	if stage && !args.get_flag("writers-fenced") {
		return Err(Error::Invalid(
			"stage-node-copy requires --writers-fenced".into(),
		));
	}
	let tenant = arg("tenant");
	let node = NodeName::parse(arg("node"))?;
	let settings = crate::config::startup::load_settings()?;
	let config = crate::config::Config::from_settings(&settings)?;
	let endpoint =
		|name: &str| crate::database::cells::endpoint(&settings, &config.database_url, name);
	let source = endpoint(arg("source"))?;
	let target = endpoint(arg("target"))?;
	if source == target {
		return Err(Error::Invalid(
			"source and target must be different Cells".into(),
		));
	}
	crate::bootstrap::require_migrated(&settings).await?;
	let open = async |url: &str| -> Result<Pool> {
		let db = crate::database::runtime::connect_maintenance(url, 1).await?;
		Ok(Pool::from(db.into_postgres().ok_or(Error::Forbidden)?))
	};
	let scope = TenancyScope::tenant(tenant)?;
	let source = open(&source).await?;
	let target = open(&target).await?;
	let mut left = source.begin_serializable(&scope).await?;
	let mut right = target.begin_serializable(&scope).await?;
	// Host names, login roles and URL spellings do not identify a physical database.
	// Two concurrent sessions in one database cannot both own this lock.
	let probe = uuid::Uuid::new_v4().as_u64_pair().1 as i64;
	for tx in [&mut left, &mut right] {
		let acquired = tx
			.fetch_one(
				"SELECT pg_try_advisory_xact_lock($1) AS acquired",
				vec![QueryValue::Int(probe)],
			)
			.await?
			.get::<bool>("acquired")
			.map_err(reinhardt::core::exception::Error::from)?;
		if !acquired {
			return Err(Error::Invalid(
				"source and target must be independent databases".into(),
			));
		}
		rows::coverage(&mut **tx).await?;
		tx.execute("SET LOCAL TIME ZONE 'UTC'", vec![]).await?;
		tx.execute("SET LOCAL DateStyle = 'ISO, YMD'", vec![])
			.await?;
		tx.execute("SET LOCAL bytea_output = 'hex'", vec![]).await?;
	}
	let snapshot = AuthorizationBundle::lock_snapshot(&mut *left, tenant, false).await?;
	let mut owner = owners(tenant, node.as_str(), &snapshot);
	roles::resolve(&mut *left, &config.deployment, &mut owner).await?;
	if stage {
		let root = selection("nodes", &owner)?.expect("Node root selector");
		if digest(&mut *left, "nodes", root.clone()).await?.rows != 1 {
			return Err(Error::NotFound("source Node".into()));
		}
		if digest(&mut *right, "nodes", root).await?.rows == 0 {
			stage::transfer(&mut *left, &mut *right, &owner).await?;
		}
	}
	let mut target_owner = owners(tenant, node.as_str(), &snapshot);
	roles::resolve(&mut *right, &config.deployment, &mut target_owner).await?;
	let mut equal = true;
	for table in crate::bootstrap::build::current().tables() {
		let Some(predicate) = selection(table.name, &owner)? else {
			continue;
		};
		let target_predicate = selection(table.name, &target_owner)?.expect("same table selection");
		let src = digest(&mut *left, table.name, predicate).await?;
		let dst = digest(&mut *right, table.name, target_predicate).await?;
		if table.name == "nodes" && src.rows != 1 {
			return Err(Error::NotFound("source Node".into()));
		}
		equal &= src == dst;
		println!(
			"{}",
			serde_json::json!({"table":table.name,"source":src,"target":dst})
		);
	}
	if !equal {
		return Err(Error::Conflict("Node copy differs".into()));
	}
	left.commit().await?;
	right.commit().await?;
	Ok(())
}
