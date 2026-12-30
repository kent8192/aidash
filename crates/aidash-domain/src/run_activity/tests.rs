use super::*;
use crate::task::{AgentRef, GoalText, NewTask, RunKind, Task, TaskLimits};
use chrono::Duration;
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;

fn run() -> TaskRun {
	let (task, _) = Task::start(
		NewTask {
			id: Uuid::from_u128(1).into(),
			workspace_id: Uuid::from_u128(2).into(),
			requester: Uuid::from_u128(3).into(),
			title: "Read a book".into(),
			goal: GoalText::parse("Read all pages.").unwrap(),
			limits: TaskLimits::default(),
			duty_event_id: None,
		},
		NOW,
	)
	.unwrap();
	let agent = AgentRef {
		agent_id: "reader".into(),
		agent_version: "1.0.0".into(),
	};
	TaskRun::ready(
		Uuid::from_u128(4).into(),
		&task,
		RunKind::Participant,
		agent,
		NOW,
	)
}

fn step(kind: RunActivityKind) -> NewActivity {
	NewActivity {
		kind,
		label: "Read chapter 1".into(),
		status: None,
		started_at: NOW,
		finished_at: None,
		usage: ActivityUsage::default(),
		payload: Map::new(),
	}
}

fn record(harness: HarnessKind, new: NewActivity) -> Result<RunActivity> {
	RunActivity::record(Uuid::from_u128(5).into(), &run(), harness, 7, new)
}

#[test]
fn a_step_belongs_to_its_run_and_tells_what_it_read_and_cost() {
	let new = NewActivity {
		status: Some("completed".into()),
		finished_at: Some(NOW + Duration::seconds(3)),
		usage: ActivityUsage {
			input_tokens: Some(1_200),
			output_tokens: None,
			cost_nanocredits: Some(45),
			source_bytes_read: 98_304,
		},
		payload: Map::from_iter([("path".into(), json!("/work/chapter-1.md"))]),
		..step(RunActivityKind::SourceRead)
	};
	let run = run();
	let recorded = record(HarnessKind::ClaudeCode, new).unwrap();
	assert_eq!(
		serde_json::to_value(&recorded).unwrap(),
		json!({
			"id": Uuid::from_u128(5),
			"workspace_id": run.workspace_id,
			"task_id": run.task_id,
			"run_id": run.id,
			"sequence": 7,
			"harness_kind": "claude_code",
			"activity_kind": "source_read",
			"label": "Read chapter 1",
			"status": "completed",
			"started_at": NOW,
			"finished_at": NOW + Duration::seconds(3),
			"input_tokens": 1_200,
			"output_tokens": null,
			"cost_nanocredits": 45,
			"source_bytes_read": 98_304,
			"payload": {"path": "/work/chapter-1.md"},
		})
	);
}

#[rstest]
#[case(HarnessKind::InternalModel, false)]
#[case(Harness::ClaudeCode.into(), true)]
#[case(Harness::Codex.into(), true)]
#[case(Harness::Antigravity.into(), true)]
fn only_an_external_agent_takes_acp_turns(#[case] harness: HarnessKind, #[case] takes: bool) {
	for &kind in RunActivityKind::ALL {
		let is_turn = matches!(
			kind,
			RunActivityKind::AcpTurnStarted | RunActivityKind::AcpTurnFinished
		);
		assert_eq!(record(harness, step(kind)).is_ok(), takes || !is_turn);
	}
}

#[test]
fn a_step_ends_after_it_starts_and_counts_from_zero() {
	let accepts = |change: fn(&mut NewActivity)| {
		let mut new = step(RunActivityKind::DispatchFinished);
		change(&mut new);
		record(HarnessKind::InternalModel, new).is_ok()
	};
	assert!(accepts(|new| new.finished_at = Some(NOW)));
	assert!(!accepts(
		|new| new.finished_at = Some(NOW - Duration::seconds(1))
	));
	assert!(accepts(|new| new.usage.cost_nanocredits = Some(0)));
	assert!(!accepts(|new| new.usage.cost_nanocredits = Some(-1)));
	assert!(accepts(|new| new.usage.source_bytes_read = i64::MAX as u64));
	// The store keeps signed numbers.
	assert!(!accepts(|new| new.usage.source_bytes_read = u64::MAX));
	assert!(!accepts(|new| new.usage.input_tokens = Some(u64::MAX)));
	assert!(!accepts(|new| new.label = " \n".into()));
}

