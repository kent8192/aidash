//! Which Runs a person should look at, what the person can do about one, and what is kept of the
//! calls of its tools.
use super::*;
use crate::{
	external_operations::Action, inbox::InboxItemKind, test_support::add_person,
	workspace_files::NewUpload,
};
use aidash_domain::{
	HarnessKind, RunAlert, RunAlertKind, RunCondition, RunKind, RunWaitDetail,
	consent::CallEffect,
	external_operations::Payload,
	ids::FileId,
	run_activity::{
		ActivityUsage, NewActivity, NewContent, RunActivityKind, SharedSource, ToolKind,
	},
	run_alert::{CallNews, CallOutcome},
	task::run::STALL_WARNING_AFTER,
};
use rstest::rstest;
use serde_json::Map;

const OVERDUE: Duration = Duration::minutes(5);

fn alerts(ws: &WorkspaceState, now: DateTime<Utc>) -> Vec<RunAlert> {
	ws.run_alerts(ws.tenant.owner_identity_id, now).unwrap()
}

/// The kind and the subject of each alert.
fn told(ws: &WorkspaceState, now: DateTime<Utc>) -> Vec<(RunAlertKind, Option<String>)> {
	let alerts = alerts(ws, now);
	alerts.into_iter().map(|a| (a.kind, a.subject)).collect()
}

fn calls_model(ws: &mut WorkspaceState, auth: RunAuthority, now: DateTime<Utc>) -> AttemptId {
	let new = NewReservation {
		payment: aidash_domain::budgets::Payment::Included,
		..charge(ws, auth, Purpose::Participant)
	};
	let id = new.attempt_id;
	let route = InferenceRoute {
		model: "primary".into(),
		connection_id: None,
	};
	ws.reserve_inference(new, route, now).unwrap();
	id
}

fn asks_to_send(ws: &mut WorkspaceState, auth: RunAuthority) -> aidash_domain::ids::OperationId {
	let connection_id = connect(ws, "mail", &["mail.example"], &["send"], NOW);
	let action = Action {
		request: None,
		connection_id,
		operation: "send".into(),
		target: "finance".into(),
		payload: Payload {
			destination: "mail.example".into(),
			arguments: json!({"text": "hello"}),
		},
		effect: CallEffect::Changes,
		claim: None,
		attempt_id: None,
	};
	ws.reserve_external(auth, action, NOW).unwrap().id
}

fn call(tool: &str, input: &str, output: &str, status: &str) -> ToolStep {
	let failed = status == "failed";
	ToolStep {
		activity: NewActivity {
			kind: RunActivityKind::ToolCall,
			label: tool.into(),
			status: Some(status.into()),
			started_at: NOW,
			finished_at: Some(NOW),
			usage: ActivityUsage::default(),
			payload: Map::from_iter([("tool_name".into(), json!(tool))]),
		},
		content: NewContent {
			input: Some(input.into()),
			output: Some(output.into()),
			..NewContent::default()
		},
		news: Some(CallNews::Answered(CallOutcome::new(
			tool,
			&json!(input),
			&json!(output),
			failed,
		))),
		is_shown: true,
	}
}

fn does(ws: &mut WorkspaceState, auth: RunAuthority, mut step: ToolStep, at: DateTime<Utc>) {
	step.activity.started_at = at;
	step.activity.finished_at = Some(at);
	ws.record_tool_step(auth.task_id, auth.run_id, step)
		.unwrap();
}

#[test]
fn a_model_is_overdue_until_it_answers() {
	let (mut ws, runs) = participants(1, NOW);
	let (task, run) = (runs[0].task_id, runs[0].run_id);
	let asked = NOW + Duration::minutes(1);
	let attempt = calls_model(&mut ws, runs[0], asked);
	let due = asked + OVERDUE;
	let detail = |ws: &WorkspaceState| ws.wait_details(task, asked).unwrap().get(&run).copied();
	assert_eq!(detail(&ws), Some(RunWaitDetail::ModelReply));
	assert!(told(&ws, due - Duration::seconds(1)).is_empty());

	let alert = alerts(&ws, due).pop().unwrap();
	assert_eq!(
		(alert.kind, alert.started_at, alert.detected_at),
		(RunAlertKind::ModelReplyOverdue, asked, due)
	);
	assert_eq!((alert.task_id, alert.run_id), (task, run));
	assert_eq!(alert.task_title, "Read the report");
	assert_eq!(alert.agent_id, "reader");
	assert_eq!(alert.engine_kind, HarnessKind::InternalModel);
	assert_eq!(alert.id, RunAlertKind::ModelReplyOverdue.id(run));

	ws.settle(attempt, Some(0), due).unwrap();
	assert!(told(&ws, due).is_empty());
	assert_eq!(detail(&ws), None);
}

