//! The boundary between what a call ended with and what the Run stores and the model reads
//! (#2199). The journal row, the Tool event, the Home's report and the model's message hold the
//! same envelope. Inside the step the Run's own readers work on the tool's receipt.

use super::*;
use aidash_domain::agent_result::{
	AgentReply, AgentResult, Explain, Explanation, Means, Quote, QuoteAuthor, Recorded, SameCall,
	Statement, ToolName, add_notice, restate,
};
use aidash_domain::capabilities::faults;
use aidash_domain::tool::BuiltinTool;
use aidash_domain::{ForbiddenReason, TaskModelRefusal};
use aidash_domain::{agent_code, statement};
use std::time::Duration;

/// Where a check of one call ran, which decides whether its refusal can still say nothing ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
	/// Before the tool was invoked: nothing ran.
	BeforeDispatch,
	/// The tool's own invocation, whose error may arrive after part of its work.
	Dispatch,
	/// A check of what the tool already returned.
	AfterEffect,
}

/// `error` as the result of a call checked in `phase`. `may_have_part_run` marks an error the
/// tool may raise after part of its work, which leaves a dispatched call's outcome unknown.
pub(super) fn classified(
	error: &(impl Explain + ?Sized),
	phase: Phase,
	may_have_part_run: bool,
) -> AgentResult {
	match phase {
		Phase::BeforeDispatch => AgentResult::rejected(error),
		Phase::Dispatch if may_have_part_run => AgentResult::uncertain(error),
		Phase::Dispatch => AgentResult::rejected(error),
		Phase::AfterEffect => AgentResult::failed(error, true),
	}
}

/// A typed refusal as the result of a call checked in `phase`. Only a call that ran nothing
/// raises one from dispatch.
pub(super) fn refused(refusal: &aidash_domain::tool::ReceiptRefusal, phase: Phase) -> AgentResult {
	match phase {
		Phase::BeforeDispatch | Phase::Dispatch => refusal.nothing_ran(),
		Phase::AfterEffect => AgentResult::failed(refusal, true),
	}
}

/// What a call ended with, before the Run records it.
#[derive(Debug)]
pub(super) enum Outcome {
	/// What the tool returned.
	Receipt(Value),
	/// A call Aidash refused or could not carry out.
	Refused(AgentResult),
	/// A result read back from the journal.
	Stored(Value),
}

impl Outcome {
	/// The result the journal holds for a completed call.
	pub(super) fn stored(result: Option<Value>) -> Result<Self> {
		result
			.filter(|value| Recorded::read(value).is_some())
			.map(Self::Stored)
			.ok_or_else(|| Error::Conflict("completed invocation has no result".into()))
	}

	/// What the Run's own readers work on: the tool's receipt, or the data of a stored success.
	pub(super) fn data(&self) -> Option<&Value> {
		match self {
			Self::Receipt(receipt) => Some(receipt),
			Self::Refused(_) => None,
			Self::Stored(envelope) => Recorded::read(envelope).and_then(Recorded::data),
		}
	}

	pub(super) fn data_mut(&mut self) -> Option<&mut Value> {
		match self {
			Self::Receipt(receipt) => Some(receipt),
			Self::Refused(_) => None,
			Self::Stored(envelope) => {
				Recorded::read(envelope)?.data()?;
				envelope.get_mut("data")
			}
		}
	}

