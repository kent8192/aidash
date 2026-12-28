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
//!    including `drive_run_reads` (projected as `"drive_file"` by `AuthorizationRunRead::for_run`).
use super::aidash_audit::{AppSource, record_app_read, record_run_aidash_read, record_source};
use super::aidash_models::AppNotificationRow;
use super::data_flows::open_app_output;
use super::framework;
use super::service::{begin_app_access, open_app_access};
use crate::{
	Error, Result,
	apps::{
		drives::repository as drive_repo,
		execution::{
			capabilities::services::{approvals as cap_approvals, records::Record as CapRecord},
			repositories::settlement,
		},
		identity::{
			repositories::{budgets as budget_repo, catalog_requests, nodes as node_repo},
			services::{policies::PendingReviews, run_inputs::record_reads},
		},
		registry::{repositories::script_tools, services::script_calls::DUTY_CALLER},
		workspaces::{
			models::{Task as TaskRecord, Thread},
			repositories::{duties as duty_repo, kanban, reports, topology_history},
		},
	},
	authorization::{access::Access, identity::SubjectIdentity},
	database::native,
	federation::Federation,
	store::Store,
};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::{
	RunMetadata, Task,
	app_api::{
		AidashDataKind, AppCallerKind, AppCallerScope, DeclaredEffect, flows::FlowDestination,
		validate_notification_link, validate_notification_text,
	},
	collections::{
		DEFAULT_PAGE_LIMIT, EvidenceRef, FieldValueType, FilterExpr, SortDirection, SortSpec,
		extract_path, matches_filter,
	},
	duties::{Halt, Trigger as DutyTrigger},
	goal::{Verdict, VerdictRecord},
	identity::{
		tenancy::TENANT_UPDATE,
		tenant_administration::{
			BUDGET_MANAGE, NODE_ADMINISTER, NODE_READ, NODE_USE, SCHEDULE_ADMINISTER,
		},
	},
	nodes::NodeName,
	provenance::{Content, ContentKind},
	registry::Entry as RegistryEntry,
	settlement::{ForbiddenReason, ReportSnapshot},
	threads::kanban::Column,
};
use chrono::{DateTime, SubsecRound, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model as _, execution::convert_values};
use reinhardt::query::{
	Alias, ColumnRef, Condition, Expr, ExprTrait, IntoValue, JoinType, OnConflict, Order,
	PostgresQueryBuilder, Query, QueryStatementBuilder, TableRef,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// A page is bounded independently of the total number of accessible rows.
/// The GraphQL transport also enforces MAX_VALUE_BYTES on the encoded result.
pub(super) const MAX_METADATA_PAGE: usize = 1000;
const HISTORY_BATCH: usize = DEFAULT_PAGE_LIMIT;

/// Persists a denial row in an isolated transaction so caller rollback never drops it (#1866 d15).
#[allow(clippy::too_many_arguments)]
pub async fn audit_denial(
	outside: &mut aidash_application::OutsideTx,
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
		.atomic_with(outside, &tenancy, async |tx| {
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

/// [`audit_denial`] under the policy revision that holds now.
pub async fn audit_refusal(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	identity: &SubjectIdentity,
	app_version_id: Option<Uuid>,
	(kind, node): (&str, &str),
	reason: &str,
) {
	let policy_revision = match crate::database::native::Open::with(outside, async |opening| {
		begin_app_access(&opening, store, identity).await
	})
	.await
	{
		Ok(access) => {
			let revision = access.snapshot.revision;
			let _ = access.finish(Ok(())).await;
			revision
		}
		Err(_) => {
			if !outside.is_usable() {
				return;
			}
			0
		}
	};
	audit_denial(
		outside,
		store,
		&identity.tenant,
		policy_revision,
		&identity.subject,
		app_version_id,
		kind,
		node,
		reason,
	)
	.await;
}

/// Records a Drive entry read dependency in `drive_run_reads` (projected as
/// `"drive_file"` by `AuthorizationRunRead::for_run`) so single-file privacy
/// or producer withdrawal hides the calling Run's outputs (#1866 d4, d14).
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
	let thread_id = thread_id.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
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
	Ok(())
}

/// Common query parameters mirroring Records search vocabulary (#1866 d8).
#[derive(Debug, Clone, Default)]
pub struct AidashQueryParams {
	pub include_total: bool,
	pub include_items: bool,
	/// Every Task of the Tenant or a refusal (`coverage: COMPLETE`).
	pub complete: bool,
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
	/// The Task only runs a script, or only holds the one a Duty started: it is
	/// how a Router, a Watcher or a tool works, no work of its own.
	pub runs_script: bool,
	/// The latest judgment of the Goal it has now; None while nothing judged it.
	pub goal_judgment: Option<Verdict>,
	/// When it was settled as completed; None for any other Task, and for one
	/// whose result still waits for its wave.
	pub completed_at: Option<String>,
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
	pub trigger_id: Option<Uuid>,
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
	direction: SortDirection,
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
	let ord = match (extract_key(a, value_type), extract_key(b, value_type)) {
		(Some(TypedKey::Text(x)), Some(TypedKey::Text(y))) => x.cmp(&y),
		(Some(TypedKey::Integer(x)), Some(TypedKey::Integer(y))) => x.cmp(&y),
		(Some(TypedKey::Number(x)), Some(TypedKey::Number(y))) => x.total_cmp(&y),
		(Some(TypedKey::Boolean(x)), Some(TypedKey::Boolean(y))) => x.cmp(&y),
		(Some(TypedKey::Datetime(x)), Some(TypedKey::Datetime(y))) => x.cmp(&y),
		(Some(_), None) => return Ordering::Less,
		(None, Some(_)) => return Ordering::Greater,
		_ => Ordering::Equal,
	};
	if direction == SortDirection::Desc {
		ord.reverse()
	} else {
		ord
	}
}

fn filter_sort_page<T: Serialize>(
	items: Vec<T>,
	params: &AidashQueryParams,
) -> Result<TypedPage<T>> {
	Ok(page_with_sources(items, params, |_| ())?.0)
}

/// A selected total depends on every match. Without it, only the selected
/// items on this page contribute to the response.
fn page_with_sources<T: Serialize, K>(
	items: Vec<T>,
	params: &AidashQueryParams,
	source: impl Fn(&T) -> K,
) -> Result<(TypedPage<T>, Vec<K>)> {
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
				let ord = compare_typed_values(va, vb, spec.value_type, spec.direction);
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
		.min(MAX_METADATA_PAGE);
	let offset = params.offset.unwrap_or(0);
	let sources = if params.include_total {
		paired.iter().map(|(item, _)| source(item)).collect()
	} else if params.include_items {
		paired
			.iter()
			.skip(offset)
			.take(limit)
			.map(|(item, _)| source(item))
			.collect()
	} else {
		vec![]
	};
	let paged = paired
		.into_iter()
		.skip(offset)
		.take(limit)
		.map(|(item, _)| item)
		.collect();
	Ok((
		TypedPage {
			items: paged,
			total,
			limit,
			offset,
		},
		sources,
	))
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

/// Every local Node of the Tenant.
pub(super) async fn local_nodes(access: &mut Access) -> Result<BTreeSet<NodeName>> {
	Ok(load_local_nodes(access)
		.await?
		.into_iter()
		.map(|node| node.name)
		.collect())
}

/// Says that something is hidden or not approved, but neither what nor how much.
fn not_everything() -> Error {
	Error::Unprocessable(
		"not every Task of the Tenant can be read here, so nothing about all of them is given"
			.into(),
	)
}

/// Refuses unless this person reads every Node, Thread and Task of the Tenant now.
pub(super) async fn require_every_task(access: &mut Access) -> Result<()> {
	for node in local_nodes(access).await? {
		let resource = access.node_resource(&node).await?;
		if !access.decide(&resource, NODE_READ).await? {
			return Err(not_everything());
		}
	}
	let tenant = access.identity.tenant.clone();
	let found = Thread::objects()
		.filter(Thread::field_tenant().eq(tenant.clone()))
		.filter(Thread::field_deleted_at().is_null())
		.all_with_executor(&mut **access.tx)
		.await
		.map_err(framework)?;
	let mut threads = BTreeSet::new();
	for thread in found {
		if !access.allowed(thread.id, "thread.read").await? {
			return Err(not_everything());
		}
		threads.insert(thread.id);
	}
	if threads.is_empty() {
		return Ok(());
	}
	let tasks: Vec<Task> = crate::database::query_as(
		&Query::select()
			.expr(Expr::cust("*"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("thread_id").is_in(threads.into_iter().map(Expr::value)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	for task in &tasks {
		if !access.task_visible(task).await? {
			return Err(not_everything());
		}
	}
	Ok(())
}

/// Records one page of the list of every Task, for each Node it is about. The
/// digest of the list tells pages of one unchanged list from pages of two.
async fn record_task_page(
	access: &mut Access,
	run: Uuid,
	nodes: &[LocalNodeInfo],
	list: &[Uuid],
	params: &AidashQueryParams,
) -> Result<()> {
	let total = list.len();
	let from = params.offset.unwrap_or(0).min(total);
	let to = if params.include_items {
		let limit = params.limit.unwrap_or(DEFAULT_PAGE_LIMIT);
		from.saturating_add(limit.min(MAX_METADATA_PAGE)).min(total)
	} else {
		from
	};
	let digest = aidash_domain::registry::rules::digest(&serde_json::to_value(list)?);
	let tenant = access.identity.tenant.clone();
	for node in nodes {
		record_source(
			access.tx.as_mut(),
			&tenant,
			run,
			Some(node.name.as_str()),
			AidashDataKind::Tasks.as_str(),
			AppSource::TaskPage {
				list: digest.clone(),
				from,
				to,
				total,
			},
		)
		.await?;
	}
	Ok(())
}

/// The Nodes a read is about.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Asked<'a> {
	/// Those the person can read and the caller reaches.
	Readable,
	One(&'a str),
	/// All local Nodes, or a refusal.
	Every,
}

async fn run_aidash_gate<T, Fut>(
	outside: &mut aidash_application::OutsideTx,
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
	let asked = match requested_node {
		Some(node) => Asked::One(node),
		None => Asked::Readable,
	};
	run_aidash_gate_of(outside, f, identity, scope, &[kind], asked, action).await
}

/// [`run_aidash_gate`] for a read that spans several kinds of data. The app must
/// have declared every one of them, and each is audited on its own.
async fn run_aidash_gate_of<T, Fut>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	kinds: &[AidashDataKind],
	asked: Asked<'_>,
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
	let requested_parsed = match asked {
		Asked::One(raw) => Some(NodeName::parse(raw)?),
		Asked::Readable | Asked::Every => None,
	};
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		open_app_access(&opening, &f.store, identity, scope).await
	})
	.await?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let policy_revision = access.snapshot.revision;
	let audit_node = requested_parsed
		.as_ref()
		.map_or("*", |n| n.as_str())
		.to_owned();

	if let Some(kind) = kinds
		.iter()
		.find(|kind| scope.require_aidash(**kind).is_err())
	{
		let _ = access
			.finish::<()>(Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			)))
			.await;
		audit_denial(
			outside,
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
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	let reads = |node: &NodeName| {
		kinds
			.iter()
			.all(|kind| scope.reads_node(node, &DeclaredEffect::Aidash(*kind)))
	};
	if let Some(ref node) = requested_parsed
		&& !reads(node)
	{
		let _ = access
			.finish::<()>(Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			)))
			.await;
		for kind in kinds {
			audit_denial(
				outside,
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
		}
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}

	let local_nodes = load_local_nodes(&mut access).await?;
	let every = local_nodes.len();
	let mut readable = Vec::new();
	let mut denied_requested = false;
	for node in local_nodes {
		if !reads(&node.name) {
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
			for kind in kinds {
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
			}
			readable.push(node);
		} else if requested_parsed.as_ref() == Some(&node.name) {
			denied_requested = true;
		}
	}

	if denied_requested {
		let _ = access
			.finish::<()>(Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			)))
			.await;
		for kind in kinds {
			audit_denial(
				outside,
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
		}
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		));
	}
	if requested_parsed.is_some() && readable.is_empty() {
		let _ = access
			.finish::<()>(Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			)))
			.await;
		for kind in kinds {
			audit_denial(
				outside,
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
		}
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}

	if asked == Asked::Every && readable.len() != every {
		return access.finish(Err(not_everything())).await;
	}

	// A read of every Node records its pages itself.
	if let Some(run_id) = scope.run_id.filter(|_| asked != Asked::Every) {
		for node in &readable {
			for kind in kinds {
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

fn only_everything() -> Error {
	Error::Invalid(
		"coverage COMPLETE is about every Task of the Tenant and takes no node, filter or sort"
			.into(),
	)
}

/// Lists Tasks and Cards across readable in-scope local Nodes (`aidash:tasks`).
/// Reuses exact `thread.read` + `task_visible` authority and `kanban::card_columns`.
/// With `params.complete` it gives every Task of the Tenant or refuses (#1868 d17).
pub async fn list_tasks(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	params: &AidashQueryParams,
) -> Result<TypedPage<AidashTaskItem>> {
	let run_id = scope.run_id;
	let params = params.clone();
	let asked = match params.node.as_deref() {
		Some(_) if params.complete => return Err(only_everything()),
		None if params.complete => Asked::Every,
		Some(node) => Asked::One(node),
		None => Asked::Readable,
	};
	if params.complete && (params.filter.is_some() || !params.sort.is_empty()) {
		return Err(only_everything());
	}
	run_aidash_gate_of(
		outside,
		f,
		identity,
		scope,
		&[AidashDataKind::Tasks],
		asked,
		|access, readable| {
			let params = params.clone();
			Box::pin(async move {
				if readable.is_empty() && !params.complete {
					return filter_sort_page(Vec::new(), &params);
				}
				let tenant = access.identity.tenant.clone();
				let node_names: Vec<String> = readable
					.iter()
					.map(|n| n.name.as_str().to_owned())
					.collect();
				let mut thread_query = Query::select();
				thread_query
					.columns(["id", "node", "title", "card_number"].map(Alias::new))
					.from(Alias::new("threads"))
					.and_where(Expr::col("tenant").eq(tenant.clone()))
					.and_where(Expr::col("deleted_at").is_null());
				if !params.complete {
					thread_query.and_where(
						Expr::col("node").is_in(node_names.iter().cloned().map(Expr::value)),
					);
				}
				let thread_rows = native::query(&thread_query.to_string(PostgresQueryBuilder))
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
						if params.complete {
							return Err(not_everything());
						}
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
					if let Some(run) = run_id.filter(|_| params.complete) {
						record_task_page(access, run, readable, &[], &params).await?;
					}
					return filter_sort_page(Vec::new(), &params);
				}

				// Exact Kanban column parity from `workspaces::repositories::kanban`.
				let mut card_columns: BTreeMap<Uuid, Column> = BTreeMap::new();
				for node in readable {
					let cols = kanban::card_columns(access, node.name.clone()).await?;
					card_columns.extend(cols);
				}

				let thread_ids: Vec<Uuid> = threads.keys().copied().collect();
				let tasks = TaskRecord::objects()
					.filter(TaskRecord::field_tenant().eq(tenant.clone()))
					.filter(TaskRecord::field_thread_id().is_in(thread_ids))
					.order_by(&["-created_at", "id"])
					.all_with_executor(&mut **access.tx)
					.await
					.map_err(framework)?;

				// Match the board's (created_at DESC, id DESC) independently of
				// App pagination. A hidden winner must not transfer its column.
				let mut latest_root_by_thread = BTreeMap::new();
				for task in &tasks {
					if task.parent_id.is_none() {
						let key = (task.created_at, task.id);
						let latest = latest_root_by_thread.entry(task.thread_id).or_insert(key);
						*latest = (*latest).max(key);
					}
				}

				// The settlement knows the end of every Task, also of one whose Run
				// worked at another Deployment or is hidden from this person.
				let completed: Vec<Uuid> = tasks
					.iter()
					.filter(|task| {
						task.status
							== crate::apps::workspaces::models::states::TaskStatus::Completed
					})
					.map(|task| task.id)
					.collect();
				let settled =
					settlement::latest_of_tasks_in(&mut **access.tx, &tenant, &completed).await?;

				let (mut scripted, script_cards) =
					script_tasks(access, &tenant, threads.keys().copied()).await?;
				for task in &tasks {
					if task.parent_id.is_none() && script_cards.contains(&task.thread_id) {
						scripted.insert(task.id);
					}
				}

				let mut verdicts: BTreeMap<Uuid, Vec<VerdictRecord>> = BTreeMap::new();
				let mut visible = Vec::new();
				let mut undated = Vec::new();
				for mut record in tasks {
					let Some(thread) = threads.get(&record.thread_id) else {
						continue;
					};
					let updated_at = record.updated_at;
					if let Some(stored) = record.goal_verdicts.take() {
						verdicts.insert(record.id, serde_json::from_value(stored.0)?);
					}
					let task = Task::from(record);
					if !access.task_visible(&task).await? {
						if params.complete {
							return Err(not_everything());
						}
						continue;
					}
					if updated_at.is_none() {
						undated.push(task.id);
					}
					visible.push((task, thread, updated_at));
				}

				let history = topology_history::legacy_task_times(access, undated).await?;
				let mut items = Vec::with_capacity(visible.len());
				for (task, thread, updated_at) in visible {
					let kanban_column = if task.parent_id.is_none()
						&& latest_root_by_thread.get(&task.thread_id)
							== Some(&(task.created_at, task.id))
					{
						card_columns
							.get(&task.thread_id)
							.map(|col| column_str(*col).to_owned())
					} else {
						None
					};
					let updated_at = updated_at
						.or_else(|| history.get(&task.id).copied())
						.unwrap_or(task.created_at)
						.max(task.created_at);
					// A verdict on an earlier Goal says nothing about this one.
					let goal_judgment = verdicts.get(&task.id).and_then(|records| {
						records
							.iter()
							.rev()
							.find(|record| task.goal.as_deref() == Some(record.goal.as_str()))
							.map(|record| record.judgment.verdict)
					});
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
						runs_script: scripted.contains(&task.id),
						goal_judgment,
						completed_at: settled
							.get(&task.id)
							.filter(|end| end.record.outcome().is_completed())
							.map(|end| end.record.settled_at().to_rfc3339()),
						deadline: None,
						created_at: task.created_at.to_rfc3339(),
						updated_at: updated_at.to_rfc3339(),
					});
				}
				if let Some(run) = run_id.filter(|_| params.complete) {
					let list: Vec<Uuid> = items.iter().map(|item| item.id).collect();
					record_task_page(access, run, readable, &list, &params).await?;
				}
				let (page, sources) = page_with_sources(items, &params, |item| {
					(item.node.clone(), item.thread_id, item.id)
				})?;
				if let Some(run_id) = run_id {
					for (node, thread, id) in sources {
						record_source(
							access.tx.as_mut(),
							&tenant,
							run_id,
							Some(&node),
							"tasks",
							AppSource::Task { id, thread },
						)
						.await?;
						record_reads(
							access.tx.as_mut(),
							run_id,
							thread,
							&[Content::new(ContentKind::Task, id)],
						)
						.await?;
					}
				}
				Ok(page)
			})
		},
	)
	.await
}

/// The Tasks of `threads` that only run a script. A Duty starts its Router or
/// Watcher as a Card of its own, whose root Task waits for the one with the
/// script, so both count. An Agent that calls a Script tool, or that a script
/// asked for, does work.
async fn script_tasks(
	access: &mut Access,
	tenant: &str,
	threads: impl Iterator<Item = Uuid>,
) -> Result<(BTreeSet<Uuid>, BTreeSet<Uuid>)> {
	let (tasks, calls, thread_rows) = (
		Alias::new("tasks"),
		Alias::new("script_tool_invocations"),
		Alias::new("threads"),
	);
	let caller = Expr::col((calls.clone(), Alias::new("caller_kind")));
	let rows = native::query(
		&Query::select()
			.columns(
				["id", "parent_id", "duty_script"].map(|name| (tasks.clone(), Alias::new(name))),
			)
			.column((calls.clone(), Alias::new("caller_kind")))
			.column((thread_rows.clone(), Alias::new("card_thread_id")))
			.from(tasks.clone())
			.join(
				JoinType::InnerJoin,
				thread_rows.clone(),
				Condition::all()
					.add(
						Expr::col((thread_rows.clone(), Alias::new("id")))
							.equals((tasks.clone(), Alias::new("thread_id"))),
					)
					.add(
						Expr::col((thread_rows, Alias::new("tenant")))
							.equals((tasks.clone(), Alias::new("tenant"))),
					),
			)
			.join(
				JoinType::LeftJoin,
				calls.clone(),
				Condition::all()
					.add(
						Expr::col((calls.clone(), Alias::new("task_id")))
							.equals((tasks.clone(), Alias::new("id"))),
					)
					.add(
						Expr::col((calls.clone(), Alias::new("tenant")))
							.equals((tasks.clone(), Alias::new("tenant"))),
					)
					.add(caller.clone().ne(script_tools::AGENT_CALLER)),
			)
			.and_where(Expr::col((tasks.clone(), Alias::new("tenant"))).eq(tenant.to_owned()))
			.and_where(
				Expr::col((tasks.clone(), Alias::new("thread_id"))).is_in(threads.map(Expr::value)),
			)
			.and_where(
				Expr::col((tasks, Alias::new("duty_script")))
					.eq(Expr::value(true))
					.or(caller.is_not_null()),
			)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	let mut found = BTreeSet::new();
	let mut script_cards = BTreeSet::new();
	for row in rows {
		found.insert(row.try_get("id")?);
		let caller: Option<String> = row.try_get("caller_kind")?;
		let of_duty = row.try_get::<bool>("duty_script")? || caller.as_deref() == Some(DUTY_CALLER);
		if of_duty {
			if let Some(root) = row.try_get::<Option<Uuid>>("parent_id")? {
				found.insert(root);
			}
			if let Some(card) = row.try_get::<Option<Uuid>>("card_thread_id")? {
				script_cards.insert(card);
			}
		}
	}
	Ok((found, script_cards))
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
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	params: &AidashQueryParams,
) -> Result<TypedPage<AidashRunItem>> {
	let caller_run_id = scope.run_id;
	let params = params.clone();
	run_aidash_gate(
		outside,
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
					.order_by(Alias::new("id"), Order::Asc)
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
				}
				let (page, sources) = page_with_sources(items, &params, |item| {
					(item.node.clone(), item.thread_id, item.id)
				})?;
				if let Some(caller_run_id) = caller_run_id {
					for (node, thread, id) in sources {
						record_source(
							access.tx.as_mut(),
							&tenant,
							caller_run_id,
							Some(&node),
							"runs",
							AppSource::Thread(thread),
						)
						.await?;
						record_reads(
							access.tx.as_mut(),
							caller_run_id,
							thread,
							&[Content::new(ContentKind::Run, id)],
						)
						.await?;
					}
				}
				Ok(page)
			})
		},
	)
	.await
}

