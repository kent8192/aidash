//! Static GraphQL schema and `POST /api/app` handler for versioned collections (#1655).
//!
//! Uses a fully static `async_graphql` schema (no `async_graphql::dynamic` and
//! no caller-supplied GraphQL schema files, #1655 decision 22).
use super::query_builder::AggregateRowResult;
use super::repository::{
	AggregateParams, BatchOp, BatchOpOutcome, CollectionRef, CollectionRuleSpec,
	CollectionRuleView, CollectionView, CollectionsError, CollectionsErrorCode, RecordQueryParams,
	RecordRuleViolationView, RecordVersionView, RecordView,
};
use super::service::{self, CallContext};
use crate::{
	Error,
	authorization::identity::{Actor, SubjectIdentity},
	federation::Federation,
	store::Store,
};
use aidash_application::collections::RecordWriteOp;
use aidash_domain::collections::{
	AggregateOp, AggregateSpec, ChangeKind, CollectionRuleKind, EvidenceRef, FieldPath,
	FieldValueType, FilterExpr, GroupBySpec, MAX_VALUE_BYTES, SortDirection, SortSpec,
};
use async_graphql::{
	ComplexObject, Context, EmptySubscription, Enum, ErrorExtensions, ID, InputObject, Json,
	Object, Schema, SimpleObject,
};
use reinhardt::{Request, Response, StatusCode, http::ViewResult, post};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::sync::LazyLock;
use uuid::Uuid;

