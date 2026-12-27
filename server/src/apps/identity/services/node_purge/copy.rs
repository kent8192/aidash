//! Compare the Node-owned projection in two independently migrated databases.
//! Both reads take a repeatable snapshot. Run with writers drained for a
//! cutover comparison. Only counts and digests leave the database sessions.
mod fence;
mod page;
pub(crate) mod shared;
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
use reinhardt::db::{backends::TransactionExecutor, orm::execution::convert_values};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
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
	let mut pages = page::Pages::new(tx, table, predicate).await?;
	let mut combined = Sha256::new();
	let mut rows = 0;
	loop {
		let page = pages.next(tx).await?;
		if page.is_empty() {
			break;
		}
		rows += page.len() as u64;
		for payload in page {
			combined.update(Sha256::digest(payload.as_bytes()));
		}
	}
	Ok(Summary {
		rows,
		sha256: format!("{:x}", combined.finalize()),
	})
}

pub(crate) enum Command {
	Check,
	Stage,
	Move,
}
#[async_trait::async_trait]
impl CapabilityCommand for Command {
	fn cli(&self) -> clap::Command {
		let cmd = match self {
			Self::Check => clap::Command::new("check-node-copy")
				.about("Compare a drained Node's owned rows across two Cells"),
			Self::Move => clap::Command::new("move-node")
				.about("Fence a drained Node, copy, verify and switch its placement")
				.arg(
					clap::Arg::new("writers-fenced")
						.long("writers-fenced")
						.action(clap::ArgAction::SetTrue)
						.help("Outside-effect senders and in-flight workers are drained"),
				),
			Self::Stage => clap::Command::new("stage-node-copy")
				.about("Stage and verify a Node; retain its original placement")
				.arg(
					clap::Arg::new("writers-fenced")
						.long("writers-fenced")
						.action(clap::ArgAction::SetTrue)
						.help("All source and destination writers have been stopped"),
				),
		};
		cmd.arg(
			clap::Arg::new("generation")
				.long("generation")
				.help("Expected source generation in the Cell Directory, starting at zero")
				.default_value("0")
				.value_parser(clap::value_parser!(i64).range(0..i64::MAX)),
		)
		.args(
			["tenant", "node", "source", "target"]
				.map(|name| clap::Arg::new(name).long(name).required(true)),
		)
	}
	fn requirements(&self, _: &clap::ArgMatches) -> Vec<CapabilityRequirement> {
		Vec::new()
	}
	async fn execute(&self, args: &clap::ArgMatches, _: &CapabilityContext) -> CommandResult<()> {
		crate::database::run_owner(crate::database::run_root(async |outside| {
			execute_command(outside, args, self)
				.await
				.map_err(|error| CommandError::ExecutionError(error.to_string()))
		}))
		.await
	}
}

pub(crate) struct MoveRequest<'a> {
	pub tenant: &'a str,
	pub node: &'a NodeName,
	pub source: &'a str,
	pub target: &'a str,
	pub generation: i64,
	pub deployment: &'a aidash_domain::nodes::DeploymentId,
	pub directory_url: &'a str,
}

#[cfg(test)]
pub(crate) async fn move_node_with_barrier<E, B>(
	request: MoveRequest<'_>,
	endpoint: E,
	before_refresh: B,
) -> Result<()>
where
	E: Fn(&str) -> Result<String>,
	B: AsyncFnOnce() -> Result<()>,
{
	crate::database::run_owner(crate::database::run_root(async |outside| {
		check(outside, request, &Command::Move, endpoint, before_refresh).await
	}))
	.await
}