/// A person, a time that is set and a full Task all have their own place to show.
#[rstest]
#[case::question(|ws: &mut WorkspaceState, auth: RunAuthority| ws.leave(auth, Leave::Wait(WaitReason::HumanQuestion), NOW), None, None)]
#[case::consent(|ws: &mut WorkspaceState, auth: RunAuthority| ws.leave(auth, Leave::Wait(WaitReason::Consent), NOW), None, None)]
#[case::consent_for_a_call(
	|ws: &mut WorkspaceState, auth: RunAuthority| {
		let operation = asks_to_send(ws, auth);
		ws.wait_external(auth, operation, NOW)
	},
	None,
	None
)]
#[case::retry(
	|ws: &mut WorkspaceState, auth: RunAuthority| ws.wait_model_retry(auth, Duration::minutes(1), NOW),
	None,
	Some(RunWaitDetail::RetryBackoff)
)]
#[case::no_model(
	|ws: &mut WorkspaceState, auth: RunAuthority| ws.wait_operation(auth, format!("model_unbound:{}", auth.run_id), NOW),
	Some((RunAlertKind::WaitingOverdue, Some("model_unbound"))),
	Some(RunWaitDetail::ModelUnbound)
)]
#[case::receipt(
	|ws: &mut WorkspaceState, auth: RunAuthority| ws.wait_operation(auth, "receipt".into(), NOW),
	Some((RunAlertKind::WaitingOverdue, Some("external_operation"))),
	None
)]
#[case::slot(
	|ws: &mut WorkspaceState, auth: RunAuthority| ws.leave(auth, Leave::Yield, NOW),
	Some((RunAlertKind::WaitingOverdue, Some("worker_slot"))),
	Some(RunWaitDetail::WorkerSlot)
)]
#[case::reply(
	|ws: &mut WorkspaceState, auth: RunAuthority| {
		let attempt = calls_model(ws, auth, NOW);
		ws.mark_unknown(attempt, NOW)?;
		ws.wait_operation(auth, format!("inference:{attempt}"), NOW)
	},
	Some((RunAlertKind::ModelReplyOverdue, None)),
	Some(RunWaitDetail::ModelReply)
)]
fn a_wait_is_overdue_if_nothing_else_tells_of_it(
	#[case] wait: fn(&mut WorkspaceState, RunAuthority) -> Result<()>,
	#[case] expected: Option<(RunAlertKind, Option<&str>)>,
	#[case] detail: Option<RunWaitDetail>,
) {
	let (mut ws, runs) = participants(1, NOW);
	let before = ws.clone();
	wait(&mut ws, runs[0]).unwrap();
	ws.note_phase_changes(&before, NOW);
	assert!(told(&ws, NOW + OVERDUE - Duration::seconds(1)).is_empty());
	let expected = expected.map(|(kind, subject)| (kind, subject.map(str::to_owned)));
	let due = NOW + OVERDUE;
	assert_eq!(told(&ws, due), Vec::from_iter(expected));
	let details = ws.wait_details(runs[0].task_id, due).unwrap();
	assert_eq!(details.get(&runs[0].run_id).copied(), detail);
}

/// A Run waits for a Worker only if its Task would let it execute.
#[test]
fn a_run_behind_the_others_of_its_task_is_not_overdue() {
	let (mut ws, runs) = participants(2, NOW);
	let task = runs[0].task_id;
	ws.task_mut(task).unwrap().task.max_concurrency = 1;
	ws.leave(runs[0], Leave::Yield, NOW).unwrap();
	let due = NOW + OVERDUE;
	assert!(told(&ws, due).is_empty());
	assert!(ws.wait_details(task, due).unwrap().is_empty());

	let gone = NOW + Duration::hours(1);
	assert_eq!(
		told(&ws, gone)
			.into_iter()
			.filter(|(kind, _)| *kind == RunAlertKind::WaitingOverdue)
			.count(),
		1,
		"the lease of the other one has expired"
	);
	ws.leave(runs[1], Leave::Yield, NOW).unwrap();
	assert_eq!(told(&ws, due).len(), 2);
}

