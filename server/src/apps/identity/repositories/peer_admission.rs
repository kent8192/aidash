//! ORM conversion and original native statements preserve receiver locks and idempotent writes.
use crate::{
	Result as NativeResult,
	authorization::access::Access,
	database::lock_order::{self, LockKey, LockMode, LockResource},
	federation::Federation,
	store::Store,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_application::{
	Result,
	ports::authorization::peer::{
		AdmissionMessages, PeerAdmissionRecords, PeerAdmissionRepository, PeerAdmissionScope,
		PeerInspectionScope, PeerReceiverScope, PeerWait,
	},
};
use aidash_domain::{
	ForbiddenReason, Run,
	federation::{
		execution::{
			Description,
			admission::{InspectInput, Record as State, RemoteExecutionControl, ToolAskTarget},
		},
		tool_lists::{AskSide, ToolList},
	},
	generation::remote::Ancestor,
	identity::execution::ExecutionPrincipal,
	policy::Resource,
	registry::{EntityRef, Entry},
	run_state::RunInspection,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, ColumnRef::Asterisk, Expr, ExprTrait as _, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::Value;
use std::{borrow::Borrow, ops::DerefMut};
use uuid::Uuid;
pub(crate) mod terminal;
/// Project only typed evidence. Older or unreadable continuations stay
/// opaque when there is no independently persisted pause owner.
async fn project_wait(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: &RunInspection,
	refresh_enabled: bool,
) -> NativeResult<PeerWait> {
	use crate::apps::execution::repositories::interventions;
	use aidash_domain::{
		RunControl,
		run_state::{RunActivity, RunControlState, WaitResolver},
	};
	if run.phase().is_terminal() {
		return Ok(PeerWait::default());
	}
	let intervention = interventions::summaries(tx, &[run.id])
		.await?
		.remove(&run.id);
	let kind = run.causes.current_wait.as_ref().map(|w| w.kind);
	let owner = if run.control == RunControl::Paused {
		interventions::pause_owner(tx, run.id, kind, intervention.as_ref(), refresh_enabled).await?
	} else {
		None
	};
	// Settle Wait is decided by `WaitingState::Settle`, never by the
	// diagnostic wait cause (ADR 0227 §1).
	let settle_request = run
		.state
		.as_ref()
		.and_then(|state| state.settle_wait())
		.map(|(request_id, _)| request_id);
	let wait_resolver = match (&run.state, &run.recovery) {
		(Some(state), Some(recovery)) if run.control != RunControl::Paused || owner.is_some() => {
			let control = RunControlState::from_parts(run.control, owner)?;
			RunActivity::derive(state, recovery, control, settle_request.map(Some))
				.resolver()
				.map(WaitResolver::summary)
		}
		_ if settle_request.is_some() => {
			Some(aidash_domain::run_state::WaitResolverSummary::CardSettle)
		}
		_ => owner.map(|owner| WaitResolver::from_pause_owner(owner).summary()),
	};
	Ok(PeerWait {
		wait_resolver,
		intervention,
	})
}

struct Record {
	cancelled: bool,
	id: Uuid,
	node: String,
	source_node: String,
	grant_id: Uuid,
	task_id: Uuid,
	tenant: String,
	credential_id: Uuid,
	subject_chain: Vec<String>,
	description: Value,
}
crate::native_record!(Record {
	cancelled,
	id,
	node,
	source_node,
	grant_id,
	task_id,
	tenant,
	credential_id,
	subject_chain,
	description
});

/// The receiving Node of a stored admission. The column references `nodes`,
/// which validated the name when the Node was created.
fn stored_node(node: &str) -> aidash_domain::nodes::NodeName {
	aidash_domain::nodes::NodeName::parse(node).expect("a stored Node name is valid")
}

/// The admission `id`, shared until the transaction of `access` ends.
async fn locked_record(access: &mut Access, id: Uuid) -> NativeResult<State> {
	crate::apps::execution::repositories::node_cancellations::require_admission_open(
		&mut **access.tx,
		id,
	)
	.await?;
	let admissions = LockResource::AuthorizationRemoteAdmissions;
	let key = LockKey::Uuid(id);
	let behavior =
		lock_order::late_in(&mut **access.tx, admissions, std::slice::from_ref(&key)).await?;
	let row: Record = lock_order::queries::query_one_as(
		&mut **access.tx,
		admissions,
		vec![key],
		LockMode::Share,
		behavior,
		Query::select()
			.column(Asterisk)
			.from(Alias::new("authorization_remote_admissions"))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
			.to_owned(),
	)
	.await?;
	Ok(row.into())
}

/// Check the admission of `run`, which another Home owns, in a transaction
/// that already holds the mapped policy and credential: the Home's subject is
/// still mapped to the authority of `access`, or belongs to a Node of its
/// Tenant that may still use this one, the admission still binds that
/// authority, and its whole chain may read the Home's Thread. The policy
/// decides with what the Run's own lease tells it about the source. All of it
/// holds until that transaction ends. The Home is not asked: its own grant is
/// checked whenever the Run's lease comes back.
pub(crate) async fn hold_admitted(
	access: &mut Access,
	run: &aidash_domain::RunMetadata,
) -> NativeResult<()> {
	use aidash_application::authorization::peer::admission::{describe_task, home_thread};
	let refused = || crate::Error::ForbiddenBecause(ForbiddenReason::CrossNodeGrantRevoked);
	// Read without a lock: the mapping and the registration are locked before
	// the admission, in the order of the Run's own lease.
	let stored = record_in(&mut **access.tx, run.id)
		.await?
		.ok_or_else(refused)?;
	let description: Description = serde_json::from_value(stored.description)?;
	let deployment = aidash_domain::nodes::DeploymentId::parse(&access.node_id)?;
	let source = crate::authorization::peer::Source::resolve(
		access.tx.native_mut(),
		&deployment,
		&access.identity.tenant,
		&run.node,
		&run.home_node,
		&description.source_subject,
	)
	.await?;
	let mapped = source.identity();
	if mapped.credential_id != access.identity.credential_id
		|| mapped.subject != access.identity.subject
	{
		return Err(refused());
	}
	source.hold(access).await?;
	let record = locked_record(access, run.id).await?;
	let identity = ExecutionPrincipal {
		tenant: access.identity.tenant.clone(),
		subject: access.identity.subject.clone(),
		credential_id: access.identity.credential_id,
	};
	if record.node != run.node
		|| !record.matches_run(run, &description)
		|| !record.matches(&identity, &access.subjects, &description)?
	{
		return Err(refused());
	}
	describe_task(&mut access.context, &description);
	let thread = access.resource(
		"thread",
		home_thread(&run.home_node, &description),
		serde_json::json!({}),
	);
	access.require(&thread, "thread.read").await?;
	crate::generation::foreign::require_active(access, &description, run.id).await?;
	access.worker();
	Ok(())
}

/// Save the Home's Federation Tool Request of `description`, as it has just been described, on
/// the admission `id`, when that admission still binds `identity` and `subjects` to it and stores
/// another Request (ADR 0139, decision 12). Answers whether it wrote.
///
/// A lease of the Run shares the admission row for as long as its transaction stays open, and
/// the task that holds one may be the one asking here, so this never waits for the row: one that
/// another transaction holds is left for the Run's next worker boundary.
pub(crate) async fn save_tool_request(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	id: Uuid,
	identity: &ExecutionPrincipal,
	subjects: &[String],
	description: &Description,
) -> NativeResult<bool> {
	let row: Option<Record> = crate::database::lock_order::queries::query_optional_as(
		&mut *tx,
		crate::database::lock_order::LockResource::AuthorizationRemoteAdmissions,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		Some(crate::database::lock_order::NonBlocking::SkipLocked),
		Query::select()
			.column(Asterisk)
			.from(Alias::new("authorization_remote_admissions"))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
			.to_owned(),
	)
	.await?;
	let Some(record) = row.map(State::from) else {
		return Ok(false);
	};
	if !record.matches(identity, subjects, description)? {
		return Ok(false);
	}
	let Some(stored) = record.with_tool_request(description)? else {
		return Ok(false);
	};
	let (sql, values) = Query::update()
		.table(Alias::new("authorization_remote_admissions"))
		.value(Alias::new("description"), stored)
		.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
		.await?;
	Ok(true)
}

impl From<Record> for State {
	fn from(r: Record) -> Self {
		Self {
			id: r.id,
			cancelled: r.cancelled,
			node: stored_node(&r.node),
			source_node: r.source_node,
			grant_id: r.grant_id,
			task_id: r.task_id,
			tenant: r.tenant,
			credential_id: r.credential_id,
			subject_chain: r.subject_chain,
			description: r.description,
		}
	}
}
impl From<crate::apps::federation::peer::models::AuthorizationRemoteAdmission> for State {
	fn from(r: crate::apps::federation::peer::models::AuthorizationRemoteAdmission) -> Self {
		Self {
			id: r.id,
			cancelled: r.cancelled,
			node: stored_node(&r.node),
			source_node: r.source_node,
			grant_id: r.grant_id,
			task_id: r.task_id,
			tenant: r.tenant,
			credential_id: r.credential_id,
			subject_chain: r.subject_chain,
			description: r.description.into_inner(),
		}
	}
}
pub(crate) struct Scope<A, F> {
	/// The receiving Node an admission is written for.
	pub(crate) receiver: aidash_domain::nodes::NodeName,
	pub(crate) access: A,
	pub(crate) runtime: F,
}
pub(crate) type Owned = Scope<Box<Access>, Federation>;
pub(crate) type Borrowed<'a> = Scope<&'a mut Access, &'a Federation>;
pub(crate) struct Repository<'a> {
	pub(crate) runtime: &'a Federation,
}
pub(crate) struct Records<'a> {
	pub(crate) store: &'a Store,
}