async fn execute_command(
	outside: &mut aidash_application::OutsideTx,
	args: &clap::ArgMatches,
	command: &Command,
) -> Result<()> {
	let stage = !matches!(command, Command::Check);
	let arg = |name| {
		args.get_one::<String>(name)
			.expect("required argument")
			.as_str()
	};
	if stage && !args.get_flag("writers-fenced") {
		return Err(Error::Invalid(
			"staging or moving requires --writers-fenced".into(),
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
	check(
		outside,
		MoveRequest {
			tenant,
			node: &node,
			source: arg("source"),
			target: arg("target"),
			generation: *args
				.get_one::<i64>("generation")
				.expect("generation has a default"),
			deployment: &config.deployment,
			directory_url: &config.database_url,
		},
		command,
		endpoint,
		async || Ok(()),
	)
	.await
}

async fn check<E, B>(
	outside: &mut aidash_application::OutsideTx,
	request: MoveRequest<'_>,
	command: &Command,
	endpoint: E,
	before_refresh: B,
) -> Result<()>
where
	E: Fn(&str) -> Result<String>,
	B: AsyncFnOnce() -> Result<()>,
{
	let stage = !matches!(command, Command::Check);
	let moving = matches!(command, Command::Move);
	let tenant = request.tenant;
	let node = request.node;
	let source_url = endpoint(request.source)?;
	let target_url = endpoint(request.target)?;
	if source_url == target_url {
		return Err(Error::Invalid(
			"source and target must be different Cells".into(),
		));
	}
	let open = async |url: &str| -> Result<Pool> {
		let db = crate::database::runtime::connect_maintenance(url, 1).await?;
		Ok(Pool::from(db.into_postgres().ok_or_else(|| {
			Error::Internal("the command's database connection is not PostgreSQL".into())
		})?))
	};
	let scope = TenancyScope::tenant(tenant)?;
	let source = open(&source_url).await?;
	let target = open(&target_url).await?;
	let mut left = source.serializable_in_cell(&scope).await?;
	let mut right = target.serializable_in_cell(&scope).await?;
	// Host names, login roles and URL spellings do not identify a physical database.
	// Two concurrent sessions in one database cannot both own this lock.
	let probe = (uuid::Uuid::new_v4().as_u64_pair().1 as i64).min(i64::MAX - 1);
	let target_probe = probe + 1;
	for tx in [&mut left, &mut right] {
		let acquired = crate::database::lock_order::try_advisory_xact(
			&mut **tx,
			crate::database::lock_order::LockResource::AdvisoryNodeCopy,
			crate::database::lock_order::LockKey::Int(probe),
			vec![Expr::value(probe).into()],
		)
		.await?;
		if !acquired {
			return Err(Error::Invalid(
				"source and target must be independent databases".into(),
			));
		}
		rows::coverage(&mut **tx).await?;
		canonical(&mut **tx).await?;
	}
	let owns_target_probe = crate::database::lock_order::try_advisory_xact(
		&mut *right,
		crate::database::lock_order::LockResource::AdvisoryNodeCopy,
		crate::database::lock_order::LockKey::Int(target_probe),
		vec![Expr::value(target_probe).into()],
	)
	.await?;
	if !owns_target_probe {
		return Err(Error::Conflict(
			"concurrent Node copy probe collided on target".into(),
		));
	}
	let movement = fence::Move {
		tenant,
		node: node.as_str(),
		source: request.source,
		target: request.target,
		generation: request.generation,
	};
	let mut directory = None;
	let mut at_home = false;
	let mut switched = false;
	let mut target_is_directory = false;
	if stage {
		let db = open(request.directory_url).await?;
		let mut claim = db.begin_in_cell(&scope).await?;
		target_is_directory = !crate::database::lock_order::try_advisory_xact(
			&mut *claim,
			crate::database::lock_order::LockResource::AdvisoryNodeCopy,
			crate::database::lock_order::LockKey::Int(target_probe),
			vec![Expr::value(target_probe).into()],
		)
		.await?;
		// Lock Tenants (160) before NodeNames (170) to match ADR 0256.
		// When moving to the Directory database itself, take NoKeyUpdate up
		// front so cutover can mirror replicated Tenant settings inside this
		// held transaction without waiting on itself or upgrading its lock.
		let row = crate::database::lock_order::query_one(
			&mut *claim,
			crate::database::lock_order::LockResource::Tenants,
			vec![crate::database::lock_order::LockKey::Text(
				tenant.to_owned(),
			)],
			if moving && target_is_directory {
				crate::database::lock_order::LockMode::NoKeyUpdate
			} else {
				crate::database::lock_order::LockMode::Share
			},
			None,
			Query::select()
				.column(Alias::new("home_cell"))
				.from(Alias::new("tenants"))
				.and_where(Expr::col("name").eq(tenant))
				.to_owned(),
		)
		.await?;
		let name: String = row.try_get("home_cell")?;
		switched = movement.placement(&mut *claim).await?;
		if switched && !moving {
			return Err(Error::Conflict("destination already in use".into()));
		}
		at_home = name == movement.target;
		let home = if moving && !at_home {
			let home = open(&endpoint(&name)?).await?;
			shared::subscribe(&home, tenant).await?;
			Some(home)
		} else {
			None
		};
		directory = Some((claim, home));
	}
	let phase = if stage {
		// A previous source may be replaced only under this generation's
		// Directory claim. Once switched, require this move's exact receipt.
		movement
			.phase(&mut *right, (!switched).then_some("retired"))
			.await?
	} else {
		None
	};
	if switched && phase.as_deref() == Some("active") {
		// A completed move can already have new destination writes.
		left.commit().await?;
		right.commit().await?;
		let (claim, home) = directory.expect("a switched move owns its claim");
		claim.commit().await?;
		if let Some(home) = home {
			shared::refresh(
				outside,
				&home,
				&target,
				tenant,
				node.as_str(),
				shared::TenantRow::Local,
			)
			.await?;
		}
		return Ok(());
	}
	if switched && phase.as_deref() != Some("ready") {
		return Err(Error::Conflict("no verified destination receipt".into()));
	}
	if stage
		&& !matches!(
			phase.as_deref(),
			None | Some("staged" | "ready" | "retired")
		) {
		return Err(Error::Conflict("destination already in use".into()));
	}
	if stage {
		let root = Expr::col("tenant")
			.eq(tenant)
			.and(Expr::col("name").eq(node.as_str()));
		if digest(&mut *left, "nodes", root.clone()).await?.rows != 1 {
			return Err(Error::NotFound("source Node".into()));
		}
		if digest(&mut *right, "nodes", root).await?.rows != u64::from(phase.is_some()) {
			return Err(Error::Conflict(
				"destination does not match staging receipt".into(),
			));
		}
	}
	if moving {
		match movement
			.phase(&mut *left, (!switched).then_some("active"))
			.await?
			.as_deref()
		{
			Some("retired") => {}
			None | Some("active") if !switched => {
				let snapshot =
					AuthorizationBundle::lock_snapshot(&mut *left, tenant, false).await?;
				let mut prior = owners(tenant, node.as_str(), &snapshot);
				roles::resolve(&mut *left, request.deployment, &mut prior).await?;
				movement.save(&mut *left, "retired").await?;
				fence::install(&mut *left, &prior).await?;
			}
			_ => return Err(Error::Conflict("source fence mismatch".into())),
		}
		// Trigger DDL waits for prior writers. Start the final snapshot only
		// after it commits, including changes made while staging the copy.
		left.commit().await?;
		left = source.serializable_in_cell(&scope).await?;
		canonical(&mut *left).await?;
	}
	let snapshot = AuthorizationBundle::lock_snapshot(&mut *left, tenant, false).await?;
	let mut owner = owners(tenant, node.as_str(), &snapshot);
	roles::resolve(&mut *left, request.deployment, &mut owner).await?;
	if stage
		&& (matches!(phase.as_deref(), None | Some("retired"))
			|| (moving && phase.as_deref() == Some("staged")))
	{
		let mut prior = owners(tenant, node.as_str(), &snapshot);
		roles::resolve(&mut *right, request.deployment, &mut prior).await?;
		stage::transfer(
			&mut *left,
			&mut *right,
			&owner,
			phase.is_some().then_some(&prior),
		)
		.await?;
	}
	let mut target_owner = owners(tenant, node.as_str(), &snapshot);
	roles::resolve(&mut *right, request.deployment, &mut target_owner).await?;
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
	verify_search(&mut *left, &mut *right, &owner, &target_owner).await?;
	if stage && phase.as_deref() != Some("ready") {
		movement
			.save(&mut *right, if moving { "ready" } else { "staged" })
			.await?;
		fence::install(&mut *right, &target_owner).await?;
	}
	left.commit().await?;
	right.commit().await?;
	if let Some((mut claim, home)) = directory {
		if !moving {
			return claim.commit().await;
		}
		before_refresh().await?;
		if let Some(home) = home {
			let mode = if target_is_directory {
				shared::TenantRow::Deferred
			} else {
				shared::TenantRow::Local
			};
			// The Directory claim stays held: these are other Cells.
			let settings = crate::database::native::in_other_cell(shared::refresh(
				outside,
				&home,
				&target,
				tenant,
				node.as_str(),
				mode,
			))
			.await?;
			if target_is_directory {
				shared::apply_tenant_settings(&mut *claim, tenant, &settings).await?;
			}
		}
		if !switched {
			movement.switch(&mut *claim).await?;
		}
		claim.commit().await?;
		// Recovery after the Directory commit repeats verification, then
		// releases only this move's destination. No two Cells accept writes.
		let mut activate = target.begin_with(outside, &scope).await?;
		if movement.phase(&mut **activate, None).await?.as_deref() != Some("ready") {
			return Err(Error::Conflict("destination fence changed".into()));
		}
		let mut release = Query::update();
		release
			.table(Alias::new("cell_node_copies"))
			.value("phase", "active")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("node").eq(node.as_str()));
		if at_home {
			// The authoritative copy never waits for a heartbeat from itself.
			// Retiring or reusing the receipt clears this non-expiring lease.
			release.value_expr("home_seen_at", Expr::cust("'infinity'::timestamptz"));
		}
		let (sql, values) = release.build(PostgresQueryBuilder);
		activate.execute(&sql, convert_values(values)).await?;
		activate.commit().await?;
	}
	Ok(())
}

async fn canonical(tx: &mut dyn TransactionExecutor) -> Result<()> {
	// Use the scope adapter's transaction-local settings for canonical JSON.
	use crate::database::scope::set_config;
	let (sql, values) = Query::select()
		.expr(set_config("TimeZone", "UTC".into()))
		.expr(set_config("DateStyle", "ISO, YMD".into()))
		.expr(set_config("bytea_output", "hex".into()))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

async fn verify_search(
	source: &mut dyn TransactionExecutor,
	target: &mut dyn TransactionExecutor,
	owner: &Owners<'_>,
	copy: &Owners<'_>,
) -> Result<()> {
	use reinhardt::query::Order;
	let (sql, values) = Query::select()
		.column(Alias::new("body"))
		.from(Alias::new("memory_documents"))
		.and_where(owner.predicate("memory_documents")?)
		.and_where(Expr::cust("length(btrim(body)) > 0"))
		.order_by("id", Order::Asc)
		.limit(1)
		.build(PostgresQueryBuilder);
	let Some(row) = source.fetch_optional(&sql, convert_values(values)).await? else {
		return Ok(());
	};
	let text = row
		.get::<String>("body")
		.map_err(reinhardt::core::exception::Error::from)?;
	let term: String = text
		.split_whitespace()
		.next()
		.unwrap_or(&text)
		.chars()
		.take(32)
		.collect();
	let matches =
		async |tx: &mut dyn TransactionExecutor, owners: &Owners<'_>| -> Result<Summary> {
			let (sql, values) = Query::select()
				.expr(crate::database::scope::set_config(
					"enable_seqscan",
					"off".into(),
				))
				.build(PostgresQueryBuilder);
			tx.execute(&sql, convert_values(values)).await?;
			let pattern =
				crate::apps::knowledge::repositories::memory_lookup::escape_ilike_contains(&term);
			let predicate = owners
				.predicate("memory_documents")?
				.and(Expr::cust_with_values(
					r"body ILIKE ? ESCAPE '\'",
					[Expr::value(pattern)],
				));
			digest(tx, "memory_documents", predicate).await
		};
	let expected = matches(source, owner).await?;
	if expected.rows == 0 || expected != matches(target, copy).await? {
		return Err(Error::Conflict("Node search results differ".into()));
	}
	Ok(())
}
