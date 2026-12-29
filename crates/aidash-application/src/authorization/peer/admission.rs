//! Home callbacks precede local leases; current authority is rechecked at every executable boundary.
use crate::{
	Error, Result,
	ports::authorization::peer::{
		PeerAdmissionRecords, PeerAdmissionRepository, PeerAdmissionScope, PeerInspectionScope,
		PeerReceiverScope, PeerWait,
	},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	RunControl, RunMetadata, RunPhase, TaskStatus,
	context::recovery::{Failure as ContextFailure, SummaryExhaustion},
	federation::execution::{
		Described, Description,
		admission::{
			Activation, Admission, InspectInput, Message, MessageReceipt, REMOTE_WAIT_SENTENCE,
			Record, RemoteExecutionControl, RemoteExecutionControlState, RemoteExecutionPhase,
			ToolAskTarget,
		},
	},
	nodes::NodeName,
	policy::SubjectKind,
	registry::{AgentConfig, EntityRef},
	run_state::{RecoveryState, RunInspection},
	semantic::{Failure, remote::VERSION},
};
use serde_json::json;
use uuid::Uuid;

async fn finish<S: PeerAdmissionScope, T>(
	scope: crate::Held<'_, S>,
	result: Result<T>,
) -> Result<T> {
	let scope = scope.into_unheld();
	match result {
		Ok(value) => {
			scope.finish(Ok(())).await?;
			Ok(value)
		}
		Err(error) => {
			scope.finish(Err(error)).await?;
			Err(Error::Internal(
				"receiver scope accepted a rejected effect".into(),
			))
		}
	}
}
fn summary_exhaustion(
	control: RunControl,
	phase: RunPhase,
	recovery: Option<&RecoveryState>,
) -> Option<SummaryExhaustion> {
	if control != RunControl::Paused || phase.is_terminal() {
		return None;
	}
	let recovery = recovery?;
	if recovery.context_reason != Some(ContextFailure::SummaryAllowanceExhausted) {
		return None;
	}
	recovery.summary_exhaustion
}
fn semantic_failure(error: &Error) -> Failure {
	match error {
		Error::RemoteSemantic(reason) => *reason,
		Error::RemoteExecutionRefused(
			aidash_domain::federation::execution::Refusal::NodeUnreachable,
		) => Failure::Unavailable,
		Error::ForbiddenBecause(_) | Error::Unauthorized | Error::RemoteExecutionRefused(_) => {
			Failure::Authority
		}
		Error::Invalid(_) | Error::NotFound(_) => Failure::Configuration,
		_ => Failure::Unavailable,
	}
}
pub async fn run_grant<R: PeerAdmissionRecords + ?Sized>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	run: &RunMetadata,
) -> Result<Option<Uuid>> {
	Ok(run_record(outside, repository, run)
		.await?
		.map(|record| record.grant_id))
}

/// A permanent receiver stop for this Run. A revoked or unreachable grant
/// alone does not establish that Home instructed the receiver to stop.
pub async fn run_cancelled<R: PeerAdmissionRecords + ?Sized>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	run: &RunMetadata,
) -> Result<bool> {
	Ok(run_record(outside, repository, run)
		.await?
		.is_some_and(|record| record.cancelled))
}

