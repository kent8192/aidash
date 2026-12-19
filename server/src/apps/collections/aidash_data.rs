//! Authorized read-only Aidash data queries and viewer-scoped `notify` (#1866).
//!
//! Every query enforces:
//! 1. Unified Declared Effects (`aidash:<kind>` / `notify`).
//! 2. Placement scope (Node Placement reaches only its Node; Tenant Placement
//!    narrows to its allowed local Nodes; Federation Nodes are never read).
//! 3. Live viewer authority (`node.read`, `thread.read`, `task_visible`,
//!    `run_visible`, `run_reads_visible`, `producer_readable`, `catalog.approve`,
//!    and existing inbox/budget eligibility checks).
//! 4. Read Coalescing audit for allowed reads and unconditional rows for denials.
//! 5. Run Read dependency recording when executed under a Run (`scope.run_id`),
//!    including `"drive_file"` entries in `authorization_run_reads`.
use super::aidash_audit::{record_app_read, record_run_aidash_read};
use super::service::open_app_access;
use crate::{
	Error, Result,
	apps::{
		drives::repository as drive_repo,
		execution::capabilities::services::{
			approvals as cap_approvals, records::Record as CapRecord,
		},
		identity::{
			models::AuthorizationRunRead,
			repositories::{budgets as budget_repo, nodes as node_repo},
		},
		workspaces::repositories::{duties as duty_repo, kanban},
	},
	authorization::{access::Access, identity::SubjectIdentity},
	database::native,
	federation::Federation,
	store::Store,
};
use aidash_application::{
	authorization::catalog::{self as catalog_auth, approvals::CATALOG_APPROVE},
	tenancy::TenancyScope,
};
use aidash_domain::{
	RunMetadata, Task,
	app_api::{
		AidashDataKind, AppCallerKind, AppCallerScope, PlacementScope, validate_notification_link,
		validate_notification_text,
	},
	collections::{
		DEFAULT_PAGE_LIMIT, EvidenceRef, FieldValueType, FilterExpr, SortDirection, SortSpec,
		extract_path, matches_filter,
	},
	duties::{Halt, Trigger as DutyTrigger},
	identity::{
		tenancy::TENANT_UPDATE,
		tenant_administration::{
			BUDGET_MANAGE, NODE_ADMINISTER, NODE_READ, NODE_USE, SCHEDULE_ADMINISTER,
		},
	},
	nodes::NodeName,
	registry::Entry as RegistryEntry,
	threads::kanban::Column,
};
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoValue, JoinType, OnConflict, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder, TableRef,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

const MAX_PAGE_LIMIT: usize = 1000;
const MAX_FIRINGS_PER_DUTY: usize = 20;

fn framework(error: impl Into<reinhardt::core::exception::Error>) -> Error {
	Error::from(error.into())
}

/// Persists a denial row in an isolated transaction so caller rollback never drops it (#1866 d15).
#[allow(clippy::too_many_arguments)]
pub async fn audit_denial(
	store: &Store,
	tenant: &str,
	policy_revision: i64,
	viewer: &str,
	app_version_id: Option<Uuid>,
	kind: &str,
	node: &str,
	reason: &str,
) {
	let Ok(tenancy) = TenancyScope::tenant(tenant) else {
		return;
	};
	let _ = store
		.pool
		.atomic(&tenancy, async |tx| {
			record_app_read(
				&mut *tx,
				tenant,
				policy_revision,
				viewer,
				app_version_id,
				kind,
				node,
				false,
				Some(reason),
			)
			.await
		})
		.await;
}

/// Records a Drive entry read dependency in both `drive_run_reads` and
/// `authorization_run_reads` (`kind = "drive_file"`) so single-file privacy or
/// producer withdrawal hides the calling Run's outputs (#1866 d4, d14).
pub async fn record_drive_entry_read(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run_id: Uuid,
	entry_id: Uuid,
) -> Result<()> {
	let thread_id: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("thread_id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("id").eq(Expr::value(run_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let Some(thread_id) = thread_id else {
		return Ok(());
	};
	let (sql, values) = Query::insert()
		.into_table(Alias::new("drive_run_reads"))
		.columns(["id", "tenant", "thread_id", "run_id", "entry_id"].map(Alias::new))
		.values_panic([
			IntoValue::into_value(Uuid::now_v7()),
			IntoValue::into_value(tenant),
			IntoValue::into_value(thread_id),
			IntoValue::into_value(run_id),
			IntoValue::into_value(entry_id),
		])
		.on_conflict(
			OnConflict::columns(["tenant", "run_id", "entry_id"].map(Alias::new))
				.do_nothing()
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values))
		.await
		.map_err(framework)?;
	AuthorizationRunRead::record_sources(
		tx,
		run_id,
		thread_id,
		&[("drive_file".to_owned(), entry_id)],
	)
	.await?;
	Ok(())
}

/// Common query parameters mirroring Records search vocabulary (#1866 d8).
#[derive(Debug, Clone, Default)]
pub struct AidashQueryParams {
	pub node: Option<String>,
	pub filter: Option<FilterExpr>,
	pub sort: Vec<SortSpec>,
	pub limit: Option<usize>,
	pub offset: Option<usize>,
}

