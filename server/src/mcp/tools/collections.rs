//! Collection tools: `list_collections`, `create_collection`, `set_collection_rules`, `query_records`, `write_records`.

use super::{clamp_limit, paginate_items, parse_offset, resolve_arg_workspace};
use crate::{
	Store,
	identity::mcp_token::AuthenticatedMcpClient,
	mcp::auth::ToolError,
	models::{CollectionRules, Collections},
};
use aidash_application::{
	OutsideTx,
	collections::{
		CollectionCreateInput, CollectionRepository, CollectionRuleSetInput, RecordQueryInput,
		RecordWriteInput, RuleKindInput, RuleSetAction,
	},
};
use aidash_domain::{
	WorkspaceId,
	collections::{AggregateSpec, FieldValueType, FilterExpr, GroupBySpec, SortSpec},
	identity::Principal,
};
use reinhardt::db::orm::Model;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListCollectionsArgs {
	workspace_id: Option<WorkspaceId>,
	cursor: Option<String>,
	limit: Option<usize>,
}

pub async fn list_collections(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: ListCollectionsArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let ws_id = ws.workspace.id;
	let items = store
		.look(outside, ws_id, async |tx, _| {
			crate::store::tenants::access(tx, ws_id, person).await?;
			let mut collections = Collections::objects()
				.filter(Collections::field_workspace_id().eq(ws_id.get()))
				.all_with_executor(tx)
				.await?;
			collections.retain(|c| c.deleted_at.is_none());
			collections.sort_by(|a, b| a.slug.cmp(&b.slug).then_with(|| a.id.cmp(&b.id)));
			let all_rules = CollectionRules::objects()
				.filter(CollectionRules::field_workspace_id().eq(ws_id.get()))
				.all_with_executor(tx)
				.await?;
			let mut out = Vec::with_capacity(collections.len());
			for c in collections {
				let rules: Vec<Value> = all_rules
					.iter()
					.filter(|r| r.collection_id == c.id)
					.map(|r| {
						json!({
							"id": r.id,
							"field_path": r.field_path,
							"kind": r.kind,
							"value_type": r.value_type,
							"target_collection_id": r.target_collection_id,
							"created_at": r.created_at,
						})
					})
					.collect();
				out.push(json!({
					"id": c.id,
					"slug": c.slug,
					"label": c.label,
					"retention_days": c.retention_days,
					"rules": rules,
					"created_at": c.created_at,
				}));
			}
			Ok(out)
		})
		.await?;
	let mut extra = serde_json::Map::new();
	extra.insert("workspace_id".into(), json!(ws_id));
	paginate_items(
		"collections",
		items,
		input.cursor.as_deref(),
		input.limit,
		extra,
	)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateCollectionArgs {
	workspace_id: Option<WorkspaceId>,
	name: Option<String>,
	slug: Option<String>,
	label: Option<String>,
	retention_days: Option<i32>,
}

pub async fn create_collection(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: CreateCollectionArgs = serde_json::from_value(args)?;
	let name = input.name.or(input.slug).ok_or_else(|| {
		ToolError::new("invalid_input", "Provide name or slug for the Collection.")
	})?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let mut item = CollectionCreateInput {
		name,
		retention_days: input.retention_days,
	}
	.prepare(ws.workspace.id)?;
	if let Some(label) = input.label {
		item.label = label;
	}
	CollectionRepository::create(store, outside, Principal::Person(client.identity_id), &item)
		.await?;
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"collection": {
			"id": item.id,
			"slug": item.slug.as_str(),
			"label": item.label,
			"retention_days": item.retention_days,
		}
	}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetCollectionRulesArgs {
	workspace_id: Option<WorkspaceId>,
	collection: String,
	action: RuleSetAction,
	#[serde(default)]
	field_path: Option<String>,
	#[serde(default)]
	rule_kind: Option<RuleKindInput>,
	#[serde(default)]
	value_type: Option<FieldValueType>,
	#[serde(default)]
	target_collection: Option<String>,
	#[serde(default)]
	rule_id: Option<Uuid>,
}

pub async fn set_collection_rules(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: SetCollectionRulesArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let request = CollectionRuleSetInput {
		collection: input.collection,
		action: input.action,
		field_path: input.field_path,
		rule_kind: input.rule_kind,
		value_type: input.value_type,
		target_collection: input.target_collection,
		rule_id: input.rule_id,
	};
	let violations = CollectionRepository::rules(
		store,
		outside,
		ws.workspace.id,
		Principal::Person(client.identity_id),
		&request,
	)
	.await?;
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"collection": request.collection,
		"action": request.action,
		"applied": violations.is_empty() && !matches!(request.action, RuleSetAction::ListViolations),
		"violations": violations,
	}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryRecordsArgs {
	workspace_id: Option<WorkspaceId>,
	collection: String,
	#[serde(default)]
	filter: Option<FilterExpr>,
	#[serde(default)]
	sort: Option<Vec<SortSpec>>,
	#[serde(default)]
	limit: Option<usize>,
	#[serde(default)]
	offset: Option<usize>,
	#[serde(default)]
	cursor: Option<String>,
	#[serde(default)]
	include_deleted: Option<bool>,
	#[serde(default)]
	include_references: Option<Vec<String>>,
	#[serde(default)]
	group_by: Option<Vec<GroupBySpec>>,
	#[serde(default)]
	aggregates: Option<Vec<AggregateSpec>>,
	#[serde(default)]
	record_id: Option<Uuid>,
	#[serde(default)]
	versions_of: Option<Uuid>,
}

pub async fn query_records(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: QueryRecordsArgs = serde_json::from_value(args)?;
	let offset = parse_offset(input.offset, input.cursor.as_deref())?;
	let page_limit = clamp_limit(input.limit);
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let request = RecordQueryInput {
		collection: input.collection.clone(),
		filter: input.filter,
		sort: input.sort,
		// Request one extra row to know whether more rows follow.
		limit: Some(page_limit + 1),
		offset: Some(offset),
		include_deleted: input.include_deleted,
		include_references: input.include_references,
		group_by: input.group_by,
		aggregates: input.aggregates,
		record_id: input.record_id,
		versions_of: input.versions_of,
	};
	let raw = CollectionRepository::query(
		store,
		outside,
		ws.workspace.id,
		Principal::Person(client.identity_id),
		&request,
	)
	.await?;
	let mut rows = raw.as_array().cloned().unwrap_or_default();
	let has_extra = rows.len() > page_limit;
	if has_extra {
		rows.truncate(page_limit);
	}
	// Pack within 16 KiB budget while tracking exact offset advancement.
	let budget = super::MAX_OUTPUT_BYTES.saturating_sub(320);
	let mut page = Vec::new();
	let mut used = 2usize;
	for row in &rows {
		let len = serde_json::to_string(row).map_or(0, |s| s.len() + 1);
		if used + len > budget {
			if page.is_empty() {
				page.push(row.clone());
			}
			break;
		}
		used += len;
		page.push(row.clone());
	}
	let returned = page.len();
	let has_more = has_extra || returned < rows.len();
	let next_cursor = if has_more {
		json!((offset + returned).to_string())
	} else {
		Value::Null
	};
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"collection": input.collection,
		"records": page,
		"offset": offset,
		"has_more": has_more,
		"next_cursor": next_cursor,
	}))
}

