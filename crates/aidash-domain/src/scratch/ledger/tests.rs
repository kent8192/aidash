use super::*;
use CheckpointPurpose::{Periodic, Release, Step};
use chrono::TimeDelta;
use rstest::rstest;

fn at(seconds: i64) -> DateTime<Utc> {
	DateTime::UNIX_EPOCH + TimeDelta::seconds(seconds)
}

fn record(
	name: u8,
	purpose: CheckpointPurpose,
	through_step: u64,
	files: char,
) -> CheckpointRecord {
	CheckpointRecord {
		id: Uuid::from_u128(name.into()),
		purpose,
		through_step,
		generation: ExecutionGeneration::FIRST,
		sha256: files.to_string().repeat(64),
		bytes: 10,
		archive: StoredArchive {
			sha256: files.to_string().repeat(64),
			size: 5,
			generation: name.into(),
		},
		saved_at: at(name.into()),
		excluded: Vec::new(),
		excluded_more: 0,
		image_digest: None,
	}
}

fn ledger(records: &[CheckpointRecord]) -> CheckpointLedger {
	let mut ledger = CheckpointLedger::default();
	for record in records {
		ledger.stage(record.archive.clone(), &[]);
		ledger.commit(record.clone());
	}
	ledger
}

fn names(ledger: &CheckpointLedger) -> Vec<u128> {
	ledger.records().iter().map(|r| r.id.as_u128()).collect()
}

fn loose(ledger: &CheckpointLedger) -> Vec<i64> {
	ledger.loose().iter().map(|a| a.generation).collect()
}

#[rstest]
#[case::the_two_newest(&[(1, Step, 'a'), (2, Step, 'b'), (3, Step, 'c')], &[3, 2], &[1])]
#[case::a_periodic_one_keeps_the_last_step(&[(1, Step, 'a'), (2, Step, 'b'), (3, Periodic, 'c')], &[3, 2], &[1])]
#[case::periodic_ones_replace_each_other(&[(1, Step, 'a'), (2, Periodic, 'b'), (3, Periodic, 'c')], &[3, 1], &[2])]
#[case::a_step_after_a_periodic_one(&[(1, Step, 'a'), (2, Periodic, 'b'), (3, Release, 'c')], &[3, 2], &[1])]
#[case::only_periodic_ones(&[(1, Periodic, 'a'), (2, Periodic, 'b'), (3, Periodic, 'c')], &[3, 2], &[1])]
#[case::equal_contents_count_once(&[(1, Step, 'a'), (2, Step, 'b'), (3, Step, 'b')], &[3, 1], &[2])]
#[case::the_files_of_the_older_one_again(&[(1, Step, 'a'), (2, Step, 'b'), (3, Step, 'a')], &[3, 2], &[1])]
fn two_checkpoints_with_distinct_contents_are_kept(
	#[case] saved: &[(u8, CheckpointPurpose, char)],
	#[case] kept: &[u128],
	#[case] garbage: &[i64],
) {
	let records: Vec<_> = saved
		.iter()
		.map(|(name, purpose, files)| record(*name, *purpose, (*name).into(), *files))
		.collect();
	let ledger = ledger(&records);
	assert_eq!(names(&ledger), kept);
	assert_eq!(loose(&ledger), garbage);
	assert_eq!(ledger.objects().count(), saved.len());
}

#[test]
fn a_periodic_save_of_unchanged_files_does_not_take_a_step_away() {
	let mut saved = ledger(&[record(1, Step, 4, 'a')]);
	saved.commit(record(2, Periodic, 3, 'a'));
	let newest = saved.newest().unwrap();
	assert_eq!((newest.purpose, newest.through_step), (Step, 4));
	assert_eq!(newest.saved_at, at(2));
	// An unchanged save can also go on with the stored object.
	let again = CheckpointRecord {
		through_step: 5,
		..newest.clone()
	};
	let objects = saved.objects().count();
	saved.commit(again);
	assert_eq!(saved.newest().unwrap().through_step, 5);
	assert_eq!(saved.objects().count(), objects);
}

