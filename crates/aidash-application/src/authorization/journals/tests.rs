use super::*;
use aidash_domain::ForbiddenReason;
use aidash_domain::{Event, Message, Task, TaskStatus, Thread};
use async_trait::async_trait;
use chrono::Utc;
use rstest::{fixture, rstest};
use serde_json::json;
fn snapshot() -> ThreadSnapshot {
	ThreadSnapshot {
		next_event_cursor: None,
		partial: false,
		thread: Thread {
			scratch_space_id: uuid::Uuid::nil(),
			node: "brave-otter-k3m9q2xa".parse().unwrap(),
			id: Uuid::from_u128(1),
			title: "thread".into(),
			created_by: "subject".into(),
			revision: 1,
			created_at: Utc::now(),
		},
		tasks: vec![Task {
			id: Uuid::from_u128(7),
			thread_id: Uuid::from_u128(1),
			title: "task".into(),
			description: "task".into(),
			status: TaskStatus::Open,
			goal: None,
			outcome: None,
			outcome_reason: None,
			requirements: json!({}),
			owner: None,
			created_by: "saved".into(),
			dependencies: vec![],
			parent_id: None,
			task_model: None,
			started_by_duty: None,
			revision: 1,
			created_at: Utc::now(),
		}],
		messages: vec![Message {
			causing_event: None,
			dedup_key: None,
			trace_id: None,
			id: Uuid::from_u128(5),
			thread_id: Uuid::from_u128(1),
			sender: "saved".into(),
			content: "saved".into(),
			completion: None,
			idempotency_key: None,
			created_at: Utc::now(),
			run_id: None,
		}],
		events: vec![],
		unconfirmed: vec![],
	}
}
fn event(kind: &str, data: Value) -> Event {
	Event {
		sequence: 1,
		id: Uuid::from_u128(99),
		node: None,
		thread_id: Some(Uuid::from_u128(1)),
		kind: kind.into(),
		data,
		created_at: Utc::now(),
	}
}
fn entry(id: &str, version: &str) -> Entry {
	serde_json::from_value(
		json!({"id":id,"version":version,"kind":"agent","name":{},"description":{}}),
	)
	.unwrap()
}
type LegacyLookup = (Option<Uuid>, Option<String>, Option<String>);
type RecordedSources = (ReadMembership, Uuid, Vec<(String, Uuid)>);
struct Scope {
	run: Option<Uuid>,
	grant: Option<Uuid>,
	calls: Vec<&'static str>,
	legacy: Vec<Uuid>,
	/// The Runs the Thread holds, as `runs_in_thread` reports them.
	thread_runs: Vec<Uuid>,
	lookups: Vec<LegacyLookup>,
	records: Vec<RecordedSources>,
	registry: Vec<(Uuid, Vec<String>, Vec<String>)>,
	fail: Option<&'static str>,
	semantic_failure: Option<Failure>,
	semantic_denied: bool,
	sources: Vec<(Uuid, String, Uuid)>,
	source_checks: Vec<Uuid>,
	run_checks: Vec<Uuid>,
	denied_source: Option<Uuid>,
	denied_run: Option<Uuid>,
	ledger: Option<aidash_domain::provenance::Ledger>,
}
#[fixture]
fn scope() -> Scope {
	Scope {
		run: Some(Uuid::from_u128(42)),
		grant: None,
		calls: vec![],
		legacy: vec![
			Uuid::from_u128(15),
			Uuid::from_u128(14),
			Uuid::from_u128(15),
		],
		thread_runs: vec![],
		lookups: vec![],
		records: vec![],
		registry: vec![],
		fail: None,
		semantic_failure: None,
		semantic_denied: false,
		sources: vec![],
		source_checks: vec![],
		run_checks: vec![],
		denied_source: None,
		denied_run: None,
		ledger: None,
	}
}
impl Scope {
	fn touch(&mut self, call: &'static str) -> Result<()> {
		self.calls.push(call);
		if self.fail == Some(call) {
			Err(Error::Port(Box::new(std::io::Error::other(call))))
		} else {
			Ok(())
		}
	}
}
#[async_trait]
impl ReadJournalScope for Scope {
	fn membership(&self) -> (Option<Uuid>, Option<Uuid>) {
		(self.run, self.grant)
	}
	async fn ledger(&mut self, _run: Uuid) -> Result<aidash_domain::provenance::Ledger> {
		if let Some(ledger) = &self.ledger {
			return Ok(ledger.clone());
		}
		let mut ledger = aidash_domain::provenance::Ledger::default();
		for id in 1_u128..=100 {
			for kind in aidash_domain::provenance::ContentKind::ALL {
				ledger.inputs.insert(
					aidash_domain::provenance::Content::new(kind, Uuid::from_u128(id)),
					aidash_domain::provenance::Walk::Producer,
				);
			}
		}
		Ok(ledger)
	}
	async fn legacy_messages(
		&mut self,
		thread: Option<Uuid>,
		sender: Option<&str>,
		content: Option<&str>,
	) -> Result<Vec<Uuid>> {
		self.touch("legacy")?;
		self.lookups.push((
			thread,
			sender.map(str::to_owned),
			content.map(str::to_owned),
		));
		Ok(self.legacy.clone())
	}
	async fn runs_in_thread(&mut self, thread: Uuid, runs: &[Uuid]) -> Result<Vec<Uuid>> {
		assert_eq!(thread, Uuid::from_u128(1));
		self.touch("runs")?;
		Ok(runs
			.iter()
			.copied()
			.filter(|run| self.thread_runs.contains(run))
			.collect())
	}
	async fn record_sources(
		&mut self,
		membership: ReadMembership,
		thread: Uuid,
		sources: &[(String, Uuid)],
	) -> Result<()> {
		self.touch("sources_commit")?;
		self.records.push((membership, thread, sources.to_vec()));
		Ok(())
	}
	async fn record_registry(
		&mut self,
		run: Uuid,
		ids: Vec<String>,
		versions: Vec<String>,
	) -> Result<()> {
		self.touch("registry_commit")?;
		self.registry.push((run, ids, versions));
		Ok(())
	}
}
#[async_trait]
impl GrantJournalScope for Scope {
	async fn remote_semantic_sources(&mut self, grant: Uuid) -> Result<()> {
		assert_eq!(grant, Uuid::from_u128(8));
		self.touch("semantic")?;
		if self.semantic_denied {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		if let Some(failure) = self.semantic_failure {
			return Err(Error::RemoteSemantic(failure));
		}
		Ok(())
	}
	async fn sources(&mut self, grant: Uuid) -> Result<Vec<(Uuid, String, Uuid)>> {
		assert_eq!(grant, Uuid::from_u128(8));
		self.touch("grant_sources")?;
		Ok(self.sources.clone())
	}
	async fn source_visible(
		&mut self,
		thread: Uuid,
		kind: &str,
		id: Uuid,
		pending: &mut Vec<Uuid>,
	) -> Result<bool> {
		assert_eq!(thread, Uuid::from_u128(1));
		self.touch("source_policy")?;
		self.source_checks.push(id);
		if kind == "run" {
			pending.push(id);
		}
		Ok(self.denied_source != Some(id))
	}
	async fn run_reads(&mut self, run: Uuid) -> Result<bool> {
		self.touch("run_reads")?;
		self.run_checks.push(run);
		Ok(self.denied_run != Some(run))
	}
}
#[rstest]
#[case::local(false)]
#[case::remote(true)]
#[tokio::test]
async fn snapshot_records_one_sorted_unique_membership_commit(
	mut scope: Scope,
	#[case] remote: bool,
) {
	if remote {
		scope.run = None;
		scope.grant = Some(Uuid::from_u128(8));
	}
	let mut snapshot = snapshot();
	snapshot.tasks.push(snapshot.tasks[0].clone());
	snapshot.messages.push(snapshot.messages[0].clone());
	snapshot.events = vec![event("message.created", json!({"id":Uuid::from_u128(5)}))];
	track_snapshot(&mut scope, &snapshot).await.unwrap();
	assert_eq!(scope.calls, vec!["sources_commit"]);
	assert_eq!(
		scope.records,
		vec![(
			if remote {
				ReadMembership::RemoteGrant(Uuid::from_u128(8))
			} else {
				ReadMembership::Run(Uuid::from_u128(42))
			},
			Uuid::from_u128(1),
			vec![
				("message".into(), Uuid::from_u128(5)),
				("task".into(), Uuid::from_u128(7)),
				("workspace_events".into(), Uuid::from_u128(1))
			]
		)]
	);
}
#[rstest]
#[tokio::test]
async fn callers_without_read_membership_do_not_resolve_or_write_journals(mut scope: Scope) {
	scope.run = None;
	let mut snapshot = snapshot();
	snapshot.events = vec![event(
		"message.created",
		json!({"sender":"saved","content":"old"}),
	)];
	track_snapshot(&mut scope, &snapshot).await.unwrap();
	assert!(scope.calls.is_empty());
}
#[rstest]
#[tokio::test]
async fn conflicting_local_and_remote_membership_denies_before_any_journal_io(mut scope: Scope) {
	scope.grant = Some(Uuid::from_u128(8));
	assert!(matches!(
		track_snapshot(&mut scope, &snapshot()).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert!(scope.calls.is_empty());
}
#[rstest]
#[case::conversation("conversation.started", "conversation")]
#[case::conversation_end("conversation.completed", "conversation")]
#[case::generation("generation.started", "generation")]
#[case::run_created("execution.created", "run")]
#[case::unknown("extension.created", "run")]
#[tokio::test]
async fn event_membership_keeps_the_original_source_selector(
	mut scope: Scope,
	#[case] kind: &str,
	#[case] expected: &str,
) {
	let mut snapshot = snapshot();
	snapshot.events = vec![event(
		kind,
		json!({"id":Uuid::from_u128(12),"run_id":Uuid::from_u128(13)}),
	)];
	track_snapshot(&mut scope, &snapshot).await.unwrap();
	let expected_id = if kind == "extension.created" { 13 } else { 12 };
	assert!(
		scope.records[0]
			.2
			.contains(&(expected.into(), Uuid::from_u128(expected_id)))
	);
	assert!(!scope.records[0].2.contains(&(
		expected.into(),
		Uuid::from_u128(if expected_id == 12 { 13 } else { 12 })
	)));
}
#[rstest]
#[case::local(false)]
#[case::remote(true)]
#[tokio::test]
async fn only_the_current_local_run_is_excluded_from_recursive_membership(
	mut scope: Scope,
	#[case] remote: bool,
) {
	if remote {
		scope.run = None;
		scope.grant = Some(Uuid::from_u128(8));
	}
	let mut snapshot = snapshot();
	snapshot.events = vec![
		event("execution.created", json!({"id":Uuid::from_u128(42)})),
		event("execution.phase", json!({"run_id":Uuid::from_u128(43)})),
	];
	track_snapshot(&mut scope, &snapshot).await.unwrap();
	assert_eq!(
		scope.records[0]
			.2
			.contains(&("run".into(), Uuid::from_u128(42))),
		remote
	);
	assert!(
		scope.records[0]
			.2
			.contains(&("run".into(), Uuid::from_u128(43)))
	);
}
#[rstest]
#[case::absent(json!({}))]
#[case::malformed(json!({"id":"invalid","run_id":"invalid"}))]
#[case::non_string(json!({"id":42,"run_id":43}))]
#[tokio::test]
async fn malformed_event_references_keep_workspace_events_without_inventing_sources(
	mut scope: Scope,
	#[case] data: Value,
) {
	let mut snapshot = snapshot();
	snapshot.events = vec![event("conversation.started", data)];
	track_snapshot(&mut scope, &snapshot).await.unwrap();
	assert_eq!(scope.records[0].2.len(), 3);
	assert!(
		scope.records[0]
			.2
			.contains(&("workspace_events".into(), Uuid::from_u128(1)))
	);
}
#[rstest]
#[case::local(false)]
#[case::remote(true)]
#[tokio::test]
async fn a_message_run_of_this_thread_stays_a_recorded_source(
	mut scope: Scope,
	#[case] remote: bool,
) {
	if remote {
		scope.run = None;
		scope.grant = Some(Uuid::from_u128(8));
	}
	scope.thread_runs = vec![Uuid::from_u128(13)];
	let mut snapshot = snapshot();
	snapshot.events = vec![event(
		"message.created",
		json!({"id":Uuid::from_u128(5),"run_id":Uuid::from_u128(13)}),
	)];
	track_snapshot(&mut scope, &snapshot).await.unwrap();
	assert_eq!(scope.calls, vec!["runs", "sources_commit"]);
	assert!(
		scope.records[0]
			.2
			.contains(&("run".into(), Uuid::from_u128(13)))
	);
}
#[rstest]
#[case::local(false)]
#[case::remote(true)]
#[tokio::test]
async fn a_message_run_of_another_thread_is_not_a_recorded_source(
	mut scope: Scope,
	#[case] remote: bool,
) {
	if remote {
		scope.run = None;
		scope.grant = Some(Uuid::from_u128(8));
	}
	// Provenance resolves a source Run in the reading Thread only, so a Run
	// elsewhere would read as vanished. The message itself stays a source.
	let mut snapshot = snapshot();
	snapshot.events = vec![event(
		"message.created",
		json!({"id":Uuid::from_u128(5),"run_id":Uuid::from_u128(13)}),
	)];
	track_snapshot(&mut scope, &snapshot).await.unwrap();
	assert!(!scope.records[0].2.iter().any(|(kind, _)| kind == "run"));
	assert!(
		scope.records[0]
			.2
			.contains(&("message".into(), Uuid::from_u128(5)))
	);
}
#[rstest]
#[tokio::test]
async fn message_runs_are_looked_up_once_for_the_whole_page(mut scope: Scope) {
	scope.thread_runs = vec![Uuid::from_u128(13)];
	let mut snapshot = snapshot();
	snapshot.events = vec![
		event(
			"message.created",
			json!({"id":Uuid::from_u128(5),"run_id":Uuid::from_u128(13)}),
		),
		event(
			"message.created",
			json!({"id":Uuid::from_u128(4),"run_id":Uuid::from_u128(13)}),
		),
		event(
			"message.created",
			json!({"id":Uuid::from_u128(3),"run_id":Uuid::from_u128(14)}),
		),
	];
	track_snapshot(&mut scope, &snapshot).await.unwrap();
	assert_eq!(scope.calls, vec!["runs", "sources_commit"]);
	let runs: Vec<_> = scope.records[0]
		.2
		.iter()
		.filter(|(kind, _)| kind == "run")
		.collect();
	assert_eq!(runs, vec![&("run".to_owned(), Uuid::from_u128(13))]);
}
#[rstest]
#[tokio::test]
async fn a_task_event_alone_records_the_task_and_completion_message(mut scope: Scope) {
	let mut snapshot = snapshot();
	snapshot.messages.clear();
	snapshot.tasks.clear();
	snapshot.events = vec![event(
		"task.completed",
		json!({
			"task": {"id": Uuid::from_u128(6)}, "message_id": Uuid::from_u128(15),
		}),
	)];
	track_snapshot(&mut scope, &snapshot).await.unwrap();
	assert_eq!(
		scope.records[0].2,
		vec![
			("message".into(), Uuid::from_u128(15)),
			("task".into(), Uuid::from_u128(6)),
			("workspace_events".into(), snapshot.thread.id),
		]
	);
}

#[rstest]
#[tokio::test]
async fn other_events_keep_their_run_without_a_thread_lookup(mut scope: Scope) {
	let mut snapshot = snapshot();
	snapshot.events = vec![event(
		"task.progress",
		json!({"id":Uuid::from_u128(6),"run_id":Uuid::from_u128(13)}),
	)];
	track_snapshot(&mut scope, &snapshot).await.unwrap();
	assert_eq!(scope.calls, vec!["sources_commit"]);
	assert!(
		scope.records[0]
			.2
			.contains(&("run".into(), Uuid::from_u128(13)))
	);
}
#[rstest]
#[tokio::test]
async fn legacy_message_membership_keeps_every_matching_immutable_row(mut scope: Scope) {
	let mut snapshot = snapshot();
	snapshot.events = vec![event(
		"message.created",
		json!({"sender":"saved","content":"identical"}),
	)];
	track_snapshot(&mut scope, &snapshot).await.unwrap();
	assert_eq!(scope.calls, vec!["legacy", "sources_commit"]);
	assert_eq!(
		scope.lookups,
		vec![(
			Some(Uuid::from_u128(1)),
			Some("saved".into()),
			Some("identical".into())
		)]
	);
	assert!(
		scope.records[0]
			.2
			.contains(&("message".into(), Uuid::from_u128(14)))
	);
	assert!(
		scope.records[0]
			.2
			.contains(&("message".into(), Uuid::from_u128(15)))
	);
	assert_eq!(scope.records[0].2.len(), 5);
}
#[rstest]
#[tokio::test]
async fn legacy_message_null_fields_are_forwarded_without_normalization(mut scope: Scope) {
	let mut snapshot = snapshot();
	let mut old = event("message.created", json!({"sender":9,"content":null}));
	old.thread_id = None;
	snapshot.events = vec![old];
	track_snapshot(&mut scope, &snapshot).await.unwrap();
	assert_eq!(scope.lookups, vec![(None, None, None)]);
}
#[rstest]
#[tokio::test]
async fn thread_open_events_without_a_message_id_do_not_use_legacy_content_matching(
	mut scope: Scope,
) {
	let mut snapshot = snapshot();
	snapshot.events = vec![event(
		"message.thread_opened",
		json!({"sender":"saved","content":"old"}),
	)];
	track_snapshot(&mut scope, &snapshot).await.unwrap();
	assert!(scope.lookups.is_empty());
	assert_eq!(scope.records[0].2.len(), 3);
}
#[rstest]
#[tokio::test]
async fn empty_membership_sources_keep_the_existing_commit_boundary(mut scope: Scope) {
	let mut snapshot = snapshot();
	snapshot.tasks.clear();
	snapshot.messages.clear();
	track_snapshot(&mut scope, &snapshot).await.unwrap();
	assert_eq!(scope.calls, vec!["sources_commit"]);
	assert!(scope.records[0].2.is_empty());
}
#[rstest]
#[case::lookup("legacy")]
#[case::commit("sources_commit")]
#[tokio::test]
async fn membership_errors_cannot_return_a_completed_disclosure(
	mut scope: Scope,
	#[case] fail: &'static str,
) {
	scope.fail = Some(fail);
	let mut snapshot = snapshot();
	snapshot.events = vec![event("message.created", json!({}))];
	let Error::Port(error) = track_snapshot(&mut scope, &snapshot).await.unwrap_err() else {
		panic!("expected opaque error");
	};
	assert!(error.is::<std::io::Error>());
	assert!(scope.records.is_empty());
	assert_eq!(scope.calls.last(), Some(&fail));
}
#[rstest]
#[tokio::test]
async fn registry_membership_keeps_id_version_pairs_and_duplicate_input_order(mut scope: Scope) {
	let entries = vec![
		entry("z", "2.0.0"),
		entry("a", "1.0.0"),
		entry("z", "2.0.0"),
	];
	track_registry(&mut scope, &entries).await.unwrap();
	assert_eq!(
		scope.registry,
		vec![(
			Uuid::from_u128(42),
			vec!["z".into(), "a".into(), "z".into()],
			vec!["2.0.0".into(), "1.0.0".into(), "2.0.0".into()]
		)]
	);
}
#[rstest]
#[case::deployment_administrator(None, None, false)]
#[case::grant(None, Some(Uuid::from_u128(8)), false)]
#[case::run(Some(Uuid::from_u128(42)), None, true)]
#[case::both(Some(Uuid::from_u128(42)), Some(Uuid::from_u128(8)), true)]
#[tokio::test]
async fn registry_tracking_preserves_its_local_run_only_contract(
	mut scope: Scope,
	#[case] run: Option<Uuid>,
	#[case] grant: Option<Uuid>,
	#[case] committed: bool,
) {
	scope.run = run;
	scope.grant = grant;
	track_registry(&mut scope, &[]).await.unwrap();
	assert_eq!(scope.registry.len(), usize::from(committed));
	assert_eq!(scope.calls.len(), usize::from(committed));
}
#[rstest]
#[tokio::test]
async fn registry_write_failure_retains_its_error_identity(mut scope: Scope) {
	scope.fail = Some("registry_commit");
	let Error::Port(error) = track_registry(&mut scope, &[entry("a", "1.0.0")])
		.await
		.unwrap_err()
	else {
		panic!("expected opaque error");
	};
	assert!(error.is::<std::io::Error>());
	assert!(scope.registry.is_empty());
}
#[rstest]
#[case::policy(true, None)]
#[case::invalidated(false, Some(Failure::Invalidated))]
#[tokio::test]
async fn remote_semantic_denial_stops_before_grant_source_disclosure(
	mut scope: Scope,
	#[case] denied: bool,
	#[case] failure: Option<Failure>,
) {
	scope.semantic_denied = denied;
	scope.semantic_failure = failure;
	assert!(
		!grant_reads_visible(&mut scope, Uuid::from_u128(8))
			.await
			.unwrap()
	);
	assert_eq!(scope.calls, vec!["semantic"]);
}
#[rstest]
#[case::configuration(Failure::Configuration)]
#[case::authority(Failure::Authority)]
#[case::provider(Failure::ProviderContract)]
#[case::budget(Failure::ContextBudget)]
#[case::allowance(Failure::Allowance)]
#[case::unavailable(Failure::Unavailable)]
#[case::exhausted(Failure::RetriesExhausted)]
#[case::pending(Failure::Pending)]
#[tokio::test]
async fn other_remote_semantic_recovery_reasons_keep_their_exact_error(
	mut scope: Scope,
	#[case] failure: Failure,
) {
	scope.semantic_failure = Some(failure);
	let Error::RemoteSemantic(actual) = grant_reads_visible(&mut scope, Uuid::from_u128(8))
		.await
		.unwrap_err()
	else {
		panic!("expected semantic recovery error");
	};
	assert_eq!(actual, failure);
	assert_eq!(scope.calls, vec!["semantic"]);
}
fn grant_sources() -> Vec<(Uuid, String, Uuid)> {
	vec![
		(Uuid::from_u128(1), "run".into(), Uuid::from_u128(12)),
		(Uuid::from_u128(1), "task".into(), Uuid::from_u128(13)),
		(Uuid::from_u128(1), "run".into(), Uuid::from_u128(14)),
	]
}
#[rstest]
#[tokio::test]
async fn grant_sources_are_all_authorized_before_following_any_run_journal(mut scope: Scope) {
	scope.sources = grant_sources();
	assert!(
		grant_reads_visible(&mut scope, Uuid::from_u128(8))
			.await
			.unwrap()
	);
	assert_eq!(
		scope.source_checks,
		vec![
			Uuid::from_u128(12),
			Uuid::from_u128(13),
			Uuid::from_u128(14)
		]
	);
	assert_eq!(
		scope.run_checks,
		vec![Uuid::from_u128(12), Uuid::from_u128(14)]
	);
	assert_eq!(
		scope.calls,
		vec![
			"semantic",
			"grant_sources",
			"source_policy",
			"source_policy",
			"source_policy",
			"run_reads",
			"run_reads"
		]
	);
}
#[rstest]
#[tokio::test]
async fn a_denied_grant_source_stops_before_run_dependencies(mut scope: Scope) {
	scope.sources = grant_sources();
	scope.denied_source = Some(Uuid::from_u128(13));
	assert!(
		!grant_reads_visible(&mut scope, Uuid::from_u128(8))
			.await
			.unwrap()
	);
	assert_eq!(
		scope.source_checks,
		vec![Uuid::from_u128(12), Uuid::from_u128(13)]
	);
	assert!(scope.run_checks.is_empty());
}
#[rstest]
#[tokio::test]
async fn a_denied_run_dependency_stops_before_later_run_reads(mut scope: Scope) {
	scope.sources = grant_sources();
	scope.denied_run = Some(Uuid::from_u128(12));
	assert!(
		!grant_reads_visible(&mut scope, Uuid::from_u128(8))
			.await
			.unwrap()
	);
	assert_eq!(scope.source_checks.len(), 3);
	assert_eq!(scope.run_checks, vec![Uuid::from_u128(12)]);
}
#[rstest]
#[case::semantic("semantic")]
#[case::rows("grant_sources")]
#[case::source_policy("source_policy")]
#[case::run_reads("run_reads")]
#[tokio::test]
async fn grant_adapter_errors_keep_their_opaque_identity(
	mut scope: Scope,
	#[case] fail: &'static str,
) {
	scope.sources = grant_sources();
	scope.fail = Some(fail);
	let Error::Port(error) = grant_reads_visible(&mut scope, Uuid::from_u128(8))
		.await
		.unwrap_err()
	else {
		panic!("expected opaque error");
	};
	assert!(error.is::<std::io::Error>());
	assert_eq!(scope.calls.last(), Some(&fail));
}

#[rstest]
#[case::local(false)]
#[case::remote(true)]
#[tokio::test]
async fn child_task_membership_keeps_input_order_and_the_same_commit(
	mut scope: Scope,
	#[case] remote: bool,
) {
	if remote {
		scope.run = None;
		scope.grant = Some(Uuid::from_u128(8));
	}
	track_tasks(
		&mut scope,
		Uuid::from_u128(1),
		&[Uuid::from_u128(3), Uuid::from_u128(2), Uuid::from_u128(3)],
	)
	.await
	.unwrap();
	assert_eq!(scope.calls, vec!["sources_commit"]);
	assert_eq!(
		scope.records[0].2,
		vec![
			("task".into(), Uuid::from_u128(3)),
			("task".into(), Uuid::from_u128(2)),
			("task".into(), Uuid::from_u128(3))
		]
	);
	assert_eq!(
		scope.records[0].0,
		if remote {
			ReadMembership::RemoteGrant(Uuid::from_u128(8))
		} else {
			ReadMembership::Run(Uuid::from_u128(42))
		}
	);
}
#[rstest]
#[tokio::test]
async fn empty_child_page_keeps_the_existing_no_commit_boundary_even_with_conflicting_scopes(
	mut scope: Scope,
) {
	scope.grant = Some(Uuid::from_u128(8));
	track_tasks(&mut scope, Uuid::from_u128(1), &[])
		.await
		.unwrap();
	assert!(scope.calls.is_empty());
	assert!(matches!(
		track_tasks(&mut scope, Uuid::from_u128(1), &[Uuid::from_u128(2)]).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert!(scope.calls.is_empty());
}
#[rstest]
#[tokio::test]
async fn child_membership_write_failure_cannot_return_success(mut scope: Scope) {
	scope.fail = Some("sources_commit");
	let Error::Port(error) = track_tasks(&mut scope, Uuid::from_u128(1), &[Uuid::from_u128(2)])
		.await
		.unwrap_err()
	else {
		panic!("expected opaque error");
	};
	assert!(error.is::<std::io::Error>());
	assert!(scope.records.is_empty());
}
#[rstest]
#[tokio::test]
async fn run_snapshot_and_child_tracking_filter_out_content_not_in_run_ledger(mut scope: Scope) {
	let mut ledger = aidash_domain::provenance::Ledger::default();
	ledger.inputs.insert(
		aidash_domain::provenance::Content::new(
			aidash_domain::provenance::ContentKind::Message,
			Uuid::from_u128(5),
		),
		aidash_domain::provenance::Walk::Producer,
	);
	ledger
		.outputs
		.insert(aidash_domain::provenance::Content::new(
			aidash_domain::provenance::ContentKind::Task,
			Uuid::from_u128(2),
		));
	scope.ledger = Some(ledger);
	let mut snap = snapshot();
	snap.events = vec![event("message.created", json!({"id":Uuid::from_u128(5)}))];
	track_snapshot(&mut scope, &snap).await.unwrap();
	assert_eq!(
		scope.records[0].2,
		vec![("message".into(), Uuid::from_u128(5))]
	);
	scope.records.clear();
	track_tasks(
		&mut scope,
		Uuid::from_u128(1),
		&[Uuid::from_u128(2), Uuid::from_u128(9)],
	)
	.await
	.unwrap();
	assert_eq!(
		scope.records[0].2,
		vec![("task".into(), Uuid::from_u128(2))]
	);
}
