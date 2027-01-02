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
		image_digest: None,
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

#[test]
fn run_environment_tracks_images_packages_disk_unsaved_and_recovery_details() {
	let (mut ws, leases) = participants(1, NOW);
	let auth = leases[0];

	ws.pin_image(
		auth,
		"https://user:secret@ghcr.io/aidash/base@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa?token=1",
		NOW,
	)
	.unwrap();
	// Re-pinning the same image must not emit a duplicate activity.
	let activities_after_pin = ws.task(auth.task_id).unwrap().activities.len();
	ws.pin_image(
		auth,
		"https://ghcr.io/aidash/base@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
		NOW,
	)
	.unwrap();
	assert_eq!(
		ws.task(auth.task_id).unwrap().activities.len(),
		activities_after_pin
	);
	let env = ws
		.task(auth.task_id)
		.unwrap()
		.environment(auth.run_id)
		.unwrap();
	assert_eq!(
		env.base_image.as_ref().map(|i| i.name.as_str()),
		Some("https://ghcr.io/aidash/base")
	);
	assert_eq!(
		env.base_image.as_ref().and_then(|i| i.digest.as_deref()),
		Some("sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
	);

	// Record 25 OS package changes: recent caps at 20 while full package_events retains all 25.
	let changes: Vec<_> = (0..25)
		.map(|i| aidash_domain::OsPackageChange {
			change: aidash_domain::PackageChangeKind::Installed,
			manager: if i < 20 {
				aidash_domain::OsPackageManager::Dpkg
			} else {
				aidash_domain::OsPackageManager::Apk
			},
			name: format!("pkg-{i}"),
			previous: None,
			version: Some("1.0.0".into()),
			source: Some("deb.debian.org/debian bookworm/main".into()),
			at: NOW,
		})
		.collect();
	ws.record_packages(auth, changes, NOW).unwrap();
	let task = ws.task(auth.task_id).unwrap();
	assert_eq!(task.package_events.len(), 25);
	let env = task.environment(auth.run_id).unwrap();
	assert_eq!(env.os_packages.installed, 25);
	assert_eq!(env.os_packages.recent.len(), 20);
	assert_eq!(env.os_packages.recent[0].name, "pkg-5");

	// Disk usage updates temporary_disk without emitting an activity row.
	let activities_before_disk = ws.task(auth.task_id).unwrap().activities.len();
	ws.record_disk_usage(auth, 8192, 2048, 1 << 20, NOW)
		.unwrap();
	assert_eq!(
		ws.task(auth.task_id).unwrap().activities.len(),
		activities_before_disk
	);
	assert_eq!(
		ws.task(auth.task_id)
			.unwrap()
			.environment(auth.run_id)
			.unwrap()
			.temporary_disk
			.as_ref()
			.map(|d| (d.used_bytes, d.root_bytes)),
		Some((8192, 2048))
	);

	// Unsaved change pins earliest timestamp and clears when a checkpoint commits.
	let t1 = NOW + chrono::Duration::seconds(30);
	let t2 = NOW + chrono::Duration::seconds(60);
	ws.note_unsaved_change(auth, t1).unwrap();
	ws.note_unsaved_change(auth, t2).unwrap();
	assert_eq!(
		ws.task(auth.task_id)
			.unwrap()
			.environment(auth.run_id)
			.unwrap()
			.save
			.unsaved_since,
		Some(t1)
	);

	let mut copy = record(auth, 1, 'a');
	copy.excluded = vec!["node_modules/".into()];
	let quota = 512 << 20;
	ws.commit_checkpoint_with_quota(auth, copy.clone(), quota, t2)
		.unwrap();
	let activities_after_commit = ws.task(auth.task_id).unwrap().activities.len();
	// Committing identical contents emits no duplicate CheckpointSaved activity.
	let mut same = copy.clone();
	same.id = Uuid::new_v4();
	same.purpose = CheckpointPurpose::Periodic;
	ws.commit_checkpoint_with_quota(auth, same.clone(), quota, t2)
		.unwrap();
	assert_eq!(
		ws.task(auth.task_id).unwrap().activities.len(),
		activities_after_commit
	);

	// Enriched recovery populates Pod replacement, image change, package count, and rebuild_needed.
	let t3 = NOW + chrono::Duration::seconds(120);
	ws.leave(auth, aidash_domain::task::Leave::Yield, t3)
		.unwrap();
	let next = ws
		.acquire(
			auth.task_id,
			auth.run_id,
			"w2",
			chrono::Duration::hours(1),
			t3,
		)
		.unwrap();
	let report = ws
		.recover_scratch_with_facts(
			next,
			Some(same.id),
			1,
			true,
			Some("out_of_memory".into()),
			Some("ghcr.io/aidash/base@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into()),
			quota,
			t3,
		)
		.unwrap()
		.unwrap();
	assert!(report.pod_replaced);
	assert_eq!(
		report.pod_replacement_reason.as_deref(),
		Some("out_of_memory")
	);
	assert_eq!(report.os_packages_changed, 25);
	assert!(report.rebuild_needed);

	let details = ws.recovery_details_with_quota(next, quota, t3).unwrap();
	assert_eq!(details.excluded, vec!["node_modules/"]);
	assert_eq!(details.environment.storage.quota_bytes, quota);
	assert!(details.recovery.as_ref().is_some_and(|r| r.rebuild_needed));

	// R2-L2: Deduplicated Periodic checkpoint with same digest keeps Step purpose in environment.
	let t4 = t3 + chrono::Duration::seconds(10);
	let periodic_same = CheckpointRecord {
		id: Uuid::new_v4(),
		purpose: CheckpointPurpose::Periodic,
		through_step: 1,
		generation: next.generation,
		sha256: same.sha256.clone(),
		bytes: same.bytes,
		archive: same.archive.clone(),
		excluded: same.excluded.clone(),
		excluded_more: 0,
		saved_at: t4,
		image_digest: None,
	};
	ws.commit_checkpoint_with_quota(next, periodic_same, quota, t4)
		.unwrap();
	let env_after_periodic = ws
		.task(next.task_id)
		.unwrap()
		.environment(next.run_id)
		.unwrap();
	assert_eq!(
		env_after_periodic.checkpoint.as_ref().unwrap().purpose,
		CheckpointPurpose::Step
	);

	// R2-M7: After committing a newer checkpoint B, a subsequent Pod replacement must
	// construct a fresh RecoveryReport from B instead of cloning A's stale recovery report.
	let t5 = t4 + chrono::Duration::seconds(10);
	let b = CheckpointRecord {
		id: Uuid::new_v4(),
		purpose: CheckpointPurpose::Step,
		through_step: 5,
		generation: next.generation,
		sha256: "b".repeat(64),
		bytes: 8_192,
		archive: StoredArchive {
			sha256: "c".repeat(64),
			generation: 3,
			size: 2_048,
		},
		excluded: vec!["target/".into()],
		excluded_more: 0,
		saved_at: t5,
		image_digest: None,
	};
	ws.commit_checkpoint_with_quota(next, b.clone(), quota, t5)
		.unwrap();
	let (replaced_report, _) = ws
		.note_pod_replaced(
			next,
			"pod_lost".into(),
			"",
			t5 + chrono::Duration::seconds(5),
		)
		.unwrap();
	assert!(replaced_report.pod_replaced);
	assert!(!replaced_report.fallback_used);
	assert_eq!(
		replaced_report.checkpoint.as_ref().unwrap().saved_at,
		b.saved_at
	);
	assert_eq!(
		replaced_report.checkpoint.as_ref().unwrap().excluded,
		vec!["target/"]
	);
}

#[test]
fn recovery_rebuilds_checkpoint_and_storage_on_fallback_or_loss_and_carries_unsaved_since() {
	let t0 = Utc::now();
	let (mut ws, leases) = participants(1, t0);
	let auth = leases[0];
	let quota = 1024 * 1024 * 1024;

	let c1 = CheckpointRecord {
		id: Uuid::new_v4(),
		purpose: CheckpointPurpose::Step,
		through_step: 1,
		generation: auth.generation,
		sha256: "1".repeat(64),
		bytes: 1_000,
		archive: StoredArchive {
			sha256: "a".repeat(64),
			size: 400,
			generation: 2,
		},
		saved_at: t0,
		excluded: Vec::new(),
		excluded_more: 0,
		image_digest: None,
	};
	let t1 = t0 + Duration::minutes(1);
	let c2 = CheckpointRecord {
		id: Uuid::new_v4(),
		purpose: CheckpointPurpose::Step,
		through_step: 2,
		generation: auth.generation,
		sha256: "2".repeat(64),
		bytes: 5_000,
		archive: StoredArchive {
			sha256: "b".repeat(64),
			size: 2_000,
			generation: 3,
		},
		image_digest: None,
		saved_at: t1,
		excluded: Vec::new(),
		excluded_more: 0,
	};
	ws.commit_checkpoint_with_quota(auth, c1.clone(), quota, t0)
		.unwrap();
	ws.commit_checkpoint_with_quota(auth, c2.clone(), quota, t1)
		.unwrap();

	// Mark deferred periodic unsaved change without any save failure (M3).
	let t2 = t1 + Duration::seconds(45);
	ws.note_unsaved_change(auth, t2).unwrap();
	assert_eq!(
		ws.task(auth.task_id)
			.unwrap()
			.environment(auth.run_id)
			.unwrap()
			.save
			.unsaved_since,
		Some(t2)
	);

	// Fallback to c1 (c2 corrupt): env.checkpoint must revert to c1 and storage drop to 400 (M4),
	// while unsaved_since is carried into RecoveryReport (M3).
	ws.leave(auth, Leave::Yield, t2).unwrap();
	let next = ws
		.acquire(
			auth.task_id,
			auth.run_id,
			"w2",
			Duration::minutes(5),
			t2 + Duration::seconds(1),
		)
		.unwrap();
	let report = ws
		.recover_scratch(next, Some(c1.id), 2, t2 + Duration::seconds(2))
		.unwrap()
		.unwrap();
	assert!(report.fallback_used);
	assert!(report.has_gap());
	assert_eq!(report.unsaved_since, Some(t2));
	let env = ws
		.task(next.task_id)
		.unwrap()
		.environment(next.run_id)
		.unwrap();
	assert_eq!(env.checkpoint.as_ref().map(|c| c.saved_at), Some(t0));
	assert_eq!(env.checkpoint.as_ref().map(|c| c.bytes), Some(1_000));
	assert_eq!(env.storage.used_bytes, 400);

	// Lose all checkpoints (intact = None): env.checkpoint becomes None and used_bytes becomes 0 (M4).
	let t3 = t2 + Duration::seconds(10);
	ws.leave(next, Leave::Yield, t3).unwrap();
	let third = ws
		.acquire(
			next.task_id,
			next.run_id,
			"w3",
			Duration::minutes(5),
			t3 + Duration::seconds(1),
		)
		.unwrap();
	let lost = ws
		.recover_scratch(third, None, 2, t3 + Duration::seconds(2))
		.unwrap()
		.unwrap();
	assert!(lost.checkpoint.is_none());
	let env = ws
		.task(third.task_id)
		.unwrap()
		.environment(third.run_id)
		.unwrap();
	assert!(env.checkpoint.is_none());
	assert_eq!(env.storage.used_bytes, 0);

	// Mid-lease Pod replacement updates RecoveryReport and RunEnvironment (M5).
	let t4 = t3 + Duration::seconds(20);
	let (replaced, _) = ws
		.note_pod_replaced(
			third,
			"pod_lost".into(),
			"ghcr.io/aidash/base@sha256:2222",
			t4,
		)
		.unwrap();
	assert!(replaced.pod_replaced);
	assert_eq!(replaced.pod_replacement_reason.as_deref(), Some("pod_lost"));
	let details = ws.recovery_details(third, t4).unwrap();
	assert!(details.recovery.as_ref().is_some_and(|r| r.pod_replaced));
}

#[test]
fn record_pod_packages_is_idempotent_per_observation_id_and_rejects_stale_revisions() {
	let t0 = Utc::now();
	let (mut ws, leases) = participants(1, t0);
	let auth = leases[0];

	let init_obs = Uuid::new_v4();
	let init_baseline = crate::coordination::PodPackageBaseline {
		pod_generation: 1,
		revision: 0,
		last_observation_id: None,
		snapshot_gz_b64: "init".into(),
	};
	let rev1 = ws
		.record_pod_packages(auth, None, init_obs, init_baseline.clone(), Vec::new(), t0)
		.unwrap();
	assert_eq!(rev1, 1);
	// Replaying the initial baseline commit with the same observation_id is a no-op.
	assert_eq!(
		ws.record_pod_packages(auth, None, init_obs, init_baseline, Vec::new(), t0)
			.unwrap(),
		1
	);

	let install_obs = Uuid::new_v4();
	let change = aidash_domain::OsPackageChange {
		change: aidash_domain::PackageChangeKind::Installed,
		manager: aidash_domain::OsPackageManager::Dpkg,
		name: "jq".into(),
		previous: None,
		version: Some("1.7-1".into()),
		source: Some("deb.debian.org/debian bookworm/main".into()),
		at: t0,
	};
	let after_baseline = crate::coordination::PodPackageBaseline {
		pod_generation: 1,
		revision: 0,
		last_observation_id: None,
		snapshot_gz_b64: "after-jq".into(),
	};
	let rev2 = ws
		.record_pod_packages(
			auth,
			Some(rev1),
			install_obs,
			after_baseline.clone(),
			vec![change.clone()],
			t0,
		)
		.unwrap();
	assert_eq!(rev2, 2);
	let activities_after = ws.task(auth.task_id).unwrap().activities.len();
	assert_eq!(ws.task(auth.task_id).unwrap().package_events.len(), 1);
	assert_eq!(
		ws.task(auth.task_id)
			.unwrap()
			.environment(auth.run_id)
			.unwrap()
			.os_packages
			.installed,
		1
	);

	// R3-M4: Retrying the same observation_id after a lost DB commit response must NOT
	// duplicate package_events, activities, or os_packages counters.
	let replayed = ws
		.record_pod_packages(
			auth,
			Some(rev1),
			install_obs,
			after_baseline.clone(),
			vec![change.clone()],
			t0,
		)
		.unwrap();
	assert_eq!(replayed, 2);
	assert_eq!(ws.task(auth.task_id).unwrap().package_events.len(), 1);
	assert_eq!(
		ws.task(auth.task_id).unwrap().activities.len(),
		activities_after
	);
	assert_eq!(
		ws.task(auth.task_id)
			.unwrap()
			.environment(auth.run_id)
			.unwrap()
			.os_packages
			.installed,
		1
	);

	// A different observation_id with stale expected_revision is rejected with Conflict.
	let err = ws
		.record_pod_packages(
			auth,
			Some(rev1),
			Uuid::new_v4(),
			after_baseline,
			vec![change],
			t0,
		)
		.unwrap_err();
	assert!(matches!(err, Error::Conflict(_)));
}

#[test]
fn explicit_stop_grants_settling_authority_and_retains_checkpoint_until_outcome_delivered() {
	use aidash_domain::{RunPhase, SettlingReason, task::Stall};

	let t0 = Utc::now();
	let (mut ws, leases) = participants(1, t0);
	let auth = leases[0];
	let requester = ws.task(auth.task_id).unwrap().task.requester_identity_id;

	// Explicit stop on a Running Run transitions it to Stopped while granting bounded
	// SettlingReason::Stop authority for the final checkpoint.
	ws.stop_task(auth.task_id, requester, t0).unwrap();
	let task = ws.task(auth.task_id).unwrap();
	assert_eq!(task.run(auth.run_id).unwrap().phase, RunPhase::Stopped);
	let settling = task.scratch_settling(auth.run_id).unwrap().unwrap();
	assert_eq!(settling.reason, SettlingReason::Stop);
	assert_eq!(settling.generation, auth.generation);
	assert!(settling.until > t0);

	// Normal execution (admit/participant) is refused, while settling admits checkpoint save
	// and heartbeat reports Stall::Stop.
	assert!(ws.admit(auth, t0 + Duration::seconds(1)).is_err());
	assert!(ws.participant(auth, t0 + Duration::seconds(1)).is_err());
	assert!(ws.admit_settling(auth, t0 + Duration::seconds(1)).is_ok());
	assert_eq!(
		ws.heartbeat(auth, Duration::minutes(1), t0 + Duration::seconds(1))
			.unwrap(),
		Stall::Stop
	);

	// While settling is active, scratch_to_delete is None.
	assert!(
		ws.task(auth.task_id)
			.unwrap()
			.scratch_to_delete(auth.run_id, t0 + Duration::seconds(1))
			.is_none()
	);

	// Final Release checkpoint commits cleanly under settling authority, then leave_settled clears settling.
	let final_copy = record(auth, 3, 'f');
	ws.stage_checkpoint(
		auth,
		final_copy.archive.clone(),
		&[],
		t0 + Duration::seconds(2),
	)
	.unwrap();
	ws.commit_checkpoint(auth, final_copy.clone(), t0 + Duration::seconds(3))
		.unwrap();
	assert!(ws.leave_settled(auth, t0 + Duration::seconds(4)).unwrap());
	assert!(ws.admit_settling(auth, t0 + Duration::seconds(5)).is_err());

	// Even after settling clears, the committed stop checkpoint stays retained until Task outcome delivery.
	let task = ws.task(auth.task_id).unwrap();
	assert_eq!(
		task.run(auth.run_id).unwrap().scratch_checkpoint_id,
		Some(final_copy.id)
	);
	assert_eq!(
		task.scratch_ledger(auth.run_id)
			.unwrap()
			.newest()
			.map(|c| c.id),
		Some(final_copy.id)
	);
	assert!(
		task.scratch_to_delete(auth.run_id, t0 + Duration::seconds(10))
			.is_none(),
		"stop checkpoint must stay retained before mark_delivered"
	);

	// Once the Task outcome is delivered, scratch_to_delete returns the space for purge.
	ws.task_mut(auth.task_id)
		.unwrap()
		.mark_delivered(t0 + Duration::seconds(15))
		.unwrap();
	let purgeable = ws
		.task(auth.task_id)
		.unwrap()
		.scratch_to_delete(auth.run_id, t0 + Duration::seconds(16));
	assert!(
		purgeable.is_some(),
		"stop checkpoint must become purgeable after mark_delivered"
	);
}

#[test]
fn access_revocation_grants_no_stop_settling_and_purges_immediately() {
	use aidash_domain::notice::Interrupt;

	let t0 = Utc::now();
	let (mut ws, leases) = participants(1, t0);
	let auth = leases[0];

	let copy = record(auth, 1, 'a');
	ws.commit_checkpoint(auth, copy, t0).unwrap();

	ws.interrupt(auth, Interrupt::AccessLost, t0 + Duration::seconds(1))
		.unwrap();
	let task = ws.task(auth.task_id).unwrap();
	assert!(task.scratch_settling(auth.run_id).unwrap().is_none());
	assert!(!task.stop_checkpoint_retained(auth.run_id));
	assert!(
		task.run(auth.run_id)
			.unwrap()
			.scratch_checkpoint_id
			.is_none()
	);
	assert!(ws.admit_settling(auth, t0 + Duration::seconds(2)).is_err());
	assert!(
		task.scratch_to_delete(auth.run_id, t0 + Duration::seconds(2))
			.is_some(),
		"access loss must never retain checkpoints"
	);
}

#[test]
fn malware_quarantine_grants_no_stop_settling_and_purges_immediately_on_explicit_stop() {
	let t0 = Utc::now();
	let (mut ws, leases) = participants(1, t0);
	let auth = leases[0];
	let requester = ws.task(auth.task_id).unwrap().task.requester_identity_id;

	let copy = record(auth, 1, 'm');
	ws.commit_checkpoint(auth, copy, t0).unwrap();
	{
		let task = ws.task_mut(auth.task_id).unwrap();
		let mut ledger = task.scratch_ledger(auth.run_id).unwrap();
		ledger.quarantine("malware detected in base image");
		task.keep(auth.run_id, "scratch_ledger", &ledger).unwrap();
	}

	// Explicit stop on a malware-quarantined Run must never grant stop-settling authority
	// or retain the quarantined checkpoint even before mark_delivered (ADR 0295 IM35 + CK15).
	ws.stop_task(auth.task_id, requester, t0 + Duration::seconds(1))
		.unwrap();
	let task = ws.task(auth.task_id).unwrap();
	assert!(task.scratch_settling(auth.run_id).unwrap().is_none());
	assert!(!task.stop_checkpoint_retained(auth.run_id));
	assert!(
		task.run(auth.run_id)
			.unwrap()
			.scratch_checkpoint_id
			.is_none()
	);
	assert!(ws.admit_settling(auth, t0 + Duration::seconds(2)).is_err());
	assert!(
		!ws.begin_stop_settling(auth, t0 + Duration::seconds(2))
			.unwrap()
	);
	assert!(
		ws.task(auth.task_id)
			.unwrap()
			.scratch_to_delete(auth.run_id, t0 + Duration::seconds(2))
			.is_some(),
		"malware-quarantined checkpoints must be purgeable immediately without waiting for delivery"
	);
}