	/// The envelope this outcome is recorded as, typed by the tool that returned it.
	/// `after_dispatch` says that an earlier attempt reached the tool, so that a refusal
	/// of this one cannot say that nothing ran.
	#[allow(clippy::too_many_arguments)]
	pub(super) fn envelope(
		&self,
		tool: &dyn ExecutionTool,
		replay_safe: bool,
		waiting: bool,
		waited: Duration,
		run: &Run,
		tools: &Tools,
		after_dispatch: bool,
	) -> Result<Value> {
		let result = match self {
			Self::Stored(envelope) => {
				let mut envelope = envelope.clone();
				restate(&mut envelope, waiting, waited);
				return Ok(envelope);
			}
			Self::Refused(result) => result.clone(),
			Self::Receipt(receipt) => {
				let mut receipt = receipt.clone();
				// Both page fitting and recording use this envelope. An older
				// Home can still send guidance for a different set of tools.
				if receipt.get("view").is_some()
					&& builtin_operation(run, tool) == Some(BuiltinTool::ThreadObserve)
				{
					let reader = means(run, tools, BuiltinTool::ThreadRead);
					context::observation::guide_reader(&mut receipt, reader.as_ref());
				}
				tool.agent_result(receipt, replay_safe)
			}
		};
		let result = if after_dispatch {
			result.after_earlier_attempt()
		} else {
			result
		};
		// An explanation that already offers something was made where the tools were known.
		let unoffered = result
			.explanation()
			.filter(|error| error.available().is_empty());
		let mut ways = unoffered.map_or_else(Vec::new, |error| {
			faults::ways(error.code(), builtin_operation(run, tool)).to_vec()
		});
		// The Agent looks an uncertain call up with its reading tool before a person is
		// asked (ADR 0258).
		if unoffered.is_some()
			&& matches!(result, AgentResult::Uncertain { .. })
			&& let Some(reading) = tool.contract().behavior.effect.reading()
			&& !ways.contains(&reading)
		{
			ways.push(reading);
		}
		let result = result.offering(
			ways.into_iter()
				.filter_map(|operation| means(run, tools, operation)),
		);
		sealed(result, waiting, waited)
	}
}

/// Whether a stored result is a Journal Query receipt, whose acknowledgement is still to be sent.
pub(super) fn is_journal_query(stored: &Value) -> bool {
	Recorded::read(stored)
		.and_then(Recorded::data)
		.is_some_and(|data| data["contract"] == "aidash.journal.query/1")
		|| aidash_domain::tool::is_failed_cell(stored)
}

/// The stored and model-facing form of `result`. A tool result is display text: a NUL in
/// provider or shell output must never reach `jsonb` (#1373).
pub(super) fn sealed(result: AgentResult, waiting: bool, waited: Duration) -> Result<Value> {
	let result = if waiting { result.waiting() } else { result };
	Ok(AgentReply::new(result, waited).stored()?)
}

/// How long the call at the cursor has waited.
pub(super) fn waited(run: &Run) -> Duration {
	run.state
		.tool()
		.ok()
		.and_then(|state| state.waiting_since)
		.and_then(|since| (chrono::Utc::now() - since).to_std().ok())
		.unwrap_or_default()
}

/// The state a wait of the call at the cursor resumes with. The first wait of the call starts
/// the time its result reports.
pub(super) fn suspended(run: &mut Run) -> Result<Box<ToolCallState>> {
	let state = run.state.tool_mut()?;
	state.waiting_since.get_or_insert_with(chrono::Utc::now);
	Ok(Box::new(state.clone()))
}

/// What the call's receipt asks the Run to do next. An outside tool's receipt cannot direct it,
/// an answered operation does not wait again, and an error never waits.
pub(super) fn continuation(
	run: &Run,
	contract: &aidash_domain::tool::ToolContract,
	call: &aidash_domain::provider::ToolCall,
	data: Option<&Value>,
	resumed_operation: bool,
) -> Result<ToolContinuation> {
	let Some(data) = data else {
		return Ok(ToolContinuation::Continue);
	};
	// The built-in Goal call uses the same approval gate as an outside tool, then returns its
	// own handoff wait. An External Agent job keeps its framework result like other jobs.
	let goal_wait = run.agent_id == aidash_domain::tool::conductor::ID
		&& call.name == "goal_propose"
		&& contract.behavior.continuation == Continuation::Wait;
	if resumed_operation
		|| (contract.behavior.tenant_tool_call() && !goal_wait && !is_external_job(contract))
	{
		return Ok(ToolContinuation::Continue);
	}
	decode_continuation(contract, data, &call.arguments, wait_receipt(run, contract))
}

pub(super) fn is_external_job(contract: &aidash_domain::tool::ToolContract) -> bool {
	contract
		.authorization
		.requirements
		.contains(&aidash_domain::tool::AuthorizationRequirement::ExternalAgentDirection)
}

/// What the Repeat Pause guard says about one call.
pub(super) struct Observed {
	/// The Run pauses.
	pub(super) observation: Option<aidash_domain::run_state::StepObservation>,
	notice: Option<Statement>,
}

