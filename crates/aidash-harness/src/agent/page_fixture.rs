//! Shared execution fixtures for page images and independent reading.
use super::*;
use aidash_domain::{provider::ModelResponse, registry::Entry, run_input::RunInput};
use async_trait::async_trait;
use std::sync::{
	Arc, Mutex,
	atomic::{AtomicBool, Ordering},
};

pub(super) struct NoVisibility;

#[async_trait]
impl ExecutionVisibility for NoVisibility {
	async fn suspend(&mut self) -> Result<()> {
		Ok(())
	}
	async fn resume(&mut self, _: &mut aidash_application::OutsideTx) -> Result<()> {
		Ok(())
	}
}

#[derive(Clone)]
pub(super) struct PageHome {
	pub task: Arc<Mutex<Task>>,
	pub inputs: Arc<Mutex<Vec<RunInput>>>,
	pub complete_called: Arc<AtomicBool>,
}

impl PageHome {
	pub fn new(run: &Run, description: &str, goal: Option<String>) -> Self {
		Self {
			task: Arc::new(Mutex::new(Task {
				id: run.task_id,
				thread_id: run.thread_id,
				title: "OCR item".into(),
				description: description.into(),
				status: TaskStatus::Open,
				goal,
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
				created_at: run.updated_at,
			})),
			inputs: Arc::default(),
			complete_called: Arc::default(),
		}
	}
}

#[async_trait]
impl ExecutionHome for PageHome {
	fn local(&self) -> bool {
		true
	}
	fn has_local_authority(&self) -> bool {
		true
	}
	async fn task(&self, _: &mut aidash_application::OutsideTx) -> Result<Task> {
		Ok(self.task.lock().unwrap().clone())
	}
	async fn claim(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: &Task,
		_: &Entry,
	) -> Result<Task> {
		Ok(self.task.lock().unwrap().clone())
	}
	async fn transition(
		&self,
		_: &mut aidash_application::OutsideTx,
		next: TaskStatus,
	) -> Result<Task> {
		let mut task = self.task.lock().unwrap();
		task.status = next;
		Ok(task.clone())
	}
	async fn prerequisite_status(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: Uuid,
	) -> Result<TaskStatus> {
		unreachable!("the page fixture's Task depends on no other")
	}
	async fn read_record(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: &str,
		id: &str,
	) -> Result<Value> {
		let id: Uuid = id.parse().unwrap();
		let inputs = self.inputs.lock().unwrap();
		let input = inputs
			.iter()
			.find(|input| input.message_id == Some(id))
			.expect("run input");
		Ok(json!(Message {
			causing_event: None,
			dedup_key: None,
			trace_id: None,
			id,
			thread_id: self.task.lock().unwrap().thread_id,
			sender: input.sender.clone(),
			content: input.content.clone(),
			completion: None,
			idempotency_key: Some(input.idempotency_key.clone()),
			created_at: "2026-10-02T00:00:00Z".parse().unwrap(),
			run_id: None,
		}))
	}
	async fn read_record_chunk(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: &str,
		_: &str,
		_: usize,
		_: usize,
	) -> Result<Value> {
		unreachable!()
	}
	async fn observation(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: usize,
		_: usize,
	) -> Result<Value> {
		Ok(json!({}))
	}
	async fn step_observation(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: usize,
		_: usize,
	) -> Result<Value> {
		Ok(json!({}))
	}
	async fn observation_fitted(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: usize,
		_: usize,
		_: &ObservationFit<'_>,
	) -> Result<Option<(usize, Value)>> {
		unreachable!()
	}
	async fn child_summary(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: Uuid,
	) -> Result<ChildTaskSummary> {
		Ok(ChildTaskSummary::default())
	}
	async fn complete(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: &str,
		completion: &aidash_domain::deliverable::Completion,
		_: &[Uuid],
	) -> Result<aidash_domain::deliverable::Completion> {
		self.complete_called.store(true, Ordering::SeqCst);
		Ok(completion.clone())
	}
	async fn abandon_unassigned(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: Uuid,
		_: &[Uuid],
	) -> Result<Vec<Uuid>> {
		Ok(vec![])
	}
	async fn report(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: &str,
		_: &str,
		_: Value,
	) -> Result<()> {
		Ok(())
	}
	async fn response_message(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: Uuid,
		_: i64,
		_: &str,
		_: &str,
	) -> Result<()> {
		Ok(())
	}
}

pub(super) struct PageReservation;

#[async_trait]
impl InferenceReservation for PageReservation {
	async fn settle(
		self: Box<Self>,
		_: &mut aidash_application::OutsideTx,
		_: &ModelResponse,
	) -> Result<()> {
		Ok(())
	}
	async fn abort(self: Box<Self>, _: &mut aidash_application::OutsideTx) -> Result<()> {
		Ok(())
	}
}

