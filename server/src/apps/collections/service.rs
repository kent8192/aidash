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
use super::aidash_audit::{AppSource, record_app_read, record_source};
use super::data_flows::require_output;
use super::query_builder::AggregateRowResult;
use super::repository::{
	self, AggregateParams, BatchOp, BatchOpOutcome, CollectionRef, CollectionRuleSpec,
	CollectionRuleView, CollectionView, CollectionsError, CollectionsResult, RecordPage,
	RecordQueryParams, RecordRuleViolationView, RecordVersionView, RecordView, WriteKey, WriteMeta,
	WriteOutcome,
};
use crate::apps::tenant_apps::reach;
use crate::apps::workspaces::repositories::duty_events as duty_event_repo;
use crate::apps::workspaces::services::duty_events as duty_event_service;
use crate::authorization::models::{AdministrationActor, AdministrationEvent};
use crate::authorization::{access::Access, identity::SubjectIdentity};
use crate::database::native::{Open, Opening};
use crate::federation::Federation;
use aidash_domain::app_api::{
	AppCallerScope,
	flows::{FlowDestination, FlowTarget},
};
use aidash_domain::collections::{CollectionName, EvidenceRef, FieldPath, WriteProvenance};
use aidash_domain::identity::tenant_administration::{NODE_ADMINISTER, NODE_READ, NODE_USE};
use aidash_domain::nodes::NodeName;
use chrono::{SubsecRound as _, Utc};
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
	/// A repeated write under this key returns the first result (ADR 0106).
	pub write_key: Option<WriteKey>,
}

/// GraphQL can request existing Record data in the result of a mutation.
/// Check and journal that read in the transaction that performs the write.
#[derive(Clone, Copy)]
pub struct RecordsCaller<'a> {
	identity: &'a SubjectIdentity,
	app: Option<&'a CallContext>,
	/// The caller's scope, when an App API token brought it.
	scope: Option<&'a AppCallerScope>,
	reads: bool,
}

impl<'a> From<&'a SubjectIdentity> for RecordsCaller<'a> {
	fn from(identity: &'a SubjectIdentity) -> Self {
		Self {
			identity,
			app: None,
			scope: None,
			reads: false,
		}
	}
}

impl<'a> RecordsCaller<'a> {
	pub(super) fn app(
		identity: &'a SubjectIdentity,
		context: &'a CallContext,
		scope: Option<&'a AppCallerScope>,
		reads: bool,
	) -> Self {
		Self {
			identity,
			app: Some(context),
			scope,
			reads,
		}
	}

