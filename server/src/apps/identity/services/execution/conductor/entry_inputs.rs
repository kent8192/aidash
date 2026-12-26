//! Confirmed plan inputs at the Entry Points of a Subnode (ADR 0260). One
//! check decides whether an Entry Point may read them, both when a Topology
//! is applied and when a Work Queue delivers an item.
use super::*;
use crate::apps::execution::models::RunInput;
use aidash_domain::{
	Message,
	coordination::team::TeamToolRefusal,
	topology::{
		EntryPoint,
		journal::{ConfirmedPlanInput, State},
	},
};
use std::fmt;

/// The confirmed inputs one `topology_apply` writes into its revision.
pub(super) enum PlanInputsSpec {
	/// The caller is not a Task Plan: keep what the Subnode already has.
	Preserve,
	/// The results a Task Plan entry depends on. The Journal refuses a value
	/// that differs from a started Subnode's.
	Set(Vec<ConfirmedPlanInput>),
}

impl PlanInputsSpec {
	pub(super) fn resolve(self, prior: &State) -> Vec<ConfirmedPlanInput> {
		match self {
			Self::Preserve => prior.confirmed_inputs().to_vec(),
			Self::Set(inputs) => ConfirmedPlanInput::distinct(inputs),
		}
	}
}

/// The Entry Point and the input its current authority refuses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct EntryAuthRefusal {
	pub entry: String,
	pub input: ConfirmedPlanInput,
}

impl fmt::Display for EntryAuthRefusal {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			f,
			"Entry Point {} cannot read confirmed result {}.",
			self.entry, self.input.message_id
		)
	}
}

#[derive(Debug)]
pub(super) enum EntryAuthOutcome {
	Allowed,
	/// The authority was read and refuses an input.
	Revoked(EntryAuthRefusal),
	/// Nothing was decided: a Node did not answer, or the check itself failed.
	/// Asking again can succeed, so this is never a revocation.
	Unconfirmed(Error),
}

impl EntryAuthOutcome {
	/// For a caller that can only go on or roll back.
	pub(super) fn require(self) -> Result<()> {
		match self {
			Self::Allowed => Ok(()),
			Self::Revoked(refusal) => Err(Error::ToolRefused(
				TeamToolRefusal::ResultUnreadable {
					message: refusal.input.message_id,
					words: refusal.entry,
				}
				.refused(),
			)),
			Self::Unconfirmed(error) => Err(error),
		}
	}
}

impl From<Result<Option<EntryAuthRefusal>>> for EntryAuthOutcome {
	fn from(decided: Result<Option<EntryAuthRefusal>>) -> Self {
		match decided {
			Ok(None) => Self::Allowed,
			Ok(Some(refusal)) => Self::Revoked(refusal),
			Err(error) => Self::Unconfirmed(error),
		}
	}
}

/// The confirmed inputs in declared order. A Message that is gone, or is no
/// longer in the Thread the plan confirmed it in, has no record here.
pub(super) struct PlanInputs(Vec<(ConfirmedPlanInput, Option<Message>)>);

impl PlanInputs {
	pub(super) async fn load(access: &mut Access, inputs: &[ConfirmedPlanInput]) -> Result<Self> {
		if inputs.is_empty() {
			return Ok(Self(Vec::new()));
		}
		// orm-query-exception: the rows decode into the contract's `Message`
		let rows: Vec<Message> = crate::database::query_as(
			&Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(Alias::new("messages"))
				.and_where(Expr::col("tenant").eq(Expr::value(&access.identity.tenant)))
				.and_where(
					Expr::col("id").is_in(inputs.iter().map(|input| Expr::value(input.message_id))),
				)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **access.tx)
		.await?;
		let mut found: BTreeMap<Uuid, Message> = rows
			.into_iter()
			.map(|message| (message.id, message))
			.collect();
		Ok(Self(
			inputs
				.iter()
				.map(|input| {
					let message = found
						.remove(&input.message_id)
						.filter(|message| message.thread_id == input.thread_id);
					(*input, message)
				})
				.collect(),
		))
	}

	fn is_empty(&self) -> bool {
		self.0.is_empty()
	}
}

/// Ask whether the subjects of `chain` may read every input now.
async fn check(
	access: &mut Access,
	entry: &str,
	chain: Vec<String>,
	context: Value,
	inputs: &PlanInputs,
) -> EntryAuthOutcome {
	first_refused(access, chain, context, inputs)
		.await
		.map(|refused| {
			refused.map(|input| EntryAuthRefusal {
				entry: entry.to_owned(),
				input,
			})
		})
		.into()
}

async fn first_refused(
	access: &mut Access,
	chain: Vec<String>,
	context: Value,
	inputs: &PlanInputs,
) -> Result<Option<ConfirmedPlanInput>> {
	let identity = access.identity.clone();
	let mut reader = match access.publisher_view(identity, chain).await {
		Ok(reader) => reader,
		// A disabled or removed subject reads nothing.
		Err(error) if error.is_forbidden() => {
			return Ok(inputs.0.first().map(|(input, _)| *input));
		}
		Err(error) => return Err(error),
	};
	reader.context = context;
	for (input, message) in &inputs.0 {
		let readable = match message {
			Some(message) => readable(&mut reader, message).await?,
			None => false,
		};
		if !readable {
			return Ok(Some(*input));
		}
	}
	Ok(None)
}

