//! Authenticated allowance RPCs and durable provider admission share the same use cases.
use crate::{
	Error, Result,
	generation::{dispatch, settlement},
	ports::generation::{
		dispatch::{GenerationDispatchRepository, GenerationDispatchSettlement},
		protocol::{
			GenerationProtocolAuthority, GenerationProtocolLease, GenerationProtocolRepository,
		},
		settlement::GenerationSettlementRepository,
	},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	Run,
	federation::execution::Description,
	generation::{
		dispatch::{FinalizeInput, Input, StepBoundary},
		remote::{Finalization, Purpose, Reserved, Usage, verify_receipts},
	},
	semantic::{
		Failure,
		remote::{
			Binding, Operation,
			reuse::{CitedOperation, Refusal},
		},
	},
};
use serde_json::json;
use uuid::Uuid;

fn exact_provider(description: &Description, usage: &Usage) -> Result<()> {
	match usage.purpose {
		Purpose::Memory => {
			let native = description
				.semantic
				.native()
				.ok_or(Error::RemoteSemantic(Failure::Configuration))?;
			let home = aidash_domain::nodes::deployment_of(&description.source_node);
			if usage.dispatcher_node != home
				|| usage.provider.node_id != home
				|| !native
					.banks
					.iter()
					.any(|bank| bank.roles.contains(&usage.provider))
			{
				return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
			}
		}
		Purpose::Embedding => {
			let Binding::RequiredHome { embedding, .. } = &description.semantic else {
				return Err(Error::RemoteSemantic(Failure::Configuration));
			};
			if **embedding != usage.provider
				|| usage.dispatcher_node
					!= aidash_domain::nodes::deployment_of(&description.source_node)
			{
				return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
			}
		}
		Purpose::Inference | Purpose::Summary => {
			let agent: aidash_domain::registry::AgentConfig =
				serde_json::from_value(description.inspection.agent.config.clone())?;
			let model = agent
				.model
				.as_ref()
				.or_else(|| {
					description
						.inspection
						.binding_snapshot
						.task_model
						.as_ref()
						.map(|selection| &selection.model)
				})
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::WrongScope))?;
			let definition = description
				.inspection
				.definitions
				.iter()
				.find(|d| d.kind == "model" && d.entry == *model)
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::WrongScope))?;
			if usage.provider.node_id
				!= aidash_domain::nodes::deployment_of(&description.target_node)
				|| usage.provider.entry != *model
				|| usage.provider.digest != definition.digest
				|| usage.provider.configuration_digest
					!= aidash_domain::registry::rules::digest(&definition.metadata.config)
			{
				return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
			}
		}
	}
	Ok(())
}

fn refused(refusal: Refusal) -> Error {
	match refusal {
		Refusal::Foreign => Error::ForbiddenBecause(ForbiddenReason::NotVisible),
		Refusal::Stale => Error::RemoteSemantic(Failure::Stale),
	}
}

/// A cited operation from this node's journal, read under the held lease (a
/// second pool connection could deadlock against concurrent leases); an
/// unknown one is foreign.
async fn cited(lease: &mut dyn GenerationProtocolLease, id: Uuid) -> Result<CitedOperation> {
	lease
		.semantic_operation(id)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
}

/// The Home accepts a remote Ordered reuse step's citation only if every
/// condition holds; each failure is fail-closed (ADR 0020):
/// - the cited operation belongs to the same Run and grant, is READY, and its
///   step is not after the step being admitted (`Forbidden`);
/// - the grant is still live (`Forbidden`) and no source it consumed changed
///   or was revoked (`Invalidated`, the existing follow-up Task path);
/// - the Thread corpus digest equals the one recorded before the cited
///   retrieval (`Stale`: the Run retrieves again).
///
/// The Home sees only the step the executing peer claims; that peer's own
/// `verify` pins it to the Run's actual step before the Home admits usage.
async fn accept_reuse(
	lease: &mut dyn GenerationProtocolLease,
	usage: &Usage,
	boundary: StepBoundary,
	operation: Uuid,
) -> Result<()> {
	let operation = cited(lease, operation).await?;
	operation
		.authorizes(usage.admission_id, usage.grant_id, boundary.step)
		.map_err(refused)?;
	// Checked before the digest: editing a consumed source also changes the
	// corpus, and that edit must reach the follow-up Task path, not a retry.
	lease.semantic_sources_current(usage.grant_id).await?;
	let current = lease.corpus_digest().await?;
	operation.current(&current).map_err(refused)
}