/// The report of one Node (ADR 0253 Section 5.6). It says how Tasks and their
/// Runs stand, so the app must have declared `aidash:tasks` and `aidash:runs`.
/// The viewer's own rights decide every row, as in the Node's own report.
pub async fn work_report(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	node: &str,
) -> Result<ReportSnapshot> {
	let caller_run_id = scope.run_id;
	run_aidash_gate_of(
		outside,
		f,
		identity,
		scope,
		&[AidashDataKind::Tasks, AidashDataKind::Runs],
		Asked::One(node),
		|access, readable| {
			Box::pin(async move {
				let node = readable
					.first()
					.ok_or(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))?;
				access.lists = true;
				let (report, sources) = reports::report(access, node.name.clone()).await?;
				let Some(run_id) = caller_run_id else {
					return Ok(report);
				};
				let tenant = access.identity.tenant.clone();
				if sources.owned {
					let viewer = access.identity.subject.clone();
					record_source(
						access.tx.as_mut(),
						&tenant,
						run_id,
						Some(node.name.as_str()),
						"tasks",
						AppSource::Viewer(viewer),
					)
					.await?;
				}
				let mut threads = BTreeMap::<Uuid, Vec<Content>>::new();
				let mut kinds = BTreeSet::new();
				for (thread, kind, id) in sources.records {
					let content = ContentKind::parse(kind)
						.map(|kind| Content::new(kind, id))
						.ok_or_else(|| Error::Internal(format!("unknown content kind: {kind}")))?;
					threads.entry(thread).or_default().push(content);
					kinds.insert((
						thread,
						if content.kind == ContentKind::Run {
							"runs"
						} else {
							"tasks"
						},
					));
				}
				// A team's queue has no row of its own to read again.
				kinds.extend(sources.threads.into_iter().map(|thread| (thread, "tasks")));
				for (thread, request) in sources.requests {
					kinds.insert((thread, "runs"));
					record_source(
						access.tx.as_mut(),
						&tenant,
						run_id,
						Some(node.name.as_str()),
						"runs",
						AppSource::HumanRequest(request),
					)
					.await?;
				}
				for (thread, kind) in kinds {
					record_source(
						access.tx.as_mut(),
						&tenant,
						run_id,
						Some(node.name.as_str()),
						kind,
						AppSource::Thread(thread),
					)
					.await?;
				}
				for (thread, records) in threads {
					record_reads(access.tx.as_mut(), run_id, thread, &records).await?;
				}
				Ok(report)
			})
		},
	)
	.await
}

