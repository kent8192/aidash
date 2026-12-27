//! Tool Batches driven through `Executor::advance` with an in-memory invocation
//! journal, scripted read providers and a shared Node `ToolSlots`.
use super::*;
use aidash_application::ports::bindings::BindingResolver;
use aidash_domain::invocation::InvocationState;
use aidash_domain::provider::ToolSpec;
use aidash_domain::tool::{
	Concurrency, ToolContract, builtin_contract,
	concurrency::{ConcurrentCall, OutputKind, Resource, ResourceClaim},
};
use futures_util::{FutureExt, future::BoxFuture};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::time::Duration;
use tokio::sync::{Barrier, Notify, watch};

/// The response epoch of every fixture response; journal keys embed it.
const EPOCH: i64 = 7;
/// How long a call waits for a sibling it must overlap with.
const RENDEZVOUS: Duration = Duration::from_secs(2);
/// Any advance taking longer has deadlocked.
const PATIENCE: Duration = Duration::from_secs(10);

/// What a scripted provider sees for one execution of one call.
struct Call {
	path: String,
	attempt: usize,
}
type Hook = Box<dyn Fn(&Lab, Call) -> BoxFuture<'static, Result<Value>> + Send + Sync>;

/// Observes every provider execution across the Runs and workers of one test.
struct Lab {
	hook: Hook,
	/// Admission, dispatch and lease changes in execution order.
	events: Mutex<Vec<String>>,
	attempts: Mutex<BTreeMap<String, usize>>,
	in_flight: AtomicUsize,
	max_in_flight: AtomicUsize,
	/// Executions dropped before their provider returned.
	dropped: AtomicUsize,
	/// The next N admissions fail as if the worker stopped after batch admission.
	admit_failures: AtomicUsize,
	/// The next N admissions are refused by policy, with a note if configured.
	admit_refusals: AtomicUsize,
	admit_policy: AtomicBool,
	cancel: watch::Sender<bool>,
}
impl Lab {
	fn new(
		hook: impl Fn(&Lab, Call) -> BoxFuture<'static, Result<Value>> + Send + Sync + 'static,
	) -> Arc<Self> {
		Arc::new(Self {
			hook: Box::new(hook),
			events: Mutex::new(vec![]),
			attempts: Mutex::new(BTreeMap::new()),
			in_flight: AtomicUsize::new(0),
			max_in_flight: AtomicUsize::new(0),
			dropped: AtomicUsize::new(0),
			admit_failures: AtomicUsize::new(0),
			admit_refusals: AtomicUsize::new(0),
			admit_policy: AtomicBool::new(false),
			cancel: watch::channel(false).0,
		})
	}
	fn echo() -> Arc<Self> {
		Self::new(|_, call| async move { Ok(read(&call.path)) }.boxed())
	}
	/// Each execution holds its slot until another execution joins it.
	fn rendezvous() -> Arc<Self> {
		let barrier = Arc::new(Barrier::new(2));
		Self::new(move |_, call| {
			let barrier = barrier.clone();
			async move {
				tokio::time::timeout(RENDEZVOUS, barrier.wait())
					.await
					.map_err(|_| Error::Unavailable(format!("{} never overlapped", call.path)))?;
				Ok(read(&call.path))
			}
			.boxed()
		})
	}
	/// Executions stay in flight long enough for siblings to start.
	fn lingering() -> Arc<Self> {
		Self::new(|_, call| {
			async move {
				tokio::time::sleep(Duration::from_millis(20)).await;
				Ok(read(&call.path))
			}
			.boxed()
		})
	}
	fn events(&self, kind: &str) -> Vec<String> {
		let prefix = format!("{kind}:");
		self.events
			.lock()
			.unwrap()
			.iter()
			.filter_map(|event| event.strip_prefix(&prefix).map(str::to_owned))
			.collect()
	}
	fn attempts(&self, key: &str) -> usize {
		self.attempts.lock().unwrap().get(key).copied().unwrap_or(0)
	}
	fn max_in_flight(&self) -> usize {
		self.max_in_flight.load(SeqCst)
	}
}
fn read(path: &str) -> Value {
	json!({"content": format!("contents of {path}")})
}

/// Map a Working Area file ID to the scripted path for that call.
fn scripted_path(input: &Value) -> String {
	if let Some(file_id) = input["file_id"].as_str() {
		let file_id = Uuid::parse_str(file_id).expect("fixture file ID");
		return format!("p{}", file_id.as_u128() - 1);
	}
	input["path"].as_str().expect("fixture path").to_owned()
}

/// Counts one execution or result recording in flight until it returns or is
/// dropped; both hold a database connection on a Node.
struct Flight<'a> {
	lab: &'a Lab,
	returned: bool,
}
impl<'a> Flight<'a> {
	fn enter(lab: &'a Lab) -> Self {
		let now = lab.in_flight.fetch_add(1, SeqCst) + 1;
		lab.max_in_flight.fetch_max(now, SeqCst);
		Self {
			lab,
			returned: false,
		}
	}
}
impl Drop for Flight<'_> {
	fn drop(&mut self) {
		self.lab.in_flight.fetch_sub(1, SeqCst);
		if !self.returned {
			self.lab.dropped.fetch_add(1, SeqCst);
		}
	}
}

/// A provider with a real builtin contract and test-chosen Resource Claims.
struct Probe {
	name: &'static str,
	contract: ToolContract,
	claims: Option<ConcurrentCall>,
	lab: Arc<Lab>,
}
impl Probe {
	async fn execute(&self, via: &str, input: Value, key: &str) -> Result<Value> {
		let path = scripted_path(&input);
		let attempt = {
			let mut attempts = self.lab.attempts.lock().unwrap();
			let attempt = attempts.entry(key.to_owned()).or_default();
			*attempt += 1;
			*attempt
		};
		self.lab.events.lock().unwrap().push(format!("{via}:{key}"));
		let mut flight = Flight::enter(&self.lab);
		let output = (self.lab.hook)(&self.lab, Call { path, attempt }).await;
		flight.returned = true;
		output
	}
}
#[async_trait]
impl ExecutionTool for Probe {
	fn agent_result(
		&self,
		receipt: Value,
		replay_safe: bool,
	) -> aidash_domain::agent_result::AgentResult {
		crate::agent::test_receipts::read(receipt, replay_safe)
	}
	fn specification(&self) -> ToolSpec {
		ToolSpec {
			name: self.name.into(),
			description: "Fixture read".into(),
			parameters: json!({"type":"object"}),
		}
	}
	fn contract(&self) -> ToolContract {
		self.contract.clone()
	}
	fn replay_safe(&self) -> bool {
		self.contract.replay_safe()
	}
	async fn invoke(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
		input: Value,
		key: &str,
	) -> Result<Value> {
		self.execute("invoke", input, key).await
	}
	fn concurrent_call(&self, input: &Value) -> Option<ConcurrentCall> {
		self.claims
			.clone()
			.filter(|_| !aidash_domain::tool::concurrency::scratch_file_read(self.name, input))
	}
	async fn admit(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
		input: Value,
	) -> Result<Value> {
		let path = scripted_path(&input);
		self.lab
			.events
			.lock()
			.unwrap()
			.push(format!("admit:{path}"));
		if self
			.lab
			.admit_failures
			.fetch_update(SeqCst, SeqCst, |left| left.checked_sub(1))
			.is_ok()
		{
			return Err(Error::Unavailable("worker stopped after admission".into()));
		}
		if self
			.lab
			.admit_refusals
			.fetch_update(SeqCst, SeqCst, |left| left.checked_sub(1))
			.is_ok()
		{
			if self.lab.admit_policy.load(SeqCst) {
				refusal_note::set(RefusalNote::new(RefusalCheck::Policy, Some("file.read")));
			}
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			));
		}
		Ok(input)
	}
	async fn dispatch(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
		admitted: Value,
		key: &str,
	) -> Result<Value> {
		self.execute("dispatch", admitted, key).await
	}
}
/// The contract a Run's Binding of a core operation dispatches with.
fn bound_contract(operation: &str) -> ToolContract {
	core_descriptor(NODE, operation)
		.unwrap()
		.declared_contract(reference(operation))
		.unwrap()
}
fn probe(lab: &Arc<Lab>, name: &'static str) -> Arc<dyn ExecutionTool> {
	let working_area = || ConcurrentCall {
		claims: vec![ResourceClaim::shared(Resource::WorkingArea)],
		output_bytes: 64,
		output: OutputKind::Text,
	};
	let (contract, claims) = match name {
		"file_read" | "file_search" => (builtin_contract(name).unwrap(), Some(working_area())),
		// A Run pinned before file_read declared SharedRead keeps it Sequential,
		// even though its provider still derives claims.
		"pinned_read" => {
			let mut sequential = builtin_contract("file_read").unwrap();
			sequential.behavior.concurrency = Concurrency::Sequential;
			let pinned = builtin_contract("file_read")
				.unwrap()
				.pinned(&sequential.digest().unwrap())
				.unwrap()
				.expect("pre-concurrency pin is accepted");
			(pinned, Some(working_area()))
		}
		"shell" | "workspace_read" => (builtin_contract(name).unwrap(), None),
		// As a Binding resolves it: the contract names the descriptor.
		"journal_query" => (bound_contract(name), None),
		"unsafe_test" => (builtin_contract("live_preview_start").unwrap(), None),
		// An Authority Change, such as `node_create` (#1012), without its
		// Tool call approval so the fixture reaches the call at once.
		"authority_test" => {
			let mut contract = builtin_contract("live_preview_start").unwrap();
			contract.behavior.authority_change = true;
			(contract, None)
		}
		_ => unreachable!("fixture tool {name}"),
	};
	Arc::new(Probe {
		name,
		contract,
		claims,
		lab: lab.clone(),
	})
}

#[derive(Clone)]
struct Invocation {
	name: String,
	status: &'static str,
	result: Option<Value>,
	replay_safe: bool,
	delivery_failures: u32,
	delivery_pending: bool,
	agent_refusal: bool,
	uncertain_reason: Option<String>,
}

/// One worker's view of one Run: store, Home, guard and Node slots in memory.
#[derive(Clone)]
struct Bench(Arc<Desk>);
struct Desk {
	token: Uuid,
	task: Task,
	lab: Arc<Lab>,
	tools: Tools,
	parallelism: usize,
	slots: Option<ToolSlots>,
	denied: Mutex<BTreeSet<String>>,
	/// Calls naming a definition the Registry lacks: the gate answers `NotFound` (#813).
	missing: Mutex<BTreeSet<String>>,
	/// Calls naming a row the gate hides from the caller.
	hidden: Mutex<BTreeSet<String>>,
	/// Calls the gate refuses with an Authority Pause (the Tenant policy denies them).
	refused: Mutex<BTreeSet<String>>,
	/// Every call the gate was asked about.
	consulted: Mutex<Vec<String>>,
	/// Run messages accepted so far, newest last.
	inputs: Mutex<Vec<aidash_domain::run_input::RunInput>>,
	journal: Mutex<BTreeMap<String, Invocation>>,
	/// Every batch admission: its keys and the Run persisted with it.
	admissions: Mutex<Vec<(Vec<String>, Run)>>,
	/// Sequential `invocation_start` keys.
	starts: Mutex<Vec<String>>,
	finishes: Mutex<Vec<(String, Value)>>,
	saves: Mutex<Vec<(String, Run)>>,
	reports: Mutex<Vec<(String, Value)>>,
	/// Whether this test expects lease suspension and resumption. Only tests
	/// exercising those boundaries opt in and check the ordered `lease:` events.
	releases: std::sync::atomic::AtomicBool,
	/// Whether the Run's authority is withdrawn while its lease is given up.
	withdrawn: std::sync::atomic::AtomicBool,
	/// Whether `begin_in_flight_call` and `resume_in_flight` record distinct events.
	track_in_flight: std::sync::atomic::AtomicBool,
	/// How many times `begin_in_flight_call` answers `Ok(None)` (Authority Change raised).
	in_flight_yields: AtomicUsize,
	/// Expected Visibility Epoch supplied through `ExecutionVisibility::expected_epoch`.
	expected_epoch: Mutex<Option<aidash_application::task_group::ExpectedVisibilityEpoch>>,
}
impl Bench {
	fn lease(&self, event: &str) -> Result<()> {
		if !self.0.releases.load(SeqCst) {
			unexpected(event);
		}
		self.0
			.lab
			.events
			.lock()
			.unwrap()
			.push(format!("lease:{event}"));
		Ok(())
	}
	fn deny(&self, call: &str) {
		self.0.denied.lock().unwrap().insert(call.into());
	}
	fn miss(&self, call: &str) {
		self.0.missing.lock().unwrap().insert(call.into());
	}
	fn hide(&self, call: &str) {
		self.0.hidden.lock().unwrap().insert(call.into());
	}
	/// A person's Run message the Run accepted after its response was stored.
	fn accept_message(&self, seq: i64, content: &str) {
		self.0
			.inputs
			.lock()
			.unwrap()
			.push(aidash_domain::run_input::RunInput {
				seq,
				sender: "alice".into(),
				content: content.into(),
				idempotency_key: format!("human:{seq}"),
				message_id: None,
				reference_only: false,
				is_data: false,
			});
	}
	fn refuse(&self, call: &str) {
		self.0.refused.lock().unwrap().insert(call.into());
	}
	fn consulted(&self) -> Vec<String> {
		self.0.consulted.lock().unwrap().clone()
	}
	fn seed(&self, key: &str, status: &'static str, result: Option<Value>) {
		self.0.journal.lock().unwrap().insert(
			key.into(),
			Invocation {
				name: "file_read".into(),
				status,
				// A journaled success is stored as an Agent result.
				result: result.map(|value| {
					if aidash_domain::agent_result::Recorded::read(&value).is_some() {
						value
					} else {
						json!({"status":"done","data":value})
					}
				}),
				replay_safe: true,
				delivery_failures: 0,
				delivery_pending: false,
				agent_refusal: false,
				uncertain_reason: None,
			},
		);
	}
	fn status(&self, key: &str) -> (&'static str, Option<Value>) {
		let journal = self.0.journal.lock().unwrap();
		let invocation = journal.get(key).expect("journaled invocation");
		(invocation.status, invocation.result.clone())
	}
	fn admitted(&self) -> Vec<Vec<String>> {
		let admissions = self.0.admissions.lock().unwrap();
		admissions.iter().map(|(keys, _)| keys.clone()).collect()
	}
	/// The Run as the admission transaction persisted it.
	fn admitted_run(&self) -> Run {
		self.0.admissions.lock().unwrap().last().unwrap().1.clone()
	}
	fn starts(&self) -> Vec<String> {
		self.0.starts.lock().unwrap().clone()
	}
	fn finished(&self) -> Vec<String> {
		let finishes = self.0.finishes.lock().unwrap();
		finishes.iter().map(|(key, _)| key.clone()).collect()
	}
	fn saved(&self) -> Vec<String> {
		let saves = self.0.saves.lock().unwrap();
		saves.iter().map(|(event, _)| event.clone()).collect()
	}
	fn reports(&self) -> Vec<(String, Value)> {
		self.0.reports.lock().unwrap().clone()
	}
}
fn bench(
	lab: &Arc<Lab>,
	names: &[&'static str],
	parallelism: usize,
	slots: Option<ToolSlots>,
) -> (Bench, Run) {
	let now = "2026-10-02T00:00:00Z".parse().unwrap();
	let token = Uuid::new_v4();
	let thread = Uuid::new_v4();
	let task = Uuid::new_v4();
	let tool_calls = names
		.iter()
		.enumerate()
		.map(|(index, name)| ToolCall {
			id: format!("call-{index}"),
			name: (*name).into(),
			arguments: match *name {
				"file_read" | "pinned_read" => json!({
					"file_id": Uuid::from_u128(index as u128 + 1),
					"representation": "text",
				}),
				"file_search" => json!({
					"query": "contents", "mode": "literal", "scope": "working",
					"path": format!("p{index}"),
				}),
				_ => json!({"path": format!("p{index}")}),
			},
		})
		.collect();
	let run = Run {
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		id: Uuid::new_v4(),
		task_id: task,
		thread_id: thread,
		home_node: "aidash://fixture".into(),
		agent_id: "agent".into(),
		agent_version: "1.0.0".into(),
		state_version: StateVersion::default(),
		state: RunState::ToolCall(Box::new(ToolCallState {
			response: ModelResponse {
				tool_calls,
				..Default::default()
			},
			response_epoch: EPOCH,
			request_window: 1_000_000,
			..Default::default()
		})),
		recovery: RecoveryState::default(),
		control: RunControl::Active,
		context: Context::default(),
		step: 3,
		revision: 3,
		observed_input_seq: 0,
		ledger_worker_ready: true,
		control_revision: 0,
		control_source: Default::default(),
		causes: Default::default(),
		lease_owner: Some(token),
		updated_at: now,
	};
	let tools = names
		.iter()
		.map(|name| ((*name).to_owned(), probe(lab, name)))
		.collect();
	let desk = Desk {
		token,
		task: Task {
			id: task,
			thread_id: thread,
			title: "Task".into(),
			description: "Fixture task".into(),
			status: TaskStatus::Running,
			goal: None,
			outcome: None,
			outcome_reason: None,
			requirements: json!({}),
			owner: None,
			created_by: "human".into(),
			dependencies: vec![],
			parent_id: None,
			task_model: None,
			started_by_duty: None,
			revision: 0,
			created_at: now,
		},
		lab: lab.clone(),
		tools,
		parallelism,
		slots,
		denied: Mutex::new(BTreeSet::new()),
		missing: Mutex::new(BTreeSet::new()),
		hidden: Mutex::new(BTreeSet::new()),
		refused: Mutex::new(BTreeSet::new()),
		consulted: Mutex::new(vec![]),
		inputs: Mutex::new(vec![]),
		journal: Mutex::new(BTreeMap::new()),
		admissions: Mutex::new(vec![]),
		starts: Mutex::new(vec![]),
		finishes: Mutex::new(vec![]),
		saves: Mutex::new(vec![]),
		reports: Mutex::new(vec![]),
		releases: std::sync::atomic::AtomicBool::new(false),
		withdrawn: std::sync::atomic::AtomicBool::new(false),
		track_in_flight: std::sync::atomic::AtomicBool::new(false),
		in_flight_yields: AtomicUsize::new(0),
		expected_epoch: Mutex::new(None),
	};
	(Bench(Arc::new(desk)), run)
}
fn key(run: &Run, index: usize) -> String {
	format!("{}:{EPOCH}:{index}", run.id)
}
fn keys(run: &Run, indexes: impl IntoIterator<Item = usize>) -> Vec<String> {
	indexes.into_iter().map(|index| key(run, index)).collect()
}
/// The adopted Context Journal: call ids and results, in history order.
fn adopted(run: &Run) -> Vec<(String, Value)> {
	run.context
		.events()
		.filter_map(|event| match event {
			ContextEvent::Tool { call, result, .. } => Some((
				call.id.clone(),
				aidash_domain::agent_result::payload(result).clone(),
			)),
			_ => None,
		})
		.collect()
}
fn expected(results: &[(usize, Value)]) -> Vec<(String, Value)> {
	results
		.iter()
		.map(|(index, result)| (format!("call-{index}"), result.clone()))
		.collect()
}
/// `(cursor, batch_end)` of the Run's ToolCall state.
fn progress(run: &Run) -> (usize, Option<usize>) {
	let state = run.state.tool().unwrap();
	(state.cursor, state.batch_end)
}
async fn advance(bench: &Bench, run: &mut Run) -> Result<()> {
	tokio::time::timeout(
		PATIENCE,
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				Executor::new(bench)
					.advance(outside, run, bench.0.token, &mut bench.clone())
					.await
			},
		)),
	)
	.await
	.expect("advance finishes without deadlock")
}