/// The adapter authenticates the peer before passing its node identity here.
pub async fn reserve(
	outside: &mut crate::OutsideTx,
	authority: &dyn GenerationProtocolAuthority,
	source: &str,
	input: Input,
) -> Result<Vec<Reserved>> {
	input.usage.validate()?;
	if aidash_domain::nodes::deployment_of(source) != input.usage.dispatcher_node {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	if matches!(input.usage.purpose, Purpose::Embedding | Purpose::Memory) {
		return reserve_semantic(outside, authority, source, &input).await;
	}
	// The grant decides whether the peer is asked at all. Asking crosses the
	// network, so this transaction ends first.
	let mut lease = authority
		.grant(outside, source, input.usage.grant_id)
		.await?;
	let admitted = admitted_step(lease.as_mut(), &input).await;
	lease.finish_verification(admitted.map(|()| true)).await?;
	let verified = authority.verify_peer(outside, source, &input).await;
	// The grant may have changed meanwhile: check all of it again with the charge.
	let mut lease = authority
		.grant(outside, source, input.usage.grant_id)
		.await?;
	let result = async {
		admitted_step(lease.as_mut(), &input).await?;
		if !verified? {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		lease.reserve(&input.usage).await
	}
	.await;
	lease.finish_reservations(result).await
}

/// The Home admits this step of the peer under the grant the lease holds.
async fn admitted_step(lease: &mut dyn GenerationProtocolLease, input: &Input) -> Result<()> {
	exact_provider(lease.description(), &input.usage)?;
	if lease.binding_admission(input.usage.grant_id).await? != Some(input.usage.admission_id) {
		return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
	}
	let boundary: StepBoundary = serde_json::from_value(input.boundary.clone())
		.map_err(|_| Error::ForbiddenBecause(ForbiddenReason::NotGranted))?;
	if let Some(operation) = boundary.reuses {
		accept_reuse(lease, &input.usage, boundary, operation).await?;
	}
	Ok(())
}

/// The semantic operation `source` asks an allowance for.
fn semantic_operation(input: &Input, source: &str) -> Result<Operation> {
	let operation: Operation = serde_json::from_value(input.boundary.clone())?;
	operation.validate()?;
	if operation.id != input.usage.operation_id
		|| operation.digest()? != input.usage.input_digest
		|| operation.grant_id != input.usage.grant_id
		|| operation.admission_id != input.usage.admission_id
		|| operation.home_node != source
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	Ok(operation)
}

async fn reserve_semantic(
	outside: &mut crate::OutsideTx,
	authority: &dyn GenerationProtocolAuthority,
	source: &str,
	input: &Input,
) -> Result<Vec<Reserved>> {
	// Read before the lease, which keeps its transaction until it ends. Only the
	// lease decides, so that a refusal stays in its audit.
	let asked = match semantic_operation(input, source) {
		Ok(operation) => authority
			.operation_evidence(outside, &operation)
			.await
			.map(|evidence| (operation, evidence)),
		Err(error) => Err(error),
	};
	let mut lease = authority
		.leaf(
			outside,
			source,
			input.usage.grant_id,
			input.usage.admission_id,
		)
		.await?;
	let result = async {
		exact_provider(lease.description(), &input.usage)?;
		let (operation, evidence) = asked?;
		evidence.supports(&lease.description().semantic, &operation)?;
		lease.reserve(&input.usage).await
	}
	.await;
	lease.finish_reservations(result).await
}

/// What this Node's journal says about a step it dispatches.
struct Dispatched {
	record: aidash_domain::generation::dispatch::Record,
	run: Run,
	boundary: StepBoundary,
	/// The step has a READY retrieval of its own.
	retrieved: bool,
}

async fn dispatched(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationProtocolRepository,
	dispatch_repository: &dyn GenerationDispatchRepository,
	input: &Input,
) -> Result<Dispatched> {
	let record = dispatch::bound(outside, dispatch_repository, input).await?;
	let run = repository.run(outside, input.usage.admission_id).await?;
	let boundary: StepBoundary = serde_json::from_value(input.boundary.clone())
		.map_err(|_| Error::ForbiddenBecause(ForbiddenReason::NotGranted))?;
	let retrieved = boundary.reuses.is_none()
		&& repository
			.semantic_ready(outside, run.id, input.usage.grant_id, run.step)
			.await?;
	Ok(Dispatched {
		record,
		run,
		boundary,
		retrieved,
	})
}

pub async fn verify(
	outside: &mut crate::OutsideTx,
	authority: &dyn GenerationProtocolAuthority,
	repository: &dyn GenerationProtocolRepository,
	dispatch_repository: &dyn GenerationDispatchRepository,
	source: &str,
	input: Input,
) -> Result<bool> {
	if input.usage.dispatcher_node != authority.node_id()
		|| matches!(input.usage.purpose, Purpose::Embedding | Purpose::Memory)
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	// Read before the lease, which keeps its transaction until it ends. Only the
	// lease decides, so that a refusal stays in its audit.
	let journaled = dispatched(outside, repository, dispatch_repository, &input).await;
	let mut lease = authority
		.leaf(
			outside,
			source,
			input.usage.grant_id,
			input.usage.admission_id,
		)
		.await?;
	let result = async {
		exact_provider(lease.description(), &input.usage)?;
		let Dispatched {
			record,
			run,
			boundary,
			retrieved,
		} = journaled?;
		if record.peer_node != source || record.state != "PREPARING" || boundary.step != run.step {
			return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
		}
		if lease.description().semantic.disabled() {
			return Ok(true);
		}
		match boundary.reuses {
			// A retrieval-reuse step: the record bound above shows that this node
			// cited the operation itself; its journal must hold it READY for this
			// Run and grant at or before the Run's actual step.
			Some(operation) => cited(lease.as_mut(), operation)
				.await?
				.authorizes(run.id, input.usage.grant_id, run.step)
				.map_err(refused)?,
			None if retrieved => {}
			None => return Err(Error::RemoteSemantic(Failure::Pending)),
		}
		Ok(true)
	}
	.await;
	lease.finish_verification(result).await
}

pub async fn finalize(
	repository: &dyn GenerationSettlementRepository,
	source: &str,
	input: FinalizeInput,
) -> Result<bool> {
	if input.usage.dispatcher_node != aidash_domain::nodes::deployment_of(source) {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	settlement::finalize(repository, &input.usage, &input.result).await?;
	Ok(true)
}

pub struct Admission<'a> {
	pub run: &'a Run,
	pub attempt: Uuid,
	pub purpose: Purpose,
	pub input_digest: String,
}

/// The caller suspends its worker lease before any Home RPC. Local reservation
/// reacquires fresh authority after verifying the Home's exact lineage receipts.
pub async fn admit(
	outside: &mut crate::OutsideTx,
	authority: &dyn GenerationProtocolAuthority,
	repository: &dyn GenerationProtocolRepository,
	dispatch_repository: &dyn GenerationDispatchRepository,
	delivery: &dyn GenerationDispatchSettlement,
	request: Admission<'_>,
) -> Result<Input> {
	let run = request.run;
	let description = repository
		.description(outside, run.id, &run.home_node)
		.await?;
	let provider = match request.purpose {
		Purpose::Inference | Purpose::Summary => {
			let agent: aidash_domain::registry::AgentConfig =
				serde_json::from_value(description.inspection.agent.config.clone())?;
			let model = agent
				.model
				.as_ref()
				.or_else(|| {
					description
						.inspection
						.binding_snapshot
						.task_model
						.as_ref()
						.map(|selection| &selection.model)
				})
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::WrongScope))?;
			let definition = description
				.inspection
				.definitions
				.iter()
				.find(|definition| definition.kind == "model" && definition.entry == *model)
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::WrongScope))?;
			aidash_domain::semantic::remote::Provider {
				node_id: authority.node_id().into(),
				entry: model.clone(),
				digest: definition.digest.clone(),
				configuration_digest: aidash_domain::registry::rules::digest(
					&definition.metadata.config,
				),
			}
		}
		Purpose::Embedding | Purpose::Memory => {
			return Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed));
		}
	};
	// A step without a READY retrieval of its own reuses an earlier one
	// (ADR 0020) and cites the operation whose receipt it carries.
	let reuses = if description.semantic.disabled()
		|| repository
			.semantic_ready(outside, run.id, description.grant_id, run.step)
			.await?
	{
		None
	} else {
		repository
			.run(outside, run.id)
			.await?
			.context
			.source_observation
			.as_ref()
			.and_then(|observation| observation.semantic_operation())
	};
	let input = Input {
		usage: Usage {
			operation_id: request.attempt,
			attempt_id: request.attempt,
			dispatcher_node: authority.node_id().into(),
			grant_id: description.grant_id,
			admission_id: run.id,
			purpose: request.purpose,
			provider,
			input_digest: request.input_digest,
		},
		boundary: json!(StepBoundary {
			step: run.step,
			reuses,
		}),
	};
	dispatch::prepare(dispatch_repository, &input, &run.home_node).await?;
	let result: Result<()> = async {
		let mut receipts = authority
			.reserve_peer(outside, &run.home_node, &input)
			.await?;
		if let Binding::RequiredHome { home_lineage, .. } = &description.semantic {
			verify_receipts(home_lineage, &receipts, &input.usage)?;
		}
		let mut lease = authority
			.worker(outside, run)
			.await?
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged))?;
		let local = lease.reserve(&input.usage).await;
		receipts.extend(lease.finish_reservations(local).await?);
		dispatch::admitted(outside, dispatch_repository, &input, &receipts).await
	}
	.await;
	if let Err(error) = result {
		let _ = dispatch::finish(
			outside,
			dispatch_repository,
			delivery,
			&input,
			Finalization::Aborted {},
		)
		.await;
		return Err(error);
	}
	Ok(input)
}

#[cfg(test)]
mod tests;
