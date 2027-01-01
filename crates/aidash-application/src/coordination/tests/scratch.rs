//! Which copies of a Scratch Space a Run keeps the names of.
use super::*;
use aidash_domain::{
	CheckpointPurpose, CheckpointRecord, RunAlertKind, SaveFailureKind, StoredArchive,
};

fn record(auth: RunAuthority, step: u64, files: char) -> CheckpointRecord {
	let sha256 = files.to_string().repeat(64);
	CheckpointRecord {
		id: Uuid::new_v4(),
		purpose: CheckpointPurpose::Step,
		through_step: step,
		generation: auth.generation,
		archive: StoredArchive {
			sha256: sha256.clone(),
			size: 1,
			generation: 2,
		},
		sha256,
		bytes: 1,
		saved_at: NOW,
		excluded: Vec::new(),
		excluded_more: 0,
	}
}

fn run(ws: &WorkspaceState, auth: RunAuthority) -> &aidash_domain::TaskRun {
	ws.task(auth.task_id).unwrap().run(auth.run_id).unwrap()
}

#[test]
fn a_run_commits_and_recovers_its_checkpoints_under_its_own_lease() {
	let (mut ws, runs) = participants(1, NOW);
	let auth = runs[0];
	let (old, newest) = (record(auth, 1, 'a'), record(auth, 2, 'b'));
	for record in [&old, &newest] {
		ws.stage_checkpoint(auth, record.archive.clone(), &[], NOW)
			.unwrap();
		ws.commit_checkpoint(auth, record.clone(), NOW).unwrap();
	}
	assert_eq!(run(&ws, auth).scratch_checkpoint_id, Some(newest.id));

	let stale = RunAuthority {
		generation: auth.generation.next().unwrap(),
		..auth
	};
	assert!(ws.commit_checkpoint(stale, old.clone(), NOW).is_err());
	assert!(
		ws.commit_checkpoint(auth, record(stale, 3, 'c'), NOW)
			.is_err()
	);
	assert!(ws.recover_scratch(stale, None, 2, NOW).is_err());
	assert!(
		ws.checkpoint_failed(
			stale,
			SaveFailureKind::Storage,
			CheckpointPurpose::Step,
			false,
			NOW
		)
		.is_err()
	);
	// Storage cannot have verified what the Run does not name.
	let unknown = Some(Uuid::new_v4());
	assert!(ws.clone().recover_scratch(auth, unknown, 2, NOW).is_err());

	// The newest one is damaged now.
	let report = ws.recover_scratch(auth, Some(old.id), 2, NOW).unwrap();
	assert!(report.unwrap().fallback_used);
	assert_eq!(run(&ws, auth).scratch_checkpoint_id, Some(old.id));
	assert!(run(&ws, auth).scratch_gap_detected);

	let task = ws.task_mut(auth.task_id).unwrap();
	assert!(task.forget_scratch(auth.run_id));
	assert!(!task.forget_scratch(auth.run_id));
	assert!(task.scratch_ledger(auth.run_id).unwrap().is_empty());
	assert_eq!(ws.recover_scratch(auth, None, 0, NOW).unwrap(), None);
	assert!(!run(&ws, auth).scratch_gap_detected);
}

#[test]
fn people_hear_at_once_of_a_save_that_waiting_cannot_cure() {
	let (mut ws, runs) = participants(1, NOW);
	let auth = runs[0];
	let owner = ws.tenant.owner_identity_id;
	let alerts = |ws: &WorkspaceState| {
		let alerts = ws.run_alerts(owner, NOW).unwrap();
		let unsaved = |alert: &aidash_domain::RunAlert| alert.kind == RunAlertKind::ScratchUnsaved;
		alerts
			.into_iter()
			.filter(unsaved)
			.map(|alert| alert.subject)
			.collect::<Vec<_>>()
	};
	let fail = |ws: &mut WorkspaceState, kind, expired| {
		ws.checkpoint_failed(auth, kind, CheckpointPurpose::Release, expired, NOW)
			.unwrap();
	};
	fail(&mut ws, SaveFailureKind::Storage, false);
	assert!(alerts(&ws).is_empty());
	fail(&mut ws, SaveFailureKind::Storage, true);
	assert_eq!(alerts(&ws), [Some("storage".to_owned())]);
	let rules = SaveFailureKind::InvalidRules { line: Some(1) };
	fail(&mut ws, rules.clone(), false);
	assert_eq!(alerts(&ws), [Some("invalid_rules".to_owned())]);
	assert_eq!(ws.tell_checkpoint_failure(auth, NOW).unwrap(), Some(rules));
	assert_eq!(ws.tell_checkpoint_failure(auth, NOW).unwrap(), None);

	// Acknowledging one failure cause does not hide a different cause that occurs later.
	let t1 = NOW + chrono::Duration::seconds(5);
	ws.acknowledge_run_alert(
		auth.task_id,
		auth.run_id,
		RunAlertKind::ScratchUnsaved,
		owner,
		t1,
	)
	.unwrap();
	let acked = ws.run_alerts(owner, t1).unwrap();
	assert!(
		acked
			.iter()
			.any(|a| a.kind == RunAlertKind::ScratchUnsaved && a.acknowledged)
	);
	let t2 = NOW + chrono::Duration::seconds(10);
	ws.checkpoint_failed(
		auth,
		SaveFailureKind::QuotaExceeded {
			bytes: 2048,
			limit: 1024,
			largest: vec![("big".into(), 2048)],
		},
		CheckpointPurpose::Step,
		false,
		t2,
	)
	.unwrap();
	let fresh = ws.run_alerts(owner, t2).unwrap();
	let quota_alert = fresh
		.iter()
		.find(|a| a.kind == RunAlertKind::ScratchUnsaved)
		.unwrap();
	assert!(!quota_alert.acknowledged);
	assert!(
		quota_alert
			.summary
			.contains("No checkpoint has been saved yet.")
	);

	ws.commit_checkpoint(auth, record(auth, 1, 'a'), NOW)
		.unwrap();
	assert!(alerts(&ws).is_empty());
	let t3 = NOW + chrono::Duration::seconds(20);
	ws.checkpoint_failed(
		auth,
		SaveFailureKind::UnsupportedFile {
			path: "pipe".into(),
		},
		CheckpointPurpose::Step,
		false,
		t3,
	)
	.unwrap();
	let with_saved = ws.run_alerts(owner, t3).unwrap();
	let saved_alert = with_saved
		.iter()
		.find(|a| a.kind == RunAlertKind::ScratchUnsaved)
		.unwrap();
	assert!(
		saved_alert.summary.contains("Last saved at "),
		"{}",
		saved_alert.summary
	);
}