#[test]
fn an_upload_is_named_until_it_is_committed_or_deleted() {
	let mut saved = ledger(&[record(1, Step, 1, 'a')]);
	let lost = record(2, Step, 2, 'b').archive;
	saved.stage(lost.clone(), &[]);
	assert_eq!(loose(&saved), [2]);
	let next = record(3, Step, 2, 'b');
	saved.stage(next.archive.clone(), &[lost]);
	assert_eq!(loose(&saved), [3]);
	saved.commit(next);
	assert!(loose(&saved).is_empty());
	let stored: CheckpointLedger =
		serde_json::from_value(serde_json::to_value(&saved).unwrap()).unwrap();
	assert_eq!(stored, saved);
}

#[test]
fn a_failure_is_told_once_for_each_reason_until_a_save_succeeds() {
	let mut saved = ledger(&[record(1, Step, 1, 'a')]);
	assert_eq!(saved.tell(), None);
	saved.fail(SaveFailureKind::Storage, Step, false, at(10));
	assert!(!saved.failure().unwrap().needs_attention());
	assert_eq!(saved.failure().unwrap().retrying_since, None);
	assert_eq!(saved.tell(), Some(SaveFailureKind::Storage));
	saved.fail(SaveFailureKind::Storage, Release, false, at(20));
	assert_eq!(saved.failure().unwrap().retrying_since, Some(at(20)));
	assert_eq!(saved.tell(), None);
	saved.fail(SaveFailureKind::Storage, Release, false, at(25));
	assert_eq!(saved.failure().unwrap().retrying_since, Some(at(20)));
	saved.fail(SaveFailureKind::Storage, Release, true, at(30));
	let failure = saved.failure().unwrap();
	assert!(failure.needs_attention());
	assert_eq!(failure.retrying_since, None);
	assert_eq!((failure.first_at, failure.last_at), (at(10), at(30)));
	let rules = SaveFailureKind::InvalidRules { line: Some(3) };
	saved.fail(rules.clone(), Step, false, at(40));
	let failure = saved.failure().unwrap();
	assert!(failure.needs_attention());
	// The changes have been unsaved since the first failure, whatever its reason.
	assert_eq!(failure.first_at, at(10));
	assert!(rules.advice().contains("Line 3"));
	assert_eq!(saved.tell(), Some(rules));
	let stored: CheckpointLedger =
		serde_json::from_value(serde_json::to_value(&saved).unwrap()).unwrap();
	assert_eq!(stored, saved);
	saved.commit(record(2, Step, 2, 'b'));
	assert_eq!(saved.failure(), None);
}

#[test]
fn a_recovery_drops_damaged_records_and_reports_what_can_be_missing() {
	let mut saved = ledger(&[record(1, Step, 1, 'a'), record(2, Step, 2, 'b')]);
	let whole = saved.clone().recover(Some(Uuid::from_u128(2)), 2, at(9));
	let whole = whole.unwrap();
	assert!(!whole.may_have_lost_changes());
	assert!(
		!whole
			.summary(RunKind::Participant)
			.contains("may be missing")
	);

	let report = saved.recover(Some(Uuid::from_u128(1)), 2, at(9)).unwrap();
	assert!(report.fallback_used && report.has_gap());
	assert!(
		report
			.summary(RunKind::Participant)
			.contains("failed verification")
	);
	assert_eq!(saved.recovery(), Some(&report));
	assert_eq!((names(&saved), loose(&saved)), (vec![1], vec![2]));

	let empty = saved.recover(None, 2, at(9)).unwrap();
	assert!(empty.checkpoint.is_none() && empty.has_gap());
	assert!(empty.summary(RunKind::Participant).contains("is empty"));
	assert!(names(&saved).is_empty());

	assert_eq!(CheckpointLedger::default().recover(None, 0, at(9)), None);
}

