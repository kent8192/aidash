//! Authorized service layer for versioned collections (#1655).
//!
//! Enforces Node permissions via `Access::node_resource`:
//! - `NODE_READ`: reading collections, rules, records, versions, aggregates, references
//! - `NODE_USE`: inserting, updating, soft-deleting, and batch-writing records
//! - `NODE_ADMINISTER`: creating/deleting/restoring collections, adding/removing rules,
//!   listing rule violations, and restoring deleted records
//!
//! Commits every transaction via `access.finish(...)` before calling
//! `duty_events::process_duty` best-effort for affected Duties.
use super::query_builder::AggregateRowResult;
use super::repository::{
	self, AggregateParams, BatchOp, BatchOpOutcome, CollectionRef, CollectionRuleSpec,
	CollectionRuleView, CollectionView, CollectionsError, CollectionsResult, RecordPage,
	RecordQueryParams, RecordRuleViolationView, RecordVersionView, RecordView, WriteMeta,
	WriteOutcome,
};
use crate::apps::workspaces::repositories::duty_events as duty_event_repo;
use crate::apps::workspaces::services::duty_events as duty_event_service;
use crate::authorization::models::{AdministrationActor, AdministrationEvent};
use crate::authorization::{access::Access, identity::SubjectIdentity};
use crate::federation::Federation;
use aidash_domain::collections::{CollectionName, EvidenceRef, FieldPath, WriteProvenance};
use aidash_domain::identity::tenant_administration::{NODE_ADMINISTER, NODE_READ, NODE_USE};
use aidash_domain::nodes::NodeName;
use chrono::Utc;
use serde_json::Value;
use uuid::Uuid;

/// Optional run/app/script provenance attached by an Agent tool or workflow caller.
#[derive(Debug, Clone, Default)]
pub struct CallContext {
	pub run_id: Option<Uuid>,
	pub run_task_id: Option<Uuid>,
	pub app_version_id: Option<Uuid>,
	pub script_tool_version: Option<String>,
	pub cause_event_id: Option<Uuid>,
}

fn require_node_name(node: &str) -> CollectionsResult<NodeName> {
	NodeName::parse(node).map_err(CollectionsError::from)
}

async fn require_node_permission(
	access: &mut Access,
	node: &str,
	action: &str,
) -> CollectionsResult<NodeName> {
	let name = require_node_name(node)?;
	let resource = access
		.node_resource(&name)
		.await
		.map_err(CollectionsError::from)?;
	access
		.require(&resource, action)
		.await
		.map_err(CollectionsError::from)?;
	Ok(name)
}

async fn record_admin_audit(
	access: &mut Access,
	node: &NodeName,
	action: &str,
) -> CollectionsResult<()> {
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	AdministrationActor::Subject { subject }
		.record_node(
			&mut **access.tx,
			AdministrationEvent {
				action,
				identity: None,
				registration: None,
				mapping: None,
				tenant: Some(&tenant),
				subject: None,
				invitation: None,
			},
			node.as_str(),
		)
		.await
		.map_err(CollectionsError::from)
}

async fn finish_access<T>(access: Access, result: CollectionsResult<T>) -> CollectionsResult<T> {
	// Preserve structured domain errors across Access::finish rollback.
	match result {
		Ok(value) => access
			.finish(Ok(value))
			.await
			.map_err(CollectionsError::from),
		Err(err) => {
			let _ = access
				.finish::<()>(Err(crate::Error::Invalid("aborted".into())))
				.await;
			Err(err)
		}
	}
}

async fn wake_duties(f: &Federation, tenant: &str, duties: Vec<Uuid>) {
	if duties.is_empty() {
		return;
	}
	let now = Utc::now();
	for duty_id in duties {
		if let Err(error) = duty_event_service::process_duty(f, tenant, duty_id, now).await {
			tracing::warn!(
				%error,
				%tenant,
				%duty_id,
				"data_change Duty event processing deferred; staying pending",
			);
		}
	}
	f.notify.notify_waiters();
}