#[async_trait]
impl ExecutionStore for Bench {
	async fn unfinished_owned_tasks(&self, _: &Run) -> Result<u64> {
		Ok(0)
	}
	async fn wait_events(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
		_: i64,
		_: &aidash_domain::WaitFilter,
	) -> Result<WaitEvents> {
		Ok(WaitEvents::default())
	}
	async fn save_run(
		&self,
		run: &Run,
		token: Uuid,
		event: aidash_domain::run_state::RunEventKind,
	) -> Result<()> {
		assert_eq!(token, self.0.token);
		self.0
			.saves
			.lock()
			.unwrap()
			.push((event.as_str().to_owned(), run.clone()));
		Ok(())
	}
	async fn emit(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_thread: Option<Uuid>,
		_kind: &str,
		_data: Value,
	) -> Result<Event> {
		unexpected("ExecutionStore.emit")
	}
	async fn start_inference(
		&self,
		_run: &Run,
		_token: Uuid,
		_attempt: InferenceAttemptId,
	) -> Result<()> {
		unexpected("ExecutionStore.start_inference")
	}
	async fn append_inference_progress(
		&self,
		_run: &Run,
		_token: Uuid,
		_attempt: InferenceAttemptId,
		_batch: &[InferenceProgress],
	) -> Result<()> {
		unexpected("ExecutionStore.append_inference_progress")
	}
	async fn finish_inference(
		&self,
		_run: &Run,
		_token: Uuid,
		_attempt: InferenceAttemptId,
		_outcome: ProgressOutcome,
	) -> Result<()> {
		unexpected("ExecutionStore.finish_inference")
	}
	async fn run_inputs(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: Uuid,
	) -> Result<Vec<aidash_domain::run_input::RunInput>> {
		Ok(self.0.inputs.lock().unwrap().clone())
	}
	async fn begin_final_completion(&self, _run: &Run, _token: Uuid) -> Result<bool> {
		unexpected("ExecutionStore.begin_final_completion")
	}
	async fn human_request(
		&self,
		_run: &Run,
		_kind: &str,
		_prompt: &str,
		_key: &str,
	) -> Result<HumanRequest> {
		unexpected("ExecutionStore.human_request")
	}
	async fn human_request_by_id(&self, _id: Uuid) -> Result<HumanRequest> {
		unexpected("ExecutionStore.human_request_by_id")
	}
	async fn invocation_start(
		&self,
		_run: &Run,
		token: Uuid,
		key: &str,
		name: &str,
		_input: &Value,
		replay_safe: bool,
	) -> Result<InvocationOutcome> {
		assert_eq!(token, self.0.token);
		self.0.starts.lock().unwrap().push(key.into());
		let mut journal = self.0.journal.lock().unwrap();
		if let Some(existing) = journal.get_mut(key) {
			assert_eq!(existing.name, name);
			let unexecuted = existing.status == "REFUSED"
				|| (existing.status == "STARTED"
					&& existing.delivery_pending
					&& existing.uncertain_reason.is_none());
			let uncertain_reason = existing.uncertain_reason.clone();
			if existing.status == "STARTED" && (existing.delivery_pending || existing.replay_safe) {
				existing.uncertain_reason = (!unexecuted).then(|| "dispatched".to_owned());
			}
			if existing.status == "REFUSED" {
				existing.status = "STARTED";
				existing.result = None;
			}
			let retrying = std::mem::take(&mut existing.delivery_pending);
			let status = if existing.status == "STARTED" && !existing.replay_safe && !retrying {
				"UNCERTAIN"
			} else {
				existing.status
			};
			return Ok(InvocationOutcome {
				status: status.parse().unwrap(),
				result: existing.result.clone(),
				agent_refusal: existing.agent_refusal,
				uncertain_reason,
				retrying,
				unexecuted,
			});
		}
		journal.insert(
			key.into(),
			Invocation {
				name: name.into(),
				status: "STARTED",
				result: None,
				replay_safe,
				delivery_failures: 0,
				delivery_pending: false,
				agent_refusal: false,
				uncertain_reason: None,
			},
		);
		Ok(InvocationOutcome {
			status: InvocationState::Started,
			result: None,
			agent_refusal: false,
			uncertain_reason: None,
			retrying: false,
			unexecuted: true,
		})
	}
	async fn invocation_dispatched(&self, _: &Run, token: Uuid, key: &str) -> Result<bool> {
		assert_eq!(token, self.0.token);
		let rounds = format!("{key}:mcp:");
		Ok(self.0.journal.lock().unwrap().iter().any(|(saved, row)| {
			let open = matches!(row.status, "STARTED" | "UNCERTAIN")
				&& (!row.delivery_pending || row.uncertain_reason.is_some());
			let finished = row.status == "COMPLETED"
				&& row
					.result
					.as_ref()
					.is_none_or(|result| result["error"]["may_have_run"] != false);
			(saved == key || saved.starts_with(&rounds)) && (open || finished)
		}))
	}
	async fn invocation_unplaced(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
		token: Uuid,
		key: &str,
	) -> Result<()> {
		assert_eq!(token, self.0.token);
		let mut journal = self.0.journal.lock().unwrap();
		let row = journal.get_mut(key).unwrap();
		assert_eq!(row.status, "STARTED");
		row.delivery_pending = true;
		Ok(())
	}
	async fn invocation_not_delivered(&self, _run: &Run, token: Uuid, key: &str) -> Result<u32> {
		assert_eq!(token, self.0.token);
		let mut journal = self.0.journal.lock().unwrap();
		let entry = journal.get_mut(key).unwrap();
		entry.delivery_failures += 1;
		entry.delivery_pending = true;
		Ok(entry.delivery_failures)
	}
	async fn invocation_refused(
		&self,
		_run: &Run,
		token: Uuid,
		key: &str,
		refusal: &aidash_domain::tool::AuthorityRefusal,
	) -> Result<()> {
		self.batch_admission_refused(_run, token, key, &[key], refusal)
			.await
	}
	async fn batch_admission_refused(
		&self,
		_run: &Run,
		token: Uuid,
		refused_key: &str,
		undispatched: &[&str],
		refusal: &aidash_domain::tool::AuthorityRefusal,
	) -> Result<()> {
		assert_eq!(token, self.0.token);
		let mut journal = self.0.journal.lock().unwrap();
		for &key in undispatched {
			let entry = journal.get_mut(key).unwrap();
			if entry.status == "STARTED" {
				entry.status = "REFUSED";
				let pause = if key == refused_key {
					aidash_domain::tool::AdmissionPause::Refused(refusal)
				} else {
					aidash_domain::tool::AdmissionPause::Sibling
				};
				entry.result = Some(
					aidash_domain::agent_result::AgentReply::new(
						aidash_domain::agent_result::AgentResult::rejected(&pause),
						std::time::Duration::ZERO,
					)
					.stored()?,
				);
			}
		}
		Ok(())
	}
	async fn invocation_answer_lost(&self, _run: &Run, token: Uuid, key: &str) -> Result<()> {
		assert_eq!(token, self.0.token);
		self.0
			.journal
			.lock()
			.unwrap()
			.get_mut(key)
			.unwrap()
			.uncertain_reason = Some("answer_lost".into());
		Ok(())
	}
	async fn invocation_start_batch(
		&self,
		run: &Run,
		token: Uuid,
		calls: &[BatchInvocation<'_>],
	) -> Result<Vec<InvocationOutcome>> {
		assert_eq!(token, self.0.token);
		let state = run.state.tool().unwrap();
		assert_eq!(
			state.batch_end,
			Some(state.cursor + calls.len()),
			"admission persists the batch end with the journal rows"
		);
		self.0.admissions.lock().unwrap().push((
			calls.iter().map(|call| call.key.to_owned()).collect(),
			run.clone(),
		));
		let mut journal = self.0.journal.lock().unwrap();
		Ok(calls
			.iter()
			.map(|call| {
				let unexecuted = journal.get(call.key).is_none_or(|row| {
					row.status == "REFUSED"
						|| (row.status == "STARTED"
							&& row.delivery_pending
							&& row.uncertain_reason.is_none())
				});
				let invocation = journal.entry(call.key.into()).or_insert(Invocation {
					name: call.name.into(),
					status: "STARTED",
					result: None,
					replay_safe: true,
					delivery_failures: 0,
					delivery_pending: false,
					agent_refusal: false,
					uncertain_reason: None,
				});
				assert_eq!(invocation.name, call.name);
				if invocation.status == "REFUSED" {
					invocation.status = "STARTED";
					invocation.result = None;
				}
				InvocationOutcome {
					status: invocation.status.parse().unwrap(),
					result: invocation.result.clone(),
					agent_refusal: invocation.agent_refusal,
					uncertain_reason: invocation.uncertain_reason.clone(),
					retrying: std::mem::take(&mut invocation.delivery_pending),
					unexecuted,
				}
			})
			.collect())
	}
	async fn finish_tool_result(
		&self,
		_run: &Run,
		token: Uuid,
		key: &str,
		output: &Value,
		agent_refusal: bool,
	) -> Result<Value> {
		assert_eq!(token, self.0.token);
		let mut flight = Flight::enter(&self.0.lab);
		{
			let mut journal = self.0.journal.lock().unwrap();
			let invocation = journal
				.get_mut(key)
				.expect("finished invocation was started");
			if invocation.status == "COMPLETED" {
				assert_eq!(invocation.result.as_ref(), Some(output));
			} else {
				assert_eq!(invocation.status, "STARTED");
				invocation.status = "COMPLETED";
				invocation.result = Some(output.clone());
				invocation.agent_refusal = agent_refusal;
				self.0
					.finishes
					.lock()
					.unwrap()
					.push((key.into(), output.clone()));
			}
		}
		// The recording connection stays busy after the row is written.
		tokio::time::sleep(Duration::from_millis(10)).await;
		flight.returned = true;
		Ok(output.clone())
	}
	async fn reconciliation_request(
		&self,
		_run: &mut Run,
		_token: Uuid,
		_key: &str,
		_prompt: &str,
	) -> Result<()> {
		unexpected("ExecutionStore.reconciliation_request")
	}
	async fn record_usage_dispatch(
		&self,
		_run: &Run,
		_token: Uuid,
		_dispatch: &UsageDispatch,
	) -> Result<()> {
		unexpected("ExecutionStore.record_usage_dispatch")
	}
	async fn complete_usage_record(
		&self,
		_run: &Run,
		_attempt: Uuid,
		_outcome: &UsageOutcome,
	) -> Result<()> {
		unexpected("ExecutionStore.complete_usage_record")
	}
	async fn run_message_has_media(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_messages: &[Uuid],
	) -> Result<bool> {
		Ok(false)
	}
	async fn context_journal(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: Uuid,
		_from: u64,
		_through: u64,
	) -> Result<Vec<aidash_domain::context::HistoryEntry>> {
		unexpected("ExecutionStore.context_journal")
	}
	async fn journal_context(&self, _run: &Run, _token: Uuid) -> Result<()> {
		unexpected("ExecutionStore.journal_context")
	}
	async fn begin_compaction(
		&self,
		_run: &Run,
		_token: Uuid,
		_attempt: &aidash_domain::context::recovery::Attempt,
		_allowance: aidash_domain::context::recovery::SummaryAllowance,
	) -> Result<()> {
		unexpected("ExecutionStore.begin_compaction")
	}
	async fn settle_compaction(
		&self,
		_run: &Run,
		_token: Uuid,
		_attempt: Uuid,
		_settlement: &aidash_domain::context::recovery::Settlement,
	) -> Result<()> {
		unexpected("ExecutionStore.settle_compaction")
	}
	async fn adopt_compaction(
		&self,
		_run: &Run,
		_token: Uuid,
		_attempt: Uuid,
		_settlement: &aidash_domain::context::recovery::Settlement,
	) -> Result<()> {
		unexpected("ExecutionStore.adopt_compaction")
	}
}

#[async_trait]
impl ExecutionCatalog for Bench {
	async fn get_for_run(&self, _run: &Run, id: &str, _version: &str) -> Result<Entry> {
		Ok(serde_json::from_value(
			json!({"id":id,"version":"1.0.0","kind":"agent","name":{"en":id},"description":{"en":"Fixture"},"config":{
				"provider":"openrouter","model_id":"fixture","endpoint":"http://fixture.invalid/v1","context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}
			}}),
		)?)
	}
	fn skill_instructions(&self, _entry: &Entry) -> Result<String> {
		unexpected("ExecutionCatalog.skill_instructions")
	}
	fn content_digest(&self, content: &str) -> String {
		aidash_domain::registry::rules::digest(&json!(content))
	}
}

#[async_trait]
impl ExecutionHome for Bench {
	fn local(&self) -> bool {
		true
	}
	fn has_local_authority(&self) -> bool {
		false
	}
	async fn task(&self, _outside: &mut aidash_application::OutsideTx) -> Result<Task> {
		Ok(self.0.task.clone())
	}
	async fn claim(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_task: &Task,
		_agent: &Entry,
	) -> Result<Task> {
		unexpected("ExecutionHome.claim")
	}
	async fn transition(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_next: TaskStatus,
	) -> Result<Task> {
		unexpected("ExecutionHome.transition")
	}
	async fn read_record(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_kind: &str,
		_id: &str,
	) -> Result<Value> {
		unexpected("ExecutionHome.read_record")
	}
	async fn read_record_chunk(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_kind: &str,
		_id: &str,
		_offset: usize,
		_maximum: usize,
	) -> Result<Value> {
		unexpected("ExecutionHome.read_record_chunk")
	}
	async fn observation(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_offset: usize,
		_limit: usize,
	) -> Result<Value> {
		unexpected("ExecutionHome.observation")
	}
	async fn step_observation(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_offset: usize,
		_limit: usize,
	) -> Result<Value> {
		unexpected("ExecutionHome.step_observation")
	}
	async fn observation_fitted(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_offset: usize,
		_limit: usize,
		_fits: &ObservationFit<'_>,
	) -> Result<Option<(usize, Value)>> {
		unexpected("ExecutionHome.observation_fitted")
	}
	async fn child_summary(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_parent: Uuid,
	) -> Result<ChildTaskSummary> {
		unexpected("ExecutionHome.child_summary")
	}
	async fn complete(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_key: &str,
		_completion: &aidash_domain::deliverable::Completion,
		_abandon: &[Uuid],
	) -> Result<aidash_domain::deliverable::Completion> {
		unexpected("ExecutionHome.complete")
	}
	async fn abandon_unassigned(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_parent: Uuid,
		_ids: &[Uuid],
	) -> Result<Vec<Uuid>> {
		unexpected("ExecutionHome.abandon_unassigned")
	}
	async fn report(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		key: &str,
		kind: &str,
		data: Value,
	) -> Result<()> {
		assert_eq!(kind, "remote.tool.completed");
		self.0
			.reports
			.lock()
			.unwrap()
			.push((key.into(), data["result"].clone()));
		Ok(())
	}
	async fn response_message(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_token: Uuid,
		_input_sequence: i64,
		_key: &str,
		_text: &str,
	) -> Result<()> {
		unexpected("ExecutionHome.response_message")
	}
}

#[async_trait]
impl ExecutionAuthority for Bench {
	async fn share_lease(&self) -> aidash_application::task_group::LentLease {
		aidash_application::task_group::LentLease::unheld()
	}
	fn is_remote(&self) -> bool {
		false
	}
	async fn action(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		action: &str,
		_kind: &str,
		_id: Uuid,
	) -> Result<()> {
		unexpected(action)
	}
	async fn inference(&self, _outside: &mut aidash_application::OutsideTx) -> Result<()> {
		unexpected("ExecutionAuthority.inference")
	}
	async fn tool(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		call: &ToolCall,
		_contract: &ToolContract,
	) -> Result<()> {
		self.0.consulted.lock().unwrap().push(call.id.clone());
		if self.0.refused.lock().unwrap().contains(&call.id) {
			return Err(Error::AuthorityRefused(Box::new(
				aidash_domain::tool::AuthorityRefusal {
					tool: call.name.clone(),
					check: aidash_domain::tool::RefusalCheck::Policy,
					action: Some("task.delegate".into()),
					subject: None,
					call: None,
				},
			)));
		}
		if self.0.denied.lock().unwrap().contains(&call.id) {
			return Err(Error::Invalid(format!("{} revoked", call.id)));
		}
		if self.0.missing.lock().unwrap().contains(&call.id) {
			return Err(Error::NotFound(format!("{} names no definition", call.id)));
		}
		if self.0.hidden.lock().unwrap().contains(&call.id) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
		Ok(())
	}
	async fn human_read(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_id: Uuid,
	) -> Result<()> {
		unexpected("ExecutionAuthority.human_read")
	}
	async fn tool_call_approval(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
		_request: ToolCallRequest,
	) -> Result<ToolCallApproval> {
		unexpected("ExecutionAuthority.tool_call_approval")
	}
	async fn approval_mode(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
	) -> Result<Option<aidash_domain::approval_rules::ApprovalMode>> {
		unexpected("ExecutionAuthority.approval_mode")
	}
	async fn answer_deadline(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
	) -> Result<Option<i64>> {
		unexpected("ExecutionAuthority.answer_deadline")
	}
	async fn approval_judgement(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
		_approval: Uuid,
	) -> Result<Option<aidash_application::capabilities::approvals::JudgeRequest>> {
		unexpected("ExecutionAuthority.approval_judgement")
	}
	async fn settle_judgement(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
		_approval: Uuid,
		_settlement: aidash_application::capabilities::approvals::Settlement,
	) -> Result<bool> {
		unexpected("ExecutionAuthority.settle_judgement")
	}
	async fn model_media(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_request: MediaRequest<'_>,
	) -> Result<Vec<ContentPart>> {
		unexpected("ExecutionAuthority.model_media")
	}
	async fn human_message_media(
		&self,
		_: &mut aidash_application::OutsideTx,
		_messages: &[(i64, Uuid)],
		_model: &ModelConfig,
	) -> Result<HumanMediaBatch> {
		unexpected("ExecutionAuthority.human_message_media")
	}
	async fn admit_inference(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_token: Uuid,
		_request: &ModelRequest,
	) -> Result<Option<Box<dyn InferenceReservation>>> {
		unexpected("ExecutionAuthority.admit_inference")
	}
	async fn release(&self) -> Result<()> {
		self.lease("authority.release")
	}
	async fn begin_in_flight_call(&self) -> Result<Option<Box<dyn InFlightHold>>> {
		if !self.0.track_in_flight.load(SeqCst) {
			struct Quiet;
			#[async_trait]
			impl InFlightHold for Quiet {
				async fn release(self: Box<Self>) {}
			}
			return Ok(Some(Box::new(Quiet)));
		}
		if self
			.0
			.in_flight_yields
			.fetch_update(SeqCst, SeqCst, |n| n.checked_sub(1))
			.is_ok()
		{
			self.lease("in_flight.yield")?;
			return Ok(None);
		}
		self.lease("in_flight.acquire")?;
		struct Tracked(Bench);
		#[async_trait]
		impl InFlightHold for Tracked {
			async fn release(self: Box<Self>) {
				let _ = self.0.lease("in_flight.release");
			}
		}
		Ok(Some(Box::new(Tracked(self.clone()))))
	}
	async fn recheck_inference(&self) -> Result<()> {
		unexpected("ExecutionAuthority.recheck_inference")
	}
	async fn resume(&self, _outside: &mut aidash_application::OutsideTx) -> Result<()> {
		self.lease("authority.resume")?;
		if self.0.withdrawn.load(SeqCst) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		Ok(())
	}
}

#[async_trait]
impl ExecutionVisibility for Bench {
	fn expected_epoch(&self) -> Option<aidash_application::task_group::ExpectedVisibilityEpoch> {
		*self.0.expected_epoch.lock().unwrap()
	}
	async fn suspend(&mut self) -> Result<()> {
		self.lease("visibility.suspend")
	}
	async fn resume(&mut self, _outside: &mut aidash_application::OutsideTx) -> Result<()> {
		self.lease("visibility.resume")
	}
	async fn resume_in_flight(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<()> {
		if self.0.track_in_flight.load(SeqCst) {
			self.lease("visibility.resume_in_flight")
		} else {
			self.resume(outside).await
		}
	}
}

#[async_trait]
impl BindingResolver for Bench {
	async fn tools(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
	) -> Result<Tools> {
		Ok(self.0.tools.clone())
	}
}

#[async_trait]
impl ExecutionEnvironment for Bench {
	fn context_source_plan(&self, _run: &Run) -> Result<Vec<PlannedContextSource>> {
		Ok(super::fixture_source_plan(false, false, false))
	}
	async fn context_source(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		source: &ContextSourceHandle,
		_worker: Uuid,
		frame: ContextSourceFrame<'_>,
	) -> SemanticContextRead {
		let result = match source.as_str() {
			"thread" => self
				.home(run)
				.step_observation(outside, 0, context::observation::DEFAULT_LIMIT)
				.await
				.map(Some),
			"semantic_memory" => {
				return self.semantic_context(frame).await;
			}
			_ => unexpected("unknown planned context source"),
		};
		SemanticContextRead {
			selections: vec![],
			contributions: vec![],
			thread_retrieved: false,
			result,
		}
	}