/// Wherever an adapter puts it, and however it is spelled.
#[rstest]
#[case::account("/profile/.codex/auth.json")]
#[case::account_itself("cat /profile")]
#[case::kubernetes("/var/run/secrets/kubernetes.io/serviceaccount/token")]
#[case::pod_secret("--key=/run/secrets/key")]
#[case::pod_token("/run/aidash/token")]
#[case::detour("/work/../profile/auth.json")]
#[case::doubled("//profile//auth.json")]
#[case::url("file:///profile/auth.json")]
#[case::attached_to_a_flag("tar -C/run/secrets/app -c .")]
#[case::climbing("cat ../../profile/auth.json")]
#[case::climbing_late("cat src/../../profile/auth.json")]
#[case::unprintable("/pro\u{7}file/auth.json")]
fn no_step_names_where_credentials_are_kept(#[case] text: &str) {
	let places: [fn(&mut NewActivity, &str); 5] = [
		|new, text| new.label = text.into(),
		|new, text| new.status = Some(text.into()),
		|new, text| drop(new.payload.insert("command".into(), json!(text))),
		|new, text| drop(new.payload.insert(text.into(), json!(1))),
		|new, text| {
			drop(
				new.payload
					.insert("content".into(), json!([{"locations": [{text: 1}, text]}])),
			)
		},
	];
	for put in places {
		for harness in [HarnessKind::InternalModel, HarnessKind::Codex] {
			let mut new = step(RunActivityKind::ToolCall);
			put(&mut new, text);
			assert!(matches!(record(harness, new), Err(Error::Invalid(_))));
		}
	}
}

/// Its home directory is the account that an External Agent is signed in to. A Run on a Model has
/// none.
#[rstest]
#[case("cat ~/.claude/.credentials.json")]
#[case("cat $HOME/.codex/auth.json")]
#[case("cat \"${HOME}/.codex/auth.json\"")]
#[case("tar -C$HOME/.codex -c .")]
fn the_home_directory_of_an_external_agent_is_its_account(#[case] command: &str) {
	let ran = |harness| {
		let label = command.into();
		record(
			harness,
			NewActivity {
				label,
				..step(RunActivityKind::ToolCall)
			},
		)
	};
	assert!(ran(HarnessKind::ClaudeCode).is_err());
	assert!(ran(HarnessKind::InternalModel).is_ok());
}

#[rstest]
#[case("Open https://example.com/profile/settings")]
#[case("Edit /work/profile/page.tsx")]
#[case("Read src/profile/mod.rs and /context/files/run/secrets.md")]
#[case("Compare /profiles/a with /running/b")]
#[case("Compare ./profile/a with src/../profile/b")]
#[case("cc -I/work/profile/include")]
fn a_file_that_only_sounds_like_it_is_fine(#[case] label: &str) {
	let label = label.to_owned();
	let new = NewActivity {
		label: label.clone(),
		..step(RunActivityKind::ToolCall)
	};
	assert_eq!(record(HarnessKind::Codex, new).unwrap().label, label);
}

#[test]
fn people_read_one_short_line_about_a_long_script() {
	let new = NewActivity {
		label: format!("python - <<'PY'\n\tprint('{}')\nPY", "あ".repeat(300)),
		status: Some(" \u{7} ".into()),
		..step(RunActivityKind::ToolCall)
	};
	let recorded = record(HarnessKind::InternalModel, new).unwrap();
	assert!(recorded.label.starts_with("python - <<'PY' print('あ"));
	assert!(recorded.label.ends_with("あ…"));
	assert_eq!(recorded.label.chars().count(), MAX_HEADLINE_CHARS + 1);
	assert_eq!(recorded.status, None);
}
