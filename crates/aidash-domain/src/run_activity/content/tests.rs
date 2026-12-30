use super::*;
use rstest::rstest;
use uuid::Uuid;

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;

fn step(id: u128) -> RunActivity {
	RunActivity {
		id: Uuid::from_u128(id).into(),
		workspace_id: Uuid::from_u128(2).into(),
		task_id: Uuid::from_u128(3).into(),
		run_id: Uuid::from_u128(4).into(),
		sequence: 0,
		harness_kind: HarnessKind::ClaudeCode,
		activity_kind: RunActivityKind::ToolCall,
		label: "Bash".into(),
		status: None,
		started_at: NOW,
		finished_at: None,
		input_tokens: None,
		output_tokens: None,
		cost_nanocredits: None,
		source_bytes_read: 0,
		payload: Map::new(),
	}
}

fn output(text: String) -> RunActivityContent {
	RunActivityContent::of(
		&step(1),
		NewContent {
			output: Some(text),
			..NewContent::default()
		},
	)
}

/// No character is cut in two, however many bytes it has.
#[rstest]
#[case("a")]
#[case("あ")]
#[case("🦀")]
fn a_long_text_keeps_both_ends(#[case] unit: &str) {
	let long = format!("first {} last", unit.repeat(200_000 / unit.len()));
	let kept = output(long.clone());
	let text = kept.output_text.unwrap();
	assert!(kept.output_truncated);
	assert!(text.len() <= MAX_BYTES && text.len() > MAX_BYTES - 100);
	assert!(text.starts_with("first ") && text.ends_with(" last"));
	let (head, rest) = text.split_once("\n… [truncated ").unwrap();
	let (count, tail) = rest.split_once(" bytes] …\n").unwrap();
	assert_eq!(
		head.len() + tail.len() + count.parse::<usize>().unwrap(),
		long.len()
	);
	assert!(head.len().abs_diff(tail.len()) < 8);
}

#[test]
fn a_text_at_the_limit_is_whole_and_secrets_go_before_the_cut() {
	let whole = output("a".repeat(MAX_BYTES));
	assert_eq!(whole.output_text.unwrap().len(), MAX_BYTES);
	assert!(!whole.output_truncated);

	// Cut first, half of the key would stay on either side.
	let key = format!("sk-{}", "k".repeat(END_BYTES * 3));
	let kept = output(format!("key {key} end"));
	assert_eq!(kept.output_text.as_deref(), Some("key [REDACTED] end"));
	assert!(!kept.output_truncated);
	assert_eq!(output(" \n".into()).output_text, None);
}

#[test]
fn news_of_a_call_replaces_only_what_it_brings() {
	let told = |id, new| {
		RunActivityContent::of(
			&step(id),
			NewContent {
				tool_call_id: Some("t1".into()),
				..new
			},
		)
	};
	let mut call = told(
		1,
		NewContent {
			input: Some("make all".into()),
			output: Some("running".into()),
			..NewContent::default()
		},
	);
	let later = told(
		2,
		NewContent {
			output: Some("ok".into()),
			file_id: Some(Uuid::from_u128(9).into()),
			is_update: true,
			..NewContent::default()
		},
	);
	assert!(call.is_continued_by(&later));
	assert!(!call.is_continued_by(&call.clone()));
	call.absorb(later);
	assert_eq!(call.activity_id, step(1).id);
	assert_eq!(call.input_text.as_deref(), Some("make all"));
	assert_eq!(call.output_text.as_deref(), Some("ok"));
	assert_eq!(call.file_id, Some(Uuid::from_u128(9).into()));

	let elsewhere = RunActivityContent {
		run_id: Uuid::from_u128(5).into(),
		..told(
			3,
			NewContent {
				is_update: true,
				..NewContent::default()
			},
		)
	};
	assert!(!call.is_continued_by(&elsewhere));
}

#[test]
fn why_a_text_cannot_be_read_is_told_in_order() {
	let read = |text: Option<&str>, is_withdrawn, ended: Option<Duration>| {
		let detail = RunActivityDetail::read(
			(step(1).id, step(1).run_id),
			text.map(|text| output(text.into())),
			is_withdrawn,
			ended.map(|ago| NOW - ago),
			NOW,
		);
		(detail.state, detail.output_text)
	};
	let month = Duration::days(30);
	let recently = month - Duration::seconds(1);
	let available = (ContentState::Available, Some("ok".to_owned()));
	assert_eq!(read(Some("ok"), false, None), available);
	assert_eq!(read(Some("ok"), false, Some(recently)), available);
	for (text, is_withdrawn, ended, state) in [
		(Some("ok"), false, Some(month), ContentState::Expired),
		(None, false, Some(month), ContentState::Expired),
		(Some("ok"), true, Some(month), ContentState::Withdrawn),
		(None, false, None, ContentState::Empty),
		(Some(""), false, None, ContentState::Empty),
	] {
		assert_eq!(read(text, is_withdrawn, ended), (state, None));
	}
}