impl Observed {
	/// Say beside the result how close the Run is to pausing. Only [`tool_event`] does, so a
	/// result gets the warning once.
	fn note(&self, envelope: &mut Value) {
		if let Some(notice) = &self.notice {
			add_notice(envelope, notice.clone());
		}
	}
}

/// The wait a result is measured with when its call may wait before it is recorded. No real
/// wait is written with more digits.
pub(super) const LONGEST_WAIT: Duration = Duration::from_secs(u32::MAX as u64);

/// The Tool event of a call whose result is `envelope`, with what the Repeat Pause guard says
/// beside it. A result is recorded as this event and measured as this event.
pub(super) fn tool_event(
	call: &aidash_domain::provider::ToolCall,
	mut envelope: Value,
	observed: &Observed,
	media: Option<Box<aidash_domain::media::MediaReference>>,
) -> ContextEvent {
	observed.note(&mut envelope);
	ContextEvent::Tool {
		call: call.clone(),
		result: envelope,
		media,
	}
}

/// The event a read's `receipt` would be recorded as, to measure whether it fits the request.
/// Nothing is recorded: the Repeat Pause guard is asked about a copy of what it has counted.
pub(super) fn proposed_event(
	run: &Run,
	tools: &Tools,
	tool: &dyn ExecutionTool,
	replay_safe: bool,
	waited: Duration,
	call: &aidash_domain::provider::ToolCall,
	receipt: Value,
) -> Result<ContextEvent> {
	let envelope =
		Outcome::Receipt(receipt).envelope(tool, replay_safe, false, waited, run, tools, false)?;
	let observed = observe_in(&mut run.recovery.clone(), call, &envelope);
	Ok(tool_event(call, envelope, &observed, None))
}

/// Whether the call that ended with `envelope` counts toward a Repeat Pause, as
/// its journal row records.
pub(super) fn counted(envelope: &Value) -> bool {
	Recorded::read(envelope)
		.and_then(Recorded::repeat_code)
		.is_some()
}

/// The Repeat Pause guard (#763): three rejected calls in a row with the same tool, arguments
/// and code pause the Run, and the second one says so.
pub(super) fn observe(
	run: &mut Run,
	call: &aidash_domain::provider::ToolCall,
	envelope: &Value,
) -> Observed {
	observe_in(&mut run.recovery, call, envelope)
}

fn observe_in(
	recovery: &mut aidash_domain::run_state::RecoveryState,
	call: &aidash_domain::provider::ToolCall,
	envelope: &Value,
) -> Observed {
	let mut observed = Observed {
		observation: None,
		notice: None,
	};
	let Some(code) = Recorded::read(envelope).and_then(Recorded::repeat_code) else {
		recovery.repeated_refusal = None;
		return observed;
	};
	match recovery.record_agent_refusal(&call.name, &call.arguments, code) {
		2 => {
			observed.notice = Some(statement!(
				"The same call was rejected twice for the same reason. A third identical rejection will pause this Run."
			));
		}
		3 => {
			observed.observation = Some(
				aidash_domain::run_state::StepObservation::RepeatRefusalLimit {
					tool: call.name.clone(),
					detail: format!(
						"Repeat Pause: {} was rejected three times for the same reason. Review the tool results and resume the Run.",
						call.name
					),
				},
			);
		}
		_ => {}
	}
	observed
}

fn builtin_operation(run: &Run, tool: &dyn ExecutionTool) -> Option<BuiltinTool> {
	named_operation(run, &tool.contract().identity)
		.map(aidash_domain::tool::thread_tools::current)
		.and_then(BuiltinTool::parse)
}

/// The Run's tool for the host operation `operation`, if it has one. A Binding may give it any
/// alias, so it is offered by the name the model knows.
pub(super) fn means(run: &Run, tools: &Tools, operation: BuiltinTool) -> Option<Means> {
	let name = tools.iter().find_map(|(name, tool)| {
		(builtin_operation(run, tool.as_ref()) == Some(operation)).then_some(name)
	})?;
	Means::bound(name, tools)
}

/// A call refused for want of a connection, with the request the caller may offer for it.
/// `connections::refused` decides whether there is one.
pub(super) fn connection_refused(
	cause: &aidash_domain::agent_plugin::ConnectionCause,
	connection_request: Option<Means>,
) -> AgentResult {
	AgentResult::rejected(&cause.explain().offering(connection_request))
}