/// A typed page of Aidash items (filtered, sorted, paged uniformly).
#[derive(Debug, Clone)]
pub struct TypedPage<T> {
	pub items: Vec<T>,
	pub total: usize,
	pub limit: usize,
	pub offset: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AidashTaskItem {
	pub id: Uuid,
	pub thread_id: Uuid,
	pub node: String,
	pub thread_title: String,
	pub card_number: Option<i64>,
	pub parent_id: Option<Uuid>,
	pub title: String,
	pub status: String,
	pub kanban_column: Option<String>,
	pub assigned_agent: Option<String>,
	pub created_by: String,
	pub started_by_duty: Option<Uuid>,
	pub deadline: Option<String>,
	pub created_at: String,
	pub updated_at: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AidashRunOutputItem {
	pub kind: String,
	pub id: Uuid,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AidashRunItem {
	pub id: Uuid,
	pub task_id: Uuid,
	pub thread_id: Uuid,
	pub node: String,
	pub agent_id: String,
	pub agent_version: String,
	pub status: String,
	pub control: String,
	pub started_at: String,
	pub ended_at: Option<String>,
	pub cost_nanocredits: i64,
	pub unpriced_calls: i64,
	pub outputs: Vec<AidashRunOutputItem>,
	pub outputs_hidden: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AidashDriveFileItem {
	pub id: Uuid,
	pub drive_id: Uuid,
	pub node: String,
	pub path: String,
	pub version: i64,
	pub size: i64,
	pub media_type: String,
	pub digest: String,
	pub indexed: bool,
	pub content_url: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AidashDriveVersionItem {
	pub id: Uuid,
	pub drive_id: Uuid,
	pub node: String,
	pub version: i64,
	pub author: String,
	pub task_id: Option<Uuid>,
	pub created_at: String,
}

#[derive(Debug, Clone)]
pub struct AidashDriveResult {
	pub files: Vec<AidashDriveFileItem>,
	pub total: usize,
	pub limit: usize,
	pub offset: usize,
	pub versions: Vec<AidashDriveVersionItem>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AidashPersonItem {
	pub subject: String,
	pub display_name: Option<String>,
	pub avatar_url: Option<String>,
	pub node_roles: BTreeMap<String, String>,
	pub is_tenant_administrator: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AidashApprovedAgentItem {
	pub node: String,
	pub id: String,
	pub version: String,
	pub name: Value,
	pub description: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct AidashPeopleResult {
	pub members: Vec<AidashPersonItem>,
	pub agents: Vec<AidashApprovedAgentItem>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AidashDutyTriggerItem {
	pub id: Option<Uuid>,
	pub kind: String,
	pub from_node: Option<String>,
	pub node: Option<String>,
	pub topic: Option<String>,
	pub collection_name: Option<String>,
	pub while_busy: Option<String>,
	pub schedule: Option<String>,
	pub time_zone: Option<String>,
	pub every_seconds: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AidashDutyFiringItem {
	pub id: Uuid,
	pub trigger_id: Uuid,
	pub source: String,
	pub occurred_at: String,
	pub outcome: String,
	pub task_id: Option<Uuid>,
	pub run_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AidashDutyItem {
	pub id: Uuid,
	pub node: String,
	pub thread_id: Uuid,
	pub name: String,
	pub enabled: bool,
	pub halt: Option<String>,
	pub requester: String,
	pub triggers: Vec<AidashDutyTriggerItem>,
	pub firings: Vec<AidashDutyFiringItem>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AidashDecisionItem {
	pub id: Uuid,
	pub kind: String,
	pub node: Option<String>,
	pub card_thread_id: Option<Uuid>,
	pub card_number: Option<i64>,
	pub waiting_since: String,
	pub waiting_seconds: i64,
	pub link: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AidashBudgetStandingItem {
	pub id: Uuid,
	pub scope_kind: String,
	pub scope_ref: String,
	pub period: String,
	pub soft_limit_nanocredits: Option<i64>,
	pub hard_limit_nanocredits: Option<i64>,
	pub spent_nanocredits: i64,
	pub unpriced_calls: i64,
	pub standing: String,
	pub window_start: String,
	pub next_reset: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AidashSettingsViewer {
	pub subject: String,
	pub display_name: Option<String>,
	pub time_zone: String,
	pub locale: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AidashSettingsTenant {
	pub name: String,
	pub label: Option<String>,
	pub default_time_zone: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AidashSettingsNode {
	pub name: String,
	pub label: String,
	pub is_default: bool,
	pub default_time_zone: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AidashSettingsBudget {
	pub id: Uuid,
	pub scope_kind: String,
	pub scope_ref: String,
	pub period: String,
	pub soft_limit_nanocredits: Option<i64>,
	pub hard_limit_nanocredits: Option<i64>,
	pub standing: String,
}

#[derive(Debug, Clone)]
pub struct AidashSettingsResult {
	pub viewer: AidashSettingsViewer,
	pub tenant: AidashSettingsTenant,
	pub nodes: Vec<AidashSettingsNode>,
	pub budgets: Vec<AidashSettingsBudget>,
}

fn compare_typed_values(
	a: Option<&Value>,
	b: Option<&Value>,
	value_type: FieldValueType,
) -> std::cmp::Ordering {
	use std::cmp::Ordering;
	fn extract_key(v: Option<&Value>, vt: FieldValueType) -> Option<TypedKey> {
		let v = v?;
		if v.is_null() {
			return None;
		}
		match vt {
			FieldValueType::Text => v.as_str().map(|s| TypedKey::Text(s.to_owned())),
			FieldValueType::Integer => v.as_i64().map(TypedKey::Integer),
			FieldValueType::Number => v.as_f64().filter(|f| f.is_finite()).map(TypedKey::Number),
			FieldValueType::Boolean => v.as_bool().map(TypedKey::Boolean),
			FieldValueType::Datetime => v
				.as_str()
				.and_then(|s| DateTime::parse_from_rfc3339(s).ok())
				.map(|dt| TypedKey::Datetime(dt.with_timezone(&Utc))),
		}
	}
	#[derive(PartialEq)]
	enum TypedKey {
		Text(String),
		Integer(i64),
		Number(f64),
		Boolean(bool),
		Datetime(DateTime<Utc>),
	}
	match (extract_key(a, value_type), extract_key(b, value_type)) {
		(Some(TypedKey::Text(x)), Some(TypedKey::Text(y))) => x.cmp(&y),
		(Some(TypedKey::Integer(x)), Some(TypedKey::Integer(y))) => x.cmp(&y),
		(Some(TypedKey::Number(x)), Some(TypedKey::Number(y))) => x.total_cmp(&y),
		(Some(TypedKey::Boolean(x)), Some(TypedKey::Boolean(y))) => x.cmp(&y),
		(Some(TypedKey::Datetime(x)), Some(TypedKey::Datetime(y))) => x.cmp(&y),
		(Some(_), None) => Ordering::Less,
		(None, Some(_)) => Ordering::Greater,
		_ => Ordering::Equal,
	}
}

fn filter_sort_page<T: Serialize>(
	items: Vec<T>,
	params: &AidashQueryParams,
) -> Result<TypedPage<T>> {
	let mut paired: Vec<(T, Value)> = items
		.into_iter()
		.map(|item| {
			let value = serde_json::to_value(&item)
				.map_err(|err| Error::Invalid(format!("failed to project item: {err}")))?;
			Ok((item, value))
		})
		.collect::<Result<Vec<_>>>()?;
	if let Some(filter) = &params.filter {
		paired.retain(|(_, value)| matches_filter(value, filter));
	}
	if !params.sort.is_empty() {
		paired.sort_by(|(_, a), (_, b)| {
			for spec in &params.sort {
				let va = extract_path(a, &spec.field);
				let vb = extract_path(b, &spec.field);
				let mut ord = compare_typed_values(va, vb, spec.value_type);
				let a_missing = va.is_none_or(Value::is_null);
				let b_missing = vb.is_none_or(Value::is_null);
				if !a_missing && !b_missing && spec.direction == SortDirection::Desc {
					ord = ord.reverse();
				}
				if ord != std::cmp::Ordering::Equal {
					return ord;
				}
			}
			std::cmp::Ordering::Equal
		});
	}
	let total = paired.len();
	let limit = params
		.limit
		.unwrap_or(DEFAULT_PAGE_LIMIT)
		.min(MAX_PAGE_LIMIT);
	let offset = params.offset.unwrap_or(0);
	let paged = paired
		.into_iter()
		.skip(offset)
		.take(limit)
		.map(|(item, _)| item)
		.collect();
	Ok(TypedPage {
		items: paged,
		total,
		limit,
		offset,
	})
}

#[derive(Debug, Clone)]
struct LocalNodeInfo {
	name: NodeName,
	label: String,
	is_default: bool,
}

async fn load_local_nodes(access: &mut Access) -> Result<Vec<LocalNodeInfo>> {
	let tenant = access.identity.tenant.clone();
	let rows = native::query(
		&Query::select()
			.columns(["name", "label", "is_default"].map(Alias::new))
			.from(Alias::new("nodes"))
			.and_where(Expr::col("tenant").eq(tenant))
			.order_by(Alias::new("name"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	let mut nodes = Vec::with_capacity(rows.len());
	for row in rows {
		let name_raw: String = row.try_get("name")?;
		let Ok(name) = NodeName::parse(&name_raw) else {
			continue;
		};
		nodes.push(LocalNodeInfo {
			name,
			label: row.try_get("label")?,
			is_default: row.try_get("is_default")?,
		});
	}
	Ok(nodes)
}

async fn run_aidash_gate<T, Fut>(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	kind: AidashDataKind,
	requested_node: Option<&str>,
	action: Fut,
) -> Result<T>
where
	Fut: for<'a> FnOnce(
			&'a mut Access,
			&'a [LocalNodeInfo],
		) -> std::pin::Pin<
			Box<dyn std::future::Future<Output = Result<T>> + Send + 'a>,
		> + Send,
{
	let requested_parsed = match requested_node {
		Some(raw) => Some(NodeName::parse(raw)?),
		None => None,
	};
	let mut access = open_app_access(&f.store, identity).await?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let policy_revision = access.snapshot.revision;
	let audit_node = requested_parsed
		.as_ref()
		.map_or("*", |n| n.as_str())
		.to_owned();

	if scope.require_aidash(kind).is_err() {
		let _ = access.finish::<()>(Err(Error::Forbidden)).await;
		audit_denial(
			&f.store,
			&tenant,
			policy_revision,
			&subject,
			scope.app_version_id,
			kind.as_str(),
			&audit_node,
			"undeclared_effect",
		)
		.await;
		return Err(Error::Forbidden);
	}
	if let Some(ref node) = requested_parsed
		&& scope.require_node(node).is_err()
	{
		let _ = access.finish::<()>(Err(Error::Forbidden)).await;
		audit_denial(
			&f.store,
			&tenant,
			policy_revision,
			&subject,
			scope.app_version_id,
			kind.as_str(),
			node.as_str(),
			"placement_scope",
		)
		.await;
		return Err(Error::Forbidden);
	}

	let local_nodes = load_local_nodes(&mut access).await?;
	let mut readable = Vec::new();
	let mut denied_requested = false;
	for node in local_nodes {
		if !scope.allows_node(&node.name) {
			continue;
		}
		if let Some(ref req) = requested_parsed
			&& req != &node.name
		{
			continue;
		}
		let resource = match access.node_resource(&node.name).await {
			Ok(res) => res,
			Err(Error::NotFound(_)) => continue,
			Err(err) => {
				let _ = access
					.finish::<()>(Err(Error::Invalid("aborted".into())))
					.await;
				return Err(err);
			}
		};
		if access.decide(&resource, NODE_READ).await? {
			record_app_read(
				access.tx.as_mut(),
				&tenant,
				policy_revision,
				&subject,
				scope.app_version_id,
				kind.as_str(),
				node.name.as_str(),
				true,
				None,
			)
			.await?;
			readable.push(node);
		} else if requested_parsed.as_ref() == Some(&node.name) {
			denied_requested = true;
		}
	}

	if denied_requested {
		let _ = access.finish::<()>(Err(Error::Forbidden)).await;
		audit_denial(
			&f.store,
			&tenant,
			policy_revision,
			&subject,
			scope.app_version_id,
			kind.as_str(),
			&audit_node,
			"node_read_denied",
		)
		.await;
		return Err(Error::Forbidden);
	}
	if requested_parsed.is_some() && readable.is_empty() {
		let _ = access.finish::<()>(Err(Error::Forbidden)).await;
		audit_denial(
			&f.store,
			&tenant,
			policy_revision,
			&subject,
			scope.app_version_id,
			kind.as_str(),
			&audit_node,
			"node_not_accessible",
		)
		.await;
		return Err(Error::Forbidden);
	}

	if let Some(run_id) = scope.run_id {
		for node in &readable {
			record_run_aidash_read(
				access.tx.as_mut(),
				&tenant,
				run_id,
				Some(node.name.as_str()),
				kind.as_str(),
			)
			.await?;
		}
	}

	let res = action(&mut access, &readable).await;
	match res {
		Ok(value) => access.finish(Ok(value)).await,
		Err(err) => {
			let _ = access
				.finish::<()>(Err(Error::Invalid("aborted".into())))
				.await;
			Err(err)
		}
	}
}

fn column_str(column: Column) -> &'static str {
	match column {
		Column::Planning => "planning",
		Column::YourTurn => "your_turn",
		Column::Doing => "doing",
		Column::Stuck => "stuck",
		Column::Ended => "ended",
	}
}

async fn thread_readable_memo(
	access: &mut Access,
	memo: &mut BTreeMap<Uuid, bool>,
	thread_id: Uuid,
) -> Result<bool> {
	if let Some(&allowed) = memo.get(&thread_id) {
		return Ok(allowed);
	}
	let allowed = access.allowed(thread_id, "thread.read").await?;
	memo.insert(thread_id, allowed);
	Ok(allowed)
}

/// Lists Tasks and Cards across readable in-scope local Nodes (`aidash:tasks`).
/// Reuses exact `thread.read` + `task_visible` authority and `kanban::card_columns`.
pub async fn list_tasks(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	params: &AidashQueryParams,
) -> Result<TypedPage<AidashTaskItem>> {
	let run_id = scope.run_id;
	let params = params.clone();
	run_aidash_gate(
		f,
		identity,
		scope,
		AidashDataKind::Tasks,
		params.node.as_deref(),
		|access, readable| {
			let params = params.clone();
			Box::pin(async move {
				if readable.is_empty() {
					return filter_sort_page(Vec::new(), &params);
				}
				let tenant = access.identity.tenant.clone();
				let node_names: Vec<String> = readable
					.iter()
					.map(|n| n.name.as_str().to_owned())
					.collect();
				let thread_rows = native::query(
					&Query::select()
						.columns(["id", "node", "title", "card_number"].map(Alias::new))
						.from(Alias::new("threads"))
						.and_where(Expr::col("tenant").eq(tenant.clone()))
						.and_where(Expr::col("deleted_at").is_null())
						.and_where(
							Expr::col("node").is_in(node_names.iter().cloned().map(Expr::value)),
						)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_all(&mut **access.tx)
				.await?;

				#[derive(Clone)]
				struct ThreadInfo {
					node: String,
					title: String,
					card_number: Option<i64>,
				}
				let mut threads: BTreeMap<Uuid, ThreadInfo> = BTreeMap::new();
				let mut thread_memo: BTreeMap<Uuid, bool> = BTreeMap::new();
				for row in thread_rows {
					let id: Uuid = row.try_get("id")?;
					if !thread_readable_memo(access, &mut thread_memo, id).await? {
						continue;
					}
					threads.insert(
						id,
						ThreadInfo {
							node: row.try_get("node")?,
							title: row.try_get("title")?,
							card_number: row.try_get("card_number")?,
						},
					);
				}
				if threads.is_empty() {
					return filter_sort_page(Vec::new(), &params);
				}

				// Exact Kanban column parity from `workspaces::repositories::kanban`.
				let mut card_columns: BTreeMap<Uuid, Column> = BTreeMap::new();
				for node in readable {
					let cols = kanban::card_columns(access, node.name.clone()).await?;
					card_columns.extend(cols);
				}

				let thread_ids: Vec<Uuid> = threads.keys().copied().collect();
				let task_sql = Query::select()
					.expr(Expr::cust("*"))
					.from(Alias::new("tasks"))
					.and_where(Expr::col("tenant").eq(tenant.clone()))
					.and_where(
						Expr::col("thread_id").is_in(thread_ids.iter().copied().map(Expr::value)),
					)
					.order_by(Alias::new("created_at"), Order::Desc)
					.to_string(PostgresQueryBuilder);
				let tasks: Vec<Task> = crate::database::query_as(&task_sql)
					.fetch_all(&mut **access.tx)
					.await?;

				let mut updated_map: BTreeMap<Uuid, DateTime<Utc>> = BTreeMap::new();
				if !tasks.is_empty() {
					let upd_rows = native::query(
						&Query::select()
							.columns(["id", "updated_at"].map(Alias::new))
							.from(Alias::new("tasks"))
							.and_where(Expr::col("tenant").eq(tenant.clone()))
							.and_where(
								Expr::col("thread_id")
									.is_in(thread_ids.iter().copied().map(Expr::value)),
							)
							.to_string(PostgresQueryBuilder),
					)
					.fetch_all(&mut **access.tx)
					.await?;
					for row in upd_rows {
						updated_map.insert(row.try_get("id")?, row.try_get("updated_at")?);
					}
				}

				// Identify the latest root task per Card Thread so only that row gets `kanbanColumn`.
				let mut latest_root_by_thread: BTreeMap<Uuid, Uuid> = BTreeMap::new();
				for task in &tasks {
					if task.parent_id.is_none() {
						latest_root_by_thread
							.entry(task.thread_id)
							.or_insert(task.id);
					}
				}

				let mut items = Vec::new();
				let mut recorded = Vec::new();
				for task in tasks {
					let Some(thread) = threads.get(&task.thread_id) else {
						continue;
					};
					if !access.task_visible(&task).await? {
						continue;
					}
					let kanban_column = if task.parent_id.is_none()
						&& latest_root_by_thread.get(&task.thread_id) == Some(&task.id)
					{
						card_columns
							.get(&task.thread_id)
							.map(|col| column_str(*col).to_owned())
					} else {
						None
					};
					let updated_at = updated_map
						.get(&task.id)
						.copied()
						.unwrap_or(task.created_at);
					items.push(AidashTaskItem {
						id: task.id,
						thread_id: task.thread_id,
						node: thread.node.clone(),
						thread_title: thread.title.clone(),
						card_number: thread.card_number,
						parent_id: task.parent_id,
						title: task.title,
						status: task.status.as_str().to_owned(),
						kanban_column,
						assigned_agent: task.owner,
						created_by: task.created_by,
						started_by_duty: task.started_by_duty,
						deadline: None,
						created_at: task.created_at.to_rfc3339(),
						updated_at: updated_at.to_rfc3339(),
					});
					if run_id.is_some() {
						recorded.push((task.thread_id, task.id));
					}
				}
				if let Some(run_id) = run_id {
					for (thread_id, task_id) in recorded {
						AuthorizationRunRead::record_sources(
							access.tx.as_mut(),
							run_id,
							thread_id,
							&[("task".to_owned(), task_id)],
						)
						.await?;
					}
				}
				filter_sort_page(items, &params)
			})
		},
	)
	.await
}

async fn load_run_costs_and_outputs(
	access: &mut Access,
	tenant: &str,
	run_ids: &[Uuid],
) -> Result<(
	BTreeMap<Uuid, (i64, i64)>,
	BTreeMap<Uuid, Vec<AidashRunOutputItem>>,
)> {
	let mut costs: BTreeMap<Uuid, (i64, i64)> = BTreeMap::new();
	let usage_rows = native::query(
		&Query::select()
			.columns(["run_id", "cost_nanocredits"].map(Alias::new))
			.from(Alias::new("inference_usage"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("run_id").is_in(run_ids.iter().copied().map(Expr::value)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	for row in usage_rows {
		let rid: Uuid = row.try_get("run_id")?;
		let cost: Option<i64> = row.try_get("cost_nanocredits")?;
		let entry = costs.entry(rid).or_insert((0, 0));
		match cost {
			Some(c) => entry.0 = entry.0.saturating_add(c),
			None => entry.1 = entry.1.saturating_add(1),
		}
	}

	let mut outputs_by_run: BTreeMap<Uuid, Vec<AidashRunOutputItem>> = BTreeMap::new();
	let out_rows = native::query(
		&Query::select()
			.columns(["run_id", "resource_kind", "resource_id"].map(Alias::new))
			.from(Alias::new("authorization_run_outputs"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("run_id").is_in(run_ids.iter().copied().map(Expr::value)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	for row in out_rows {
		let rid: Uuid = row.try_get("run_id")?;
		let kind: String = row.try_get("resource_kind")?;
		let id: Uuid = row.try_get("resource_id")?;
		outputs_by_run
			.entry(rid)
			.or_default()
			.push(AidashRunOutputItem { kind, id });
	}
	Ok((costs, outputs_by_run))
}

fn build_run_item(
	run: &RunMetadata,
	started_at: DateTime<Utc>,
	cost_nanocredits: i64,
	unpriced_calls: i64,
	outputs_visible: bool,
	outputs: Vec<AidashRunOutputItem>,
) -> AidashRunItem {
	let ended_at = matches!(run.phase.as_str(), "COMPLETED" | "FAILED" | "CANCELLED")
		.then(|| run.updated_at.to_rfc3339());
	AidashRunItem {
		id: run.id,
		task_id: run.task_id,
		thread_id: run.thread_id,
		node: run.node.as_str().to_owned(),
		agent_id: run.agent_id.clone(),
		agent_version: run.agent_version.clone(),
		status: run.phase.as_str().to_owned(),
		control: run.control.as_str().to_owned(),
		started_at: started_at.to_rfc3339(),
		ended_at,
		cost_nanocredits,
		unpriced_calls,
		outputs: if outputs_visible { outputs } else { Vec::new() },
		outputs_hidden: !outputs_visible,
	}
}

/// Lists Runs across readable in-scope local Nodes (`aidash:runs`).
/// Enforces `thread.read` + `run_visible` for metadata and `run_reads_visible`
/// for outputs (#1866 d4).
pub async fn list_runs(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	params: &AidashQueryParams,
) -> Result<TypedPage<AidashRunItem>> {
	let caller_run_id = scope.run_id;
	let params = params.clone();
	run_aidash_gate(
		f,
		identity,
		scope,
		AidashDataKind::Runs,
		params.node.as_deref(),
		|access, readable| {
			let params = params.clone();
			Box::pin(async move {
				if readable.is_empty() {
					return filter_sort_page(Vec::new(), &params);
				}
				let tenant = access.identity.tenant.clone();
				let node_names: Vec<String> = readable
					.iter()
					.map(|n| n.name.as_str().to_owned())
					.collect();
				let run_sql = Query::select()
					.columns(
						crate::database::RUN_METADATA_COLUMNS
							.iter()
							.copied()
							.map(Alias::new),
					)
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("tenant").eq(tenant.clone()))
					.and_where(Expr::col("node").is_in(node_names.iter().cloned().map(Expr::value)))
					.order_by(Alias::new("created_at"), Order::Desc)
					.to_string(PostgresQueryBuilder);
				let all_runs: Vec<RunMetadata> = crate::database::query_as(&run_sql)
					.fetch_all(&mut **access.tx)
					.await?;
				if all_runs.is_empty() {
					return filter_sort_page(Vec::new(), &params);
				}

				let mut thread_memo: BTreeMap<Uuid, bool> = BTreeMap::new();
				let mut visible_runs = Vec::new();
				for run in all_runs {
					if !thread_readable_memo(access, &mut thread_memo, run.thread_id).await? {
						continue;
					}
					if !access.run_visible(&run).await? {
						continue;
					}
					visible_runs.push(run);
				}
				if visible_runs.is_empty() {
					return filter_sort_page(Vec::new(), &params);
				}

				let run_ids: Vec<Uuid> = visible_runs.iter().map(|r| r.id).collect();
				let created_rows = native::query(
					&Query::select()
						.columns(["id", "created_at"].map(Alias::new))
						.from(Alias::new("task_executions"))
						.and_where(Expr::col("tenant").eq(tenant.clone()))
						.and_where(Expr::col("id").is_in(run_ids.iter().copied().map(Expr::value)))
						.to_string(PostgresQueryBuilder),
				)
				.fetch_all(&mut **access.tx)
				.await?;
				let mut started_map: BTreeMap<Uuid, DateTime<Utc>> = BTreeMap::new();
				for row in created_rows {
					started_map.insert(row.try_get("id")?, row.try_get("created_at")?);
				}
				let (costs, mut outputs_by_run) =
					load_run_costs_and_outputs(access, &tenant, &run_ids).await?;

				let mut items = Vec::with_capacity(visible_runs.len());
				for run in visible_runs {
					let outputs_visible = access.run_reads_visible(run.id).await?;
					let (cost_nanocredits, unpriced_calls) =
						costs.get(&run.id).copied().unwrap_or((0, 0));
					let outputs = outputs_by_run.remove(&run.id).unwrap_or_default();
					let started_at = started_map.get(&run.id).copied().unwrap_or(run.updated_at);
					items.push(build_run_item(
						&run,
						started_at,
						cost_nanocredits,
						unpriced_calls,
						outputs_visible,
						outputs,
					));
					if let Some(caller_run_id) = caller_run_id {
						AuthorizationRunRead::record_sources(
							access.tx.as_mut(),
							caller_run_id,
							run.thread_id,
							&[("run".to_owned(), run.id)],
						)
						.await?;
					}
				}
				filter_sort_page(items, &params)
			})
		},
	)
	.await
}

/// Lists Drive file metadata and versions across readable in-scope local Nodes (`aidash:drive`).
pub async fn list_drive(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	params: &AidashQueryParams,
	version: Option<i64>,
) -> Result<AidashDriveResult> {
	let caller_run_id = scope.run_id;
	let params = params.clone();
	run_aidash_gate(
		f,
		identity,
		scope,
		AidashDataKind::Drive,
		params.node.as_deref(),
		|access, readable| {
			let params = params.clone();
			Box::pin(async move {
				let tenant = access.identity.tenant.clone();
				let mut file_items = Vec::new();
				let mut version_items = Vec::new();
				let mut read_entries = Vec::new();
				for node in readable {
					let (drive, grant) = match drive_repo::drive(access, &node.name, false).await {
						Ok(pair) => pair,
						Err(Error::NotFound(_)) | Err(Error::Forbidden) => continue,
						Err(err) => return Err(err),
					};
					let target_version = version.unwrap_or(drive.head);
					let mut query = match drive_repo::snapshot(&drive, &tenant, target_version) {
						Ok(q) => q,
						Err(Error::NotFound(_)) => continue,
						Err(err) => return Err(err),
					};
					drive_repo::readable(&mut query, &grant);
					let entries =
						drive_repo::rows::<drive_repo::Entry>(access.tx.as_mut(), &query).await?;
					let mut visible_versions: BTreeMap<i64, bool> = BTreeMap::new();
					for entry in entries {
						let added = entry.file.added_in_version;
						let visible = match visible_versions.get(&added).copied() {
							Some(v) => v,
							None => {
								let v =
									drive_repo::producer_readable(access, &tenant, drive.id, added)
										.await?;
								visible_versions.insert(added, v);
								v
							}
						};
						if !visible {
							continue;
						}
						read_entries.push(entry.id);
						let encoded_path = percent_encode_query(&entry.file.path);
						file_items.push(AidashDriveFileItem {
							id: entry.id,
							drive_id: drive.id,
							node: node.name.as_str().to_owned(),
							path: entry.file.path,
							version: added,
							size: entry.file.size,
							media_type: entry.file.media_type,
							digest: entry.file.digest,
							indexed: entry.indexed,
							content_url: format!(
								"/api/app/drive/content?node={}&path={}&version={}",
								node.name.as_str(),
								encoded_path,
								added
							),
						});
					}
					let ver_rows = native::query(
						&Query::select()
							.columns(
								["id", "version", "author", "task_id", "created_at"]
									.map(Alias::new),
							)
							.from(Alias::new("drive_versions"))
							.and_where(Expr::col("tenant").eq(tenant.clone()))
							.and_where(Expr::col("drive_id").eq(Expr::value(drive.id)))
							.order_by(Alias::new("version"), Order::Desc)
							.limit(100)
							.to_string(PostgresQueryBuilder),
					)
					.fetch_all(&mut **access.tx)
					.await?;
					for vrow in ver_rows {
						let vnum: i64 = vrow.try_get("version")?;
						if !drive_repo::producer_readable(access, &tenant, drive.id, vnum).await? {
							continue;
						}
						let created_at: DateTime<Utc> = vrow.try_get("created_at")?;
						version_items.push(AidashDriveVersionItem {
							id: vrow.try_get("id")?,
							drive_id: drive.id,
							node: node.name.as_str().to_owned(),
							version: vnum,
							author: vrow.try_get("author")?,
							task_id: vrow.try_get("task_id")?,
							created_at: created_at.to_rfc3339(),
						});
					}
				}
				if let Some(run_id) = caller_run_id {
					for entry_id in read_entries {
						record_drive_entry_read(access.tx.as_mut(), &tenant, run_id, entry_id)
							.await?;
					}
				}
				let page = filter_sort_page(file_items, &params)?;
				Ok(AidashDriveResult {
					files: page.items,
					total: page.total,
					limit: page.limit,
					offset: page.offset,
					versions: version_items,
				})
			})
		},
	)
	.await
}

fn percent_encode_query(value: &str) -> String {
	let mut out = String::with_capacity(value.len());
	for byte in value.bytes() {
		if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
			out.push(byte as char);
		} else {
			out.push_str(&format!("%{byte:02X}"));
		}
	}
	out
}

/// Lists Tenant members and approved Agents (`aidash:people`).
/// Strictly omits email addresses, `verified_email`, `issuer`, and External Identities.
pub async fn list_people(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	params: &AidashQueryParams,
) -> Result<AidashPeopleResult> {
	run_aidash_gate(
		f,
		identity,
		scope,
		AidashDataKind::People,
		params.node.as_deref(),
		|access, readable| {
			Box::pin(async move {
				let tenant = access.identity.tenant.clone();
				let tenant_resource = access.resource("tenant", &tenant, json!({}));
				let rows = native::query(
					&Query::select()
						.expr_as(
							Expr::col((Alias::new("m"), Alias::new("subject"))),
							Alias::new("subject"),
						)
						.expr_as(
							Expr::col((Alias::new("i"), Alias::new("display_name"))),
							Alias::new("display_name"),
						)
						.expr_as(
							Expr::col((Alias::new("i"), Alias::new("display_erased_at"))),
							Alias::new("display_erased_at"),
						)
						.from_as(Alias::new("dashboard_mappings"), Alias::new("m"))
						.join(
							JoinType::InnerJoin,
							TableRef::table_alias(
								Alias::new("dashboard_identities"),
								Alias::new("i"),
							),
							Expr::col((Alias::new("i"), Alias::new("id")))
								.equals((Alias::new("m"), Alias::new("identity_id"))),
						)
						.and_where(
							Expr::col((Alias::new("m"), Alias::new("tenant"))).eq(tenant.clone()),
						)
						.and_where(Expr::col((Alias::new("m"), Alias::new("enabled"))).eq(true))
						.and_where(
							Expr::col((Alias::new("i"), Alias::new("disabled_at"))).is_null(),
						)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_all(&mut **access.tx)
				.await?;
				let mut member_items = Vec::new();
				let mut seen_subjects = BTreeSet::new();
				for row in rows {
					let subject: String = row.try_get("subject")?;
					if !seen_subjects.insert(subject.clone()) {
						continue;
					}
					let erased: Option<DateTime<Utc>> = row.try_get("display_erased_at")?;
					let display_name: Option<String> = if erased.is_some() {
						None
					} else {
						row.try_get("display_name")?
					};
					let is_tenant_admin = access
						.snapshot
						.bundle
						.evaluate(&aidash_domain::policy::Evaluation {
							subject: subject.clone(),
							action: TENANT_UPDATE.to_owned(),
							resource: tenant_resource.clone(),
							environment: access.environment().clone(),
						})
						.allowed;
					let mut node_roles = BTreeMap::new();
					for node in readable {
						let Ok(node_res) = access.node_resource(&node.name).await else {
							continue;
						};
						let can_admin = access
							.snapshot
							.bundle
							.evaluate(&aidash_domain::policy::Evaluation {
								subject: subject.clone(),
								action: NODE_ADMINISTER.to_owned(),
								resource: node_res.clone(),
								environment: access.environment().clone(),
							})
							.allowed;
						let can_use = access
							.snapshot
							.bundle
							.evaluate(&aidash_domain::policy::Evaluation {
								subject: subject.clone(),
								action: NODE_USE.to_owned(),
								resource: node_res.clone(),
								environment: access.environment().clone(),
							})
							.allowed;
						let can_read = access
							.snapshot
							.bundle
							.evaluate(&aidash_domain::policy::Evaluation {
								subject: subject.clone(),
								action: NODE_READ.to_owned(),
								resource: node_res,
								environment: access.environment().clone(),
							})
							.allowed;
						if can_admin {
							node_roles.insert(node.name.as_str().to_owned(), "admin".to_owned());
						} else if can_use {
							node_roles.insert(node.name.as_str().to_owned(), "member".to_owned());
						} else if can_read {
							node_roles.insert(node.name.as_str().to_owned(), "reader".to_owned());
						}
					}
					member_items.push(AidashPersonItem {
						subject,
						display_name,
						avatar_url: None,
						node_roles,
						is_tenant_administrator: is_tenant_admin,
					});
				}

				let mut agent_items = Vec::new();
				if !readable.is_empty() {
					let node_names: Vec<String> = readable
						.iter()
						.map(|n| n.name.as_str().to_owned())
						.collect();
					let cat_rows = native::query(
						&Query::select()
							.expr_as(
								Expr::col((Alias::new("c"), Alias::new("node"))),
								Alias::new("node"),
							)
							.expr_as(
								Expr::col((Alias::new("c"), Alias::new("entry_id"))),
								Alias::new("entry_id"),
							)
							.expr_as(
								Expr::col((Alias::new("c"), Alias::new("entry_version"))),
								Alias::new("entry_version"),
							)
							.expr_as(
								Expr::col((Alias::new("d"), Alias::new("metadata"))),
								Alias::new("metadata"),
							)
							.from_as(Alias::new("authorization_catalog"), Alias::new("c"))
							.join(
								JoinType::InnerJoin,
								TableRef::table_alias(Alias::new("registry"), Alias::new("d")),
								Expr::col((Alias::new("d"), Alias::new("tenant")))
									.equals((Alias::new("c"), Alias::new("tenant")))
									.and(
										Expr::col((Alias::new("d"), Alias::new("id")))
											.equals((Alias::new("c"), Alias::new("entry_id"))),
									)
									.and(
										Expr::col((Alias::new("d"), Alias::new("version")))
											.equals((Alias::new("c"), Alias::new("entry_version"))),
									),
							)
							.and_where(
								Expr::col((Alias::new("c"), Alias::new("tenant")))
									.eq(tenant.clone()),
							)
							.and_where(Expr::col((Alias::new("c"), Alias::new("enabled"))).eq(true))
							.and_where(Expr::col((Alias::new("d"), Alias::new("kind"))).eq("agent"))
							.and_where(
								Expr::col((Alias::new("c"), Alias::new("node")))
									.is_in(node_names.into_iter().map(Expr::value)),
							)
							.to_string(PostgresQueryBuilder),
					)
					.fetch_all(&mut **access.tx)
					.await?;
					for row in cat_rows {
						let node: String = row.try_get("node")?;
						let id: String = row.try_get("entry_id")?;
						let version: String = row.try_get("entry_version")?;
						let metadata: Value = row.try_get("metadata")?;
						let name = metadata
							.get("name")
							.cloned()
							.unwrap_or_else(|| Value::String(id.clone()));
						let description = metadata.get("description").cloned();
						agent_items.push(AidashApprovedAgentItem {
							node,
							id,
							version,
							name,
							description,
						});
					}
				}
				Ok(AidashPeopleResult {
					members: member_items,
					agents: agent_items,
				})
			})
		},
	)
	.await
}

/// Lists Duties, their Triggers (including time/watcher triggers), and pointer-only
/// firings capped per Duty (`aidash:duties`). Strictly omits event payloads (#1866 d2).
pub async fn list_duties(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	params: &AidashQueryParams,
) -> Result<TypedPage<AidashDutyItem>> {
	let params = params.clone();
	run_aidash_gate(
		f,
		identity,
		scope,
		AidashDataKind::Duties,
		params.node.as_deref(),
		|access, readable| {
			let params = params.clone();
			Box::pin(async move {
				if readable.is_empty() {
					return filter_sort_page(Vec::new(), &params);
				}
				let tenant = access.identity.tenant.clone();
				let viewer = access.identity.subject.clone();
				let allowed_nodes: BTreeSet<String> = readable
					.iter()
					.map(|n| n.name.as_str().to_owned())
					.collect();
				let tenant_res = access.resource("tenant", &tenant, json!({}));
				let administers_duties = access.decide(&tenant_res, SCHEDULE_ADMINISTER).await?;
				let duties =
					duty_repo::list(access.tx.as_mut(), &tenant, duty_repo::Filter::Tenant).await?;
				if duties.is_empty() {
					return filter_sort_page(Vec::new(), &params);
				}
				let thread_ids: Vec<Uuid> = duties.iter().map(|d| d.thread_id).collect();
				let thread_node_rows = native::query(
					&Query::select()
						.columns(["id", "node"].map(Alias::new))
						.from(Alias::new("threads"))
						.and_where(Expr::col("tenant").eq(tenant.clone()))
						.and_where(Expr::col("id").is_in(thread_ids.into_iter().map(Expr::value)))
						.to_string(PostgresQueryBuilder),
				)
				.fetch_all(&mut **access.tx)
				.await?;
				let mut thread_nodes: BTreeMap<Uuid, String> = BTreeMap::new();
				for row in thread_node_rows {
					thread_nodes.insert(row.try_get("id")?, row.try_get("node")?);
				}

				let mut thread_memo: BTreeMap<Uuid, bool> = BTreeMap::new();
				let mut visible_duties = Vec::new();
				for d in duties {
					let Some(node) = thread_nodes.get(&d.thread_id).cloned() else {
						continue;
					};
					if !allowed_nodes.contains(&node) {
						continue;
					}
					let can_see = d.requester == viewer
						|| administers_duties
						|| thread_readable_memo(access, &mut thread_memo, d.thread_id).await?;
					if !can_see {
						continue;
					}
					visible_duties.push((d, node));
				}
				if visible_duties.is_empty() {
					return filter_sort_page(Vec::new(), &params);
				}
				let duty_ids: Vec<Uuid> = visible_duties.iter().map(|(d, _)| d.id).collect();

				let trigger_rows = native::query(
					&Query::select()
						.columns(
							[
								"id",
								"duty_id",
								"kind",
								"from_node",
								"node",
								"topic",
								"collection_name",
								"while_busy",
							]
							.map(Alias::new),
						)
						.from(Alias::new("duty_triggers"))
						.and_where(Expr::col("tenant").eq(tenant.clone()))
						.and_where(
							Expr::col("duty_id").is_in(duty_ids.iter().copied().map(Expr::value)),
						)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_all(&mut **access.tx)
				.await?;
				let mut triggers_by_duty: BTreeMap<Uuid, Vec<AidashDutyTriggerItem>> =
					BTreeMap::new();
				for row in trigger_rows {
					let did: Uuid = row.try_get("duty_id")?;
					triggers_by_duty
						.entry(did)
						.or_default()
						.push(AidashDutyTriggerItem {
							id: Some(row.try_get("id")?),
							kind: row.try_get("kind")?,
							from_node: row.try_get("from_node")?,
							node: row.try_get("node")?,
							topic: row.try_get("topic")?,
							collection_name: row.try_get("collection_name")?,
							while_busy: Some(row.try_get("while_busy")?),
							schedule: None,
							time_zone: None,
							every_seconds: None,
						});
				}

				// Explicitly omit `payload` and cap firings per Duty (#1866 d2).
				let mut firings_by_duty: BTreeMap<Uuid, Vec<AidashDutyFiringItem>> =
					BTreeMap::new();
				for (duty, _) in &visible_duties {
					let event_rows = native::query(
						&Query::select()
							.columns(
								[
									"id",
									"duty_id",
									"trigger_id",
									"source",
									"received_at",
									"outcome",
									"task_id",
									"run_id",
								]
								.map(Alias::new),
							)
							.from(Alias::new("duty_events"))
							.and_where(Expr::col("tenant").eq(tenant.clone()))
							.and_where(Expr::col("duty_id").eq(Expr::value(duty.id)))
							.order_by(Alias::new("received_at"), Order::Desc)
							.limit(MAX_FIRINGS_PER_DUTY as u64)
							.to_string(PostgresQueryBuilder),
					)
					.fetch_all(&mut **access.tx)
					.await?;
					let mut firings = Vec::with_capacity(event_rows.len());
					for row in event_rows {
						let at: DateTime<Utc> = row.try_get("received_at")?;
						firings.push(AidashDutyFiringItem {
							id: row.try_get("id")?,
							trigger_id: row.try_get("trigger_id")?,
							source: row.try_get("source")?,
							occurred_at: at.to_rfc3339(),
							outcome: row.try_get("outcome")?,
							task_id: row.try_get("task_id")?,
							run_id: row.try_get("run_id")?,
						});
					}
					firings_by_duty.insert(duty.id, firings);
				}

				let mut items = Vec::with_capacity(visible_duties.len());
				for (duty, node) in visible_duties {
					let enabled = duty.halt.is_none();
					let mut triggers = triggers_by_duty.remove(&duty.id).unwrap_or_default();
					if let Some(ref time_trigger) = duty.definition.trigger {
						match time_trigger {
							DutyTrigger::Cron {
								expression,
								time_zone,
							} => triggers.push(AidashDutyTriggerItem {
								id: None,
								kind: "cron".to_owned(),
								from_node: None,
								node: Some(node.clone()),
								topic: None,
								collection_name: None,
								while_busy: None,
								schedule: Some(expression.clone()),
								time_zone: Some(time_zone.clone()),
								every_seconds: None,
							}),
							DutyTrigger::Interval { every_seconds } => {
								triggers.push(AidashDutyTriggerItem {
									id: None,
									kind: "interval".to_owned(),
									from_node: None,
									node: Some(node.clone()),
									topic: None,
									collection_name: None,
									while_busy: None,
									schedule: None,
									time_zone: None,
									every_seconds: Some(*every_seconds),
								});
							}
						}
					}
					if let Some(ref watcher) = duty.definition.watcher {
						triggers.push(AidashDutyTriggerItem {
							id: None,
							kind: "watcher".to_owned(),
							from_node: None,
							node: Some(node.clone()),
							topic: None,
							collection_name: None,
							while_busy: Some(watcher.while_busy.as_str().to_owned()),
							schedule: None,
							time_zone: None,
							every_seconds: Some(watcher.every_seconds),
						});
					}
					items.push(AidashDutyItem {
						id: duty.id,
						node,
						thread_id: duty.thread_id,
						name: duty.definition.title,
						enabled,
						halt: duty.halt.map(|h| h.as_str().to_owned()),
						requester: duty.requester,
						triggers,
						firings: firings_by_duty.remove(&duty.id).unwrap_or_default(),
					});
				}
				filter_sort_page(items, &params)
			})
		},
	)
	.await
}

/// Lists strictly the acting viewer's own pending decisions across all 5 sources (`aidash:decisions`).
/// Never includes question text, prompt, or reason (#1866 d2).
pub async fn list_decisions(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	params: &AidashQueryParams,
) -> Result<TypedPage<AidashDecisionItem>> {
	let fail_closed_on_missing_node = params.node.is_some() || scope.placement.is_some();
	let params = params.clone();
	run_aidash_gate(
		f,
		identity,
		scope,
		AidashDataKind::Decisions,
		params.node.as_deref(),
		|access, readable| {
			let params = params.clone();
			Box::pin(async move {
				let tenant = access.identity.tenant.clone();
				let viewer = access.identity.subject.clone();
				let now = Utc::now();
				let allowed_nodes: BTreeSet<String> = readable
					.iter()
					.map(|n| n.name.as_str().to_owned())
					.collect();
				let mut items = Vec::new();

				// Sources 1 & 3: Human Requests and MCP Elicitations (never include prompt!).
				if !allowed_nodes.is_empty() {
					let hr_rows = native::query(
						&Query::select()
							.expr_as(
								Expr::col((Alias::new("h"), Alias::new("id"))),
								Alias::new("id"),
							)
							.expr_as(
								Expr::col((Alias::new("h"), Alias::new("thread_id"))),
								Alias::new("thread_id"),
							)
							.expr_as(
								Expr::col((Alias::new("h"), Alias::new("kind"))),
								Alias::new("kind"),
							)
							.expr_as(
								Expr::col((Alias::new("h"), Alias::new("created_at"))),
								Alias::new("created_at"),
							)
							.expr_as(
								Expr::col((Alias::new("h"), Alias::new("participant_recipient"))),
								Alias::new("recipient"),
							)
							.expr_as(
								Expr::col((Alias::new("t"), Alias::new("node"))),
								Alias::new("node"),
							)
							.expr_as(
								Expr::col((Alias::new("t"), Alias::new("card_number"))),
								Alias::new("card_number"),
							)
							.expr_as(
								Expr::col((Alias::new("t"), Alias::new("created_by"))),
								Alias::new("thread_owner"),
							)
							.from_as(Alias::new("human_requests"), Alias::new("h"))
							.join(
								JoinType::InnerJoin,
								TableRef::table_alias(Alias::new("threads"), Alias::new("t")),
								Expr::col((Alias::new("t"), Alias::new("id")))
									.equals((Alias::new("h"), Alias::new("thread_id"))),
							)
							.and_where(
								Expr::col((Alias::new("h"), Alias::new("tenant")))
									.eq(tenant.clone()),
							)
							.and_where(
								Expr::col((Alias::new("h"), Alias::new("response"))).is_null(),
							)
							.and_where(
								Expr::col((Alias::new("t"), Alias::new("deleted_at"))).is_null(),
							)
							.and_where(
								Expr::col((Alias::new("t"), Alias::new("node")))
									.is_in(allowed_nodes.iter().cloned().map(Expr::value)),
							)
							.to_string(PostgresQueryBuilder),
					)
					.fetch_all(&mut **access.tx)
					.await?;
					for row in hr_rows {
						let recipient: Option<String> = row.try_get("recipient")?;
						let thread_owner: String = row.try_get("thread_owner")?;
						let addressed_to_viewer = match recipient.as_deref() {
							Some(r) => r == viewer,
							None => thread_owner == viewer,
						};
						if !addressed_to_viewer {
							continue;
						}
						let id: Uuid = row.try_get("id")?;
						let thread_id: Uuid = row.try_get("thread_id")?;
						let raw_kind: String = row.try_get("kind")?;
						let node: String = row.try_get("node")?;
						let card_number: Option<i64> = row.try_get("card_number")?;
						let created_at: DateTime<Utc> = row.try_get("created_at")?;
						let kind = if raw_kind == "MCP_ELICITATION" {
							"elicitation"
						} else {
							"human_request"
						};
						items.push(AidashDecisionItem {
							id,
							kind: kind.to_owned(),
							node: Some(node),
							card_thread_id: Some(thread_id),
							card_number,
							waiting_since: created_at.to_rfc3339(),
							waiting_seconds: (now - created_at).num_seconds().max(0),
							link: format!("/collaboration?channel={thread_id}"),
						});
					}
				}

				// Source 2: Tool call and Sampling approvals where viewer is Eligible approver.
				let may_approve =
					access
						.snapshot
						.bundle
						.subjects
						.get(&viewer)
						.is_some_and(|person| {
							person.enabled
								&& person.kind == aidash_domain::policy::SubjectKind::User
								&& person.attributes["capability_approver"] == true
						});
				if may_approve {
					let approval_rows = native::query(
						&Query::select()
							.columns(
								[
									"id",
									"tenant",
									"kind",
									"area_id",
									"owner",
									"state",
									"data",
									"revision",
									"expires_at",
									"created_at",
								]
								.map(Alias::new),
							)
							.from(Alias::new("core_records"))
							.and_where(Expr::col("tenant").eq(tenant.clone()))
							.and_where(Expr::col("kind").is_in(["tool_call", "sampling"]))
							.and_where(Expr::col("state").eq("pending"))
							.and_where(Expr::col("expires_at").gt(Expr::value(now)))
							.to_string(PostgresQueryBuilder),
					)
					.fetch_all(&mut **access.tx)
					.await?;
					for raw_row in approval_rows {
						let created_at: DateTime<Utc> = raw_row.try_get("created_at")?;
						let row = CapRecord {
							id: raw_row.try_get("id")?,
							tenant: raw_row.try_get("tenant")?,
							owner: raw_row.try_get("owner")?,
							area_id: raw_row.try_get("area_id")?,
							kind: raw_row.try_get("kind")?,
							state: raw_row.try_get("state")?,
							revision: raw_row.try_get("revision")?,
							data: raw_row.try_get("data")?,
							expires_at: raw_row.try_get("expires_at")?,
						};
						let reader = cap_approvals::reader(access, &row).await?;
						if !reader.approver {
							continue;
						}
						let thread_id = row
							.data
							.get("thread_id")
							.and_then(Value::as_str)
							.and_then(|s| Uuid::parse_str(s).ok());
						let node = row
							.data
							.get("node")
							.and_then(Value::as_str)
							.map(str::to_owned);
						match node.as_ref() {
							Some(n) if !allowed_nodes.contains(n) => continue,
							None if fail_closed_on_missing_node => continue,
							_ => {}
						}
						let kind = if row.kind == "sampling" {
							"sampling_approval"
						} else {
							"tool_call_approval"
						};
						items.push(AidashDecisionItem {
							id: row.id,
							kind: kind.to_owned(),
							node,
							card_thread_id: thread_id,
							card_number: None,
							waiting_since: created_at.to_rfc3339(),
							waiting_seconds: (now - created_at).num_seconds().max(0),
							link: format!("/trust?approval={}", row.id),
						});
					}
				}

				// Source 4: Open Catalog Approval Requests the viewer may approve (`catalog.approve`).
				if !allowed_nodes.is_empty() {
					let cat_rows = native::query(
						&Query::select()
							.expr_as(
								Expr::col((Alias::new("r"), Alias::new("id"))),
								Alias::new("id"),
							)
							.expr_as(
								Expr::col((Alias::new("r"), Alias::new("node"))),
								Alias::new("node"),
							)
							.expr_as(
								Expr::col((Alias::new("r"), Alias::new("created_at"))),
								Alias::new("created_at"),
							)
							.expr_as(
								Expr::col((Alias::new("r"), Alias::new("root_id"))),
								Alias::new("root_id"),
							)
							.expr_as(
								Expr::col((Alias::new("r"), Alias::new("root_version"))),
								Alias::new("root_version"),
							)
							.expr_as(
								Expr::col((Alias::new("d"), Alias::new("kind"))),
								Alias::new("entry_kind"),
							)
							.expr_as(
								Expr::col((Alias::new("d"), Alias::new("metadata"))),
								Alias::new("metadata"),
							)
							.from_as(Alias::new("catalog_approval_requests"), Alias::new("r"))
							.join(
								JoinType::LeftJoin,
								TableRef::table_alias(Alias::new("registry"), Alias::new("d")),
								Expr::col((Alias::new("d"), Alias::new("tenant")))
									.equals((Alias::new("r"), Alias::new("tenant")))
									.and(
										Expr::col((Alias::new("d"), Alias::new("id")))
											.equals((Alias::new("r"), Alias::new("root_id"))),
									)
									.and(
										Expr::col((Alias::new("d"), Alias::new("version")))
											.equals((Alias::new("r"), Alias::new("root_version"))),
									),
							)
							.and_where(
								Expr::col((Alias::new("r"), Alias::new("tenant")))
									.eq(tenant.clone()),
							)
							.and_where(Expr::col((Alias::new("r"), Alias::new("state"))).eq("open"))
							.and_where(
								Expr::col((Alias::new("r"), Alias::new("node")))
									.is_in(allowed_nodes.iter().cloned().map(Expr::value)),
							)
							.to_string(PostgresQueryBuilder),
					)
					.fetch_all(&mut **access.tx)
					.await?;
					for row in cat_rows {
						let node: String = row.try_get("node")?;
						let root_id: String = row.try_get("root_id")?;
						let root_version: String = row.try_get("root_version")?;
						let entry_kind: Option<String> = row.try_get("entry_kind")?;
						let metadata: Option<Value> = row.try_get("metadata")?;
						let resource = if let Some(entry) =
							metadata.and_then(|m| serde_json::from_value::<RegistryEntry>(m).ok())
						{
							access.resource(
								"registry",
								format!("{}/{}@{}", entry.kind, entry.id, entry.version),
								catalog_auth::attributes(&entry),
							)
						} else {
							let kind = entry_kind.unwrap_or_else(|| "unknown".to_owned());
							access.resource(
								"registry",
								format!("{kind}/{root_id}@{root_version}"),
								json!({ "version": root_version }),
							)
						};
						if !access.decide(&resource, CATALOG_APPROVE).await? {
							continue;
						}
						let id: Uuid = row.try_get("id")?;
						let created_at: DateTime<Utc> = row.try_get("created_at")?;
						items.push(AidashDecisionItem {
							id,
							kind: "catalog_approval".to_owned(),
							node: Some(node),
							card_thread_id: None,
							card_number: None,
							waiting_since: created_at.to_rfc3339(),
							waiting_seconds: (now - created_at).num_seconds().max(0),
							link: format!("/trust?catalogRequest={id}"),
						});
					}
				}

				// Source 5: Duties awaiting takeover (`Halt::RequesterLeft`), strictly scoped to allowed_nodes.
				if !allowed_nodes.is_empty() {
					let tenant_res = access.resource("tenant", &tenant, json!({}));
					let administers_duties =
						access.decide(&tenant_res, SCHEDULE_ADMINISTER).await?;
					let duties =
						duty_repo::list(access.tx.as_mut(), &tenant, duty_repo::Filter::Tenant)
							.await?;
					let halted: Vec<_> = duties
						.into_iter()
						.filter(|d| d.halt == Some(Halt::RequesterLeft))
						.filter(|d| {
							d.successor.as_deref() == Some(viewer.as_str()) || administers_duties
						})
						.collect();
					if !halted.is_empty() {
						let thread_ids: Vec<Uuid> = halted.iter().map(|d| d.thread_id).collect();
						let tn_rows = native::query(
							&Query::select()
								.columns(["id", "node"].map(Alias::new))
								.from(Alias::new("threads"))
								.and_where(Expr::col("tenant").eq(tenant.clone()))
								.and_where(
									Expr::col("id").is_in(thread_ids.into_iter().map(Expr::value)),
								)
								.to_string(PostgresQueryBuilder),
						)
						.fetch_all(&mut **access.tx)
						.await?;
						let mut thread_nodes: BTreeMap<Uuid, String> = BTreeMap::new();
						for row in tn_rows {
							thread_nodes.insert(row.try_get("id")?, row.try_get("node")?);
						}
						for duty in halted {
							let Some(node) = thread_nodes.get(&duty.thread_id).cloned() else {
								continue;
							};
							if !allowed_nodes.contains(&node) {
								continue;
							}
							let since = duty.halted_at.unwrap_or(duty.updated_at);
							items.push(AidashDecisionItem {
								id: duty.id,
								kind: "duty_takeover".to_owned(),
								node: Some(node),
								card_thread_id: Some(duty.thread_id),
								card_number: None,
								waiting_since: since.to_rfc3339(),
								waiting_seconds: (now - since).num_seconds().max(0),
								link: format!("/settings?view=schedules&duty={}", duty.id),
							});
						}
					}
				}

				filter_sort_page(items, &params)
			})
		},
	)
	.await
}

async fn visible_budgets(
	access: &mut Access,
	readable: &[LocalNodeInfo],
	node_scoped: bool,
) -> Result<Vec<AidashBudgetStandingItem>> {
	use aidash_domain::budgets::Scope;
	let tenant = access.identity.tenant.clone();
	let viewer = access.identity.subject.clone();
	let now = Utc::now();
	let tenant_res = access.resource("tenant", &tenant, json!({}));
	let budget_admin = access.decide(&tenant_res, BUDGET_MANAGE).await?;
	let readable_names: BTreeSet<String> = readable
		.iter()
		.map(|n| n.name.as_str().to_owned())
		.collect();
	let all = budget_repo::list(access.tx.as_mut(), &tenant).await?;

	// Cache duty -> (requester, thread_node) lookups for Duty-scoped budgets.
	let mut duty_cache: BTreeMap<Uuid, Option<(String, Option<String>)>> = BTreeMap::new();
	let mut node_admin_cache: BTreeMap<String, bool> = BTreeMap::new();

	let mut out = Vec::new();
	for budget in all {
		let allowed = match &budget.definition.scope {
			Scope::Tenant => !node_scoped && budget_admin,
			Scope::Person { subject } => !node_scoped && (budget_admin || subject == &viewer),
			Scope::Node { node } => {
				if !readable_names.contains(node) {
					false
				} else if budget_admin {
					true
				} else {
					let is_admin = match node_admin_cache.get(node).copied() {
						Some(v) => v,
						None => {
							let v = match node_repo::get_live(access.tx.as_mut(), &tenant, node)
								.await
							{
								Ok(found) => {
									let attrs =
										node_repo::policy_attributes(&found.label, found.default);
									let res = access.resource("node", node, attrs);
									access.decide(&res, NODE_ADMINISTER).await?
								}
								Err(Error::NotFound(_)) => false,
								Err(err) => return Err(err),
							};
							node_admin_cache.insert(node.clone(), v);
							v
						}
					};
					is_admin
				}
			}
			Scope::Duty { duty_id } => {
				let info = match duty_cache.get(duty_id).cloned() {
					Some(cached) => cached,
					None => {
						let loaded =
							duty_repo::load(access.tx.as_mut(), &tenant, *duty_id, false).await?;
						let pair = match loaded {
							Some(d) => {
								let node: Option<String> = native::query_scalar(
									&Query::select()
										.column(Alias::new("node"))
										.from(Alias::new("threads"))
										.and_where(Expr::col("tenant").eq(tenant.clone()))
										.and_where(Expr::col("id").eq(Expr::value(d.thread_id)))
										.to_string(PostgresQueryBuilder),
								)
								.scalar_optional(&mut **access.tx)
								.await?
								.flatten();
								Some((d.requester, node))
							}
							None => None,
						};
						duty_cache.insert(*duty_id, pair.clone());
						pair
					}
				};
				match info {
					Some((requester, Some(duty_node))) => {
						readable_names.contains(&duty_node) && (budget_admin || requester == viewer)
					}
					Some((requester, None)) => {
						!node_scoped && (budget_admin || requester == viewer)
					}
					None => false,
				}
			}
		};
		if !allowed {
			continue;
		}
		let (spent, unpriced) = budget_repo::spent(access.tx.as_mut(), &budget, now).await?;
		let (scope_kind, scope_ref) = match &budget.definition.scope {
			Scope::Tenant => ("tenant", tenant.clone()),
			Scope::Node { node } => ("node", node.clone()),
			Scope::Person { subject } => ("person", subject.clone()),
			Scope::Duty { duty_id } => ("duty", duty_id.to_string()),
		};
		let standing = match budget.definition.standing(spent) {
			aidash_domain::budgets::Standing::Under => "under",
			aidash_domain::budgets::Standing::Soft => "soft",
			aidash_domain::budgets::Standing::Hard => "hard",
		};
		out.push(AidashBudgetStandingItem {
			id: budget.id,
			scope_kind: scope_kind.to_owned(),
			scope_ref,
			period: format!("{:?}", budget.definition.period).to_lowercase(),
			soft_limit_nanocredits: budget.definition.soft_limit_nanocredits,
			hard_limit_nanocredits: budget.definition.hard_limit_nanocredits,
			spent_nanocredits: spent,
			unpriced_calls: unpriced,
			standing: standing.to_owned(),
			window_start: budget
				.definition
				.period
				.window_start(budget.created_at, now)
				.to_rfc3339(),
			next_reset: budget
				.definition
				.period
				.next_reset(now)
				.map(|dt| dt.to_rfc3339()),
		});
	}
	Ok(out)
}

fn is_node_scoped(scope: &AppCallerScope, requested_node: Option<&str>) -> bool {
	requested_node.is_some() || matches!(scope.placement, Some(PlacementScope::Node { .. }))
}

/// Lists spend and Budget standing within the viewer's view (`aidash:spend`).
pub async fn list_spend(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	params: &AidashQueryParams,
) -> Result<TypedPage<AidashBudgetStandingItem>> {
	let node_scoped = is_node_scoped(scope, params.node.as_deref());
	let params = params.clone();
	run_aidash_gate(
		f,
		identity,
		scope,
		AidashDataKind::Spend,
		params.node.as_deref(),
		|access, readable| {
			let params = params.clone();
			Box::pin(async move {
				let items = visible_budgets(access, readable, node_scoped).await?;
				filter_sort_page(items, &params)
			})
		},
	)
	.await
}

/// Returns strictly allowlisted viewer, Tenant, Node, and Budget settings (`aidash:settings`).
/// Never exposes policies, credentials, secrets, identity settings, connections, instructions, or audit logs.
pub async fn get_settings(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	requested_node: Option<&str>,
	request_locale: Option<&str>,
) -> Result<AidashSettingsResult> {
	let locale = request_locale.map(str::to_owned);
	let node_scoped = is_node_scoped(scope, requested_node);
	run_aidash_gate(
		f,
		identity,
		scope,
		AidashDataKind::Settings,
		requested_node,
		|access, readable| {
			Box::pin(async move {
				let tenant = access.identity.tenant.clone();
				let viewer = access.identity.subject.clone();
				let tenant_label: Option<String> = native::query_scalar(
					&Query::select()
						.column(Alias::new("label"))
						.from(Alias::new("tenants"))
						.and_where(Expr::col("name").eq(tenant.clone()))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **access.tx)
				.await?
				.flatten();
				let identity_row = native::query(
					&Query::select()
						.expr_as(
							Expr::col((Alias::new("i"), Alias::new("id"))),
							Alias::new("id"),
						)
						.expr_as(
							Expr::col((Alias::new("i"), Alias::new("display_name"))),
							Alias::new("display_name"),
						)
						.expr_as(
							Expr::col((Alias::new("i"), Alias::new("display_erased_at"))),
							Alias::new("display_erased_at"),
						)
						.from_as(Alias::new("dashboard_mappings"), Alias::new("m"))
						.join(
							JoinType::InnerJoin,
							TableRef::table_alias(
								Alias::new("dashboard_identities"),
								Alias::new("i"),
							),
							Expr::col((Alias::new("i"), Alias::new("id")))
								.equals((Alias::new("m"), Alias::new("identity_id"))),
						)
						.and_where(
							Expr::col((Alias::new("m"), Alias::new("tenant"))).eq(tenant.clone()),
						)
						.and_where(
							Expr::col((Alias::new("m"), Alias::new("subject"))).eq(viewer.clone()),
						)
						.and_where(Expr::col((Alias::new("m"), Alias::new("enabled"))).eq(true))
						.and_where(
							Expr::col((Alias::new("i"), Alias::new("disabled_at"))).is_null(),
						)
						.order_by((Alias::new("m"), Alias::new("created_at")), Order::Asc)
						.limit(1)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **access.tx)
				.await?;
				let (identity_id, display_name) = match identity_row {
					Some(row) => {
						let id: Uuid = row.try_get("id")?;
						let erased: Option<DateTime<Utc>> = row.try_get("display_erased_at")?;
						let name = if erased.is_some() {
							None
						} else {
							row.try_get("display_name")?
						};
						(Some(id), name)
					}
					None => (None, None),
				};
				let tenant_tz_stored = crate::apps::identity::repositories::time_zones::tenant(
					&mut **access.tx,
					&tenant,
				)
				.await?;
				let own_tz_stored = match identity_id {
					Some(id) => {
						crate::apps::identity::repositories::time_zones::person(
							&mut **access.tx,
							id,
						)
						.await?
					}
					None => None,
				};
				let tenant_tz = aidash_domain::identity::time_zones::tenant_default(
					tenant_tz_stored.as_deref(),
				)
				.to_owned();
				let viewer_tz = aidash_domain::identity::time_zones::effective(
					own_tz_stored.as_deref(),
					tenant_tz_stored.as_deref(),
				)
				.to_owned();
				let nodes: Vec<AidashSettingsNode> = readable
					.iter()
					.map(|node| AidashSettingsNode {
						name: node.name.as_str().to_owned(),
						label: node.label.clone(),
						is_default: node.is_default,
						default_time_zone: tenant_tz.clone(),
					})
					.collect();
				let budgets: Vec<AidashSettingsBudget> =
					visible_budgets(access, readable, node_scoped)
						.await?
						.into_iter()
						.map(|b| AidashSettingsBudget {
							id: b.id,
							scope_kind: b.scope_kind,
							scope_ref: b.scope_ref,
							period: b.period,
							soft_limit_nanocredits: b.soft_limit_nanocredits,
							hard_limit_nanocredits: b.hard_limit_nanocredits,
							standing: b.standing,
						})
						.collect();
				Ok(AidashSettingsResult {
					viewer: AidashSettingsViewer {
						subject: viewer,
						display_name,
						time_zone: viewer_tz,
						locale,
					},
					tenant: AidashSettingsTenant {
						name: tenant,
						label: tenant_label,
						default_time_zone: tenant_tz,
					},
					nodes,
					budgets,
				})
			})
		},
	)
	.await
}

/// View of one bell notification addressed to the signed-in person.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppNotificationView {
	pub id: Uuid,
	pub node: Option<String>,
	pub title: String,
	pub body: String,
	pub link: Option<String>,
	pub source_kind: String,
	pub created_at: DateTime<Utc>,
	pub read_at: Option<DateTime<Utc>>,
}

/// Sends a notification strictly to the acting person (`notify`, no recipient param; #1866 d13).
pub async fn send_notification(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	title: &str,
	body: &str,
	link: Option<&str>,
) -> Result<AppNotificationView> {
	let trimmed_title = title.trim();
	validate_notification_text(trimmed_title, body)?;
	let validated_link = match link {
		Some(raw) => Some(validate_notification_link(raw)?),
		None => None,
	};
	let mut access = open_app_access(&f.store, identity).await?;
	let tenant = access.identity.tenant.clone();
	let recipient = access.identity.subject.clone();
	let policy_revision = access.snapshot.revision;
	if scope.require_notify().is_err() {
		let _ = access.finish::<()>(Err(Error::Forbidden)).await;
		audit_denial(
			&f.store,
			&tenant,
			policy_revision,
			&recipient,
			scope.app_version_id,
			"notify",
			"*",
			"undeclared_effect",
		)
		.await;
		return Err(Error::Forbidden);
	}
	let id = Uuid::now_v7();
	let now = Utc::now();
	let node = scope.placement.as_ref().and_then(|p| match p {
		PlacementScope::Node { node, .. } => Some(node.as_str().to_owned()),
		PlacementScope::Tenant { .. } => None,
	});
	let source_kind = match scope.caller_kind {
		AppCallerKind::BrowserSession => "browser_session",
		AppCallerKind::ViewerToken => "viewer_token",
		AppCallerKind::ScriptRun => "script_run",
		AppCallerKind::InlineScript => "inline_script",
	};
	let placement_id = scope.placement.as_ref().and_then(|p| p.placement_id());
	let (sql, values) = Query::insert()
		.into_table(Alias::new("app_notifications"))
		.columns(
			[
				"id",
				"tenant",
				"recipient",
				"node",
				"title",
				"body",
				"link",
				"source_kind",
				"app_version_id",
				"placement_id",
				"run_id",
				"duty_id",
				"created_at",
				"read_at",
			]
			.map(Alias::new),
		)
		.values_panic([
			IntoValue::into_value(id),
			IntoValue::into_value(tenant.as_str()),
			IntoValue::into_value(recipient.as_str()),
			IntoValue::into_value(node.clone()),
			IntoValue::into_value(trimmed_title),
			IntoValue::into_value(body),
			IntoValue::into_value(validated_link.clone()),
			IntoValue::into_value(source_kind),
			IntoValue::into_value(scope.app_version_id),
			IntoValue::into_value(placement_id),
			IntoValue::into_value(scope.run_id),
			IntoValue::into_value(scope.duty_id),
			IntoValue::into_value(now),
			IntoValue::into_value(Option::<DateTime<Utc>>::None),
		])
		.build(PostgresQueryBuilder);
	let result = access
		.tx
		.execute(&sql, convert_values(values))
		.await
		.map_err(framework)
		.map(|_| AppNotificationView {
			id,
			node,
			title: trimmed_title.to_owned(),
			body: body.to_owned(),
			link: validated_link,
			source_kind: source_kind.to_owned(),
			created_at: now,
			read_at: None,
		});
	access.finish(result).await
}

/// Ensures bell-inbox queries and mutations are restricted to interactive browser sessions.
pub async fn require_browser_session(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	op: &str,
) -> Result<()> {
	if scope.caller_kind == AppCallerKind::BrowserSession {
		return Ok(());
	}
	let policy_revision = match open_app_access(&f.store, identity).await {
		Ok(access) => {
			let rev = access.snapshot.revision;
			let _ = access.finish(Ok(())).await;
			rev
		}
		Err(_) => 0,
	};
	audit_denial(
		&f.store,
		&identity.tenant,
		policy_revision,
		&identity.subject,
		scope.app_version_id,
		op,
		"*",
		"browser_session_only",
	)
	.await;
	Err(Error::Forbidden)
}

/// Lists notifications addressed strictly to the acting person, newest first.
pub async fn list_my_notifications(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	limit: Option<usize>,
) -> Result<Vec<AppNotificationView>> {
	require_browser_session(f, identity, scope, "myNotifications").await?;
	let mut access = open_app_access(&f.store, identity).await?;
	let tenant = access.identity.tenant.clone();
	let recipient = access.identity.subject.clone();
	let limit = limit.unwrap_or(50).clamp(1, 100) as u64;
	let rows = native::query(
		&Query::select()
			.columns(
				[
					"id",
					"node",
					"title",
					"body",
					"link",
					"source_kind",
					"created_at",
					"read_at",
				]
				.map(Alias::new),
			)
			.from(Alias::new("app_notifications"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("recipient").eq(recipient))
			.order_by(Alias::new("created_at"), Order::Desc)
			.limit(limit)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await;
	let result = rows.and_then(|rows| {
		rows.into_iter()
			.map(|row| {
				Ok(AppNotificationView {
					id: row.try_get("id")?,
					node: row.try_get("node")?,
					title: row.try_get("title")?,
					body: row.try_get("body")?,
					link: row.try_get("link")?,
					source_kind: row.try_get("source_kind")?,
					created_at: row.try_get("created_at")?,
					read_at: row.try_get("read_at")?,
				})
			})
			.collect::<Result<Vec<_>>>()
	});
	access.finish(result).await
}

/// Marks a notification addressed to the acting person as read.
pub async fn mark_notification_read(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	id: Uuid,
) -> Result<bool> {
	require_browser_session(f, identity, scope, "markNotificationRead").await?;
	let mut access = open_app_access(&f.store, identity).await?;
	let tenant = access.identity.tenant.clone();
	let recipient = access.identity.subject.clone();
	let now = Utc::now();
	let (sql, values) = Query::update()
		.table(Alias::new("app_notifications"))
		.value(Alias::new("read_at"), Expr::value(now))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("recipient").eq(recipient))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.and_where(Expr::col("read_at").is_null())
		.build(PostgresQueryBuilder);
	let result = access
		.tx
		.execute(&sql, convert_values(values))
		.await
		.map_err(framework)
		.map(|affected| affected.rows_affected > 0);
	access.finish(result).await
}

/// Resolves the single Run recorded in a Record Version's provenance directly by ID (#1866 d11).
/// Refuses with `Error::Forbidden` if `aidash:runs` is undeclared (Decision 6).
pub async fn load_run_for_version(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	run_id: Uuid,
) -> Result<Option<AidashRunItem>> {
	let caller_run_id = scope.run_id;
	let mut access = open_app_access(&f.store, identity).await?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let policy_revision = access.snapshot.revision;
	if scope.require_aidash(AidashDataKind::Runs).is_err() {
		let _ = access.finish::<()>(Err(Error::Forbidden)).await;
		audit_denial(
			&f.store,
			&tenant,
			policy_revision,
			&subject,
			scope.app_version_id,
			AidashDataKind::Runs.as_str(),
			"*",
			"undeclared_effect",
		)
		.await;
		return Err(Error::Forbidden);
	}
	let result = async {
		let run_sql = Query::select()
			.columns(
				crate::database::RUN_METADATA_COLUMNS
					.iter()
					.copied()
					.map(Alias::new),
			)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("tenant").eq(tenant.clone()))
			.and_where(Expr::col("id").eq(Expr::value(run_id)))
			.to_string(PostgresQueryBuilder);
		let Some(run): Option<RunMetadata> = crate::database::query_as(&run_sql)
			.fetch_optional(&mut **access.tx)
			.await?
		else {
			return Ok(None);
		};
		if scope.require_node(&run.node).is_err() {
			return Ok(None);
		}
		let node_res = match access.node_resource(&run.node).await {
			Ok(res) => res,
			Err(Error::NotFound(_)) => return Ok(None),
			Err(err) => return Err(err),
		};
		if !access.decide(&node_res, NODE_READ).await? {
			return Ok(None);
		}
		if !access.allowed(run.thread_id, "thread.read").await? {
			return Ok(None);
		}
		if !access.run_visible(&run).await? {
			return Ok(None);
		}
		record_app_read(
			access.tx.as_mut(),
			&tenant,
			policy_revision,
			&subject,
			scope.app_version_id,
			AidashDataKind::Runs.as_str(),
			run.node.as_str(),
			true,
			None,
		)
		.await?;
		let started_at: DateTime<Utc> = native::query_scalar(
			&Query::select()
				.column(Alias::new("created_at"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("tenant").eq(tenant.clone()))
				.and_where(Expr::col("id").eq(Expr::value(run.id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **access.tx)
		.await?
		.flatten()
		.unwrap_or(run.updated_at);
		let (costs, mut outputs_by_run) =
			load_run_costs_and_outputs(&mut access, &tenant, &[run.id]).await?;
		let outputs_visible = access.run_reads_visible(run.id).await?;
		let (cost_nanocredits, unpriced_calls) = costs.get(&run.id).copied().unwrap_or((0, 0));
		let outputs = outputs_by_run.remove(&run.id).unwrap_or_default();
		if let Some(caller_run_id) = caller_run_id {
			record_run_aidash_read(
				access.tx.as_mut(),
				&tenant,
				caller_run_id,
				Some(run.node.as_str()),
				AidashDataKind::Runs.as_str(),
			)
			.await?;
			AuthorizationRunRead::record_sources(
				access.tx.as_mut(),
				caller_run_id,
				run.thread_id,
				&[("run".to_owned(), run.id)],
			)
			.await?;
		}
		Ok(Some(build_run_item(
			&run,
			started_at,
			cost_nanocredits,
			unpriced_calls,
			outputs_visible,
			outputs,
		)))
	}
	.await;
	match result {
		Ok(val) => access.finish(Ok(val)).await,
		Err(err) => {
			let _ = access
				.finish::<()>(Err(Error::Invalid("aborted".into())))
				.await;
			Err(err)
		}
	}
}

/// Resolves exact Drive Versions referenced in a Record Version's evidence list (#1866 d11).
/// Queries `drive_versions JOIN drives` directly by ID (no 100-version cap and no cross-Drive collision).
/// Refuses with `Error::Forbidden` if `aidash:drive` is undeclared (Decision 6).
pub async fn load_evidence_drive_versions(
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	node: &str,
	evidence: &[EvidenceRef],
) -> Result<Vec<AidashDriveVersionItem>> {
	let node_name = NodeName::parse(node)?;
	let caller_run_id = scope.run_id;
	let mut access = open_app_access(&f.store, identity).await?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let policy_revision = access.snapshot.revision;
	if scope.require_aidash(AidashDataKind::Drive).is_err() {
		let _ = access.finish::<()>(Err(Error::Forbidden)).await;
		audit_denial(
			&f.store,
			&tenant,
			policy_revision,
			&subject,
			scope.app_version_id,
			AidashDataKind::Drive.as_str(),
			node_name.as_str(),
			"undeclared_effect",
		)
		.await;
		return Err(Error::Forbidden);
	}
	if scope.require_node(&node_name).is_err() {
		let _ = access.finish::<()>(Err(Error::Forbidden)).await;
		audit_denial(
			&f.store,
			&tenant,
			policy_revision,
			&subject,
			scope.app_version_id,
			AidashDataKind::Drive.as_str(),
			node_name.as_str(),
			"placement_scope",
		)
		.await;
		return Err(Error::Forbidden);
	}
	let ids: Vec<Uuid> = evidence
		.iter()
		.filter_map(|e| match e {
			EvidenceRef::DriveVersion { drive_version_id } => Some(*drive_version_id),
			_ => None,
		})
		.collect();
	if ids.is_empty() {
		let _ = access.finish(Ok(())).await;
		return Ok(Vec::new());
	}
	let result = async {
		let node_res = match access.node_resource(&node_name).await {
			Ok(res) => res,
			Err(Error::NotFound(_)) => return Ok(Vec::new()),
			Err(err) => return Err(err),
		};
		if !access.decide(&node_res, NODE_READ).await? {
			return Ok(Vec::new());
		}
		record_app_read(
			access.tx.as_mut(),
			&tenant,
			policy_revision,
			&subject,
			scope.app_version_id,
			AidashDataKind::Drive.as_str(),
			node_name.as_str(),
			true,
			None,
		)
		.await?;
		let rows = native::query(
			&Query::select()
				.expr_as(
					Expr::col((Alias::new("v"), Alias::new("id"))),
					Alias::new("id"),
				)
				.expr_as(
					Expr::col((Alias::new("v"), Alias::new("drive_id"))),
					Alias::new("drive_id"),
				)
				.expr_as(
					Expr::col((Alias::new("d"), Alias::new("node"))),
					Alias::new("node"),
				)
				.expr_as(
					Expr::col((Alias::new("v"), Alias::new("version"))),
					Alias::new("version"),
				)
				.expr_as(
					Expr::col((Alias::new("v"), Alias::new("author"))),
					Alias::new("author"),
				)
				.expr_as(
					Expr::col((Alias::new("v"), Alias::new("task_id"))),
					Alias::new("task_id"),
				)
				.expr_as(
					Expr::col((Alias::new("v"), Alias::new("created_at"))),
					Alias::new("created_at"),
				)
				.from_as(Alias::new("drive_versions"), Alias::new("v"))
				.join(
					JoinType::InnerJoin,
					TableRef::table_alias(Alias::new("drives"), Alias::new("d")),
					Expr::col((Alias::new("d"), Alias::new("id")))
						.equals((Alias::new("v"), Alias::new("drive_id")))
						.and(
							Expr::col((Alias::new("d"), Alias::new("tenant")))
								.equals((Alias::new("v"), Alias::new("tenant"))),
						),
				)
				.and_where(Expr::col((Alias::new("v"), Alias::new("tenant"))).eq(tenant.clone()))
				.and_where(Expr::col((Alias::new("d"), Alias::new("node"))).eq(node_name.as_str()))
				.and_where(
					Expr::col((Alias::new("v"), Alias::new("id")))
						.is_in(ids.into_iter().map(Expr::value)),
				)
				.order_by((Alias::new("v"), Alias::new("version")), Order::Desc)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **access.tx)
		.await?;
		let mut out = Vec::new();
		for row in rows {
			let drive_id: Uuid = row.try_get("drive_id")?;
			let vnum: i64 = row.try_get("version")?;
			if !drive_repo::producer_readable(&mut access, &tenant, drive_id, vnum).await? {
				continue;
			}
			let created_at: DateTime<Utc> = row.try_get("created_at")?;
			out.push(AidashDriveVersionItem {
				id: row.try_get("id")?,
				drive_id,
				node: row.try_get("node")?,
				version: vnum,
				author: row.try_get("author")?,
				task_id: row.try_get("task_id")?,
				created_at: created_at.to_rfc3339(),
			});
		}
		if let Some(run_id) = caller_run_id
			&& !out.is_empty()
		{
			record_run_aidash_read(
				access.tx.as_mut(),
				&tenant,
				run_id,
				Some(node_name.as_str()),
				AidashDataKind::Drive.as_str(),
			)
			.await?;
		}
		Ok(out)
	}
	.await;
	match result {
		Ok(val) => access.finish(Ok(val)).await,
		Err(err) => {
			let _ = access
				.finish::<()>(Err(Error::Invalid("aborted".into())))
				.await;
			Err(err)
		}
	}
}