async fn resolve_write_cause(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	ctx: &CallContext,
) -> CollectionsResult<Option<duty_event_repo::EventCause>> {
	let Some(task_id) = ctx.run_task_id else {
		return Ok(None);
	};
	duty_event_repo::resolve_cause(tx, tenant, task_id)
		.await
		.map(Some)
		.map_err(CollectionsError::from)
}

fn build_write_meta(subject: &str, ctx: &CallContext, evidence: Vec<EvidenceRef>) -> WriteMeta {
	WriteMeta {
		provenance: WriteProvenance {
			changed_by: subject.to_owned(),
			changed_at: Utc::now(),
			run_id: ctx.run_id,
			app_version_id: ctx.app_version_id,
			script_tool_version: ctx.script_tool_version.clone(),
			cause_event_id: ctx.cause_event_id,
		},
		evidence,
	}
}

/// Opens an authority transaction for an App API caller.
///
/// Scoped `aidash_app_` bearer tokens carry `http_session: None` and a nil
/// `credential_id` because they are short-lived HMAC-signed scopes verified by
/// `AccessBoundary` rather than rows in `authorization_credentials`. Use
/// `Access::begin_subject` for those callers so the Tenant policy snapshot is
/// still locked and `require_live_subject` still fails closed on disabled or
/// removed subjects.
pub(crate) async fn open_app_access(
	store: &crate::store::Store,
	identity: &SubjectIdentity,
) -> crate::Result<Access> {
	if identity.http_session.is_none() && identity.credential_id.is_nil() {
		Access::begin_subject(store, &identity.tenant, &identity.subject, false).await
	} else {
		Access::begin(store, identity).await
	}
}

pub async fn create_collection(
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	name: &str,
	retention_days: Option<i32>,
) -> CollectionsResult<CollectionView> {
	let parsed_name = CollectionName::parse(name)?;
	let mut access = open_app_access(&f.store, identity)
		.await
		.map_err(CollectionsError::from)?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let result: CollectionsResult<CollectionView> = async {
		let node_name = require_node_permission(&mut access, node, NODE_ADMINISTER).await?;
		let created = repository::create_collection(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			&parsed_name,
			retention_days,
			&subject,
			Utc::now(),
		)
		.await?;
		record_admin_audit(&mut access, &node_name, "collection.create").await?;
		Ok(created)
	}
	.await;
	finish_access(access, result).await
}

pub async fn list_collections(
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	include_deleted: bool,
) -> CollectionsResult<Vec<CollectionView>> {
	let mut access = open_app_access(&f.store, identity)
		.await
		.map_err(CollectionsError::from)?;
	let tenant = access.identity.tenant.clone();
	let result: CollectionsResult<Vec<CollectionView>> = async {
		let node_name = require_node_permission(&mut access, node, NODE_READ).await?;
		repository::list_collections(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			include_deleted,
		)
		.await
	}
	.await;
	finish_access(access, result).await
}

pub async fn get_collection(
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	collection_ref: &CollectionRef,
) -> CollectionsResult<CollectionView> {
	let mut access = open_app_access(&f.store, identity)
		.await
		.map_err(CollectionsError::from)?;
	let tenant = access.identity.tenant.clone();
	let result: CollectionsResult<CollectionView> = async {
		let node_name = require_node_permission(&mut access, node, NODE_READ).await?;
		repository::get_collection(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			collection_ref,
		)
		.await
	}
	.await;
	finish_access(access, result).await
}

pub async fn delete_collection(
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	collection_id: Uuid,
) -> CollectionsResult<CollectionView> {
	let mut access = open_app_access(&f.store, identity)
		.await
		.map_err(CollectionsError::from)?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let result: CollectionsResult<CollectionView> = async {
		let node_name = require_node_permission(&mut access, node, NODE_ADMINISTER).await?;
		let deleted = repository::delete_collection(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			collection_id,
			&subject,
			Utc::now(),
		)
		.await?;
		record_admin_audit(&mut access, &node_name, "collection.delete").await?;
		Ok(deleted)
	}
	.await;
	finish_access(access, result).await
}

