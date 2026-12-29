//! The wait of a Browser Handover (ADR 0163): the person is asked to operate the Agent Browser
//! on its screen and the Run waits for them like for any human request, except that the wait
//! has its own fixed length whatever the person's Answer Deadline, and the model is told in its
//! own words whether the person finished. The request's prompt carries the Pod's routing token
//! for the screen, so the model never reads it.
use super::*;
use aidash_domain::browser::{HANDOVER_REQUEST_KIND, HandoverAnswer, HandoverPrompt};

/// What the model reads when the person did not finish: the Agent skips what needed them.
pub(super) const NOT_FINISHED: &str = "人がブラウザの操作を終えませんでした";
const NOT_FINISHED_INSTRUCTION: &str = "Skip the work that needed the person's sign-in or confirmation and report that it was skipped.";
const FINISHED: &str = "The person finished operating the browser. Read the page with browser_snapshot before you continue.";

/// Whether `kind` is the human request of a Browser Handover.
pub(super) fn is_handover(kind: &str) -> bool {
	kind == HANDOVER_REQUEST_KIND
}

/// When the wait of the request a `browser_handover` call just raised ends, as its result
/// announces. `None` for any other tool result: only the handover tool names its kind.
pub(super) fn answer_by(output: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
	use serde::Deserialize;
	aidash_domain::browser::HandoverReceipt::deserialize(output)
		.ok()?
		.answer_by()
}

/// The wait ran out: the person did not finish. An answer that came first wins.
pub(super) async fn close_at_deadline(
	outside: &mut aidash_application::OutsideTx,
	home: &dyn ExecutionHome,
	request: Uuid,
) -> Result<HumanRequest> {
	match home
		.close_human_request(outside, request, json!(HandoverAnswer { done: false }))
		.await
	{
		Err(Error::Conflict(_)) => home.human_request_by_id(outside, request).await,
		closed => closed,
	}
}

/// The request and answer as the model reads them: the reason it gave, and whether the person
/// finished. An answer that is not the person's own is not a finish.
pub(super) fn model_view(prompt: &str, response: &Value) -> (String, Value) {
	let reason = serde_json::from_str::<HandoverPrompt>(prompt)
		.map(|prompt| prompt.reason)
		.unwrap_or_default();
	let done = serde_json::from_value::<HandoverAnswer>(response.clone()).is_ok_and(|a| a.done);
	let told = if done {
		json!({"done": true, "message": FINISHED})
	} else {
		json!({"done": false, "message": format!("{NOT_FINISHED}。{NOT_FINISHED_INSTRUCTION}")})
	};
	(reason, told)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn prompt() -> String {
		serde_json::to_string(&HandoverPrompt {
			reason: "X にログインしてください".into(),
			run_id: "run".into(),
			scratch_space_id: "space".into(),
			screen_token: "screen-token".into(),
		})
		.unwrap()
	}

	#[test]
	fn only_the_handover_tool_announces_a_wait() {
		let at = chrono::DateTime::from_timestamp(1_800_001_800, 0).unwrap();
		let handover = json!({
			"human_request_id": Uuid::nil(),
			"kind": HANDOVER_REQUEST_KIND,
			"handover_answer_by": at.to_rfc3339(),
		});
		assert_eq!(answer_by(&handover), Some(at));
		assert_eq!(answer_by(&json!({"human_request_id": Uuid::nil()})), None);
		assert_eq!(
			answer_by(&json!({"kind": "QUESTION", "handover_answer_by": at.to_rfc3339()})),
			None
		);
		assert_eq!(
			answer_by(&json!({"kind": HANDOVER_REQUEST_KIND, "handover_answer_by": "soon"})),
			None
		);
		assert!(is_handover(HANDOVER_REQUEST_KIND) && !is_handover("QUESTION"));
	}

	#[test]
	fn the_model_reads_the_reason_and_whether_the_person_finished_but_never_the_token() {
		let (request, done) = model_view(&prompt(), &json!({"done": true}));
		assert_eq!(request, "X にログインしてください");
		assert_eq!(done["done"], true);
		assert!(!done.to_string().contains("screen-token"));

		for unfinished in [
			json!({"done": false}),
			json!({"answered": false, "reason": "answer_deadline"}),
			json!("done"),
		] {
			let (_, told) = model_view(&prompt(), &unfinished);
			assert_eq!(told["done"], false);
			assert!(told["message"].as_str().unwrap().contains(NOT_FINISHED));
		}
	}
}
