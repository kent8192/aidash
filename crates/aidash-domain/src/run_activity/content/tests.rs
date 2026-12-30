use super::*;
use crate::artifact::ArtifactVersionRef;
use rstest::rstest;
use serde_json::json;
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

fn file(id: u128) -> SharedSource {
	SharedSource::File(Uuid::from_u128(id).into())
}

fn report(version: i32) -> SharedSource {
	SharedSource::Artifact(ArtifactVersionRef {
		artifact_id: Uuid::from_u128(7).into(),
		version,
	})
}

/// The store looks for a source by what it is written as.
#[test]
fn a_source_is_read_back_from_what_it_is_written_as() {
	let id = Uuid::from_u128(7);
	for (source, text) in [
		(file(7), format!("file:{id}")),
		(report(3), format!("artifact:{id}:3")),
		(SharedSource::TakenIn, "taken_in".into()),
	] {
		assert_eq!(source.to_string(), text);
		assert_eq!(text.parse::<SharedSource>().unwrap(), source);
		assert_eq!(serde_json::to_value(source).unwrap(), text);
	}
	for wrong in [
		"",
		"file:",
		"artifact:7",
		"note:7",
		&format!("artifact:{id}"),
	] {
		assert!(wrong.parse::<SharedSource>().is_err(), "{wrong}");
	}
}

#[rstest]
#[case(json!({"file_id": Uuid::from_u128(7), "version": 3}), vec![file(7)])]
#[case(json!({"artifact_id": Uuid::from_u128(7), "version": 3}), vec![report(3)])]
#[case(json!({"artifact_id": Uuid::from_u128(7)}), vec![])]
#[case(json!({"file_id": "book", "path": "a"}), vec![])]
#[case(
	json!({"file_id": Uuid::from_u128(8), "artifact_id": Uuid::from_u128(7), "version": 3}),
	vec![file(8), report(3)]
)]
#[case(
	json!({"file_id": "book", "artifact_id": Uuid::from_u128(7), "version": 3}),
	vec![report(3)]
)]
fn a_step_names_its_sources(#[case] payload: Value, #[case] sources: Vec<SharedSource>) {
	assert_eq!(
		SharedSource::named_in(payload.as_object().unwrap()),
		sources.into_iter().collect()
	);
}

/// A key has no form that tells it from other text.
#[rstest]
#[case(Some("cat /run/secrets/key"), false)]
#[case(Some("cat ~/.codex/auth.json"), false)]
#[case(None, true)]
fn what_a_call_took_from_credentials_is_not_kept(
	#[case] input: Option<&str>,
	#[case] is_confidential: bool,
) {
	let kept = RunActivityContent::of(
		&step(1),
		NewContent {
			input: input.map(Into::into),
			output: Some("hunter2".into()),
			is_confidential,
			..NewContent::default()
		},
	);
	assert_eq!(kept.output_text.as_deref(), Some("[REDACTED]"));
	assert_eq!(kept.diff_text, None);
	assert_eq!(kept.input_text.as_deref(), input.map(|_| "cat [REDACTED]"));
}

/// A harness can tell what a call was asked after it told what came out.
#[test]
fn an_output_goes_once_its_call_turns_out_to_read_credentials() {
	let told = |new| {
		RunActivityContent::of(
			&step(1),
			NewContent {
				tool_call_id: Some("t1".into()),
				..new
			},
		)
	};
	let mut call = told(NewContent {
		output: Some("hunter2".into()),
		..NewContent::default()
	});
	let asked = told(NewContent {
		input: Some("cat /run/secrets/key".into()),
		is_update: true,
		..NewContent::default()
	});
	let again = told(NewContent {
		output: Some("hunter2, again".into()),
		is_update: true,
		..NewContent::default()
	});
	assert_eq!(call.output_text.as_deref(), Some("hunter2"));
	for later in [asked, again] {
		call.absorb(later);
		assert_eq!(call.input_text.as_deref(), Some("cat [REDACTED]"));
		assert_eq!(call.output_text.as_deref(), Some("[REDACTED]"));
		assert_eq!(call.diff_text, None);
	}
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
			sources: [file(8)].into(),
			..NewContent::default()
		},
	);
	let later = told(
		2,
		NewContent {
			output: Some("ok".into()),
			sources: [file(9), report(1)].into(),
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
	assert_eq!(call.sources, [file(8), file(9), report(1)].into());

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
	let read_step = |text: Option<&str>, had_text, is_withdrawn, ended: Option<Duration>| {
		let detail = RunActivityDetail::read(
			(step(1).id, step(1).run_id),
			text.map(|text| output(text.into())),
			had_text,
			is_withdrawn,
			ended.map(|ago| NOW - ago),
			NOW,
		);
		(detail.state, detail.output_text)
	};
	let read = |text: Option<&str>, is_withdrawn, ended| {
		read_step(
			text,
			text.is_some_and(|text| !text.is_empty()),
			is_withdrawn,
			ended,
		)
	};
	// Its texts went when somebody took back what they came from.
	assert_eq!(
		read_step(None, true, false, None),
		(ContentState::Withdrawn, None)
	);
	let month = Duration::days(30);
	assert_eq!(
		read_step(None, true, false, Some(month)),
		(ContentState::Expired, None)
	);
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