pub async fn restore_collection(
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	collection_id: Uuid,
) -> CollectionsResult<CollectionView> {
	let mut access = open_app_access(&f.store, identity)
		.await
		.map_err(CollectionsError::from)?;
	let tenant = access.identity.tenant.clone();
	let result: CollectionsResult<CollectionView> = async {
		let node_name = require_node_permission(&mut access, node, NODE_ADMINISTER).await?;
		let restored = repository::restore_collection(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			collection_id,
		)
		.await?;
		record_admin_audit(&mut access, &node_name, "collection.restore").await?;
		Ok(restored)
	}
	.await;
	finish_access(access, result).await
}

pub async fn update_collection_retention(
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	collection_id: Uuid,
	retention_days: Option<i32>,
) -> CollectionsResult<CollectionView> {
	let mut access = open_app_access(&f.store, identity)
		.await
		.map_err(CollectionsError::from)?;
	let tenant = access.identity.tenant.clone();
	let result: CollectionsResult<CollectionView> = async {
		let node_name = require_node_permission(&mut access, node, NODE_ADMINISTER).await?;
		let updated = repository::update_collection_retention(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			collection_id,
			retention_days,
		)
		.await?;
		record_admin_audit(&mut access, &node_name, "collection.retention.update").await?;
		Ok(updated)
	}
	.await;
	finish_access(access, result).await
}

pub async fn list_rules(
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	collection_id: Uuid,
) -> CollectionsResult<Vec<CollectionRuleView>> {
	let mut access = open_app_access(&f.store, identity)
		.await
		.map_err(CollectionsError::from)?;
	let tenant = access.identity.tenant.clone();
	let result: CollectionsResult<Vec<CollectionRuleView>> = async {
		let node_name = require_node_permission(&mut access, node, NODE_READ).await?;
		repository::list_rules(&mut **access.tx, &tenant, node_name.as_str(), collection_id).await
	}
	.await;
	finish_access(access, result).await
}

pub async fn set_rule(
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	collection_id: Uuid,
	field_path: &str,
	spec: &CollectionRuleSpec,
) -> CollectionsResult<CollectionRuleView> {
	let parsed_path = FieldPath::parse(field_path)?;
	let mut access = open_app_access(&f.store, identity)
		.await
		.map_err(CollectionsError::from)?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let result: CollectionsResult<CollectionRuleView> = async {
		let node_name = require_node_permission(&mut access, node, NODE_ADMINISTER).await?;
		let rule = repository::set_rule(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			collection_id,
			&parsed_path,
			spec,
			&subject,
			Utc::now(),
		)
		.await?;
		record_admin_audit(&mut access, &node_name, "collection_rule.set").await?;
		Ok(rule)
	}
	.await;
	finish_access(access, result).await
}

pub async fn remove_rule(
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	collection_id: Uuid,
	rule_id: Uuid,
) -> CollectionsResult<()> {
	let mut access = open_app_access(&f.store, identity)
		.await
		.map_err(CollectionsError::from)?;
	let tenant = access.identity.tenant.clone();
	let result: CollectionsResult<()> = async {
		let node_name = require_node_permission(&mut access, node, NODE_ADMINISTER).await?;
		repository::remove_rule(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			collection_id,
			rule_id,
		)
		.await?;
		record_admin_audit(&mut access, &node_name, "collection_rule.remove").await?;
		Ok(())
	}
	.await;
	finish_access(access, result).await
}

