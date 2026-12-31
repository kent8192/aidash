//! The tools of Aidash as an External Agent calls them in the middle of its turn. Each answer
//! brings the Notices that came meanwhile, so a long turn does not work past its peers.
use super::*;
use crate::{
	Invocation, Runtime,
	activity::Answered,
	coordination::{self, Effect},
};
use aidash_domain::{
	agent_result::AgentResult,
	identity::Principal,
	provider::{ToolCall, strip_nul},
	task::run::RunRefusal,
	tool::{AdmissionRefusal, ArgumentRefusal, BuiltinTool, ToolEffect},
};
use chrono::Duration;

/// A call without an answer is taken to be running for this long. After that it is reconciled.
const RUNNING: Duration = Duration::seconds(60);
/// So many calls of a turn can be repeated for the same answer.
const MOST_RECEIPTS: usize = 32;

/// The builtins that reach an External Agent. The others work inside a Pod, and it has its own.
const OFFERED: [BuiltinTool; 21] = [
	BuiltinTool::ParticipantList,
	BuiltinTool::PeerWait,
	BuiltinTool::MessageRead,
	BuiltinTool::MessageSearch,
	BuiltinTool::MessagePost,
	BuiltinTool::WorkClaim,
	BuiltinTool::WorkClaimRenew,
	BuiltinTool::WorkClaimRelease,
	BuiltinTool::FileSearch,
	BuiltinTool::FileImport,
	BuiltinTool::FileRead,
	BuiltinTool::ArtifactPublish,
	BuiltinTool::CandidateSubmit,
	BuiltinTool::MemoryLookup,
	BuiltinTool::AgentDiscover,
	BuiltinTool::HelpRequest,
	BuiltinTool::SpecialistCreate,
	BuiltinTool::HumanRequest,
	BuiltinTool::GoalPropose,
	BuiltinTool::Retire,
	BuiltinTool::PluginCheck,
];