#[test]
fn a_run_without_progress_is_stalled_until_it_moves() {
	let (mut ws, runs) = participants(1, NOW);
	let due = NOW + STALL_WARNING_AFTER;
	assert!(told(&ws, due - Duration::seconds(1)).is_empty());
	let alert = alerts(&ws, due).pop().unwrap();
	assert_eq!(
		(alert.kind, alert.started_at, alert.detected_at),
		(RunAlertKind::RunStalled, NOW, due)
	);
	ws.detect_stall(runs[0].task_id, runs[0].run_id, due)
		.unwrap();
	let later = due + Duration::minutes(1);
	assert_eq!(alerts(&ws, later).pop().unwrap().detected_at, due);
	let state = ws.task_mut(runs[0].task_id).unwrap();
	let run = state.runs.get_mut(&runs[0].run_id).unwrap();
	run.progressed(&runs[0], later).unwrap();
	assert!(told(&ws, later).is_empty());
}

/// It goes to those who can act on it, and to them only until they have seen it.
#[test]
fn a_streak_is_in_the_inbox_until_it_is_acknowledged() {
	let (mut ws, runs) = participants(1, NOW);
	let (task, run) = (runs[0].task_id, runs[0].run_id);
	let requester = ws.tenant.owner_identity_id;
	let peer = add_person(&mut ws, aidash_domain::TenantRole::Member, NOW);
	let at = |seconds| NOW + Duration::seconds(seconds);
	let same = || call("shell", "cat a", "gone", "failed");
	does(&mut ws, runs[0], same(), at(1));
	does(&mut ws, runs[0], same(), at(2));
	assert!(told(&ws, at(2)).is_empty());
	does(&mut ws, runs[0], same(), at(3));

	let seen = ws.run_alerts(peer, at(4)).unwrap();
	let kinds: BTreeSet<_> = seen.iter().map(|alert| alert.kind).collect();
	assert_eq!(
		kinds,
		BTreeSet::from([
			RunAlertKind::RepeatedCall,
			RunAlertKind::ConsecutiveToolFailures
		])
	);
	for alert in &seen {
		assert_eq!(alert.subject.as_deref(), Some("shell"));
		assert_eq!(alert.streak_count, Some(3));
		assert_eq!((alert.started_at, alert.detected_at), (at(1), at(3)));
		assert!(!alert.may_act && !alert.acknowledged);
	}
	assert!(ws.attention(peer, at(4)).unwrap().is_empty());
	let waiting = |ws: &WorkspaceState, now| -> Vec<_> {
		let items = ws.attention(requester, now).unwrap();
		items
			.into_iter()
			.map(|item| {
				assert_eq!(item.kind, InboxItemKind::RunAlert);
				assert_eq!((item.task_id, item.run_id), (Some(task), Some(run)));
				assert!(item.summary.contains("3 times") || item.summary.contains("3 tool calls"));
				item.alert_kind.unwrap()
			})
			.collect()
	};
	assert_eq!(waiting(&ws, at(4)).len(), 2);

	let kind = RunAlertKind::RepeatedCall;
	let refusal = ws.acknowledge_run_alert(task, run, kind, peer, at(5));
	assert!(refusal.unwrap_err().is_forbidden());
	let seen_at = ws
		.acknowledge_run_alert(task, run, kind, requester, at(5))
		.unwrap();
	assert_eq!(seen_at, at(5));
	assert_eq!(waiting(&ws, at(6)), [RunAlertKind::ConsecutiveToolFailures]);
	let still = alerts(&ws, at(6));
	assert!(still.iter().find(|a| a.kind == kind).unwrap().acknowledged);
	assert!(still.iter().all(|alert| alert.may_act));

	does(&mut ws, runs[0], call("shell", "ls", "a", "done"), at(7));
	assert!(told(&ws, at(7)).is_empty(), "the Run goes on");
	for second in 8..11 {
		does(
			&mut ws,
			runs[0],
			call("shell", "ls b", "", "done"),
			at(second),
		);
	}
	assert_eq!(waiting(&ws, at(11)), [kind], "it began anew");
	ws.leave(runs[0], Leave::Done, at(12)).unwrap();
	assert!(told(&ws, at(12)).is_empty(), "nobody can help it any more");
}