#[test]
fn a_periodic_copy_and_a_failed_save_are_possible_losses() {
	let mut copy = record(1, Periodic, 2, 'a');
	copy.excluded = (0..12).map(|index| format!("d{index}/")).collect();
	copy.excluded_more = 3;
	let mut saved = ledger(&[copy]);
	let id = saved.newest().map(|record| record.id);
	let report = saved.recover(id, 2, at(9)).unwrap();
	assert!(!report.has_gap() && report.may_have_lost_changes());
	let words = report.summary(RunKind::Participant);
	assert!(words.contains("d9/ and 5 more."), "{words}");
	assert!(words.contains("ask with human_request first"), "{words}");
	assert!(words.chars().count() <= MAX_SUMMARY_CHARS, "{words}");
	let judge_words = report.summary(RunKind::GoalJudge);
	assert!(
		judge_words.contains("state it in your verdict"),
		"{judge_words}"
	);

	saved.fail(
		SaveFailureKind::InvalidRules { line: Some(4) },
		Step,
		false,
		at(10),
	);
	let report = saved.recover(id, 2, at(11)).unwrap();
	let words = report.summary(RunKind::Participant);
	assert!(
		report.has_gap() && words.contains("Line 4 of /.archiveignore"),
		"{words}"
	);
	assert!(words.chars().count() <= MAX_SUMMARY_CHARS, "{words}");
	assert_eq!(saved.failure(), None);
}

#[test]
fn periodic_revert_preserves_the_last_whole_step_and_long_summaries_stay_bounded() {
	// Step(A) -> Periodic(B) -> Periodic(A) -> Periodic(C) must retain Step(A)'s contents & purpose.
	let mut saved = ledger(&[
		record(1, Step, 1, 'a'),
		record(2, Periodic, 1, 'b'),
		record(3, Periodic, 1, 'a'),
	]);
	assert_eq!(saved.newest().unwrap().purpose, Step);
	saved.stage(record(4, Periodic, 1, 'c').archive, &[]);
	saved.commit(record(4, Periodic, 1, 'c'));
	assert_eq!(names(&saved), [4, 3]);
	assert_eq!(saved.records()[1].purpose, Step);

	// Quota byte changes do not re-tell the Agent, while a new failure cause resets attention_at.
	saved.fail(
		SaveFailureKind::QuotaExceeded {
			bytes: 2000,
			limit: 1024,
			largest: vec![("big".into(), 2000)],
		},
		Step,
		false,
		at(10),
	);
	assert_eq!(saved.failure().unwrap().attention_at, Some(at(10)));
	assert!(saved.tell().is_some());
	saved.fail(
		SaveFailureKind::QuotaExceeded {
			bytes: 2001,
			limit: 1024,
			largest: vec![("big".into(), 2001)],
		},
		Step,
		false,
		at(20),
	);
	assert_eq!(saved.tell(), None);
	assert_eq!(saved.failure().unwrap().attention_at, Some(at(10)));
	saved.fail(
		SaveFailureKind::InvalidRules { line: Some(2) },
		Step,
		false,
		at(30),
	);
	assert_eq!(saved.failure().unwrap().first_at, at(10));
	assert_eq!(saved.failure().unwrap().attention_at, Some(at(30)));
	assert!(saved.tell().is_some());

	// Even very long excluded paths stay within MAX_SUMMARY_CHARS.
	let mut huge = record(5, Periodic, 2, 'd');
	huge.excluded = (0..50)
		.map(|i| format!("{}/dir-{i}/", "x".repeat(80)))
		.collect();
	huge.excluded_more = 10;
	let mut long = ledger(&[huge]);
	let id = long.newest().map(|r| r.id);
	long.fail(
		SaveFailureKind::QuotaExceeded {
			bytes: 9_999_999,
			limit: 1024,
			largest: (0..5)
				.map(|i| (format!("{}/f{i}", "y".repeat(60)), 1000))
				.collect(),
		},
		Release,
		true,
		at(40),
	);
	let report = long.recover(id, 3, at(41)).unwrap();
	let summary = report.summary(RunKind::Participant);
	assert!(
		summary.chars().count() <= MAX_SUMMARY_CHARS,
		"len={}",
		summary.chars().count()
	);
}