	fn node_id(&self) -> &str {
		"aidash://fixture"
	}
	fn store(&self) -> &dyn ExecutionStore {
		self
	}
	fn catalog(&self) -> &dyn ExecutionCatalog {
		self
	}
	fn authority(&self) -> Option<&dyn ExecutionAuthority> {
		Some(self)
	}
	fn home(&self, _run: &Run) -> Box<dyn ExecutionHome> {
		Box::new(self.clone())
	}
	fn agent(&self, _entry: &Entry) -> Result<ExecutionAgent> {
		Ok(ExecutionAgent {
			reference_files: 0,
			model: EntityRef {
				id: "model".into(),
				version: "1.0.0".into(),
			},
			instructions: "Read the files".into(),
			knowledge_digest: None,
			tools: vec![],
			skills: vec![],

			conversation_memory: false,
			context_policy: None,
			tool_parallelism: self.0.parallelism,
			harness_contract: aidash_domain::harness_contract::HarnessContract::from_omitted(),
			prompt_cache: Default::default(),
			prompt_cache_ttl: Default::default(),
		})
	}
	fn tool_slots(&self) -> Option<&ToolSlots> {
		self.0.slots.as_ref()
	}
	fn provider(&self, _model: ModelConfig) -> Result<Arc<dyn ModelProvider>> {
		unexpected("ExecutionEnvironment.provider")
	}
	fn binding_resolver(&self) -> &dyn BindingResolver {
		self
	}

	async fn recheck_source_observation(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
		_content: &Value,
	) -> Result<()> {
		unexpected("ExecutionEnvironment.recheck_source_observation")
	}

	async fn direct_skills(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
	) -> Result<Vec<aidash_domain::exposure::DirectSkill>> {
		Ok(vec![])
	}
	async fn direct_skill_body(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
		_skill_id: Uuid,
		_digest: &str,
	) -> Result<Option<String>> {
		unexpected("ExecutionEnvironment.direct_skill_body")
	}
	async fn source_revision(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_source: &ContextSourceHandle,
		_run: &Run,
	) -> Result<Option<i64>> {
		unexpected("ExecutionEnvironment.skill_revision")
	}
	async fn cache_scope(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
	) -> Result<aidash_domain::projection::CacheScope> {
		Ok(aidash_domain::projection::CacheScope {
			tenant: "fixture".into(),
			key_version: 1,
		})
	}
	async fn retrieval_scope(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
	) -> Result<RetrievalScope> {
		unexpected("ExecutionEnvironment.retrieval_scope")
	}
	async fn source_retrieval_key(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
		_bindings: &str,
		_frame: ContextSourceFrame<'_>,
	) -> Result<RetrievalKey> {
		unexpected("ExecutionEnvironment.source_retrieval_key")
	}

	async fn run_message_limit(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
	) -> Result<usize> {
		Ok(16000)
	}
	async fn deliver_run_messages(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
	) -> Result<()> {
		Ok(())
	}
	async fn reconcile_run_messages(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
	) -> Result<()> {
		Ok(())
	}
	async fn require_terminal_safe_delivery(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
	) -> Result<()> {
		Ok(())
	}
	async fn transition_terminal_run_messages(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
		_status: TaskStatus,
	) -> Result<TaskStatus> {
		unexpected("ExecutionEnvironment.transition_terminal_run_messages")
	}
	async fn wait_for_inference_interruption(
		&self,
		_run: Uuid,
		included_input_seq: i64,
	) -> Result<InferenceInterruption> {
		// A Tool Batch waits only for cancellation; no input supersedes it.
		assert_eq!(included_input_seq, i64::MAX);
		let mut cancelled = self.0.lab.cancel.subscribe();
		cancelled
			.wait_for(|cancelled| *cancelled)
			.await
			.map_err(|_| Error::Conflict("cancellation channel closed".into()))?;
		Ok(InferenceInterruption::Cancelled)
	}
	fn watch_inference_interruption(
		&self,
		run: Uuid,
		included_input_seq: i64,
	) -> std::pin::Pin<
		Box<dyn std::future::Future<Output = Result<InferenceInterruption>> + Send + 'static>,
	> {
		let bench = self.clone();
		Box::pin(async move {
			bench
				.wait_for_inference_interruption(run, included_input_seq)
				.await
		})
	}
	async fn summary_dependencies_current(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
		_dependencies: &aidash_domain::context::summary::SummaryDependencies,
	) -> Result<bool> {
		unexpected("ExecutionEnvironment.summary_dependencies_current")
	}
}

#[tokio::test]
async fn batched_reads_execute_concurrently_and_are_adopted_once() {
	// Arrange: each call blocks until its sibling is in flight too.
	let lab = Lab::rendezvous();
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_search"],
		2,
		Some(ToolSlots::new(2)),
	);
	// Act
	advance(&bench, &mut run).await.unwrap();
	// Assert
	assert_eq!(lab.max_in_flight(), 2);
	assert_eq!(bench.admitted(), [keys(&run, 0..2)]);
	assert!(bench.starts().is_empty());
	assert_eq!(lab.events("dispatch"), keys(&run, 0..2));
	assert_eq!(adopted(&run), expected(&[(0, read("p0")), (1, read("p1"))]));
	assert_eq!(progress(&run), (2, None));
	assert_eq!(bench.saved(), ["execution.tool_recorded"]);
	let saves = bench.0.saves.lock().unwrap();
	assert_eq!(progress(&saves[0].1), (2, None));
	assert_eq!(adopted(&saves[0].1), adopted(&run));
}

#[rstest]
#[case::run_ceiling_lower(2, Some(4), true)]
#[case::node_ceiling_lower(4, Some(2), true)]
#[case::node_ceiling_one(4, Some(1), false)]
#[case::node_without_slots(4, None, false)]
#[case::run_ceiling_one(1, Some(4), false)]
#[tokio::test]
async fn the_lower_of_run_and_node_ceilings_bounds_each_batch(
	#[case] parallelism: usize,
	#[case] slots: Option<usize>,
	#[case] batched: bool,
) {
	// Arrange
	let lab = Lab::lingering();
	let names = ["file_read", "file_read", "file_search"];
	let (bench, mut run) = bench(&lab, &names, parallelism, slots.map(ToolSlots::new));
	// Act
	advance(&bench, &mut run).await.unwrap();
	// Assert
	if batched {
		assert_eq!(bench.admitted(), [keys(&run, 0..2)]);
		assert!(bench.starts().is_empty());
		assert_eq!(lab.max_in_flight(), 2);
		assert_eq!(progress(&run), (2, None));
		// The remaining call is a batch of one: it takes the sequential path.
		advance(&bench, &mut run).await.unwrap();
		assert_eq!(bench.admitted().len(), 1);
		assert_eq!(bench.starts(), keys(&run, [2]));
		assert_eq!(lab.events("invoke"), keys(&run, [2]));
	} else {
		assert!(bench.admitted().is_empty());
		assert_eq!(bench.starts(), keys(&run, [0]));
		assert_eq!(lab.events("invoke"), keys(&run, [0]));
		assert!(lab.events("dispatch").is_empty());
		assert_eq!(lab.max_in_flight(), 1);
		assert_eq!(progress(&run), (1, None));
	}
	assert!(lab.max_in_flight() <= 2);
}

#[tokio::test]
async fn out_of_order_finishes_are_adopted_in_call_order() {
	// Arrange: call 0 finishes only after call 1 has finished.
	let gate = Arc::new(Notify::new());
	let lab = Lab::new(move |_, call| {
		let gate = gate.clone();
		async move {
			if call.path == "p0" {
				tokio::time::timeout(RENDEZVOUS, gate.notified())
					.await
					.map_err(|_| Error::Unavailable("call 1 never finished first".into()))?;
			} else {
				gate.notify_one();
			}
			Ok(read(&call.path))
		}
		.boxed()
	});
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read"],
		2,
		Some(ToolSlots::new(2)),
	);
	// Act
	advance(&bench, &mut run).await.unwrap();
	// Assert
	let run_id = run.id;
	assert_eq!(
		bench.admitted(),
		[vec![format!("{run_id}:7:0"), format!("{run_id}:7:1")]]
	);
	assert_eq!(bench.finished(), [key(&run, 1), key(&run, 0)]);
	assert_eq!(adopted(&run), expected(&[(0, read("p0")), (1, read("p1"))]));
	let calls = &run.state.tool().unwrap().response.tool_calls;
	let history_calls: Vec<_> = run
		.context
		.events()
		.filter_map(|event| match event {
			ContextEvent::Tool { call, .. } => Some(call.clone()),
			_ => None,
		})
		.collect();
	assert_eq!(&history_calls, calls);
	assert_eq!(
		bench.reports(),
		[
			(format!("{}:tool", key(&run, 0)), done(read("p0"))),
			(format!("{}:tool", key(&run, 1)), done(read("p1")))
		]
	);
	assert_eq!(
		bench.status(&key(&run, 0)),
		("COMPLETED", Some(done(read("p0"))))
	);
	assert_eq!(
		bench.status(&key(&run, 1)),
		("COMPLETED", Some(done(read("p1"))))
	);
}