/// Count the authorized snapshot without loading its files. Only publications
/// produced under a Run need the recursive authorization walk.
async fn readable_snapshot_count(
	access: &mut Access,
	drive: &drive_repo::Drive,
	grant: &drive_repo::Grant,
	query: &mut reinhardt::query::SelectStatement,
) -> Result<(usize, BTreeMap<i64, Uuid>)> {
	let tenant = &grant.tenant;
	let versions = Query::select()
		.column(Alias::new("added_in_version"))
		.from_subquery(query.clone(), Alias::new("snapshot"))
		.to_owned();
	let producers = native::query(
		&Query::select()
			.columns(["version", "run_id"].map(Alias::new))
			.from(Alias::new("drive_versions"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("drive_id").eq(Expr::value(drive.id)))
			.and_where(Expr::col("run_id").is_not_null())
			.and_where(Expr::col("version").in_subquery(versions))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	let mut denied = Vec::<i64>::new();
	let mut visible = BTreeMap::<i64, Uuid>::new();
	for row in producers {
		let run: Uuid = row.try_get("run_id")?;
		if access.run_reads_visible(run).await? {
			visible.insert(row.try_get("version")?, run);
		} else {
			denied.push(row.try_get("version")?);
		}
	}
	if !denied.is_empty() {
		query.and_where(Expr::col("added_in_version").is_not_in(denied));
	}
	let count: i64 = native::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::count(Expr::col("id").into()))
			.from_subquery(query.clone(), Alias::new("readable_snapshot"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await?;
	Ok((
		usize::try_from(count).map_err(|_| Error::Invalid("invalid Drive count".into()))?,
		visible,
	))
}

/// Capture only the private path authority used by this snapshot. Later access
/// to additional files must not make an earlier output disappear.
async fn private_scope(
	access: &mut Access,
	query: &reinhardt::query::SelectStatement,
) -> Result<(Option<String>, bool)> {
	let mut paths = Query::select();
	paths
		.column(Alias::new("path"))
		.from_subquery(query.clone(), Alias::new("readable_paths"))
		.and_where(Expr::col("path").like("private/%"))
		.limit(1);
	let path: Option<String> = native::query_scalar(&paths.to_string(PostgresQueryBuilder))
		.scalar_optional(&mut **access.tx)
		.await?;
	let Some(path) = path else {
		return Ok((None, false));
	};
	let Some(owner) = path
		.strip_prefix("private/")
		.and_then(|tail| tail.split_once('/'))
		.map(|(owner, _)| owner.to_owned())
	else {
		return Ok((None, true));
	};
	let escaped = drive_repo::escape_like(&owner);
	paths.and_where(Expr::col("path").not_like(format!("private/{escaped}/%")));
	let multiple: bool = native::query_scalar(
		&Query::select()
			.expr(Expr::exists(paths))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await?;
	Ok((Some(owner), multiple))
}

pub struct DriveSelection {
	pub files: bool,
	pub versions: bool,
	pub total: bool,
}

/// Lists Drive file metadata and versions across readable in-scope local Nodes (`aidash:drive`).
pub async fn list_drive(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	params: &AidashQueryParams,
	version: Option<i64>,
	selection: DriveSelection,
) -> Result<AidashDriveResult> {
	let caller_run_id = scope.run_id;
	let params = params.clone();
	run_aidash_gate(
		outside,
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
				let limit = params
					.limit
					.unwrap_or(DEFAULT_PAGE_LIMIT)
					.min(MAX_METADATA_PAGE);
				let start = params.offset.unwrap_or_default();
				let mut file_total = 0;
				let mut path = None;
				let direct_filter = match &params.filter {
					None => true,
					Some(FilterExpr::Condition(c))
						if c.field.as_str() == "path"
							&& c.op == aidash_domain::collections::LookupOp::Exact
							&& c.value_type == Some(FieldValueType::Text) =>
					{
						path = c.value.as_ref().and_then(Value::as_str);
						path.is_some()
					}
					_ => false,
				};
				let path_order = match params.sort.as_slice() {
					[] => Some(Order::Asc),
					[spec]
						if readable.len() == 1
							&& spec.field.as_str() == "path"
							&& spec.value_type == FieldValueType::Text =>
					{
						Some(if spec.direction == SortDirection::Desc {
							Order::Desc
						} else {
							Order::Asc
						})
					}
					_ => None,
				};
				let direct = direct_filter && path_order.is_some();
				for node in readable {
					let (drive, grant) = match drive_repo::drive(access, &node.name, false).await {
						Ok(pair) => pair,
						Err(Error::NotFound(_)) | Err(Error::ForbiddenBecause(_)) => continue,
						Err(err) => return Err(err),
					};
					let target_version = version.unwrap_or(drive.head);
					let mut query = match drive_repo::snapshot(&drive, &tenant, target_version) {
						Ok(q) => q,
						Err(Error::NotFound(_)) => continue,
						Err(err) => return Err(err),
					};
					drive_repo::readable(&mut query, &grant);
					if let Some(path) = path {
						query.and_where(Expr::col("path").eq(path.to_owned()));
					}
					let (count, producers) =
						readable_snapshot_count(access, &drive, &grant, &mut query).await?;
					let first_file = file_items.len();
					let scope_query = query.clone();
					let (mut offset, mut remaining) = if direct {
						let offset = start.saturating_sub(file_total);
						file_total += count;
						(
							offset as u64,
							limit
								.saturating_sub(file_items.len())
								.min(count.saturating_sub(offset)),
						)
					} else {
						(0, usize::MAX)
					};
					query
						.order_by(Alias::new("path"), path_order.unwrap_or(Order::Asc))
						.order_by(Alias::new("id"), Order::Asc);
					while remaining > 0 && (selection.files || (!direct && selection.total)) {
						query
							.limit(remaining.min(HISTORY_BATCH) as u64)
							.offset(offset);
						let entries =
							drive_repo::rows::<drive_repo::Entry>(access.tx.as_mut(), &query)
								.await?;
						let count = entries.len();
						for entry in entries {
							let added = entry.file.added_in_version;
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
						if count < HISTORY_BATCH {
							break;
						}
						offset += count as u64;
						remaining = remaining.saturating_sub(count);
					}
					if let Some(run_id) = caller_run_id
						&& selection.total
					{
						let mut scope_query = scope_query;
						let producers: Vec<Uuid> = if direct || params.filter.is_none() {
							producers
								.into_values()
								.collect::<BTreeSet<_>>()
								.into_iter()
								.collect()
						} else {
							let mut matching = Vec::new();
							let mut required = BTreeSet::new();
							for file in &file_items[first_file..] {
								let value = serde_json::to_value(file)?;
								if params
									.filter
									.as_ref()
									.is_some_and(|filter| matches_filter(&value, filter))
								{
									matching.push(file.id);
									if let Some(run) = producers.get(&file.version) {
										required.insert(*run);
									}
								}
							}
							if !matching.is_empty() {
								scope_query.and_where(
									Expr::col("id").is_in(matching.into_iter().map(Expr::value)),
								);
							} else {
								scope_query.and_where(Expr::val(false));
							}
							required.into_iter().collect()
						};
						let (private_owner, requires_admin) =
							private_scope(access, &scope_query).await?;
						// Keep each indexed source small and coalesce repeated publications
						// from one Run. A snapshot without a producer still needs its Drive grant.
						let mut chunks = producers.chunks(32);
						loop {
							let chunk = chunks.next().unwrap_or_default();
							record_source(
								access.tx.as_mut(),
								&tenant,
								run_id,
								Some(&drive.node),
								"drive",
								AppSource::DriveSnapshot {
									id: drive.id,
									version: target_version,
									private_owner: private_owner.clone(),
									requires_admin,
									producers: chunk.to_vec(),
								},
							)
							.await?;
							if chunks.len() == 0 {
								break;
							}
						}
					}
					// A path condition cannot match a Drive Version, which has no path.
					if selection.versions && path.is_none() {
						let take = if direct {
							Some(
								start
									.saturating_add(limit)
									.saturating_sub(version_items.len()),
							)
						} else {
							None
						};
						version_items.extend(
							visible_versions_for_drive(access, &drive, &grant, None, take).await?,
						);
					}
				}
				let page = if direct {
					TypedPage {
						items: file_items,
						total: file_total,
						limit,
						offset: start,
					}
				} else {
					filter_sort_page(file_items, &params)?
				};
				let versions = filter_sort_page(version_items, &params)?.items;
				if let Some(run_id) = caller_run_id {
					for entry in page.items.iter().filter(|_| selection.files) {
						record_drive_entry_read(access.tx.as_mut(), &tenant, run_id, entry.id)
							.await?;
					}
					record_version_reads(access, &tenant, run_id, &versions).await?;
				}
				Ok(AidashDriveResult {
					files: page.items,
					total: page.total,
					limit: page.limit,
					offset: page.offset,
					versions,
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
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	params: &AidashQueryParams,
	include_agents: bool,
) -> Result<AidashPeopleResult> {
	let caller_run_id = scope.run_id;
	let params = params.clone();
	run_aidash_gate(
		outside,
		f,
		identity,
		scope,
		AidashDataKind::People,
		params.node.as_deref(),
		|access, readable| {
			let params = params.clone();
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
					if node_roles.is_empty() {
						continue;
					}
					member_items.push(AidashPersonItem {
						subject,
						display_name,
						avatar_url: None,
						node_roles,
						is_tenant_administrator: is_tenant_admin,
					});
				}

				let nodes = readable
					.iter()
					.map(|n| n.name.as_str().to_owned())
					.collect();
				member_items.sort_by(|a, b| a.subject.cmp(&b.subject));
				let members = filter_sort_page(member_items, &params)?.items;
				let agents = if include_agents {
					filter_sort_page(visible_agents(access, &nodes).await?, &params)?.items
				} else {
					Vec::new()
				};
				if let Some(run) = caller_run_id {
					for item in &agents {
						record_source(
							access.tx.as_mut(),
							&tenant,
							run,
							Some(&item.node),
							"people",
							AppSource::Agent {
								id: item.id.clone(),
								version: item.version.clone(),
							},
						)
						.await?;
					}
				}
				Ok(AidashPeopleResult { members, agents })
			})
		},
	)
	.await
}

/// Lists Duties, their Triggers (including time/watcher triggers), and pointer-only
/// firings capped per Duty (`aidash:duties`). Strictly omits event payloads (#1866 d2).
pub async fn list_duties(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	params: &AidashQueryParams,
	firing_limit: Option<usize>,
	firing_offset: Option<usize>,
) -> Result<TypedPage<AidashDutyItem>> {
	let firing_limit = firing_limit
		.unwrap_or(DEFAULT_PAGE_LIMIT)
		.min(MAX_METADATA_PAGE);
	let firing_offset = firing_offset.unwrap_or(0);
	let caller_run_id = scope.run_id;
	let params = params.clone();
	run_aidash_gate(
		outside,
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
				let allowed_nodes: BTreeSet<String> = readable
					.iter()
					.map(|n| n.name.as_str().to_owned())
					.collect();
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

				let mut visible_duties = Vec::new();
				for d in duties {
					let Some(node) = thread_nodes.get(&d.thread_id).cloned() else {
						continue;
					};
					if !allowed_nodes.contains(&node) {
						continue;
					}
					if !duty_visible(access, &d, &allowed_nodes).await? {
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

				// Merge both histories before paging. Never project the event payload.
				let mut firings_by_duty: BTreeMap<Uuid, Vec<AidashDutyFiringItem>> =
					BTreeMap::new();
				for (duty, _) in &visible_duties {
					let mut firings = Vec::new();
					let mut events = std::collections::VecDeque::new();
					let mut ticks = std::collections::VecDeque::new();
					let (mut event_offset, mut tick_offset) = (0usize, 0usize);
					let (mut events_done, mut ticks_done) = (false, false);
					for index in 0..firing_offset.saturating_add(firing_limit) {
						if events.is_empty() && !events_done {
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
									.order_by(Alias::new("id"), Order::Desc)
									.offset(event_offset as u64)
									.limit(HISTORY_BATCH as u64)
									.to_string(PostgresQueryBuilder),
							)
							.fetch_all(&mut **access.tx)
							.await?;

							event_offset += event_rows.len();
							events_done = event_rows.len() < HISTORY_BATCH;
							for row in event_rows {
								let at: DateTime<Utc> = row.try_get("received_at")?;
								events.push_back((
									(at, at),
									AidashDutyFiringItem {
										id: row.try_get("id")?,
										trigger_id: row.try_get("trigger_id")?,
										source: row.try_get("source")?,
										occurred_at: at.to_rfc3339(),
										outcome: row.try_get("outcome")?,
										task_id: row.try_get("task_id")?,
										run_id: row.try_get("run_id")?,
									},
								));
							}
						}
						if ticks.is_empty() && !ticks_done {
							let batch = duty_repo::ticks_page(
								access.tx.as_mut(),
								&tenant,
								duty.id,
								duty_repo::TickHistory::Standalone,
								tick_offset,
								HISTORY_BATCH,
							)
							.await?;
							tick_offset += batch.len();
							ticks_done = batch.len() < HISTORY_BATCH;
							for tick in batch {
								ticks.push_back((
									(tick.scheduled_at, tick.recorded_at),
									AidashDutyFiringItem {
										id: tick.id,
										trigger_id: None,
										source: if tick.started_by.is_some() {
											"manual"
										} else {
											"scheduled"
										}
										.to_owned(),
										occurred_at: tick.scheduled_at.to_rfc3339(),
										outcome: tick.status.as_str().to_owned(),
										task_id: tick.task_id,
										run_id: None,
									},
								));
							}
						}
						let next = match (events.front(), ticks.front()) {
							(Some((a, event)), Some((b, tick))) if (a, event.id) > (b, tick.id) => {
								events.pop_front()
							}
							(_, Some(_)) => ticks.pop_front(),
							_ => events.pop_front(),
						};
						let Some((_, item)) = next else { break };
						if index >= firing_offset {
							firings.push(item);
						}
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
				let (page, sources) =
					page_with_sources(items, &params, |item| (item.node.clone(), item.id))?;
				if let Some(run) = caller_run_id {
					for (node, id) in sources {
						record_source(
							access.tx.as_mut(),
							&tenant,
							run,
							Some(&node),
							"duties",
							AppSource::Duty(id),
						)
						.await?;
					}
				}
				Ok(page)
			})
		},
	)
	.await
}

/// Lists strictly the acting viewer's own pending decisions across all 5 sources (`aidash:decisions`).
/// Never includes question text, prompt, or reason (#1866 d2).
pub async fn list_decisions(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	params: &AidashQueryParams,
) -> Result<TypedPage<AidashDecisionItem>> {
	let caller_run_id = scope.run_id;
	let runtime = f.clone();
	let params = params.clone();
	run_aidash_gate(
		outside,
		f,
		identity,
		scope,
		AidashDataKind::Decisions,
		params.node.as_deref(),
		|access, readable| {
			let params = params.clone();
			Box::pin(async move {
				let allowed_nodes = readable
					.iter()
					.map(|n| n.name.as_str().to_owned())
					.collect();
				let items =
					decision_sources(access, &allowed_nodes, DecisionRead::Inbox, Some(&runtime))
						.await?;
				let (page, sources) = page_with_sources(items, &params, |item| {
					(item.node.clone(), item.id, item.kind.clone())
				})?;
				if let Some(run) = caller_run_id {
					for (node, id, kind) in sources {
						record_source(
							access.tx.as_mut(),
							&access.identity.tenant,
							run,
							node.as_deref(),
							"decisions",
							AppSource::Decision { id, kind },
						)
						.await?;
					}
				}
				Ok(page)
			})
		},
	)
	.await
}

/// Inbox membership depends on state. Rechecking a pointer already read
/// depends on the reader's current authority over that same source.
#[derive(Clone, Copy)]
enum DecisionRead<'a> {
	Inbox,
	Recorded(&'a BTreeSet<Uuid>),
}

async fn decision_run(
	access: &mut Access,
	id: Uuid,
	read: DecisionRead<'_>,
) -> Result<Option<RunMetadata>> {
	let query = Query::select()
		.columns(
			crate::database::RUN_METADATA_COLUMNS
				.iter()
				.copied()
				.map(Alias::new),
		)
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("tenant").eq(access.identity.tenant.clone()))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.to_string(PostgresQueryBuilder);
	let run: Option<RunMetadata> = crate::database::query_as(&query)
		.fetch_optional(&mut **access.tx)
		.await?;
	Ok(run.filter(|run| {
		matches!(read, DecisionRead::Recorded(_))
			|| (!run.phase.is_terminal() && run.control != aidash_domain::RunControl::Cancelled)
	}))
}

async fn decision_sources(
	access: &mut Access,
	allowed_nodes: &BTreeSet<String>,
	read: DecisionRead<'_>,
	runtime: Option<&Federation>,
) -> Result<Vec<AidashDecisionItem>> {
	let tenant = access.identity.tenant.clone();
	let viewer = access.identity.subject.clone();
	let now = Utc::now();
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
				.and_where(Expr::col((Alias::new("h"), Alias::new("tenant"))).eq(tenant.clone()))
				.and_where(match read {
					DecisionRead::Inbox => {
						Expr::col((Alias::new("h"), Alias::new("response"))).is_null()
					}
					DecisionRead::Recorded(ids) => Expr::col((Alias::new("h"), Alias::new("id")))
						.is_in(ids.iter().copied().map(Expr::value)),
				})
				.and_where(Expr::col((Alias::new("t"), Alias::new("deleted_at"))).is_null())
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
			let Some(request) = crate::apps::execution::models::HumanRequest::read_in(
				access.tx.as_mut(),
				id,
				false,
			)
			.await?
			else {
				continue;
			};
			if request.thread_id != thread_id
				|| (matches!(read, DecisionRead::Inbox) && request.response.is_some())
				|| !access.allowed(thread_id, "thread.read").await?
				|| !access.human_visible(&request).await?
			{
				continue;
			}
			let Some(run) = decision_run(access, request.run_id, read).await? else {
				continue;
			};
			if run.thread_id != thread_id
				|| !allowed_nodes.contains(run.node.as_str())
				|| !access.run_visible(&run).await?
			{
				continue;
			}
			let raw_kind = request.kind;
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
	if !allowed_nodes.is_empty() {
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
					]
					.map(Alias::new),
				)
				.from(Alias::new("core_records"))
				.and_where(Expr::col("tenant").eq(tenant.clone()))
				.and_where(Expr::col("kind").is_in(["tool_call", "sampling"]))
				.and_where(match read {
					DecisionRead::Inbox => Expr::col("state")
						.eq("pending")
						.and(Expr::col("expires_at").gt(Expr::value(now))),
					DecisionRead::Recorded(ids) => {
						Expr::col("id").is_in(ids.iter().copied().map(Expr::value))
					}
				})
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **access.tx)
		.await?;
		for raw_row in approval_rows {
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
			let created_at = row
				.data
				.get("created_at")
				.or_else(|| row.data.get("requested_at"))
				.and_then(Value::as_str)
				.and_then(|s| DateTime::parse_from_rfc3339(s).ok())
				.map_or(now, |dt| dt.with_timezone(&Utc));
			let Ok(run_id) = serde_json::from_value::<Uuid>(row.data["run_id"].clone()) else {
				continue;
			};
			let Some(run) = decision_run(access, run_id, read).await? else {
				continue;
			};
			let node = run.node.as_str().to_owned();
			if !allowed_nodes.contains(&node) {
				continue;
			}
			let previous_context = access.context.clone();
			let visible = cap_approvals::request_pointer_visible(access, &row).await;
			access.context = previous_context;
			if !visible? {
				continue;
			}
			let card_number: Option<i64> = native::query_scalar(
				&Query::select()
					.column(Alias::new("card_number"))
					.from(Alias::new("threads"))
					.and_where(Expr::col("tenant").eq(tenant.clone()))
					.and_where(Expr::col("id").eq(Expr::value(run.thread_id)))
					.and_where(Expr::col("deleted_at").is_null())
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **access.tx)
			.await?
			.flatten();
			let kind = if row.kind == "sampling" {
				"sampling_approval"
			} else {
				"tool_call_approval"
			};
			items.push(AidashDecisionItem {
				id: row.id,
				kind: kind.to_owned(),
				node: Some(node),
				card_thread_id: Some(run.thread_id),
				card_number,
				waiting_since: created_at.to_rfc3339(),
				waiting_seconds: (now - created_at).num_seconds().max(0),
				link: format!("/trust?approval={}", row.id),
			});
		}
	}

	// Source 4: Match the Catalog pending queue, including approvals for
	// dependencies. A borrowed authority without a runtime cannot prove a
	// Catalog read and omits it, which fails closed during Read Recheck.
	if let Some(runtime) = runtime {
		const BATCH: u64 = 256;
		let mut reviews = PendingReviews::default();
		for name in allowed_nodes {
			let node = NodeName::parse(name)?;
			let mut offset = 0;
			loop {
				let rows = match read {
					DecisionRead::Inbox => {
						catalog_requests::open_page(
							&mut access.tx,
							&tenant,
							Some(&node),
							offset,
							BATCH,
						)
						.await?
					}
					DecisionRead::Recorded(ids) => {
						catalog_requests::recorded(&mut access.tx, &tenant, &node, ids).await?
					}
				};
				let count = rows.len() as u64;
				for request in rows {
					let visible = match read {
						DecisionRead::Inbox => {
							reviews.pending(access, runtime, &request).await?.is_some()
						}
						DecisionRead::Recorded(_) => {
							reviews.pointer_visible(access, runtime, &request).await?
						}
					};
					if !visible {
						continue;
					}
					let id = request.id;
					let created_at = request.created_at;
					items.push(AidashDecisionItem {
						id,
						kind: "catalog_approval".to_owned(),
						node: Some(name.clone()),
						card_thread_id: None,
						card_number: None,
						waiting_since: created_at.to_rfc3339(),
						waiting_seconds: (now - created_at).num_seconds().max(0),
						link: format!(
							"/settings?view=registry&tenant={}&node={}&request={id}",
							percent_encode_query(&tenant),
							percent_encode_query(name)
						),
					});
				}
				if matches!(read, DecisionRead::Recorded(_)) || count < BATCH {
					break;
				}
				offset += count;
			}
		}
	}

	// Source 5: Taking over clears successor and makes them the requester.
	// Reassignment before takeover removes the former successor's access.
	if !allowed_nodes.is_empty() {
		let duties =
			duty_repo::list(access.tx.as_mut(), &tenant, duty_repo::Filter::Tenant).await?;
		let candidates: Vec<_> = duties
			.into_iter()
			.filter(|d| {
				let successor = d.halt == Some(Halt::RequesterLeft)
					&& d.successor.as_deref() == Some(viewer.as_str());
				match read {
					DecisionRead::Inbox => successor,
					DecisionRead::Recorded(ids) => {
						ids.contains(&d.id)
							&& (successor
								|| (d.halt != Some(Halt::RequesterLeft) && d.requester == viewer))
					}
				}
			})
			.collect();
		if !candidates.is_empty() {
			let thread_ids: Vec<Uuid> = candidates.iter().map(|d| d.thread_id).collect();
			let tn_rows = native::query(
				&Query::select()
					.columns(["id", "node"].map(Alias::new))
					.from(Alias::new("threads"))
					.and_where(Expr::col("tenant").eq(tenant.clone()))
					.and_where(Expr::col("deleted_at").is_null())
					.and_where(Expr::col("id").is_in(thread_ids.into_iter().map(Expr::value)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(&mut **access.tx)
			.await?;
			let mut thread_nodes: BTreeMap<Uuid, String> = BTreeMap::new();
			for row in tn_rows {
				thread_nodes.insert(row.try_get("id")?, row.try_get("node")?);
			}
			for duty in candidates {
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

	Ok(items)
}

pub(crate) async fn permitted_budgets(
	access: &mut Access,
	readable_names: &BTreeSet<String>,
	node_scoped: bool,
) -> Result<Vec<budget_repo::Budget>> {
	use aidash_domain::budgets::Scope;
	let tenant = access.identity.tenant.clone();
	let viewer = access.identity.subject.clone();

	let tenant_res = access.resource("tenant", &tenant, json!({}));
	let budget_admin = access.decide(&tenant_res, BUDGET_MANAGE).await?;
	let all = budget_repo::list(access.tx.as_mut(), &tenant).await?;

	// Cache duty -> (requester, thread_node) lookups for Duty-scoped budgets.
	let mut duty_cache: BTreeMap<Uuid, Option<(String, Option<String>)>> = BTreeMap::new();
	let mut node_admin_cache: BTreeMap<String, bool> = BTreeMap::new();

	let mut out = Vec::new();
	for budget in all {
		if !budget_admin && budget.created_by != viewer {
			continue;
		}
		let allowed = match &budget.definition.scope {
			Scope::Tenant => !node_scoped && budget_admin,
			Scope::Person { subject } => !node_scoped && (budget_admin || subject == &viewer),
			Scope::Node { node } => {
				if !readable_names.contains(node) {
					false
				} else if budget_admin {
					true
				} else {
					match node_admin_cache.get(node).copied() {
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
					}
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
		out.push(budget);
	}
	Ok(out)
}

async fn visible_budgets(
	access: &mut Access,
	readable: &[LocalNodeInfo],
	node_scoped: bool,
) -> Result<Vec<AidashBudgetStandingItem>> {
	use aidash_domain::budgets::Scope;
	let tenant = access.identity.tenant.clone();
	let now = Utc::now();
	let mut out = Vec::new();
	let names = readable
		.iter()
		.map(|n| n.name.as_str().to_owned())
		.collect();
	for budget in permitted_budgets(access, &names, node_scoped).await? {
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

/// Records what a Run learned about Budgets. That the Tenant has none like the
/// ones asked for is data of the Tenant too.
async fn record_budget_reads(
	access: &mut Access,
	run: Uuid,
	(kind, node): (AidashDataKind, Option<&str>),
	ids: impl Iterator<Item = Uuid> + Send,
) -> Result<()> {
	// The gate records the read of a Node.
	let looked = node.is_none().then_some(AppSource::Node);
	for source in looked.into_iter().chain(ids.map(AppSource::Budget)) {
		record_source(
			access.tx.as_mut(),
			&access.identity.tenant,
			run,
			node,
			kind.as_str(),
			source,
		)
		.await?;
	}
	Ok(())
}

fn is_node_scoped(
	scope: &AppCallerScope,
	requested_node: Option<&str>,
	kind: AidashDataKind,
) -> bool {
	requested_node.is_some() || scope.reads_one_node(&DeclaredEffect::Aidash(kind))
}

/// The Node that Budgets were read for, or none when they are the Tenant's.
fn budget_node(
	scope: &AppCallerScope,
	requested_node: Option<&str>,
	node_scoped: bool,
) -> Option<String> {
	requested_node.map(str::to_owned).or_else(|| {
		scope
			.only_node()
			.filter(|_| node_scoped)
			.map(ToString::to_string)
	})
}

/// Lists spend and Budget standing within the viewer's view (`aidash:spend`).
pub async fn list_spend(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	params: &AidashQueryParams,
) -> Result<TypedPage<AidashBudgetStandingItem>> {
	let caller_run_id = scope.run_id;
	let node_scoped = is_node_scoped(scope, params.node.as_deref(), AidashDataKind::Spend);
	let budget_node = budget_node(scope, params.node.as_deref(), node_scoped);
	let params = params.clone();
	run_aidash_gate(
		outside,
		f,
		identity,
		scope,
		AidashDataKind::Spend,
		params.node.as_deref(),
		|access, readable| {
			let params = params.clone();
			Box::pin(async move {
				let items = visible_budgets(access, readable, node_scoped).await?;
				let (page, sources) = page_with_sources(items, &params, |item| item.id)?;
				if let Some(run) = caller_run_id {
					record_budget_reads(
						access,
						run,
						(AidashDataKind::Spend, budget_node.as_deref()),
						sources.into_iter(),
					)
					.await?;
				}
				Ok(page)
			})
		},
	)
	.await
}

#[derive(Clone, Copy)]
pub struct SettingsSelection {
	pub viewer: bool,
	pub budgets: bool,
}

/// Returns strictly allowlisted viewer, Tenant, Node, and Budget settings (`aidash:settings`).
/// Never exposes policies, credentials, secrets, identity settings, connections, instructions, or audit logs.
pub async fn get_settings(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	requested_node: Option<&str>,
	request_locale: Option<&str>,
	selection: SettingsSelection,
) -> Result<AidashSettingsResult> {
	let locale = request_locale.map(str::to_owned);
	let caller_run_id = scope.run_id;
	let node_scoped = is_node_scoped(scope, requested_node, AidashDataKind::Settings);
	let budget_node = budget_node(scope, requested_node, node_scoped);
	run_aidash_gate(
		outside,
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
						.order_by((Alias::new("m"), Alias::new("id")), Order::Asc)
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
				let budgets: Vec<AidashSettingsBudget> = if selection.budgets {
					visible_budgets(access, readable, node_scoped).await?
				} else {
					Vec::new()
				}
				.into_iter()
				.map(|b| AidashSettingsBudget {
					id: b.id,
					scope_kind: b.scope_kind,
					scope_ref: b.scope_ref,
					period: b.period,
					soft_limit_nanocredits: b.soft_limit_nanocredits,
					hard_limit_nanocredits: b.hard_limit_nanocredits,
				})
				.collect();
				if let Some(run) = caller_run_id {
					if selection.viewer {
						record_source(
							access.tx.as_mut(),
							&tenant,
							run,
							None,
							"settings",
							AppSource::Viewer(viewer.clone()),
						)
						.await?;
					}
					if selection.budgets {
						record_budget_reads(
							access,
							run,
							(AidashDataKind::Settings, budget_node.as_deref()),
							budgets.iter().map(|item| item.id),
						)
						.await?;
					}
				}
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

/// Puts one notice in its recipient's bell.
pub(crate) async fn insert_notification(
	tx: &mut dyn TransactionExecutor,
	row: &AppNotificationRow,
) -> Result<()> {
	AppNotificationRow::objects()
		.insert_with_executor(tx, row)
		.await
		.map_err(framework)?;
	Ok(())
}

/// Which notice is in the bell. It does not repeat what the notice says: when
/// the key was used before, another Run may have written that one from data this
/// caller has no record of reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeReceipt {
	pub id: Uuid,
	pub created_at: DateTime<Utc>,
	/// The key had sent this notice before, so nothing was sent now.
	pub deduplicated: bool,
}

/// Puts `row` in its recipient's bell unless its key did so before. Of two at
/// once the second waits for the first.
async fn insert_notification_once(
	tx: &mut dyn TransactionExecutor,
	row: AppNotificationRow,
) -> Result<NoticeReceipt> {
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
			]
			.map(Alias::new),
		)
		.values_panic([
			IntoValue::into_value(row.id),
			IntoValue::into_value(row.tenant.clone()),
			IntoValue::into_value(row.recipient.clone()),
			IntoValue::into_value(row.node.clone()),
			IntoValue::into_value(row.title.clone()),
			IntoValue::into_value(row.body.clone()),
			IntoValue::into_value(row.link.clone()),
			IntoValue::into_value(row.source_kind.clone()),
			IntoValue::into_value(row.app_version_id),
			IntoValue::into_value(row.placement_id),
			IntoValue::into_value(row.run_id),
			IntoValue::into_value(row.duty_id),
			IntoValue::into_value(row.created_at),
		])
		.on_conflict(
			OnConflict::columns([Alias::new("id")])
				.do_nothing()
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	let sent = tx
		.execute(&sql, convert_values(values))
		.await
		.map_err(framework)?
		.rows_affected;
	if sent == 1 {
		return Ok(NoticeReceipt {
			id: row.id,
			created_at: row.created_at,
			deduplicated: false,
		});
	}
	let first = AppNotificationRow::objects()
		.filter(AppNotificationRow::field_tenant().eq(row.tenant.clone()))
		.filter(AppNotificationRow::field_recipient().eq(row.recipient.clone()))
		.filter(AppNotificationRow::field_id().eq(row.id))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop()
		.ok_or_else(|| Error::Conflict("this idempotency key names another notice".into()))?;
	Ok(NoticeReceipt {
		id: first.id,
		created_at: first.created_at,
		deduplicated: true,
	})
}

/// Sends a notification strictly to the acting person (`notify`, no recipient param; #1866 d13).
/// A repeat with the same key sends nothing, whatever it says now.
#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins existing parameters.
pub async fn send_notification(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	title: &str,
	body: &str,
	link: Option<&str>,
	idempotency_key: Option<&str>,
) -> Result<NoticeReceipt> {
	let trimmed_title = title.trim();
	validate_notification_text(trimmed_title, body)?;
	let validated_link = match link {
		Some(raw) => Some(validate_notification_link(raw)?),
		None => None,
	};
	let keyed = idempotency_key
		.map(|key| {
			super::app_api_script::notice_id(scope, &identity.tenant, &identity.subject, key)
		})
		.transpose()?;
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		open_app_output(
			&opening,
			&f.store,
			identity,
			scope,
			Some(FlowDestination::RequesterBell),
		)
		.await
	})
	.await?;
	let tenant = access.identity.tenant.clone();
	let recipient = access.identity.subject.clone();
	let policy_revision = access.snapshot.revision;
	if scope.require_notify().is_err() {
		let _ = access
			.finish::<()>(Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			)))
			.await;
		audit_denial(
			outside,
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
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	let id = keyed.unwrap_or_else(Uuid::now_v7);
	// As PostgreSQL keeps it, so that a repeat names the same time.
	let now = Utc::now().trunc_subsecs(6);
	let node = scope.only_node().map(|node| node.as_str().to_owned());
	let source_kind = match scope.caller_kind {
		AppCallerKind::BrowserSession => "browser_session",
		AppCallerKind::ViewerToken => "viewer_token",
		AppCallerKind::ScriptRun => "script_run",
		AppCallerKind::InlineScript => "inline_script",
	};
	let row = AppNotificationRow {
		id,
		tenant,
		recipient,
		node,
		title: trimmed_title.to_owned(),
		body: body.to_owned(),
		link: validated_link,
		source_kind: source_kind.to_owned(),
		app_version_id: scope.app_version_id,
		placement_id: scope.placement.as_ref().and_then(|p| p.placement_id()),
		run_id: scope.run_id,
		duty_id: scope.duty_id,
		created_at: now,
		read_at: None,
	};
	let result = match keyed {
		Some(_) => insert_notification_once(&mut **access.tx, row).await,
		None => insert_notification(&mut **access.tx, &row)
			.await
			.map(|()| NoticeReceipt {
				id,
				created_at: now,
				deduplicated: false,
			}),
	};
	access.finish(result).await
}

/// Ensures bell-inbox queries and mutations are restricted to interactive browser sessions.
pub async fn require_browser_session(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	op: &str,
) -> Result<()> {
	if scope.caller_kind == AppCallerKind::BrowserSession {
		return Ok(());
	}
	let policy_revision = match crate::database::native::Open::with(outside, async |opening| {
		begin_app_access(&opening, &f.store, identity).await
	})
	.await
	{
		Ok(access) => {
			let rev = access.snapshot.revision;
			let _ = access.finish(Ok(())).await;
			rev
		}
		Err(_) => 0,
	};
	audit_denial(
		outside,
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
	Err(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::ActorNotAllowed,
	))
}

/// Lists notifications addressed strictly to the acting person, newest first.
pub async fn list_my_notifications(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	limit: Option<usize>,
) -> Result<Vec<AppNotificationView>> {
	require_browser_session(outside, f, identity, scope, "myNotifications").await?;
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		open_app_access(&opening, &f.store, identity, scope).await
	})
	.await?;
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
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	id: Uuid,
) -> Result<bool> {
	require_browser_session(outside, f, identity, scope, "markNotificationRead").await?;
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		open_app_access(&opening, &f.store, identity, scope).await
	})
	.await?;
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
/// Refuses with `Error::ForbiddenBecause` if `aidash:runs` is undeclared (Decision 6).
pub async fn load_run_for_version(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	run_id: Uuid,
) -> Result<Option<AidashRunItem>> {
	let caller_run_id = scope.run_id;
	let mut access = crate::database::native::Open::with(outside, async |opening| {
		open_app_access(&opening, &f.store, identity, scope).await
	})
	.await?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let policy_revision = access.snapshot.revision;
	if scope.require_aidash(AidashDataKind::Runs).is_err() {
		let _ = access
			.finish::<()>(Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			)))
			.await;
		audit_denial(
			outside,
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
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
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
		if scope
			.require_node_read(&run.node, &DeclaredEffect::Aidash(AidashDataKind::Runs))
			.is_err()
		{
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
			record_source(
				access.tx.as_mut(),
				&tenant,
				caller_run_id,
				Some(run.node.as_str()),
				AidashDataKind::Runs.as_str(),
				AppSource::Thread(run.thread_id),
			)
			.await?;
			record_reads(
				access.tx.as_mut(),
				caller_run_id,
				run.thread_id,
				&[Content::new(ContentKind::Run, run.id)],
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

pub(super) async fn require_drive_scope<'a>(
	outside: &'a mut aidash_application::OutsideTx,
	store: &Store,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	node: &NodeName,
) -> Result<crate::database::native::Open<'a, Access>> {
	let reason = if scope.require_aidash(AidashDataKind::Drive).is_err() {
		Some("undeclared_effect")
	} else if scope
		.require_node_read(node, &DeclaredEffect::Aidash(AidashDataKind::Drive))
		.is_err()
	{
		Some("placement_scope")
	} else {
		None
	};
	if let Some(reason) = reason {
		let access = crate::database::native::Open::with(outside, async |opening| {
			open_app_access(&opening, store, identity, scope).await
		})
		.await?;
		let tenant = access.identity.tenant.clone();
		let subject = access.identity.subject.clone();
		let policy_revision = access.snapshot.revision;
		let _ = access
			.finish::<()>(Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			)))
			.await;
		audit_denial(
			outside,
			store,
			&tenant,
			policy_revision,
			&subject,
			scope.app_version_id,
			AidashDataKind::Drive.as_str(),
			node.as_str(),
			reason,
		)
		.await;
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	crate::database::native::Open::with(outside, async |opening| {
		open_app_access(&opening, store, identity, scope).await
	})
	.await
}

/// Resolves exact Drive Versions referenced in a Record Version's evidence list (#1866 d11).
/// Queries `drive_versions JOIN drives` directly by ID (no 100-version cap and no cross-Drive collision).
/// Refuses with `Error::ForbiddenBecause` if `aidash:drive` is undeclared (Decision 6).
pub async fn load_evidence_drive_versions(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	node: &str,
	evidence: &[EvidenceRef],
) -> Result<Vec<AidashDriveVersionItem>> {
	let node_name = NodeName::parse(node)?;
	let caller_run_id = scope.run_id;
	let mut access = require_drive_scope(outside, &f.store, identity, scope, &node_name).await?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let policy_revision = access.snapshot.revision;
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
		// The Record's Placement does not establish authority over a cited Drive.
		let owners = native::query(
			&Query::select()
				.column((Alias::new("v"), Alias::new("id")))
				.column((Alias::new("d"), Alias::new("node")))
				.from_as(Alias::new("drive_versions"), Alias::new("v"))
				.join(
					JoinType::InnerJoin,
					TableRef::table_alias(Alias::new("drives"), Alias::new("d")),
					Expr::col((Alias::new("v"), Alias::new("drive_id")))
						.equals((Alias::new("d"), Alias::new("id"))),
				)
				.and_where(Expr::col((Alias::new("v"), Alias::new("tenant"))).eq(tenant.clone()))
				.and_where(Expr::col((Alias::new("d"), Alias::new("tenant"))).eq(tenant.clone()))
				.and_where(
					Expr::col((Alias::new("v"), Alias::new("id")))
						.is_in(ids.into_iter().map(Expr::value)),
				)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **access.tx)
		.await?;
		let mut by_node = BTreeMap::<String, Vec<Uuid>>::new();
		for row in owners {
			by_node
				.entry(row.try_get("node")?)
				.or_default()
				.push(row.try_get("id")?);
		}
		let mut out = Vec::new();
		for local in load_local_nodes(&mut access).await? {
			let source = local.name;
			let Some(ids) = by_node.remove(source.as_str()) else {
				continue;
			};
			if !scope.reads_node(&source, &DeclaredEffect::Aidash(AidashDataKind::Drive)) {
				continue;
			}
			let resource = match access.node_resource(&source).await {
				Ok(resource) => resource,
				Err(Error::NotFound(_)) => continue,
				Err(err) => return Err(err),
			};
			if !access.decide(&resource, NODE_READ).await? {
				continue;
			}
			let (drive, grant) = match drive_repo::drive(&mut access, &source, false).await {
				Ok(pair) => pair,
				Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => continue,
				Err(error) => return Err(error),
			};
			let visible =
				visible_versions_for_drive(&mut access, &drive, &grant, Some(&ids), None).await?;
			if visible.is_empty() {
				continue;
			}
			record_app_read(
				access.tx.as_mut(),
				&tenant,
				policy_revision,
				&subject,
				scope.app_version_id,
				AidashDataKind::Drive.as_str(),
				source.as_str(),
				true,
				None,
			)
			.await?;
			if let Some(run_id) = caller_run_id {
				record_version_reads(&mut access, &tenant, run_id, &visible).await?;
				record_run_aidash_read(
					access.tx.as_mut(),
					&tenant,
					run_id,
					Some(source.as_str()),
					AidashDataKind::Drive.as_str(),
				)
				.await?;
			}
			out.extend(visible);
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

async fn record_version_reads(
	access: &mut Access,
	tenant: &str,
	run_id: Uuid,
	versions: &[AidashDriveVersionItem],
) -> Result<()> {
	for item in versions {
		record_source(
			access.tx.as_mut(),
			tenant,
			run_id,
			Some(&item.node),
			"drive",
			AppSource::DriveVersion(item.id),
		)
		.await?;
	}
	Ok(())
}

async fn visible_versions_for_drive(
	access: &mut Access,
	drive: &drive_repo::Drive,
	grant: &drive_repo::Grant,
	ids: Option<&[Uuid]>,
	take: Option<usize>,
) -> Result<Vec<AidashDriveVersionItem>> {
	let mut query = Query::select();
	query
		.columns(["id", "version", "author", "task_id", "created_at"].map(Alias::new))
		.from(Alias::new("drive_versions"))
		.and_where(Expr::col("tenant").eq(grant.tenant.clone()))
		.and_where(Expr::col("drive_id").eq(Expr::value(drive.id)))
		.order_by(Alias::new("version"), Order::Desc);
	if let Some(ids) = ids {
		query.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)));
	}
	if !grant.administrator {
		let mut paths = Query::select();
		paths
			.column(Alias::new("id"))
			.from(Alias::new("drive_entries"))
			.and_where(Expr::col("tenant").eq(grant.tenant.clone()))
			.and_where(Expr::col("drive_id").eq(Expr::value(drive.id)))
			.and_where(
				Expr::col("added_in_version")
					.equals((Alias::new("drive_versions"), Alias::new("version")))
					.or(Expr::col("removed_in_version")
						.equals((Alias::new("drive_versions"), Alias::new("version")))),
			);
		drive_repo::readable(&mut paths, grant);
		query.and_where(Expr::exists(paths));
	}
	let mut out = Vec::new();
	let mut offset = 0u64;
	let take = take.unwrap_or(usize::MAX);
	while out.len() < take {
		let batch = (take - out.len()).min(HISTORY_BATCH);
		query.limit(batch as u64).offset(offset);
		let rows = native::query(&query.to_string(PostgresQueryBuilder))
			.fetch_all(&mut **access.tx)
			.await?;
		let count = rows.len();
		for row in rows {
			let version: i64 = row.try_get("version")?;
			if !drive_repo::producer_readable(access, &grant.tenant, drive.id, version).await? {
				continue;
			}
			let id: Uuid = row.try_get("id")?;
			let created_at: DateTime<Utc> = row.try_get("created_at")?;
			out.push(AidashDriveVersionItem {
				id,
				drive_id: drive.id,
				node: drive.node.clone(),
				version,
				author: row.try_get("author")?,
				task_id: row.try_get("task_id")?,
				created_at: created_at.to_rfc3339(),
			});
		}
		if count < batch {
			break;
		}
		offset += count as u64;
	}
	Ok(out)
}

async fn visible_agents(
	access: &mut Access,
	nodes: &BTreeSet<String>,
) -> Result<Vec<AidashApprovedAgentItem>> {
	let mut agent_items = Vec::new();
	if !nodes.is_empty() {
		let tenant = access.identity.tenant.clone();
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
				.column((Alias::new("c"), Alias::new("restriction")))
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
				.and_where(Expr::col((Alias::new("c"), Alias::new("tenant"))).eq(tenant.clone()))
				.and_where(Expr::col((Alias::new("c"), Alias::new("enabled"))).eq(true))
				.and_where(Expr::col((Alias::new("d"), Alias::new("kind"))).eq("agent"))
				.and_where(
					Expr::col((Alias::new("c"), Alias::new("node")))
						.is_in(nodes.iter().cloned().map(Expr::value)),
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
			let restriction: Option<Value> = row.try_get("restriction")?;
			if let Some(raw) = restriction.filter(|v| !v.is_null()) {
				let restriction: aidash_domain::identity::catalog::CatalogRestriction =
					serde_json::from_value(raw)?;
				let viewer = &access.identity.subject;
				let Some(person) = access.snapshot.bundle.subjects.get(viewer) else {
					continue;
				};
				if !restriction.allows(viewer, &person.groups) {
					continue;
				}
			}
			let entry: RegistryEntry = serde_json::from_value(metadata)?;
			let resource = crate::authorization::catalog::resource(access, &entry);
			if !access.decide(&resource, "registry.read").await?
				|| !crate::marketplace::active(access, &entry).await?
			{
				continue;
			}
			let name = serde_json::to_value(entry.name)?;
			let description = Some(serde_json::to_value(entry.description)?);
			agent_items.push(AidashApprovedAgentItem {
				node,
				id,
				version,
				name,
				description,
			});
		}
	}
	agent_items.sort_by(|a, b| (&a.node, &a.id, &a.version).cmp(&(&b.node, &b.id, &b.version)));
	Ok(agent_items)
}

async fn duty_visible(
	access: &mut Access,
	duty: &aidash_domain::duties::Duty,
	nodes: &BTreeSet<String>,
) -> Result<bool> {
	let viewer = &access.identity.subject;
	if &duty.requester == viewer || duty.successor.as_ref() == Some(viewer) {
		return Ok(true);
	}
	let tenant = access.identity.tenant.clone();
	let resource = access.resource("tenant", &tenant, json!({}));
	if access.decide(&resource, SCHEDULE_ADMINISTER).await?
		|| access.allowed(duty.thread_id, "thread.read").await?
	{
		return Ok(true);
	}
	let Some(origin) = duty.origin_thread_id else {
		return Ok(false);
	};
	let node: Option<String> = native::query_scalar(
		&Query::select()
			.column(Alias::new("node"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(origin)))
			.and_where(Expr::col("deleted_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?
	.flatten();
	Ok(node.is_some_and(|name| nodes.contains(&name))
		&& access.allowed(origin, "thread.read").await?)
}

pub(super) async fn sources_visible(
	access: &mut Access,
	nodes: &BTreeSet<String>,
	sources: BTreeSet<(Option<String>, AppSource)>,
) -> Result<bool> {
	if sources.is_empty() {
		return Ok(true);
	}
	let tenant = access.identity.tenant.clone();
	let mut decisions = BTreeSet::new();
	let mut budgets = BTreeSet::new();
	let mut drives: BTreeMap<String, Vec<Uuid>> = BTreeMap::new();
	let mut agents = BTreeSet::new();
	let mut requests = BTreeSet::new();
	for (node, source) in sources {
		match source {
			AppSource::HumanRequest(id) => {
				requests.insert(id);
			}
			AppSource::Node | AppSource::TaskPage { .. } => {}
			AppSource::NodeAdminister => {
				let Some(name) = node else {
					return Ok(false);
				};
				let resource = access.node_resource(&NodeName::parse(&name)?).await?;
				if !access.decide(&resource, NODE_ADMINISTER).await? {
					return Ok(false);
				}
			}
			AppSource::Thread(thread) => {
				if !access.allowed(thread, "thread.read").await? {
					return Ok(false);
				}
			}
			AppSource::Task { id, thread } => {
				if !access.allowed(thread, "thread.read").await? {
					return Ok(false);
				}
				let Some(record) = TaskRecord::objects()
					.filter(TaskRecord::field_tenant().eq(tenant.clone()))
					.filter(TaskRecord::field_id().eq(id))
					.all_with_executor(access.tx.as_mut())
					.await
					.map_err(framework)?
					.pop()
				else {
					return Ok(false);
				};
				if !access.task_visible(&Task::from(record)).await? {
					return Ok(false);
				}
			}
			AppSource::Viewer(subject) => {
				if subject != access.identity.subject {
					return Ok(false);
				}
			}
			AppSource::Decision { id, kind } => {
				decisions.insert((node, id, kind));
			}
			AppSource::Budget(id) => {
				budgets.insert(id);
			}
			AppSource::Duty(id) => {
				let Some(duty) = duty_repo::load(access.tx.as_mut(), &tenant, id, false).await?
				else {
					return Ok(false);
				};
				if !duty_visible(access, &duty, nodes).await? {
					return Ok(false);
				}
			}
			AppSource::DriveSnapshot {
				id,
				version,
				private_owner,
				requires_admin,
				producers,
			} => {
				let Some(name) = node else {
					return Ok(false);
				};
				let (drive, grant) =
					match drive_repo::drive(access, &NodeName::parse(&name)?, false).await {
						Ok(pair) => pair,
						Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => {
							return Ok(false);
						}
						Err(error) => return Err(error),
					};
				if drive.id != id || version > drive.head {
					return Ok(false);
				}
				if !grant.administrator
					&& (requires_admin || private_owner.is_some_and(|owner| owner != grant.person))
				{
					return Ok(false);
				}
				for producer in producers {
					if !Box::pin(access.run_reads_visible(producer)).await? {
						return Ok(false);
					}
				}
			}
			AppSource::DriveVersion(id) => {
				let Some(name) = node else {
					return Ok(false);
				};
				drives.entry(name).or_default().push(id);
			}
			AppSource::Agent { id, version } => {
				agents.insert((node, id, version));
			}
		}
	}
	if !requests.is_empty() {
		let rows: Vec<aidash_domain::HumanRequest> = crate::database::query_as(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("human_requests"))
				.and_where(Expr::col("tenant").eq(Expr::value(&tenant)))
				.and_where(Expr::col("id").is_in(requests.iter().copied().map(Expr::value)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **access.tx)
		.await?;
		for request in rows {
			if !access.human_visible(&request).await? {
				return Ok(false);
			}
			requests.remove(&request.id);
		}
		if !requests.is_empty() {
			return Ok(false);
		}
	}
	if !budgets.is_empty() {
		for budget in permitted_budgets(access, nodes, false).await? {
			budgets.remove(&budget.id);
		}
		if !budgets.is_empty() {
			return Ok(false);
		}
	}
	if !agents.is_empty() {
		for agent in visible_agents(access, nodes).await? {
			agents.remove(&(Some(agent.node), agent.id, agent.version));
		}
		if !agents.is_empty() {
			return Ok(false);
		}
	}
	if !decisions.is_empty() {
		let ids = decisions.iter().map(|(_, id, _)| *id).collect();
		let runtime = access.wire.as_ref().and_then(|wire| wire.runtime.clone());
		for item in decision_sources(
			access,
			nodes,
			DecisionRead::Recorded(&ids),
			runtime.as_ref(),
		)
		.await?
		{
			decisions.remove(&(item.node, item.id, item.kind));
		}
		if !decisions.is_empty() {
			return Ok(false);
		}
	}
	for (name, ids) in drives {
		let (drive, grant) = match drive_repo::drive(access, &NodeName::parse(&name)?, false).await
		{
			Ok(pair) => pair,
			Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => {
				return Ok(false);
			}
			Err(error) => return Err(error),
		};
		if visible_versions_for_drive(access, &drive, &grant, Some(&ids), None)
			.await?
			.len() != ids.len()
		{
			return Ok(false);
		}
	}
	Ok(true)
}