async fn readable(reader: &mut Access, message: &Message) -> Result<bool> {
	let mark = reader.call_mark();
	let proof_threads = teams::delivery_proof_threads(reader, message.thread_id).await?;
	reader.context["subnode_read_threads"] = json!(proof_threads);
	let allowed = async {
		let source = reader.thread(message.thread_id).await?;
		Ok(reader.decide(&source, "thread.read").await? && reader.message_visible(message).await?)
	}
	.await;
	match allowed {
		Ok(true) => Ok(true),
		Ok(false) | Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => {
			let refused = Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible);
			match reader.named_since(mark, refused) {
				unanswered @ Error::NodeUnreachable { .. } => Err(unanswered),
				_ => Ok(false),
			}
		}
		Err(other) => Err(other),
	}
}

/// Check the inputs under the admitted chain of an Entry Point's Run, then
/// admit each of them once. A repeated call admits nothing new.
pub(super) async fn admit_to_run(
	access: &mut Access,
	f: &Federation,
	entry: &str,
	task: Uuid,
	run: Uuid,
	inputs: &PlanInputs,
) -> Result<EntryAuthOutcome> {
	if inputs.is_empty() {
		return Ok(EntryAuthOutcome::Allowed);
	}
	let receiver = goals::task(&mut **access.tx, task, false).await?;
	let chain = recipient_subjects(access, run).await?;
	let context = json!({"thread_id":receiver.thread_id,"task_id":receiver.id});
	let outcome = check(access, entry, chain, context, inputs).await;
	if matches!(outcome, EntryAuthOutcome::Allowed) {
		for message in inputs.0.iter().filter_map(|(_, message)| message.as_ref()) {
			teams::admit_notice(
				access,
				f,
				run,
				message,
				&RunInput::plan_input_key(message.id),
			)
			.await?;
		}
	}
	Ok(outcome)
}

/// Check a Work Queue member before any item has started a Run for it, under
/// the chain that Run will have.
async fn check_queued(
	access: &mut Access,
	f: &Federation,
	state: &Saved,
	entry: &str,
	inputs: &PlanInputs,
) -> Result<EntryAuthOutcome> {
	let stream = state
		.stream
		.as_ref()
		.ok_or_else(|| Error::Internal("An applied Topology has no Journal stream".into()))?;
	let agent = work_queues::resolve_participant_ref(&state.document, entry)?;
	let mut chain = access.subjects.clone();
	// An external Agent reads as its requester: its admission adds no subject.
	let external = state
		.document
		.participants
		.iter()
		.any(|p| p.id() == entry && matches!(p, Participant::ExternalAgent { .. }));
	if !external {
		let node = aidash_domain::nodes::NodeName::parse(&stream.node)
			.map_err(|_| Error::Internal("A Journal stream names no Node".into()))?;
		let node = f.config.deployment.node(node);
		let subject = aidash_domain::qualified_agent(&node, &agent.id, &agent.version);
		if chain.last() != Some(&subject) {
			chain.push(subject);
		}
	}
	let context = json!({"thread_id":stream.subnode});
	Ok(check(access, entry, chain, context, inputs).await)
}

/// The Runs of items that already work as `entry`, which receive the inputs
/// now instead of at their next delivery.
fn live_item_runs(runtime: &teams::Runtime, entry: &str) -> Vec<(Uuid, Uuid)> {
	runtime
		.queues
		.values()
		.flat_map(|queue| queue.executions.values())
		.filter(|exec| {
			!exec.phase.is_terminal()
				&& exec
					.pinned_document()
					.is_some_and(|doc| doc.is_entry_point(entry))
		})
		.filter_map(|exec| exec.participants.get(entry))
		.filter(|participant| !participant.status.is_terminal())
		.filter_map(|participant| Some((participant.task, participant.run?)))
		.collect()
}

/// Check every Entry Point of the applied Topology, and admit the inputs to
/// the Runs that exist. Work Queue items receive them at their delivery.
pub(super) async fn require_entry_inputs(
	access: &mut Access,
	f: &Federation,
	state: &Saved,
) -> Result<()> {
	let inputs = PlanInputs::load(access, state.state.confirmed_inputs()).await?;
	if inputs.is_empty() {
		return Ok(());
	}
	for entry in state.document.classified_entry_points() {
		match entry {
			// The Node grant pins and rechecks its own copy of the input references.
			EntryPoint::Node { .. } => {}
			EntryPoint::Queued { id, .. } => {
				check_queued(access, f, state, id, &inputs)
					.await?
					.require()?;
				for (task, run) in live_item_runs(&state.runtime, id) {
					let task_row = goals::task(&mut **access.tx, task, false).await?;
					let run_row = RunInput::queue_receiver(&mut **access.tx, run).await?;
					if task_row.status.is_terminal()
						|| crate::apps::execution::services::input_ledger::closing(&run_row)
					{
						continue;
					}
					admit_to_run(access, f, id, task, run, &inputs)
						.await?
						.require()?;
				}
			}
			EntryPoint::Persistent { id } => {
				let unbound =
					|| Error::Internal(format!("Entry Point {id} has no Run to read its inputs"));
				let member = state.runtime.members.get(id).ok_or_else(unbound)?;
				let run = member.run.ok_or_else(unbound)?;
				admit_to_run(access, f, id, member.task, run, &inputs)
					.await?
					.require()?;
			}
		}
	}
	Ok(())
}