#[tokio::test]
async fn resumed_batch_reuses_completed_calls_and_dispatches_started_ones_once() {
	// Arrange: the worker stopped after call 0 finished and before call 1 did.
	let lab = Lab::echo();
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read"],
		2,
		Some(ToolSlots::new(2)),
	);
	run.state.tool_mut().unwrap().batch_end = Some(2);
	let journaled = json!({"content":"read before the crash"});
	let stored = done(journaled.clone());
	bench.seed(&key(&run, 0), "COMPLETED", Some(stored.clone()));
	bench.seed(&key(&run, 1), "STARTED", None);
	// Act
	advance(&bench, &mut run).await.unwrap();
	// Assert
	assert_eq!(lab.events("admit"), ["p1"]);
	assert_eq!(lab.events("dispatch"), keys(&run, [1]));
	assert_eq!(lab.attempts(&key(&run, 0)), 0);
	assert_eq!(bench.finished(), keys(&run, [1]));
	assert_eq!(adopted(&run), expected(&[(0, journaled), (1, read("p1"))]));
	assert_eq!(progress(&run), (2, None));
	assert_eq!(bench.saved(), ["execution.tool_recorded"]);
}

#[tokio::test]
async fn admitted_batch_that_never_dispatched_resumes_each_call_once() {
	// Arrange: the worker stops after the admission transaction commits.
	let lab = Lab::echo();
	lab.admit_failures.store(1, SeqCst);
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_search"],
		2,
		Some(ToolSlots::new(2)),
	);
	assert!(matches!(
		advance(&bench, &mut run).await,
		Err(Error::Unavailable(_))
	));
	assert!(lab.events("dispatch").is_empty());
	assert!(bench.saved().is_empty());
	assert_eq!(bench.status(&key(&run, 0)).0, "STARTED");
	assert_eq!(bench.status(&key(&run, 1)).0, "STARTED");
	let mut resumed = bench.admitted_run();
	assert_eq!(progress(&resumed), (0, Some(2)));
	// Act: a later worker resumes the persisted batch.
	advance(&bench, &mut resumed).await.unwrap();
	// Assert
	assert_eq!(bench.admitted(), [keys(&run, 0..2), keys(&run, 0..2)]);
	assert_eq!(lab.events("dispatch"), keys(&run, 0..2));
	assert!(bench.starts().is_empty());
	assert_eq!(
		adopted(&resumed),
		expected(&[(0, read("p0")), (1, read("p1"))])
	);
	assert_eq!(progress(&resumed), (2, None));
}

#[tokio::test]
async fn revoked_calls_of_a_resumed_batch_record_denials_without_dispatch() {
	// Arrange: call 0 completed and call 1 started before the restart; the
	// guard now denies both. Call 2 is still permitted.
	let lab = Lab::echo();
	let names = ["file_read", "file_read", "file_read"];
	let (bench, mut run) = bench(&lab, &names, 3, Some(ToolSlots::new(3)));
	run.state.tool_mut().unwrap().batch_end = Some(3);
	let journaled = json!({"content":"read before revocation"});
	let stored = done(journaled.clone());
	bench.seed(&key(&run, 0), "COMPLETED", Some(stored.clone()));
	bench.seed(&key(&run, 1), "STARTED", None);
	bench.seed(&key(&run, 2), "STARTED", None);
	bench.deny("call-0");
	bench.deny("call-1");
	// Act
	advance(&bench, &mut run).await.unwrap();
	// Assert
	assert_eq!(lab.events("admit"), ["p2"]);
	assert_eq!(lab.events("dispatch"), keys(&run, [2]));
	let denial = |index: usize| refused_with(&format!("call-{index} revoked"));
	assert_eq!(
		adopted(&run),
		expected(&[(0, denial(0)), (1, denial(1)), (2, read("p2"))])
	);
	// The completed row keeps its journaled result; the started row records the denial.
	assert_eq!(bench.status(&key(&run, 0)), ("COMPLETED", Some(stored)));
	assert_eq!(bench.status(&key(&run, 1)), ("COMPLETED", Some(denial(1))));
	let mut finished = bench.finished();
	finished.sort();
	assert_eq!(finished, keys(&run, [1, 2]));
	assert_eq!(progress(&run), (3, None));
}

/// A missing definition is a call error at the batch gate, not an Authority Pause (#813).
#[tokio::test]
async fn fresh_plan_naming_a_missing_definition_runs_the_first_call_and_answers_the_second() {
	// Arrange
	let lab = Lab::echo();
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read"],
		2,
		Some(ToolSlots::new(2)),
	);
	bench.miss("call-1");
	// Act
	advance(&bench, &mut run).await.unwrap();
	// Assert: the batch stops before the missing call; call 0 runs sequentially.
	assert!(bench.admitted().is_empty());
	assert_eq!(bench.starts(), keys(&run, [0]));
	assert_eq!(progress(&run), (1, None));
	// The missing call is then answered with the error, without a journal entry.
	advance(&bench, &mut run).await.unwrap();
	assert_eq!(bench.starts(), keys(&run, [0]));
	assert_eq!(
		adopted(&run),
		expected(&[
			(0, read("p0")),
			(1, not_run(&boundary::CallError::NotFound))
		])
	);
	assert_eq!(progress(&run), (2, None));
}

/// A resumed batch whose definition went missing records the call error for that call (#813).
#[tokio::test]
async fn a_missing_definition_in_a_resumed_batch_records_a_call_error_without_dispatch() {
	// Arrange: both calls started before the restart; call 0's definition is now missing.
	let lab = Lab::echo();
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read"],
		2,
		Some(ToolSlots::new(2)),
	);
	run.state.tool_mut().unwrap().batch_end = Some(2);
	bench.seed(&key(&run, 0), "STARTED", None);
	bench.seed(&key(&run, 1), "STARTED", None);
	bench.miss("call-0");
	// Act
	advance(&bench, &mut run).await.unwrap();
	// Assert
	assert_eq!(lab.events("admit"), ["p1"]);
	assert_eq!(lab.events("dispatch"), keys(&run, [1]));
	let missing = not_run(&boundary::CallError::NotFound);
	assert_eq!(
		adopted(&run),
		expected(&[(0, missing.clone()), (1, read("p1"))])
	);
	assert_eq!(bench.status(&key(&run, 0)), ("COMPLETED", Some(missing)));
	assert_eq!(progress(&run), (2, None));
}

#[tokio::test]
async fn fresh_plan_denied_at_its_second_call_runs_the_first_call_sequentially() {
	// Arrange
	let lab = Lab::echo();
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read"],
		2,
		Some(ToolSlots::new(2)),
	);
	bench.deny("call-1");
	// Act
	advance(&bench, &mut run).await.unwrap();
	// Assert: nothing was admitted as a batch; call 0 used the sequential journal.
	assert!(bench.admitted().is_empty());
	assert_eq!(bench.starts(), keys(&run, [0]));
	assert_eq!(lab.events("invoke"), keys(&run, [0]));
	assert!(lab.events("dispatch").is_empty());
	assert_eq!(progress(&run), (1, None));
	assert!(
		bench
			.0
			.saves
			.lock()
			.unwrap()
			.iter()
			.all(|(_, saved)| progress(saved).1.is_none())
	);
	// The denied call is then recorded without a journal entry or execution.
	advance(&bench, &mut run).await.unwrap();
	assert_eq!(bench.starts(), keys(&run, [0]));
	assert_eq!(
		adopted(&run),
		expected(&[(0, read("p0")), (1, refused_with("call-1 revoked"))])
	);
	assert_eq!(progress(&run), (2, None));
}

#[tokio::test]
async fn cancellation_during_a_batch_drops_calls_and_adopts_nothing() {
	// Arrange: the Run is cancelled once both calls are in flight; neither returns.
	let lab = Lab::new(|lab, _| {
		if lab.in_flight.load(SeqCst) == 2 {
			lab.cancel.send_replace(true);
		}
		std::future::pending::<Result<Value>>().boxed()
	});
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_search"],
		2,
		Some(ToolSlots::new(2)),
	);
	// Act
	let result = advance(&bench, &mut run).await;
	// Assert
	assert!(matches!(result, Err(Error::Conflict(message)) if message.contains("cancelled")));
	assert_eq!(lab.events("dispatch"), keys(&run, 0..2));
	assert_eq!(lab.dropped.load(SeqCst), 2);
	assert_eq!(lab.in_flight.load(SeqCst), 0);
	assert!(bench.saved().is_empty());
	assert!(bench.finished().is_empty());
	assert!(bench.reports().is_empty());
	assert!(adopted(&run).is_empty());
	assert_eq!(bench.status(&key(&run, 0)).0, "STARTED");
	assert_eq!(bench.status(&key(&run, 1)).0, "STARTED");
}