#[derive(Debug, Clone, Deserialize)]
pub struct Call {
	/// The same for every repetition of one call.
	pub call_id: Uuid,
	pub name: String,
	pub arguments: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Answer {
	/// An [`AgentResult`].
	pub result: Value,
	/// What the Agent is told beside it. It is data and no part of what the tool returned.
	pub notices: Vec<Value>,
	/// Ends the turn at once.
	pub interrupt: Option<Cut>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Receipt {
	call_id: Uuid,
	asked_at: DateTime<Utc>,
	/// `None` while the call runs.
	answer: Option<Kept>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Kept {
	/// `None` for what is read again instead.
	result: Option<Value>,
	notices: Vec<Value>,
	interrupt: Option<Cut>,
}

impl Receipt {
	pub(super) fn running(&self) -> bool {
		self.answer.is_none()
	}
}

/// What became of a call inside the first transaction.
enum Begun {
	Answered(Answer),
	Invoke {
		invocation: Box<Invocation>,
		is_repeated: bool,
	},
}

async fn transact_call<T: Send + 'static>(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
	call: &Call,
	change: impl FnOnce(&mut WorkspaceState, DateTime<Utc>) -> Result<T> + Send + Clone,
) -> Result<T> {
	if coordination::workspace_tool(&call.name) {
		repo.transact(outside, auth.workspace_id, change).await
	} else {
		repo.transact_task(outside, auth.workspace_id, auth.task_id, change)
			.await
	}
}

/// Carry out one call of the turn's Agent and tell it what happened meanwhile.
///
/// A repeated `call_id` gets the first answer again. While that one is still being worked out, the
/// error is [`Error::Unavailable`]: ask again a little later.
pub async fn call_tool(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	runtime: &dyn Runtime,
	auth: RunAuthority,
	operation: OperationId,
	call: Call,
) -> Result<Answer> {
	let free_slots = runtime.free_slots();
	let begun = transact_call(outside, repo, auth, &call, |state, now| {
		begin(state, auth, operation, &call, free_slots, now)
	})
	.await;
	let (invocation, is_repeated) = match begun {
		Ok(Begun::Answered(answer)) => return Ok(answer),
		Ok(Begun::Invoke {
			invocation,
			is_repeated,
		}) => (invocation, is_repeated),
		Err(error @ Error::Unavailable(_)) => return Err(error),
		// Nothing of it was kept.
		Err(error) => return refuse(outside, repo, auth, operation, &call, error).await,
	};
	let outcome = if is_repeated {
		runtime.reconcile(outside, *invocation).await
	} else {
		runtime.invoke(outside, *invocation).await
	};
	let (result, _, parting) = match outcome {
		Err(Error::ToolRefused(reason)) if !is_repeated => {
			(AgentResult::rejected(reason.as_ref()), None, None)
		}
		outcome => outcome?.into_parts(),
	};
	let result = serde_json::to_value(result)?;
	transact_call(outside, repo, auth, &call, |state, now| {
		answer(state, auth, operation, &call, result, parting, now)
	})
	.await
}

fn begin(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	operation: OperationId,
	call: &Call,
	free_slots: u64,
	now: DateTime<Utc>,
) -> Result<Begun> {
	let mut exchange = Exchange::load(state, auth)?;
	let why = cut(state, auth, now)?;
	let open = exchange.turn_mut(operation);
	let (Some(open), None) = (open, why) else {
		return Ok(Begun::Answered(over(why)?));
	};
	if open.urgent_cancel.is_some() {
		return Err(Error::Unavailable("the turn is being cancelled".into()));
	}
	if open.generation != auth.generation {
		return Ok(Begun::Answered(over(why)?));
	}
	let role = open.role;
	let receipt = open.receipts.iter().find(|r| r.call_id == call.call_id);
	let mut is_repeated = false;
	match receipt {
		Some(Receipt {
			answer: Some(kept), ..
		}) => {
			if let Some(result) = &kept.result {
				return Ok(Begun::Answered(Answer {
					result: result.clone(),
					notices: kept.notices.clone(),
					interrupt: kept.interrupt,
				}));
			}
		}
		Some(Receipt { asked_at, .. }) if now - *asked_at < RUNNING => {
			return Err(Error::Unavailable("the call is still running".into()));
		}
		Some(_) => is_repeated = true,
		None => {
			open.receipts.push(Receipt {
				call_id: call.call_id,
				asked_at: now,
				answer: None,
			});
			if open.receipts.len() > MOST_RECEIPTS
				&& let Some(oldest) = open.receipts.iter().position(|r| r.answer.is_some())
			{
				open.receipts.remove(oldest);
			}
		}
	}
	exchange.save(state, auth)?;

	if let Some(refusal) = refusal(state, auth, role, call)? {
		return answer(state, auth, operation, call, refusal, None, now).map(Begun::Answered);
	}
	let effect = match BuiltinTool::parse(&call.name) {
		Some(tool) => coordination::carry_out(state, auth, tool, &call.arguments, free_slots, now)?,
		None => None,
	};
	let (result, parting) = match effect {
		None => {
			if BuiltinTool::parse(&call.name).is_none() {
				coordination::progressed(state, auth, now)?;
			}
			let investigating = (role == RunKind::GoalJudge)
				.then(|| brief::candidate(state, auth))
				.transpose()?;
			return Ok(Begun::Invoke {
				invocation: Box::new(Invocation {
					id: call.call_id,
					authority: auth,
					call: ToolCall {
						id: call.call_id.to_string(),
						name: call.name.clone(),
						arguments: call.arguments.clone(),
					},
					investigating,
				}),
				is_repeated,
			});
		}
		Some(Effect::Done(data)) => (AgentResult::Done { data }, None),
		Some(Effect::Lookup(query)) => {
			let found = state.memory_lookup(Principal::Run(auth), &query, now)?;
			let data = serde_json::to_value(found)?;
			(AgentResult::Done { data }, None)
		}
		Some(Effect::Parting(parting)) => (parting.answer(), Some(parting)),
	};
	let result = serde_json::to_value(result)?;
	answer(state, auth, operation, call, result, parting, now).map(Begun::Answered)
}

/// Why a call is refused before anybody looks at what it asks for.
fn refusal(
	state: &WorkspaceState,
	auth: RunAuthority,
	role: RunKind,
	call: &Call,
) -> Result<Option<Value>> {
	let run = state.task(auth.task_id)?.run(auth.run_id)?;
	let is_offered =
		BuiltinTool::parse(&call.name).is_none_or(|builtin| OFFERED.contains(&builtin));
	let is_removed = state
		.definition(run)?
		.removed_default_tools
		.contains(&call.name);
	let refusal = if !is_offered || is_removed {
		AgentResult::rejected(&AdmissionRefusal::NotBound)
	} else if !brief::available(&call.name, role) {
		AgentResult::rejected(&AdmissionRefusal::RunKind)
	} else if !call.arguments.is_object() || strip_nul(&mut call.arguments.clone()) {
		AgentResult::rejected(&ArgumentRefusal::NotDecoded {
			words: "Arguments must be a JSON object without NUL.".into(),
		})
	} else {
		return Ok(None);
	};
	Ok(Some(serde_json::to_value(refusal)?))
}

/// The turn is over, or its Run is.
fn over(why: Option<Cut>) -> Result<Answer> {
	Ok(Answer {
		result: serde_json::to_value(AgentResult::rejected(&RunRefusal::Superseded))?,
		notices: Vec::new(),
		interrupt: Some(why.unwrap_or(Cut::Stop)),
	})
}

/// The Agent has its answer from here on: keep it, record the call and add the Notices.
fn answer(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	operation: OperationId,
	call: &Call,
	result: Value,
	parting: Option<Parting>,
	now: DateTime<Utc>,
) -> Result<Answer> {
	let mut exchange = Exchange::load(state, auth)?;
	let why = cut(state, auth, now)?;
	let Some(open) = exchange.turn_mut(operation) else {
		// It did happen, so it is recorded all the same.
		record(state, auth, call, &result, now, now)?;
		return Ok(Answer {
			result,
			..over(why)?
		});
	};
	let index = open.receipts.iter().position(|r| r.call_id == call.call_id);
	let (asked_at, kept) = index.map_or((now, None), |index| {
		let receipt = &open.receipts[index];
		(receipt.asked_at, receipt.answer.clone())
	});
	let retires = parting == Some(Parting::Retire);
	if let Some(parting) = parting {
		ends_with(&mut open.parting, parting);
	}
	let is_first = kept.is_none();
	let kept = match kept {
		Some(kept) => kept,
		None => {
			let mut notices = Vec::new();
			let keep = !is_read_again(&call.name);
			if keep && result["status"] != "rejected" {
				// A fresh session needs confirmed effects and the exact pages that
				// advanced the Inbox. Volatile reads (including Memory) stay out.
				open.parts.push(NativeMessage::Data {
					envelope: brief::envelope(
						Source::Tool,
						json!({"tool":call.name,"call_id":call.call_id}),
						result.clone(),
					),
					media: vec![],
				});
			}
			// What a Run that retires has not read stays unread.
			if why.is_none()
				&& !retires && let Some(news) = state.turn(auth, now)?
			{
				activity::notices(state, auth, &news.notices, now)?;
				for notice in &news.notices {
					notices.push(serde_json::to_value(notice)?);
				}
				if let Some(indicator) = &news.urgent_indicator {
					let mut kind = serde_json::to_value(indicator)?;
					kind["kind"] = json!("urgent_indicator");
					notices.push(json!({"kind":kind}));
				}
				if let Some(board) = &news.board {
					let mut kind = serde_json::to_value(board)?;
					kind["kind"] = json!("board");
					notices.push(json!({"kind":kind}));
				}
				open.parts
					.push(brief::data(Source::TurnNotice, serde_json::to_value(news)?));
			}
			if why.is_none() {
				open.record_deferral_latency(now);
			}
			Kept {
				result: keep.then(|| result.clone()),
				notices,
				interrupt: why.or(retires.then_some(Cut::Stop)),
			}
		}
	};
	match index {
		Some(index) => open.receipts[index].answer = Some(kept.clone()),
		// A refusal has undone the receipt with the call.
		None => open.receipts.push(Receipt {
			call_id: call.call_id,
			asked_at,
			answer: Some(kept.clone()),
		}),
	}
	exchange.save(state, auth)?;
	if is_first {
		record(state, auth, call, &result, asked_at, now)?;
	}
	Ok(Answer {
		result,
		notices: kept.notices,
		interrupt: why.or(kept.interrupt),
	})
}

/// An answer that can be long and that asking again gives as well.
fn is_read_again(name: &str) -> bool {
	BuiltinTool::parse(name).is_some_and(|tool| {
		tool != BuiltinTool::MessageRead
			&& (tool == BuiltinTool::FileImport || tool.effect() == ToolEffect::ReadOnly)
	})
}

/// Of all that a turn asked for, being done counts first, then a person's answer.
fn ends_with(former: &mut Option<Parting>, new: Parting) {
	let rank = |parting: &Parting| match parting {
		Parting::PeerWait { .. } => 3,
		Parting::Retire => 2,
		Parting::Question { .. } => 1,
		Parting::Operation { .. } | Parting::Event { .. } | Parting::Key { .. } => 0,
	};
	if former.as_ref().is_none_or(|old| rank(old) <= rank(&new)) {
		*former = Some(new);
	}
}

/// The bytes of a source come with the job's own record of the reading ([`observe`]), which knows
/// what really reached the Agent.
fn record(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	call: &Call,
	result: &Value,
	started_at: DateTime<Utc>,
	now: DateTime<Utc>,
) -> Result<()> {
	let found = &result["data"];
	let notes = (BuiltinTool::parse(&call.name) == Some(BuiltinTool::MemoryLookup))
		.then(|| Some((found["notes"].as_array()?.len(), found["has_more"] == true)))
		.flatten();
	activity::tool_call(
		state,
		auth,
		Answered {
			kind: RunActivityKind::CoordinationCall,
			call_id: &call.call_id.to_string(),
			name: &call.name,
			arguments: &call.arguments,
			result,
			source_bytes: None,
			notes,
			started_at,
		},
		now,
	)
}

/// The call was rolled back. The Agent reads why.
async fn refuse(
	outside: &mut OutsideTx,
	repo: &impl WorkspaceRepository,
	auth: RunAuthority,
	operation: OperationId,
	call: &Call,
	error: Error,
) -> Result<Answer> {
	let result = coordination::refused(error)?;
	transact_call(outside, repo, auth, call, |state, now| {
		answer(state, auth, operation, call, result, None, now)
	})
	.await
}
