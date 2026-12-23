//! The Conductor asks a person what became of one tool call whose answer was
//! lost (ADR 0106, ADR 0213). The host ties the question to the call through
//! its request key, so a Migration reads the answer for exactly that call.
use super::{Access, Error, Federation, Result, Run, WorkerAuthority, requests};
use crate::apps::execution::models::{HumanRequest, Invocation, LostOutcome, RunInput};
use aidash_domain::lost_call::ANSWER_FORMAT;

impl WorkerAuthority {
	pub(crate) async fn ask_lost_call(
		&self,
		f: &Federation,
		run: &Run,
		call: &str,
		prompt: &str,
		key: &str,
	) -> Result<aidash_domain::HumanRequest> {
		if run.agent_id != aidash_domain::tool::conductor::ID
			|| !run.is_local(f.config.deployment.as_str())
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::CapabilityUnapproved,
			));
		}
		let lease = self.access.read().await;
		let mut access = Access::under_lease(lease.active_ref()?).await?;
		let result = ask(&mut access, f, run, call, prompt, key).await;
		access.finish(result).await
	}
}

async fn ask(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	call: &str,
	prompt: &str,
	key: &str,
) -> Result<aidash_domain::HumanRequest> {
	let unknown = || {
		Error::Refused(format!(
			"{call} is no call of this Card that waits for a person: name the uncertain_call exactly as migrate_item listed it."
		))
	};
	let caller = Invocation::run_of(&mut **access.tx, call)
		.await?
		.ok_or_else(unknown)?;
	let caller = RunInput::read_run(&mut **access.tx, caller).await?;
	if requests::participant_card(&mut **access.tx, &caller).await? != Some(run.thread_id) {
		return Err(unknown());
	}
	let lost = Invocation::without_outcome(&mut **access.tx, &[caller.id])
		.await?
		.into_iter()
		.find(|lost| lost.key == call && lost.outcome == LostOutcome::Uncertain)
		.ok_or_else(unknown)?;
	let request_key = HumanRequest::lost_call_key(call, key);
	let asked = HumanRequest::about_lost_call(&mut **access.tx, call).await?;
	// A repeat of this very call returns the request it opened.
	if !asked.iter().any(|question| question.key == request_key) {
		if asked.iter().any(|question| question.confirmed().is_some()) {
			return Err(Error::Refused(format!(
				"A person already confirmed what became of call {call}. Go on with migrate_item."
			)));
		}
		if asked.iter().any(|question| question.response.is_none()) {
			return Err(Error::Refused(format!(
				"A person is already asked what became of call {call}. Wait for that answer."
			)));
		}
	}
	let prompt = format!(
		"{prompt}\n\n{} (call {call}) may have made its change before its answer was lost. Did it? {ANSWER_FORMAT}",
		lost.tool
	);
	f.store
		.human_request_in(&mut **access.tx, run, "CONFIRMATION", &prompt, &request_key)
		.await
}