	/// Opens a request that writes Records of `collection`. `None` changes the
	/// Collections of the Node themselves, which no data flow can name.
	async fn open_write<'o>(
		self,
		outside: &'o mut aidash_application::OutsideTx,
		f: &Federation,
		node: &str,
		action: &str,
		collection: Option<Uuid>,
	) -> CollectionsResult<(Open<'o, Access>, NodeName)> {
		let scope = self.scope;
		let (mut access, name) = self.open_for(outside, f, node, action, collection).await?;
		let Some(scope) = scope else {
			return Ok((access, name));
		};
		let to = collection.map(|id| FlowDestination::Collection { id });
		match require_output(&mut access, scope, to).await {
			Ok(()) => Ok((access, name)),
			Err(error) => access
				.finish(Err(error))
				.await
				.map_err(CollectionsError::from),
		}
	}

	async fn open<'o>(
		self,
		outside: &'o mut aidash_application::OutsideTx,
		f: &Federation,
		node: &str,
		action: &str,
	) -> CollectionsResult<(Open<'o, Access>, NodeName)> {
		self.open_for(outside, f, node, action, None).await
	}

	/// Confirming an app's scope locks its Placement, which ranks after the locks
	/// of a Record write (ADR 0256). `writes` names the Collection to take those
	/// of first.
	async fn open_for<'o>(
		self,
		outside: &'o mut aidash_application::OutsideTx,
		f: &Federation,
		node: &str,
		action: &str,
		writes: Option<Uuid>,
	) -> CollectionsResult<(Open<'o, Access>, NodeName)> {
		let name = NodeName::parse(node)?;
		let mut access = Open::with(outside, async |opening| {
			let mut access = begin_app_access(&opening, &f.store, self.identity).await?;
			let Some(scope) = self.scope else {
				return Ok(access);
			};
			if let Some(collection) = writes {
				let locked = self.lock_before_write(&mut access, &name, collection).await;
				if let Err(error) = locked {
					return access.finish(Err(error)).await;
				}
			}
			confirmed(access, scope).await
		})
		.await?;
		let revision = access.snapshot.revision;
		let tenant = &self.identity.tenant;
		let subject = &self.identity.subject;
		let mut effect = if self.reads {
			"records:read"
		} else {
			"records:write"
		};
		let result = async {
			let resource = access.node_resource(&name).await?;
			if self.reads && action != NODE_READ {
				access.require(&resource, NODE_READ).await?;
				effect = "records:write";
			}
			access.require(&resource, action).await?;
			if let Some(ctx) = self.app
				&& self.reads
			{
				record_app_read(
					access.tx.as_mut(),
					tenant,
					revision,
					subject,
					ctx.app_version_id,
					"records:read",
					name.as_str(),
					true,
					None,
				)
				.await?;
				if let Some(run_id) = ctx.run_id {
					let source = if action == NODE_ADMINISTER {
						AppSource::NodeAdminister
					} else {
						AppSource::Node
					};
					record_source(
						access.tx.as_mut(),
						tenant,
						run_id,
						Some(name.as_str()),
						"records:read",
						source,
					)
					.await?;
				}
			}
			Ok::<_, crate::Error>(())
		}
		.await;
		if let Err(error) = result {
			let denied = error.is_forbidden();
			let (failure, outside) = access.finish_with(Err(error)).await;
			if denied && let Some(ctx) = self.app {
				super::aidash_data::audit_denial(
					outside,
					&f.store,
					tenant,
					revision,
					subject,
					ctx.app_version_id,
					effect,
					name.as_str(),
					"node_permission_denied",
				)
				.await;
			}
			return failure.map_err(CollectionsError::from);
		}
		Ok((access, name))
	}

	async fn lock_before_write(
		self,
		access: &mut Access,
		node: &NodeName,
		collection: Uuid,
	) -> crate::Result<()> {
		let tenant = &self.identity.tenant;
		let tx = &mut **access.tx;
		let cause = match self.app.and_then(|ctx| ctx.run_task_id) {
			Some(task) => Some(duty_event_repo::resolve_cause(&mut *tx, tenant, task).await?),
			None => None,
		};
		repository::lock_before_write(tx, tenant, node.as_str(), collection, cause.as_ref()).await
	}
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

async fn finish_access<T>(
	access: Open<'_, Access>,
	result: CollectionsResult<T>,
) -> CollectionsResult<T> {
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
	let federation = f.clone();
	let owner = tenant.to_owned();
	// The write is committed. A Duty that cannot run now stays pending for the sweep.
	let processed = crate::database::provider_io::try_isolated_root(move |outside| {
		Box::pin(async move {
			for duty_id in duties {
				if let Err(error) =
					duty_event_service::process_duty(outside, &federation, &owner, duty_id, now)
						.await
				{
					tracing::warn!(
						%error,
						tenant = %owner,
						%duty_id,
						"data_change Duty event processing deferred; staying pending",
					);
				}
			}
		})
	})
	.await;
	if let Err(error) = processed {
		tracing::warn!(%error, %tenant, "data_change Duty events left pending");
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
			// As PostgreSQL keeps it, so that a repeat names the same time.
			changed_at: Utc::now().trunc_subsecs(6),
			run_id: ctx.run_id,
			app_version_id: ctx.app_version_id,
			script_tool_version: ctx.script_tool_version.clone(),
			cause_event_id: ctx.cause_event_id,
		},
		evidence,
		keyed: ctx.write_key.as_ref().map(|key| key.operation(0)),
	}
}