async fn run_record<R: PeerAdmissionRecords + ?Sized>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	run: &RunMetadata,
) -> Result<Option<Record>> {
	let Some(record) = repository.record(outside, run.id).await? else {
		return Ok(None);
	};
	let description: Description = serde_json::from_value(record.description.clone())?;
	if !record.matches_run(run, &description) {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	};
	Ok(Some(record))
}
pub fn validate_receiver(
	deployment: &str,
	receiver: &NodeName,
	source: &str,
	description: &Description,
) -> Result<()> {
	aidash_domain::federation::execution::node_handoff::require_target(
		description.node_handoff.as_ref(),
		&description.inspection.binding_snapshot.agent.local(),
		source,
		&format!("{deployment}/{receiver}"),
		description.task.goal.as_deref(),
	)?;
	description.inspection.binding_snapshot.validate()?;
	if !description.inspection.binding_snapshot.remote {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	Ok(())
}

/// What the receiver's policy may read about the Home Task it decides for.
pub fn describe_task(context: &mut serde_json::Value, description: &Description) {
	context["source_thread_id"] = json!(description.task.thread_id);
	context["source_task_id"] = json!(description.task.id);
	context["source_task_revision"] = json!(description.task.revision);
	context["named_topology_participant"] = json!(
		description
			.node_handoff
			.as_ref()
			.is_some_and(|route| route.agent.is_some())
	);
}

/// The resource ID a receiver's policy decides the Home Task's Thread by.
pub fn home_thread(source: &str, description: &Description) -> String {
	format!("{source}/threads/{}", description.task.thread_id)
}

/// Evaluate the receiver's policy and current bindings under its own mapped authority.
pub async fn check_receiver<S: PeerReceiverScope>(
	scope: &mut S,
	source: &str,
	description: &Description,
) -> Result<()> {
	describe_task(scope.context(), description);
	let mut input = InspectInput {
		task_model: description.inspection.task_model.clone(),
		tool_request: None,
		task_id: Some(description.task.id),
		agent: EntityRef {
			id: description.inspection.agent.id.clone(),
			version: description.inspection.agent.version.clone(),
		},
		requirements: serde_json::from_value(description.task.requirements.clone())?,
	};
	let activated = match scope.existing(source, description.grant_id).await? {
		Some(id) => scope.activation_run(id).await?,
		None => None,
	};
	// Once this Node has started the Run, the Home decides whether the grant
	// still lives (#1013): its lifetime bounds only the admission, and the
	// Home keeps a started grant while its Task is open, Stint asleep or not.
	let started = activated.is_some();
	if !started || description.node_handoff.is_some() {
		// A stale preparation or an older Home cannot bypass the receiver's lists.
		input.tool_request = Some(
			super::tool_request::requested_tools(description)?
				.map(|request| request.tools)
				.unwrap_or_default(),
		);
	}
	let retained = activated.is_some_and(|run| {
		run.context.binding_snapshot.as_deref() == Some(&description.inspection.binding_snapshot)
	});
	let fresh = if retained {
		super::execution::inspect_retained(scope, source, &input, &description.inspection).await?
	} else {
		super::execution::inspect(scope, source, &input).await?
	};
	if !fresh.satisfies(&description.inspection) {
		return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
	};
	let thread = scope.resource("thread", &home_thread(source, description), json!({}));
	scope.require(&thread, "thread.read").await?;
	if !description.semantic.disabled() {
		if fresh.semantic_memory != VERSION {
			return Err(Error::RemoteSemantic(Failure::Configuration));
		};
		scope.require(&thread, "semantic.use").await?
	};
	if description.semantic.native().is_some() {
		scope.require(&thread, "memory.use").await?;
	}
	let task = scope.resource(
		"task",
		&format!("{source}/tasks/{}", description.task.id),
		json!({"created_by":description.task.created_by,"requirements":description.task.requirements}),
	);
	scope.require(&task, "task.read").await?;
	scope.require(&task, "task.execute").await?;
	if !started && !scope.receiver_live(description.expires_at).await? {
		return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
	};
	Ok(())
}

/// The lease keeps `outside` until it is released.
pub async fn receiver_lease<'o, R: PeerAdmissionRepository>(
	outside: &'o mut crate::OutsideTx,
	repository: &R,
	receiver: &NodeName,
	source: &str,
	description: Description,
) -> Result<(crate::Held<'o, R::Scope>, Description)> {
	validate_receiver(repository.node_id(), receiver, source, &description)?;
	let scope = repository
		.mapped(outside, receiver, source, &description.source_subject)
		.await?;
	let mut scope = outside.holding(scope);
	let result = check_receiver(&mut *scope, source, &description).await;
	if let Err(error) = result {
		return finish(scope, Err(error)).await;
	};
	Ok((scope, description))
}
/// Ask Home to describe the grant. No receiver transaction is held during this RPC.
pub async fn described<R: PeerAdmissionRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	receiver: &NodeName,
	source: &str,
	grant: Uuid,
) -> Result<Described> {
	let reply = Described::from_value(
		repository
			.request(
				outside,
				receiver,
				source,
				"/scoped/execution/grants/describe",
				&json!({"grant_id":grant}),
			)
			.await?,
	)?;
	let description = &reply.description;
	if description.source_node != source
		|| description.target_node != format!("{}/{receiver}", repository.node_id())
		|| description.grant_id != grant
		|| description.task.status != TaskStatus::Open
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	};
	Ok(reply)
}
/// Lease the receiver authority Home describes, keeping the Thread corpus
/// digest the same reply reports (#191). `None` when the grant carries no Home
/// semantic access.
async fn described_lease<'o, R: PeerAdmissionRepository>(
	outside: &'o mut crate::OutsideTx,
	repository: &R,
	receiver: &NodeName,
	source: &str,
	grant: Uuid,
) -> Result<(crate::Held<'o, R::Scope>, Description, Option<String>)> {
	// Home may inspect this receiver while it describes the grant.
	let Described {
		description,
		corpus_digest,
	} = described(outside, repository, receiver, source, grant).await?;
	let (scope, description) =
		receiver_lease(outside, repository, receiver, source, description).await?;
	Ok((scope, description, corpus_digest))
}
pub async fn lease<'o, R: PeerAdmissionRepository>(
	outside: &'o mut crate::OutsideTx,
	repository: &R,
	receiver: &NodeName,
	source: &str,
	grant: Uuid,
) -> Result<(crate::Held<'o, R::Scope>, Description)> {
	// The digest only matters to a worker's Retrieval Key.
	let (scope, description, _) =
		described_lease(outside, repository, receiver, source, grant).await?;
	Ok((scope, description))
}
pub async fn admit<R: PeerAdmissionRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	receiver: &NodeName,
	source: &str,
	grant: Uuid,
) -> Result<Admission> {
	let (mut scope, description) = lease(outside, repository, receiver, source, grant).await?;
	let result = async {
		scope.lock_admission(source, &description).await?;
		if scope.legacy_conflict(source, &description, grant).await? {
			return Err(Error::Conflict(
				"task already has an incompatible execution".into(),
			));
		};
		let existing = scope.existing(source, grant).await?;
		if existing.is_none()
			&& !scope
				.active_installation(&description.inspection.agent)
				.await?
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
		};
		scope
			.insert(source, grant, &description, Uuid::new_v4())
			.await?;
		let record = scope.admitted(source, grant).await?.ok_or_else(|| {
			Error::Conflict("source task already has a different admission".into())
		})?;
		if !record.matches(&scope.identity(), scope.subjects(), &description)? {
			return Err(Error::Conflict(
				"admission already binds different authority".into(),
			));
		};
		if !scope.admission_live(description.expires_at).await? {
			return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
		};
		scope.bind_foreign(&description, record.id, false).await?;
		Ok(record.view(&description))
	}
	.await;
	finish(scope, result).await
}
pub async fn verify<R: PeerAdmissionRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	receiver: &NodeName,
	source: &str,
	id: Uuid,
) -> Result<bool> {
	let record = repository
		.verify_record(outside, id, source)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	let (scope, description) =
		lease(outside, repository, receiver, source, record.grant_id).await?;
	let result = if record.matches(&scope.identity(), scope.subjects(), &description)? {
		Ok(true)
	} else {
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	};
	finish(scope, result).await
}
/// Translate failures while describing or inspecting the receiver. A stale
/// registration is distinct from a transient Home outage or retired projection.
pub fn worker_lease_error(description: &Description, error: Error) -> Error {
	if matches!(
		&error,
		Error::NodeUnreachable { .. } | Error::ProjectionRetired(_) | Error::ExposureRetired(_)
	) {
		return error;
	}
	if description.semantic.disabled() {
		match error {
			Error::RemoteExecutionRefused(
				aidash_domain::federation::execution::Refusal::NodeUnreachable,
			) => Error::upstream(
				crate::upstream::Service::Federation,
				"inspect remote execution authority",
				"remote execution authority unavailable",
			),
			Error::RemoteExecutionRefused(_) => {
				Error::ForbiddenBecause(ForbiddenReason::CrossNodeGrantRevoked)
			}
			other => other,
		}
	} else {
		Error::RemoteSemantic(semantic_failure(&error))
	}
}