pub async fn write_records(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	mut args: Value,
) -> Result<Value, ToolError> {
	let obj = args
		.as_object_mut()
		.ok_or_else(|| ToolError::new("invalid_input", "Expected JSON object arguments."))?;
	let workspace_id: Option<WorkspaceId> = obj
		.remove("workspace_id")
		.filter(|v| !v.is_null())
		.map(serde_json::from_value)
		.transpose()?;
	let idempotency_key: String = obj
		.remove("idempotency_key")
		.ok_or_else(|| ToolError::new("invalid_input", "Missing idempotency_key."))
		.and_then(|v| serde_json::from_value(v).map_err(ToolError::from))?;
	if idempotency_key.trim().is_empty() {
		return Err(ToolError::new(
			"invalid_input",
			"idempotency_key must not be empty.",
		));
	}
	let write_input: RecordWriteInput = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, workspace_id).await?;
	let changes = CollectionRepository::write(
		store,
		outside,
		ws.workspace.id,
		Principal::Person(client.identity_id),
		&idempotency_key,
		&write_input,
	)
	.await?;
	let records: Vec<Value> = changes
		.into_iter()
		.map(|c| {
			json!({
				"record": c.record,
				"change_kind": c.change_kind,
				"changed_fields": c.changed_fields,
			})
		})
		.collect();
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"changes": records,
	}))
}