/// Per-request context injected into every GraphQL execution.
#[derive(Clone)]
pub struct GraphqlContext {
	pub federation: Federation,
	pub store: Store,
	pub identity: SubjectIdentity,
	pub call_context: CallContext,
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
	let message = err.to_string();
	let code = match err.code() {
		Some(code) => code.as_str(),
		None => "INTERNAL",
	};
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

fn parse_batch_ops(operations: Json<Value>) -> async_graphql::Result<Vec<BatchOp>> {
	let parsed: Vec<RecordWriteOp> = parse_json_value(operations, "operations")?;
	Ok(parsed
		.into_iter()
		.map(|op| match op {
			RecordWriteOp::Insert { id, data, evidence } => BatchOp::Insert { id, data, evidence },
			RecordWriteOp::Update {
				id,
				expected_version,
				patch,
				evidence,
			} => BatchOp::Update {
				id,
				expected_version,
				patch,
				evidence,
			},
			RecordWriteOp::Delete {
				id,
				expected_version,
				evidence,
			} => BatchOp::Delete {
				id,
				expected_version,
				evidence,
			},
			RecordWriteOp::Restore { id, evidence } => BatchOp::Restore { id, evidence },
		})
		.collect())
}

async fn resolve_collection_ref_to_id(
	gql: &GraphqlContext,
	node: &str,
	collection_id: Option<ID>,
	collection_name: Option<String>,
) -> async_graphql::Result<Uuid> {
	match (collection_id, collection_name) {
		(Some(id), None) => parse_uuid(&id, "collectionId"),
		(None, Some(name)) => {
			let col = service::get_collection(
				&gql.federation,
				&gql.identity,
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
	gql: &GraphqlContext,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	expected_version: i64,
	fallback: Vec<String>,
) -> Vec<String> {
	match service::list_record_versions(
		&gql.federation,
		&gql.identity,
		node,
		collection_id,
		record_id,
		Some(1),
		Some(0),
	)
	.await
	{
		Ok(versions) => versions
			.into_iter()
			.find(|v| v.version == expected_version)
			.map_or(fallback, |v| v.changed_fields),
		// A caller holding NODE_USE without NODE_READ still receives a valid write outcome.
		Err(_) => fallback,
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
		if self.deleted_at.is_some() {
			return Ok(Vec::new());
		}
		let gql = ctx.data::<GraphqlContext>()?;
		let id = parse_uuid(&self.id, "collection id")?;
		let rules = service::list_rules(&gql.federation, &gql.identity, &self.node, id)
			.await
			.map_err(map_error)?;
		Ok(rules.into_iter().map(CollectionRuleObject::from).collect())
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
}

impl RecordVersionObject {
	fn from_view(view: RecordVersionView) -> async_graphql::Result<Self> {
		let evidence = serde_json::to_value(view.evidence)
			.map_err(|err| async_graphql::Error::new(err.to_string()))?;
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
				run_id: view.provenance.run_id.map(|id| ID(id.to_string())),
				app_version_id: view.provenance.app_version_id.map(|id| ID(id.to_string())),
				script_tool_version: view.provenance.script_tool_version,
				cause_event_id: view.provenance.cause_event_id.map(|id| ID(id.to_string())),
			},
			evidence: Json(evidence),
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

pub struct QueryRoot;

#[Object]
impl QueryRoot {
	async fn me(&self, ctx: &Context<'_>) -> async_graphql::Result<MeObject> {
		let gql = ctx.data::<GraphqlContext>()?;
		Ok(MeObject {
			tenant: gql.identity.tenant.clone(),
			subject: gql.identity.subject.clone(),
		})
	}

	async fn collections(
		&self,
		ctx: &Context<'_>,
		node: String,
		#[graphql(default = false)] include_deleted: bool,
	) -> async_graphql::Result<Vec<CollectionObject>> {
		let gql = ctx.data::<GraphqlContext>()?;
		let list =
			service::list_collections(&gql.federation, &gql.identity, &node, include_deleted)
				.await
				.map_err(map_error)?;
		Ok(list.into_iter().map(CollectionObject::from).collect())
	}

	async fn collection(
		&self,
		ctx: &Context<'_>,
		node: String,
		id: Option<ID>,
		name: Option<String>,
	) -> async_graphql::Result<Option<CollectionObject>> {
		let gql = ctx.data::<GraphqlContext>()?;
		let col_ref = match (id, name) {
			(Some(id), None) => CollectionRef::Id(parse_uuid(&id, "id")?),
			(None, Some(name)) => CollectionRef::Name(name),
			(Some(_), Some(_)) => {
				return Err(invalid_error("specify either id or name, not both"));
			}
			(None, None) => return Err(invalid_error("either id or name is required")),
		};
		match service::get_collection(&gql.federation, &gql.identity, &node, &col_ref).await {
			Ok(col) => Ok(Some(CollectionObject::from(col))),
			Err(err) if is_not_found(&err) => Ok(None),
			Err(err) => Err(map_error(err)),
		}
	}

	async fn collection_rule_violations(
		&self,
		ctx: &Context<'_>,
		node: String,
		collection_id: Option<ID>,
		collection_name: Option<String>,
	) -> async_graphql::Result<Vec<RuleViolationObject>> {
		let gql = ctx.data::<GraphqlContext>()?;
		let col_id =
			resolve_collection_ref_to_id(gql, &node, collection_id, collection_name).await?;
		let violations =
			service::list_rule_violations(&gql.federation, &gql.identity, &node, col_id, None)
				.await
				.map_err(map_error)?;
		Ok(violations
			.into_iter()
			.map(RuleViolationObject::from)
			.collect())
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
		let gql = ctx.data::<GraphqlContext>()?;
		let col_id =
			resolve_collection_ref_to_id(gql, &node, collection_id, collection_name).await?;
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
		let page = service::query_records(&gql.federation, &gql.identity, &node, col_id, &params)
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
		let gql = ctx.data::<GraphqlContext>()?;
		let col_id =
			resolve_collection_ref_to_id(gql, &node, collection_id, collection_name).await?;
		let record_id = parse_uuid(&id, "id")?;
		match service::get_record(
			&gql.federation,
			&gql.identity,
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
		let gql = ctx.data::<GraphqlContext>()?;
		let col_id =
			resolve_collection_ref_to_id(gql, &node, collection_id, collection_name).await?;
		let parsed_record_id = parse_uuid(&record_id, "recordId")?;
		let versions = service::list_record_versions(
			&gql.federation,
			&gql.identity,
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
			.map(RecordVersionObject::from_view)
			.collect()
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
		let gql = ctx.data::<GraphqlContext>()?;
		let col_id =
			resolve_collection_ref_to_id(gql, &node, collection_id, collection_name).await?;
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
		let rows =
			service::aggregate_records(&gql.federation, &gql.identity, &node, col_id, &params)
				.await
				.map_err(map_error)?;
		rows.into_iter()
			.map(AggregateRowObject::from_result)
			.collect()
	}
}

pub struct MutationRoot;

#[Object]
impl MutationRoot {
	async fn create_collection(
		&self,
		ctx: &Context<'_>,
		node: String,
		name: String,
		retention_days: Option<i32>,
	) -> async_graphql::Result<CollectionObject> {
		let gql = ctx.data::<GraphqlContext>()?;
		let created = service::create_collection(
			&gql.federation,
			&gql.identity,
			&node,
			&name,
			retention_days,
		)
		.await
		.map_err(map_error)?;
		Ok(CollectionObject::from(created))
	}

	async fn delete_collection(
		&self,
		ctx: &Context<'_>,
		node: String,
		id: Option<ID>,
		name: Option<String>,
	) -> async_graphql::Result<CollectionObject> {
		let gql = ctx.data::<GraphqlContext>()?;
		let col_id = resolve_collection_ref_to_id(gql, &node, id, name).await?;
		let deleted = service::delete_collection(&gql.federation, &gql.identity, &node, col_id)
			.await
			.map_err(map_error)?;
		Ok(CollectionObject::from(deleted))
	}

	async fn restore_collection(
		&self,
		ctx: &Context<'_>,
		node: String,
		id: ID,
	) -> async_graphql::Result<CollectionObject> {
		let gql = ctx.data::<GraphqlContext>()?;
		let col_id = parse_uuid(&id, "id")?;
		let restored = service::restore_collection(&gql.federation, &gql.identity, &node, col_id)
			.await
			.map_err(map_error)?;
		Ok(CollectionObject::from(restored))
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
		let gql = ctx.data::<GraphqlContext>()?;
		let col_id =
			resolve_collection_ref_to_id(gql, &node, collection_id, collection_name).await?;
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
				let target_collection = match (target_collection_id, target_collection_name) {
					(Some(id), None) => CollectionRef::Id(parse_uuid(&id, "targetCollectionId")?),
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
			&gql.federation,
			&gql.identity,
			&node,
			col_id,
			&field_path,
			&spec,
		)
		.await
		.map_err(map_error)?;
		Ok(CollectionRuleObject::from(rule))
	}

	async fn remove_collection_rule(
		&self,
		ctx: &Context<'_>,
		node: String,
		collection_id: Option<ID>,
		collection_name: Option<String>,
		rule_id: ID,
	) -> async_graphql::Result<bool> {
		let gql = ctx.data::<GraphqlContext>()?;
		let col_id =
			resolve_collection_ref_to_id(gql, &node, collection_id, collection_name).await?;
		let parsed_rule_id = parse_uuid(&rule_id, "ruleId")?;
		service::remove_rule(
			&gql.federation,
			&gql.identity,
			&node,
			col_id,
			parsed_rule_id,
		)
		.await
		.map_err(map_error)?;
		Ok(true)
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
	) -> async_graphql::Result<RecordWriteResultObject> {
		let gql = ctx.data::<GraphqlContext>()?;
		let col_id =
			resolve_collection_ref_to_id(gql, &node, collection_id, collection_name).await?;
		let parsed_evidence = parse_evidence(evidence)?;
		let changed_fields = sorted_top_level_keys(&data.0);
		let record = service::insert_record(
			&gql.federation,
			&gql.identity,
			&node,
			col_id,
			None,
			&data.0,
			parsed_evidence,
			&gql.call_context,
		)
		.await
		.map_err(map_error)?;
		let version = record.version;
		Ok(RecordWriteResultObject {
			record: RecordObject::from(record),
			version,
			changed_fields,
		})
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
	) -> async_graphql::Result<RecordWriteResultObject> {
		let gql = ctx.data::<GraphqlContext>()?;
		let col_id =
			resolve_collection_ref_to_id(gql, &node, collection_id, collection_name).await?;
		let record_id = parse_uuid(&id, "id")?;
		let parsed_evidence = parse_evidence(evidence)?;
		let fallback = sorted_top_level_keys(&patch.0);
		let record = service::update_record(
			&gql.federation,
			&gql.identity,
			&node,
			col_id,
			record_id,
			expected_version,
			&patch.0,
			parsed_evidence,
			&gql.call_context,
		)
		.await
		.map_err(map_error)?;
		let version = record.version;
		let changed_fields =
			latest_changed_fields(gql, &node, col_id, record.id, version, fallback).await;
		Ok(RecordWriteResultObject {
			record: RecordObject::from(record),
			version,
			changed_fields,
		})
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
	) -> async_graphql::Result<RecordWriteResultObject> {
		let gql = ctx.data::<GraphqlContext>()?;
		let col_id =
			resolve_collection_ref_to_id(gql, &node, collection_id, collection_name).await?;
		let record_id = parse_uuid(&id, "id")?;
		let parsed_evidence = parse_evidence(evidence)?;
		let record = service::delete_record(
			&gql.federation,
			&gql.identity,
			&node,
			col_id,
			record_id,
			expected_version,
			parsed_evidence,
			&gql.call_context,
		)
		.await
		.map_err(map_error)?;
		let version = record.version;
		Ok(RecordWriteResultObject {
			record: RecordObject::from(record),
			version,
			changed_fields: Vec::new(),
		})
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
	) -> async_graphql::Result<RecordWriteResultObject> {
		let gql = ctx.data::<GraphqlContext>()?;
		let col_id =
			resolve_collection_ref_to_id(gql, &node, collection_id, collection_name).await?;
		let record_id = parse_uuid(&id, "id")?;
		let parsed_evidence = parse_evidence(evidence)?;
		let record = service::restore_record(
			&gql.federation,
			&gql.identity,
			&node,
			col_id,
			record_id,
			parsed_evidence,
			&gql.call_context,
		)
		.await
		.map_err(map_error)?;
		let version = record.version;
		Ok(RecordWriteResultObject {
			record: RecordObject::from(record),
			version,
			changed_fields: Vec::new(),
		})
	}

	async fn batch_write_records(
		&self,
		ctx: &Context<'_>,
		node: String,
		collection_id: Option<ID>,
		collection_name: Option<String>,
		operations: Json<Value>,
	) -> async_graphql::Result<Vec<BatchOpOutcomeObject>> {
		let gql = ctx.data::<GraphqlContext>()?;
		let col_id =
			resolve_collection_ref_to_id(gql, &node, collection_id, collection_name).await?;
		let ops = parse_batch_ops(operations)?;
		let outcomes = service::batch_write(
			&gql.federation,
			&gql.identity,
			&node,
			col_id,
			&ops,
			Vec::new(),
			&gql.call_context,
		)
		.await
		.map_err(map_error)?;
		Ok(outcomes
			.into_iter()
			.map(BatchOpOutcomeObject::from)
			.collect())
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
		return Ok(Error::Forbidden.http_response());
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
	let gql_ctx = GraphqlContext {
		store: f.store.clone(),
		federation: f,
		identity,
		call_context: CallContext::default(),
	};
	let response = SCHEMA.execute(gql_request.data(gql_ctx)).await;
	let encoded = match serde_json::to_vec(&response) {
		Ok(bytes) => bytes,
		Err(err) => {
			let body = json!({
				"data": null,
				"errors": [{
					"message": format!("failed to serialize GraphQL response: {err}"),
					"extensions": { "code": "INTERNAL" }
				}]
			});
			return Ok(Response::ok()
				.with_body(serde_json::to_vec(&body).expect("error envelope serializes"))
				.with_header("Content-Type", "application/json"));
		}
	};
	if encoded.len() > MAX_VALUE_BYTES {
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