/// Fence the mapped principal against the locked admission before using its tools.
pub async fn bind_receiver_worker<S: PeerReceiverScope>(
	scope: &mut S,
	run: &RunMetadata,
	description: &Description,
	corpus_digest: Option<String>,
) -> Result<AgentConfig> {
	let record = scope.required_record(run.id).await?;
	if !record.matches(&scope.identity(), scope.subjects(), description)? {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	};
	scope.require_active(description, run.id).await?;
	let agent = AgentConfig::from_snapshot(&description.inspection.binding_snapshot)?;
	scope.worker(true);
	scope.corpus_digest(corpus_digest);
	scope.tool_request(super::tool_request::requested_tools(description)?);
	Ok(agent)
}

/// Recheck the pinned receiving admission for a frozen Card only. A closed
/// Home Task cannot be described again. The caller must still obtain the
/// matching Home receipt before committing the private Card transaction.
pub async fn card_replay_lease<'o, R: PeerAdmissionRepository>(
	outside: &'o mut crate::OutsideTx,
	repository: &R,
	run: &RunMetadata,
) -> Result<crate::Held<'o, R::Scope>> {
	let denied = || Error::ForbiddenBecause(ForbiddenReason::NotGranted);
	let record = repository
		.record(outside, run.id)
		.await?
		.ok_or_else(denied)?;
	let description: Description = serde_json::from_value(record.description.clone())?;
	if run.agent_id != aidash_domain::tool::conductor::ID
		|| record.cancelled
		|| !record.matches_run(run, &description)
		|| record.grant_id != description.grant_id
		|| description.source_node != run.home_node
		|| description.target_node != format!("{}/{}", repository.node_id(), record.node)
	{
		return Err(denied());
	}
	let (mut scope, description) = receiver_lease(
		outside,
		repository,
		&record.node,
		&run.home_node,
		description,
	)
	.await?;
	if let Err(error) = bind_receiver_worker(&mut *scope, run, &description, None).await {
		return finish(scope, Err(error)).await;
	}
	Ok(scope)
}