/// Opens an authority transaction for an App API caller.
///
/// Scoped `aidash_app_` bearer tokens carry `http_session: None` and a nil
/// `credential_id` because they are short-lived HMAC-signed scopes verified by
/// `AccessBoundary` rather than rows in `authorization_credentials`. Use
/// `Access::open_subject` for those callers so the Tenant policy snapshot is
/// still locked and `require_live_subject` still fails closed on disabled or
/// removed subjects.
///
/// This one does not look at the app's approvals. Whatever acts for the app
/// opens [`open_app_access`].
pub(crate) async fn begin_app_access(
	opening: &Opening,
	store: &crate::store::Store,
	identity: &SubjectIdentity,
) -> crate::Result<Access> {
	if identity.http_session.is_none() && identity.credential_id.is_nil() {
		Access::open_subject(opening, store, &identity.tenant, &identity.subject, false).await
	} else {
		Access::open(opening, store, identity).await
	}
}

/// [`begin_app_access`] for work under `scope`. The boundary narrowed the scope
/// in a transaction of its own, and an approval may have been withdrawn since.
/// The policy cannot change while this transaction is open, so what it finds
/// approved stays approved until its reads and writes commit.
pub(crate) async fn open_app_access(
	opening: &Opening,
	store: &crate::store::Store,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
) -> crate::Result<Access> {
	confirmed(begin_app_access(opening, store, identity).await?, scope).await
}

async fn confirmed(mut access: Access, scope: &AppCallerScope) -> crate::Result<Access> {
	match reach::confirm(&mut access, scope).await {
		Ok(()) => Ok(access),
		Err(error) => access.finish(Err(error)).await,
	}
}

/// The Collections of a Node by name, for whom a data flow may name one.
pub(crate) struct NodeCollections(std::collections::BTreeMap<String, Uuid>);

impl NodeCollections {
	pub(crate) async fn load(
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		tenant: &str,
		node: &NodeName,
	) -> crate::Result<Self> {
		let found = repository::list_collections(tx, tenant, node.as_str(), false)
			.await
			.map_err(|error| match error {
				CollectionsError::Server(error) => error,
				refused => crate::Error::Internal(refused.to_string()),
			})?;
		Ok(Self(
			found
				.into_iter()
				.map(|view| (view.name.as_str().to_owned(), view.id))
				.collect(),
		))
	}

	pub(crate) fn id(&self, name: &str) -> Option<Uuid> {
		self.0.get(name).copied()
	}

	/// Where output to `target` goes now. `None` for a Collection that is not there.
	pub(crate) fn destination(&self, target: &FlowTarget) -> Option<FlowDestination> {
		Some(match target {
			FlowTarget::Bell => FlowDestination::RequesterBell,
			FlowTarget::Collection(name) => FlowDestination::Collection { id: self.id(name)? },
			FlowTarget::Topic(topic) => FlowDestination::Topic {
				topic: topic.clone(),
			},
		})
	}
}

pub async fn create_collection<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	name: &str,
	retention_days: Option<i32>,
) -> CollectionsResult<CollectionView> {
	let parsed_name = CollectionName::parse(name)?;
	let (mut access, node_name) = caller
		.into()
		.open_write(outside, f, node, NODE_ADMINISTER, None)
		.await?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let result: CollectionsResult<CollectionView> = async {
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

pub async fn list_collections<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	include_deleted: bool,
) -> CollectionsResult<Vec<CollectionView>> {
	let (mut access, node_name) = caller.into().open(outside, f, node, NODE_READ).await?;
	let tenant = access.identity.tenant.clone();
	let result = repository::list_collections(
		&mut **access.tx,
		&tenant,
		node_name.as_str(),
		include_deleted,
	)
	.await;
	finish_access(access, result).await
}

pub async fn get_collection<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_ref: &CollectionRef,
) -> CollectionsResult<CollectionView> {
	get_collection_with_action(outside, f, caller, node, collection_ref, NODE_READ).await
}

pub async fn get_collection_for_write<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_ref: &CollectionRef,
) -> CollectionsResult<CollectionView> {
	get_collection_with_action(outside, f, caller, node, collection_ref, NODE_USE).await
}

pub async fn get_collection_for_admin<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_ref: &CollectionRef,
) -> CollectionsResult<CollectionView> {
	get_collection_with_action(outside, f, caller, node, collection_ref, NODE_ADMINISTER).await
}

