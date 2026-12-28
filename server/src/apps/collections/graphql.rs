//! Static GraphQL schema and `POST /api/app` handler for versioned collections (#1655).
//!
//! Uses a fully static `async_graphql` schema (no `async_graphql::dynamic` and
//! no caller-supplied GraphQL schema files, #1655 decision 22).
use super::aidash_data::{
	self, AidashApprovedAgentItem, AidashBudgetStandingItem, AidashDecisionItem,
	AidashDriveFileItem, AidashDriveResult, AidashDriveVersionItem, AidashDutyFiringItem,
	AidashDutyItem, AidashDutyTriggerItem, AidashPeopleResult, AidashPersonItem, AidashQueryParams,
	AidashRunItem, AidashRunOutputItem, AidashSettingsBudget, AidashSettingsNode,
	AidashSettingsResult, AidashSettingsTenant, AidashSettingsViewer, AidashTaskItem,
	AppNotificationView, TypedPage,
};
use super::app_api_script::{
	self,
	agents::{ScriptAgentCallInput, ScriptAgentResultObject},
	events::{CancelEventResultObject, EmitEventResultObject},
	logs::{WriteLogInput, WriteLogResultObject},
	model::{GenerateWithModelInput, GenerateWithModelResultObject},
	tools::{ScriptCallResultObject, ScriptToolInfoObject},
};
use super::query_builder::AggregateRowResult;
use super::repository::{
	AggregateParams, BatchOp, BatchOpOutcome, CollectionRef, CollectionRuleSpec,
	CollectionRuleView, CollectionView, CollectionsError, CollectionsErrorCode, RecordQueryParams,
	RecordRuleViolationView, RecordVersionView, RecordView,
};
use super::scope_token;
use super::service::{self, CallContext, RecordsCaller, open_app_access};
use crate::{
	Error,
	apps::tenant_apps::agents::{AppAgentObject, app_agents},
	authorization::identity::{Actor, SubjectIdentity},
	federation::Federation,
	store::Store,
};
use aidash_application::collections::RecordWriteOp;
use aidash_domain::app_api::{AppApiErrorCode, AppCallerScope, DeclaredEffect};
use aidash_domain::collections::{
	AggregateOp, AggregateSpec, ChangeKind, CollectionRuleKind, EvidenceRef, FieldPath,
	FieldValueType, FilterExpr, GroupBySpec, MAX_VALUE_BYTES, SortDirection, SortSpec,
};
use aidash_domain::settlement::ReportSnapshot;
use async_graphql::{
	ComplexObject, Context, EmptySubscription, Enum, ErrorExtensions, ID, InputObject, Json,
	Object, Schema, SimpleObject,
};
use reinhardt::{Request, Response, StatusCode, http::ViewResult, post};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::sync::{Arc, LazyLock};
use tokio::sync::Mutex;
use uuid::Uuid;

/// Per-request context injected into every GraphQL execution.
#[derive(Clone)]
pub struct GraphqlContext {
	pub federation: Federation,
	pub store: Store,
	pub identity: SubjectIdentity,
	pub scope: AppCallerScope,
	pub call_context: CallContext,
	pub request_locale: Option<String>,
	/// Resolvers of one request run side by side on one task, which has one
	/// `OutsideTx` at a time.
	turn: Arc<Mutex<()>>,
}

impl GraphqlContext {
	pub(crate) fn new(
		federation: Federation,
		identity: SubjectIdentity,
		scope: AppCallerScope,
		request_locale: Option<String>,
	) -> Self {
		let call_context = CallContext {
			run_id: scope.run_id,
			run_task_id: scope.run_task_id,
			app_version_id: scope.app_version_id,
			script_tool_version: scope.script_tool_version.clone(),
			cause_event_id: None,
			write_key: None,
		};
		Self {
			store: federation.store.clone(),
			federation,
			identity,
			scope,
			call_context,
			request_locale,
			turn: Arc::new(Mutex::new(())),
		}
	}

	/// Run `work` when no other resolver of this request uses the database.
	/// A resolver must not resolve another one inside `work`.
	async fn turn<T>(&self, work: impl AsyncFnOnce(&mut aidash_application::OutsideTx) -> T) -> T {
		let _turn = self.turn.lock().await;
		crate::database::run_owner(crate::database::run_root(work)).await
	}
}
async fn audit_records_denial(
	outside: &mut aidash_application::OutsideTx,
	gql: &GraphqlContext,
	kind: &str,
	node: &str,
	reason: &str,
) {
	aidash_data::audit_refusal(
		outside,
		&gql.store,
		&gql.identity,
		gql.scope.app_version_id,
		(kind, node),
		reason,
	)
	.await;
}

async fn enforce_records_read<'a>(
	outside: &mut aidash_application::OutsideTx,
	gql: &'a GraphqlContext,
	node: &str,
) -> async_graphql::Result<RecordsCaller<'a>> {
	if gql.scope.require_records_read().is_err() {
		audit_records_denial(outside, gql, "records:read", node, "undeclared_effect").await;
		return Err(app_api_script::gql_error(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		)));
	}
	let node_name = aidash_domain::nodes::NodeName::parse(node)
		.map_err(|err| invalid_error(err.to_string()))?;
	if gql
		.scope
		.require_node_read(&node_name, &DeclaredEffect::RecordsRead)
		.is_err()
	{
		audit_records_denial(outside, gql, "records:read", node, "placement_scope").await;
		return Err(app_api_script::gql_error(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		)));
	}
	Ok(RecordsCaller::app(
		&gql.identity,
		&gql.call_context,
		Some(&gql.scope),
		true,
	))
}

async fn enforce_records_write<'a>(
	outside: &mut aidash_application::OutsideTx,
	ctx: &Context<'_>,
	gql: &'a GraphqlContext,
	node: &str,
) -> async_graphql::Result<RecordsCaller<'a>> {
	if gql.scope.require_records_write().is_err() {
		audit_records_denial(outside, gql, "records:write", node, "undeclared_effect").await;
		return Err(app_api_script::gql_error(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		)));
	}
	let node_name = aidash_domain::nodes::NodeName::parse(node)
		.map_err(|err| invalid_error(err.to_string()))?;
	if gql.scope.require_node(&node_name).is_err() {
		audit_records_denial(outside, gql, "records:write", node, "placement_scope").await;
		return Err(app_api_script::gql_error(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		)));
	}
	let selection = ctx.field();
	let reads_existing = selection.selection_set().any(|field| match field.name() {
		"record" => field.selection_set().any(|item| {
			!matches!(
				item.name(),
				"id" | "collectionId" | "version" | "__typename"
			)
		}),
		"rules" => true,
		"changedFields" => selection.name() == "updateRecord",
		"name" | "retentionDays" | "createdAt" | "createdBy" | "deletedAt" | "deletedBy"
		| "purgeAfter" => matches!(
			selection.name(),
			"deleteCollection" | "restoreCollection" | "updateCollectionRetention"
		),
		_ => false,
	});
	if reads_existing {
		enforce_records_read(outside, gql, node).await
	} else {
		Ok(RecordsCaller::app(
			&gql.identity,
			&gql.call_context,
			Some(&gql.scope),
			false,
		))
	}
}

fn write_context(
	gql: &GraphqlContext,
	operation: &str,
	node: &str,
	collection_id: Uuid,
	idempotency_key: Option<&str>,
	request: &Value,
) -> async_graphql::Result<CallContext> {
	let write_key = idempotency_key
		.map(|key| {
			app_api_script::record_write_key(
				&gql.scope,
				&gql.identity,
				operation,
				node,
				collection_id,
				key,
				request,
			)
		})
		.transpose()
		.map_err(app_api_script::gql_error)?;
	Ok(CallContext {
		write_key,
		..gql.call_context.clone()
	})
}

fn parse_accept_language(header: Option<&http::HeaderValue>) -> Option<String> {
	let raw = header?.to_str().ok()?;
	let primary = raw.split(',').next()?.split(';').next()?.trim();
	if primary.is_empty()
		|| primary == "*"
		|| primary.len() > 32
		|| !primary
			.split('-')
			.all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric()))
	{
		return None;
	}
	Some(primary.to_owned())
}

fn parse_sort_specs(sort: Option<Vec<SortSpecInput>>) -> async_graphql::Result<Vec<SortSpec>> {
	sort.unwrap_or_default()
		.into_iter()
		.map(|spec| {
			Ok(SortSpec {
				field: parse_field_path(&spec.field)?,
				value_type: spec.value_type.into(),
				direction: spec.direction.into(),
			})
		})
		.collect()
}

