use super::*;
use crate::{Error, ports::semantic::run_context::RunSemanticScope};
use aidash_domain::{
	TaskStatus,
	semantic::results::{Match, SearchResult},
};
use async_trait::async_trait;
use chrono::Utc;
use rstest::{fixture, rstest};
use serde_json::json;
use std::sync::{Arc, Mutex};
use uuid::Uuid;
fn id(value: u128) -> Uuid {
	Uuid::from_u128(value)
}
struct State {
	remote: bool,
	local: Option<SearchResult>,
	remote_result: Option<Value>,
	calls: Vec<String>,
	records: Vec<(Uuid, i64)>,
	query: Option<String>,
	budget: Option<usize>,
	fail: Option<&'static str>,
	pending: Option<&'static str>,
	outage: Option<aidash_domain::semantic::degraded::OutageCause>,
}
struct Repository(Arc<Mutex<State>>);
struct Scope(Arc<Mutex<State>>);
impl State {
	fn record(&mut self, name: &str) -> Result<()> {
		self.calls.push(name.into());
		if self.fail == Some(name) {
			return Err(Error::Port(Box::new(std::io::Error::other(format!(
				"{name} fault"
			)))));
		}
		Ok(())
	}
}
/// The dependency journal, rolled back unless it committed.
struct Dependencies {
	state: Arc<Mutex<State>>,
	staged: Vec<(Uuid, i64)>,
	committed: bool,
}
impl Drop for Dependencies {
	fn drop(&mut self) {
		if !self.committed {
			self.state
				.lock()
				.unwrap()
				.calls
				.push("journal_rollback".into());
		}
	}
}
impl Drop for Scope {
	fn drop(&mut self) {
		self.0.lock().unwrap().calls.push("source_release".into());
	}
}
#[fixture]
fn task() -> Task {
	Task {
		id: id(1),
		thread_id: id(2),
		title: "title 東京".into(),
		description: "description".into(),
		status: TaskStatus::Open,
		goal: None,
		outcome: None,
		outcome_reason: None,
		requirements: json!({}),
		owner: None,
		created_by: "deployment_administrator".into(),
		dependencies: vec![],
		parent_id: None,
		task_model: None,
		started_by_duty: None,
		revision: 7,
		created_at: Utc::now(),
	}
}
#[fixture]
fn inputs() -> Vec<(InputRead, String)> {
	vec![
		(
			InputRead {
				id: id(3),
				sequence: 4,
				digest: "first".into(),
			},
			"line one\nline two".into(),
		),
		(
			InputRead {
				id: id(3),
				sequence: 4,
				digest: "first".into(),
			},
			String::new(),
		),
		(
			InputRead {
				id: id(5),
				sequence: 8,
				digest: "second".into(),
			},
			"last".into(),
		),
	]
}
#[fixture]
fn repository() -> Repository {
	let matches = [(id(6), 2), (id(7), 3), (id(6), 2)]
		.map(|(entry_id, revision)| Match {
			entry_id,
			revision,
			source: json!({"kind":"message"}),
			agent: None,
			metadata: json!({"origin":"saved"}),
			text: "retrieved 東京".into(),
			score: 0.5,
		})
		.to_vec();
	Repository(Arc::new(Mutex::new(State {
		remote: false,
		local: Some(SearchResult {
			thread_id: id(2),
			index_revision: 9,
			model: "embedding".into(),
			model_version: "1".into(),
			matches,
			estimated_tokens: 19,
			truncated: false,
			unconfirmed: vec![],
		}),
		remote_result: Some(json!({"home":"context"})),
		calls: vec![],
		records: vec![],
		query: None,
		budget: None,
		fail: None,
		pending: None,
		outage: None,
	})))
}
#[async_trait]
impl RunSemanticRepository for Repository {
	fn remote(&self) -> bool {
		self.0.lock().unwrap().remote
	}
	async fn remote_context(
		&self,
		_outside: &mut crate::OutsideTx,
		task: &Task,
		inputs: &[(InputRead, String)],
		query: &str,
		budget: usize,
	) -> Result<Option<Value>> {
		assert_eq!(task.id, id(1));
		assert_eq!(inputs.len(), 3);
		assert_eq!(inputs[0].0.digest, "first");
		assert_eq!(inputs[1].0.id, inputs[0].0.id);
		assert_eq!(inputs[2].0.sequence, 8);
		let mut state = self.0.lock().unwrap();
		state.record("remote")?;
		state.query = Some(query.into());
		state.budget = Some(budget);
		Ok(state.remote_result.clone())
	}
	async fn refresh_remote(&self, _outside: &mut crate::OutsideTx) -> Result<()> {
		self.0.lock().unwrap().record("refresh")
	}
	async fn local_scope(&self) -> Result<Box<dyn RunSemanticScope + '_>> {
		self.0.lock().unwrap().record("local")?;
		Ok(Box::new(Scope(self.0.clone())))
	}
}
async fn retrieve(
	repository: &dyn RunSemanticRepository,
	task: &Task,
	inputs: &[(InputRead, String)],
	budget: usize,
	degrade: bool,
) -> Result<Option<Value>> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::retrieve(outside, repository, task, inputs, budget, degrade).await,
	))
	.await
}