/// Why the harness itself refused a call or could not carry it out.
pub(super) enum CallError {
	/// The argument text was not a JSON object.
	Unreadable(String),
	/// The Run has no tool of this name.
	ToolUnavailable(String),
	/// The words a tool blocked for remote Runs answers too (ADR 0139, decision 14).
	RemoteToolUnavailable,
	IndependentReading(String),
	LoadedThisResponse(String),
	NotLoaded(String),
	CatchUp(String),
	/// The arguments do not match the schema the model was shown.
	InvalidArguments(String),
	MediaPending,
	PersonNotAsked,
	ApprovalUnavailable,
	HomeApprovalDenied,
	AuthorityUnavailable,
	MediaOutsidePages,
	MediaWithoutFileAccess,
	/// The selected media was left out, as `String` says.
	MediaOmitted(String),
	Refused(String),
	InputUnreadable(String),
	StaleRead(String),
	RecipientLimit(String),
	/// The Task Model the call would start could not be used.
	TaskModel(TaskModelRefusal),
	/// The row a check named is absent. It carries no words, so that it reads exactly like a row
	/// hidden from the caller.
	NotFound,
	/// A check refused for this reason, and no Authority Pause claims the refusal.
	Reasoned(ForbiddenReason),
	/// A check refused without saying which authority did.
	InternalCheck,
}

/// A statement naming the tool, when its name is one a binding can have.
fn naming(name: &str, named: impl FnOnce(ToolName) -> Statement, unnamed: Statement) -> Statement {
	ToolName::parse(name).map_or(unnamed, named)
}