/// Every gauge of the process sums these up over all Workspaces.
#[test]
fn a_census_tells_how_the_runs_are_doing_and_not_which() {
	let (mut ws, runs) = participants(3, NOW);
	ws.leave(runs[1], Leave::Yield, NOW).unwrap();
	ws.leave(runs[2], Leave::Done, NOW).unwrap();
	let internal = HarnessKind::InternalModel;
	let census = |ws: &WorkspaceState, now| ws.run_census(now).unwrap();
	assert_eq!(
		census(&ws, NOW),
		RunCensus {
			runs: BTreeMap::from([
				((RunCondition::Running, internal), 1),
				((RunCondition::Ready, internal), 1),
			]),
			alerts: BTreeMap::new(),
		}
	);
	let mut late = census(&ws, NOW + STALL_WARNING_AFTER);
	assert_eq!(late.runs[&(RunCondition::Stalled, internal)], 1);
	assert_eq!(late.alerts[&RunAlertKind::RunStalled], 1);
	late.add(&census(&ws, NOW));
	assert_eq!(late.runs[&(RunCondition::Ready, internal)], 2);
}

/// People see no step of its own, and are warned all the same.
#[test]
fn a_call_that_nobody_sees_counts_for_the_alerts() {
	let (mut ws, runs) = participants(1, NOW);
	let at = |seconds| NOW + Duration::seconds(seconds);
	for second in 1..=3 {
		let hidden = ToolStep {
			is_shown: false,
			..call("shell", "cat a", "gone", "failed")
		};
		does(&mut ws, runs[0], hidden, at(second));
	}
	assert!(ws.tasks[&runs[0].task_id].activities.is_empty());
	let shell = Some("shell".to_owned());
	let told: BTreeSet<_> = told(&ws, at(3)).into_iter().collect();
	assert_eq!(
		told,
		BTreeSet::from([
			(RunAlertKind::RepeatedCall, shell.clone()),
			(RunAlertKind::ConsecutiveToolFailures, shell)
		])
	);
	let mut census = ws.run_census(at(3)).unwrap();
	census.add(&census.clone());
	assert_eq!(census.alerts[&RunAlertKind::RepeatedCall], 2);
}

/// Somebody is asked already what became of the call, so its Run is not told of
/// a second time.
#[test]
fn a_run_behind_a_call_with_an_unknown_end_is_not_overdue() {
	let (mut ws, runs) = participants(1, NOW);
	let (auth, person) = (runs[0], ws.tenant.owner_identity_id);
	let operation = asks_to_send(&mut ws, auth);
	let state = &ws.tasks[&auth.task_id];
	let (consent, asked) = (state.consents[0].id, state.operations[0].call());
	ws.decide_consent(person, auth.task_id, consent, &asked, true, NOW)
		.unwrap();
	assert!(matches!(
		ws.dispatch_external(auth, operation, CallEffect::Changes, NOW)
			.unwrap(),
		crate::external_operations::DispatchDecision::Send(_)
	));
	ws.wait_external(auth, operation, NOW).unwrap();
	assert!(told(&ws, NOW + OVERDUE).is_empty());
	assert!(matches!(
		ws.approvals(person).unwrap()[..],
		[crate::external_operations::Approval::Reconcile(_)]
	));
}

fn is_external(ws: &mut WorkspaceState, auth: RunAuthority) {
	let engine = aidash_domain::AgentEngine::ExternalAcp {
		harness: aidash_domain::external_agent::Harness::ClaudeCode,
		model: None,
		connection_id: None,
	};
	let state = ws.task_mut(auth.task_id).unwrap();
	state.keep(auth.run_id, "engine", &engine).unwrap();
}