pub async fn list_rule_violations(
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	collection_id: Uuid,
	field_path: Option<&str>,
) -> CollectionsResult<Vec<RecordRuleViolationView>> {
	let parsed_path = field_path.map(FieldPath::parse).transpose()?;
	let mut access = open_app_access(&f.store, identity)
		.await
		.map_err(CollectionsError::from)?;
	let tenant = access.identity.tenant.clone();
	let result: CollectionsResult<Vec<RecordRuleViolationView>> = async {
		let node_name = require_node_permission(&mut access, node, NODE_ADMINISTER).await?;
		repository::list_rule_violations(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			collection_id,
			parsed_path.as_ref(),
		)
		.await
	}
	.await;
	finish_access(access, result).await
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_record(
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	collection_id: Uuid,
	id: Option<Uuid>,
	data: &Value,
	evidence: Vec<EvidenceRef>,
	ctx: &CallContext,
) -> CollectionsResult<RecordView> {
	let mut access = open_app_access(&f.store, identity)
		.await
		.map_err(CollectionsError::from)?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let result: CollectionsResult<WriteOutcome<RecordView>> = async {
		let node_name = require_node_permission(&mut access, node, NODE_USE).await?;
		let cause = resolve_write_cause(&mut **access.tx, &tenant, ctx).await?;
		let meta = build_write_meta(&subject, ctx, evidence);
		repository::insert_record(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			collection_id,
			id,
			data,
			&meta,
			cause.as_ref(),
		)
		.await
	}
	.await;
	let outcome = finish_access(access, result).await?;
	wake_duties(f, &tenant, outcome.affected_duties).await;
	Ok(outcome.value)
}

#[allow(clippy::too_many_arguments)]
pub async fn update_record(
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	expected_version: i64,
	patch: &Value,
	evidence: Vec<EvidenceRef>,
	ctx: &CallContext,
) -> CollectionsResult<RecordView> {
	let mut access = open_app_access(&f.store, identity)
		.await
		.map_err(CollectionsError::from)?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let result: CollectionsResult<WriteOutcome<RecordView>> = async {
		let node_name = require_node_permission(&mut access, node, NODE_USE).await?;
		let cause = resolve_write_cause(&mut **access.tx, &tenant, ctx).await?;
		let meta = build_write_meta(&subject, ctx, evidence);
		repository::update_record(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			collection_id,
			record_id,
			expected_version,
			patch,
			&meta,
			cause.as_ref(),
		)
		.await
	}
	.await;
	let outcome = finish_access(access, result).await?;
	wake_duties(f, &tenant, outcome.affected_duties).await;
	Ok(outcome.value)
}

#[allow(clippy::too_many_arguments)]
pub async fn delete_record(
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	expected_version: i64,
	evidence: Vec<EvidenceRef>,
	ctx: &CallContext,
) -> CollectionsResult<RecordView> {
	let mut access = open_app_access(&f.store, identity)
		.await
		.map_err(CollectionsError::from)?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let result: CollectionsResult<WriteOutcome<RecordView>> = async {
		let node_name = require_node_permission(&mut access, node, NODE_USE).await?;
		let cause = resolve_write_cause(&mut **access.tx, &tenant, ctx).await?;
		let meta = build_write_meta(&subject, ctx, evidence);
		repository::delete_record(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			collection_id,
			record_id,
			expected_version,
			&meta,
			cause.as_ref(),
		)
		.await
	}
	.await;
	let outcome = finish_access(access, result).await?;
	wake_duties(f, &tenant, outcome.affected_duties).await;
	Ok(outcome.value)
}

#[allow(clippy::too_many_arguments)]
pub async fn restore_record(
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	evidence: Vec<EvidenceRef>,
	ctx: &CallContext,
) -> CollectionsResult<RecordView> {
	let mut access = open_app_access(&f.store, identity)
		.await
		.map_err(CollectionsError::from)?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let result: CollectionsResult<WriteOutcome<RecordView>> = async {
		let node_name = require_node_permission(&mut access, node, NODE_ADMINISTER).await?;
		let cause = resolve_write_cause(&mut **access.tx, &tenant, ctx).await?;
		let meta = build_write_meta(&subject, ctx, evidence);
		let restored = repository::restore_record(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			collection_id,
			record_id,
			&meta,
			cause.as_ref(),
		)
		.await?;
		record_admin_audit(&mut access, &node_name, "collection_record.restore").await?;
		Ok(restored)
	}
	.await;
	let outcome = finish_access(access, result).await?;
	wake_duties(f, &tenant, outcome.affected_duties).await;
	Ok(outcome.value)
}

#[allow(clippy::too_many_arguments)]
pub async fn batch_write(
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	collection_id: Uuid,
	operations: &[BatchOp],
	evidence: Vec<EvidenceRef>,
	ctx: &CallContext,
) -> CollectionsResult<Vec<BatchOpOutcome>> {
	let needs_admin = operations
		.iter()
		.any(|op| matches!(op, BatchOp::Restore { .. }));
	let mut access = open_app_access(&f.store, identity)
		.await
		.map_err(CollectionsError::from)?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let result: CollectionsResult<WriteOutcome<Vec<BatchOpOutcome>>> = async {
		let node_name = require_node_permission(&mut access, node, NODE_USE).await?;
		if needs_admin {
			require_node_permission(&mut access, node, NODE_ADMINISTER).await?;
		}
		let cause = resolve_write_cause(&mut **access.tx, &tenant, ctx).await?;
		let meta = build_write_meta(&subject, ctx, evidence);
		let outcome = repository::batch_write(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			collection_id,
			operations,
			&meta,
			cause.as_ref(),
		)
		.await?;
		if needs_admin {
			record_admin_audit(&mut access, &node_name, "collection_record.restore").await?;
		}
		Ok(outcome)
	}
	.await;
	let outcome = finish_access(access, result).await?;
	wake_duties(f, &tenant, outcome.affected_duties).await;
	Ok(outcome.value)
}

pub async fn get_record(
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	include_deleted: bool,
) -> CollectionsResult<RecordView> {
	let mut access = open_app_access(&f.store, identity)
		.await
		.map_err(CollectionsError::from)?;
	let tenant = access.identity.tenant.clone();
	let result: CollectionsResult<RecordView> = async {
		let node_name = require_node_permission(&mut access, node, NODE_READ).await?;
		repository::get_record(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			collection_id,
			record_id,
			include_deleted,
		)
		.await
	}
	.await;
	finish_access(access, result).await
}

pub async fn query_records(
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	collection_id: Uuid,
	params: &RecordQueryParams,
) -> CollectionsResult<RecordPage> {
	let mut access = open_app_access(&f.store, identity)
		.await
		.map_err(CollectionsError::from)?;
	let tenant = access.identity.tenant.clone();
	let result: CollectionsResult<RecordPage> = async {
		let node_name = require_node_permission(&mut access, node, NODE_READ).await?;
		repository::query_records(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			collection_id,
			params,
		)
		.await
	}
	.await;
	finish_access(access, result).await
}

#[allow(clippy::too_many_arguments)]
pub async fn list_record_versions(
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	limit: Option<usize>,
	offset: Option<usize>,
) -> CollectionsResult<Vec<RecordVersionView>> {
	let mut access = open_app_access(&f.store, identity)
		.await
		.map_err(CollectionsError::from)?;
	let tenant = access.identity.tenant.clone();
	let result: CollectionsResult<Vec<RecordVersionView>> = async {
		let node_name = require_node_permission(&mut access, node, NODE_READ).await?;
		repository::list_record_versions(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			collection_id,
			record_id,
			limit,
			offset,
		)
		.await
	}
	.await;
	finish_access(access, result).await
}

pub async fn aggregate_records(
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	collection_id: Uuid,
	params: &AggregateParams,
) -> CollectionsResult<Vec<AggregateRowResult>> {
	let mut access = open_app_access(&f.store, identity)
		.await
		.map_err(CollectionsError::from)?;
	let tenant = access.identity.tenant.clone();
	let result: CollectionsResult<Vec<AggregateRowResult>> = async {
		let node_name = require_node_permission(&mut access, node, NODE_READ).await?;
		repository::aggregate_records(
			&mut **access.tx,
			&tenant,
			node_name.as_str(),
			collection_id,
			params,
		)
		.await
	}
	.await;
	finish_access(access, result).await
}