#[rstest]
#[case::run_cancelled(true)]
#[case::worker_deadline(false)]
#[tokio::test]
async fn interruption_with_saved_running_and_queued_reads_preserves_the_batch(
	#[case] cancelled: bool,
) {
	// Two slots are available. Call 0 stays in flight. Call 2 cannot enter
	// until call 1 has saved its result and returned its slot.
	let slots = ToolSlots::new(5);
	let mut occupied = Vec::new();
	for _ in 0..3 {
		occupied.push(slots.acquire().await.unwrap());
	}
	let reached = Arc::new(Notify::new());
	let lab = Lab::new({
		let reached = reached.clone();
		move |_, call| {
			if call.path == "p2" {
				reached.notify_one();
			}
			async move {
				match call.path.as_str() {
					"p0" | "p2" => std::future::pending().await,
					_ => Ok(read(&call.path)),
				}
			}
			.boxed()
		}
	});
	let (bench, mut run) = bench(&lab, &["file_read"; 5], 5, Some(slots.clone()));
	{
		let step = advance(&bench, &mut run);
		tokio::pin!(step);
		tokio::select! {
			() = reached.notified() => {}
			result = &mut step => panic!("batch ended before the interruption: {result:?}"),
		}
		assert_eq!(lab.in_flight.load(SeqCst), 2);
		assert_eq!(lab.events("admit"), ["p0", "p1", "p2", "p3", "p4"]);
		if cancelled {
			lab.cancel.send_replace(true);
			assert!(
				matches!(step.await, Err(Error::Conflict(message)) if message.contains("cancelled"))
			);
		} else {
			// Expire the worker only once the mixed state is observable.
			assert!(tokio::time::timeout(Duration::ZERO, step).await.is_err());
		}
	}
	if !cancelled {
		// Isolated batch child tasks abort when `step` drops above; let the scheduler unwind them.
		tokio::time::timeout(RENDEZVOUS, async {
			while lab.dropped.load(SeqCst) < 2 || lab.in_flight.load(SeqCst) > 0 {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("dropped batch child tasks finished unwinding");
	}
	assert_eq!(progress(&run), (0, Some(5)));
	assert_eq!(lab.dropped.load(SeqCst), 2);
	assert_eq!(lab.in_flight.load(SeqCst), 0);
	assert_eq!(lab.events("dispatch"), keys(&run, 0..3));
	assert_eq!(bench.finished(), keys(&run, [1]));
	assert_eq!(
		bench.status(&key(&run, 1)),
		("COMPLETED", Some(done(read("p1"))))
	);
	for index in [0, 2, 3, 4] {
		assert_eq!(bench.status(&key(&run, index)), ("STARTED", None));
	}
	assert!(bench.saved().is_empty());
	assert!(bench.reports().is_empty());
	assert!(adopted(&run).is_empty());
	// Neither a dropped call nor a queued waiter can retain a Node slot.
	for _ in 0..2 {
		occupied.push(
			tokio::time::timeout(RENDEZVOUS, slots.acquire())
				.await
				.unwrap()
				.unwrap(),
		);
	}
	drop(occupied);
	if cancelled {
		return;
	}

	// A policy refusal on the saved read must pause the whole batch before
	// resending or reporting anything. Its completed record stays intact.
	bench.refuse("call-1");
	let mut paused = bench.admitted_run();
	let refusal = pause_of(advance(&bench, &mut paused).await);
	assert_eq!(refusal.call.unwrap().key, key(&run, 1));
	assert_eq!(bench.admitted(), [keys(&run, 0..5)]);
	assert_eq!(lab.events("dispatch"), keys(&run, 0..3));
	assert!(bench.reports().is_empty());
	assert!(adopted(&paused).is_empty());
	assert!(bench.saved().is_empty());

	// On re-entry ordinary call denials can be adopted. Only the last
	// queued read is still permitted.
	bench.0.refused.lock().unwrap().clear();
	for index in 0..4 {
		bench.deny(&format!("call-{index}"));
	}
	let mut resumed = bench.admitted_run();
	advance(&bench, &mut resumed).await.unwrap();
	assert_eq!(lab.events("dispatch"), keys(&run, [0, 1, 2, 4]));
	assert!(lab.events("invoke").is_empty());
	assert_eq!(
		bench.status(&key(&run, 1)),
		("COMPLETED", Some(done(read("p1"))))
	);
	let mut results = Vec::new();
	for index in 0..4 {
		let denial = refused_with(&format!("call-{index} revoked"));
		if index != 1 {
			assert_eq!(
				bench.status(&key(&run, index)),
				("COMPLETED", Some(denial.clone()))
			);
		}
		results.push((index, denial));
	}
	results.push((4, read("p4")));
	assert_eq!(adopted(&resumed), expected(&results));
	assert_eq!(progress(&resumed), (5, None));
	assert_eq!(bench.saved(), ["execution.tool_recorded"]);
	assert_eq!(
		bench.reports(),
		results
			.into_iter()
			.map(|(index, result)| {
				// Only the last call ran; the others report their refusal.
				let result = if index == 4 { done(result) } else { result };
				(format!("{}:tool", key(&run, index)), result)
			})
			.collect::<Vec<_>>()
	);
}

#[tokio::test]
async fn an_unsafe_call_is_reexecuted_after_a_not_delivered_attempt() {
	let lab = Lab::new(|_, call| {
		async move {
			if call.attempt == 1 {
				Err(Error::ToolNotDelivered {
					message: "connection refused".into(),
					retry_after: None,
				})
			} else {
				Ok(read(&call.path))
			}
		}
		.boxed()
	});
	let (bench, mut run) = bench(&lab, &["unsafe_test"], 1, None);
	assert!(matches!(
		advance(&bench, &mut run).await,
		Err(Error::ToolRetry { count: 1, .. })
	));
	advance(&bench, &mut run).await.unwrap();
	assert_eq!(lab.attempts(&key(&run, 0)), 2);
	assert_eq!(adopted(&run), expected(&[(0, read("p0"))]));
}

/// An Authority Change takes the Tenant's policy exclusively; the Run's own
/// shared authority lease would make it wait on itself. The Run releases it
/// for the call and rechecks visibility before reacquiring authority (#1012).
#[rstest::rstest]
#[case::answered(false)]
#[case::refused(true)]
#[tokio::test]
async fn an_authority_change_runs_with_the_runs_authority_released(#[case] refused: bool) {
	// Arrange
	let lab = Lab::new(move |_, call| {
		async move {
			if refused {
				Err(Error::Invalid("the person may not create Nodes".into()))
			} else {
				Ok(read(&call.path))
			}
		}
		.boxed()
	});
	let (bench, mut run) = bench(&lab, &["authority_test"], 1, None);
	bench.0.releases.store(true, SeqCst);
	// Act
	advance(&bench, &mut run).await.unwrap();
	// The Binding is checked while authority is held. Even a refused
	// dispatch takes both leases again before the worker adopts its result.
	assert_eq!(
		lab.events.lock().unwrap().as_slice(),
		[
			"admit:p0".to_owned(),
			"lease:authority.release".to_owned(),
			"lease:visibility.suspend".to_owned(),
			format!("dispatch:{}", key(&run, 0)),
			"lease:visibility.resume".to_owned(),
			"lease:authority.resume".to_owned(),
		]
	);
	assert_eq!(adopted(&run).len(), 1);
}

/// A Journal Query waits for the Runner, so the Run's authority lease must not
/// stay open around it, whether its cell answers or fails (ADR 0234).
#[rstest::rstest]
#[case::answered(false)]
#[case::failed(true)]
#[tokio::test]
async fn a_journal_query_runs_with_the_runs_authority_released(#[case] failed: bool) {
	let lab = Lab::new(move |_, call| {
		async move {
			if failed {
				Err(Error::Invalid("the cell failed".into()))
			} else {
				Ok(read(&call.path))
			}
		}
		.boxed()
	});
	let (bench, mut run) = bench(&lab, &["journal_query"], 1, None);
	deferred(&mut run, &["journal_query"], &["journal_query"]);
	bench.0.releases.store(true, SeqCst);

	advance(&bench, &mut run).await.unwrap();

	assert_eq!(
		lab.events.lock().unwrap().as_slice(),
		[
			"admit:p0".to_owned(),
			"lease:authority.release".to_owned(),
			"lease:visibility.suspend".to_owned(),
			format!("dispatch:{}", key(&run, 0)),
			"lease:visibility.resume".to_owned(),
			"lease:authority.resume".to_owned(),
		]
	);
	assert_eq!(adopted(&run).len(), 1);
}

/// The Run's authority can be withdrawn while a call has given the lease up.
/// The call was sent, so its record must not say that nothing ran, and its
/// answer is not adopted.
#[tokio::test]
async fn a_withdrawal_during_a_released_call_leaves_the_invocation_started() {
	let lab = Lab::echo();
	let (bench, mut run) = bench(&lab, &["authority_test"], 1, None);
	bench.0.releases.store(true, SeqCst);
	bench.0.withdrawn.store(true, SeqCst);

	let error = advance(&bench, &mut run).await.unwrap_err();

	assert!(matches!(error, Error::ForbiddenBecause(_)), "{error:?}");
	assert_eq!(lab.attempts(&key(&run, 0)), 1);
	assert_eq!(bench.status(&key(&run, 0)).0, "STARTED");
	assert!(adopted(&run).is_empty());
}

/// Which calls the step runs with its authority lease given up. A bound tool is
/// recognised by its Binding, whatever name its contract carries.
#[test]
fn a_call_that_waits_outside_runs_without_the_lease() {
	use aidash_domain::{
		browser::{FORWARDED_TOOLS, HANDOVER_TOOL},
		registry::EntityRef,
		tool::{
			AgentPluginTool, ToolConfig, ToolIdentity,
			providers::{PAGE_READING_IDENTITY, research_contract},
		},
	};
	let lab = Lab::echo();
	let released: Vec<&str> = FORWARDED_TOOLS
		.iter()
		.copied()
		.chain([HANDOVER_TOOL, "journal_query"])
		.collect();
	// These give the lease up themselves, are sent by a worker later, or only
	// read and write the database.
	let kept = [
		"file_read",
		"apply_patch",
		"attachment_copy",
		"drive_copy",
		"outbound_get",
		aidash_domain::external_agent::TOOL,
		"shell",
		"journal_read",
		"journal_search",
		"thread_search",
		"task_delegate",
		"human_request",
	];
	let (_, mut run) = bench(&lab, &["shell"], 1, None);
	let every: Vec<&str> = released.iter().copied().chain(kept).collect();
	deferred(&mut run, &every, &[]);
	for operation in &every {
		assert_eq!(
			dispatches_without_lease(&run, &bound_contract(operation)),
			released.contains(operation),
			"{operation}"
		);
	}

	let entry = || EntityRef {
		id: "service".into(),
		version: "1.0.0".into(),
	};
	let config = |value: Value| serde_json::from_value::<ToolConfig>(value).unwrap();
	let http = config(json!({
		"transport": "http",
		"endpoint": "https://example.invalid",
		"replay": "unsafe",
	}));
	let native = |operation: &str| ToolConfig::Native {
		operation: operation.into(),
		allowed_hosts: vec![],
	};
	let agent = ToolConfig::Agent {
		node_id: "node".into(),
		agent: entry(),
	};
	for (config, expected) in [
		(&http, true),
		(&native("http_get"), true),
		(&native("echo"), false),
		(&agent, false),
	] {
		let mut contract = ToolContract::registry(entry(), config);
		assert_eq!(dispatches_without_lease(&run, &contract), expected);
		contract.identity = ToolIdentity::Descriptor(reference("service"));
		assert_eq!(dispatches_without_lease(&run, &contract), expected);
	}

	let page = research_contract(aidash_domain::research::Operation::Fetch);
	assert_eq!(
		page.identity,
		ToolIdentity::Builtin(PAGE_READING_IDENTITY.into())
	);
	assert!(dispatches_without_lease(&run, &page));

	let plugin = AgentPluginTool {
		plugin: "acme".to_owned().try_into().unwrap(),
		digest: "a".repeat(64),
		server: "local".to_owned().try_into().unwrap(),
		tool: "search".into(),
	};
	assert!(dispatches_without_lease(
		&run,
		&ToolContract::agent_plugin_stdio(plugin)
	));
}

#[tokio::test]
async fn a_refused_authority_change_binding_keeps_the_lease_and_skips_dispatch() {
	let lab = Lab::echo();
	lab.admit_refusals.store(1, SeqCst);
	lab.admit_policy.store(true, SeqCst);
	let (bench, mut run) = bench(&lab, &["authority_test"], 1, None);

	let error = advance(&bench, &mut run).await.unwrap_err();
	assert!(
		matches!(error, Error::AuthorityRefused(ref refusal) if refusal.check == RefusalCheck::Policy),
		"{error:?}"
	);
	assert_eq!(lab.events.lock().unwrap().as_slice(), ["admit:p0"]);
}

#[tokio::test]
async fn an_ordinary_call_keeps_the_runs_leases() {
	// Arrange: any release would be unexpected.
	let lab = Lab::echo();
	let (bench, mut run) = bench(&lab, &["unsafe_test"], 1, None);
	// Act
	advance(&bench, &mut run).await.unwrap();
	// Assert
	assert_eq!(adopted(&run), expected(&[(0, read("p0"))]));
}

#[tokio::test]
async fn a_scratch_read_rechecks_visibility_before_reacquiring_authority() {
	let lab = Lab::echo();
	let (bench, mut run) = bench(&lab, &["file_read"], 2, Some(ToolSlots::new(2)));
	run.state.tool_mut().unwrap().response.tool_calls[0].arguments = json!({"path": "p0"});
	bench.0.releases.store(true, SeqCst);

	advance(&bench, &mut run).await.unwrap();

	assert_eq!(
		lab.events.lock().unwrap().as_slice(),
		[
			"lease:visibility.suspend".to_owned(),
			format!("invoke:{}", key(&run, 0)),
			"lease:authority.release".to_owned(),
			"lease:visibility.resume".to_owned(),
			"lease:authority.resume".to_owned(),
		]
	);
	assert_eq!(adopted(&run), expected(&[(0, read("p0"))]));
}

#[tokio::test]
async fn sequential_tool_error_is_recorded_for_the_model() {
	let expected_error = json!({"error":{"kind":"http_status","status":422,"body":"invalid"}});
	let output = expected_error.clone();
	let lab = Lab::new(move |_, _| {
		let output = output.clone();
		async move { Ok(output) }.boxed()
	});
	let (bench, mut run) = bench(&lab, &["file_read"], 1, None);
	advance(&bench, &mut run).await.unwrap();
	// An `error` no refusal names is a failure that may have changed something,
	// and the tool's own receipt is quoted.
	let adopted = adopted(&run);
	let [(call, result)] = adopted.as_slice() else {
		panic!("{adopted:?}");
	};
	assert_eq!(call, "call-0");
	assert_eq!(result["status"], "failed");
	assert_eq!(result["error"]["code"], "test_tool_error");
	assert_eq!(result["error"]["may_have_run"], true);
	let quoted = result["error"]["quotes"][0]["text"].as_str().unwrap();
	assert_eq!(
		serde_json::from_str::<Value>(quoted).unwrap(),
		expected_error
	);
	assert_eq!(bench.status(&key(&run, 0)).0, "COMPLETED");
}

#[tokio::test]
async fn a_batch_retries_not_delivered_calls_and_recovers_without_replaying_its_sibling() {
	let lab = Lab::new(|_, call| {
		async move {
			if call.path == "p1" && call.attempt <= 6 {
				Err(Error::ToolNotDelivered {
					message: "connection refused".into(),
					retry_after: None,
				})
			} else {
				Ok(read(&call.path))
			}
		}
		.boxed()
	});
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read"],
		2,
		Some(ToolSlots::new(2)),
	);
	for count in 1..=6 {
		let result = advance(&bench, &mut run).await;
		assert!(matches!(result, Err(Error::ToolRetry { count: actual, .. }) if actual == count));
		run = bench.admitted_run();
	}
	advance(&bench, &mut run).await.unwrap();
	assert_eq!(lab.attempts(&key(&run, 0)), 1);
	assert_eq!(lab.attempts(&key(&run, 1)), 7);
	assert_eq!(adopted(&run), expected(&[(0, read("p0")), (1, read("p1"))]));
}

#[tokio::test]
async fn infrastructure_error_lets_siblings_finish_and_reuses_them_later() {
	// Arrange: call 1 fails at once on its first attempt while call 0 is in flight.
	let lab = Lab::new(|_, call| {
		async move {
			match (call.path.as_str(), call.attempt) {
				("p1", 1) => Err(Error::Unavailable("disk unavailable".into())),
				("p0", _) => {
					tokio::time::sleep(Duration::from_millis(20)).await;
					Ok(read("p0"))
				}
				_ => Ok(read(&call.path)),
			}
		}
		.boxed()
	});
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read"],
		2,
		Some(ToolSlots::new(2)),
	);
	// Act
	let result = advance(&bench, &mut run).await;
	// Assert: the sibling finished and was journaled; nothing was adopted.
	assert!(matches!(result, Err(Error::Unavailable(message)) if message == "disk unavailable"));
	assert_eq!(
		bench.status(&key(&run, 0)),
		("COMPLETED", Some(done(read("p0"))))
	);
	assert_eq!(bench.status(&key(&run, 1)), ("STARTED", None));
	assert!(bench.saved().is_empty());
	assert!(bench.reports().is_empty());
	// Act: a later advance resumes the persisted batch.
	let mut resumed = bench.admitted_run();
	advance(&bench, &mut resumed).await.unwrap();
	// Assert
	assert_eq!(lab.attempts(&key(&run, 0)), 1);
	assert_eq!(lab.attempts(&key(&run, 1)), 2);
	assert_eq!(
		adopted(&resumed),
		expected(&[(0, read("p0")), (1, read("p1"))])
	);
	assert_eq!(progress(&resumed), (2, None));
}

#[tokio::test]
async fn concurrent_runs_share_the_node_ceiling_without_deadlock() {
	// Arrange: two workers on one Node, each with a batch of two; every call
	// holds its slot until some other call overlaps it and its result is recorded.
	let lab = Lab::rendezvous();
	let slots = ToolSlots::new(2);
	let (first, mut first_run) = bench(&lab, &["file_read", "file_read"], 2, Some(slots.clone()));
	let (second, mut second_run) = bench(&lab, &["file_search", "file_search"], 2, Some(slots));
	// Act: each Run executes on its own Tokio task with its own OutsideTx root.
	let first_handle = tokio::spawn({
		let first = first.clone();
		async move {
			let result = advance(&first, &mut first_run).await;
			(result, first_run)
		}
	});
	let second_handle = tokio::spawn({
		let second = second.clone();
		async move {
			let result = advance(&second, &mut second_run).await;
			(result, second_run)
		}
	});
	let (first_done, second_done) = tokio::join!(first_handle, second_handle);
	let ((first_result, first_run), (second_result, second_run)) =
		(first_done.unwrap(), second_done.unwrap());
	// Assert
	first_result.unwrap();
	second_result.unwrap();
	assert_eq!(lab.max_in_flight(), 2);
	assert_eq!(lab.events("dispatch").len(), 4);
	assert_eq!(first.admitted(), [keys(&first_run, 0..2)]);
	assert_eq!(second.admitted(), [keys(&second_run, 0..2)]);
	for run in [&first_run, &second_run] {
		assert_eq!(progress(run), (2, None));
		assert_eq!(adopted(run), expected(&[(0, read("p0")), (1, read("p1"))]));
	}
}

#[tokio::test]
async fn sequential_calls_between_reads_break_the_batch() {
	// Arrange: a write-capable call and a read pinned before SharedRead separate reads.
	let lab = Lab::echo();
	let names = [
		"file_read",
		"shell",
		"file_read",
		"file_search",
		"pinned_read",
		"file_read",
	];
	let (bench, mut run) = bench(&lab, &names, 4, Some(ToolSlots::new(4)));
	// Act
	for _ in 0..5 {
		advance(&bench, &mut run).await.unwrap();
	}
	// Assert
	assert_eq!(bench.admitted(), [keys(&run, 2..4)]);
	assert_eq!(bench.starts(), keys(&run, [0, 1, 4, 5]));
	assert_eq!(lab.events("dispatch"), keys(&run, 2..4));
	assert_eq!(lab.events("invoke"), keys(&run, [0, 1, 4, 5]));
	assert_eq!(progress(&run), (6, None));
	let results: Vec<_> = (0..6)
		.map(|index| (index, read(&format!("p{index}"))))
		.collect();
	assert_eq!(adopted(&run), expected(&results));
}

/// The record holds what the call returned. The warning of the Repeat Pause is
/// Aidash's remark beside the adopted result, so a worker that stops after
/// finishing the record and before saving the cursor adds it once, and counts once.
#[rstest]
#[case::one_after_the_other(1)]
#[case::in_one_batch(2)]
#[tokio::test]
async fn a_replayed_adoption_warns_once_and_the_third_equal_refusal_pauses(
	#[case] parallelism: usize,
) {
	// Arrange: three equal reads, each refused.
	let lab = Lab::new(|_, _| async { Err(Error::NotFound("file unavailable".into())) }.boxed());
	let (bench, mut run) = bench(
		&lab,
		&["file_read"; 3],
		parallelism,
		Some(ToolSlots::new(parallelism)),
	);
	let calls = &mut run.state.tool_mut().unwrap().response.tool_calls;
	let arguments = calls[0].arguments.clone();
	for call in calls {
		call.arguments = arguments.clone();
	}
	if parallelism == 1 {
		advance(&bench, &mut run).await.unwrap();
	}
	// Act: the step that adopts the second refusal loses its save, then runs again.
	let mut lost = run.clone();
	advance(&bench, &mut lost).await.unwrap();
	if parallelism > 1 {
		run = bench.admitted_run();
	}
	// Only the second case adopts the two calls as a batch.
	assert_eq!(bench.admitted().len(), usize::from(parallelism > 1));
	advance(&bench, &mut run).await.unwrap();
	// Assert
	let remarks = |run: &Run| -> Vec<bool> {
		run.context
			.events()
			.filter_map(|event| match event {
				ContextEvent::Tool { result, .. } => Some(
					result["notice"]
						.as_str()
						.is_some_and(|notice| notice.contains("pause this Run")),
				),
				_ => None,
			})
			.collect()
	};
	assert_eq!(remarks(&run), [false, true]);
	for index in 0..2 {
		let (status, record) = bench.status(&key(&run, index));
		assert_eq!(status, "COMPLETED");
		let record = record.expect("finished record");
		assert!(record.get("notice").is_none(), "{record}");
		assert_eq!(lab.attempts(&key(&run, index)), 1);
	}
	assert_eq!(run.control, RunControl::Active);

	// The third equal refusal pauses the Run.
	advance(&bench, &mut run).await.unwrap();
	assert_eq!(run.control, RunControl::Paused);
}

/// Bind `aliases` as Registry tools of a `deferred@1` Agent; `eager` ones are
/// in every request's Exposure set, the rest only after a Load.
fn deferred(run: &mut Run, aliases: &[&str], eager: &[&str]) {
	let mut snapshot = DeferredSnapshot::default();
	for alias in aliases {
		snapshot.bind(
			reference(alias),
			"tool",
			&format!("Fixture {alias}."),
			json!(core_descriptor(NODE, alias).unwrap()),
			Some(alias),
			BindingOrigin::Explicit,
		);
	}
	for alias in eager {
		snapshot.eager("tool", alias);
	}
	run.context.binding_snapshot = Some(Box::new(snapshot.snapshot()));
}

#[tokio::test]
async fn reads_loaded_in_this_response_wait_for_the_next_request() {
	// Arrange: a Load earlier in this response staged file_search for the next
	// request; the request that produced these calls did not advertise it.
	let lab = Lab::echo();
	let names = ["file_search", "file_search"];
	let (bench, mut run) = bench(&lab, &names, 4, Some(ToolSlots::new(4)));
	deferred(&mut run, &["file_search"], &[]);
	let digest = run.context.binding_snapshot.as_ref().unwrap().bindings[0]
		.digest
		.clone();
	run.context.exposure.stage(ExposureUpdate::Load(Loaded {
		alias: "file_search".into(),
		kind: CapabilityKind::Tool,
		identity: exposure::CapabilityIdentity::Registry(reference("file_search")),
		digest,
		step: run.step,
	}));
	// Act
	advance(&bench, &mut run).await.unwrap();
	advance(&bench, &mut run).await.unwrap();
	// Assert: each call records the sequential path's denial; nothing runs.
	let denial = not_run(&boundary::CallError::LoadedThisResponse(
		"file_search".into(),
	));
	assert!(bench.admitted().is_empty());
	assert!(bench.starts().is_empty());
	assert!(lab.events("dispatch").is_empty());
	assert!(lab.events("invoke").is_empty());
	assert_eq!(adopted(&run), expected(&[(0, denial.clone()), (1, denial)]));
	assert_eq!(progress(&run), (2, None));
}

#[tokio::test]
async fn unloaded_aliases_end_the_batch_and_record_the_exposure_denial() {
	// Arrange: file_read is eager; file_search was never loaded.
	let lab = Lab::echo();
	let names = ["file_read", "file_read", "file_search", "file_search"];
	let (bench, mut run) = bench(&lab, &names, 4, Some(ToolSlots::new(4)));
	deferred(&mut run, &["file_read", "file_search"], &["file_read"]);
	// Act
	for _ in 0..3 {
		advance(&bench, &mut run).await.unwrap();
	}
	// Assert: only the exposed reads form a batch.
	let denial = not_run(&boundary::CallError::NotLoaded("file_search".into()));
	assert_eq!(bench.admitted(), [keys(&run, 0..2)]);
	assert!(bench.starts().is_empty());
	assert_eq!(lab.events("dispatch"), keys(&run, 0..2));
	assert!(lab.events("invoke").is_empty());
	assert_eq!(
		adopted(&run),
		expected(&[
			(0, read("p0")),
			(1, read("p1")),
			(2, denial.clone()),
			(3, denial),
		])
	);
	assert_eq!(progress(&run), (4, None));
}

impl Bench {
	async fn semantic_context(&self, _frame: ContextSourceFrame<'_>) -> SemanticContextRead {
		unexpected("ExecutionEnvironment.semantic_context")
	}
}

/// A check that refused the call and left a note, as `Access::require` does.
fn refused_by_policy(action: &str) -> Error {
	refusal_note::set(refusal_note::Note::new(
		aidash_domain::tool::RefusalCheck::Policy,
		Some(action),
	));
	Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied)
}