fn parse_aidash_params(
	ctx: &Context<'_>,
	node: Option<String>,
	filter: Option<Json<Value>>,
	sort: Option<Vec<SortSpecInput>>,
	limit: Option<i32>,
	offset: Option<i32>,
) -> async_graphql::Result<AidashQueryParams> {
	Ok(AidashQueryParams {
		include_total: ctx.look_ahead().field("total").exists(),
		include_items: ctx.look_ahead().field("items").exists(),
		complete: false,
		node,
		filter: parse_filter(filter)?,
		sort: parse_sort_specs(sort)?,
		limit: parse_non_negative(limit, "limit")?.map(|n| n.min(aidash_data::MAX_METADATA_PAGE)),
		offset: parse_non_negative(offset, "offset")?,
	})
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashTaskObject {
	pub id: ID,
	pub thread_id: ID,
	pub node: String,
	pub thread_title: String,
	pub card_number: Option<i64>,
	pub parent_id: Option<ID>,
	pub title: String,
	pub status: String,
	pub kanban_column: Option<String>,
	pub assigned_agent: Option<String>,
	pub created_by: String,
	pub started_by_duty: Option<ID>,
	/// Only a script ran here: a Duty's Router or Watcher, or a called Script
	/// tool. Leave these out when you count finished work.
	pub runs_script: bool,
	/// `met`, `not_yet` or `impossible`; null while nothing judged its Goal.
	pub goal_judgment: Option<String>,
	/// When it was completed; null while it is not.
	pub completed_at: Option<String>,
	pub deadline: Option<String>,
	pub created_at: String,
	pub updated_at: String,
}

impl From<AidashTaskItem> for AidashTaskObject {
	fn from(item: AidashTaskItem) -> Self {
		Self {
			id: ID(item.id.to_string()),
			thread_id: ID(item.thread_id.to_string()),
			node: item.node,
			thread_title: item.thread_title,
			card_number: item.card_number,
			parent_id: item.parent_id.map(|id| ID(id.to_string())),
			title: item.title,
			status: item.status,
			kanban_column: item.kanban_column,
			assigned_agent: item.assigned_agent,
			created_by: item.created_by,
			started_by_duty: item.started_by_duty.map(|id| ID(id.to_string())),
			runs_script: item.runs_script,
			goal_judgment: item
				.goal_judgment
				.map(|verdict| verdict.as_str().to_owned()),
			completed_at: item.completed_at,
			deadline: item.deadline,
			created_at: item.created_at,
			updated_at: item.updated_at,
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashTaskPageObject {
	pub items: Vec<AidashTaskObject>,
	pub total: i64,
	pub limit: i64,
	pub offset: i64,
}

impl From<TypedPage<AidashTaskItem>> for AidashTaskPageObject {
	fn from(page: TypedPage<AidashTaskItem>) -> Self {
		Self {
			items: page.items.into_iter().map(Into::into).collect(),
			total: i64::try_from(page.total).unwrap_or(i64::MAX),
			limit: i64::try_from(page.limit).unwrap_or(i64::MAX),
			offset: i64::try_from(page.offset).unwrap_or(i64::MAX),
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashRunOutputObject {
	pub kind: String,
	pub id: ID,
}

impl From<AidashRunOutputItem> for AidashRunOutputObject {
	fn from(item: AidashRunOutputItem) -> Self {
		Self {
			kind: item.kind,
			id: ID(item.id.to_string()),
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashRunObject {
	pub id: ID,
	pub task_id: ID,
	pub thread_id: ID,
	pub node: String,
	pub agent_id: String,
	pub agent_version: String,
	pub status: String,
	pub control: String,
	pub started_at: String,
	pub ended_at: Option<String>,
	pub cost_nanocredits: i64,
	pub unpriced_calls: i64,
	pub outputs: Vec<AidashRunOutputObject>,
	pub outputs_hidden: bool,
}

impl From<AidashRunItem> for AidashRunObject {
	fn from(item: AidashRunItem) -> Self {
		Self {
			id: ID(item.id.to_string()),
			task_id: ID(item.task_id.to_string()),
			thread_id: ID(item.thread_id.to_string()),
			node: item.node,
			agent_id: item.agent_id,
			agent_version: item.agent_version,
			status: item.status,
			control: item.control,
			started_at: item.started_at,
			ended_at: item.ended_at,
			cost_nanocredits: item.cost_nanocredits,
			unpriced_calls: item.unpriced_calls,
			outputs: item.outputs.into_iter().map(Into::into).collect(),
			outputs_hidden: item.outputs_hidden,
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashRunPageObject {
	pub items: Vec<AidashRunObject>,
	pub total: i64,
	pub limit: i64,
	pub offset: i64,
}

impl From<TypedPage<AidashRunItem>> for AidashRunPageObject {
	fn from(page: TypedPage<AidashRunItem>) -> Self {
		Self {
			items: page.items.into_iter().map(Into::into).collect(),
			total: i64::try_from(page.total).unwrap_or(i64::MAX),
			limit: i64::try_from(page.limit).unwrap_or(i64::MAX),
			offset: i64::try_from(page.offset).unwrap_or(i64::MAX),
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashDriveFileObject {
	pub id: ID,
	pub drive_id: ID,
	pub node: String,
	pub path: String,
	pub version: i64,
	pub size: i64,
	pub media_type: String,
	pub digest: String,
	pub indexed: bool,
	pub content_url: String,
}

impl From<AidashDriveFileItem> for AidashDriveFileObject {
	fn from(item: AidashDriveFileItem) -> Self {
		Self {
			id: ID(item.id.to_string()),
			drive_id: ID(item.drive_id.to_string()),
			node: item.node,
			path: item.path,
			version: item.version,
			size: item.size,
			media_type: item.media_type,
			digest: item.digest,
			indexed: item.indexed,
			content_url: item.content_url,
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashDriveVersionObject {
	pub id: ID,
	pub drive_id: ID,
	pub node: String,
	pub version: i64,
	pub author: String,
	pub task_id: Option<ID>,
	pub created_at: String,
}

impl From<AidashDriveVersionItem> for AidashDriveVersionObject {
	fn from(item: AidashDriveVersionItem) -> Self {
		Self {
			id: ID(item.id.to_string()),
			drive_id: ID(item.drive_id.to_string()),
			node: item.node,
			version: item.version,
			author: item.author,
			task_id: item.task_id.map(|id| ID(id.to_string())),
			created_at: item.created_at,
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashDriveObject {
	pub files: Vec<AidashDriveFileObject>,
	pub total: i64,
	pub limit: i64,
	pub offset: i64,
	pub versions: Vec<AidashDriveVersionObject>,
}

impl From<AidashDriveResult> for AidashDriveObject {
	fn from(res: AidashDriveResult) -> Self {
		Self {
			files: res.files.into_iter().map(Into::into).collect(),
			total: i64::try_from(res.total).unwrap_or(i64::MAX),
			limit: i64::try_from(res.limit).unwrap_or(i64::MAX),
			offset: i64::try_from(res.offset).unwrap_or(i64::MAX),
			versions: res.versions.into_iter().map(Into::into).collect(),
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashPersonObject {
	pub subject: String,
	pub display_name: Option<String>,
	pub avatar_url: Option<String>,
	pub node_roles: Json<Value>,
	pub is_tenant_administrator: bool,
}

impl From<AidashPersonItem> for AidashPersonObject {
	fn from(item: AidashPersonItem) -> Self {
		let roles = serde_json::to_value(item.node_roles).unwrap_or_else(|_| json!({}));
		Self {
			subject: item.subject,
			display_name: item.display_name,
			avatar_url: item.avatar_url,
			node_roles: Json(roles),
			is_tenant_administrator: item.is_tenant_administrator,
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashApprovedAgentObject {
	pub node: String,
	pub id: String,
	pub version: String,
	pub name: Json<Value>,
	pub description: Option<Json<Value>>,
}

impl From<AidashApprovedAgentItem> for AidashApprovedAgentObject {
	fn from(item: AidashApprovedAgentItem) -> Self {
		Self {
			node: item.node,
			id: item.id,
			version: item.version,
			name: Json(item.name),
			description: item.description.map(Json),
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashPeopleObject {
	pub members: Vec<AidashPersonObject>,
	pub agents: Vec<AidashApprovedAgentObject>,
}

impl From<AidashPeopleResult> for AidashPeopleObject {
	fn from(res: AidashPeopleResult) -> Self {
		Self {
			members: res.members.into_iter().map(Into::into).collect(),
			agents: res.agents.into_iter().map(Into::into).collect(),
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashDutyTriggerObject {
	pub id: Option<ID>,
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

impl From<AidashDutyTriggerItem> for AidashDutyTriggerObject {
	fn from(item: AidashDutyTriggerItem) -> Self {
		Self {
			id: item.id.map(|id| ID(id.to_string())),
			kind: item.kind,
			from_node: item.from_node,
			node: item.node,
			topic: item.topic,
			collection_name: item.collection_name,
			while_busy: item.while_busy,
			schedule: item.schedule,
			time_zone: item.time_zone,
			every_seconds: item.every_seconds,
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashDutyFiringObject {
	pub id: ID,
	pub trigger_id: Option<ID>,
	pub source: String,
	pub occurred_at: String,
	pub outcome: String,
	pub task_id: Option<ID>,
	pub run_id: Option<ID>,
}

impl From<AidashDutyFiringItem> for AidashDutyFiringObject {
	fn from(item: AidashDutyFiringItem) -> Self {
		Self {
			id: ID(item.id.to_string()),
			trigger_id: item.trigger_id.map(|id| ID(id.to_string())),
			source: item.source,
			occurred_at: item.occurred_at,
			outcome: item.outcome,
			task_id: item.task_id.map(|id| ID(id.to_string())),
			run_id: item.run_id.map(|id| ID(id.to_string())),
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashDutyObject {
	pub id: ID,
	pub node: String,
	pub thread_id: ID,
	pub name: String,
	pub enabled: bool,
	pub halt: Option<String>,
	pub requester: String,
	pub triggers: Vec<AidashDutyTriggerObject>,
	pub firings: Vec<AidashDutyFiringObject>,
}

impl From<AidashDutyItem> for AidashDutyObject {
	fn from(item: AidashDutyItem) -> Self {
		Self {
			id: ID(item.id.to_string()),
			node: item.node,
			thread_id: ID(item.thread_id.to_string()),
			name: item.name,
			enabled: item.enabled,
			halt: item.halt,
			requester: item.requester,
			triggers: item.triggers.into_iter().map(Into::into).collect(),
			firings: item.firings.into_iter().map(Into::into).collect(),
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashDutyPageObject {
	pub items: Vec<AidashDutyObject>,
	pub total: i64,
	pub limit: i64,
	pub offset: i64,
}

impl From<TypedPage<AidashDutyItem>> for AidashDutyPageObject {
	fn from(page: TypedPage<AidashDutyItem>) -> Self {
		Self {
			items: page.items.into_iter().map(Into::into).collect(),
			total: i64::try_from(page.total).unwrap_or(i64::MAX),
			limit: i64::try_from(page.limit).unwrap_or(i64::MAX),
			offset: i64::try_from(page.offset).unwrap_or(i64::MAX),
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashDecisionObject {
	pub id: ID,
	pub kind: String,
	pub node: Option<String>,
	pub card_thread_id: Option<ID>,
	pub card_number: Option<i64>,
	pub waiting_since: String,
	pub waiting_seconds: i64,
	pub link: String,
}

impl From<AidashDecisionItem> for AidashDecisionObject {
	fn from(item: AidashDecisionItem) -> Self {
		Self {
			id: ID(item.id.to_string()),
			kind: item.kind,
			node: item.node,
			card_thread_id: item.card_thread_id.map(|id| ID(id.to_string())),
			card_number: item.card_number,
			waiting_since: item.waiting_since,
			waiting_seconds: item.waiting_seconds,
			link: item.link,
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashDecisionPageObject {
	pub items: Vec<AidashDecisionObject>,
	pub total: i64,
	pub limit: i64,
	pub offset: i64,
}

impl From<TypedPage<AidashDecisionItem>> for AidashDecisionPageObject {
	fn from(page: TypedPage<AidashDecisionItem>) -> Self {
		Self {
			items: page.items.into_iter().map(Into::into).collect(),
			total: i64::try_from(page.total).unwrap_or(i64::MAX),
			limit: i64::try_from(page.limit).unwrap_or(i64::MAX),
			offset: i64::try_from(page.offset).unwrap_or(i64::MAX),
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashBudgetStandingObject {
	pub id: ID,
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

impl From<AidashBudgetStandingItem> for AidashBudgetStandingObject {
	fn from(item: AidashBudgetStandingItem) -> Self {
		Self {
			id: ID(item.id.to_string()),
			scope_kind: item.scope_kind,
			scope_ref: item.scope_ref,
			period: item.period,
			soft_limit_nanocredits: item.soft_limit_nanocredits,
			hard_limit_nanocredits: item.hard_limit_nanocredits,
			spent_nanocredits: item.spent_nanocredits,
			unpriced_calls: item.unpriced_calls,
			standing: item.standing,
			window_start: item.window_start,
			next_reset: item.next_reset,
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashSpendPageObject {
	pub items: Vec<AidashBudgetStandingObject>,
	pub total: i64,
	pub limit: i64,
	pub offset: i64,
}

impl From<TypedPage<AidashBudgetStandingItem>> for AidashSpendPageObject {
	fn from(page: TypedPage<AidashBudgetStandingItem>) -> Self {
		Self {
			items: page.items.into_iter().map(Into::into).collect(),
			total: i64::try_from(page.total).unwrap_or(i64::MAX),
			limit: i64::try_from(page.limit).unwrap_or(i64::MAX),
			offset: i64::try_from(page.offset).unwrap_or(i64::MAX),
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashSettingsViewerObject {
	pub subject: String,
	pub display_name: Option<String>,
	pub time_zone: String,
	pub locale: Option<String>,
}

impl From<AidashSettingsViewer> for AidashSettingsViewerObject {
	fn from(v: AidashSettingsViewer) -> Self {
		Self {
			subject: v.subject,
			display_name: v.display_name,
			time_zone: v.time_zone,
			locale: v.locale,
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashSettingsTenantObject {
	pub name: String,
	pub label: Option<String>,
	pub default_time_zone: String,
}

impl From<AidashSettingsTenant> for AidashSettingsTenantObject {
	fn from(t: AidashSettingsTenant) -> Self {
		Self {
			name: t.name,
			label: t.label,
			default_time_zone: t.default_time_zone,
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashSettingsNodeObject {
	pub name: String,
	pub label: String,
	pub is_default: bool,
	pub default_time_zone: String,
}

impl From<AidashSettingsNode> for AidashSettingsNodeObject {
	fn from(n: AidashSettingsNode) -> Self {
		Self {
			name: n.name,
			label: n.label,
			is_default: n.is_default,
			default_time_zone: n.default_time_zone,
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashSettingsBudgetObject {
	pub id: ID,
	pub scope_kind: String,
	pub scope_ref: String,
	pub period: String,
	pub soft_limit_nanocredits: Option<i64>,
	pub hard_limit_nanocredits: Option<i64>,
}

impl From<AidashSettingsBudget> for AidashSettingsBudgetObject {
	fn from(b: AidashSettingsBudget) -> Self {
		Self {
			id: ID(b.id.to_string()),
			scope_kind: b.scope_kind,
			scope_ref: b.scope_ref,
			period: b.period,
			soft_limit_nanocredits: b.soft_limit_nanocredits,
			hard_limit_nanocredits: b.hard_limit_nanocredits,
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AidashSettingsObject {
	pub viewer: AidashSettingsViewerObject,
	pub tenant: AidashSettingsTenantObject,
	pub nodes: Vec<AidashSettingsNodeObject>,
	pub budgets: Vec<AidashSettingsBudgetObject>,
}

impl From<AidashSettingsResult> for AidashSettingsObject {
	fn from(res: AidashSettingsResult) -> Self {
		Self {
			viewer: res.viewer.into(),
			tenant: res.tenant.into(),
			nodes: res.nodes.into_iter().map(Into::into).collect(),
			budgets: res.budgets.into_iter().map(Into::into).collect(),
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AppNotificationObject {
	pub id: ID,
	pub node: Option<String>,
	pub title: String,
	pub body: String,
	pub link: Option<String>,
	pub source_kind: String,
	pub created_at: String,
	pub read_at: Option<String>,
}

/// Which notice `notify` left in the bell. `deduplicated` when its key had sent
/// that one before; what it says is not told again.
#[derive(Debug, Clone, SimpleObject)]
pub struct NoticeReceiptObject {
	pub id: ID,
	pub created_at: String,
	pub deduplicated: bool,
}

impl From<AppNotificationView> for AppNotificationObject {
	fn from(view: AppNotificationView) -> Self {
		Self {
			id: ID(view.id.to_string()),
			node: view.node,
			title: view.title,
			body: view.body,
			link: view.link,
			source_kind: view.source_kind,
			created_at: view.created_at.to_rfc3339(),
			read_at: view.read_at.map(|dt| dt.to_rfc3339()),
		}
	}
}

pub type AppSchema = Schema<QueryRoot, MutationRoot, EmptySubscription>;

static SCHEMA: LazyLock<AppSchema> =
	LazyLock::new(|| Schema::build(QueryRoot, MutationRoot, EmptySubscription).finish());

/// Returns the shared static GraphQL schema for `POST /api/app`.
pub fn schema() -> &'static AppSchema {
	&SCHEMA
}

fn invalid_error(message: impl Into<String>) -> async_graphql::Error {
	async_graphql::Error::new(message).extend_with(|_, e| {
		e.set("code", CollectionsErrorCode::Invalid.as_str());
	})
}

fn map_error(err: CollectionsError) -> async_graphql::Error {
	let code = err.code();
	let err = match err {
		CollectionsError::Server(err) if code.is_none() => return app_api_script::gql_error(err),
		err => err,
	};
	let message = err.to_string();
	let code = code.map_or(AppApiErrorCode::Internal.as_str(), |code| code.as_str());
	let details = err.details().cloned();
	async_graphql::Error::new(message).extend_with(|_, e| {
		e.set("code", code);
		if let Some(d) = details
			&& let Ok(value) = async_graphql::Value::from_json(d)
		{
			e.set("details", value);
		}
	})
}

fn is_not_found(err: &CollectionsError) -> bool {
	matches!(
		err,
		CollectionsError::Domain {
			code: CollectionsErrorCode::NotFound,
			..
		}
	)
}

fn parse_uuid(id: &ID, label: &str) -> async_graphql::Result<Uuid> {
	Uuid::parse_str(id.as_str()).map_err(|_| invalid_error(format!("invalid {label} UUID")))
}

fn parse_field_path(raw: &str) -> async_graphql::Result<FieldPath> {
	FieldPath::parse(raw).map_err(|err| map_error(err.into()))
}

fn parse_non_negative(value: Option<i32>, label: &str) -> async_graphql::Result<Option<usize>> {
	match value {
		None => Ok(None),
		Some(n) if n >= 0 => Ok(Some(n as usize)),
		Some(_) => Err(invalid_error(format!("{label} must be non-negative"))),
	}
}

fn parse_json_value<T: DeserializeOwned>(
	input: Json<Value>,
	label: &str,
) -> async_graphql::Result<T> {
	serde_json::from_value(input.0).map_err(|err| invalid_error(format!("invalid {label}: {err}")))
}

fn parse_filter(filter: Option<Json<Value>>) -> async_graphql::Result<Option<FilterExpr>> {
	let Some(raw) = filter else {
		return Ok(None);
	};
	let expr: FilterExpr = parse_json_value(raw, "filter")?;
	expr.validate().map_err(|err| map_error(err.into()))?;
	Ok(Some(expr))
}

fn parse_evidence(evidence: Option<Json<Value>>) -> async_graphql::Result<Vec<EvidenceRef>> {
	let Some(raw) = evidence else {
		return Ok(Vec::new());
	};
	parse_json_value(raw, "evidence")
}

async fn resolve_collection_ref_to_id(
	outside: &mut aidash_application::OutsideTx,
	gql: &GraphqlContext,
	caller: RecordsCaller<'_>,
	node: &str,
	collection_id: Option<ID>,
	collection_name: Option<String>,
) -> async_graphql::Result<Uuid> {
	match (collection_id, collection_name) {
		(Some(id), None) => parse_uuid(&id, "collectionId"),
		(None, Some(name)) => {
			let col = service::get_collection(
				outside,
				&gql.federation,
				caller,
				node,
				&CollectionRef::Name(name),
			)
			.await
			.map_err(map_error)?;
			Ok(col.id)
		}
		(Some(_), Some(_)) => Err(invalid_error(
			"specify either collectionId or collectionName, not both",
		)),
		(None, None) => Err(invalid_error(
			"either collectionId or collectionName is required",
		)),
	}
}

fn sorted_top_level_keys(value: &Value) -> Vec<String> {
	let Some(obj) = value.as_object() else {
		return Vec::new();
	};
	let mut keys: Vec<String> = obj.keys().cloned().collect();
	keys.sort();
	keys
}

async fn latest_changed_fields(
	outside: &mut aidash_application::OutsideTx,
	gql: &GraphqlContext,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	expected_version: i64,
	fallback: Vec<String>,
) -> Vec<String> {
	match service::get_record_version(
		outside,
		&gql.federation,
		&gql.identity,
		node,
		collection_id,
		record_id,
		expected_version,
	)
	.await
	{
		Ok(Some(version)) => version.changed_fields,
		// A caller holding NODE_USE without NODE_READ still receives a valid write outcome.
		Ok(None) | Err(_) => fallback,
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum FieldValueTypeGql {
	Text,
	Number,
	Integer,
	Boolean,
	Datetime,
}

impl From<FieldValueTypeGql> for FieldValueType {
	fn from(value: FieldValueTypeGql) -> Self {
		match value {
			FieldValueTypeGql::Text => Self::Text,
			FieldValueTypeGql::Number => Self::Number,
			FieldValueTypeGql::Integer => Self::Integer,
			FieldValueTypeGql::Boolean => Self::Boolean,
			FieldValueTypeGql::Datetime => Self::Datetime,
		}
	}
}

impl From<FieldValueType> for FieldValueTypeGql {
	fn from(value: FieldValueType) -> Self {
		match value {
			FieldValueType::Text => Self::Text,
			FieldValueType::Number => Self::Number,
			FieldValueType::Integer => Self::Integer,
			FieldValueType::Boolean => Self::Boolean,
			FieldValueType::Datetime => Self::Datetime,
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum RuleKindGql {
	Unique,
	Required,
	Type,
	Reference,
}

/// Which Tasks a list is about.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Enum)]
#[graphql(name = "TaskCoverage")]
pub enum TaskCoverageGql {
	/// Those the viewer can read.
	#[default]
	Visible,
	/// Every Task of the Tenant. Refused when one of them cannot be read.
	Complete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum SortDirectionGql {
	Asc,
	Desc,
}

impl From<SortDirectionGql> for SortDirection {
	fn from(value: SortDirectionGql) -> Self {
		match value {
			SortDirectionGql::Asc => Self::Asc,
			SortDirectionGql::Desc => Self::Desc,
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum AggregateOpGql {
	Count,
	Sum,
	Avg,
	Min,
	Max,
}

impl From<AggregateOpGql> for AggregateOp {
	fn from(value: AggregateOpGql) -> Self {
		match value {
			AggregateOpGql::Count => Self::Count,
			AggregateOpGql::Sum => Self::Sum,
			AggregateOpGql::Avg => Self::Avg,
			AggregateOpGql::Min => Self::Min,
			AggregateOpGql::Max => Self::Max,
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum ChangeKindGql {
	Inserted,
	Updated,
	Deleted,
	Restored,
}

impl From<ChangeKind> for ChangeKindGql {
	fn from(value: ChangeKind) -> Self {
		match value {
			ChangeKind::Inserted => Self::Inserted,
			ChangeKind::Updated => Self::Updated,
			ChangeKind::Deleted => Self::Deleted,
			ChangeKind::Restored => Self::Restored,
		}
	}
}

#[derive(Debug, Clone, InputObject)]
pub struct SortSpecInput {
	pub field: String,
	pub value_type: FieldValueTypeGql,
	pub direction: SortDirectionGql,
}

#[derive(Debug, Clone, InputObject)]
pub struct GroupBySpecInput {
	pub field: String,
	pub value_type: FieldValueTypeGql,
}

#[derive(Debug, Clone, InputObject)]
pub struct AggregateSpecInput {
	pub name: String,
	pub op: AggregateOpGql,
	pub field: Option<String>,
	pub value_type: Option<FieldValueTypeGql>,
}

#[derive(Debug, Clone, SimpleObject)]
pub struct MeObject {
	pub tenant: String,
	pub subject: String,
	/// A key only this app gets, and only while it acts for this person: what it
	/// seals with it, other readers of its Records cannot open. Null unless a
	/// built-in app asks.
	pub app_key: Option<String>,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(complex)]
pub struct CollectionObject {
	pub id: ID,
	pub node: String,
	pub name: String,
	pub retention_days: Option<i32>,
	pub created_by: String,
	pub created_at: String,
	pub deleted_at: Option<String>,
	pub deleted_by: Option<String>,
	pub purge_after: Option<String>,
}

#[ComplexObject]
impl CollectionObject {
	async fn rules(&self, ctx: &Context<'_>) -> async_graphql::Result<Vec<CollectionRuleObject>> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				if self.deleted_at.is_some() {
					return Ok(Vec::new());
				}
				let gql = ctx.data::<GraphqlContext>()?;
				let caller = enforce_records_read(outside, gql, &self.node).await?;
				let id = parse_uuid(&self.id, "collection id")?;
				let rules = service::list_rules(outside, &gql.federation, caller, &self.node, id)
					.await
					.map_err(map_error)?;
				Ok(rules.into_iter().map(CollectionRuleObject::from).collect())
			})
			.await
	}
}

impl From<CollectionView> for CollectionObject {
	fn from(view: CollectionView) -> Self {
		Self {
			id: ID(view.id.to_string()),
			node: view.node,
			name: view.name.into_string(),
			retention_days: view.retention_days,
			created_by: view.created_by,
			created_at: view.created_at.to_rfc3339(),
			deleted_at: view.deleted_at.map(|dt| dt.to_rfc3339()),
			deleted_by: view.deleted_by,
			purge_after: view.purge_after.map(|dt| dt.to_rfc3339()),
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct CollectionRuleObject {
	pub id: ID,
	pub collection_id: ID,
	pub field_path: String,
	pub kind: RuleKindGql,
	pub value_type: Option<FieldValueTypeGql>,
	pub target_collection_id: Option<ID>,
	pub target_collection_name: Option<String>,
	pub created_by: String,
	pub created_at: String,
}

impl From<CollectionRuleView> for CollectionRuleObject {
	fn from(view: CollectionRuleView) -> Self {
		let (kind, value_type, target_collection_id, target_collection_name) = match view.kind {
			CollectionRuleKind::Unique => (RuleKindGql::Unique, None, None, None),
			CollectionRuleKind::Required => (RuleKindGql::Required, None, None, None),
			CollectionRuleKind::Type(vt) => (RuleKindGql::Type, Some(vt.into()), None, None),
			CollectionRuleKind::Reference {
				target_collection_id,
				target_collection_name,
			} => (
				RuleKindGql::Reference,
				None,
				Some(ID(target_collection_id.to_string())),
				target_collection_name,
			),
		};
		Self {
			id: ID(view.id.to_string()),
			collection_id: ID(view.collection_id.to_string()),
			field_path: view.field_path.into_string(),
			kind,
			value_type,
			target_collection_id,
			target_collection_name,
			created_by: view.created_by,
			created_at: view.created_at.to_rfc3339(),
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct RuleViolationObject {
	pub record_id: ID,
	pub rule_id: ID,
	pub field_path: String,
	pub rule_kind: String,
	pub message: String,
}

impl From<RecordRuleViolationView> for RuleViolationObject {
	fn from(view: RecordRuleViolationView) -> Self {
		Self {
			record_id: ID(view.record_id.to_string()),
			rule_id: ID(view.violation.rule_id.to_string()),
			field_path: view.violation.field_path,
			rule_kind: view.violation.rule_kind,
			message: view.violation.message,
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct RecordObject {
	pub id: ID,
	pub collection_id: ID,
	pub version: i64,
	pub data: Json<Value>,
	pub created_by: String,
	pub created_at: String,
	pub updated_by: String,
	pub updated_at: String,
	pub deleted_at: Option<String>,
	pub deleted_by: Option<String>,
	pub purge_after: Option<String>,
}

impl From<RecordView> for RecordObject {
	fn from(view: RecordView) -> Self {
		Self {
			id: ID(view.id.to_string()),
			collection_id: ID(view.collection_id.to_string()),
			version: view.version,
			data: Json(view.data),
			created_by: view.created_by,
			created_at: view.created_at.to_rfc3339(),
			updated_by: view.updated_by,
			updated_at: view.updated_at.to_rfc3339(),
			deleted_at: view.deleted_at.map(|dt| dt.to_rfc3339()),
			deleted_by: view.deleted_by,
			purge_after: view.purge_after.map(|dt| dt.to_rfc3339()),
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct RecordPageObject {
	pub records: Vec<RecordObject>,
	pub total: i64,
	pub limit: i64,
	pub offset: i64,
	pub references: Json<Value>,
}

#[derive(Debug, Clone, SimpleObject)]
pub struct WriteProvenanceObject {
	pub changed_by: String,
	pub changed_at: String,
	pub run_id: Option<ID>,
	pub app_version_id: Option<ID>,
	pub script_tool_version: Option<String>,
	pub cause_event_id: Option<ID>,
}

#[derive(Debug, Clone, SimpleObject)]
#[graphql(complex)]
pub struct RecordVersionObject {
	pub id: ID,
	pub record_id: ID,
	pub collection_id: ID,
	pub version: i64,
	pub change_kind: ChangeKindGql,
	pub data: Json<Value>,
	pub changed_fields: Vec<String>,
	pub provenance: WriteProvenanceObject,
	pub evidence: Json<Value>,
	#[graphql(skip)]
	pub node: String,
	#[graphql(skip)]
	pub parsed_evidence: Vec<EvidenceRef>,
	#[graphql(skip)]
	pub run_uuid: Option<Uuid>,
}

#[ComplexObject]
impl RecordVersionObject {
	/// Typed link to the Run recorded in provenance, if declared and readable (#1866 d11).
	async fn run(&self, ctx: &Context<'_>) -> async_graphql::Result<Option<AidashRunObject>> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let Some(run_id) = self.run_uuid else {
					return Ok(None);
				};
				let gql = ctx.data::<GraphqlContext>()?;
				let value = aidash_data::load_run_for_version(
					outside,
					&gql.federation,
					&gql.identity,
					&gql.scope,
					run_id,
				)
				.await
				.map_err(app_api_script::gql_error)?;
				Ok(value.map(Into::into))
			})
			.await
	}

	/// Typed links to Drive Versions cited in evidence, if declared and readable (#1866 d11).
	async fn evidence_drive_versions(
		&self,
		ctx: &Context<'_>,
	) -> async_graphql::Result<Vec<AidashDriveVersionObject>> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let items = aidash_data::load_evidence_drive_versions(
					outside,
					&gql.federation,
					&gql.identity,
					&gql.scope,
					&self.node,
					&self.parsed_evidence,
				)
				.await
				.map_err(app_api_script::gql_error)?;
				Ok(items.into_iter().map(Into::into).collect())
			})
			.await
	}
}

impl RecordVersionObject {
	fn from_view(node: String, view: RecordVersionView) -> async_graphql::Result<Self> {
		let evidence = serde_json::to_value(&view.evidence)
			.map_err(|err| async_graphql::Error::new(err.to_string()))?;
		let run_uuid = view.provenance.run_id;
		Ok(Self {
			id: ID(view.id.to_string()),
			record_id: ID(view.record_id.to_string()),
			collection_id: ID(view.collection_id.to_string()),
			version: view.version,
			change_kind: view.change_kind.into(),
			data: Json(view.data),
			changed_fields: view.changed_fields,
			provenance: WriteProvenanceObject {
				changed_by: view.provenance.changed_by,
				changed_at: view.provenance.changed_at.to_rfc3339(),
				run_id: run_uuid.map(|id| ID(id.to_string())),
				app_version_id: view.provenance.app_version_id.map(|id| ID(id.to_string())),
				script_tool_version: view.provenance.script_tool_version,
				cause_event_id: view.provenance.cause_event_id.map(|id| ID(id.to_string())),
			},
			evidence: Json(evidence),
			node,
			parsed_evidence: view.evidence,
			run_uuid,
		})
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct AggregateRowObject {
	pub groups: Json<Value>,
	pub total_count: i64,
	pub values: Json<Value>,
	pub skipped: Json<Value>,
}

impl AggregateRowObject {
	fn from_result(row: AggregateRowResult) -> async_graphql::Result<Self> {
		let skipped = serde_json::to_value(row.skipped)
			.map_err(|err| async_graphql::Error::new(err.to_string()))?;
		Ok(Self {
			groups: Json(Value::Object(row.groups)),
			total_count: row.total_count,
			values: Json(Value::Object(row.values)),
			skipped: Json(skipped),
		})
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct RecordWriteResultObject {
	pub record: RecordObject,
	pub version: i64,
	pub changed_fields: Vec<String>,
}

#[derive(Debug, Clone, SimpleObject)]
pub struct BatchOpOutcomeObject {
	pub change_kind: ChangeKindGql,
	pub record: RecordObject,
}

impl From<BatchOpOutcome> for BatchOpOutcomeObject {
	fn from(outcome: BatchOpOutcome) -> Self {
		Self {
			change_kind: outcome.change_kind.into(),
			record: RecordObject::from(outcome.record),
		}
	}
}

#[derive(Debug, Clone, SimpleObject)]
pub struct PlacementSettingsObject {
	pub placement_id: Option<ID>,
	pub node: Option<String>,
	pub name: String,
	pub settings: Json<Value>,
}

pub struct QueryRoot;

// Sibling root fields run serially on the request's Tokio task so multi-alias
// queries never open concurrent database transactions on one task (#1853).
#[Object(serial)]
impl QueryRoot {
	async fn me(&self, ctx: &Context<'_>) -> async_graphql::Result<MeObject> {
		let gql = ctx.data::<GraphqlContext>()?;
		Ok(MeObject {
			tenant: gql.identity.tenant.clone(),
			subject: gql.identity.subject.clone(),
			app_key: gql
				.scope
				.builtin_app()
				.map(|app| scope_token::person_key(&gql.federation, &gql.identity, app))
				.transpose()
				.map_err(app_api_script::gql_error)?,
		})
	}

	/// The settings of the page's own Placement. A Script tool has none, so one
	/// of a built-in app names a Placement of that app by its `id`, and reads it
	/// only when this person may open it.
	async fn placement_settings(
		&self,
		ctx: &Context<'_>,
		id: Option<ID>,
	) -> async_graphql::Result<Option<PlacementSettingsObject>> {
		let gql = ctx.data::<GraphqlContext>()?;
		let named = id.map(|id| parse_uuid(&id, "placement id")).transpose()?;
		let own = gql.scope.placement.as_ref();
		let own_id = own.and_then(|placement| placement.placement_id());
		if own.is_some() && named.is_some() && named != own_id {
			return Ok(None);
		}
		let app = gql.scope.builtin_app();
		if let Some(placement_id) = own_id.or(named.filter(|_| own.is_none() && app.is_some())) {
			return gql
				.turn(async |outside| {
					let mut access =
						crate::database::native::Open::with(outside, async |opening| {
							open_app_access(&opening, &gql.store, &gql.identity, &gql.scope).await
						})
						.await
						.map_err(app_api_script::gql_error)?;
					let spec = match (own, app) {
						(None, Some(app)) => {
							crate::apps::tenant_apps::reach::spec_shown(
								&mut access,
								&app.id,
								placement_id,
							)
							.await
						}
						_ => {
							crate::apps::tenant_apps::trials::spec_of_place(
								&mut **access.tx,
								&gql.identity.tenant,
								&gql.identity.subject,
								placement_id,
							)
							.await
						}
					};
					let spec = access
						.finish(spec)
						.await
						.map_err(app_api_script::gql_error)?;
					Ok(spec.map(|spec| PlacementSettingsObject {
						placement_id: Some(ID(spec.id.to_string())),
						node: spec.node.map(|node| node.to_string()),
						name: spec.name,
						settings: Json(spec.settings),
					}))
				})
				.await;
		}
		let Some(placement) = own else {
			return Ok(None);
		};
		let node = match placement {
			aidash_domain::app_api::PlacementScope::Node { node, .. } => Some(node.to_string()),
			aidash_domain::app_api::PlacementScope::Tenant { .. } => None,
		};
		Ok(Some(PlacementSettingsObject {
			placement_id: placement.placement_id().map(|id| ID(id.to_string())),
			node,
			name: String::new(),
			settings: Json(gql.scope.placement_settings.clone()),
		}))
	}

	/// The Agents the calling app asks, and whether this person can use each on
	/// `node`. A button of an unavailable one is disabled (#1658 d46).
	async fn app_agents(
		&self,
		ctx: &Context<'_>,
		node: String,
	) -> async_graphql::Result<Vec<AppAgentObject>> {
		let gql = ctx.data::<GraphqlContext>()?;
		gql.turn(async |outside| {
			let listed = async {
				let node = app_api_script::node_of(&gql.scope, &node)?;
				app_agents(outside, &gql.store, &gql.identity, &gql.scope, &node).await
			}
			.await;
			listed.map_err(app_api_script::gql_error)
		})
		.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn tasks(
		&self,
		ctx: &Context<'_>,
		node: Option<String>,
		filter: Option<Json<Value>>,
		sort: Option<Vec<SortSpecInput>>,
		limit: Option<i32>,
		offset: Option<i32>,
		#[graphql(default)] coverage: TaskCoverageGql,
	) -> async_graphql::Result<AidashTaskPageObject> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let mut params = parse_aidash_params(ctx, node, filter, sort, limit, offset)?;
				params.complete = coverage == TaskCoverageGql::Complete;
				let page = aidash_data::list_tasks(
					outside,
					&gql.federation,
					&gql.identity,
					&gql.scope,
					&params,
				)
				.await
				.map_err(app_api_script::gql_error)?;
				Ok(AidashTaskPageObject::from(page))
			})
			.await
	}

	async fn runs(
		&self,
		ctx: &Context<'_>,
		node: Option<String>,
		filter: Option<Json<Value>>,
		sort: Option<Vec<SortSpecInput>>,
		limit: Option<i32>,
		offset: Option<i32>,
	) -> async_graphql::Result<AidashRunPageObject> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let params = parse_aidash_params(ctx, node, filter, sort, limit, offset)?;
				let page = aidash_data::list_runs(
					outside,
					&gql.federation,
					&gql.identity,
					&gql.scope,
					&params,
				)
				.await
				.map_err(app_api_script::gql_error)?;
				Ok(AidashRunPageObject::from(page))
			})
			.await
	}

	/// How the work on a Node stands for the viewer: current states, how attempts
	/// ended, stopped Cards and tainted Deliverables, as the Node's own report
	/// gives them. The JSON is a `ReportSnapshot`.
	async fn work_report(
		&self,
		ctx: &Context<'_>,
		node: String,
	) -> async_graphql::Result<Json<ReportSnapshot>> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let report = aidash_data::work_report(
					outside,
					&gql.federation,
					&gql.identity,
					&gql.scope,
					&node,
				)
				.await
				.map_err(app_api_script::gql_error)?;
				Ok(Json(report))
			})
			.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn drive(
		&self,
		ctx: &Context<'_>,
		node: Option<String>,
		version: Option<i64>,
		filter: Option<Json<Value>>,
		sort: Option<Vec<SortSpecInput>>,
		limit: Option<i32>,
		offset: Option<i32>,
	) -> async_graphql::Result<AidashDriveObject> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let params = parse_aidash_params(ctx, node, filter, sort, limit, offset)?;
				let value = aidash_data::list_drive(
					outside,
					&gql.federation,
					&gql.identity,
					&gql.scope,
					&params,
					version,
					aidash_data::DriveSelection {
						files: ctx.look_ahead().field("files").exists(),
						versions: ctx.look_ahead().field("versions").exists(),
						total: ctx.look_ahead().field("total").exists(),
					},
				)
				.await
				.map_err(app_api_script::gql_error)?;
				Ok(AidashDriveObject::from(value))
			})
			.await
	}

	async fn people(
		&self,
		ctx: &Context<'_>,
		node: Option<String>,
		filter: Option<Json<Value>>,
		sort: Option<Vec<SortSpecInput>>,
		limit: Option<i32>,
		offset: Option<i32>,
	) -> async_graphql::Result<AidashPeopleObject> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let params = parse_aidash_params(ctx, node, filter, sort, limit, offset)?;
				let value = aidash_data::list_people(
					outside,
					&gql.federation,
					&gql.identity,
					&gql.scope,
					&params,
					ctx.look_ahead().field("agents").exists(),
				)
				.await
				.map_err(app_api_script::gql_error)?;
				Ok(AidashPeopleObject::from(value))
			})
			.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn duties(
		&self,
		ctx: &Context<'_>,
		node: Option<String>,
		filter: Option<Json<Value>>,
		sort: Option<Vec<SortSpecInput>>,
		limit: Option<i32>,
		offset: Option<i32>,
		firing_limit: Option<i32>,
		firing_offset: Option<i32>,
	) -> async_graphql::Result<AidashDutyPageObject> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let params = parse_aidash_params(ctx, node, filter, sort, limit, offset)?;
				let page = aidash_data::list_duties(
					outside,
					&gql.federation,
					&gql.identity,
					&gql.scope,
					&params,
					parse_non_negative(firing_limit, "firingLimit")?,
					parse_non_negative(firing_offset, "firingOffset")?,
				)
				.await
				.map_err(app_api_script::gql_error)?;
				Ok(AidashDutyPageObject::from(page))
			})
			.await
	}

	async fn decisions(
		&self,
		ctx: &Context<'_>,
		node: Option<String>,
		filter: Option<Json<Value>>,
		sort: Option<Vec<SortSpecInput>>,
		limit: Option<i32>,
		offset: Option<i32>,
	) -> async_graphql::Result<AidashDecisionPageObject> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let params = parse_aidash_params(ctx, node, filter, sort, limit, offset)?;
				let page = aidash_data::list_decisions(
					outside,
					&gql.federation,
					&gql.identity,
					&gql.scope,
					&params,
				)
				.await
				.map_err(app_api_script::gql_error)?;
				Ok(AidashDecisionPageObject::from(page))
			})
			.await
	}

	async fn spend(
		&self,
		ctx: &Context<'_>,
		node: Option<String>,
		filter: Option<Json<Value>>,
		sort: Option<Vec<SortSpecInput>>,
		limit: Option<i32>,
		offset: Option<i32>,
	) -> async_graphql::Result<AidashSpendPageObject> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let params = parse_aidash_params(ctx, node, filter, sort, limit, offset)?;
				let page = aidash_data::list_spend(
					outside,
					&gql.federation,
					&gql.identity,
					&gql.scope,
					&params,
				)
				.await
				.map_err(app_api_script::gql_error)?;
				Ok(AidashSpendPageObject::from(page))
			})
			.await
	}

	async fn settings(
		&self,
		ctx: &Context<'_>,
		node: Option<String>,
	) -> async_graphql::Result<AidashSettingsObject> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let value = aidash_data::get_settings(
					outside,
					&gql.federation,
					&gql.identity,
					&gql.scope,
					node.as_deref(),
					gql.request_locale.as_deref(),
					aidash_data::SettingsSelection {
						viewer: ctx.look_ahead().field("viewer").exists(),
						budgets: ctx.look_ahead().field("budgets").exists(),
					},
				)
				.await
				.map_err(app_api_script::gql_error)?;
				Ok(AidashSettingsObject::from(value))
			})
			.await
	}

	async fn my_notifications(
		&self,
		ctx: &Context<'_>,
		limit: Option<i32>,
	) -> async_graphql::Result<Vec<AppNotificationObject>> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let parsed_limit = parse_non_negative(limit, "limit")?;
				let items = aidash_data::list_my_notifications(
					outside,
					&gql.federation,
					&gql.identity,
					&gql.scope,
					parsed_limit,
				)
				.await
				.map_err(app_api_script::gql_error)?;
				Ok(items.into_iter().map(AppNotificationObject::from).collect())
			})
			.await
	}

	async fn collections(
		&self,
		ctx: &Context<'_>,
		node: String,
		#[graphql(default = false)] include_deleted: bool,
	) -> async_graphql::Result<Vec<CollectionObject>> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let caller = enforce_records_read(outside, gql, &node).await?;
				let list = service::list_collections(
					outside,
					&gql.federation,
					caller,
					&node,
					include_deleted,
				)
				.await
				.map_err(map_error)?;
				Ok(list.into_iter().map(CollectionObject::from).collect())
			})
			.await
	}

	async fn collection(
		&self,
		ctx: &Context<'_>,
		node: String,
		id: Option<ID>,
		name: Option<String>,
	) -> async_graphql::Result<Option<CollectionObject>> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let caller = enforce_records_read(outside, gql, &node).await?;
				let col_ref = match (id, name) {
					(Some(id), None) => CollectionRef::Id(parse_uuid(&id, "id")?),
					(None, Some(name)) => CollectionRef::Name(name),
					(Some(_), Some(_)) => {
						return Err(invalid_error("specify either id or name, not both"));
					}
					(None, None) => return Err(invalid_error("either id or name is required")),
				};
				match service::get_collection(outside, &gql.federation, caller, &node, &col_ref)
					.await
				{
					Ok(col) => Ok(Some(CollectionObject::from(col))),
					Err(err) if is_not_found(&err) => Ok(None),
					Err(err) => Err(map_error(err)),
				}
			})
			.await
	}

	async fn collection_rule_violations(
		&self,
		ctx: &Context<'_>,
		node: String,
		collection_id: Option<ID>,
		collection_name: Option<String>,
	) -> async_graphql::Result<Vec<RuleViolationObject>> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let caller = enforce_records_read(outside, gql, &node).await?;
				let col_id = resolve_collection_ref_to_id(
					outside,
					gql,
					caller,
					&node,
					collection_id,
					collection_name,
				)
				.await?;
				let violations = service::list_rule_violations(
					outside,
					&gql.federation,
					caller,
					&node,
					col_id,
					None,
				)
				.await
				.map_err(map_error)?;
				Ok(violations
					.into_iter()
					.map(RuleViolationObject::from)
					.collect())
			})
			.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn records(
		&self,
		ctx: &Context<'_>,
		node: String,
		collection_id: Option<ID>,
		collection_name: Option<String>,
		filter: Option<Json<Value>>,
		sort: Option<Vec<SortSpecInput>>,
		limit: Option<i32>,
		offset: Option<i32>,
		#[graphql(default = false)] include_deleted: bool,
		include_references: Option<Vec<String>>,
	) -> async_graphql::Result<RecordPageObject> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let caller = enforce_records_read(outside, gql, &node).await?;
				let col_id = resolve_collection_ref_to_id(
					outside,
					gql,
					caller,
					&node,
					collection_id,
					collection_name,
				)
				.await?;
				let parsed_filter = parse_filter(filter)?;
				let parsed_sort = sort
					.unwrap_or_default()
					.into_iter()
					.map(|spec| {
						Ok(SortSpec {
							field: parse_field_path(&spec.field)?,
							value_type: spec.value_type.into(),
							direction: spec.direction.into(),
						})
					})
					.collect::<async_graphql::Result<Vec<_>>>()?;
				let params = RecordQueryParams {
					filter: parsed_filter,
					sort: parsed_sort,
					limit: parse_non_negative(limit, "limit")?,
					offset: parse_non_negative(offset, "offset")?,
					include_deleted,
					include_references: include_references.unwrap_or_default(),
				};
				let page = service::query_records(
					outside,
					&gql.federation,
					caller,
					&node,
					col_id,
					&params,
				)
				.await
				.map_err(map_error)?;
				let references = serde_json::to_value(page.references)
					.map_err(|err| async_graphql::Error::new(err.to_string()))?;
				Ok(RecordPageObject {
					records: page.records.into_iter().map(RecordObject::from).collect(),
					total: i64::try_from(page.total).unwrap_or(i64::MAX),
					limit: i64::try_from(page.limit).unwrap_or(i64::MAX),
					offset: i64::try_from(page.offset).unwrap_or(i64::MAX),
					references: Json(references),
				})
			})
			.await
	}

	async fn record(
		&self,
		ctx: &Context<'_>,
		node: String,
		collection_id: Option<ID>,
		collection_name: Option<String>,
		id: ID,
		#[graphql(default = false)] include_deleted: bool,
	) -> async_graphql::Result<Option<RecordObject>> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let caller = enforce_records_read(outside, gql, &node).await?;
				let col_id = resolve_collection_ref_to_id(
					outside,
					gql,
					caller,
					&node,
					collection_id,
					collection_name,
				)
				.await?;
				let record_id = parse_uuid(&id, "id")?;
				match service::get_record(
					outside,
					&gql.federation,
					caller,
					&node,
					col_id,
					record_id,
					include_deleted,
				)
				.await
				{
					Ok(record) => Ok(Some(RecordObject::from(record))),
					Err(err) if is_not_found(&err) => Ok(None),
					Err(err) => Err(map_error(err)),
				}
			})
			.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn record_versions(
		&self,
		ctx: &Context<'_>,
		node: String,
		collection_id: Option<ID>,
		collection_name: Option<String>,
		record_id: ID,
		limit: Option<i32>,
		offset: Option<i32>,
	) -> async_graphql::Result<Vec<RecordVersionObject>> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let caller = enforce_records_read(outside, gql, &node).await?;
				let col_id = resolve_collection_ref_to_id(
					outside,
					gql,
					caller,
					&node,
					collection_id,
					collection_name,
				)
				.await?;
				let parsed_record_id = parse_uuid(&record_id, "recordId")?;
				let versions = service::list_record_versions(
					outside,
					&gql.federation,
					caller,
					&node,
					col_id,
					parsed_record_id,
					parse_non_negative(limit, "limit")?,
					parse_non_negative(offset, "offset")?,
				)
				.await
				.map_err(map_error)?;
				versions
					.into_iter()
					.map(|v| RecordVersionObject::from_view(node.clone(), v))
					.collect()
			})
			.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn aggregate_records(
		&self,
		ctx: &Context<'_>,
		node: String,
		collection_id: Option<ID>,
		collection_name: Option<String>,
		filter: Option<Json<Value>>,
		group_by: Option<Vec<GroupBySpecInput>>,
		aggregates: Vec<AggregateSpecInput>,
	) -> async_graphql::Result<Vec<AggregateRowObject>> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let caller = enforce_records_read(outside, gql, &node).await?;
				let col_id = resolve_collection_ref_to_id(
					outside,
					gql,
					caller,
					&node,
					collection_id,
					collection_name,
				)
				.await?;
				let parsed_filter = parse_filter(filter)?;
				let parsed_group_by = group_by
					.unwrap_or_default()
					.into_iter()
					.map(|spec| {
						Ok(GroupBySpec {
							field: parse_field_path(&spec.field)?,
							value_type: spec.value_type.into(),
						})
					})
					.collect::<async_graphql::Result<Vec<_>>>()?;
				let parsed_aggregates = aggregates
					.into_iter()
					.map(|spec| {
						let field = spec.field.as_deref().map(parse_field_path).transpose()?;
						let agg = AggregateSpec {
							name: spec.name,
							op: spec.op.into(),
							field,
							value_type: spec.value_type.map(Into::into),
						};
						agg.validate().map_err(|err| map_error(err.into()))?;
						Ok(agg)
					})
					.collect::<async_graphql::Result<Vec<_>>>()?;
				let params = AggregateParams {
					filter: parsed_filter,
					group_by: parsed_group_by,
					aggregates: parsed_aggregates,
					include_deleted: false,
				};
				let rows = service::aggregate_records(
					outside,
					&gql.federation,
					caller,
					&node,
					col_id,
					&params,
				)
				.await
				.map_err(map_error)?;
				rows.into_iter()
					.map(AggregateRowObject::from_result)
					.collect()
			})
			.await
	}

	async fn script_tool(
		&self,
		ctx: &Context<'_>,
		node: String,
		id: String,
		version: String,
	) -> async_graphql::Result<ScriptToolInfoObject> {
		let gql = ctx.data::<GraphqlContext>()?;
		gql.turn(async |outside| {
			app_api_script::tools::script_tool(
				outside,
				&gql.federation,
				&gql.identity,
				&gql.scope,
				&node,
				&id,
				&version,
			)
			.await
			.map_err(app_api_script::gql_error)
		})
		.await
	}
}

pub struct MutationRoot;

#[Object]
impl MutationRoot {
	/// Sends a notice strictly to the acting person's bell (no recipient argument; #1866 d13).
	/// A repeat with the same `idempotencyKey` sends nothing and returns the ID and time of the
	/// first notice. The key belongs to the person and to the Duty or app that sends.
	async fn notify(
		&self,
		ctx: &Context<'_>,
		title: String,
		body: String,
		link: Option<String>,
		idempotency_key: Option<String>,
	) -> async_graphql::Result<NoticeReceiptObject> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let receipt = aidash_data::send_notification(
					outside,
					&gql.federation,
					&gql.identity,
					&gql.scope,
					&title,
					&body,
					link.as_deref(),
					idempotency_key.as_deref(),
				)
				.await
				.map_err(app_api_script::gql_error)?;
				Ok(NoticeReceiptObject {
					id: ID(receipt.id.to_string()),
					created_at: receipt.created_at.to_rfc3339(),
					deduplicated: receipt.deduplicated,
				})
			})
			.await
	}

	/// Marks one of the acting person's notifications as read.
	async fn mark_notification_read(
		&self,
		ctx: &Context<'_>,
		id: ID,
	) -> async_graphql::Result<bool> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let notice_id = parse_uuid(&id, "id")?;
				aidash_data::mark_notification_read(
					outside,
					&gql.federation,
					&gql.identity,
					&gql.scope,
					notice_id,
				)
				.await
				.map_err(app_api_script::gql_error)
			})
			.await
	}

	async fn create_collection(
		&self,
		ctx: &Context<'_>,
		node: String,
		name: String,
		retention_days: Option<i32>,
	) -> async_graphql::Result<CollectionObject> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let caller = enforce_records_write(outside, ctx, gql, &node).await?;
				let created = service::create_collection(
					outside,
					&gql.federation,
					caller,
					&node,
					&name,
					retention_days,
				)
				.await
				.map_err(map_error)?;
				Ok(CollectionObject::from(created))
			})
			.await
	}

	async fn delete_collection(
		&self,
		ctx: &Context<'_>,
		node: String,
		id: Option<ID>,
		name: Option<String>,
	) -> async_graphql::Result<CollectionObject> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let caller = enforce_records_write(outside, ctx, gql, &node).await?;
				let col_id =
					resolve_collection_ref_to_id(outside, gql, caller, &node, id, name).await?;
				let deleted =
					service::delete_collection(outside, &gql.federation, caller, &node, col_id)
						.await
						.map_err(map_error)?;
				Ok(CollectionObject::from(deleted))
			})
			.await
	}

	async fn restore_collection(
		&self,
		ctx: &Context<'_>,
		node: String,
		id: ID,
	) -> async_graphql::Result<CollectionObject> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let caller = enforce_records_write(outside, ctx, gql, &node).await?;
				let col_id = parse_uuid(&id, "id")?;
				let restored =
					service::restore_collection(outside, &gql.federation, caller, &node, col_id)
						.await
						.map_err(map_error)?;
				Ok(CollectionObject::from(restored))
			})
			.await
	}

	async fn update_collection_retention(
		&self,
		ctx: &Context<'_>,
		node: String,
		id: Option<ID>,
		name: Option<String>,
		retention_days: Option<i32>,
	) -> async_graphql::Result<CollectionObject> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let caller = enforce_records_write(outside, ctx, gql, &node).await?;
				let col_id =
					resolve_collection_ref_to_id(outside, gql, caller, &node, id, name).await?;
				let updated = service::update_collection_retention(
					outside,
					&gql.federation,
					caller,
					&node,
					col_id,
					retention_days,
				)
				.await
				.map_err(map_error)?;
				Ok(CollectionObject::from(updated))
			})
			.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn set_collection_rule(
		&self,
		ctx: &Context<'_>,
		node: String,
		collection_id: Option<ID>,
		collection_name: Option<String>,
		field_path: String,
		rule_kind: RuleKindGql,
		value_type: Option<FieldValueTypeGql>,
		target_collection_id: Option<ID>,
		target_collection_name: Option<String>,
	) -> async_graphql::Result<CollectionRuleObject> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let caller = enforce_records_write(outside, ctx, gql, &node).await?;
				let col_id = resolve_collection_ref_to_id(
					outside,
					gql,
					caller,
					&node,
					collection_id,
					collection_name,
				)
				.await?;
				let spec = match rule_kind {
					RuleKindGql::Unique => {
						if value_type.is_some()
							|| target_collection_id.is_some()
							|| target_collection_name.is_some()
						{
							return Err(invalid_error(
								"UNIQUE rule does not accept valueType or targetCollection arguments",
							));
						}
						CollectionRuleSpec::Unique
					}
					RuleKindGql::Required => {
						if value_type.is_some()
							|| target_collection_id.is_some()
							|| target_collection_name.is_some()
						{
							return Err(invalid_error(
								"REQUIRED rule does not accept valueType or targetCollection arguments",
							));
						}
						CollectionRuleSpec::Required
					}
					RuleKindGql::Type => {
						if target_collection_id.is_some() || target_collection_name.is_some() {
							return Err(invalid_error(
								"TYPE rule does not accept targetCollection arguments",
							));
						}
						let Some(vt) = value_type else {
							return Err(invalid_error("TYPE rule requires valueType"));
						};
						CollectionRuleSpec::Type(vt.into())
					}
					RuleKindGql::Reference => {
						if value_type.is_some() {
							return Err(invalid_error("REFERENCE rule does not accept valueType"));
						}
						let target_collection = match (target_collection_id, target_collection_name)
						{
							(Some(id), None) => {
								CollectionRef::Id(parse_uuid(&id, "targetCollectionId")?)
							}
							(None, Some(name)) => CollectionRef::Name(name),
							(Some(_), Some(_)) => {
								return Err(invalid_error(
									"specify either targetCollectionId or targetCollectionName, not both",
								));
							}
							(None, None) => {
								return Err(invalid_error(
									"REFERENCE rule requires targetCollectionId or targetCollectionName",
								));
							}
						};
						CollectionRuleSpec::Reference { target_collection }
					}
				};
				let rule = service::set_rule(
					outside,
					&gql.federation,
					caller,
					&node,
					col_id,
					&field_path,
					&spec,
				)
				.await
				.map_err(map_error)?;
				Ok(CollectionRuleObject::from(rule))
			})
			.await
	}

	async fn remove_collection_rule(
		&self,
		ctx: &Context<'_>,
		node: String,
		collection_id: Option<ID>,
		collection_name: Option<String>,
		rule_id: ID,
	) -> async_graphql::Result<bool> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let caller = enforce_records_write(outside, ctx, gql, &node).await?;
				let col_id = resolve_collection_ref_to_id(
					outside,
					gql,
					caller,
					&node,
					collection_id,
					collection_name,
				)
				.await?;
				let parsed_rule_id = parse_uuid(&rule_id, "ruleId")?;
				service::remove_rule(
					outside,
					&gql.federation,
					caller,
					&node,
					col_id,
					parsed_rule_id,
				)
				.await
				.map_err(map_error)?;
				Ok(true)
			})
			.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn insert_record(
		&self,
		ctx: &Context<'_>,
		node: String,
		collection_id: Option<ID>,
		collection_name: Option<String>,
		data: Json<Value>,
		evidence: Option<Json<Value>>,
		idempotency_key: Option<String>,
	) -> async_graphql::Result<RecordWriteResultObject> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let caller = enforce_records_write(outside, ctx, gql, &node).await?;
				let col_id = resolve_collection_ref_to_id(
					outside,
					gql,
					caller,
					&node,
					collection_id,
					collection_name,
				)
				.await?;
				let call_context = write_context(
					gql,
					"insert",
					&node,
					col_id,
					idempotency_key.as_deref(),
					&json!({ "data": data.0, "evidence": evidence.as_ref().map(|given| &given.0) }),
				)?;
				let parsed_evidence = parse_evidence(evidence)?;
				let changed_fields = sorted_top_level_keys(&data.0);
				let record = service::insert_record(
					outside,
					&gql.federation,
					caller,
					&node,
					col_id,
					None,
					&data.0,
					parsed_evidence,
					&call_context,
				)
				.await
				.map_err(map_error)?;
				let version = record.version;
				Ok(RecordWriteResultObject {
					record: RecordObject::from(record),
					version,
					changed_fields,
				})
			})
			.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn update_record(
		&self,
		ctx: &Context<'_>,
		node: String,
		collection_id: Option<ID>,
		collection_name: Option<String>,
		id: ID,
		expected_version: i64,
		patch: Json<Value>,
		evidence: Option<Json<Value>>,
		idempotency_key: Option<String>,
	) -> async_graphql::Result<RecordWriteResultObject> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let caller = enforce_records_write(outside, ctx, gql, &node).await?;
				let col_id = resolve_collection_ref_to_id(
					outside,
					gql,
					caller,
					&node,
					collection_id,
					collection_name,
				)
				.await?;
				let call_context = write_context(
					gql,
					"update",
					&node,
					col_id,
					idempotency_key.as_deref(),
					&json!({ "id": id.as_str(), "expected_version": expected_version, "patch": patch.0, "evidence": evidence.as_ref().map(|given| &given.0) }),
				)?;
				let record_id = parse_uuid(&id, "id")?;
				let parsed_evidence = parse_evidence(evidence)?;
				let record = service::update_record(
					outside,
					&gql.federation,
					caller,
					&node,
					col_id,
					record_id,
					expected_version,
					&patch.0,
					parsed_evidence,
					&call_context,
				)
				.await
				.map_err(map_error)?;
				let version = record.version;
				let changed_fields = if ctx.look_ahead().field("changedFields").exists() {
					latest_changed_fields(
						outside,
						gql,
						&node,
						col_id,
						record.id,
						version,
						sorted_top_level_keys(&patch.0),
					)
					.await
				} else {
					Vec::new()
				};
				Ok(RecordWriteResultObject {
					record: RecordObject::from(record),
					version,
					changed_fields,
				})
			})
			.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn delete_record(
		&self,
		ctx: &Context<'_>,
		node: String,
		collection_id: Option<ID>,
		collection_name: Option<String>,
		id: ID,
		expected_version: i64,
		evidence: Option<Json<Value>>,
		idempotency_key: Option<String>,
	) -> async_graphql::Result<RecordWriteResultObject> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let caller = enforce_records_write(outside, ctx, gql, &node).await?;
				let col_id = resolve_collection_ref_to_id(
					outside,
					gql,
					caller,
					&node,
					collection_id,
					collection_name,
				)
				.await?;
				let call_context = write_context(
					gql,
					"delete",
					&node,
					col_id,
					idempotency_key.as_deref(),
					&json!({ "id": id.as_str(), "expected_version": expected_version, "evidence": evidence.as_ref().map(|given| &given.0) }),
				)?;
				let record_id = parse_uuid(&id, "id")?;
				let parsed_evidence = parse_evidence(evidence)?;
				let record = service::delete_record(
					outside,
					&gql.federation,
					caller,
					&node,
					col_id,
					record_id,
					expected_version,
					parsed_evidence,
					&call_context,
				)
				.await
				.map_err(map_error)?;
				let version = record.version;
				Ok(RecordWriteResultObject {
					record: RecordObject::from(record),
					version,
					changed_fields: Vec::new(),
				})
			})
			.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn restore_record(
		&self,
		ctx: &Context<'_>,
		node: String,
		collection_id: Option<ID>,
		collection_name: Option<String>,
		id: ID,
		evidence: Option<Json<Value>>,
		idempotency_key: Option<String>,
	) -> async_graphql::Result<RecordWriteResultObject> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let caller = enforce_records_write(outside, ctx, gql, &node).await?;
				let col_id = resolve_collection_ref_to_id(
					outside,
					gql,
					caller,
					&node,
					collection_id,
					collection_name,
				)
				.await?;
				let call_context = write_context(
					gql,
					"restore",
					&node,
					col_id,
					idempotency_key.as_deref(),
					&json!({ "id": id.as_str(), "evidence": evidence.as_ref().map(|given| &given.0) }),
				)?;
				let record_id = parse_uuid(&id, "id")?;
				let parsed_evidence = parse_evidence(evidence)?;
				let record = service::restore_record(
					outside,
					&gql.federation,
					caller,
					&node,
					col_id,
					record_id,
					parsed_evidence,
					&call_context,
				)
				.await
				.map_err(map_error)?;
				let version = record.version;
				Ok(RecordWriteResultObject {
					record: RecordObject::from(record),
					version,
					changed_fields: Vec::new(),
				})
			})
			.await
	}

	async fn batch_write_records(
		&self,
		ctx: &Context<'_>,
		node: String,
		collection_id: Option<ID>,
		collection_name: Option<String>,
		operations: Json<Value>,
		idempotency_key: Option<String>,
	) -> async_graphql::Result<Vec<BatchOpOutcomeObject>> {
		ctx.data::<GraphqlContext>()?
			.turn(async |outside| {
				let gql = ctx.data::<GraphqlContext>()?;
				let caller = enforce_records_write(outside, ctx, gql, &node).await?;
				let col_id = resolve_collection_ref_to_id(
					outside,
					gql,
					caller,
					&node,
					collection_id,
					collection_name,
				)
				.await?;
				let call_context = write_context(
					gql,
					"batch",
					&node,
					col_id,
					idempotency_key.as_deref(),
					&operations.0,
				)?;
				let ops: Vec<BatchOp> = parse_json_value(operations, "operations")?;
				let outcomes = service::batch_write(
					outside,
					&gql.federation,
					caller,
					&node,
					col_id,
					&ops,
					Vec::new(),
					&call_context,
				)
				.await
				.map_err(map_error)?;
				Ok(outcomes
					.into_iter()
					.map(BatchOpOutcomeObject::from)
					.collect())
			})
			.await
	}

	async fn call_script_tool(
		&self,
		ctx: &Context<'_>,
		node: String,
		tool_ref: String,
		input: Option<Json<Value>>,
		idempotency_key: Option<String>,
	) -> async_graphql::Result<ScriptCallResultObject> {
		let gql = ctx.data::<GraphqlContext>()?;
		gql.turn(async |outside| {
			app_api_script::tools::call_script_tool(
				outside,
				&gql.federation,
				&gql.identity,
				&gql.scope,
				&node,
				&tool_ref,
				input.map_or(Value::Null, |Json(value)| value),
				idempotency_key.as_deref(),
			)
			.await
			.map_err(app_api_script::gql_error)
		})
		.await
	}

	// GraphQL ABI requires flat named arguments on the resolver method.
	#[allow(clippy::too_many_arguments)]
	async fn emit_event(
		&self,
		ctx: &Context<'_>,
		node: String,
		topic: String,
		payload: Json<Value>,
		key: Option<String>,
		idempotency_key: Option<String>,
		deliver_at: Option<String>,
	) -> async_graphql::Result<EmitEventResultObject> {
		let gql = ctx.data::<GraphqlContext>()?;
		let deliver_at = match deliver_at {
			Some(raw) => Some(
				chrono::DateTime::parse_from_rfc3339(&raw)
					.map(|dt| dt.with_timezone(&chrono::Utc))
					.map_err(|err| {
						app_api_script::gql_error(Error::Invalid(format!(
							"invalid RFC 3339 deliverAt timestamp: {err}"
						)))
					})?,
			),
			None => None,
		};
		gql.turn(async |outside| {
			app_api_script::events::emit_event(
				outside,
				&gql.federation,
				&gql.identity,
				&gql.scope,
				&node,
				app_api_script::events::Emission {
					topic,
					payload: payload.0,
					key,
					idempotency_key,
					deliver_at,
				},
			)
			.await
			.map_err(app_api_script::gql_error)
		})
		.await
	}

	async fn cancel_event(
		&self,
		ctx: &Context<'_>,
		node: String,
		topic: String,
		key: String,
	) -> async_graphql::Result<CancelEventResultObject> {
		let gql = ctx.data::<GraphqlContext>()?;
		gql.turn(async |outside| {
			app_api_script::events::cancel_event(
				outside,
				&gql.federation,
				&gql.identity,
				&gql.scope,
				&node,
				&topic,
				&key,
			)
			.await
			.map_err(app_api_script::gql_error)
		})
		.await
	}

	async fn generate_with_model(
		&self,
		ctx: &Context<'_>,
		input: GenerateWithModelInput,
	) -> async_graphql::Result<GenerateWithModelResultObject> {
		let gql = ctx.data::<GraphqlContext>()?;
		gql.turn(async |outside| {
			app_api_script::model::generate_with_model(
				outside,
				&gql.federation,
				&gql.identity,
				&gql.scope,
				input,
			)
			.await
			.map_err(app_api_script::gql_error)
		})
		.await
	}

	async fn start_agent(
		&self,
		ctx: &Context<'_>,
		input: ScriptAgentCallInput,
	) -> async_graphql::Result<ScriptAgentResultObject> {
		let gql = ctx.data::<GraphqlContext>()?;
		gql.turn(async |outside| {
			app_api_script::agents::start_agent(
				outside,
				&gql.federation,
				&gql.identity,
				&gql.scope,
				input,
			)
			.await
			.map_err(app_api_script::gql_error)
		})
		.await
	}

	async fn run_agent(
		&self,
		ctx: &Context<'_>,
		input: ScriptAgentCallInput,
		timeout_secs: Option<i64>,
	) -> async_graphql::Result<ScriptAgentResultObject> {
		let gql = ctx.data::<GraphqlContext>()?;
		let secs = timeout_secs.unwrap_or(600).clamp(1, 600) as u64;
		gql.turn(async |outside| {
			app_api_script::agents::run_agent(
				outside,
				&gql.federation,
				&gql.identity,
				&gql.scope,
				input,
				std::time::Duration::from_secs(secs),
			)
			.await
			.map_err(app_api_script::gql_error)
		})
		.await
	}

	async fn write_log(
		&self,
		ctx: &Context<'_>,
		input: WriteLogInput,
	) -> async_graphql::Result<WriteLogResultObject> {
		let gql = ctx.data::<GraphqlContext>()?;
		gql.turn(async |outside| {
			app_api_script::logs::write_log(
				outside,
				&gql.federation,
				&gql.identity,
				&gql.scope,
				input,
			)
			.await
			.map_err(app_api_script::gql_error)
		})
		.await
	}
}

fn json_error_response(status: StatusCode, message: impl Into<String>) -> Response {
	let body = json!({ "error": message.into() });
	Response::new(status)
		.with_body(serde_json::to_vec(&body).expect("error envelope serializes"))
		.with_header("Content-Type", "application/json")
}

/// Executes a GraphQL query or mutation against the static versioned collections schema.
#[post("/api/app", name = "app-graphql", auth = "protected")]
pub async fn graphql(
	#[inject] f: Federation,
	#[inject] actor: Actor,
	request: Request,
) -> ViewResult<Response> {
	let Actor::Subject(identity) = actor else {
		return Ok(
			Error::ForbiddenBecause(aidash_domain::ForbiddenReason::ActorNotAllowed)
				.http_response(),
		);
	};
	if request.body().len() > MAX_VALUE_BYTES {
		return Ok(json_error_response(
			StatusCode::PAYLOAD_TOO_LARGE,
			format!("request body exceeds maximum size of {MAX_VALUE_BYTES} bytes"),
		));
	}
	let raw_json: Value = match serde_json::from_slice(request.body()) {
		Ok(value) => value,
		Err(_) => {
			return Ok(json_error_response(
				StatusCode::BAD_REQUEST,
				"invalid JSON request body",
			));
		}
	};
	let Some(obj) = raw_json.as_object() else {
		return Ok(json_error_response(
			StatusCode::BAD_REQUEST,
			"request body must be a JSON object",
		));
	};
	match obj.get("query") {
		Some(Value::String(query)) if !query.trim().is_empty() => {}
		_ => {
			return Ok(json_error_response(
				StatusCode::BAD_REQUEST,
				"request body must contain a non-empty string 'query' field",
			));
		}
	}
	if let Some(vars) = obj.get("variables")
		&& !vars.is_null()
		&& !vars.is_object()
	{
		return Ok(json_error_response(
			StatusCode::BAD_REQUEST,
			"'variables' must be a JSON object or null",
		));
	}
	let gql_request: async_graphql::Request = match serde_json::from_value(raw_json) {
		Ok(req) => req,
		Err(err) => {
			return Ok(json_error_response(
				StatusCode::BAD_REQUEST,
				format!("invalid GraphQL request: {err}"),
			));
		}
	};
	let scope = request
		.extensions
		.get::<AppCallerScope>()
		.unwrap_or_else(AppCallerScope::browser_session);
	let request_locale = parse_accept_language(request.headers.get("accept-language"));
	let gql_ctx = GraphqlContext::new(f, identity, scope, request_locale);
	let is_mutation =
		graphql_operation_is_mutation(&gql_request.query, gql_request.operation_name.as_deref());
	let response = SCHEMA.execute(gql_request.data(gql_ctx)).await;
	let encoded = match serde_json::to_vec(&response) {
		Ok(bytes) => bytes,
		Err(err) => {
			let body = json!({
				"data": null,
				"errors": [{
					"message": format!("failed to serialize GraphQL response: {err}"),
					"extensions": { "code": AppApiErrorCode::Internal.as_str() }
				}]
			});
			return Ok(Response::ok()
				.with_body(serde_json::to_vec(&body).expect("error envelope serializes"))
				.with_header("Content-Type", "application/json"));
		}
	};
	// Never replace a committed mutation's response with `data: null` / INVALID,
	// because its database transaction has already committed.
	if encoded.len() > MAX_VALUE_BYTES && (!is_mutation || !response.is_ok()) {
		let body = json!({
			"data": null,
			"errors": [{
				"message": format!("response exceeds maximum size of {MAX_VALUE_BYTES} bytes"),
				"extensions": { "code": CollectionsErrorCode::Invalid.as_str() }
			}]
		});
		return Ok(Response::ok()
			.with_body(serde_json::to_vec(&body).expect("error envelope serializes"))
			.with_header("Content-Type", "application/json"));
	}
	Ok(Response::ok()
		.with_body(encoded)
		.with_header("Content-Type", "application/json"))
}

fn graphql_operation_is_mutation(query: &str, operation_name: Option<&str>) -> bool {
	use async_graphql::parser::types::{DocumentOperations, OperationType};
	let Ok(doc) = async_graphql::parser::parse_query(query) else {
		return false;
	};
	match doc.operations {
		DocumentOperations::Single(op) => op.node.ty == OperationType::Mutation,
		DocumentOperations::Multiple(ops) => {
			if let Some(name) = operation_name {
				ops.get(name)
					.is_some_and(|op| op.node.ty == OperationType::Mutation)
			} else if ops.len() == 1 {
				ops.values()
					.next()
					.is_some_and(|op| op.node.ty == OperationType::Mutation)
			} else {
				false
			}
		}
	}
}
