//! Coalesced App API read auditing and Run Read dependency recording (#1866 d14, d15).
use super::framework;
use crate::{Error, Result, authorization::access::Access};
use aidash_domain::identity::tenant_administration::NODE_READ;
use aidash_domain::nodes::NodeName;
use chrono::Utc;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoValue, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use uuid::Uuid;

/// Records an App API read decision.
///
/// Allowed reads coalesce per `(tenant, policy_revision, viewer, app_version_id, kind, node)`
/// via partial unique indexes in `workspaces/0150_app_aidash_data.rs` (ADR 0116).
/// Denials (`allowed = false`) are never coalesced and insert a row every time.
#[allow(clippy::too_many_arguments)]
pub async fn record_app_read(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	policy_revision: i64,
	viewer: &str,
	app_version_id: Option<Uuid>,
	kind: &str,
	node: &str,
	allowed: bool,
	reason: Option<&str>,
) -> Result<()> {
	let mut query = Query::insert();
	query
		.into_table(Alias::new("app_read_audit"))
		.columns(
			[
				"id",
				"tenant",
				"policy_revision",
				"viewer",
				"app_version_id",
				"kind",
				"node",
				"allowed",
				"reason",
				"created_at",
			]
			.map(Alias::new),
		)
		.values_panic([
			IntoValue::into_value(Uuid::now_v7()),
			IntoValue::into_value(tenant),
			IntoValue::into_value(policy_revision),
			IntoValue::into_value(viewer),
			IntoValue::into_value(app_version_id),
			IntoValue::into_value(kind),
			IntoValue::into_value(node),
			IntoValue::into_value(allowed),
			IntoValue::into_value(reason),
			IntoValue::into_value(Utc::now()),
		]);
	if allowed {
		query.on_conflict(OnConflict::new().do_nothing());
	}
	let (sql, values) = query.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values))
		.await
		.map_err(framework)?;
	Ok(())
}

/// Records an Aidash data read as a Read dependency of `run_id` (#1866 d14).
pub async fn record_run_aidash_read(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run_id: Uuid,
	node: Option<&str>,
	kind: &str,
) -> Result<()> {
	record_source(tx, tenant, run_id, node, kind, AppSource::Node).await
}

#[derive(Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(super) enum AppSource {
	Node,
	/// Items `from..to` of a list of all Tasks of the Tenant, `total` long and
	/// named by its content. Nothing was withheld from it when it was read.
	TaskPage {
		list: String,
		from: usize,
		to: usize,
		total: usize,
	},
	NodeAdminister,
	Thread(Uuid),
	/// A Task returned from a list, rechecked with both thread and task provenance.
	Task {
		id: Uuid,
		thread: Uuid,
	},
	/// A question or approval a Run waits on, by its own reading rule.
	HumanRequest(Uuid),
	Viewer(String),
	Decision {
		id: Uuid,
		kind: String,
	},
	Budget(Uuid),
	Duty(Uuid),
	DriveVersion(Uuid),
	DriveSnapshot {
		id: Uuid,
		version: i64,
		private_owner: Option<String>,
		requires_admin: bool,
		producers: Vec<Uuid>,
	},
	Agent {
		id: String,
		version: String,
	},
}

pub(super) async fn record_source(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run_id: Uuid,
	node: Option<&str>,
	kind: &str,
	source: AppSource,
) -> Result<()> {
	let mut query = Query::insert();
	query
		.into_table(Alias::new("app_run_reads"))
		.columns(
			[
				"id",
				"tenant",
				"run_id",
				"node",
				"kind",
				"source",
				"created_at",
			]
			.map(Alias::new),
		)
		.values_panic([
			IntoValue::into_value(Uuid::now_v7()),
			IntoValue::into_value(tenant),
			IntoValue::into_value(run_id),
			IntoValue::into_value(node),
			IntoValue::into_value(kind),
			IntoValue::into_value(serde_json::to_string(&source)?),
			IntoValue::into_value(Utc::now()),
		])
		.on_conflict(OnConflict::new().do_nothing());
	let (sql, values) = query.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values))
		.await
		.map_err(framework)?;
	Ok(())
}

/// Re-checks every Aidash data read recorded under `run` against the current reader (#1866 d4, d14).
pub(crate) async fn app_reads_visible(access: &mut Access, run_id: Uuid) -> Result<bool> {
	// A page of Runs has already learned which of them read any.
	if access.state_app_reads(run_id) == Some(false) {
		return Ok(true);
	}
	let tenant = access.identity.tenant.clone();
	let (sql, values) = Query::select()
		.columns(["node", "source"].map(Alias::new))
		.from(Alias::new("app_run_reads"))
		.and_where(Expr::col("tenant").eq(Expr::value(&tenant)))
		.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
		.build(PostgresQueryBuilder);
	let rows = access
		.tx
		.fetch_all(&sql, convert_values(values))
		.await
		.map_err(framework)?;
	let mut nodes = std::collections::BTreeSet::new();
	let mut sources = std::collections::BTreeSet::new();
	for row in rows {
		let data = reinhardt::db::orm::QueryRow::from_backend_row(row).data;
		let node = data
			.get("node")
			.and_then(serde_json::Value::as_str)
			.map(str::to_owned);
		if let Some(name) = &node {
			nodes.insert(name.clone());
		}
		let Some(source) = data
			.get("source")
			.and_then(serde_json::Value::as_str)
			.and_then(|raw| serde_json::from_str::<AppSource>(raw).ok())
		else {
			return Ok(false);
		};
		// The Threads and Tasks of a page are recorded beside it.
		if !matches!(source, AppSource::Node | AppSource::TaskPage { .. }) {
			sources.insert((node, source));
		}
	}
	for node in &nodes {
		let Ok(node_name) = NodeName::parse(node) else {
			return Ok(false);
		};
		let resource = match access.node_resource(&node_name).await {
			Ok(resource) => resource,
			Err(Error::NotFound(_)) => return Ok(false),
			Err(error) => return Err(error),
		};
		if !access.decide(&resource, NODE_READ).await? {
			return Ok(false);
		}
	}
	super::aidash_data::sources_visible(access, &nodes, sources).await
}