async fn get_collection_with_action<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_ref: &CollectionRef,
	action: &str,
) -> CollectionsResult<CollectionView> {
	let (mut access, node_name) = caller.into().open(outside, f, node, action).await?;
	let tenant = access.identity.tenant.clone();
	let result = repository::get_collection(
		&mut **access.tx,
		&tenant,
		node_name.as_str(),
		collection_ref,
	)
	.await;
	finish_access(access, result).await
}

pub async fn delete_collection<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_id: Uuid,
) -> CollectionsResult<CollectionView> {
	let (mut access, node_name) = caller
		.into()
		.open_write(outside, f, node, NODE_ADMINISTER, None)
		.await?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let result: CollectionsResult<CollectionView> = async {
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

pub async fn restore_collection<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_id: Uuid,
) -> CollectionsResult<CollectionView> {
	let (mut access, node_name) = caller
		.into()
		.open_write(outside, f, node, NODE_ADMINISTER, None)
		.await?;
	let tenant = access.identity.tenant.clone();
	let result: CollectionsResult<CollectionView> = async {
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

pub async fn update_collection_retention<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_id: Uuid,
	retention_days: Option<i32>,
) -> CollectionsResult<CollectionView> {
	let (mut access, node_name) = caller
		.into()
		.open_write(outside, f, node, NODE_ADMINISTER, None)
		.await?;
	let tenant = access.identity.tenant.clone();
	let result: CollectionsResult<CollectionView> = async {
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

pub async fn list_rules<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_id: Uuid,
) -> CollectionsResult<Vec<CollectionRuleView>> {
	let (mut access, node_name) = caller.into().open(outside, f, node, NODE_READ).await?;
	let tenant = access.identity.tenant.clone();
	let result =
		repository::list_rules(&mut **access.tx, &tenant, node_name.as_str(), collection_id).await;
	finish_access(access, result).await
}

pub async fn set_rule<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_id: Uuid,
	field_path: &str,
	spec: &CollectionRuleSpec,
) -> CollectionsResult<CollectionRuleView> {
	let parsed_path = FieldPath::parse(field_path)?;
	let (mut access, node_name) = caller
		.into()
		.open_write(outside, f, node, NODE_ADMINISTER, None)
		.await?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let result: CollectionsResult<CollectionRuleView> = async {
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

pub async fn remove_rule<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_id: Uuid,
	rule_id: Uuid,
) -> CollectionsResult<()> {
	let (mut access, node_name) = caller
		.into()
		.open_write(outside, f, node, NODE_ADMINISTER, None)
		.await?;
	let tenant = access.identity.tenant.clone();
	let result: CollectionsResult<()> = async {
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

pub async fn list_rule_violations<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_id: Uuid,
	field_path: Option<&str>,
) -> CollectionsResult<Vec<RecordRuleViolationView>> {
	let parsed_path = field_path.map(FieldPath::parse).transpose()?;
	let (mut access, node_name) = caller
		.into()
		.open(outside, f, node, NODE_ADMINISTER)
		.await?;
	let tenant = access.identity.tenant.clone();
	let result = repository::list_rule_violations(
		&mut **access.tx,
		&tenant,
		node_name.as_str(),
		collection_id,
		parsed_path.as_ref(),
	)
	.await;
	finish_access(access, result).await
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_record<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_id: Uuid,
	id: Option<Uuid>,
	data: &Value,
	evidence: Vec<EvidenceRef>,
	ctx: &CallContext,
) -> CollectionsResult<RecordView> {
	let (mut access, node_name) = caller
		.into()
		.open_write(outside, f, node, NODE_USE, Some(collection_id))
		.await?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let result: CollectionsResult<WriteOutcome<RecordView>> = async {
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
pub async fn update_record<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	expected_version: i64,
	patch: &Value,
	evidence: Vec<EvidenceRef>,
	ctx: &CallContext,
) -> CollectionsResult<RecordView> {
	let (mut access, node_name) = caller
		.into()
		.open_write(outside, f, node, NODE_USE, Some(collection_id))
		.await?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let result: CollectionsResult<WriteOutcome<RecordView>> = async {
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
pub async fn delete_record<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	expected_version: i64,
	evidence: Vec<EvidenceRef>,
	ctx: &CallContext,
) -> CollectionsResult<RecordView> {
	let (mut access, node_name) = caller
		.into()
		.open_write(outside, f, node, NODE_USE, Some(collection_id))
		.await?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let result: CollectionsResult<WriteOutcome<RecordView>> = async {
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
pub async fn restore_record<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	evidence: Vec<EvidenceRef>,
	ctx: &CallContext,
) -> CollectionsResult<RecordView> {
	let (mut access, node_name) = caller
		.into()
		.open_write(outside, f, node, NODE_ADMINISTER, Some(collection_id))
		.await?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let result: CollectionsResult<WriteOutcome<RecordView>> = async {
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
pub async fn batch_write<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_id: Uuid,
	operations: &[BatchOp],
	evidence: Vec<EvidenceRef>,
	ctx: &CallContext,
) -> CollectionsResult<Vec<BatchOpOutcome>> {
	let needs_admin = operations
		.iter()
		.any(|op| matches!(op, BatchOp::Restore { .. }));
	let (mut access, node_name) = caller
		.into()
		.open_write(outside, f, node, NODE_USE, Some(collection_id))
		.await?;
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let result: CollectionsResult<WriteOutcome<Vec<BatchOpOutcome>>> = async {
		if needs_admin {
			let resource = access.node_resource(&node_name).await?;
			access.require(&resource, NODE_ADMINISTER).await?;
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

pub async fn get_record<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	include_deleted: bool,
) -> CollectionsResult<RecordView> {
	let (mut access, node_name) = caller.into().open(outside, f, node, NODE_READ).await?;
	let tenant = access.identity.tenant.clone();
	let result = repository::get_record(
		&mut **access.tx,
		&tenant,
		node_name.as_str(),
		collection_id,
		record_id,
		include_deleted,
	)
	.await;
	finish_access(access, result).await
}

pub async fn query_records<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_id: Uuid,
	params: &RecordQueryParams,
) -> CollectionsResult<RecordPage> {
	let (mut access, node_name) = caller.into().open(outside, f, node, NODE_READ).await?;
	let tenant = access.identity.tenant.clone();
	let result = repository::query_records(
		&mut **access.tx,
		&tenant,
		node_name.as_str(),
		collection_id,
		params,
	)
	.await;
	finish_access(access, result).await
}

#[allow(clippy::too_many_arguments)]
pub async fn list_record_versions<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	limit: Option<usize>,
	offset: Option<usize>,
) -> CollectionsResult<Vec<RecordVersionView>> {
	let (mut access, node_name) = caller.into().open(outside, f, node, NODE_READ).await?;
	let tenant = access.identity.tenant.clone();
	let result = repository::list_record_versions(
		&mut **access.tx,
		&tenant,
		node_name.as_str(),
		collection_id,
		record_id,
		limit,
		offset,
	)
	.await;
	finish_access(access, result).await
}

pub async fn get_record_version<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_id: Uuid,
	record_id: Uuid,
	version: i64,
) -> CollectionsResult<Option<RecordVersionView>> {
	let (mut access, node_name) = caller.into().open(outside, f, node, NODE_READ).await?;
	let tenant = access.identity.tenant.clone();
	let result = repository::get_record_version(
		&mut **access.tx,
		&tenant,
		node_name.as_str(),
		collection_id,
		record_id,
		version,
	)
	.await;
	finish_access(access, result).await
}

pub async fn aggregate_records<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<RecordsCaller<'a>>,
	node: &str,
	collection_id: Uuid,
	params: &AggregateParams,
) -> CollectionsResult<Vec<AggregateRowResult>> {
	let (mut access, node_name) = caller.into().open(outside, f, node, NODE_READ).await?;
	let tenant = access.identity.tenant.clone();
	let result = repository::aggregate_records(
		&mut **access.tx,
		&tenant,
		node_name.as_str(),
		collection_id,
		params,
	)
	.await;
	finish_access(access, result).await
}