pub async fn worker_lease<'o, R: PeerAdmissionRepository>(
	outside: &'o mut crate::OutsideTx,
	repository: &R,
	run: &RunMetadata,
) -> Result<Option<(crate::Held<'o, R::Scope>, AgentConfig)>> {
	let Some(grant) = run_grant(outside, repository, run).await? else {
		return Ok(None);
	};
	let stored = repository
		.record(outside, run.id)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	// Given back and held again: the borrow checker would otherwise count the
	// lease as alive in the arm that failed to take it.
	let (scope, description, corpus_digest) =
		match described_lease(outside, repository, &stored.node, &run.home_node, grant).await {
			Ok((scope, description, digest)) => (scope.into_unheld(), description, digest),
			Err(
				error @ (Error::NodeUnreachable { .. }
				| Error::ProjectionRetired(_)
				| Error::ExposureRetired(_)),
			) => {
				return Err(error);
			}
			Err(error) => {
				let description: Description =
					serde_json::from_value(repository.description(outside, run.id).await?)?;
				return Err(worker_lease_error(&description, error));
			}
		};
	let mut scope = outside.holding(scope);
	let result = async {
		// The Home's Request may have changed since the admission saved one; the checks that
		// hold no Home connection read it there. Saved before this transaction shares the
		// admission row, as the save cannot wait for a share (see `save_tool_request`).
		if stored.with_tool_request(&description)?.is_some() {
			scope.save_tool_request(run.id, &description).await?;
		}
		bind_receiver_worker(&mut *scope, run, &description, corpus_digest).await
	}
	.await;
	match result {
		Ok(agent) => Ok(Some((scope, agent))),
		Err(error) => finish(scope, Err(error)).await,
	}
}
pub async fn leaf_lease<'o, R: PeerAdmissionRepository>(
	outside: &'o mut crate::OutsideTx,
	repository: &R,
	receiver: &NodeName,
	source: &str,
	grant: Uuid,
	id: Uuid,
) -> Result<(crate::Held<'o, R::Scope>, Description)> {
	let record = repository
		.leaf_record(outside, source, grant, id)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	let description: Description = serde_json::from_value(record.description.clone())?;
	if description.source_node != source
		|| description.target_node != format!("{}/{receiver}", repository.node_id())
		|| description.grant_id != grant
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	};
	// The scope keeps its transaction until it ends, so the Run is read before it.
	let run = repository.run(outside, id).await;
	// A Home callback uses the saved description and never recursively calls Home.
	let (mut scope, description) =
		receiver_lease(outside, repository, receiver, source, description).await?;
	let result = async {
		if !record.matches(&scope.identity(), scope.subjects(), &description)? {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		};
		let run = run?;
		if run.home_node != source
			|| run.task_id != record.task_id
			|| run.control != RunControl::Active
			|| run.agent_id != description.inspection.agent.id
			|| run.agent_version != description.inspection.agent.version
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		};
		scope.require_active(&description, id).await?;
		scope.worker(false);
		Ok(())
	}
	.await;
	match result {
		Ok(()) => Ok((scope, description)),
		Err(error) => finish(scope, Err(error)).await,
	}
}
fn run_activation(grant: Uuid, id: Uuid, run: RunInspection, wait: PeerWait) -> Activation {
	Activation {
		wait_resolver: wait.wait_resolver,
		intervention: wait.intervention,
		grant_id: grant,
		admission_id: id,
		run_id: id,
		phase: run.phase().into(),
		control: run.control.into(),
		semantic_reason: run.recovery.as_ref().and_then(|r| r.semantic_reason),
		context_reason: run.recovery.as_ref().and_then(|r| r.context_reason),
		summary_exhaustion: summary_exhaustion(run.control, run.phase(), run.recovery.as_ref()),
		declinable_call: run.declinable_call.clone(),
		causes: run.causes.redact(REMOTE_WAIT_SENTENCE),
	}
}
pub async fn activate<R: PeerAdmissionRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	receiver: &NodeName,
	source: &str,
	id: Uuid,
	grant: Uuid,
) -> Result<Activation> {
	let bound: Uuid = serde_json::from_value(
		repository
			.request(
				outside,
				receiver,
				source,
				"/scoped/execution/grants/activation",
				&json!({"grant_id":grant}),
			)
			.await?,
	)?;
	if bound != id {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	};
	let (mut scope, description) = lease(outside, repository, receiver, source, grant).await?;
	let result = async {
		// Take the admission/activation advisory lock before reading the admission row
		// so activate() follows admit()'s AdvisoryPeerAdmission -> AuthorizationRemoteAdmissions order.
		scope.lock_activation(source, &description).await?;
		let record = scope
			.activation_record(id)
			.await?
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
		if !record.matches(&scope.identity(), scope.subjects(), &description)? {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		};
		// The Run ranks before the generation request that is bound to it.
		scope.insert_run(source, id, &description).await?;
		scope.bind_foreign(&description, id, true).await?;
		let run = scope
			.activation_run(id)
			.await?
			.ok_or_else(|| Error::Conflict("source task already has another execution".into()))?;
		if run.task_id != description.task.id
			|| run.thread_id != description.task.thread_id
			|| run.home_node != source
			|| run.agent_id != description.inspection.agent.id
			|| run.agent_version != description.inspection.agent.version
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		};
		let run = RunInspection::from(run);
		let wait = scope.activation_wait(&run).await?;
		Ok(run_activation(grant, id, run, wait))
	}
	.await;
	let result = finish(scope, result).await?;
	repository.notify();
	Ok(result)
}
pub async fn status<R: PeerAdmissionRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	source: &str,
	grant: Uuid,
) -> Result<Option<Activation>> {
	let Some(record) = repository.status_record(outside, source, grant).await? else {
		return Ok(None);
	};
	if let Some((run, wait)) = repository.status_run(outside, record.id, source).await? {
		return Ok(Some(run_activation(grant, record.id, run, wait)));
	}
	Ok(Some(Activation {
		grant_id: grant,
		admission_id: record.id,
		run_id: record.id,
		phase: RemoteExecutionPhase::Admitted,
		control: if record.cancelled {
			RemoteExecutionControlState::Cancelled
		} else {
			RemoteExecutionControlState::Inactive
		},
		wait_resolver: None,
		intervention: None,
		semantic_reason: None,
		context_reason: None,
		summary_exhaustion: None,
		declinable_call: None,
		causes: Default::default(),
	}))
}
#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins the admitted request and its target.
pub async fn control<R: PeerAdmissionRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	admitted: &crate::federation::inbound::Admitted,
	request: &crate::federation::inbound::RequestDigest<'_>,
	id: Uuid,
	grant: Uuid,
	action: RemoteExecutionControl,
	tool_ask: Option<&ToolAskTarget>,
) -> Result<Activation> {
	if tool_ask.is_some() && !matches!(action, RemoteExecutionControl::Resume) {
		return Err(Error::Invalid(
			"a tool ask answer must resume the Run".into(),
		));
	}
	if matches!(action, RemoteExecutionControl::Cancel) {
		return repository
			.cancel_admission(outside, admitted, request, id, grant)
			.await;
	}
	let tenant = admitted.tenant.as_str();
	let receiver = &admitted.receiver.node;
	let source = admitted.sender.to_string();
	let source = source.as_str();
	let record = repository
		.record(outside, id)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	if record.tenant != tenant
		|| record.node != *receiver
		|| record.source_node != source
		|| record.grant_id != grant
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::CrossNodeGrantRevoked,
		));
	}
	let run = repository.inspect_run(outside, id).await?;
	if run.home_node != source
		|| run_grant(outside, repository, &run.metadata).await? != Some(grant)
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::CrossNodeGrantRevoked,
		));
	};
	if matches!(
		action,
		RemoteExecutionControl::Resume
			| RemoteExecutionControl::ResumeSettlement { .. }
			| RemoteExecutionControl::Recompact { .. }
	) {
		let (scope, _) = worker_lease(outside, repository, &run.metadata)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::CrossNodeGrantRevoked,
			))?;
		if matches!(action, RemoteExecutionControl::Recompact { .. })
			&& scope
				.bundle()
				.subjects
				.get(&scope.identity().subject)
				.is_none_or(|s| s.kind != SubjectKind::User)
		{
			return finish(
				scope,
				Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::PolicyDenied,
				)),
			)
			.await;
		}
		finish(scope, Ok(())).await?
	};
	let (run, wait) = repository.control(outside, id, &action, tool_ask).await?;
	repository.notify();
	Ok(run_activation(grant, id, run, wait))
}
/// The Home declines the call a Run is paused on. The receiver checks the record, the grant and
/// the lease as for resuming; whether the call can be declined is the store's to say (#763).
#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins the admitted request and its target.
pub async fn decline_call<R: PeerAdmissionRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	admitted: &crate::federation::inbound::Admitted,
	id: Uuid,
	grant: Uuid,
	call: &str,
	rest_of_run: bool,
	tool_ask_key: Option<&str>,
) -> Result<aidash_domain::federation::execution::admission::Declined> {
	if call.is_empty() || call.len() > 256 {
		return Err(Error::Invalid("call key is empty or too long".into()));
	}
	let tenant = admitted.tenant.as_str();
	let receiver = &admitted.receiver.node;
	let source = admitted.sender.to_string();
	let source = source.as_str();
	let record = repository
		.record(outside, id)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	if record.tenant != tenant
		|| record.node != *receiver
		|| record.source_node != source
		|| record.grant_id != grant
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let run = repository.inspect_run(outside, id).await?;
	if run.home_node != source
		|| run_grant(outside, repository, &run.metadata).await? != Some(grant)
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	};
	let (scope, _) = worker_lease(outside, repository, &run.metadata)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	finish(scope, Ok(())).await?;
	let (mut run, wait, declined) = repository
		.decline_call(outside, id, call, rest_of_run, tool_ask_key)
		.await?;
	run.declinable_call = None;
	repository.notify();
	Ok(aidash_domain::federation::execution::admission::Declined {
		activation: run_activation(grant, id, run, wait),
		tool: declined.tool,
		kind: declined.kind,
	})
}
pub async fn message<R: PeerAdmissionRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	source: &str,
	id: Uuid,
	grant: Uuid,
	input: Message,
) -> Result<MessageReceipt> {
	let run = repository.run(outside, id).await?;
	if run.home_node != source
		|| run_grant(outside, repository, &run.metadata()).await? != Some(grant)
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	};
	let (mut scope, _) = worker_lease(outside, repository, &run.metadata())
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	let preflight = async {
		let scope = &mut *scope;
		scope
			.require(
				&scope.resource("run", &id.to_string(), json!({})),
				"run.message",
			)
			.await?;
		scope
			.require(
				&scope.resource(
					"thread",
					&format!("{source}/threads/{}", run.thread_id),
					json!({}),
				),
				"message.create",
			)
			.await?;
		Ok(())
	}
	.await;
	finish(scope, preflight).await?;
	let home = repository.messages(&run);
	let key = format!("human:{id}:{}", input.id);
	let limit = repository.message_limit(outside, &run).await?;
	if !home.reserve(outside, &key, &input.content).await? {
		return Err(Error::ForbiddenBecause(
			ForbiddenReason::CrossNodeGrantRevoked,
		));
	};
	// Reservation grants no permission to enqueue; reacquire current receiver authority.
	let (scope, _) = worker_lease(outside, repository, &run.metadata())
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	let sender = scope.identity().subject;
	if let Err(error) = scope
		.into_unheld()
		.accept_message(id, &sender, &input.content, &key, limit)
		.await && !repository
		.message_recorded(outside, id, &key, &input.content)
		.await
	{
		let _ = home.release(outside, &key).await;
		return Err(error);
	};
	home.commit(outside, &key, &input.content).await?;
	repository.deliver(outside, &run).await?;
	repository.notify();
	Ok(MessageReceipt {
		id: input.id,
		run_id: id,
		accepted: true,
	})
}