#[tokio::test]
async fn an_unclassified_refusal_reaches_the_model_and_the_run_goes_on() {
	// Arrange
	let lab = Lab::new(|_, _| async { Err(Error::Unauthorized) }.boxed());
	let (bench, mut run) = bench(&lab, &["file_read"], 1, None);
	// Act
	advance(&bench, &mut run).await.unwrap();
	// Assert
	let result = &adopted(&run)[0].1;
	assert_eq!(result["status"], "rejected", "{result}");
	assert_eq!(result["error"]["code"], "refused_internally", "{result}");
	assert_eq!(result["error"]["same_call"], "fails_again", "{result}");
	assert_eq!(bench.status(&key(&run, 0)).0, "COMPLETED");
}

#[tokio::test]
async fn an_unclassified_refusal_of_an_unsafe_tool_says_it_may_have_partly_happened() {
	let lab = Lab::new(|_, _| async { Err(Error::Unauthorized) }.boxed());
	let (bench, mut run) = bench(&lab, &["unsafe_test"], 1, None);
	advance(&bench, &mut run).await.unwrap();
	let result = &adopted(&run)[0].1;
	assert_eq!(result["status"], "uncertain", "{result}");
	assert_eq!(bench.status(&key(&run, 0)).0, "COMPLETED");
}

#[tokio::test]
async fn not_found_is_a_call_error_even_after_a_swallowed_denial() {
	// Arrange: a denial was ignored, then the tool ended with a plain NotFound.
	let lab = Lab::new(|_, _| {
		async {
			refusal_note::set(refusal_note::Note::new(
				aidash_domain::tool::RefusalCheck::Policy,
				Some("reference.read"),
			));
			Err(Error::NotFound("file unavailable".into()))
		}
		.boxed()
	});
	let (bench, mut run) = bench(&lab, &["file_read"], 1, None);
	// Act
	advance(&bench, &mut run).await.unwrap();
	// Assert
	let result = &adopted(&run)[0].1;
	assert_eq!(result["status"], "rejected", "{result}");
	assert_eq!(result["error"]["code"], "not_found", "{result}");
	assert!(!result.to_string().contains("file unavailable"), "{result}");
	assert_eq!(bench.status(&key(&run, 0)).0, "COMPLETED");
}

#[tokio::test]
async fn not_found_from_an_unsafe_tool_says_it_may_have_partly_happened() {
	let lab = Lab::new(|_, _| async { Err(Error::NotFound("preview unavailable".into())) }.boxed());
	let (bench, mut run) = bench(&lab, &["unsafe_test"], 1, None);
	advance(&bench, &mut run).await.unwrap();
	let result = &adopted(&run)[0].1;
	assert_eq!(result["status"], "uncertain", "{result}");
	assert_eq!(result["error"]["code"], "not_found", "{result}");
	assert!(
		!result.to_string().contains("preview unavailable"),
		"{result}"
	);
}

/// What the model reads for a call of `tool` that ends with `error`.
async fn result_of_a_failed_call(tool: &'static str, error: fn() -> Error) -> Value {
	let lab = Lab::new(move |_, _| async move { Err(error()) }.boxed());
	let (bench, mut run) = bench(&lab, &[tool], 1, None);
	advance(&bench, &mut run).await.unwrap();
	adopted(&run)[0].1.clone()
}

#[rstest]
#[case::replay_safe("file_read")]
#[case::unsafe_to_replay("unsafe_test")]
#[tokio::test]
async fn an_absent_row_and_a_hidden_one_give_the_model_the_same_bytes(#[case] tool: &'static str) {
	// Arrange and act
	let absent = result_of_a_failed_call(tool, || Error::NotFound("task 7 not found".into())).await;
	let hidden = result_of_a_failed_call(tool, || {
		Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible)
	})
	.await;
	let elsewhere = result_of_a_failed_call(tool, || {
		Error::ForbiddenBecause(aidash_domain::ForbiddenReason::WrongScope)
	})
	.await;
	// Assert
	assert_eq!(absent["error"]["code"], "not_found", "{absent}");
	assert_eq!(hidden.to_string(), absent.to_string());
	assert_eq!(elsewhere.to_string(), absent.to_string());
}

#[rstest]
#[case::one_call(&["file_read"], None)]
#[case::batch(&["file_read", "file_read"], Some(ToolSlots::new(2)))]
#[tokio::test]
async fn the_gate_refuses_an_absent_and_a_hidden_call_with_the_same_bytes(
	#[case] tools: &[&'static str],
	#[case] slots: Option<ToolSlots>,
) {
	// Arrange
	let absent_lab = Lab::echo();
	let (absent_bench, mut absent_run) = bench(&absent_lab, tools, tools.len(), slots.clone());
	let hidden_lab = Lab::echo();
	let (hidden_bench, mut hidden_run) = bench(&hidden_lab, tools, tools.len(), slots);
	absent_bench.miss(
		&absent_run.state.tool().unwrap().response.tool_calls[0]
			.id
			.clone(),
	);
	hidden_bench.hide(
		&hidden_run.state.tool().unwrap().response.tool_calls[0]
			.id
			.clone(),
	);
	// Act
	advance(&absent_bench, &mut absent_run).await.unwrap();
	advance(&hidden_bench, &mut hidden_run).await.unwrap();
	// Assert
	let absent = &adopted(&absent_run)[0].1;
	assert_eq!(absent["error"]["code"], "not_found", "{absent}");
	assert_eq!(adopted(&hidden_run)[0].1.to_string(), absent.to_string());
}

#[tokio::test]
async fn a_refusal_with_a_reason_and_no_note_tells_the_model_why() {
	let result = result_of_a_failed_call("file_read", || {
		Error::ForbiddenBecause(aidash_domain::ForbiddenReason::LocalRunOnly)
	})
	.await;
	assert_eq!(result["status"], "rejected", "{result}");
	assert_eq!(result["error"]["code"], "local_run_only", "{result}");
}

/// The fields of every event logged since `capture_logs` first ran. The subscriber is global
/// because a thread-local one misses events when parallel tests register the same call site first:
/// tracing then caches it as disabled for threads that set their own subscriber later.
static LOGGED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
struct LoggedEvents;
impl tracing::Subscriber for LoggedEvents {
	fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
		true
	}
	fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
		tracing::span::Id::from_u64(1)
	}
	fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
	fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
	fn event(&self, event: &tracing::Event<'_>) {
		struct Fields(String);
		impl tracing::field::Visit for Fields {
			fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
				use std::fmt::Write;
				let _ = write!(self.0, "{}={value:?} ", field.name());
			}
		}
		let mut fields = Fields(String::new());
		event.record(&mut fields);
		LOGGED.lock().unwrap().push(fields.0);
	}
	fn enter(&self, _: &tracing::span::Id) {}
	fn exit(&self, _: &tracing::span::Id) {}
}
fn capture_logs() {
	static INSTALL: std::sync::Once = std::sync::Once::new();
	INSTALL.call_once(|| {
		tracing::subscriber::set_global_default(LoggedEvents)
			.expect("no other test sets a global subscriber");
	});
}

#[tokio::test]
async fn a_not_found_call_leaves_a_log_line_naming_the_run_and_the_tool() {
	// Arrange: a refusal without a policy decision leaves no row, so the log is its record.
	capture_logs();
	let lab = Lab::new(|_, _| async { Err(Error::NotFound("file unavailable".into())) }.boxed());
	let (bench, mut run) = bench(&lab, &["file_read"], 1, None);
	// Act
	advance(&bench, &mut run).await.unwrap();
	// Assert: other tests log too, so only this Run's lines count.
	let lines = LOGGED.lock().unwrap().clone();
	assert!(
		lines.iter().any(|line| {
			line.contains(&run.id.to_string())
				&& line.contains("file_read")
				&& line.contains("file unavailable")
		}),
		"{lines:?}"
	);
}

#[tokio::test]
async fn a_conflict_still_fails_the_run() {
	let lab = Lab::new(|_, _| {
		async {
			Err(Error::Conflict(
				"admitted Binding definition changed".into(),
			))
		}
		.boxed()
	});
	let (bench, mut run) = bench(&lab, &["file_read"], 1, None);
	let result = advance(&bench, &mut run).await;
	assert!(matches!(result, Err(Error::Conflict(_))));
	assert_eq!(bench.status(&key(&run, 0)).0, "STARTED");
}

#[tokio::test]
async fn a_noted_refusal_pauses_naming_the_check_and_refuses_the_invocation() {
	let lab = Lab::new(|_, _| async { Err(refused_by_policy("task.delegate")) }.boxed());
	let (bench, mut run) = bench(&lab, &["file_read"], 1, None);
	let result = advance(&bench, &mut run).await;
	let Err(Error::AuthorityRefused(refusal)) = result else {
		panic!("expected a named pause, got {result:?}");
	};
	assert_eq!(refusal.tool, "file_read");
	assert_eq!(refusal.check, aidash_domain::tool::RefusalCheck::Policy);
	assert_eq!(refusal.action.as_deref(), Some("task.delegate"));
	assert_eq!(bench.status(&key(&run, 0)).0, "REFUSED");
}

#[tokio::test]
async fn resuming_a_refused_invocation_runs_the_call_again() {
	let lab = Lab::new(|_, call| {
		async move {
			if call.attempt == 1 {
				Err(refused_by_policy("task.delegate"))
			} else {
				Ok(read(&call.path))
			}
		}
		.boxed()
	});
	let (bench, mut run) = bench(&lab, &["file_read"], 1, None);
	assert!(advance(&bench, &mut run).await.is_err());
	assert_eq!(bench.status(&key(&run, 0)).0, "REFUSED");
	advance(&bench, &mut run).await.unwrap();
	assert_eq!(adopted(&run), expected(&[(0, read("p0"))]));
	assert_eq!(bench.status(&key(&run, 0)).0, "COMPLETED");
}

#[tokio::test]
async fn a_noted_refusal_of_an_unsafe_tool_stays_started() {
	let lab = Lab::new(|_, _| async { Err(refused_by_policy("preview.start")) }.boxed());
	let (bench, mut run) = bench(&lab, &["unsafe_test"], 1, None);
	let result = advance(&bench, &mut run).await;
	assert!(matches!(result, Err(Error::AuthorityRefused(_))));
	assert_eq!(bench.status(&key(&run, 0)).0, "STARTED");
}

