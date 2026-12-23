use super::*;
use crate::ports::capabilities::execution_pod::RunnerCall;
use serde_json::json;
use std::collections::VecDeque;
use std::sync::Mutex;

type Answer = std::result::Result<ScriptReceipt, ExecutionPodError>;

fn receipt(status: ScriptStatus) -> ScriptReceipt {
	let ended = status != ScriptStatus::Running;
	let ok = status == ScriptStatus::Completed;
	ScriptReceipt {
		operation_id: Uuid::nil(),
		status,
		ok,
		output: ok.then(|| json!({"total": 1})),
		error: (ended && !ok).then(|| "stopped".into()),
		image_digest: ended.then(|| format!("sha256:{}", "a".repeat(64))),
		termination_confirmed: ended,
	}
}

fn refused(status: u16) -> ExecutionPodError {
	ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::InvalidRequest,
		message: "no".into(),
		call: Some(Box::new(RunnerCall {
			status,
			..Default::default()
		})),
	}
}

fn lost() -> ExecutionPodError {
	ExecutionPodError::Transport(Error::Unavailable("no answer".into()))
}

/// Answers in order; the last question repeats a lost answer.
async fn outcome(
	answers: Vec<Answer>,
	resumed: bool,
	stopped: Option<ScriptReceipt>,
) -> ScriptOutcome {
	let command = Answers {
		answers: Mutex::new(answers.into()),
		stopped,
	};
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let limit = Duration::from_secs(600);
			follow(outside, Uuid::nil(), limit, resumed, &command).await
		},
	))
	.await
}

struct Answers {
	answers: Mutex<VecDeque<Answer>>,
	stopped: Option<ScriptReceipt>,
}

#[async_trait]
impl Command for Answers {
	async fn ask(&self, _: &mut OutsideTx) -> Answer {
		let answer = self.answers.lock().unwrap().pop_front();
		answer.unwrap_or_else(|| Err(lost()))
	}
	async fn stop(&self, _: &mut OutsideTx) -> Option<ScriptReceipt> {
		self.stopped.clone()
	}
}

#[tokio::test(start_paused = true)]
async fn a_command_is_followed_until_it_ends() {
	let ended = receipt(ScriptStatus::Completed);
	assert_eq!(
		outcome(
			vec![
				Ok(receipt(ScriptStatus::Running)),
				Err(lost()),
				Ok(ended.clone())
			],
			false,
			None
		)
		.await,
		ScriptOutcome::Ended(ended)
	);
}

#[tokio::test(start_paused = true)]
async fn only_a_first_refusal_proves_that_nothing_started() {
	assert!(matches!(
		outcome(vec![Err(refused(409))], false, None).await,
		ScriptOutcome::Refused(_)
	));
	for (answers, resumed) in [
		(vec![Err(refused(500))], false),
		(vec![Err(refused(409))], true),
		(vec![Err(lost()), Err(refused(409))], false),
		(
			vec![Ok(receipt(ScriptStatus::Running)), Err(refused(409))],
			false,
		),
		(vec![], false),
	] {
		assert!(matches!(
			outcome(answers, resumed, None).await,
			ScriptOutcome::Unknown(_)
		));
	}
}

#[tokio::test(start_paused = true)]
async fn a_confirmed_stop_settles_an_unknown_end() {
	let stopped = receipt(ScriptStatus::Cancelled);
	assert_eq!(
		outcome(vec![], false, Some(stopped.clone())).await,
		ScriptOutcome::Ended(stopped)
	);
}

#[tokio::test(start_paused = true)]
async fn an_incomplete_receipt_is_never_a_result() {
	let mut bare = receipt(ScriptStatus::Completed);
	bare.image_digest = None;
	assert!(matches!(
		outcome(vec![Ok(bare)], false, None).await,
		ScriptOutcome::Unknown(_)
	));
}