/// A peer is refused a definition the receiver lacks exactly as it is refused an
/// unapproved one: the same audited Catalog Approval refusal, so it cannot tell the
/// two apart (#813 made a missing definition `NotFound` for local callers only).
fn hide_missing_definition<T>(result: NativeResult<T>) -> NativeResult<T> {
	match result {
		Err(crate::Error::NotFound(_)) => Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		)),
		other => other,
	}
}

async fn record_missing_catalog(
	access: &mut Access,
	r: &EntityRef,
	action: &str,
) -> NativeResult<()> {
	let resource = access.resource(
		"registry_entry",
		format!("{}@{}", r.id, r.version),
		serde_json::json!({}),
	);
	let records = access
		.subjects
		.iter()
		.map(|subject| {
			let input = access.evaluation(subject, &resource, action);
			let mut decision = access.snapshot.bundle.evaluate(&input);
			decision.allowed = false;
			decision.reason = "catalog_approval_missing".into();
			decision.revision = access.snapshot.revision;
			(input, decision)
		})
		.collect::<Vec<_>>();
	access.record(&records).await
}

#[async_trait]
impl<A, F> PeerInspectionScope for Scope<A, F>
where
	A: DerefMut<Target = Access> + Send,
	F: Borrow<Federation> + Send + Sync,
{
	fn node_id(&self) -> &str {
		self.runtime.borrow().config.deployment.as_str()
	}
	fn receiver_address(&self) -> String {
		self.runtime
			.borrow()
			.config
			.deployment
			.node(self.receiver.clone())
			.to_string()
	}
	async fn conductor_model(&mut self) -> Result<Option<aidash_domain::TaskModel>> {
		let tenant = self.access.identity.tenant.clone();
		let mut selected = super::conductor_model::read(&mut **self.access.tx, &tenant).await?;
		if let Some(model) = &mut selected {
			crate::authorization::catalog::pin_task_model(&mut self.access, model).await?;
		}
		Ok(selected)
	}
	async fn latest_agent(&mut self, reference: &EntityRef) -> Result<EntityRef> {
		let selected = crate::authorization::catalog::resolve(
			&mut self.access,
			reference,
			"agent",
			"agent.execute",
		)
		.await?;
		Ok(EntityRef::from(&selected))
	}
	async fn receiver_resource(&mut self) -> Result<Resource> {
		self.access
			.node_resource(&self.receiver)
			.await
			.map_err(Into::into)
	}
	fn identity(&self) -> ExecutionPrincipal {
		let id = &self.access.identity;
		ExecutionPrincipal {
			tenant: id.tenant.clone(),
			subject: id.subject.clone(),
			credential_id: id.credential_id,
		}
	}
	fn bundle(&self) -> &aidash_domain::policy::PolicyBundle {
		&self.access.snapshot.bundle
	}
	fn subjects(&self) -> &[String] {
		&self.access.subjects
	}
	fn push_subject(&mut self, subject: String) {
		self.access.subjects.push(subject)
	}
	async fn invalid_executor(&mut self, resource: &Resource) -> Result<()> {
		self.record_binding_refusal(resource, "invalid_executor_subject")
			.await
	}
	async fn federation_tool_lists(&mut self, home: &str) -> Result<Option<(ToolList, ToolList)>> {
		let home = aidash_domain::nodes::NodeAddress::parse(home)?;
		let tenant = self.access.identity.tenant.clone();
		Ok(
			crate::apps::identity::repositories::node_registrations::get(
				self.access.tx.as_mut(),
				&tenant,
				self.receiver.as_str(),
				&home,
			)
			.await?
			.map(|registration| (registration.tool_allowance, registration.tool_block)),
		)
	}
	async fn record_binding_refusal(&mut self, resource: &Resource, code: &str) -> Result<()> {
		let records = self
			.access
			.subjects
			.iter()
			.map(|subject| {
				let input = self
					.access
					.evaluation(subject, resource, "federation.execute");
				let mut decision = self.access.snapshot.bundle.evaluate(&input);
				decision.allowed = false;
				decision.reason = code.into();
				decision.revision = self.access.snapshot.revision;
				(input, decision)
			})
			.collect::<Vec<_>>();
		self.access.record(&records).await.map_err(Into::into)
	}
	fn context(&mut self) -> &mut Value {
		&mut self.access.context
	}
	fn resource(&self, kind: &str, id: &str, attrs: Value) -> Resource {
		self.access.resource(kind, id, attrs)
	}
	async fn require(&mut self, r: &Resource, action: &str) -> Result<()> {
		let denied = self.access.subjects.iter().any(|subject| {
			let input = self.access.evaluation(subject, r, action);
			let bundle = &self.access.snapshot.bundle;
			Access::policy_explicit_deny(bundle, &bundle.evaluate(&input))
		});
		self.access
			.require(r, action)
			.await
			.map_err(|error| match error {
				crate::Error::ForbiddenBecause(_) => {
					aidash_application::Error::RemoteExecutionRefused(if denied {
						aidash_domain::federation::execution::Refusal::Policy
					} else {
						aidash_domain::federation::execution::Refusal::PolicyAsk
					})
				}
				other => other.into(),
			})
	}
	async fn generation(&mut self, source: &str, input: &InspectInput) -> Result<Option<Value>> {
		crate::generation::foreign::inspect(&mut self.access, source, input.task_id, &input.agent)
			.await
			.map_err(Into::into)
	}
	async fn entry(&mut self, r: &EntityRef, action: &str) -> Result<Entry> {
		let result = hide_missing_definition(
			crate::authorization::catalog::tool_entry(&mut self.access, r, action, "task_delegate")
				.await,
		);
		if matches!(result, Err(crate::Error::ForbiddenBecause(_))) {
			record_missing_catalog(&mut self.access, r, action).await?;
		}
		result.map_err(|error| match error {
			crate::Error::AuthorityRefused(_) => aidash_application::Error::RemoteExecutionRefused(
				if self.access.last_policy_explicit_deny {
					aidash_domain::federation::execution::Refusal::Policy
				} else {
					aidash_domain::federation::execution::Refusal::PolicyAsk
				},
			),
			other => other.into(),
		})
	}
	async fn closure_entry(
		&mut self,
		r: &EntityRef,
		action: &str,
		users: &[EntityRef],
	) -> Result<Entry> {
		let serial = self.access.decision_serial;
		let result = hide_missing_definition(
			crate::authorization::catalog::closure_entry(&mut self.access, r, action, users).await,
		);
		if matches!(result, Err(crate::Error::ForbiddenBecause(_))) {
			if self.access.decision_serial != serial {
				return Err(aidash_application::Error::RemoteExecutionRefused(
					if self.access.last_policy_explicit_deny {
						aidash_domain::federation::execution::Refusal::Policy
					} else {
						aidash_domain::federation::execution::Refusal::PolicyAsk
					},
				));
			}
			record_missing_catalog(&mut self.access, r, action).await?;
		}
		result.map_err(Into::into)
	}
	fn entry_resource(&self, entry: &Entry) -> Resource {
		crate::authorization::catalog::resource(&self.access, entry)
	}
	async fn active_installation(&mut self, entry: &Entry) -> Result<bool> {
		crate::marketplace::active(&mut self.access, entry)
			.await
			.map_err(Into::into)
	}
	async fn pinned_installation(&mut self, entry: &Entry) -> Result<()> {
		crate::marketplace::check_pinned(&mut self.access, entry)
			.await
			.map_err(Into::into)
	}
	async fn bindings(
		&mut self,
		entry: &aidash_domain::registry::Entry,
		selection: Option<&aidash_domain::TaskModel>,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot> {
		let mut failure = None;
		let caller = self.access.subjects[..self.access.subjects.len().saturating_sub(1)].to_vec();
		crate::apps::registry::repositories::bindings::check_task_model(
			&self.runtime.borrow().store,
			true,
			&mut self.access,
			entry,
			selection,
			&caller,
		)
		.await?;
		let result = crate::apps::registry::repositories::bindings::authorized_peer(
			selection,
			&mut self.access,
			entry,
			self.runtime.borrow().store.provider_credentials.is_some(),
			&mut failure,
		)
		.await;
		if matches!(result, Err(crate::Error::ForbiddenBecause(_)))
			&& let Some((reference, serial)) = failure
		{
			let reason = if self.access.decision_serial != serial {
				if self.access.last_policy_explicit_deny {
					aidash_domain::federation::execution::Refusal::Policy
				} else {
					aidash_domain::federation::execution::Refusal::PolicyAsk
				}
			} else {
				record_missing_catalog(&mut self.access, &reference, "registry.read").await?;
				aidash_domain::federation::execution::Refusal::CatalogApproval
			};
			return Err(aidash_application::Error::RemoteExecutionRefused(reason));
		}
		result.map_err(Into::into)
	}

	async fn lineage(&mut self) -> Result<Vec<Ancestor>> {
		let f = self.runtime.borrow();
		crate::generation::remote::lineage(&mut self.access, f.config.deployment.as_str())
			.await
			.map_err(Into::into)
	}
}
#[async_trait]
impl<A, F> PeerReceiverScope for Scope<A, F>
where
	A: DerefMut<Target = Access> + Send,
	F: Borrow<Federation> + Send + Sync,
{
	async fn existing(&mut self, source: &str, grant: Uuid) -> Result<Option<Uuid>> {
		let result: NativeResult<Option<Uuid>> = async {
			let access = &mut *self.access;
			let input =
				crate::apps::identity::serializers::peer_admission::Input { grant_id: grant };
			Ok({
				let query_bind_1 = source;
				let query_bind_2 = input.grant_id;
				let query_bind_3 = self.receiver.as_str();
				crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("authorization_remote_admissions"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(source_node=? AND grant_id=? AND node=?)".to_owned(),
							vec![
								Expr::value(query_bind_1.to_owned()).into(),
								Expr::value(query_bind_2.to_owned()).into(),
								Expr::value(query_bind_3.to_owned()).into(),
							],
						))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **access.tx)
				.await?
			})
		}
		.await;
		result.map_err(Into::into)
	}
	async fn receiver_live(&mut self, expires: DateTime<Utc>) -> Result<bool> {
		let result: NativeResult<bool> = async {
			let access = &mut *self.access;
			let description_expires_at = expires;
			Ok({
				let query_bind_1 = description_expires_at;
				crate::database::native::query_scalar(
					&reinhardt::query::Query::select()
						.expr(SimpleExpr::CustomWithExpr(
							"(CAST(? AS TIMESTAMPTZ) > CLOCK_TIMESTAMP())".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(reinhardt::query::PostgresQueryBuilder),
				)
				.scalar_one(&mut **access.tx)
				.await?
			})
		}
		.await;
		result.map_err(Into::into)
	}
	async fn required_record(&mut self, id: Uuid) -> Result<State> {
		locked_record(&mut self.access, id)
			.await
			.map_err(Into::into)
	}
	async fn require_active(&mut self, d: &Description, id: Uuid) -> Result<()> {
		crate::generation::foreign::require_active(&mut self.access, d, id)
			.await
			.map_err(Into::into)
	}
	fn worker(&mut self, durable: bool) {
		if durable {
			self.access.durable_audit = true
		};
		self.access.worker()
	}
	fn corpus_digest(&mut self, digest: Option<String>) {
		self.access.home_corpus_digest = digest
	}
	fn tool_request(
		&mut self,
		request: Option<aidash_domain::federation::tool_lists::FederationToolRequest>,
	) {
		self.access.home_tool_request = request
	}
	async fn activation_wait(&mut self, run: &RunInspection) -> Result<PeerWait> {
		let refresh_enabled = self
			.runtime
			.borrow()
			.store
			.pool
			.dashboard_policy()
			.is_some();
		project_wait(&mut **self.access.tx, run, refresh_enabled)
			.await
			.map_err(Into::into)
	}
	async fn activation_run(&mut self, id: Uuid) -> Result<Option<Run>> {
		let result: NativeResult<Option<Run>> = async {
			let access = &mut *self.access;
			Ok({
				let query_bind_1 = id;
				aidash_server::database::query_as(
					&Query::select()
						.column(Asterisk)
						.from(Alias::new("task_executions"))
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **access.tx)
				.await?
			})
		}
		.await;
		result.map_err(Into::into)
	}
}
#[async_trait]
impl PeerAdmissionScope for Owned {
	async fn lock_admission(&mut self, source: &str, description: &Description) -> Result<()> {
		use reinhardt::query::IntoIden;
		let key = format!("{}:{source}:{}", self.receiver, description.task.id);
		crate::database::lock_order::advisory_xact(
			&mut **self.access.tx,
			crate::database::lock_order::LockResource::AdvisoryPeerAdmission,
			crate::database::lock_order::LockKey::Text(key.clone()),
			vec![SimpleExpr::FunctionCall(
				"hashtextextended".into_iden(),
				vec![Expr::value(key).into(), Expr::value(71_003_209_i64).into()],
			)],
		)
		.await
		.map_err(Into::into)
	}
	async fn legacy_conflict(
		&mut self,
		source: &str,
		description: &Description,
		grant: Uuid,
	) -> Result<bool> {
		let result:NativeResult<bool>=async {let access=&mut *self.access;let input=crate::apps::identity::serializers::peer_admission::Input {grant_id:grant};Ok({ let query_bind_1 = source; let query_bind_2 = description.task.id; let query_bind_3 = input.grant_id; crate::database::native::query_scalar(&reinhardt::query::Query::select()
				.expr(SimpleExpr::CustomWithExpr("(EXISTS(SELECT 1 FROM task_executions r WHERE home_node = ? AND task_id = ? AND NOT EXISTS(SELECT 1 FROM authorization_remote_admissions a WHERE a.id = r.id AND a.source_node = r.home_node AND a.grant_id = ?)))".to_owned(), vec![Expr::value(query_bind_1.to_owned()).into(), Expr::value(query_bind_2.to_owned()).into(), Expr::value(query_bind_3.to_owned()).into()]))
				.to_string(reinhardt::query::PostgresQueryBuilder))
		.scalar_one(&mut **access.tx)
		.await? })}.await;
		result.map_err(Into::into)
	}
	async fn insert(
		&mut self,
		source: &str,
		grant: Uuid,
		description: &Description,
		proposed: Uuid,
	) -> Result<()> {
		let result: NativeResult<()> = async {
			let access = &mut *self.access;
			let input =
				crate::apps::identity::serializers::peer_admission::Input { grant_id: grant };
			{
				let query_bind_1 = proposed;
				let query_bind_2 = source;
				let query_bind_3 = input.grant_id;
				let query_bind_4 = description.task.id;
				let query_bind_5 = &access.identity.tenant;
				let query_bind_6 = access.identity.credential_id;
				let query_bind_7 = &access.subjects;
				let query_bind_8 = serde_json::to_value(description)?;
				let query_bind_9 = self.receiver.as_str();
				crate::database::native::query(&format!(
					"{} ON CONFLICT DO NOTHING",
					reinhardt::query::Query::insert()
						.into_table(reinhardt::query::Alias::new(
							"authorization_remote_admissions",
						))
						.columns([
							reinhardt::query::Alias::new("id"),
							reinhardt::query::Alias::new("source_node"),
							reinhardt::query::Alias::new("grant_id"),
							reinhardt::query::Alias::new("task_id"),
							reinhardt::query::Alias::new("tenant"),
							reinhardt::query::Alias::new("credential_id"),
							reinhardt::query::Alias::new("subject_chain"),
							reinhardt::query::Alias::new("description"),
							reinhardt::query::Alias::new("node"),
						])
						.from_subquery(
							reinhardt::query::Query::select()
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()]
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_2.to_owned()).into()]
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_3.to_owned()).into()]
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_4.to_owned()).into()]
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_5.to_owned()).into()]
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_6.to_owned()).into()]
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![crate::database::text_array(query_bind_7.to_owned())]
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_8.to_owned()).into()]
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_9.to_owned()).into()]
								))
								.to_owned()
						)
						.to_owned()
						.to_string(reinhardt::query::PostgresQueryBuilder)
				))
				.execute(&mut **access.tx)
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn admitted(&mut self, source: &str, grant: Uuid) -> Result<Option<State>> {
		let result: NativeResult<Option<State>> = async {
			let access = &mut *self.access;
			// orm-query-exception: the same predicate finds the row and then locks it.
			let mut query = Query::select();
			query
				.from(Alias::new("authorization_remote_admissions"))
				.and_where(Expr::col("source_node").eq(Expr::value(source)))
				.and_where(Expr::col("grant_id").eq(Expr::value(grant)))
				.and_where(Expr::col("node").eq(Expr::value(self.receiver.as_str())));
			// Every other lock of this row names it by its id.
			let id: Option<Uuid> = crate::database::native::query_scalar(
				&query
					.clone()
					.column(Alias::new("id"))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **access.tx)
			.await?;
			let Some(id) = id else {
				return Ok(None);
			};
			let row: Option<Record> = crate::database::lock_order::queries::query_optional_as(
				&mut **access.tx,
				crate::database::lock_order::LockResource::AuthorizationRemoteAdmissions,
				vec![crate::database::lock_order::LockKey::Uuid(id)],
				crate::database::lock_order::LockMode::Share,
				None,
				query
					.column(Asterisk)
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.to_owned(),
			)
			.await?;
			Ok(row.map(Into::into))
		}
		.await;
		result.map_err(Into::into)
	}
	async fn admission_live(&mut self, expires: DateTime<Utc>) -> Result<bool> {
		let result: NativeResult<bool> = async {
			let access = &mut *self.access;
			let description_expires_at = expires;
			Ok({
				let query_bind_1 = description_expires_at;
				crate::database::native::query_scalar(
					&reinhardt::query::Query::select()
						.expr(SimpleExpr::CustomWithExpr(
							"(CAST(? AS TIMESTAMPTZ) > CLOCK_TIMESTAMP())".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(reinhardt::query::PostgresQueryBuilder),
				)
				.scalar_one(&mut **access.tx)
				.await?
			})
		}
		.await;
		result.map_err(Into::into)
	}
	async fn bind_foreign(&mut self, d: &Description, id: Uuid, activate: bool) -> Result<()> {
		crate::generation::foreign::bind(&self.runtime, &mut self.access, d, id, activate)
			.await
			.map_err(Into::into)
	}
	async fn save_tool_request(&mut self, id: Uuid, description: &Description) -> Result<()> {
		let identity = self.identity();
		let subjects = self.access.subjects.clone();
		let tenancy = self.access.tenancy()?;
		self.runtime
			.store
			.pool
			.scoped_beside("remote_tool_request", &tenancy, async |tx| {
				save_tool_request(&mut **tx, id, &identity, &subjects, description).await
			})
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
	async fn activation_record(&mut self, id: Uuid) -> Result<Option<State>> {
		crate::apps::execution::repositories::node_cancellations::require_admission_open(
			&mut **self.access.tx,
			id,
		)
		.await?;
		let result: NativeResult<Option<State>> = async {
			let access = &mut *self.access;
			let row: Option<Record> = crate::database::lock_order::queries::query_optional_as(
				&mut **access.tx,
				crate::database::lock_order::LockResource::AuthorizationRemoteAdmissions,
				vec![crate::database::lock_order::LockKey::Uuid(id)],
				crate::database::lock_order::LockMode::Share,
				None,
				Query::select()
					.column(Asterisk)
					.from(Alias::new("authorization_remote_admissions"))
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
					.to_owned(),
			)
			.await?;
			Ok(row.map(Into::into))
		}
		.await;
		result.map_err(Into::into)
	}
	async fn lock_activation(&mut self, source: &str, description: &Description) -> Result<()> {
		use reinhardt::query::IntoIden;
		let key = format!("{}:{source}:{}", self.receiver, description.task.id);
		crate::database::lock_order::advisory_xact(
			&mut **self.access.tx,
			crate::database::lock_order::LockResource::AdvisoryPeerAdmission,
			crate::database::lock_order::LockKey::Text(key.clone()),
			vec![SimpleExpr::FunctionCall(
				"hashtextextended".into_iden(),
				vec![Expr::value(key).into(), Expr::value(71_003_209_i64).into()],
			)],
		)
		.await
		.map_err(Into::into)
	}
	async fn insert_run(
		&mut self,
		source: &str,
		id: Uuid,
		description: &Description,
	) -> Result<()> {
		let result: NativeResult<()> = async {
			let access = &mut *self.access;
			let d = description;
			crate::apps::workspaces::repositories::conducted::receive(
				access,
				&self.runtime,
				&self.receiver,
				id,
				d,
			)
			.await?;
			let node = access.node_id.clone();
			let snapshot = d.inspection.binding_snapshot.clone();
			snapshot.validate()?;
			if snapshot.agent.registry_deployment != node || !snapshot.remote {
				return Err(crate::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			// The receiver executes the Run, so its own Cache Salt Key decides;
			// the scoped admission's mapped Tenant salts it.
			self.runtime.store.require_run_projection(&snapshot)?;
			aidash_application::usage::require(
				self.runtime.store.admission.as_ref(),
				&access.identity.tenant,
				aidash_application::usage::Work::Run,
			)
			.await?;
			// The receiver executes the Run, so its own Tenant and Node
			// Instructions apply, pinned with the admission (#1010).
			let standing = super::standing_instructions::standing(
				&mut **access.tx,
				&access.identity.tenant,
				self.receiver.as_str(),
			)
			.await?;
			use aidash_domain::role_prompts::{Pinned, Position, Requester};
			let role_prompt = self
				.runtime
				.store
				.role_prompts
				.load(std::sync::atomic::Ordering::Relaxed)
				.then(|| {
					Pinned::new(
						Requester::AnotherNode,
						Position::for_agent(&snapshot.agent.id),
					)
				});
			let mut context = crate::context::Context::admitted(snapshot, standing);
			self.runtime.store.pin_native_cache(&mut context);
			context.role_prompt = role_prompt;
			let context_value = serde_json::to_value(context)?;
			let tenant_value = access.identity.tenant.clone();
			let receiver_value = self.receiver.as_str().to_owned();
			let agent_id = d.inspection.agent.id.clone();
			let agent_version = d.inspection.agent.version.clone();
			let source_value = source.to_owned();
			crate::database::lock_order::execute_checked_insert_for(
				&mut **access.tx,
				crate::database::lock_order::LockResource::TaskExecutions,
				crate::database::lock_order::LockKey::Uuid(id),
				|insert| {
					insert
						.columns(
							[
								"id",
								"task_id",
								"thread_id",
								"home_node",
								"node",
								"agent_id",
								"agent_version",
								"context",
								"tenant",
							]
							.map(Alias::new),
						)
						.from_subquery(
							Query::select()
								.expr(Expr::value(id))
								.expr(Expr::value(d.task.id))
								.expr(Expr::value(d.task.thread_id))
								.expr(Expr::value(source_value))
								.expr(Expr::value(receiver_value))
								.expr(Expr::value(agent_id))
								.expr(Expr::value(agent_version))
								.expr(Expr::value(context_value))
								.expr(Expr::value(tenant_value))
								.to_owned(),
						)
						.on_conflict(reinhardt::query::OnConflict::new().do_nothing().to_owned());
				},
			)
			.await?;
			crate::apps::identity::services::run_inputs::publish_peer_task(
				&mut **access.tx,
				&access.identity.tenant,
				id,
				d.task.thread_id,
				d.task.id,
			)
			.await?;
			super::provider_credentials::admit(
				&mut **access.tx,
				id,
				&access.identity.tenant,
				&d.inspection.binding_snapshot,
				self.runtime.store.provider_credentials.is_some(),
				self.runtime.store.data_protection_floor,
				&self.runtime.store.keyless,
			)
			.await?;
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn accept_message(
		self,
		id: Uuid,
		sender: &str,
		content: &str,
		key: &str,
		limit: usize,
	) -> Result<()> {
		let mut access = (*self.access).into_native()?;
		let result = self
			.runtime
			.store
			.accept_run_message_in(access.tx.as_mut(), id, sender, content, key, limit)
			.await;
		access.finish(result).await.map_err(Into::into)
	}
	async fn finish(self, result: Result<()>) -> Result<()> {
		(*self.access)
			.finish(result.map_err(Into::into))
			.await
			.map_err(Into::into)
	}
}
/// Inbound peer requests name a record, not a Tenant. Until #241 gives every
/// Node a Tenant, they find it across Tenants.
fn inbound() -> TenancyScope {
	TenancyScope::Deployment(DeploymentScopeReason::FederationInbound)
}

pub(crate) async fn record_in(
	db: impl crate::database::native::Executor,
	id: Uuid,
) -> NativeResult<Option<State>> {
	let row: Option<Record> = crate::database::native::query_as(
		&Query::select()
			.column(Asterisk)
			.from(Alias::new("authorization_remote_admissions"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(db)
	.await?;
	Ok(row.map(Into::into))
}

#[async_trait]
impl PeerAdmissionRecords for Records<'_> {
	async fn record(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<Option<State>> {
		record_in(self.store.pool.in_scope_with(outside, &inbound()), id)
			.await
			.map_err(Into::into)
	}
	async fn description(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<Value> {
		let result: NativeResult<Value> = async {
			let f_store = self.store;
			let run_id = id;
			Ok({
				let query_bind_1 = run_id;
				crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("description"))
						.from(Alias::new("authorization_remote_admissions"))
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.to_string(PostgresQueryBuilder),
				)
				.scalar_one(f_store.pool.in_scope_with(outside, &inbound()))
				.await?
			})
		}
		.await;
		result.map_err(Into::into)
	}
}
#[async_trait]
impl PeerAdmissionRecords for Repository<'_> {
	async fn record(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<Option<State>> {
		Records {
			store: &self.runtime.store,
		}
		.record(outside, id)
		.await
	}
	async fn description(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<Value> {
		Records {
			store: &self.runtime.store,
		}
		.description(outside, id)
		.await
	}
}
#[async_trait]
impl PeerAdmissionRepository for Repository<'_> {
	type Scope = Owned;
	fn node_id(&self) -> &str {
		self.runtime.config.deployment.as_str()
	}
	async fn request(
		&self,
		outside: &mut aidash_application::OutsideTx,
		receiver: &aidash_domain::nodes::NodeName,
		source: &str,
		path: &str,
		input: &Value,
	) -> Result<Value> {
		let sender = aidash_domain::federation::route::Sender {
			tenant: self.runtime.node_tenant_of(outside, receiver).await?,
			node: Some(receiver.clone()),
			subject: None,
		};
		crate::authorization::peer::authority_request(self.runtime, &sender, source, path, input)
			.await
			.map_err(Into::into)
	}
	async fn mapped(
		&self,
		outside: &mut aidash_application::OutsideTx,
		receiver: &aidash_domain::nodes::NodeName,
		source: &str,
		subject: &str,
	) -> Result<Owned> {
		let access = crate::database::native::Open::lending(outside, async |outside| {
			crate::authorization::peer::mapped_access(
				outside,
				self.runtime,
				receiver,
				source,
				subject,
			)
			.await
		})
		.await?;
		Ok(Scope {
			runtime: self.runtime.clone(),
			access: Box::new(access.detach()),
			receiver: receiver.clone(),
		})
	}
	async fn verify_record(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		source: &str,
	) -> Result<Option<State>> {
		let f = self.runtime;
		f.store
			.pool
			.atomic_with(outside, &inbound(), async |tx| {
				crate::apps::federation::peer::models::AuthorizationRemoteAdmission::by_id(
					tx, id, source,
				)
				.await
			})
			.await
			.map(|row| row.map(Into::into))
			.map_err(Into::into)
	}
	async fn status_record(
		&self,
		outside: &mut aidash_application::OutsideTx,
		source: &str,
		grant: Uuid,
	) -> Result<Option<State>> {
		let result: NativeResult<Option<State>> = async {
			let f = self.runtime;
			let input =
				crate::apps::identity::serializers::peer_admission::Input { grant_id: grant };
			let row: Option<Record> = {
				let query_bind_1 = source;
				let query_bind_2 = input.grant_id;
				crate::database::native::query_as(
					&Query::select()
						.column(Asterisk)
						.from(Alias::new("authorization_remote_admissions"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(source_node=? AND grant_id=?)".to_owned(),
							vec![
								Expr::value(query_bind_1.to_owned()).into(),
								Expr::value(query_bind_2.to_owned()).into(),
							],
						))
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(f.store.pool.in_scope_with(outside, &inbound()))
				.await?
			};
			Ok(row.map(Into::into))
		}
		.await;
		result.map_err(Into::into)
	}
	async fn status_run(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		source: &str,
	) -> Result<Option<(RunInspection, PeerWait)>> {
		let result: NativeResult<Option<(RunInspection, PeerWait)>> = async {
			let f = self.runtime;
			// Read the Run and its Intervention from one MVCC snapshot, even
			// when a concurrent control decision replaces the pause.
			let mut tx = f
				.store
				.pool
				.begin_serializable_with(outside, &inbound())
				.await?;
			let record_id = id;
			let raw: Option<crate::domain::run_state::RawRun> = {
				let query_bind_1 = record_id;
				let query_bind_2 = source;
				aidash_server::database::query_as(
					&Query::select()
						.column(Asterisk)
						.from(Alias::new("task_executions"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(id=? AND home_node=?)".to_owned(),
							vec![
								Expr::value(query_bind_1.to_owned()).into(),
								Expr::value(query_bind_2.to_owned()).into(),
							],
						))
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **tx)
				.await?
			};
			let projection = if let Some(raw) = raw {
				let run = raw.inspect();
				let wait = project_wait(&mut **tx, &run, f.store.pool.dashboard_policy().is_some())
					.await?;
				Some((run, wait))
			} else {
				None
			};
			tx.commit().await?;
			Ok(projection)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn leaf_record(
		&self,
		outside: &mut aidash_application::OutsideTx,
		source: &str,
		grant: Uuid,
		id: Uuid,
	) -> Result<Option<State>> {
		let result: NativeResult<Option<State>> = async {
			let f = self.runtime;
			let admission = id;
			let row: Option<Record> = {
				let query_bind_1 = admission;
				let query_bind_2 = source;
				let query_bind_3 = grant;
				crate::database::native::query_as(
					&Query::select()
						.column(Asterisk)
						.from(Alias::new("authorization_remote_admissions"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(id=? AND source_node=? AND grant_id=?)".to_owned(),
							vec![
								Expr::value(query_bind_1.to_owned()).into(),
								Expr::value(query_bind_2.to_owned()).into(),
								Expr::value(query_bind_3.to_owned()).into(),
							],
						))
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(f.store.pool.in_scope_with(outside, &inbound()))
				.await?
			};
			Ok(row.map(Into::into))
		}
		.await;
		result.map_err(Into::into)
	}
	async fn run(&self, outside: &mut aidash_application::OutsideTx, id: Uuid) -> Result<Run> {
		let store = &self.runtime.store;
		let scope = store.run_tenancy(outside, id).await?;
		store.run(outside, &scope, id).await.map_err(Into::into)
	}
	async fn inspect_run(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<RunInspection> {
		let store = &self.runtime.store;
		let scope = store.run_tenancy(outside, id).await?;
		store
			.inspect_run(outside, &scope, id)
			.await
			.map_err(Into::into)
	}
	async fn cancel_admission(
		&self,
		outside: &mut aidash_application::OutsideTx,
		admitted: &aidash_application::federation::inbound::Admitted,
		request: &aidash_application::federation::inbound::RequestDigest<'_>,
		id: Uuid,
		grant: Uuid,
	) -> Result<aidash_domain::federation::execution::admission::Activation> {
		let tenant = admitted.tenant.as_str();
		let receiver = &admitted.receiver.node;
		let source = admitted.sender.to_string();
		let source = source.as_str();
		let subject = admitted.subject().unwrap_or("");
		let store = &self.runtime.store;
		let activation = crate::apps::execution::models::subnode_journal::batch::transaction_with!(
			outside,
			&store.pool,
			&TenancyScope::tenant(tenant)?,
			async |tx| {
				// A stop waits for no Authority Change (ADR 0121). The admission's own row
				// lock below is enough: its Run's step holds that row shared for as long as
				// it runs, and the Home Node learns the admission's id only once it has
				// committed, so a cancel cannot overtake its admission.
				crate::authorization::Authorization::load_with_mode(tx, tenant, false).await?;
				super::nodes::lock_tenant(&mut **tx, tenant).await?;
				crate::transactions::gate::read_in(tx).await?;
				let owner = store.deployment.node(receiver.clone());
				let sender = aidash_domain::nodes::NodeAddress::parse(source)?;
				let record: Option<Record> =
					crate::database::lock_order::queries::query_optional_as(
						&mut **tx,
						crate::database::lock_order::LockResource::AuthorizationRemoteAdmissions,
						vec![crate::database::lock_order::LockKey::Uuid(id)],
						crate::database::lock_order::LockMode::Update,
						None,
						Query::select()
							.column(Asterisk)
							.from(Alias::new("authorization_remote_admissions"))
							.and_where(Expr::col("id").eq(Expr::value(id)))
							.and_where(Expr::col("tenant").eq(tenant))
							.to_owned(),
					)
					.await?;
				let mut record = if let Some(record) = record {
					record
				} else {
					if super::nodes::is_live(&mut **tx, tenant, receiver.as_str()).await? {
						return Err(crate::Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						));
					}
					if crate::apps::identity::serializers::peer_admission::cancel_request(request)
						== Some((id, grant))
						&& let Some(saved) = terminal::replay_in(
							&mut **tx, tenant, &owner, &sender, subject, request,
						)
						.await?
					{
						return Ok(saved);
					}
					return Err(crate::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					));
				};
				if record.node != receiver.as_str()
					|| record.source_node != source
					|| record.grant_id != grant
				{
					return Err(crate::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::WrongScope,
					));
				}
				cancel_in(tx.as_mut(), tenant, id).await?;
				record.cancelled = true;
				let run: Option<aidash_domain::run_state::RawRun> =
					crate::database::lock_order::queries::query_optional_record(
						&mut **tx,
						crate::database::lock_order::LockResource::TaskExecutions,
						vec![crate::database::lock_order::LockKey::Uuid(id)],
						crate::database::lock_order::LockMode::Update,
						None,
						Query::select()
							.column(Asterisk)
							.from(Alias::new("task_executions"))
							.and_where(Expr::col("id").eq(Expr::value(id)))
							.and_where(Expr::col("tenant").eq(tenant))
							.to_owned(),
					)
					.await?;
				if let Some(raw) = run {
					if raw.metadata.node != *receiver
						|| raw.metadata.home_node != source
						|| raw.metadata.task_id != record.task_id
					{
						return Err(crate::Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::WrongScope,
						));
					}
					if !raw.metadata.phase.is_terminal()
						&& raw.metadata.control != aidash_domain::RunControl::Cancelled
					{
						store
							.control_in(tx, id, aidash_domain::RunControlAction::Cancel)
							.await?;
					}
				}
				let activation =
					terminal::response_in(&mut **tx, &store.deployment, &record).await?;

				Ok(activation)
			},
		)
		.await?;
		self.runtime.notify.notify_waiters();
		Ok(activation)
	}

	async fn control(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		action: &RemoteExecutionControl,
		tool_ask: Option<&ToolAskTarget>,
	) -> Result<(RunInspection, PeerWait)> {
		let store = &self.runtime.store;
		let scope = store.run_tenancy(outside, id).await?;
		async {
			crate::apps::execution::models::subnode_journal::batch::transaction_with!(
				outside,
				&store.pool,
				&scope,
				async |tx| {
					crate::transactions::gate::read_in(tx).await?;
					if let Some(ask) = tool_ask {
						require_home_ask(&mut **tx, id, &ask.call, &ask.key).await?;
					} else if matches!(
						action,
						RemoteExecutionControl::Pause
							| RemoteExecutionControl::Resume
							| RemoteExecutionControl::Recompact { .. }
					) {
						// A repeated ResumeSettlement is answered under a Safety Stop too, so
						// `resume_received_in` checks for one itself. A Home pause would overwrite the control source that protects the Safety Stop.
						require_no_safety_stop(
							&mut **tx,
							id,
							crate::database::lock_order::LockMode::NoKeyUpdate,
						)
						.await?;
					}
					let run = match action {
						RemoteExecutionControl::ResumeSettlement {
							settlement_id,
							operation_id,
							acknowledged,
							goal_rewritten,
						} => {
							use crate::apps::execution::repositories::settlement as settlement_repo;
							use crate::apps::workspaces::repositories::goals;
							let raw = goals::locked_execution(&mut **tx, id).await?.ok_or(
								crate::Error::ForbiddenBecause(
									aidash_domain::ForbiddenReason::CrossNodeGrantRevoked,
								),
							)?;
							let tenant: String = crate::database::native::query_scalar(
								&Query::select()
									.column(Alias::new("tenant"))
									.from(Alias::new("task_executions"))
									.and_where(Expr::col("id").eq(Expr::value(id)))
									.to_string(PostgresQueryBuilder),
							)
							.scalar_one(&mut **tx)
							.await?;
							let record = settlement_repo::by_id_in(
								&mut **tx,
								&tenant,
								aidash_domain::settlement::SettlementId::from_uuid(*settlement_id),
							)
							.await?
							.ok_or_else(|| {
								crate::Error::Conflict("Settlement record unavailable".into())
							})?;
							goals::resume::resume_received_in(
								&mut **tx,
								raw.decode()?,
								&record,
								&goals::RemoteResume {
									settlement_id: *settlement_id,
									operation_id: *operation_id,
									acknowledged: acknowledged.clone(),
									goal_rewritten: *goal_rewritten,
								},
							)
							.await?
						}
						RemoteExecutionControl::Recompact { pause_id } => {
							store.recompact_in(tx, id, *pause_id).await?
						}
						_ => store.control_in(tx, id, action.action()).await?,
					};

					let wait =
						project_wait(&mut **tx, &run, store.pool.dashboard_policy().is_some())
							.await?;
					Ok((run, wait))
				},
			)
			.await
		}
		.await
		.map_err(Into::into)
	}
	async fn decline_call(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		call: &str,
		rest_of_run: bool,
		tool_ask_key: Option<&str>,
	) -> Result<(
		RunInspection,
		PeerWait,
		aidash_domain::run_state::PausedCall,
	)> {
		let store = self.runtime.store.clone();
		let call = call.to_owned();
		let tool_ask_key = tool_ask_key.map(str::to_owned);
		let scope = store.run_tenancy(outside, id).await?;
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						crate::transactions::gate::read_in(tx).await?;
						if let Some(key) = tool_ask_key.as_deref() {
							require_home_ask(&mut **tx, id, &call, key)
								.await
								.map_err(crate::Error::from)?;
						} else {
							require_no_safety_stop(
								&mut **tx,
								id,
								crate::database::lock_order::LockMode::Update,
							)
							.await
							.map_err(crate::Error::from)?;
						}
						// The receiver's event says the Home declined it, and never names the Home's person.
						let declined = store
							.decline_call_in(tx, id, &call, "home", rest_of_run)
							.await?;
						let wait = project_wait(
							&mut **tx,
							&declined.run,
							store.pool.dashboard_policy().is_some(),
						)
						.await?;
						Ok((declined, wait))
					})
					.await
			})
		})
		.await
		.map_err(|_| aidash_application::Error::Conflict("node is draining".into()))?;
		output.apply_refusal_note();
		let (declined, wait) = output.value?;
		self.runtime
			.store
			.run_control_committed(id, declined.run.control);
		Ok((declined.run, wait, declined.call))
	}
	fn messages(&self, run: &Run) -> Box<dyn AdmissionMessages + '_> {
		Box::new(crate::federation::Home::new(
			self.runtime.clone(),
			run.clone(),
		))
	}
	async fn message_limit(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<usize> {
		self.runtime
			.run_message_limit(outside, run)
			.await
			.map_err(Into::into)
	}
	async fn message_recorded(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		key: &str,
		content: &str,
	) -> bool {
		let store = &self.runtime.store;
		match store.run_tenancy(outside, id).await {
			Ok(scope) => store
				.run_input_sequence(outside, &scope, id, key, content)
				.await
				.is_ok(),
			Err(_) => false,
		}
	}
	async fn deliver(&self, outside: &mut aidash_application::OutsideTx, run: &Run) -> Result<()> {
		self.runtime
			.deliver_run_messages(outside, run)
			.await
			.map_err(Into::into)
	}
	fn notify(&self) {
		self.runtime.notify.notify_waiters()
	}
}

async fn require_no_safety_stop(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: Uuid,
	mode: crate::database::lock_order::LockMode,
) -> Result<()> {
	if crate::apps::execution::repositories::subnodes::safety_paused(tx, run, mode).await? {
		return Err(aidash_application::Error::Conflict(
			"the receiving Node's Safety Stop holds the remote Run".into(),
		));
	}
	Ok(())
}

async fn require_home_ask(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: Uuid,
	call: &str,
	key: &str,
) -> Result<()> {
	if !super::tool_asks::lock_ask(tx, run, call, key, AskSide::Home).await? {
		return Err(aidash_application::Error::Conflict(
			"the remote Run does not wait for that answer".into(),
		));
	}
	Ok(())
}

#[async_trait]
impl AdmissionMessages for crate::federation::Home {
	async fn reserve(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		content: &str,
	) -> Result<bool> {
		self.reserve_run_message(outside, key, content)
			.await
			.map_err(Into::into)
	}
	async fn release(&self, outside: &mut aidash_application::OutsideTx, key: &str) -> Result<()> {
		self.release_run_messages(outside, &[key.to_owned()])
			.await
			.map_err(Into::into)
	}
	async fn commit(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		content: &str,
	) -> Result<()> {
		self.commit_run_message(outside, key, content)
			.await
			.map_err(Into::into)
	}
}
impl From<aidash_domain::federation::execution::admission::Admission>
	for crate::apps::identity::serializers::peer_admission::Admission
{
	fn from(v: aidash_domain::federation::execution::admission::Admission) -> Self {
		Self {
			id: v.id,
			source_node: v.source_node,
			grant_id: v.grant_id,
			task_id: v.task_id,
			expires_at: v.expires_at,
		}
	}
}

/// Permanent cancellation belongs to the original admission row. The caller
/// retains the policy/gate and exact binding locks; this never invents a Run.
pub(crate) async fn cancel_in(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> NativeResult<()> {
	let changed = crate::database::native::query(
		&Query::update()
			.table(Alias::new("authorization_remote_admissions"))
			.value(Alias::new("cancelled"), true)
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("tenant").eq(tenant))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?
	.rows_affected();
	if changed != 1 {
		return Err(crate::Error::Conflict(
			"cancellation admission owner disappeared".into(),
		));
	}
	Ok(())
}