#[tokio::test]
async fn a_run_authority_refusal_after_the_effect_leaves_the_invocation_started() {
	let lab = Lab::new(|_, _| {
		async {
			Err(Error::AuthorityRefused(Box::new(
				aidash_domain::tool::AuthorityRefusal {
					tool: "file_read".into(),
					check: aidash_domain::tool::RefusalCheck::RunAuthority,
					action: None,
					subject: None,
					call: None,
				},
			)))
		}
		.boxed()
	});
	let (bench, mut run) = bench(&lab, &["file_read"], 1, None);
	let result = advance(&bench, &mut run).await;
	assert!(matches!(result, Err(Error::AuthorityRefused(_))));
	assert_eq!(bench.status(&key(&run, 0)).0, "STARTED");
}

#[tokio::test]
async fn a_refused_error_from_a_batched_call_is_a_call_error() {
	let lab = Lab::new(|_, call| {
		async move {
			if call.path == "p1" {
				Err(Error::Refused(
					"task t was not found or is not visible to this Run".into(),
				))
			} else {
				Ok(read(&call.path))
			}
		}
		.boxed()
	});
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read"],
		2,
		Some(ToolSlots::new(2)),
	);
	advance(&bench, &mut run).await.unwrap();
	assert_eq!(
		adopted(&run),
		expected(&[
			(0, read("p0")),
			(
				1,
				refused_with("task t was not found or is not visible to this Run")
			)
		])
	);
}

#[tokio::test]
async fn batched_calls_do_not_see_each_others_notes() {
	// Arrange: call 0 leaves a note and ends with NotFound; call 1 is refused without a note.
	let lab = Lab::new(|_, call| {
		async move {
			if call.path == "p0" {
				refusal_note::set(refusal_note::Note::new(
					aidash_domain::tool::RefusalCheck::Policy,
					Some("reference.read"),
				));
				tokio::task::yield_now().await;
				Err(Error::NotFound("gone".into()))
			} else {
				tokio::task::yield_now().await;
				Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::PolicyDenied,
				))
			}
		}
		.boxed()
	});
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read"],
		2,
		Some(ToolSlots::new(2)),
	);
	// Act
	advance(&bench, &mut run).await.unwrap();
	// Assert: call 1 saw no note, so it is a Rejected Call with its own reason, not a pause.
	let results = adopted(&run);
	assert_eq!(results[1].1["error"]["code"], "policy_denied");
}

#[tokio::test]
async fn a_refused_admission_is_a_call_error_and_the_batch_goes_on() {
	let lab = Lab::echo();
	lab.admit_refusals.store(1, SeqCst);
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read"],
		2,
		Some(ToolSlots::new(2)),
	);
	advance(&bench, &mut run).await.unwrap();
	let results = adopted(&run);
	assert_eq!(results[0].1["error"]["code"], "policy_denied");
	assert_eq!(results[1], expected(&[(1, read("p1"))])[0]);
	assert_eq!(lab.attempts.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_noted_admission_refusal_stays_declinable_after_a_resume() {
	let lab = Lab::echo();
	lab.admit_refusals.store(2, SeqCst);
	lab.admit_policy.store(true, SeqCst);
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read"],
		2,
		Some(ToolSlots::new(2)),
	);
	for _ in 0..2 {
		let Err(Error::AuthorityRefused(refusal)) = advance(&bench, &mut run).await else {
			panic!("the noted refusal must pause on the first call");
		};
		assert_eq!(refusal.check, RefusalCheck::Policy);
		let refused = refusal.call.unwrap();
		assert_eq!(refused.index, 0);
		assert_eq!(
			bench.0.journal.lock().unwrap()[&refused.key].status,
			"REFUSED"
		);
		assert!(
			lab.attempts.lock().unwrap().is_empty(),
			"no calls could dispatch"
		);
	}
	declined(&mut run, 0);
	lab.admit_refusals.store(1, SeqCst);
	let stopped = pause_of(advance(&bench, &mut run).await).call.unwrap();
	assert_eq!(stopped.index, 1);
	assert_eq!(bench.status(&stopped.key).0, "REFUSED");
	assert!(lab.attempts.lock().unwrap().is_empty());

	declined(&mut run, 1);
	advance(&bench, &mut run).await.unwrap();
	let denial = declined_result();
	assert_eq!(adopted(&run), expected(&[(0, denial.clone()), (1, denial)]));
	assert!(lab.attempts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_noted_refusal_in_a_batch_pauses_after_its_siblings_are_journaled_and_resumes() {
	// Arrange: call 1 is refused by policy the first time only.
	let lab = Lab::new(|_, call| {
		async move {
			if call.path == "p1" && call.attempt == 1 {
				Err(refused_by_policy("reference.read"))
			} else {
				Ok(read(&call.path))
			}
		}
		.boxed()
	});
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read"],
		2,
		Some(ToolSlots::new(2)),
	);
	// Act
	let result = advance(&bench, &mut run).await;
	// Assert: the named pause reaches the caller, nothing is adopted, and only the refused
	// call is REFUSED.
	let Err(Error::AuthorityRefused(refusal)) = result else {
		panic!("expected a named pause, got {result:?}");
	};
	assert_eq!(refusal.action.as_deref(), Some("reference.read"));
	assert_eq!(
		bench.status(&key(&run, 0)),
		("COMPLETED", Some(done(read("p0"))))
	);
	assert_eq!(bench.status(&key(&run, 1)).0, "REFUSED");
	assert!(bench.saved().is_empty());
	// Act: resuming opens the refused call again.
	let mut resumed = bench.admitted_run();
	advance(&bench, &mut resumed).await.unwrap();
	// Assert
	assert_eq!(lab.attempts(&key(&run, 1)), 2);
	assert_eq!(
		adopted(&resumed),
		expected(&[(0, read("p0")), (1, read("p1"))])
	);
}

#[tokio::test]
async fn a_refusal_in_compaction_is_named_after_its_stage_and_the_check_it_noted() {
	let (error, _) = refusal_note::scoped(async {
		refusal_note::set(refusal_note::Note::new(
			aidash_domain::tool::RefusalCheck::Catalog,
			Some("model.infer"),
		));
		at_stage("compaction")(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	})
	.await;
	let Error::AuthorityRefused(refusal) = error else {
		panic!("expected a named pause, got {error:?}");
	};
	assert_eq!(
		refusal.to_string(),
		"compaction: Catalog Approval refused model.infer"
	);
	// Without a note the check is Unnamed, and every other error passes through.
	let (error, _) =
		refusal_note::scoped(async { at_stage("compaction")(Error::Unauthorized) }).await;
	assert!(matches!(
		error,
		Error::AuthorityRefused(ref refusal) if refusal.to_string() == "compaction: an authority check refused this step"
	));
	assert!(matches!(
		at_stage("compaction")(Error::Conflict("x".into())),
		Error::Conflict(_)
	));
}

fn declined(run: &mut Run, index: usize) {
	run.recovery
		.declined_calls
		.push(aidash_domain::run_state::DeclinedCall {
			key: key(run, index),
			kind: aidash_domain::tool::RefusalKind::Policy,
		});
}
/// What the Run stores for a Declined Call.
fn declined_result() -> Value {
	aidash_domain::agent_result::AgentReply::new(
		aidash_domain::agent_result::AgentResult::rejected(
			&aidash_domain::tool::RefusalKind::Policy,
		),
		std::time::Duration::ZERO,
	)
	.stored()
	.unwrap()
}
fn pause_of(result: Result<()>) -> aidash_domain::tool::AuthorityRefusal {
	let Err(Error::AuthorityRefused(refusal)) = result else {
		panic!("expected a pause, got {result:?}");
	};
	*refusal
}

#[tokio::test]
async fn a_gate_refusal_names_the_call_it_stopped() {
	let lab = Lab::echo();
	let (bench, mut run) = bench(&lab, &["file_read"], 1, None);
	bench.refuse("call-0");
	let refusal = pause_of(advance(&bench, &mut run).await);
	assert_eq!(
		refusal.call,
		Some(aidash_domain::tool::RefusedCall {
			key: key(&run, 0),
			index: 0,
			replay_safe: true,
			tool_call: Some(aidash_domain::tool::RefusedToolCall {
				name: "file_read".into(),
				arguments: json!({"file_id": Uuid::from_u128(1), "representation": "text"})
			}),
		})
	);
	// The gate runs before the call is journaled.
	assert!(bench.starts().is_empty());
}

#[tokio::test]
async fn catch_up_refusal_keeps_the_filtered_calls_arguments() {
	let lab = Lab::echo();
	let (bench, mut run) = bench(&lab, &["workspace_read"], 1, None);
	let progress = run.state.tool_mut().unwrap();
	progress.run_message_catchup = true;
	progress.response.tool_calls.insert(
		0,
		ToolCall {
			id: "unadvertised".into(),
			name: "not_advertised".into(),
			arguments: json!({"wrong": true}),
		},
	);
	bench.refuse("call-0");
	let refusal = pause_of(advance(&bench, &mut run).await);
	assert_eq!(refusal.tool, "workspace_read");
	let stopped = serde_json::to_value(refusal.call.unwrap()).unwrap();
	assert_eq!(stopped["index"], 0);
	assert_eq!(stopped["tool_call"]["name"], "workspace_read");
	assert_eq!(stopped["tool_call"]["arguments"], json!({"path": "p0"}));
}

#[tokio::test]
async fn a_declined_gate_refusal_reaches_the_model_without_the_gate_or_the_tool() {
	let lab = Lab::echo();
	let (bench, mut run) = bench(&lab, &["file_read"], 1, None);
	bench.refuse("call-0");
	declined(&mut run, 0);
	advance(&bench, &mut run).await.unwrap();
	assert_eq!(adopted(&run), expected(&[(0, declined_result())]));
	// The decision is read before the gate, so the gate never refuses it again.
	assert!(bench.consulted().is_empty());
	assert!(lab.events("invoke").is_empty());
	assert!(bench.starts().is_empty());
	assert!(run.recovery.declined_calls.is_empty());
	assert_eq!(progress(&run), (1, None));
}

#[tokio::test]
async fn a_declined_refused_call_is_answered_without_running_again() {
	let lab = Lab::new(|_, _| async { Err(refused_by_policy("task.delegate")) }.boxed());
	let (bench, mut run) = bench(&lab, &["file_read"], 1, None);
	let refusal = pause_of(advance(&bench, &mut run).await);
	assert_eq!(bench.status(&key(&run, 0)).0, "REFUSED");
	assert_eq!(refusal.call.as_ref().unwrap().key, key(&run, 0));
	// The store moves the row to COMPLETED with the sentence and keeps the decision.
	bench.seed(&key(&run, 0), "COMPLETED", Some(declined_result()));
	declined(&mut run, 0);
	advance(&bench, &mut run).await.unwrap();
	assert_eq!(adopted(&run), expected(&[(0, declined_result())]));
	assert_eq!(lab.events("invoke").len(), 1);
	assert_eq!(progress(&run), (1, None));
}

#[tokio::test]
async fn the_same_refusal_after_a_decline_pauses_the_run_again() {
	let lab = Lab::echo();
	let (bench, mut run) = bench(&lab, &["file_read"], 1, None);
	bench.refuse("call-0");
	declined(&mut run, 0);
	advance(&bench, &mut run).await.unwrap();
	// The model calls again in its next response, which has its own keys.
	{
		let state = run.state.tool_mut().unwrap();
		state.cursor = 0;
		state.response_epoch = EPOCH + 1;
	}
	run.recovery.declined_calls.clear();
	let refusal = pause_of(advance(&bench, &mut run).await);
	assert_eq!(
		refusal.call.unwrap().key,
		format!("{}:{}:0", run.id, EPOCH + 1)
	);
}

#[tokio::test]
async fn a_fresh_batch_shrinks_at_a_declined_call_and_the_sequential_path_answers_it() {
	let lab = Lab::echo();
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read", "file_read"],
		3,
		Some(ToolSlots::new(3)),
	);
	bench.refuse("call-1");
	declined(&mut run, 1);
	advance(&bench, &mut run).await.unwrap();
	assert!(bench.admitted().is_empty());
	assert_eq!(progress(&run), (1, None));
	advance(&bench, &mut run).await.unwrap();
	assert_eq!(
		adopted(&run),
		expected(&[(0, read("p0")), (1, declined_result())])
	);
	assert!(!bench.consulted().contains(&"call-1".to_owned()));
	assert!(run.recovery.declined_calls.is_empty());
}

#[tokio::test]
async fn a_resumed_batch_answers_a_declined_call_through_its_stored_result() {
	let lab = Lab::echo();
	let names = ["file_read", "file_read", "file_read"];
	let (bench, mut run) = bench(&lab, &names, 3, Some(ToolSlots::new(3)));
	run.state.tool_mut().unwrap().batch_end = Some(3);
	let stored = declined_result();
	bench.seed(&key(&run, 0), "STARTED", None);
	bench.seed(&key(&run, 1), "COMPLETED", Some(stored.clone()));
	bench.seed(&key(&run, 2), "STARTED", None);
	bench.refuse("call-1");
	declined(&mut run, 1);
	advance(&bench, &mut run).await.unwrap();
	assert_eq!(
		adopted(&run),
		expected(&[(0, read("p0")), (1, stored), (2, read("p2"))])
	);
	assert!(!bench.consulted().contains(&"call-1".to_owned()));
	assert!(run.recovery.declined_calls.is_empty());
	assert_eq!(progress(&run), (3, None));
}

#[tokio::test]
async fn declining_one_of_two_refused_calls_leaves_the_run_paused_on_the_other() {
	let lab = Lab::echo();
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read"],
		2,
		Some(ToolSlots::new(2)),
	);
	bench.refuse("call-0");
	bench.refuse("call-1");
	let first = pause_of(advance(&bench, &mut run).await);
	assert_eq!(first.call.as_ref().unwrap().index, 0);
	declined(&mut run, 0);
	advance(&bench, &mut run).await.unwrap();
	assert_eq!(adopted(&run), expected(&[(0, declined_result())]));
	let second = pause_of(advance(&bench, &mut run).await);
	assert_eq!(second.call.as_ref().unwrap().index, 1);
	assert_eq!(second.call.unwrap().key, key(&run, 1));
}

#[tokio::test]
async fn a_newer_message_does_not_swallow_the_answer_to_a_declined_call() {
	let lab = Lab::echo();
	let (bench, mut run) = bench(&lab, &["file_read", "file_read", "file_read"], 1, None);
	bench.refuse("call-0");
	// The person declined the call at the cursor and a later one, then sent a message that the
	// stored response has not seen.
	declined(&mut run, 0);
	declined(&mut run, 2);
	bench.accept_message(
		run.state.tool().unwrap().included_input_seq + 1,
		"Try the notes.",
	);
	advance(&bench, &mut run).await.unwrap();
	// The response is discarded whole, as before, and nothing ran or consulted the gate.
	assert!(matches!(run.state, RunState::Thinking(_)));
	assert!(bench.consulted().is_empty());
	assert!(lab.events("invoke").is_empty());
	// Yet the next request holds the declined calls with their sentences, and no other call.
	assert_eq!(
		adopted(&run),
		expected(&[(0, declined_result()), (2, declined_result())])
	);
	assert!(run.recovery.declined_calls.is_empty());
}

#[tokio::test]
async fn a_newer_message_leaves_an_undeclined_response_to_be_discarded_alone() {
	let lab = Lab::echo();
	let (bench, mut run) = bench(&lab, &["file_read", "file_read"], 1, None);
	bench.accept_message(
		run.state.tool().unwrap().included_input_seq + 1,
		"Try the notes.",
	);
	advance(&bench, &mut run).await.unwrap();
	assert!(matches!(run.state, RunState::Thinking(_)));
	assert!(adopted(&run).is_empty());
}