/// Each call counts once, and the wait for a model only where no gateway measured it.
#[rstest]
#[case::signed_in_with_a_plan(false, &[Duration::seconds(4)])]
#[case::through_the_gateway(true, &[])]
fn a_harness_is_counted_by_its_calls_and_replies(
	#[case] is_metered: bool,
	#[case] expected: &[Duration],
) {
	let (mut ws, runs) = participants(1, NOW);
	is_external(&mut ws, runs[0]);
	let at = |seconds| NOW + Duration::seconds(seconds);
	let turn = calls_model(&mut ws, runs[0], NOW);
	let started = NewActivity {
		kind: RunActivityKind::AcpTurnStarted,
		payload: Map::from_iter([("operation_id".into(), json!(turn))]),
		..call("claude_code", "", "", "").activity
	};
	ws.record_activity(runs[0].task_id, runs[0].run_id, started)
		.unwrap();
	assert!(ws.is_whole_turn(&ws.reservations[&turn]).unwrap());
	if is_metered {
		let request = calls_model(&mut ws, runs[0], at(1));
		assert!(!ws.is_whole_turn(&ws.reservations[&request]).unwrap());
	}
	let mut tell = |id: &str, status: &str, second| {
		let mut step = call("Bash", "ls", "", status);
		step.activity
			.payload
			.insert("kind".into(), json!("execute"));
		let id = id.to_owned();
		step.news = Some(if status == "in_progress" {
			CallNews::Opened { id }
		} else {
			let failed = status == "failed";
			let outcome = CallOutcome::new("Bash", &json!("ls"), &json!(""), failed);
			CallNews::Closed {
				id,
				outcome: Some(outcome),
			}
		});
		does(&mut ws, runs[0], step, at(second));
	};
	tell("a", "in_progress", 30);
	tell("a", "failed", 31);
	tell("b", "in_progress", 35);
	tell("b", "completed", 40);

	let harness = HarnessKind::ClaudeCode;
	let state = &ws.tasks[&runs[0].task_id];
	let counted = |failed| CountedCall {
		harness,
		kind: ToolKind::Execute,
		failed,
	};
	assert_eq!(state.counted_calls, [counted(true), counted(false)]);
	let took: Vec<_> = state.counted_replies.iter().map(|r| r.took).collect();
	assert_eq!(took, expected);
}

#[test]
fn a_stopped_run_leaves_its_work_to_the_others() {
	let (mut ws, runs) = participants(2, NOW);
	let (task, run) = (runs[0].task_id, runs[0].run_id);
	let requester = ws.tenant.owner_identity_id;
	let peer = add_person(&mut ws, aidash_domain::TenantRole::Member, NOW);
	assert!(ws.stop_run(task, run, peer, NOW).is_err());
	assert!(ws.admit(runs[0], NOW).is_ok());

	ws.stop_run(task, run, requester, NOW).unwrap();
	assert_eq!(ws.tasks[&task].runs[&run].phase, RunPhase::Stopped);
	assert!(ws.admit(runs[0], NOW).is_err());
	assert!(ws.admit(runs[1], NOW).is_ok());
	assert!(ws.tasks[&task].task.status.is_open());
	ws.stop_run(task, run, requester, NOW).unwrap();

	ws.leave(runs[1], Leave::Retire, NOW).unwrap();
	assert!(matches!(
		ws.stop_run(task, runs[1].run_id, requester, NOW),
		Err(Error::Conflict(words)) if words.contains("already ended")
	));
	let nobody = Uuid::new_v4().into();
	assert!(matches!(
		ws.stop_run(task, nobody, requester, NOW),
		Err(Error::NotFound(_))
	));
}

