use super::*;
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	RawRun, RunControl, RunMetadata, RunPhase, context::Context, invocation::InvocationSummary,
	policy::Resource,
};
use async_trait::async_trait;
use chrono::Utc;
use futures_util::future::BoxFuture;
use rstest::{fixture, rstest};
use serde_json::{Value, json};
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

async fn test_root<T>(work: impl for<'a> AsyncFnOnce(&'a mut OutsideTx) -> T) -> T {
	OutsideTx::with_owner(OutsideTx::with_root(|_| {}, work)).await
}
fn id(value: u128) -> Uuid {
	Uuid::from_u128(value)
}
struct State {
	raw: Option<RawRun>,
	visible: bool,
	block: Option<aidash_domain::run_state::RunReadsBlock>,
	memory: Option<aidash_domain::memory::Binding>,
	calls: Vec<String>,
	fail: Option<&'static str>,
	deny: bool,
	pending: bool,
	journal: Option<JournalState>,
	context: Option<Value>,
	offset: Option<u64>,
}
struct Repository(Arc<Mutex<State>>);
struct Scope {
	state: Arc<Mutex<State>>,
	finished: bool,
}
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
impl Drop for Scope {
	fn drop(&mut self) {
		if !self.finished {
			self.state.lock().unwrap().calls.push("rollback".into());
		}
	}
}
#[fixture]
fn repository() -> Repository {
	Repository(Arc::new(Mutex::new(State {
		raw: Some(RawRun {
			metadata: RunMetadata {
				node: "brave-otter-k3m9q2xa".parse().unwrap(),
				id: id(1),
				task_id: id(2),
				thread_id: id(3),
				home_node: "aidash://local/brave-otter-k3m9q2xa".into(),
				agent_id: "producer".into(),
				agent_version: "1".into(),
				phase: RunPhase::Ready,
				control: RunControl::Paused,
				step: 4,
				revision: 8,
				observed_input_seq: 9,
				ledger_worker_ready: true,
				control_revision: 0,
				control_source: Default::default(),
				causes: Default::default(),
				lease_owner: None,
				updated_at: Utc::now(),
			},
			context: serde_json::to_value(Context::default()).unwrap(),
			pending: json!({"state_version":1,"data":{},"recovery":{"retry":null}}),
		}),
		visible: true,
		block: None,
		memory: None,
		calls: vec![],
		fail: None,
		deny: false,
		pending: false,
		journal: None,
		context: None,
		offset: None,
	})))
}
#[async_trait]
impl RunDetailsRepository for Repository {
	async fn media_input_routes(
		&self,
		_outside: &mut crate::OutsideTx,
		run: &RunMetadata,
	) -> Result<Vec<Vec<String>>> {
		assert_eq!(run.id, id(1));
		self.0.lock().unwrap().record("routes")?;
		Ok(vec![
			vec!["image/png".into(), "audio/wav".into()],
			vec!["image/png".into()],
		])
	}
	fn with_scope<'o>(
		&'o self,
		_outside: &'o mut OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn RunDetailsScope,
					crate::outside_tx::Within<'s, 'o>,
				) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			self.0.lock().unwrap().record("begin")?;
			let mut scope = Scope {
				state: self.0.clone(),
				finished: false,
			};
			let result = work(&mut scope, PhantomData).await;
			scope.close(result)
		})
	}
}
#[async_trait]
impl RunDetailsScope for Scope {
	fn node_id(&self) -> &str {
		"aidash://local"
	}
	fn set_context(&mut self, context: Value) {
		self.state.lock().unwrap().context = Some(context);
	}
	async fn run(&mut self, key: Uuid) -> Result<Option<RawRun>> {
		assert_eq!(key, id(1));
		let mut state = self.state.lock().unwrap();
		state.record("run")?;
		Ok(state.raw.clone())
	}
	async fn thread(&mut self, key: Uuid) -> Result<Resource> {
		assert_eq!(key, id(3));
		self.state.lock().unwrap().record("thread")?;
		Ok(Resource {
			tenant: "tenant".into(),
			kind: "thread".into(),
			id: key.to_string(),
			attributes: json!({"current":true}),
		})
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		assert_eq!(action, "thread.read");
		assert_eq!(resource.kind, "thread");
		let mut state = self.state.lock().unwrap();
		assert_eq!(state.context, Some(json!({"current":true})));
		state.record(action)?;
		if state.deny {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		Ok(())
	}
	async fn run_visible(&mut self, run: &aidash_domain::RunInspection) -> Result<bool> {
		assert_eq!(run.id, id(1));
		let mut state = self.state.lock().unwrap();
		state.record("visible")?;
		Ok(state.visible)
	}
	async fn run_reads_block(
		&mut self,
		run: &aidash_domain::RunInspection,
	) -> Result<Option<aidash_domain::run_state::RunReadsBlock>> {
		assert_eq!(run.id, id(1));
		Ok(self.state.lock().unwrap().block.clone())
	}
	async fn invocations(&mut self, key: Uuid, offset: u64) -> Result<Vec<InvocationSummary>> {
		assert_eq!(key, id(1));
		let pending = {
			let mut state = self.state.lock().unwrap();
			state.record("invocations")?;
			state.offset = Some(offset);
			state.pending
		};
		if pending {
			std::future::pending::<()>().await;
		}
		Ok(["first", "second"]
			.map(|key| InvocationSummary {
				idempotency_key: key.into(),
				run_id: id(1),
				tool: "saved tool".into(),
				input: json!({"truncated":true,"preview":"東京"}),
				status: "UNCERTAIN".into(),
				result: Some(Value::Null),
				replay_safe: false,
				created_at: Utc::now(),
			})
			.to_vec())
	}
	async fn journal_state(&mut self, _: Uuid) -> Result<Option<JournalState>> {
		Ok(self.state.lock().unwrap().journal)
	}
	async fn memory(
		&mut self,
		run: &RunMetadata,
	) -> Result<Option<aidash_domain::memory::Binding>> {
		assert_eq!(run.agent_id, "producer");
		assert_eq!(run.agent_version, "1");
		assert_eq!(run.thread_id, id(3));
		let mut state = self.state.lock().unwrap();
		state.record("memory")?;
		Ok(state.memory.clone())
	}
}
impl Scope {
	fn close<T>(mut self, result: Result<T>) -> Result<T> {
		match result {
			Ok(value) => {
				self.state.lock().unwrap().record("commit")?;
				self.finished = true;
				Ok(value)
			}
			Err(error) => {
				self.state.lock().unwrap().calls.push("rollback".into());
				self.finished = true;
				Err(error)
			}
		}
	}
}
fn expected(local: bool) -> Vec<&'static str> {
	let mut calls = vec!["begin", "run"];
	if local {
		calls.extend(["thread", "thread.read"]);
	}
	calls.extend(["visible", "invocations", "memory", "commit", "routes"]);
	calls
}
#[rstest]
#[case::first_page(0)]
#[case::later_page(100)]
#[case::maximum_offset(u64::MAX)]
#[tokio::test]
async fn authorized_inspection_preserves_the_native_page_and_projection(
	repository: Repository,
	#[case] offset: u64,
) {
	let details = test_root(async |outside| {
		inspect(
			&repository,
			outside,
			id(1),
			InspectionPage {
				offset,
				..Default::default()
			},
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(details.run.id, id(1));
	assert_eq!(details.run.revision, 8);
	assert_eq!(details.memory, None);
	assert_eq!(
		details
			.invocations
			.iter()
			.map(|i| i.idempotency_key.as_str())
			.collect::<Vec<_>>(),
		vec!["first", "second"]
	);
	assert_eq!(
		details.invocations[0].input,
		json!({"truncated":true,"preview":"東京"})
	);
	assert_eq!(details.invocations[0].result, Some(Value::Null));
	assert_eq!(details.invocations[0].status, "UNCERTAIN");
	assert!(!details.invocations[0].replay_safe);
	assert_eq!(
		details.media_input_routes,
		vec![vec!["image/png", "audio/wav"], vec!["image/png"]]
	);
	let state = repository.0.lock().unwrap();
	assert_eq!(state.offset, Some(offset));
	assert_eq!(state.calls, expected(true));
}
#[rstest]
#[tokio::test]
async fn an_erased_run_shows_why_it_waited_and_ended_without_the_texts(repository: Repository) {
	use aidash_domain::run_state::{TerminalCause, TerminalKind, UnrecordedCall, WaitKind};
	{
		let mut state = repository.0.lock().unwrap();
		state.journal = Some(JournalState::Erased);
		let raw = state.raw.as_mut().unwrap();
		raw.metadata.causes.unrecorded_calls = vec![UnrecordedCall {
			tool: "secret_tool".into(),
			moved_on: true,
		}];
		raw.metadata.causes.terminal_cause = Some(TerminalCause::failed(
			TerminalKind::CouldNot,
			"secret reason",
		));
		raw.metadata
			.causes
			.wait(WaitKind::Person, "secret question", None);
		raw.pending["recovery"]["early_abandoned_tasks"] =
			json!([{"id": id(4), "title": "secret title"}]);
	}
	let details = test_root(async |outside| {
		inspect(&repository, outside, id(1), InspectionPage::default()).await
	})
	.await
	.unwrap();
	let causes = &details.run.causes;
	assert_eq!(causes.ended_by(), Some(TerminalKind::CouldNot));
	assert_eq!(causes.wait_detail(), Some("[erased]"));
	let shown = serde_json::to_string(&details.run).unwrap();
	assert!(!shown.contains("secret"), "{shown}");
}
#[rstest]
#[tokio::test]
async fn a_foreign_run_uses_its_run_visibility_instead_of_local_thread_authority(
	repository: Repository,
) {
	repository
		.0
		.lock()
		.unwrap()
		.raw
		.as_mut()
		.unwrap()
		.metadata
		.home_node = "aidash://home".into();
	let details = test_root(async |outside| {
		inspect(&repository, outside, id(1), InspectionPage::default()).await
	})
	.await
	.unwrap();
	assert_eq!(details.run.home_node, "aidash://home");
	let state = repository.0.lock().unwrap();
	assert_eq!(state.calls, expected(false));
	assert_eq!(state.context, None);
}
#[rstest]
#[case::missing(true)]
#[case::invisible(false)]
#[tokio::test]
async fn missing_or_invisible_runs_never_read_invocations_memory_or_routes(
	repository: Repository,
	#[case] missing: bool,
) {
	{
		let mut state = repository.0.lock().unwrap();
		if missing {
			state.raw = None;
		} else {
			state.visible = false;
		}
	}
	assert!(matches!(
		test_root(
			async |outside| inspect(&repository, outside, id(1), InspectionPage::default()).await
		)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
	let state = repository.0.lock().unwrap();
	assert!(!state.calls.contains(&"invocations".into()));
	assert_eq!(state.calls.last().map(String::as_str), Some("rollback"));
}
#[rstest]
#[tokio::test]
async fn inspecting_a_run_hidden_by_its_reads_says_why_but_a_plain_check_does_not(
	repository: Repository,
) {
	use aidash_domain::run_state::RunReadsBlock;
	{
		let mut state = repository.0.lock().unwrap();
		state.visible = false;
		state.block = Some(RunReadsBlock::DefinitionNotApproved { definition: None });
	}
	assert!(matches!(
		test_root(
			async |outside| inspect(&repository, outside, id(1), InspectionPage::default()).await
		)
		.await,
		Err(Error::RunHidden(RunReadsBlock::DefinitionNotApproved {
			definition: None
		}))
	));
	assert!(matches!(
		test_root(async |outside| visible(&repository, outside, id(1)).await).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
	let state = repository.0.lock().unwrap();
	assert!(!state.calls.contains(&"invocations".into()));
}
#[rstest]
#[tokio::test]
async fn revoked_thread_read_stops_before_run_disclosure(repository: Repository) {
	repository.0.lock().unwrap().deny = true;
	assert!(matches!(
		test_root(
			async |outside| inspect(&repository, outside, id(1), InspectionPage::default()).await
		)
		.await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert_eq!(
		repository.0.lock().unwrap().calls,
		vec!["begin", "run", "thread", "thread.read", "rollback"]
	);
}
#[rstest]
#[tokio::test]
async fn absent_participant_binding_is_explicitly_disabled(repository: Repository) {
	assert!(
		test_root(
			async |outside| inspect(&repository, outside, id(1), InspectionPage::default()).await
		)
		.await
		.unwrap()
		.memory
		.is_none()
	);
}
#[rstest]
#[tokio::test]
async fn corrupt_context_remains_a_diagnostic_after_current_disclosure_authorization(
	repository: Repository,
) {
	repository.0.lock().unwrap().raw.as_mut().unwrap().context = Value::Null;
	let details = test_root(async |outside| {
		inspect(&repository, outside, id(1), InspectionPage::default()).await
	})
	.await
	.unwrap();
	assert!(details.run.context.is_none());
	assert!(details.media_input_routes.is_empty());
	assert_eq!(
		details.run.state_error.as_deref(),
		Some("invalid execution context")
	);
	let mut expected = expected(true);
	expected.retain(|call| *call != "routes");
	assert_eq!(repository.0.lock().unwrap().calls, expected);
}
#[rstest]
#[case::begin("begin")]
#[case::run("run")]
#[case::thread("thread")]
#[case::read_authority("thread.read")]
#[case::visibility("visible")]
#[case::invocations("invocations")]
#[case::memory("memory")]
#[case::commit("commit")]
#[case::route("routes")]
#[tokio::test]
async fn any_projection_fault_rolls_back_without_reading_later_data(
	repository: Repository,
	#[case] boundary: &'static str,
) {
	repository.0.lock().unwrap().fail = Some(boundary);
	let Error::Port(error) = test_root(async |outside| {
		inspect(&repository, outside, id(1), InspectionPage::default()).await
	})
	.await
	.err()
	.unwrap() else {
		panic!("expected projection fault")
	};
	assert_eq!(
		error.downcast_ref::<std::io::Error>().unwrap().to_string(),
		format!("{boundary} fault")
	);
	let state = repository.0.lock().unwrap();
	let expected = expected(true);
	let last = expected.iter().position(|s| *s == boundary).unwrap();
	assert_eq!(&state.calls[..=last], &expected[..=last]);
	assert_eq!(
		state.calls.len(),
		// The routes are read after the scope has committed.
		last + 1 + usize::from(!matches!(boundary, "begin" | "routes"))
	);
}
#[rstest]
#[tokio::test]
async fn dropping_an_incomplete_projection_releases_its_disclosure_scope(repository: Repository) {
	repository.0.lock().unwrap().pending = true;
	assert!(
		tokio::time::timeout(
			std::time::Duration::from_millis(10),
			test_root(async |outside| inspect(
				&repository,
				outside,
				id(1),
				InspectionPage::default()
			)
			.await)
		)
		.await
		.is_err()
	);
	assert_eq!(
		repository
			.0
			.lock()
			.unwrap()
			.calls
			.last()
			.map(String::as_str),
		Some("rollback")
	);
}
#[rstest]
#[tokio::test]
async fn visibility_alone_decides_like_inspection_without_reading_diagnostics(
	repository: Repository,
) {
	let run = test_root(async |outside| visible(&repository, outside, id(1)).await)
		.await
		.unwrap();
	assert_eq!(run.id, id(1));
	assert_eq!(
		repository.0.lock().unwrap().calls,
		vec!["begin", "run", "thread", "thread.read", "visible", "commit"]
	);
}
#[rstest]
#[case::missing("missing")]
#[case::invisible("invisible")]
#[case::thread_denied("denied")]
#[tokio::test]
async fn visibility_alone_refuses_what_inspection_refuses(
	repository: Repository,
	#[case] reason: &str,
) {
	{
		let mut state = repository.0.lock().unwrap();
		match reason {
			"missing" => state.raw = None,
			"invisible" => state.visible = false,
			_ => state.deny = true,
		}
	}
	assert!(matches!(
		test_root(async |outside| visible(&repository, outside, id(1)).await).await,
		Err(Error::ForbiddenBecause(_))
	));
	let state = repository.0.lock().unwrap();
	assert_eq!(state.calls.last().map(String::as_str), Some("rollback"));
	assert!(!state.calls.contains(&"invocations".into()));
}
/// A scope for [`visible_many_counted_in`]: Runs come only from the batched read.
struct Many {
	raws: Vec<RawRun>,
	denied: Uuid,
	hidden: Uuid,
	context: Option<Value>,
	calls: Vec<String>,
}
#[async_trait]
impl RunDetailsScope for Many {
	fn node_id(&self) -> &str {
		"aidash://local"
	}
	fn set_context(&mut self, context: Value) {
		self.context = Some(context);
	}
	async fn run(&mut self, _: Uuid) -> Result<Option<RawRun>> {
		unreachable!("the Runs are read together")
	}
	async fn runs(&mut self, ids: &[Uuid]) -> Result<Vec<RawRun>> {
		self.calls.push("runs".into());
		Ok(self
			.raws
			.iter()
			.filter(|raw| ids.contains(&raw.metadata.id))
			.cloned()
			.collect())
	}
	async fn thread(&mut self, key: Uuid) -> Result<Resource> {
		self.calls.push(format!("thread {}", key.as_u128()));
		Ok(Resource {
			tenant: "tenant".into(),
			kind: "thread".into(),
			id: key.to_string(),
			attributes: json!({"thread": key}),
		})
	}
	async fn require(&mut self, resource: &Resource, _: &str) -> Result<()> {
		assert_eq!(self.context.as_ref(), Some(&resource.attributes));
		if resource.id == self.denied.to_string() {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		Ok(())
	}
	async fn prepare_visible(&mut self, runs: &[aidash_domain::RunInspection]) -> Result<()> {
		let ids: Vec<_> = runs.iter().map(|run| run.id.as_u128()).collect();
		self.calls.push(format!("prepare {ids:?}"));
		Ok(())
	}
	async fn run_visible(&mut self, run: &aidash_domain::RunInspection) -> Result<bool> {
		let expected = run
			.is_local(self.node_id())
			.then(|| json!({"thread": run.thread_id}));
		assert_eq!(self.context, expected, "Run {}", run.id);
		Ok(run.id != self.hidden)
	}
	async fn run_reads_block(
		&mut self,
		_: &aidash_domain::RunInspection,
	) -> Result<Option<aidash_domain::run_state::RunReadsBlock>> {
		Ok(None)
	}
	async fn invocations(&mut self, _: Uuid, _: u64) -> Result<Vec<InvocationSummary>> {
		unreachable!()
	}
	async fn memory(&mut self, _: &RunMetadata) -> Result<Option<aidash_domain::memory::Binding>> {
		unreachable!()
	}
}
#[rstest]
#[tokio::test]
async fn many_runs_are_read_once_and_prepared_once_per_thread(repository: Repository) {
	let template = repository.0.lock().unwrap().raw.clone().unwrap();
	let raw = |run: u128, thread: u128, home: &str| {
		let mut raw = template.clone();
		raw.metadata.id = id(run);
		raw.metadata.thread_id = id(thread);
		raw.metadata.home_node = home.into();
		raw
	};
	let local = "aidash://local/brave-otter-k3m9q2xa";
	let mut scope = Many {
		raws: vec![
			raw(10, 100, local),
			raw(11, 100, local),
			raw(12, 101, local),
			raw(13, 102, "aidash://home"),
			raw(14, 100, local),
		],
		denied: id(101),
		hidden: id(14),
		context: None,
		calls: vec![],
	};
	let ids = [10, 11, 12, 13, 14, 15].map(id);
	let (visible, _) = visible_many_counted_in(&mut scope, &ids).await.unwrap();
	let shown: Vec<_> = ids
		.iter()
		.map(|key| visible[key].as_ref().map(|run| run.id))
		.collect();
	assert_eq!(
		shown,
		vec![Some(id(10)), Some(id(11)), None, Some(id(13)), None, None]
	);
	assert_eq!(
		scope.calls,
		vec![
			"runs",
			"prepare [13]",
			"thread 100",
			"prepare [10, 11, 14]",
			"thread 101",
		]
	);
}