// Expand the scenario-specific methods before async_trait rewrites the impl.
macro_rules! page_store {
	($backend:ty { $($method:item)* }) => {
		#[async_trait]
		impl ExecutionCatalog for $backend {
			async fn get_for_run(&self, _: &Run, id: &str, _: &str) -> Result<Entry> {
				if id == "model" {
					return Ok(self.model_entry());
				}
				Ok(serde_json::from_value(json!({
					"id": id,
					"version": "1.0.0",
					"kind": "agent",
					"name": {"en": id},
					"description": {"en": "Fixture"},
					"config": {}
				}))
				.unwrap())
			}
			fn skill_instructions(&self, _: &Entry) -> Result<String> {
				Ok(String::new())
			}
			fn content_digest(&self, content: &str) -> String {
				aidash_domain::registry::rules::digest(&json!(content))
			}
		}

		#[async_trait]
		impl ExecutionStore for $backend {
			async fn wait_events(
				&self,
				_: &mut aidash_application::OutsideTx,
				_: &Run,
				_: i64,
				_: &aidash_domain::WaitFilter,
			) -> Result<WaitEvents> {
				Ok(WaitEvents::default())
			}
			async fn unfinished_owned_tasks(&self, _: &Run) -> Result<u64> {
				Ok(0)
			}
			$($method)*
			async fn start_inference(&self, _: &Run, _: Uuid, _: InferenceAttemptId) -> Result<()> {
				Ok(())
			}
			async fn append_inference_progress(
				&self,
				_: &Run,
				_: Uuid,
				_: InferenceAttemptId,
				_: &[aidash_domain::provider::progress::InferenceProgress],
			) -> Result<()> {
				Ok(())
			}
			async fn finish_inference(
				&self,
				_: &Run,
				_: Uuid,
				_: InferenceAttemptId,
				_: ProgressOutcome,
			) -> Result<()> {
				Ok(())
			}
			async fn emit(&self, _: &mut aidash_application::OutsideTx, thread: Option<Uuid>, kind: &str, data: Value) -> Result<Event> {
				Ok(Event {
					sequence: 1,
					id: Uuid::new_v4(),
					node: None,
					thread_id: thread,
					kind: kind.into(),
					data,
					created_at: chrono::Utc::now(),
				})
			}
			async fn run_inputs(&self, _: &mut aidash_application::OutsideTx, _: Uuid) -> Result<Vec<RunInput>> {
				Ok(self.0.home.inputs.lock().unwrap().clone())
			}
			async fn begin_final_completion(&self, _: &Run, _: Uuid) -> Result<bool> {
				Ok(true)
			}
			async fn human_request(&self, _: &Run, _: &str, _: &str, _: &str) -> Result<HumanRequest> {
				unreachable!()
			}
			async fn human_request_by_id(&self, _: Uuid) -> Result<HumanRequest> {
				unreachable!()
			}
			async fn invocation_start(
				&self,
				_: &Run,
				_: Uuid,
				_: &str,
				_: &str,
				_: &Value,
				_: bool,
			) -> Result<InvocationOutcome> {
				Ok(InvocationOutcome {
					agent_refusal: false,
					status: InvocationState::Started,
					result: None,
					uncertain_reason: None,
					retrying: false,
					unexecuted: true,
				})
			}
			async fn invocation_dispatched(&self, _: &Run, _: Uuid, _: &str) -> Result<bool> {
				Ok(false)
			}
			async fn invocation_start_batch(
				&self,
				_: &Run,
				_: Uuid,
				_: &[BatchInvocation<'_>],
			) -> Result<Vec<InvocationOutcome>> {
				unreachable!()
			}
			async fn finish_tool_result(
				&self,
				_: &Run,
				_: Uuid,
				_: &str,
				output: &Value,
				_: bool,
			) -> Result<Value> {
				Ok(output.clone())
			}
			async fn reconciliation_request(&self, _: &mut Run, _: Uuid, _: &str, _: &str) -> Result<()> {
				Ok(())
			}
			async fn record_usage_dispatch(&self, _: &Run, _: Uuid, _: &UsageDispatch) -> Result<()> {
				Ok(())
			}
			async fn begin_compaction(
				&self,
				_: &Run,
				_: Uuid,
				_: &aidash_domain::context::recovery::Attempt,
				_: aidash_domain::context::recovery::SummaryAllowance,
			) -> Result<()> {
				Ok(())
			}
			async fn settle_compaction(
				&self,
				_: &Run,
				_: Uuid,
				_: Uuid,
				_: &aidash_domain::context::recovery::Settlement,
			) -> Result<()> {
				Ok(())
			}
			async fn adopt_compaction(
				&self,
				_: &Run,
				_: Uuid,
				_: Uuid,
				_: &aidash_domain::context::recovery::Settlement,
			) -> Result<()> {
				Ok(())
			}
		}
	};
}
pub(super) use page_store;
