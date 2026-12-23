use super::*;
use crate::agent_result::Notify;
use rstest::rstest;
use uuid::Uuid;

#[rstest]
fn words_are_delivered_as_they_were_written() {
	let texts = [NoticeText::Words("Check page 2.".into())];
	assert_eq!(render_texts(&texts), "Check page 2.");
}

#[rstest]
fn held_work_keeps_its_labels_before_its_words() {
	let text = NoticeText::Work {
		aidash: vec![HostNotice::Team(TeamNotice::AskRequest {
			request_id: "req-1".into(),
		})],
		words: "What is on page 2?".into(),
	};

	let rendered = text.render();

	assert!(rendered.starts_with("Aidash notice [ask_request]: "));
	assert!(rendered.contains("> {\"request_id\":\"req-1\"}"));
	assert!(rendered.ends_with("\n\nWhat is on page 2?"));
}

#[rstest]
fn a_stored_notice_renders_as_it_did_before_storage() {
	let text: NoticeText = PodNotice::Discarded {
		task: Uuid::from_u128(1),
		by: "human:alice".into(),
		at: chrono::DateTime::UNIX_EPOCH,
	}
	.into();

	let stored: NoticeText = serde_json::from_value(serde_json::to_value(&text).unwrap()).unwrap();

	assert_eq!(stored.render(), text.render());
}

#[rstest]
#[case::holding(GoalNotice::HoldingWork { tools: vec!["pass".into()] }, 1)]
#[case::nothing(GoalNotice::NothingAwaited, 0)]
fn a_goal_notice_offers_only_the_tools_it_names(
	#[case] notice: GoalNotice,
	#[case] offered: usize,
) {
	assert_eq!(notice.notice().available().len(), offered);
}