#[test]
fn a_participant_starts_over_as_a_new_run_of_the_same_agent() {
	let (mut ws, runs) = participants(1, NOW);
	let (task, former) = (runs[0].task_id, runs[0].run_id);
	let requester = ws.tenant.owner_identity_id;
	ws.task_mut(task)
		.unwrap()
		.keep(former, "engine", &"what it knew")
		.unwrap();
	let next = ws.redo_run(task, former, requester, NOW).unwrap();
	let state = &ws.tasks[&task];
	assert_ne!(next, former);
	assert_eq!(state.runs[&former].phase, RunPhase::Stopped);
	let run = &state.runs[&next];
	assert_eq!(run.phase, RunPhase::Ready);
	assert_eq!(run.role_kind, RunKind::Participant);
	assert_eq!(run.agent(), state.runs[&former].agent());
	assert_eq!(state.kept::<String>(next, "engine").unwrap(), None);
	assert!(
		state.task.status.is_open(),
		"the Task does not end for want of a participant in between"
	);
	let auth = ws
		.acquire(task, next, "worker", Duration::hours(1), NOW)
		.unwrap();
	assert!(matches!(
		ws.redo_run(task, former, requester, NOW),
		Err(Error::Domain(aidash_domain::Error::Conflict(words))) if words.contains("already ended")
	));

	ws.submit(auth, submit("draft"), NOW).unwrap();
	let judge = judge(&mut ws, task).run_id;
	assert!(matches!(
		ws.redo_run(task, judge, requester, NOW),
		Err(Error::Domain(aidash_domain::Error::Invalid(words))) if words.contains("Participant")
	));
	ws.stop_task(task, requester, NOW).unwrap();
	let refusal = ws.redo_run(task, next, requester, NOW).unwrap_err();
	assert!(matches!(refusal, Error::ToolRefused(_)), "the Task is over");
}

#[test]
fn a_step_keeps_its_words_and_loses_only_the_secret() {
	let (mut ws, runs) = participants(1, NOW);
	let mut step = call(
		"shell",
		"curl -H 'Authorization: Bearer abc.def' https://a.example",
		"API_KEY=hunter2 is wrong",
		"failed",
	);
	let command = json!("deploy --token sk-abcdefghijklmnop1234 --env test");
	step.activity
		.payload
		.insert("command_preview".into(), command);
	does(&mut ws, runs[0], step, NOW);
	let state = &ws.tasks[&runs[0].task_id];
	let shown = &state.activities[0];
	assert_eq!(shown.label, "shell");
	assert_eq!(shown.status.as_deref(), Some("failed"));
	assert_eq!(
		Value::Object(shown.payload.clone()),
		json!({
			"tool_name": "shell",
			"command_preview": "deploy --token [REDACTED] --env test",
			"has_content": true,
		})
	);
	let kept = &state.activity_contents[0];
	assert_eq!(kept.activity_id, shown.id);
	assert_eq!(
		kept.output_text.as_deref(),
		Some("API_KEY=[REDACTED] is wrong")
	);
	let input = kept.input_text.as_deref().unwrap();
	assert!(input.contains("https://a.example") && !input.contains("abc.def"));
}

/// The harness of an External Agent tells about one call in several records.
#[test]
fn what_a_harness_tells_later_goes_to_the_call() {
	let (mut ws, runs) = participants(1, NOW);
	let news = |update: bool, shown: bool, content: NewContent| {
		let mut step = call("Edit", "", "", "in_progress");
		if update {
			step.activity.kind = RunActivityKind::ToolUpdate;
		}
		step.content = NewContent {
			tool_call_id: Some("one".into()),
			is_update: update,
			..content
		};
		step.news = None;
		step.is_shown = shown;
		step
	};
	let text = |text: &str| Some(text.to_owned());
	does(
		&mut ws,
		runs[0],
		news(false, true, NewContent::default()),
		NOW,
	);
	let has_content = |ws: &WorkspaceState| {
		ws.tasks[&runs[0].task_id].activities[0].payload["has_content"].clone()
	};
	assert_eq!(has_content(&ws), json!(false));
	let input = NewContent {
		input: text("a.rs"),
		..NewContent::default()
	};
	does(&mut ws, runs[0], news(true, true, input), NOW);
	let output = NewContent {
		output: text("done"),
		..NewContent::default()
	};
	does(&mut ws, runs[0], news(true, false, output), NOW);

	let state = &ws.tasks[&runs[0].task_id];
	assert_eq!(state.activities.len(), 2, "the last one brings only output");
	let [kept] = &state.activity_contents[..] else {
		panic!("one call has one row: {:?}", state.activity_contents);
	};
	assert_eq!(kept.activity_id, state.activities[0].id);
	assert_eq!(kept.input_text.as_deref(), Some("a.rs"));
	assert_eq!(kept.output_text.as_deref(), Some("done"));
	assert_eq!(has_content(&ws), json!(true));
}