impl Explain for CallError {
	fn explain(&self) -> Explanation {
		use SameCall::{FailsAgain, MaySucceed, Unknown};
		let quoting = |explanation: Explanation, author: QuoteAuthor, words: &str| {
			explanation.quoting(Quote::new(author, words))
		};
		match self {
			Self::Unreadable(words) => quoting(
				Explanation::new(
					agent_code!("input_unreadable"),
					statement!("The call's arguments were not a JSON object."),
					FailsAgain,
				),
				QuoteAuthor::InputDecoder,
				words,
			),
			Self::ToolUnavailable(name) => Explanation::new(
				agent_code!("tool_unavailable"),
				naming(
					name,
					|tool| statement!("This Run has no tool named {tool}.", tool = tool),
					statement!("This Run has no tool of that name."),
				),
				FailsAgain,
			),
			Self::RemoteToolUnavailable => Explanation::new(
				agent_code!("tool_unavailable"),
				statement!(aidash_domain::federation::tool_lists::UNAVAILABLE_TOOL),
				FailsAgain,
			),
			Self::IndependentReading(words) => quoting(
				Explanation::new(
					agent_code!("independent_reading"),
					statement!("Independent first reading does not allow this call."),
					FailsAgain,
				),
				QuoteAuthor::Node,
				words,
			),
			Self::LoadedThisResponse(name) => Explanation::new(
				agent_code!("capability_not_loaded_yet"),
				naming(
					name,
					|tool| {
						statement!(
							"The capability {tool} was loaded in this response; it can be called after the next model request.",
							tool = tool
						)
					},
					statement!(
						"The capability was loaded in this response; it can be called after the next model request."
					),
				),
				MaySucceed,
			),
			Self::NotLoaded(name) => Explanation::new(
				agent_code!("capability_not_loaded"),
				naming(
					name,
					|tool| statement!("The capability {tool} is not loaded.", tool = tool),
					statement!("The capability is not loaded."),
				),
				MaySucceed,
			),
			Self::CatchUp(name) => Explanation::new(
				agent_code!("catch_up_only"),
				naming(
					name,
					|tool| {
						statement!(
							"{tool} cannot be used while the run-message catch-up is summarizing.",
							tool = tool
						)
					},
					statement!(
						"This tool cannot be used while the run-message catch-up is summarizing."
					),
				),
				MaySucceed,
			),
			Self::InvalidArguments(words) => quoting(
				Explanation::new(
					agent_code!("invalid_input"),
					statement!("The arguments do not match the tool's schema."),
					FailsAgain,
				),
				QuoteAuthor::InputDecoder,
				words,
			),
			Self::MediaPending => Explanation::new(
				agent_code!("media_pending"),
				statement!(
					"Selected model media has to be inferred before this tool can be called."
				),
				MaySucceed,
			),
			Self::PersonNotAsked => Explanation::new(
				agent_code!("person_not_asked"),
				statement!("The person asked not to be asked."),
				FailsAgain,
			),
			Self::ApprovalUnavailable => Explanation::new(
				agent_code!("approval_unavailable"),
				statement!("Tool call approval is unavailable without scoped authority."),
				FailsAgain,
			),
			Self::HomeApprovalDenied => Explanation::new(
				agent_code!("approval_denied"),
				statement!("Tool call approval was denied or expired."),
				Unknown,
			),
			Self::AuthorityUnavailable => Explanation::new(
				agent_code!("authority_unavailable"),
				statement!("MCP inputs require local authority."),
				FailsAgain,
			),
			Self::MediaOutsidePages => Explanation::new(
				agent_code!("media_not_delivered"),
				statement!("The selected media is outside the assigned independent reading pages."),
				Unknown,
			),
			Self::MediaWithoutFileAccess => Explanation::new(
				agent_code!("media_not_delivered"),
				statement!("Model media input requires scoped file access."),
				Unknown,
			),
			Self::MediaOmitted(words) => quoting(
				Explanation::new(
					agent_code!("media_not_delivered"),
					statement!("The selected media was not delivered to the model."),
					Unknown,
				),
				QuoteAuthor::Node,
				words,
			),
			Self::Refused(words) => quoting(
				Explanation::new(
					agent_code!("invalid_input"),
					statement!("The call was refused; the reason is quoted here."),
					FailsAgain,
				),
				QuoteAuthor::Node,
				words,
			),
			Self::InputUnreadable(words) => quoting(
				Explanation::new(
					agent_code!("input_unreadable"),
					statement!("The tool input could not be read."),
					FailsAgain,
				),
				QuoteAuthor::InputDecoder,
				words,
			),
			Self::StaleRead(words) => quoting(
				Explanation::new(
					agent_code!("stale_task_pod_read"),
					statement!("The call rests on a Task Pod read that is out of date."),
					MaySucceed,
				),
				QuoteAuthor::Node,
				words,
			),
			Self::RecipientLimit(words) => quoting(
				Explanation::new(
					agent_code!("recipient_input_limit"),
					statement!("The recipient cannot take this input now."),
					MaySucceed,
				),
				QuoteAuthor::Node,
				words,
			),
			// Quoted whole: it names the model and whether this person may approve it.
			Self::TaskModel(refusal) => quoting(
				Explanation::new(
					agent_code!("task_model_refused"),
					statement!("The Task Model this call would use was refused."),
					Unknown,
				),
				QuoteAuthor::Node,
				&serde_json::to_value(refusal)
					.map_or_else(|_| refusal.to_string(), |value| value.to_string()),
			),
			Self::NotFound => aidash_domain::forbidden::not_found(),
			Self::Reasoned(reason) => reason.explain(),
			Self::InternalCheck => Explanation::new(
				agent_code!("refused_internally"),
				statement!(
					"An internal check refused this call. Changing authority will not help."
				),
				FailsAgain,
			),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::tool::{KnowledgeRefusal, Settlement};
	use rstest::rstest;
	use serde_json::json;

	fn stored(receipt: Value) -> Value {
		let result = aidash_domain::tool::builtin_result("journal_query", receipt, true);
		sealed(result, false, Duration::ZERO).unwrap()
	}

	#[rstest]
	#[case::completed(json!({"contract":"aidash.journal.query/1","stdout":"found"}), true)]
	#[case::failed_cell(
		KnowledgeRefusal::JournalCellFailed { error: "boom".into(), stdout: String::new() }
			.receipt(Settlement::Failed),
		true
	)]
	#[case::never_sent(KnowledgeRefusal::JournalSessionBusy.receipt(Settlement::Rejected), false)]
	fn a_cell_that_ran_is_acknowledged(#[case] receipt: Value, #[case] expected: bool) {
		assert_eq!(is_journal_query(&stored(receipt)), expected);
	}
}