#[tokio::test]
async fn placement_before_an_unsafe_send_preserves_the_key_without_spending_a_delivery_attempt() {
	let lab = Lab::new(|_, call| {
		async move {
			if call.attempt == 1 {
				Err(aidash_application::PlacementContention::new(
					Uuid::nil(),
					std::io::Error::from(std::io::ErrorKind::WouldBlock),
				)
				.into())
			} else {
				Ok(read(&call.path))
			}
		}
		.boxed()
	});
	let (bench, mut run) = bench(&lab, &["unsafe_test"], 1, None);
	let first = advance(&bench, &mut run).await.unwrap_err();
	assert_eq!(first.placement_contention().unwrap().space, Uuid::nil());
	let id = key(&run, 0);
	{
		let journal = bench.0.journal.lock().unwrap();
		assert!(
			journal[&id].delivery_pending,
			"an unsent call must not need reconciliation"
		);
		assert_eq!(journal[&id].delivery_failures, 0);
	}
	advance(&bench, &mut run).await.unwrap();
	assert_eq!(lab.attempts(&id), 2);
	assert_eq!(adopted(&run), expected(&[(0, read("p0"))]));
}

#[tokio::test]
async fn placement_resume_rechecks_batch_authority_and_preserves_finished_siblings() {
	let lab = Lab::new(|_, call| {
		async move {
			if call.path == "p1" && call.attempt == 1 {
				return Err(aidash_application::PlacementContention::new(
					Uuid::nil(),
					std::io::Error::from(std::io::ErrorKind::WouldBlock),
				)
				.into());
			}
			Ok(read(&call.path))
		}
		.boxed()
	});
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read", "file_read"],
		3,
		Some(ToolSlots::new(3)),
	);
	assert!(
		advance(&bench, &mut run)
			.await
			.unwrap_err()
			.is_placement_contention()
	);
	assert_eq!(
		bench.status(&key(&run, 0)),
		("COMPLETED", Some(done(read("p0"))))
	);
	assert_eq!(
		bench.status(&key(&run, 2)),
		("COMPLETED", Some(done(read("p2"))))
	);
	let mut resumed = bench.admitted_run();
	bench.deny("call-0");
	bench.deny("call-1");
	advance(&bench, &mut resumed).await.unwrap();
	for i in 0..3 {
		assert_eq!(lab.attempts(&key(&run, i)), 1);
	}
	assert_eq!(
		bench.status(&key(&run, 0)),
		("COMPLETED", Some(done(read("p0"))))
	);
	assert_eq!(
		adopted(&resumed),
		expected(&[
			(0, refused_with("call-0 revoked")),
			(1, refused_with("call-1 revoked")),
			(2, read("p2")),
		])
	);
}

#[tokio::test]
async fn tool_batch_merges_refusal_notes_in_call_order_when_completions_reverse() {
	// Call 0 waits for call 1 to finish before finishing itself, so completion
	// order is [call 1, call 0] while call order is [call 0, call 1].
	let call_1_done = Arc::new(Notify::new());
	let call_0_wait = Arc::clone(&call_1_done);
	let lab = Lab::new(move |_, call| {
		let call_1_done = Arc::clone(&call_1_done);
		let call_0_wait = Arc::clone(&call_0_wait);
		async move {
			if call.path == "p0" {
				tokio::time::timeout(RENDEZVOUS, call_0_wait.notified())
					.await
					.map_err(|_| Error::Unavailable("call 1 did not finish first".into()))?;
				refusal_note::set(RefusalNote::new(RefusalCheck::Policy, Some("call_0.check")));
			} else {
				refusal_note::set(RefusalNote::new(
					RefusalCheck::Catalog,
					Some("call_1.check"),
				));
				call_1_done.notify_one();
			}
			Ok(read(&call.path))
		}
		.boxed()
	});
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read"],
		2,
		Some(ToolSlots::new(2)),
	);
	let merged = refusal_note::within(async {
		advance(&bench, &mut run).await.unwrap();
		refusal_note::take()
	})
	.await;
	assert_eq!(
		merged,
		Some(RefusalNote::new(
			RefusalCheck::Catalog,
			Some("call_1.check")
		)),
		"call 1 note must win over call 0 note because call-order merge applies 0 then 1"
	);

	// Also prove call 0's note survives when call 1 finishes first with no note.
	let call_1_done = Arc::new(Notify::new());
	let call_0_wait = Arc::clone(&call_1_done);
	let lab = Lab::new(move |_, call| {
		let call_1_done = Arc::clone(&call_1_done);
		let call_0_wait = Arc::clone(&call_0_wait);
		async move {
			if call.path == "p0" {
				tokio::time::timeout(RENDEZVOUS, call_0_wait.notified())
					.await
					.map_err(|_| Error::Unavailable("call 1 did not finish first".into()))?;
				refusal_note::set(RefusalNote::new(RefusalCheck::Policy, Some("call_0.only")));
			} else {
				call_1_done.notify_one();
			}
			Ok(read(&call.path))
		}
		.boxed()
	});
	let (bench, mut run) = self::bench(
		&lab,
		&["file_read", "file_read"],
		2,
		Some(ToolSlots::new(2)),
	);
	let merged = refusal_note::within(async {
		advance(&bench, &mut run).await.unwrap();
		refusal_note::take()
	})
	.await;
	assert_eq!(
		merged,
		Some(RefusalNote::new(RefusalCheck::Policy, Some("call_0.only")))
	);
}

#[tokio::test]
async fn tool_batch_refuses_adoption_when_child_swallows_stale_visibility_epoch() {
	use aidash_application::task_group::{ExpectedVisibilityEpoch, visibility};

	let lab = Lab::new(|_, call| {
		async move {
			if call.path == "p0" {
				assert_eq!(
					visibility::current_expected_epoch(),
					Some(ExpectedVisibilityEpoch(7))
				);
				// Simulate a child that detects staleness and swallows the error locally.
				let err = visibility::check_expected_epoch(8).unwrap_err();
				assert_eq!(err.expected, 7);
				assert_eq!(err.observed, 8);
			} else {
				visibility::check_expected_epoch(7).unwrap();
			}
			Ok(read(&call.path))
		}
		.boxed()
	});
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read"],
		2,
		Some(ToolSlots::new(2)),
	);
	*bench.0.expected_epoch.lock().unwrap() = Some(ExpectedVisibilityEpoch(7));

	let result = advance(&bench, &mut run).await;
	assert!(
		matches!(result, Err(Error::VisibilityChanged)),
		"expected VisibilityChanged, got {result:?}"
	);
	assert!(adopted(&run).is_empty());
	assert!(bench.saved().is_empty());
	assert!(bench.reports().is_empty());
	assert_eq!(progress(&run), (0, Some(2)));
	assert_eq!(bench.status(&key(&run, 0)).0, "STARTED");
	assert_eq!(bench.status(&key(&run, 1)).0, "COMPLETED");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_batch_cancellation_waits_for_drain_supervisor_before_advancing_generation() {
	use aidash_application::task_group::{ChildContext, DrainSupervisor, TaskGroup};

	let started = Arc::new(Notify::new());
	let drop_started = Arc::new(Notify::new());
	let release_drop = Arc::new(AtomicBool::new(false));
	let drop_finished = Arc::new(AtomicBool::new(false));

	struct BlockingDrop {
		started: Arc<Notify>,
		release: Arc<AtomicBool>,
		finished: Arc<AtomicBool>,
	}
	impl Drop for BlockingDrop {
		fn drop(&mut self) {
			self.started.notify_one();
			while !self.release.load(SeqCst) {
				std::thread::sleep(Duration::from_millis(5));
			}
			self.finished.store(true, SeqCst);
		}
	}

	let started_hook = Arc::clone(&started);
	let drop_started_hook = Arc::clone(&drop_started);
	let release_hook = Arc::clone(&release_drop);
	let finished_hook = Arc::clone(&drop_finished);
	let lab = Lab::new(move |_, call| {
		let started = Arc::clone(&started_hook);
		let drop_started = Arc::clone(&drop_started_hook);
		let release = Arc::clone(&release_hook);
		let finished = Arc::clone(&finished_hook);
		async move {
			if call.path == "p0" {
				let _guard = BlockingDrop {
					started: drop_started,
					release,
					finished,
				};
				started.notify_one();
				std::future::pending::<Result<Value>>().await
			} else {
				std::future::pending::<Result<Value>>().await
			}
		}
		.boxed()
	});
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read"],
		2,
		Some(ToolSlots::new(2)),
	);
	let supervisor = DrainSupervisor::new(1);
	let sup_parent = supervisor.clone();
	let bench_parent = bench.clone();
	let mut parent = Box::pin(aidash_application::OutsideTx::with_owner(
		aidash_application::OutsideTx::with_root(
			|_| {},
			async move |outside| {
				let mut group = TaskGroup::new();
				group
					.try_spawn_root_with_context(
						outside,
						ChildContext::new().abort_under(sup_parent),
						move |child| {
							Box::pin(async move {
								let mut vis = bench_parent.clone();
								Executor::new(&bench_parent)
									.advance(child, &mut run, bench_parent.0.token, &mut vis)
									.await
							})
						},
					)
					.unwrap();
				let _ = group.join_first_unless_draining().await;
			},
		),
	));

	assert!(futures_util::poll!(&mut parent).is_pending());
	started.notified().await;
	// Drop the parent future directly while both admitted children are running.
	drop(parent);
	drop_started.notified().await;

	let mut drain = Box::pin(supervisor.abort_and_drain());
	assert!(
		tokio::time::timeout(Duration::from_millis(80), &mut drain)
			.await
			.is_err(),
		"drain barrier must stay held until delayed batch child cleanup finishes"
	);
	assert!(!drop_finished.load(SeqCst));

	release_drop.store(true, SeqCst);
	let drained = tokio::time::timeout(Duration::from_secs(5), drain)
		.await
		.expect("drain completes after child drop finishes");
	assert!(drop_finished.load(SeqCst));
	let next = supervisor.next_generation(drained).unwrap();
	assert_eq!(next.generation(), 2);
}

#[tokio::test]
async fn tool_batch_error_precedence_keeps_max_retry_delay_over_placement_and_non_external_over_retry()
 {
	let lab = Lab::new(|_, call| {
		async move {
			match call.path.as_str() {
				"p0" => Err(aidash_application::PlacementContention::new(
					Uuid::nil(),
					std::io::Error::from(std::io::ErrorKind::WouldBlock),
				)
				.into()),
				"p1" => Err(Error::ToolNotDelivered {
					message: "short".into(),
					retry_after: Some(Duration::from_secs(2)),
				}),
				_ => Err(Error::ToolNotDelivered {
					message: "long".into(),
					retry_after: Some(Duration::from_secs(5)),
				}),
			}
		}
		.boxed()
	});
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read", "file_read"],
		3,
		Some(ToolSlots::new(3)),
	);
	let err = advance(&bench, &mut run).await.unwrap_err();
	assert!(
		matches!(&err, Error::ToolRetry { retry_after: Some(delay), .. } if *delay == Duration::from_secs(5)),
		"expected ToolRetry with max delay 5s over PlacementContention, got {err:?}"
	);

	let lab = Lab::new(|_, call| {
		async move {
			match call.path.as_str() {
				"p0" => Err(Error::ToolNotDelivered {
					message: "retry".into(),
					retry_after: Some(Duration::from_secs(10)),
				}),
				_ => Err(Error::Conflict("non-external conflict".into())),
			}
		}
		.boxed()
	});
	let (bench, mut run) = self::bench(
		&lab,
		&["file_read", "file_read"],
		2,
		Some(ToolSlots::new(2)),
	);
	let err = advance(&bench, &mut run).await.unwrap_err();
	assert!(
		matches!(&err, Error::Conflict(message) if message == "non-external conflict"),
		"expected non-external failure to outrank ToolRetry, got {err:?}"
	);
}

#[tokio::test]
async fn tool_batch_raises_a_childs_panic_after_its_siblings_have_stopped() {
	let started = Arc::new(Notify::new());
	let sibling = Arc::clone(&started);
	let lab = Lab::new(move |_, call| {
		let sibling = Arc::clone(&sibling);
		async move {
			if call.path == "p0" {
				sibling.notified().await;
				panic!("call 0 failed");
			}
			sibling.notify_one();
			std::future::pending::<Result<Value>>().await
		}
		.boxed()
	});
	let (bench, mut run) = bench(
		&lab,
		&["file_read", "file_read"],
		2,
		Some(ToolSlots::new(2)),
	);
	let panic = tokio::time::timeout(
		PATIENCE,
		std::panic::AssertUnwindSafe(advance(&bench, &mut run)).catch_unwind(),
	)
	.await
	.expect("the batch must not wait for a call that ended without a result")
	.unwrap_err();
	assert_eq!(panic.downcast_ref::<&str>(), Some(&"call 0 failed"));
	assert_eq!(lab.in_flight.load(SeqCst), 0, "a sibling is still running");
	assert!(adopted(&run).is_empty());
}

#[tokio::test]
async fn an_in_flight_hold_bridges_a_released_external_call_and_hands_back_to_the_lease() {
	let lab = Lab::echo();
	let (bench, mut run) = bench(&lab, &["journal_query"], 1, None);
	deferred(&mut run, &["journal_query"], &["journal_query"]);
	bench.0.releases.store(true, SeqCst);
	bench.0.track_in_flight.store(true, SeqCst);

	advance(&bench, &mut run).await.unwrap();

	assert_eq!(
		lab.events.lock().unwrap().as_slice(),
		[
			"lease:in_flight.acquire".to_owned(),
			"admit:p0".to_owned(),
			"lease:authority.release".to_owned(),
			"lease:visibility.suspend".to_owned(),
			format!("dispatch:{}", key(&run, 0)),
			"lease:visibility.resume_in_flight".to_owned(),
			"lease:authority.resume".to_owned(),
			"lease:in_flight.release".to_owned(),
		]
	);
	assert_eq!(adopted(&run).len(), 1);
}

#[tokio::test]
async fn a_raised_authority_change_freezes_an_unsent_external_call_before_admission() {
	let lab = Lab::echo();
	let (bench, mut run) = bench(&lab, &["journal_query"], 1, None);
	deferred(&mut run, &["journal_query"], &["journal_query"]);
	bench.0.releases.store(true, SeqCst);
	bench.0.track_in_flight.store(true, SeqCst);
	bench.0.in_flight_yields.store(1, SeqCst);

	advance(&bench, &mut run).await.unwrap();

	assert_eq!(
		lab.events.lock().unwrap().as_slice(),
		[
			"lease:in_flight.yield".to_owned(),
			"lease:authority.release".to_owned(),
			"lease:visibility.suspend".to_owned(),
			"lease:visibility.resume".to_owned(),
			"lease:authority.resume".to_owned(),
			"lease:in_flight.acquire".to_owned(),
			"admit:p0".to_owned(),
			"lease:authority.release".to_owned(),
			"lease:visibility.suspend".to_owned(),
			format!("dispatch:{}", key(&run, 0)),
			"lease:visibility.resume_in_flight".to_owned(),
			"lease:authority.resume".to_owned(),
			"lease:in_flight.release".to_owned(),
		]
	);
	assert_eq!(lab.attempts(&key(&run, 0)), 1);
	assert_eq!(adopted(&run).len(), 1);
}

#[tokio::test]
async fn an_authority_change_tool_does_not_take_an_in_flight_hold() {
	let lab = Lab::echo();
	let (bench, mut run) = bench(&lab, &["authority_test"], 1, None);
	bench.0.releases.store(true, SeqCst);
	bench.0.track_in_flight.store(true, SeqCst);

	advance(&bench, &mut run).await.unwrap();

	assert_eq!(
		lab.events.lock().unwrap().as_slice(),
		[
			"admit:p0".to_owned(),
			"lease:authority.release".to_owned(),
			"lease:visibility.suspend".to_owned(),
			format!("dispatch:{}", key(&run, 0)),
			"lease:visibility.resume".to_owned(),
			"lease:authority.resume".to_owned(),
		]
	);
	assert_eq!(adopted(&run).len(), 1);
}