/// An Artifact that `auth` published and a File that its requester uploaded.
async fn shares(
	outside: &mut OutsideTx,
	ws: &mut WorkspaceState,
	auth: RunAuthority,
) -> (ArtifactVersionRef, FileId) {
	let requester = ws.tenant.owner_identity_id;
	let artifact = NewArtifact {
		id: Uuid::new_v4().into(),
		name: "report.txt".into(),
		sha256: "a".repeat(64),
		size_bytes: 12,
		storage_key: "report".into(),
		media_type: "text/plain".into(),
		input_version: None,
		completed_range: None,
		files_manifest: None,
	};
	let version = ws.publish(auth, artifact, None, NOW).unwrap().reference();
	let upload = NewUpload {
		file_name: "book.md".into(),
		media_type: "text/markdown".into(),
		total_bytes: 3,
		expires_at: NOW + Duration::hours(1),
	};
	let upload = ws.create_upload(requester, upload, NOW).unwrap();
	let store = std::sync::Arc::new(crate::ports::blob_store::memory::MemoryBlobStore::default());
	let patch = ws
		.begin_patch(requester, upload, 0, Duration::minutes(1), NOW)
		.unwrap()
		.store(outside, store, Box::pin(&b"abc"[..]))
		.await
		.unwrap();
	ws.finish_patch(&patch, NOW).unwrap();
	let file = ws
		.publish_file(requester, upload, "book.md", None, NOW)
		.unwrap();
	(version, file.id)
}

/// The outputs that are kept of the steps of a Task.
fn outputs(ws: &WorkspaceState, auth: RunAuthority) -> Vec<String> {
	ws.tasks[&auth.task_id]
		.activity_contents
		.iter()
		.filter_map(|content| content.output_text.clone())
		.collect()
}

#[tokio::test]
async fn nothing_is_kept_of_what_is_withdrawn_or_deleted() {
	OutsideTx::test_root(async |outside| {
		let (mut ws, runs) = participants(1, NOW);
		let auth = runs[0];
		let requester = ws.tenant.owner_identity_id;
		let (version, file) = shares(outside, &mut ws, auth).await;
		let reads = |ws: &mut WorkspaceState| {
			let report = SharedSource::Artifact(version);
			let book = SharedSource::File(file);
			let unknown = SharedSource::File(Uuid::new_v4().into());
			for (text, sources) in [
				("the report", vec![report]),
				("the book", vec![book, unknown]),
				("both", vec![report, book]),
				("neither", vec![unknown]),
			] {
				let mut step = call("shell", "{}", text, "done");
				step.content.sources = sources.into_iter().collect();
				does(ws, auth, step, NOW);
			}
		};
		let kept = |ws: &WorkspaceState| outputs(ws, auth);
		reads(&mut ws);
		assert_eq!(kept(&ws), ["the report", "the book", "both", "neither"]);
		ws.withdraw_artifact(auth.task_id, requester, version, NOW)
			.unwrap();
		assert_eq!(kept(&ws), ["the book", "neither"]);
		ws.delete_file(requester, file, NOW).unwrap();
		assert_eq!(kept(&ws), ["neither"]);
		reads(&mut ws);
		assert_eq!(
			kept(&ws),
			["neither", "neither"],
			"a late report brings nothing back"
		);
		let steps = &ws.tasks[&auth.task_id].activities;
		assert_eq!(
			steps[4].payload["has_content"], true,
			"people read that it was withdrawn"
		);
	})
	.await;
}