#[async_trait]
impl RunSemanticScope for Scope {
	async fn retrieve(
		&mut self,
		_outside: &mut crate::OutsideTx,
		query: &str,
		budget: usize,
		_partial: bool,
	) -> Result<ThreadContext> {
		let pending = {
			let mut state = self.0.lock().unwrap();
			state.record("retrieve")?;
			state.query = Some(query.into());
			state.budget = Some(budget);
			state.pending == Some("retrieve")
		};
		if pending {
			std::future::pending::<()>().await;
		}
		let state = self.0.lock().unwrap();
		Ok(match state.outage {
			Some(cause) => ThreadContext::Unavailable(cause),
			None => ThreadContext::Retrieved(state.local.clone()),
		})
	}
	async fn record_dependencies(
		&mut self,
		_outside: &mut crate::OutsideTx,
		entries: &[(Uuid, i64)],
	) -> Result<()> {
		self.0.lock().unwrap().record("journal_begin")?;
		let mut dependencies = Dependencies {
			state: self.0.clone(),
			staged: vec![],
			committed: false,
		};
		for &(entry, revision) in entries {
			let pending = {
				let mut state = self.0.lock().unwrap();
				state.record("entry")?;
				dependencies.staged.push((entry, revision));
				state.pending == Some("entry")
			};
			if pending {
				std::future::pending::<()>().await;
			}
		}
		let mut state = self.0.lock().unwrap();
		state.record("journal_commit")?;
		state.records.append(&mut dependencies.staged);
		drop(state);
		dependencies.committed = true;
		Ok(())
	}
}
#[rstest]
#[tokio::test]
async fn local_context_commits_every_dependency_before_releasing_source_authority(
	repository: Repository,
	task: Task,
	inputs: Vec<(InputRead, String)>,
) {
	let mut expected =
		serde_json::to_value(repository.0.lock().unwrap().local.as_ref().unwrap()).unwrap();
	// Ordinary model input carries no `unconfirmed` (#770).
	expected.as_object_mut().unwrap().remove("unconfirmed");
	let value = retrieve(&repository, &task, &inputs, 123, false)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(value, expected);
	let state = repository.0.lock().unwrap();
	assert_eq!(state.records, vec![(id(6), 2), (id(7), 3), (id(6), 2)]);
	assert_eq!(
		state.query.as_deref(),
		Some("last\n\nline one\nline two\ntitle 東京\ndescription")
	);
	assert_eq!(state.budget, Some(123));
	assert_eq!(
		state.calls,
		vec![
			"local",
			"retrieve",
			"journal_begin",
			"entry",
			"entry",
			"entry",
			"journal_commit",
			"source_release"
		]
	);
}
#[rstest]
#[tokio::test]
async fn context_that_left_items_out_for_a_silent_node_says_so_to_the_model(
	repository: Repository,
	task: Task,
	inputs: Vec<(InputRead, String)>,
) {
	repository
		.0
		.lock()
		.unwrap()
		.local
		.as_mut()
		.unwrap()
		.unconfirmed = vec![aidash_domain::unconfirmed::Unconfirmed {
		node: "aidash://other/silent".into(),
		kind: aidash_domain::unconfirmed::Kind::SemanticEntry,
		thread_id: id(2),
		count: 2,
	}];
	let value = retrieve(&repository, &task, &inputs, 123, false)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(value["unconfirmed"][0]["count"], 2);
	assert_eq!(value["unconfirmed_note"], aidash_domain::unconfirmed::NOTE);
}
#[rstest]
#[case::absent(true)]
#[case::empty_matches(false)]
#[tokio::test]
async fn absence_skips_the_journal_but_an_empty_result_still_commits_it(
	repository: Repository,
	task: Task,
	inputs: Vec<(InputRead, String)>,
	#[case] absent: bool,
) {
	{
		let mut state = repository.0.lock().unwrap();
		if absent {
			state.local = None;
		} else {
			state.local.as_mut().unwrap().matches.clear();
		}
	}
	let result = retrieve(&repository, &task, &inputs, 0, false)
		.await
		.unwrap();
	assert_eq!(result.is_none(), absent);
	let state = repository.0.lock().unwrap();
	assert!(state.records.is_empty());
	assert_eq!(
		state.calls,
		if absent {
			vec!["local", "retrieve", "source_release"]
		} else {
			vec![
				"local",
				"retrieve",
				"journal_begin",
				"journal_commit",
				"source_release",
			]
		}
	);
}
#[rstest]
#[case::present(true)]
#[case::absent(false)]
#[tokio::test]
async fn a_remote_context_refreshes_admission_even_for_an_empty_home_response(
	repository: Repository,
	task: Task,
	inputs: Vec<(InputRead, String)>,
	#[case] present: bool,
) {
	{
		let mut state = repository.0.lock().unwrap();
		state.remote = true;
		if !present {
			state.remote_result = None;
		}
	}
	let expected = repository.0.lock().unwrap().remote_result.clone();
	assert_eq!(
		retrieve(&repository, &task, &inputs, 17, false)
			.await
			.unwrap(),
		expected
	);
	let state = repository.0.lock().unwrap();
	assert_eq!(state.calls, vec!["remote", "refresh"]);
	assert_eq!(
		state.query.as_deref(),
		Some("last\n\nline one\nline two\ntitle 東京\ndescription")
	);
	assert_eq!(state.budget, Some(17));
	assert!(state.records.is_empty());
}
#[rstest]
#[tokio::test]
async fn an_empty_task_and_no_inputs_send_an_empty_query(repository: Repository, mut task: Task) {
	task.title.clear();
	task.description.clear();
	retrieve(&repository, &task, &[], 1, false).await.unwrap();
	assert_eq!(repository.0.lock().unwrap().query.as_deref(), Some(""));
}
#[rstest]
#[case::home("remote")]
#[case::refresh("refresh")]
#[tokio::test]
async fn a_remote_boundary_fault_returns_no_context_and_never_falls_back_locally(
	repository: Repository,
	task: Task,
	inputs: Vec<(InputRead, String)>,
	#[case] boundary: &'static str,
) {
	{
		let mut state = repository.0.lock().unwrap();
		state.remote = true;
		state.fail = Some(boundary);
	}
	let Error::Port(error) = retrieve(&repository, &task, &inputs, 7, false)
		.await
		.err()
		.unwrap()
	else {
		panic!("expected boundary fault")
	};
	assert_eq!(
		error.downcast_ref::<std::io::Error>().unwrap().to_string(),
		format!("{boundary} fault")
	);
	let expected = ["remote", "refresh"];
	let last = expected.iter().position(|s| *s == boundary).unwrap();
	assert_eq!(repository.0.lock().unwrap().calls, expected[..=last]);
}
#[rstest]
#[case::scope("local", false, false)]
#[case::retrieval("retrieve", true, false)]
#[case::journal("journal_begin", true, false)]
#[case::dependency("entry", true, true)]
#[case::commit("journal_commit", true, true)]
#[tokio::test]
async fn failed_local_journaling_cannot_disclose_retrieved_text(
	repository: Repository,
	task: Task,
	inputs: Vec<(InputRead, String)>,
	#[case] boundary: &'static str,
	#[case] scope_exists: bool,
	#[case] journal_exists: bool,
) {
	repository.0.lock().unwrap().fail = Some(boundary);
	let Error::Port(error) = retrieve(&repository, &task, &inputs, 7, false)
		.await
		.err()
		.unwrap()
	else {
		panic!("expected journal fault")
	};
	assert_eq!(
		error.downcast_ref::<std::io::Error>().unwrap().to_string(),
		format!("{boundary} fault")
	);
	let state = repository.0.lock().unwrap();
	assert_eq!(state.calls.contains(&"source_release".into()), scope_exists);
	assert_eq!(
		state.calls.contains(&"journal_rollback".into()),
		journal_exists
	);
	assert!(!state.calls.contains(&"remote".into()));
	assert!(state.records.is_empty(), "{:?}", state.records);
	if journal_exists {
		assert_eq!(
			&state.calls[state.calls.len() - 2..],
			["journal_rollback", "source_release"]
		);
	}
}
#[rstest]
#[case::retrieval("retrieve", false)]
#[case::journal_entry("entry", true)]
#[tokio::test]
async fn cancelled_context_acquisition_releases_the_retained_source_and_provisional_journal(
	repository: Repository,
	task: Task,
	inputs: Vec<(InputRead, String)>,
	#[case] boundary: &'static str,
	#[case] journal_exists: bool,
) {
	repository.0.lock().unwrap().pending = Some(boundary);
	assert!(
		tokio::time::timeout(
			std::time::Duration::from_millis(10),
			retrieve(&repository, &task, &inputs, 7, false)
		)
		.await
		.is_err()
	);
	let state = repository.0.lock().unwrap();
	assert_eq!(
		state.calls.last().map(String::as_str),
		Some("source_release")
	);
	assert_eq!(
		state.calls.contains(&"journal_rollback".into()),
		journal_exists
	);
	assert!(!state.calls.contains(&"journal_commit".into()));
	assert!(state.records.is_empty(), "{:?}", state.records);
}
#[rstest]
#[case::degrades(true)]
#[case::pauses(false)]
#[tokio::test]
async fn a_local_outage_degrades_without_a_journal_only_when_allowed(
	repository: Repository,
	task: Task,
	inputs: Vec<(InputRead, String)>,
	#[case] degrade: bool,
) {
	use aidash_domain::semantic::{Failure, degraded::OutageCause};
	repository.0.lock().unwrap().outage = Some(OutageCause::EmbeddingProvider);
	let result = retrieve(&repository, &task, &inputs, 7, degrade).await;
	if degrade {
		assert_eq!(
			result.unwrap(),
			Some(json!({"status":"unavailable","cause":"embedding_provider"}))
		);
	} else {
		assert!(matches!(
			result,
			Err(Error::RemoteSemantic(Failure::Unavailable))
		));
	}
	let state = repository.0.lock().unwrap();
	assert!(state.records.is_empty());
	assert_eq!(state.calls, vec!["local", "retrieve", "source_release"]);
}