/// A command reads a copy under any name, so nothing but the import tells what it can print.
#[tokio::test]
async fn an_output_goes_with_every_copy_that_the_run_had() {
	OutsideTx::test_root(async |outside| {
		let (mut ws, runs) = participants(2, NOW);
		let (reader, other) = (runs[0], runs[1]);
		let requester = ws.tenant.owner_identity_id;
		let (version, file) = shares(outside, &mut ws, reader).await;
		let imports = |ws: &mut WorkspaceState, auth, source: Value, status| {
			let mut step = call("file_import", "{}", "imported", status);
			let source = source.as_object().unwrap().clone();
			step.activity.payload.extend(source);
			does(ws, auth, step, NOW);
		};
		let prints = |ws: &mut WorkspaceState, auth, text: &str, kind| {
			let mut step = call("shell", "cat *", text, "done");
			step.activity.kind = kind;
			does(ws, auth, step, NOW);
		};
		let tool = RunActivityKind::ToolCall;
		// A call that names both gets the Artifact.
		let report = json!({
			"file_id": "none", "artifact_id": version.artifact_id, "version": version.version,
		});
		prints(&mut ws, reader, "before", tool);
		imports(&mut ws, reader, json!({"file_id": file}), "done");
		imports(&mut ws, other, json!({"file_id": file}), "failed");
		imports(&mut ws, other, report, "done");
		prints(&mut ws, reader, "the book", tool);
		prints(&mut ws, reader, "a word", RunActivityKind::CoordinationCall);
		prints(&mut ws, other, "the report", tool);

		ws.delete_file(requester, file, NOW).unwrap();
		prints(&mut ws, reader, "the copy", tool);
		prints(&mut ws, other, "the report again", tool);
		let kept = outputs(&ws, reader);
		assert_eq!(
			kept.iter()
				.filter(|text| *text != "imported")
				.collect::<Vec<_>>(),
			["before", "a word", "the report", "the report again"]
		);
		ws.withdraw_artifact(reader.task_id, requester, version, NOW)
			.unwrap();
		let kept = outputs(&ws, reader);
		assert!(!kept.iter().any(|text| text.contains("report")), "{kept:?}");
	})
	.await;
}

/// Whether a Run that only read a version can print it later without naming it.
#[rstest]
#[case::from_a_file_of_its_harness(true, &["before"])]
#[case::from_nowhere_but_its_model(false, &["before", "after", "much later"])]
#[tokio::test]
async fn an_output_stays_when_a_run_never_had_a_copy(
	#[case] has_harness: bool,
	#[case] expected: &[&str],
) {
	OutsideTx::test_root(async |outside| {
		let (mut ws, runs) = participants(1, NOW);
		let auth = runs[0];
		let requester = ws.tenant.owner_identity_id;
		let (version, _) = shares(outside, &mut ws, auth).await;
		if has_harness {
			is_external(&mut ws, auth);
		}
		let prints = |ws: &mut WorkspaceState, text: &str| {
			does(ws, auth, call("shell", "ls", text, "done"), NOW);
		};
		prints(&mut ws, "before");
		let mut read = call("file_read", "{}", "the report", "done");
		read.activity.kind = RunActivityKind::SourceRead;
		let named = json!({"artifact_id": version.artifact_id, "version": version.version});
		read.activity
			.payload
			.extend(named.as_object().unwrap().clone());
		read.content.sources.insert(SharedSource::Artifact(version));
		does(&mut ws, auth, read, NOW);
		prints(&mut ws, "after");
		ws.withdraw_artifact(auth.task_id, requester, version, NOW)
			.unwrap();
		prints(&mut ws, "much later");
		assert_eq!(outputs(&ws, auth), expected);
	})
	.await;
}

#[test]
fn a_subscription_run_waiting_for_sign_in_reports_account_sign_in_detail() {
	let (mut ws, runs) = participants(1, NOW);
	let auth = runs[0];
	ws.isolation = aidash_domain::external_agent::IsolationFacts {
		has_gateway: true,
		has_delegated_sandbox: true,
	};
	let agent = ws
		.task(auth.task_id)
		.unwrap()
		.run(auth.run_id)
		.unwrap()
		.agent();
	Arc::make_mut(&mut ws.registry)
		.agents
		.get_mut(&agent)
		.unwrap()
		.definition
		.engine = AgentEngine::ExternalAcp {
		harness: aidash_domain::external_agent::Harness::ClaudeCode,
		model: None,
		connection_id: None,
	};
	ws.wait_operation(auth, format!("model_unbound:{}", auth.run_id), NOW)
		.unwrap();
	let details = ws.wait_details(auth.task_id, NOW).unwrap();
	assert_eq!(
		details.get(&auth.run_id).copied(),
		Some(RunWaitDetail::AccountSignIn)
	);
}
