use super::*;
use aidash_application::ports::{InferenceProgressSink, ModelProvider, bindings::BindingResolver};
use aidash_domain::{
	context::sources::{RetrievalKey, RetrievalScope},
	media::{MediaReference, ModelMedia, PageImageSelection},
	provider::{ContentPart, ModelRequest, ModelResponse, ToolCall, usage::*},
	registry::{EntityRef, Entry},
	run_input::RunInput,
};
use async_trait::async_trait;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

fn page(path: &str, page: u32, source_digest: &str, page_image: &str) -> PageImageSelection {
	PageImageSelection {
		visual: None,
		page_image: page_image.into(),
		page,
		origin: aidash_domain::media::PageImageOrigin::Reference { path: path.into() },
		source_digest: source_digest.into(),
	}
}

fn push_page_read(context: &mut Context, selection: &PageImageSelection) {
	let epoch = context.journal.head as i64 + 1;
	let id = format!("read-{epoch}");
	context.push(ContextEvent::Assistant {
		provider_activity: vec![],
		epoch,
		text: String::new(),
		calls: vec![id.clone()],
		reasoning: None,
	});
	context.push(ContextEvent::Tool {
		call: ToolCall {
			id,
			name: "file_read".into(),
			arguments: json!({"path": selection.origin.source_ref(), "page": selection.page, "representation": "page_image"}),
		},
		result: json!({"status": "completed"}),
		media: Some(Box::new(MediaReference {
			selection: ModelMedia::PageImage(selection.clone()),
			name: format!("Page {} of {}", selection.page, selection.origin.source_ref()),
			audio: false,
			unavailable: false,
			format: None,
		})),
	});
}

enum MediaOutcome {
	RealImage,
	TextOnlyOmission,
}

#[derive(Clone)]
struct HarnessBackend(Arc<HarnessState>);

struct HarnessState {
	token: Uuid,
	retry_limit: Mutex<Option<u8>>,
	usages: Mutex<Vec<UsageOutcome>>,
	task: Mutex<Task>,
	modalities: Mutex<Vec<&'static str>>,
	max_images_per_request: Mutex<Option<usize>>,
	media_outcome: Mutex<MediaOutcome>,
	infer_outcomes: Mutex<VecDeque<Result<ModelResponse>>>,
	deny_resume: Mutex<bool>,
	deny_source_after_dispatch: Mutex<bool>,
	fail_save_event: Mutex<Option<&'static str>>,
	requests: Mutex<Vec<ModelRequest>>,
	writes: Mutex<Vec<(String, Run)>>,
	inputs: Mutex<Vec<RunInput>>,
	human_images: Mutex<BTreeMap<Uuid, MediaReference>>,
	journal: Mutex<Vec<(Uuid, aidash_domain::context::HistoryEntry)>>,
	tools_map: Mutex<Tools>,
	model_media_batch_sizes: Mutex<Vec<usize>>,
}

impl HarnessBackend {
	fn new(run: &Run) -> Self {
		let now = run.updated_at;
		Self(Arc::new(HarnessState {
			token: run.lease_owner.expect("fixture lease token"),
			retry_limit: Mutex::new(None),
			usages: Mutex::new(vec![]),
			task: Mutex::new(Task {
				id: run.task_id,
				thread_id: run.thread_id,
				title: "OCR item".into(),
				description: "Read page image".into(),
				status: TaskStatus::Open,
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
			}),
			modalities: Mutex::new(vec!["text", "image"]),
			max_images_per_request: Mutex::new(None),
			media_outcome: Mutex::new(MediaOutcome::RealImage),
			infer_outcomes: Mutex::new(VecDeque::new()),
			deny_resume: Mutex::new(false),
			deny_source_after_dispatch: Mutex::new(false),
			fail_save_event: Mutex::new(None),
			requests: Mutex::new(vec![]),
			writes: Mutex::new(vec![]),
			inputs: Mutex::new(vec![]),
			human_images: Mutex::new(BTreeMap::new()),
			journal: Mutex::new(vec![]),
			tools_map: Mutex::new(BTreeMap::new()),
			model_media_batch_sizes: Mutex::new(vec![]),
		}))
	}

	fn model_entry(&self) -> Entry {
		let now = self.0.task.lock().unwrap().created_at;
		let modalities = self.0.modalities.lock().unwrap().clone();
		let max_images = *self.0.max_images_per_request.lock().unwrap();
		let mut config = json!({
			"provider": "openrouter",
			"model_id": "fixture",
			"endpoint": "https://example.com",
			"context_window": 272_000,
			"provider_max_output_tokens": 128_000,
			"cost": {},
			"modalities": modalities,
			"media_routes": [{
				"tag": "image/png",
				"formats": ["image/png"],
				"source": "test",
				"verified_at": now - chrono::Duration::hours(1),
				"expires_at": now + chrono::Duration::hours(1)
			}]
		});
		if let Some(limit) = max_images {
			config["max_images_per_request"] = json!(limit);
		}
		serde_json::from_value(json!({
			"id": "model",
			"version": "1.0.0",
			"kind": "model",
			"name": {"en": "model"},
			"description": {"en": "Fixture"},
			"config": config
		}))
		.unwrap()
	}
}

struct NoVisibility;

#[async_trait]
impl ExecutionVisibility for NoVisibility {
	async fn suspend(&mut self) -> Result<()> {
		Ok(())
	}
	async fn resume(&mut self, _outside: &mut aidash_application::OutsideTx) -> Result<()> {
		Ok(())
	}
}

/// One step of the Run from its own task root.
async fn advance(backend: &HarnessBackend, run: &mut Run, token: Uuid) -> Result<()> {
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			Executor::new(backend)
				.advance(outside, run, token, &mut NoVisibility)
				.await
		},
	))
	.await
}

#[async_trait]
impl BindingResolver for HarnessBackend {
	async fn tools(&self, _outside: &mut aidash_application::OutsideTx, _: &Run) -> Result<Tools> {
		Ok(self.0.tools_map.lock().unwrap().clone())
	}
}

#[async_trait]
impl ExecutionCatalog for HarnessBackend {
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
impl ExecutionStore for HarnessBackend {
	async fn wait_events(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
		_: i64,
		_: &aidash_domain::WaitFilter,
	) -> Result<WaitEvents> {
		Ok(WaitEvents::default())
	}
	async fn unfinished_owned_tasks(&self, _: &Run) -> Result<u64> {
		Ok(0)
	}
	async fn save_run(
		&self,
		run: &Run,
		token: Uuid,
		event: aidash_domain::run_state::RunEventKind,
	) -> Result<()> {
		assert_eq!(token, self.0.token);
		if self
			.0
			.fail_save_event
			.lock()
			.unwrap()
			.take_if(|kind| *kind == event.as_str())
			.is_some()
		{
			return Err(Error::Unavailable("save failed".into()));
		}
		self.0
			.writes
			.lock()
			.unwrap()
			.push((event.as_str().to_owned(), run.clone()));
		Ok(())
	}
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
	async fn emit(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		thread: Option<Uuid>,
		kind: &str,
		data: Value,
	) -> Result<Event> {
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
	async fn run_inputs(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Uuid,
	) -> Result<Vec<RunInput>> {
		Ok(self.0.inputs.lock().unwrap().clone())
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
			status: "STARTED".into(),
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
	async fn complete_usage_record(&self, _: &Run, _: Uuid, usage: &UsageOutcome) -> Result<()> {
		self.0.usages.lock().unwrap().push(usage.clone());
		Ok(())
	}
	async fn run_message_has_media(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		messages: &[Uuid],
	) -> Result<bool> {
		Ok(messages
			.iter()
			.any(|id| self.0.human_images.lock().unwrap().contains_key(id)))
	}
	async fn context_journal(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		run: Uuid,
		from: u64,
		through: u64,
	) -> Result<Vec<aidash_domain::context::HistoryEntry>> {
		Ok(self
			.0
			.journal
			.lock()
			.unwrap()
			.iter()
			.filter(|(id, entry)| *id == run && (from..=through).contains(&entry.seq))
			.map(|(_, entry)| entry.clone())
			.collect())
	}
	async fn journal_context(&self, run: &Run, _: Uuid) -> Result<()> {
		let mut journal = self.0.journal.lock().unwrap();
		let head = journal
			.iter()
			.filter(|(id, _)| *id == run.id)
			.map(|(_, entry)| entry.seq)
			.max()
			.unwrap_or(0);
		let appended: Vec<_> = run.context.unjournaled(head).cloned().collect();
		journal.extend(appended.into_iter().map(|entry| (run.id, entry)));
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

#[async_trait]
impl ExecutionHome for HarnessBackend {
	fn local(&self) -> bool {
		true
	}
	fn has_local_authority(&self) -> bool {
		true
	}
	async fn task(&self, _outside: &mut aidash_application::OutsideTx) -> Result<Task> {
		Ok(self.0.task.lock().unwrap().clone())
	}
	async fn claim(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Task,
		_: &Entry,
	) -> Result<Task> {
		Ok(self.0.task.lock().unwrap().clone())
	}
	async fn transition(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		next: TaskStatus,
	) -> Result<Task> {
		let mut task = self.0.task.lock().unwrap();
		task.status = next;
		Ok(task.clone())
	}
	async fn read_record(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &str,
		id: &str,
	) -> Result<Value> {
		let id: Uuid = id.parse().unwrap();
		let inputs = self.0.inputs.lock().unwrap();
		let input = inputs
			.iter()
			.find(|input| input.message_id == Some(id))
			.expect("run input");
		Ok(json!(Message {
			causing_event: None,
			dedup_key: None,
			trace_id: None,
			id,
			thread_id: self.0.task.lock().unwrap().thread_id,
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
		_outside: &mut aidash_application::OutsideTx,
		_: &str,
		_: &str,
		_: usize,
		_: usize,
	) -> Result<Value> {
		unreachable!()
	}
	async fn observation(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: usize,
		_: usize,
	) -> Result<Value> {
		Ok(json!({}))
	}
	async fn step_observation(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: usize,
		_: usize,
	) -> Result<Value> {
		Ok(json!({}))
	}
	async fn observation_fitted(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: usize,
		_: usize,
		_: &ObservationFit<'_>,
	) -> Result<Option<(usize, Value)>> {
		unreachable!()
	}
	async fn child_summary(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Uuid,
	) -> Result<ChildTaskSummary> {
		Ok(ChildTaskSummary::default())
	}
	async fn complete(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &str,
		completion: &aidash_domain::deliverable::Completion,
		_: &[Uuid],
	) -> Result<aidash_domain::deliverable::Completion> {
		Ok(completion.clone())
	}
	async fn abandon_unassigned(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Uuid,
		_: &[Uuid],
	) -> Result<Vec<Uuid>> {
		Ok(vec![])
	}
	async fn report(
		&self,
		_outside: &mut aidash_application::OutsideTx,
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

#[async_trait]
impl InferenceReservation for HarnessBackend {
	async fn settle(
		self: Box<Self>,
		_: &mut aidash_application::OutsideTx,
		_: &ModelResponse,
	) -> Result<()> {
		Ok(())
	}
	async fn abort(self: Box<Self>, _outside: &mut aidash_application::OutsideTx) -> Result<()> {
		Ok(())
	}
}

#[async_trait]
impl ExecutionAuthority for HarnessBackend {
	async fn share_lease(&self) -> aidash_application::task_group::LentLease {
		aidash_application::task_group::LentLease::unheld()
	}
	fn is_remote(&self) -> bool {
		false
	}
	async fn action(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &str,
		_: &str,
		_: Uuid,
	) -> Result<()> {
		Ok(())
	}
	async fn inference(&self, _outside: &mut aidash_application::OutsideTx) -> Result<()> {
		Ok(())
	}
	async fn tool(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &ToolCall,
		_: &aidash_domain::tool::ToolContract,
	) -> Result<()> {
		Ok(())
	}
	async fn human_read(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Uuid,
	) -> Result<()> {
		Ok(())
	}
	async fn tool_call_approval(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
		_: aidash_application::ports::capabilities::approvals::ToolCallRequest,
	) -> Result<aidash_application::ports::capabilities::approvals::ToolCallApproval> {
		unreachable!()
	}
	async fn approval_mode(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
	) -> Result<Option<aidash_domain::approval_rules::ApprovalMode>> {
		Ok(None)
	}
	async fn answer_deadline(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
	) -> Result<Option<i64>> {
		Ok(None)
	}
	async fn approval_judgement(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
		_: Uuid,
	) -> Result<Option<aidash_application::ports::capabilities::approvals::JudgeRequest>> {
		Ok(None)
	}
	async fn settle_judgement(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
		_: Uuid,
		_: aidash_application::capabilities::approvals::Settlement,
	) -> Result<bool> {
		Ok(true)
	}
	async fn model_media(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		request: MediaRequest<'_>,
	) -> Result<Vec<ContentPart>> {
		self.0
			.model_media_batch_sizes
			.lock()
			.unwrap()
			.push(request.selections().len());
		let mut parts = Vec::new();
		for selection in request.selections() {
			let label = match selection {
				ModelMedia::PageImage(page) => {
					format!("Page {} of {}", page.page, page.origin.source_ref())
				}
				_ => "Selected media".into(),
			};
			parts.push(ContentPart::Text(label));
			if matches!(
				*self.0.media_outcome.lock().unwrap(),
				MediaOutcome::RealImage
			) {
				parts.push(ContentPart::Image {
					media_type: "image/png".into(),
					bytes: b"\x89PNG\r\n\x1a\nfixture".to_vec(),
				});
			}
		}
		Ok(parts)
	}
	async fn human_message_media(
		&self,
		_: &mut aidash_application::OutsideTx,
		messages: &[(i64, Uuid)],
		_: &ModelConfig,
	) -> Result<HumanMediaBatch> {
		let images = self.0.human_images.lock().unwrap();
		let mut parts = Vec::new();
		let mut references = Vec::new();
		for &(seq, id) in messages {
			if let Some(reference) = images.get(&id) {
				references.push((seq, reference.clone()));
				parts.push(ContentPart::Text(format!(
					"Run message {seq} attachment: {}",
					reference.name
				)));
				parts.push(ContentPart::Image {
					media_type: "image/png".into(),
					bytes: vec![seq as u8; 1024],
				});
			}
		}
		Ok(HumanMediaBatch {
			parts,
			withheld: Vec::new(),
			references,
			through_seq: messages.last().map(|(seq, _)| *seq),
			has_more: false,
		})
	}
	async fn admit_inference(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Uuid,
		_: &ModelRequest,
	) -> Result<Option<Box<dyn InferenceReservation>>> {
		Ok(Some(Box::new(self.clone())))
	}
	async fn release(&self) -> Result<()> {
		Ok(())
	}
	async fn recheck_inference(&self) -> Result<()> {
		Ok(())
	}
	async fn resume(&self, _outside: &mut aidash_application::OutsideTx) -> Result<()> {
		if *self.0.deny_resume.lock().unwrap() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		Ok(())
	}
}

#[async_trait]
impl ModelProvider for HarnessBackend {
	async fn infer(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		request: ModelRequest,
		_: &dyn InferenceProgressSink,
	) -> Result<ModelResponse> {
		self.0.requests.lock().unwrap().push(request);
		if let Some(outcome) = self.0.infer_outcomes.lock().unwrap().pop_front() {
			return outcome;
		}
		Ok(ModelResponse {
			text: "Completed".into(),
			input_tokens: 100,
			output_tokens: 10,
			usage_complete: true,
			reported: ReportedUsage {
				input_tokens: Some(100),
				output_tokens: Some(10),
				..Default::default()
			},
			..Default::default()
		})
	}
}

#[async_trait]
impl ExecutionEnvironment for HarnessBackend {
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
	fn home(&self, _: &Run) -> Box<dyn ExecutionHome> {
		Box::new(self.clone())
	}
	fn agent(&self, _: &Entry) -> Result<ExecutionAgent> {
		Ok(ExecutionAgent {
			reference_files: 0,
			model: EntityRef {
				id: "model".into(),
				version: "1.0.0".into(),
			},
			instructions: "Do the task".into(),
			knowledge_digest: None,
			tools: vec![],
			skills: vec![],
			conversation_memory: false,
			context_policy: self.0.retry_limit.lock().unwrap().map(|limit| {
				serde_json::from_value(
					json!({"version":"context-recovery/1","overflow_retries":limit}),
				)
				.unwrap()
			}),
			tool_parallelism: 1,
			harness_contract: aidash_domain::harness_contract::HarnessContract::from_omitted(),
			prompt_cache: Default::default(),
		})
	}
	fn provider(&self, _: ModelConfig) -> Result<Arc<dyn ModelProvider>> {
		Ok(Arc::new(self.clone()))
	}
	fn binding_resolver(&self) -> &dyn BindingResolver {
		self
	}
	fn context_source_plan(&self, _: &Run) -> Result<Vec<PlannedContextSource>> {
		Ok(vec![])
	}
	async fn context_source(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
		_: &ContextSourceHandle,
		_: Uuid,
		_: ContextSourceFrame<'_>,
	) -> SemanticContextRead {
		unreachable!()
	}
	async fn recheck_source_observation(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
		_: &Value,
	) -> Result<()> {
		if *self.0.deny_source_after_dispatch.lock().unwrap() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ReadRecheckFailed,
			));
		}
		Ok(())
	}
	async fn direct_skills(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
	) -> Result<Vec<aidash_domain::exposure::DirectSkill>> {
		Ok(vec![])
	}
	async fn direct_skill_body(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
		_: Uuid,
		_: &str,
	) -> Result<Option<String>> {
		Ok(None)
	}
	async fn source_revision(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &ContextSourceHandle,
		_: &Run,
	) -> Result<Option<i64>> {
		Ok(None)
	}
	async fn cache_scope(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
	) -> Result<aidash_domain::projection::CacheScope> {
		Ok(aidash_domain::projection::CacheScope {
			tenant: "tenant-a".into(),
			key_version: 1,
		})
	}
	async fn retrieval_scope(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
	) -> Result<RetrievalScope> {
		Ok(RetrievalScope {
			tenant: "tenant-a".into(),
			subject: "alice".into(),
			authorization_revision: Some(1),
			index_revision: Some(1),
			participant_revision: Some(1),
			corpus_digest: None,
		})
	}
	async fn source_retrieval_key(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
		_: &str,
		_: ContextSourceFrame<'_>,
	) -> Result<RetrievalKey> {
		unreachable!()
	}
	async fn run_message_limit(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
	) -> Result<usize> {
		Ok(16_000)
	}
	async fn deliver_run_messages(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
	) -> Result<()> {
		Ok(())
	}
	async fn reconcile_run_messages(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
	) -> Result<()> {
		Ok(())
	}
	async fn require_terminal_safe_delivery(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
	) -> Result<()> {
		Ok(())
	}
	async fn transition_terminal_run_messages(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
		_: TaskStatus,
	) -> Result<()> {
		Ok(())
	}
	async fn wait_for_inference_interruption(
		&self,
		_: Uuid,
		_: i64,
	) -> Result<InferenceInterruption> {
		std::future::pending().await
	}
	fn watch_inference_interruption(
		&self,
		_: Uuid,
		_: i64,
	) -> std::pin::Pin<
		Box<dyn std::future::Future<Output = Result<InferenceInterruption>> + Send + 'static>,
	> {
		Box::pin(std::future::pending())
	}
	async fn summary_dependencies_current(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Run,
		_: &aidash_domain::context::summary::SummaryDependencies,
	) -> Result<bool> {
		Ok(true)
	}
}

fn fixture_run(selected_media: Vec<ModelMedia>) -> (Run, HarnessBackend) {
	let now = chrono::Utc::now();
	let token = Uuid::new_v4();
	let run = Run {
		id: Uuid::new_v4(),
		task_id: Uuid::new_v4(),
		thread_id: Uuid::new_v4(),
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		home_node: "aidash://fixture".into(),
		agent_id: "agent".into(),
		agent_version: "1.0.0".into(),
		state_version: StateVersion::default(),
		state: RunState::Thinking(ThinkingState {
			selected_media,
			..Default::default()
		}),
		recovery: RecoveryState::default(),
		control: RunControl::Active,
		context: Context::default(),
		step: 1,
		revision: 0,
		observed_input_seq: 0,
		ledger_worker_ready: true,
		control_revision: 0,
		control_source: Default::default(),
		causes: Default::default(),
		lease_owner: Some(token),
		updated_at: now,
	};
	let backend = HarnessBackend::new(&run);
	(run, backend)
}

#[tokio::test]
async fn accepted_inference_persists_actual_page_image_and_deduplicates_replays() {
	let p1 = page("docs/book.pdf", 1, "src-v1", "img-1");
	let (mut run, backend) = fixture_run(vec![ModelMedia::PageImage(p1.clone())]);
	push_page_read(&mut run.context, &p1);
	let token = run.lease_owner.unwrap();

	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			Executor::new(&backend)
				.advance(outside, &mut run, token, &mut NoVisibility)
				.await
		},
	))
	.await
	.unwrap();

	assert_eq!(run.context.accepted_page_images, vec![p1.clone()]);
	let saved = backend.0.writes.lock().unwrap().last().unwrap().clone();
	assert_eq!(saved.0, "model.completed");
	assert_eq!(saved.1.context.accepted_page_images, vec![p1.clone()]);

	// A second turn replaying p1 and adding p2 keeps p1 once and adds p2.
	let p2 = page("docs/book.pdf", 2, "src-v1", "img-2");
	push_page_read(&mut run.context, &p2);
	run.state = RunState::Thinking(ThinkingState {
		selected_media: vec![ModelMedia::PageImage(p2.clone())],
		..Default::default()
	});
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			Executor::new(&backend)
				.advance(outside, &mut run, token, &mut NoVisibility)
				.await
		},
	))
	.await
	.unwrap();

	assert_eq!(run.context.accepted_page_images, vec![p1, p2]);
}

#[tokio::test]
async fn text_only_omissions_and_unsupported_models_do_not_record_page_images() {
	let p1 = page("docs/book.pdf", 1, "src-v1", "img-1");

	// Text-only omission returned instead of image bytes.
	let (mut run, backend) = fixture_run(vec![ModelMedia::PageImage(p1.clone())]);
	push_page_read(&mut run.context, &p1);
	*backend.0.media_outcome.lock().unwrap() = MediaOutcome::TextOnlyOmission;
	let token = run.lease_owner.unwrap();
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			Executor::new(&backend)
				.advance(outside, &mut run, token, &mut NoVisibility)
				.await
		},
	))
	.await
	.unwrap();
	assert!(run.context.accepted_page_images.is_empty());

	// Replay on a text-only model emits MediaOmission::Unsupported text, not an image.
	let (mut run, backend) = fixture_run(vec![]);
	push_page_read(&mut run.context, &p1);
	*backend.0.modalities.lock().unwrap() = vec!["text"];
	let token = run.lease_owner.unwrap();
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			Executor::new(&backend)
				.advance(outside, &mut run, token, &mut NoVisibility)
				.await
		},
	))
	.await
	.unwrap();
	assert!(run.context.accepted_page_images.is_empty());

	// Limit eviction during replay leaves out older pages (`MediaOmission::Limit`): only delivered pages count.
	let p2 = page("docs/book.pdf", 2, "src-v1", "img-2");
	let (mut run, backend) = fixture_run(vec![ModelMedia::PageImage(p2.clone())]);
	push_page_read(&mut run.context, &p1);
	push_page_read(&mut run.context, &p2);
	*backend.0.max_images_per_request.lock().unwrap() = Some(1);
	let token = run.lease_owner.unwrap();
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			Executor::new(&backend)
				.advance(outside, &mut run, token, &mut NoVisibility)
				.await
		},
	))
	.await
	.unwrap();
	assert_eq!(run.context.accepted_page_images, vec![p2]);

	// Run-message catch-up defers selected media without recording; next turn delivers and records.
	let (mut run, backend) = fixture_run(vec![ModelMedia::PageImage(p1.clone())]);
	push_page_read(&mut run.context, &p1);
	run.context.run_message_summary_seq = 0;
	let msg_id = Uuid::new_v4();
	backend.0.inputs.lock().unwrap().push(RunInput {
		seq: 1,
		sender: "human".into(),
		content: "x".repeat(20_000),
		idempotency_key: msg_id.to_string(),
		message_id: Some(msg_id),
		reference_only: true,
		is_data: false,
	});
	// Trigger catch-up via a prior summary sequence and a pending input.
	run.context.run_message_summary_seq = 1;
	backend.0.inputs.lock().unwrap()[0].seq = 2;
	let token = run.lease_owner.unwrap();
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			Executor::new(&backend)
				.advance(outside, &mut run, token, &mut NoVisibility)
				.await
		},
	))
	.await
	.unwrap();
	assert!(run.context.accepted_page_images.is_empty());
}

#[tokio::test]
async fn compaction_and_recovery_preserve_accepted_page_images() {
	let p1 = page("docs/book.pdf", 1, "src-v1", "img-1");
	let (mut run, backend) = fixture_run(vec![ModelMedia::PageImage(p1.clone())]);
	push_page_read(&mut run.context, &p1);
	let token = run.lease_owner.unwrap();
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			Executor::new(&backend)
				.advance(outside, &mut run, token, &mut NoVisibility)
				.await
		},
	))
	.await
	.unwrap();
	assert_eq!(run.context.accepted_page_images, vec![p1.clone()]);

	// Offload tool results and round-trip through RawRun-like JSON recovery.
	aidash_application::context::offload::batch(&mut run.context, 256, 500, 0, 0, 2, |ctx| {
		serde_json::to_vec(&ctx.history).unwrap().len()
	});
	let restored: Run = serde_json::from_value(serde_json::to_value(&run).unwrap()).unwrap();
	assert_eq!(restored.context.accepted_page_images, vec![p1]);
}

#[tokio::test]
async fn failed_inferences_authority_revocations_and_failed_saves_never_record_provenance() {
	let p1 = page("docs/book.pdf", 1, "src-v1", "img-1");

	// 1. Provider rejection before retry: failed attempt must not record; retry succeeds and records.
	let (mut run, backend) = fixture_run(vec![ModelMedia::PageImage(p1.clone())]);
	push_page_read(&mut run.context, &p1);
	let token = run.lease_owner.unwrap();
	backend
		.0
		.infer_outcomes
		.lock()
		.unwrap()
		.push_back(Err(Error::ProviderRejected {
			status: 503,
			reason: "temporary outage".into(),
		}));
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| Executor::new(&backend)
				.advance(outside, &mut run, token, &mut NoVisibility)
				.await
		))
		.await
		.is_err()
	);
	assert!(run.context.accepted_page_images.is_empty());

	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			Executor::new(&backend)
				.advance(outside, &mut run, token, &mut NoVisibility)
				.await
		},
	))
	.await
	.unwrap();
	assert_eq!(run.context.accepted_page_images, vec![p1.clone()]);

	// 2. Post-inference authority revocation (guard.resume fails).
	let (mut run, backend) = fixture_run(vec![ModelMedia::PageImage(p1.clone())]);
	push_page_read(&mut run.context, &p1);
	*backend.0.deny_resume.lock().unwrap() = true;
	let token = run.lease_owner.unwrap();
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| Executor::new(&backend)
				.advance(outside, &mut run, token, &mut NoVisibility)
				.await
		))
		.await
		.is_err()
	);
	assert!(run.context.accepted_page_images.is_empty());

	// 3. Post-inference source recheck failure.
	let (mut run, backend) = fixture_run(vec![ModelMedia::PageImage(p1.clone())]);
	push_page_read(&mut run.context, &p1);
	*backend.0.deny_source_after_dispatch.lock().unwrap() = true;
	let token = run.lease_owner.unwrap();
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| Executor::new(&backend)
				.advance(outside, &mut run, token, &mut NoVisibility)
				.await
		))
		.await
		.is_err()
	);
	assert!(run.context.accepted_page_images.is_empty());

	// 4. Uncommitted model.completed Run save rolls back accepted_page_images.
	let (mut run, backend) = fixture_run(vec![ModelMedia::PageImage(p1.clone())]);
	push_page_read(&mut run.context, &p1);
	*backend.0.fail_save_event.lock().unwrap() = Some("model.completed");
	let token = run.lease_owner.unwrap();
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| Executor::new(&backend)
				.advance(outside, &mut run, token, &mut NoVisibility)
				.await
		))
		.await
		.is_err()
	);
	assert!(run.context.accepted_page_images.is_empty());
	assert!(
		!backend
			.0
			.writes
			.lock()
			.unwrap()
			.iter()
			.any(|(event, _)| event == "model.completed")
	);
}

fn twenty_pages() -> (Run, HarnessBackend) {
	let pages: Vec<_> = (1..=20)
		.map(|n| page("book.pdf", n, "src", &format!("image-{n}")))
		.collect();
	let (mut run, backend) =
		fixture_run(pages.iter().cloned().map(ModelMedia::PageImage).collect());
	run.context.push(ContextEvent::Assistant {
		provider_activity: vec![],
		epoch: 1,
		text: "a".repeat(130000),
		calls: (1..=20).map(|n| format!("read-{n}")).collect(),
		reasoning: None,
	});
	for p in pages {
		run.context.push(ContextEvent::Tool {
			call: ToolCall {
				id: format!("read-{}", p.page),
				name: "file_read".into(),
				arguments: json!({"path":p.origin.source_ref().to_string(),"page":p.page,"representation":"page_image"}),
			},
			result: json!({"status":"completed","metadata":"x".repeat(1300)}),
			media: Some(Box::new(MediaReference {
				name: format!("Page {}", p.page),
				selection: ModelMedia::PageImage(p),
				audio: false,
				unavailable: false,
				format: None,
			})),
		});
	}
	(run, backend)
}

#[tokio::test]
async fn twenty_page_images_reach_provider_before_any_size_decision() {
	let (mut run, backend) = twenty_pages();
	let token = run.lease_owner.unwrap();
	advance(&backend, &mut run, token).await.unwrap();
	let requests = backend.0.requests.lock().unwrap();
	assert_eq!(requests.len(), 1);
	assert_eq!(media_history::accepted_page_images(&requests[0]).len(), 20);
	assert_eq!(run.context.accepted_page_images.len(), 20);
}

#[rstest::rstest]
#[case::overflow_accept_prefix(false, 1)]
#[case::payload_accept_prefix(true, 1)]
#[case::overflow_reject_singleton(false, 2)]
#[case::payload_reject_singleton(true, 2)]
#[tokio::test]
async fn rejected_media_shrinks_across_worker_restarts_and_stays_omitted(
	#[case] payload: bool,
	#[case] failures: usize,
) {
	let (mut run, backend) = twenty_pages();
	let token = run.lease_owner.unwrap();
	for _ in 0..failures {
		backend
			.0
			.infer_outcomes
			.lock()
			.unwrap()
			.push_back(Err(if payload {
				Error::ProviderInputTooLarge {
					status: 413,
					reason: "body too large".into(),
				}
			} else {
				Error::ContextOverflow
			}));
	}
	for _ in 0..10 {
		advance(&backend, &mut run, token).await.unwrap();
		if !matches!(run.state, RunState::Thinking(_)) {
			break;
		}
		run.context = serde_json::from_value(serde_json::to_value(&run.context).unwrap()).unwrap();
	}
	assert!(run.context.recovery.is_initial());
	let expected = &[20, 1, 0][..=failures];
	let kept = expected[failures];
	{
		let requests = backend.0.requests.lock().unwrap();
		assert_eq!(requests.len(), expected.len());
		for (req, &count) in requests.iter().zip(expected) {
			assert!(req.response_format.is_none());
			assert_eq!(
				media_history::accepted_page_images(req)
					.iter()
					.map(|p| p.page)
					.collect::<Vec<_>>(),
				(1..=count as u32).collect::<Vec<_>>()
			);
		}
		let wire = requests.last().unwrap().input_body().to_string();
		if kept == 0 {
			assert!(wire.contains("Do not retry this item unchanged"));
		}
	}
	assert_eq!(run.context.accepted_page_images.len(), kept);
	assert_eq!(run.context.media_replay.omitted.len(), 20 - kept);
	run.state = RunState::Thinking(ThinkingState::default());
	advance(&backend, &mut run, token).await.unwrap();
	let requests = backend.0.requests.lock().unwrap();
	assert_eq!(
		media_history::accepted_page_images(requests.last().unwrap()).len(),
		kept
	);
	assert_eq!(run.context.accepted_page_images.len(), kept);
}

#[rstest::rstest]
#[case::silent(None)]
#[case::above_registered_window(Some(310000))]
#[tokio::test]
async fn context_uses_only_the_optional_provider_count(#[case] input: Option<u64>) {
	let (mut run, backend) = twenty_pages();
	let token = run.lease_owner.unwrap();
	backend
		.0
		.infer_outcomes
		.lock()
		.unwrap()
		.push_back(Ok(ModelResponse {
			text: "Done".into(),
			reported: ReportedUsage {
				input_tokens: input,
				..Default::default()
			},
			..Default::default()
		}));
	advance(&backend, &mut run, token).await.unwrap();
	assert_eq!(run.context.usage.unwrap().input_tokens, input);
	assert_eq!(run.context.input_anchor.map(|a| a.tokens), input);
	assert_eq!(run.context.accepted_page_images.len(), 20);
}

#[tokio::test]
async fn only_a_rejected_mandatory_request_can_pause_after_a_singleton_is_omitted() {
	let p = page("book.pdf", 1, "src", "image");
	let (mut run, backend) = fixture_run(vec![ModelMedia::PageImage(p.clone())]);
	push_page_read(&mut run.context, &p);
	let token = run.lease_owner.unwrap();
	for _ in 0..2 {
		backend
			.0
			.infer_outcomes
			.lock()
			.unwrap()
			.push_back(Err(Error::ProviderInputTooLarge {
				status: 413,
				reason: "payload too large".into(),
			}));
	}
	for _ in 0..2 {
		advance(&backend, &mut run, token).await.unwrap();
		run.context = serde_json::from_value(serde_json::to_value(&run.context).unwrap()).unwrap();
	}
	for _ in 0..2 {
		let answer = advance(&backend, &mut run, token).await;
		assert!(
			matches!(
				answer,
				Err(Error::Context(
					context::recovery::Failure::ContextUnreducible
				))
			),
			"{answer:?}"
		);
	}
	let requests = backend.0.requests.lock().unwrap();
	assert_eq!(requests.len(), 2);
	assert_eq!(media_history::accepted_page_images(&requests[0]), [p]);
	assert!(media_history::accepted_page_images(&requests[1]).is_empty());
	assert!(
		requests[1]
			.input_body()
			.to_string()
			.contains("Do not retry this item unchanged")
	);
	assert!(run.context.accepted_page_images.is_empty());
}

fn add_message(backend: &HarnessBackend, seq: i64) -> Uuid {
	let id = Uuid::new_v4();
	backend.0.inputs.lock().unwrap().push(RunInput {
		seq,
		sender: "human".into(),
		content: format!("See message {seq}"),
		idempotency_key: id.to_string(),
		message_id: Some(id),
		reference_only: false,
		is_data: false,
	});
	id
}

#[tokio::test]
async fn human_attachments_are_deferred_as_whole_messages_after_a_payload_rejection() {
	let (mut run, backend) = fixture_run(vec![]);
	for seq in 1..=2 {
		let id = add_message(&backend, seq);
		backend.0.human_images.lock().unwrap().insert(
			id,
			MediaReference {
				selection: ModelMedia::ThreadAttachment(
					aidash_domain::media::ThreadAttachmentSelection {
						attachment_id: Uuid::new_v4(),
						message_id: id,
						expected_digest: "fixture".into(),
						wav: false,
					},
				),
				name: format!("human-{seq}.png"),
				audio: false,
				unavailable: false,
				format: None,
			},
		);
	}
	backend
		.0
		.infer_outcomes
		.lock()
		.unwrap()
		.push_back(Err(Error::ProviderInputTooLarge {
			status: 413,
			reason: "payload too large".into(),
		}));
	let token = run.lease_owner.unwrap();
	for _ in 0..2 {
		advance(&backend, &mut run, token).await.unwrap();
	}
	assert_eq!(run.context.media_inferred_seq, 1);
	assert_eq!(run.observed_input_seq, 1);
	assert!(run.context.media_replay.omitted.is_empty());
	assert!(run.state.tool().unwrap().deferred_human_media);
	for _ in 0..5 {
		advance(&backend, &mut run, token).await.unwrap();
		if run.context.media_inferred_seq == 2 {
			break;
		}
	}
	assert_eq!(run.context.media_inferred_seq, 2);
	assert_eq!(run.observed_input_seq, 2);
	let requests = backend.0.requests.lock().unwrap();
	let images = |req: &ModelRequest| {
		req.content_parts
			.iter()
			.filter_map(|p| match p {
				ContentPart::Image { bytes, .. } if bytes.len() == 1024 => Some(bytes[0]),
				_ => None,
			})
			.collect::<Vec<_>>()
	};
	assert_eq!(images(&requests[0]), [1, 2]);
	assert_eq!(images(&requests[1]), [1]);
	assert!(images(&requests[2]).contains(&2));
	assert!(run.context.media_replay.omitted.is_empty());
}

/// ADR 0245: the recorded boundary is the last Run Message the rejected
/// request carried, here a text-only message after the attachment, so the
/// retry halves the human batch and the text arrives once afterward.
#[tokio::test]
async fn a_rejected_attachment_and_trailing_text_retry_the_attachment_alone() {
	let (mut run, backend) = fixture_run(vec![]);
	let id = add_message(&backend, 1);
	backend.0.human_images.lock().unwrap().insert(
		id,
		MediaReference {
			selection: ModelMedia::ThreadAttachment(
				aidash_domain::media::ThreadAttachmentSelection {
					attachment_id: Uuid::new_v4(),
					message_id: id,
					expected_digest: "fixture".into(),
					wav: false,
				},
			),
			name: "human-1.png".into(),
			audio: false,
			unavailable: false,
			format: None,
		},
	);
	add_message(&backend, 2);
	backend
		.0
		.infer_outcomes
		.lock()
		.unwrap()
		.push_back(Err(Error::ContextOverflow));
	let token = run.lease_owner.unwrap();
	for _ in 0..2 {
		advance(&backend, &mut run, token).await.unwrap();
	}
	assert_eq!(run.context.media_inferred_seq, 1);
	assert_eq!(run.observed_input_seq, 1);
	assert!(run.state.tool().unwrap().deferred_human_media);
	for _ in 0..5 {
		advance(&backend, &mut run, token).await.unwrap();
		if run.observed_input_seq == 2 {
			break;
		}
	}
	assert_eq!(run.observed_input_seq, 2);
	let requests = backend.0.requests.lock().unwrap();
	let text = |req: &ModelRequest| {
		serde_json::to_string(&req.context)
			.unwrap()
			.matches("See message 2")
			.count()
	};
	let images = |req: &ModelRequest| {
		req.content_parts
			.iter()
			.filter(|p| matches!(p, ContentPart::Image { bytes, .. } if bytes.len() == 1024))
			.count()
	};
	assert_eq!((images(&requests[0]), text(&requests[0])), (1, 1));
	assert_eq!((images(&requests[1]), text(&requests[1])), (1, 0));
	assert_eq!(text(&requests[2]), 1);
	assert!(run.context.media_replay.omitted.is_empty());
}

#[tokio::test]
async fn payload_413_retries_single_first_message_when_half_prefix_is_larger() {
	use std::sync::atomic::{AtomicUsize, Ordering};

	struct SpyTool(Arc<AtomicUsize>);
	#[async_trait]
	impl ExecutionTool for SpyTool {
		fn agent_result(
			&self,
			receipt: Value,
			replay_safe: bool,
		) -> aidash_domain::agent_result::AgentResult {
			crate::agent::test_receipts::read(receipt, replay_safe)
		}
		fn specification(&self) -> aidash_domain::provider::ToolSpec {
			aidash_domain::provider::ToolSpec {
				name: "spy_tool".into(),
				description: "spy".into(),
				parameters: json!({"type": "object"}),
			}
		}
		fn contract(&self) -> aidash_domain::tool::ToolContract {
			use aidash_domain::tool::{
				Concurrency, Continuation, DisclosureBoundary, ToolAuthorization, ToolBehavior,
				ToolContract, ToolEffect, ToolIdentity, ToolReach,
			};
			ToolContract {
				provider_owned: false,
				identity: ToolIdentity::Builtin("builtin:spy_tool".into()),
				authorization: ToolAuthorization {
					flag: None,
					core: None,
					requirements: vec![],
				},
				behavior: ToolBehavior {
					connection_request: false,
					effect: ToolEffect::ReadOnly,
					fitting: None,
					continuation: Continuation::Ordinary,
					catch_up: false,
					media_pending: false,
					yields_model_media: false,
					tool_call_approval: false,
					read_only_operation: false,
					concurrency: Concurrency::Sequential,
					exposure_update: false,
					authority_change: false,
				},
				disclosure: DisclosureBoundary::Local,
				reach: ToolReach::ReceiverMaterial,
			}
		}
		fn replay_safe(&self) -> bool {
			true
		}
		async fn invoke(
			&self,
			_: &mut aidash_application::OutsideTx,
			_: &Run,
			_: Value,
			_: &str,
		) -> Result<Value> {
			self.0.fetch_add(1, Ordering::SeqCst);
			Ok(json!({"status": "completed"}))
		}
	}

	let (mut run, backend) = fixture_run(vec![]);
	let tool_invocations = Arc::new(AtomicUsize::new(0));
	backend.0.tools_map.lock().unwrap().insert(
		"spy_tool".into(),
		Arc::new(SpyTool(tool_invocations.clone())),
	);

	// 8 human messages: image on seq 1, substantial text on seq 2..=4, tiny text on seq 5..=8.
	// Dropping only seq 5..=8 (half-prefix n=4) saves fewer bytes than the media-intake
	// instruction added on retry, whereas first-only (n=1) is strictly smaller on the wire.
	for seq in 1..=8_i64 {
		let id = Uuid::new_v4();
		let content = match seq {
			1 => "m1".to_owned(),
			2..=4 => format!("m{seq}:{}", "x".repeat(220)),
			_ => format!("m{seq}"),
		};
		backend.0.inputs.lock().unwrap().push(RunInput {
			seq,
			sender: "human".into(),
			content,
			idempotency_key: id.to_string(),
			message_id: Some(id),
			reference_only: false,
			is_data: false,
		});
		if seq == 1 {
			backend.0.human_images.lock().unwrap().insert(
				id,
				MediaReference {
					selection: ModelMedia::ThreadAttachment(
						aidash_domain::media::ThreadAttachmentSelection {
							attachment_id: Uuid::new_v4(),
							message_id: id,
							expected_digest: "fixture".into(),
							wav: false,
						},
					),
					name: "human-1.png".into(),
					audio: false,
					unavailable: false,
					format: None,
				},
			);
		}
	}

	backend
		.0
		.infer_outcomes
		.lock()
		.unwrap()
		.push_back(Err(Error::ProviderInputTooLarge {
			status: 413,
			reason: "payload too large".into(),
		}));
	backend
		.0
		.infer_outcomes
		.lock()
		.unwrap()
		.push_back(Ok(ModelResponse {
			text: "Observed image from message 1".into(),
			tool_calls: vec![ToolCall {
				id: "interim-call".into(),
				name: "spy_tool".into(),
				arguments: json!({}),
			}],
			input_tokens: 100,
			output_tokens: 10,
			usage_complete: true,
			reported: ReportedUsage {
				input_tokens: Some(100),
				output_tokens: Some(10),
				..Default::default()
			},
			..Default::default()
		}));
	let token = run.lease_owner.unwrap();

	// Step 1: 8-message batch is rejected with HTTP 413; nothing advances and no tools run.
	advance(&backend, &mut run, token).await.unwrap();
	assert_eq!(run.observed_input_seq, 0);
	assert_eq!(run.context.media_inferred_seq, 0);
	assert_eq!(tool_invocations.load(Ordering::SeqCst), 0);

	// Step 2: retry plans the single first human message (seq 1 + image) and succeeds,
	// advancing only seq 1 without executing any tool effects even if the interim response
	// returned a tool call.
	advance(&backend, &mut run, token).await.unwrap();
	assert_eq!(run.observed_input_seq, 1);
	assert_eq!(run.context.media_inferred_seq, 1);
	assert!(run.state.tool().unwrap().deferred_human_media);
	assert_eq!(tool_invocations.load(Ordering::SeqCst), 0);

	// Subsequent turns handle MediaDeferred (still no tool execution) and deliver
	// the deferred suffix (seq 2..=8) once and in order.
	for _ in 0..8 {
		advance(&backend, &mut run, token).await.unwrap();
		if run.observed_input_seq == 8 {
			break;
		}
	}
	assert_eq!(run.observed_input_seq, 8);
	assert_eq!(run.context.media_inferred_seq, 8);
	assert!(run.context.media_replay.omitted.is_empty());
	assert_eq!(tool_invocations.load(Ordering::SeqCst), 0);

	let requests = backend.0.requests.lock().unwrap();
	let evidence_batches = |req: &ModelRequest| -> Vec<Vec<i64>> {
		let aidash_domain::provider::ModelContext::Native(native) = &req.context else {
			panic!("expected Native context");
		};
		native
			.history
			.iter()
			.filter_map(|msg| match msg {
				aidash_domain::projection::native::NativeMessage::Data { envelope, .. }
					if envelope.source == aidash_domain::projection::native::Source::Evidence =>
				{
					envelope.content["run_messages"].as_array().map(|arr| {
						arr.iter()
							.filter_map(|m| m["seq"].as_i64())
							.collect::<Vec<_>>()
					})
				}
				_ => None,
			})
			.collect()
	};
	let images = |req: &ModelRequest| -> Vec<u8> {
		req.content_parts
			.iter()
			.filter_map(|p| match p {
				ContentPart::Image { bytes, .. } if bytes.len() == 1024 => Some(bytes[0]),
				_ => None,
			})
			.collect()
	};
	let wire_len =
		|req: &ModelRequest| -> usize { serde_json::to_vec(&req.input_body()).unwrap().len() };

	assert_eq!(requests.len(), 3);
	assert_eq!(
		evidence_batches(&requests[0]),
		vec![vec![1, 2, 3, 4, 5, 6, 7, 8]]
	);
	assert_eq!(images(&requests[0]), [1]);
	assert_eq!(evidence_batches(&requests[1]), vec![vec![1]]);
	assert_eq!(images(&requests[1]), [1]);

	// Build the actual rendered half-prefix (n=4) request from the real retry request
	// (including its real media-intake StepState harness envelope) and seq 1..=4 from
	// requests[0], proving on both projection_bytes() and provider wire bytes that:
	//   first-only retry (n=1) < rejected 8-message request (n=8) < half-prefix (n=4).
	let first_four_entries = {
		let aidash_domain::provider::ModelContext::Native(native0) = &requests[0].context else {
			panic!("expected Native context");
		};
		native0
			.history
			.iter()
			.find_map(|msg| match msg {
				aidash_domain::projection::native::NativeMessage::Data { envelope, .. }
					if envelope.source == aidash_domain::projection::native::Source::Evidence =>
				{
					envelope.content["run_messages"]
						.as_array()
						.map(|arr| arr[..4].to_vec())
				}
				_ => None,
			})
			.expect("initial run_messages evidence")
	};
	let mut half_prefix_req = requests[1].clone();
	let aidash_domain::provider::ModelContext::Native(native_half) = &mut half_prefix_req.context
	else {
		panic!("expected Native context");
	};
	for msg in &mut native_half.history {
		if let aidash_domain::projection::native::NativeMessage::Data { envelope, .. } = msg
			&& envelope.source == aidash_domain::projection::native::Source::Evidence
			&& envelope.content.get("run_messages").is_some()
		{
			envelope.content["run_messages"] = Value::Array(first_four_entries.clone());
		}
	}

	let full_proj = requests[0].projection_bytes();
	let retry_proj = requests[1].projection_bytes();
	let half_proj = half_prefix_req.projection_bytes();
	assert!(
		half_proj > full_proj,
		"expected half-prefix projection ({half_proj} B) > rejected 8-message projection ({full_proj} B)"
	);
	assert!(
		retry_proj < full_proj,
		"expected first-only retry projection ({retry_proj} B) < rejected 8-message projection ({full_proj} B)"
	);

	let full_wire = wire_len(&requests[0]);
	let retry_wire = wire_len(&requests[1]);
	let half_wire = wire_len(&half_prefix_req);
	assert!(
		half_wire > full_wire,
		"expected half-prefix wire ({half_wire} B) > rejected 8-message wire ({full_wire} B)"
	);
	assert!(
		retry_wire < full_wire,
		"expected first-only retry wire ({retry_wire} B) < rejected 8-message wire ({full_wire} B)"
	);

	// Suffix messages 2..=8 arrive once and in strict order after seq 1 is accepted.
	assert_eq!(
		evidence_batches(&requests[2]),
		vec![vec![1], vec![2, 3, 4, 5, 6, 7, 8]]
	);
	assert!(images(&requests[2]).is_empty());
}

#[tokio::test]
async fn context_overflow_still_halves_eight_message_batch_to_four() {
	let (mut run, backend) = fixture_run(vec![]);
	for seq in 1..=8_i64 {
		let id = Uuid::new_v4();
		backend.0.inputs.lock().unwrap().push(RunInput {
			seq,
			sender: "human".into(),
			content: format!("See message {seq}: {}", "y".repeat(160)),
			idempotency_key: id.to_string(),
			message_id: Some(id),
			reference_only: false,
			is_data: false,
		});
		if seq == 1 {
			backend.0.human_images.lock().unwrap().insert(
				id,
				MediaReference {
					selection: ModelMedia::ThreadAttachment(
						aidash_domain::media::ThreadAttachmentSelection {
							attachment_id: Uuid::new_v4(),
							message_id: id,
							expected_digest: "fixture".into(),
							wav: false,
						},
					),
					name: "human-1.png".into(),
					audio: false,
					unavailable: false,
					format: None,
				},
			);
		}
	}
	backend
		.0
		.infer_outcomes
		.lock()
		.unwrap()
		.push_back(Err(Error::ContextOverflow));
	let token = run.lease_owner.unwrap();
	for _ in 0..2 {
		advance(&backend, &mut run, token).await.unwrap();
	}
	assert_eq!(run.observed_input_seq, 4);
	assert_eq!(run.context.media_inferred_seq, 4);

	for _ in 0..8 {
		advance(&backend, &mut run, token).await.unwrap();
		if run.observed_input_seq == 8 {
			break;
		}
	}
	assert_eq!(run.observed_input_seq, 8);
	assert_eq!(run.context.media_inferred_seq, 8);

	let requests = backend.0.requests.lock().unwrap();
	let evidence_batches = |req: &ModelRequest| -> Vec<Vec<i64>> {
		let aidash_domain::provider::ModelContext::Native(native) = &req.context else {
			panic!("expected Native context");
		};
		native
			.history
			.iter()
			.filter_map(|msg| match msg {
				aidash_domain::projection::native::NativeMessage::Data { envelope, .. }
					if envelope.source == aidash_domain::projection::native::Source::Evidence =>
				{
					envelope.content["run_messages"].as_array().map(|arr| {
						arr.iter()
							.filter_map(|m| m["seq"].as_i64())
							.collect::<Vec<_>>()
					})
				}
				_ => None,
			})
			.collect()
	};
	assert_eq!(requests.len(), 3);
	assert_eq!(
		evidence_batches(&requests[0]),
		vec![vec![1, 2, 3, 4, 5, 6, 7, 8]]
	);
	assert_eq!(evidence_batches(&requests[1]), vec![vec![1, 2, 3, 4]]);
	assert_eq!(
		evidence_batches(&requests[2]),
		vec![vec![1, 2, 3, 4], vec![5, 6, 7, 8]]
	);
}

#[tokio::test]
async fn new_input_resets_recovery_and_keeps_the_full_pending_selection() {
	let (mut run, backend) = twenty_pages();
	let token = run.lease_owner.unwrap();
	backend
		.0
		.infer_outcomes
		.lock()
		.unwrap()
		.push_back(Err(Error::ContextOverflow));
	advance(&backend, &mut run, token).await.unwrap();
	assert_eq!(run.context.recovery.rejected.len(), 1);
	add_message(&backend, 1);
	advance(&backend, &mut run, token).await.unwrap();
	assert_eq!(run.context.accepted_page_images.len(), 20);
	assert_eq!(run.observed_input_seq, 1);
	assert!(run.context.recovery.is_initial());
}

#[tokio::test]
async fn prior_media_is_reduced_before_the_current_selection() {
	let older = page("old.pdf", 1, "old", "old-1");
	let first = page("book.pdf", 1, "src", "image-1");
	let second = page("book.pdf", 2, "src", "image-2");
	let (mut run, backend) = fixture_run(vec![ModelMedia::PageImage(older.clone())]);
	let token = run.lease_owner.unwrap();
	push_page_read(&mut run.context, &older);
	advance(&backend, &mut run, token).await.unwrap();
	push_page_read(&mut run.context, &first);
	push_page_read(&mut run.context, &second);
	run.state = RunState::Thinking(ThinkingState {
		selected_media: vec![
			ModelMedia::PageImage(first.clone()),
			ModelMedia::PageImage(second.clone()),
		],
		..Default::default()
	});
	backend
		.0
		.infer_outcomes
		.lock()
		.unwrap()
		.push_back(Err(Error::ProviderInputTooLarge {
			status: 413,
			reason: "payload too large".into(),
		}));
	for _ in 0..2 {
		advance(&backend, &mut run, token).await.unwrap();
	}
	let requests = backend.0.requests.lock().unwrap();
	assert_eq!(media_history::accepted_page_images(&requests[1]).len(), 3);
	assert_eq!(media_history::accepted_page_images(&requests[2]), [first]);
	assert!(run.context.accepted_page_images.contains(&older));
	assert_eq!(run.context.accepted_page_images.len(), 2);
}

#[rstest::rstest]
#[case::legacy_zero(0, &[20])]
#[case::only_singleton(1, &[20, 1])]
#[case::all_stages(4, &[20, 10, 5, 1, 0])]
#[tokio::test]
async fn pinned_retry_budget_survives_restart_and_never_adds_an_extra_attempt(
	#[case] limit: u8,
	#[case] counts: &[usize],
) {
	let (mut run, backend) = twenty_pages();
	*backend.0.retry_limit.lock().unwrap() = Some(limit);
	let token = run.lease_owner.unwrap();
	for &count in counts {
		backend
			.0
			.infer_outcomes
			.lock()
			.unwrap()
			.push_back(Err(Error::ContextOverflow));
		advance(&backend, &mut run, token).await.unwrap();
		run.context = serde_json::from_value(serde_json::to_value(&run.context).unwrap()).unwrap();
		let requests = backend.0.requests.lock().unwrap();
		assert_eq!(
			media_history::accepted_page_images(requests.last().unwrap()).len(),
			count
		);
	}
	let failure = if counts.last() == Some(&0) {
		context::recovery::Failure::ContextUnreducible
	} else {
		context::recovery::Failure::ContextRetryExhausted
	};
	for _ in 0..2 {
		let error = advance(&backend, &mut run, token).await.unwrap_err();
		assert!(
			matches!(error, Error::Context(reason) if reason == failure),
			"{error:?}"
		);
		assert_eq!(backend.0.requests.lock().unwrap().len(), counts.len());
	}
	assert_eq!(run.context.recovery.retry_limit, limit);
	assert_eq!(run.context.recovery.rejected.len(), counts.len());
	assert!(run.context.accepted_page_images.is_empty());
}

#[tokio::test]
async fn broker_body_refusal_delivers_only_the_accepted_prefix_without_summary() {
	let (mut run, backend) = twenty_pages();
	let token = run.lease_owner.unwrap();
	backend
		.0
		.infer_outcomes
		.lock()
		.unwrap()
		.push_back(Err(Error::BrokerRequestBodyTooLarge));
	advance(&backend, &mut run, token).await.unwrap();
	assert!(run.context.accepted_page_images.is_empty());
	assert_eq!(
		run.context.recovery.rejected[0].rejection_class(),
		"broker_request_body_too_large"
	);
	assert_eq!(
		backend.0.usages.lock().unwrap()[0],
		UsageOutcome::Rejected {
			class: "broker_request_body_too_large".into()
		}
	);
	advance(&backend, &mut run, token).await.unwrap();
	assert_eq!(backend.0.requests.lock().unwrap().len(), 2);
	assert_eq!(run.context.accepted_page_images.len(), 1);
	assert_eq!(run.context.accepted_page_images[0].page, 1);
	assert_eq!(run.context.media_replay.omitted.len(), 19);
	assert!(run.context.recovery.is_initial());
}

#[tokio::test]
async fn incomplete_generation_bills_the_attempt_without_adopting_media_or_calls() {
	let (mut run, backend) = twenty_pages();
	let token = run.lease_owner.unwrap();
	let reason = context::recovery::Failure::ModelContextWindowExceeded;
	let usage = ReportedUsage {
		input_tokens: Some(272001),
		output_tokens: Some(10),
		..Default::default()
	};
	backend
		.0
		.infer_outcomes
		.lock()
		.unwrap()
		.push_back(Err(Error::TerminalResponse(
			reason,
			Box::new(ModelResponse {
				reported: usage.clone(),
				text: "partial".into(),
				..Default::default()
			}),
		)));
	let result = advance(&backend, &mut run, token).await;
	assert!(
		matches!(result,Err(Error::Context(r)) if r==reason),
		"{result:?}"
	);
	assert_eq!(
		backend.0.usages.lock().unwrap().as_slice(),
		[UsageOutcome::Completed(usage)]
	);
	assert_eq!(backend.0.requests.lock().unwrap().len(), 1);
	assert!(run.context.accepted_page_images.is_empty());
	assert!(run.context.input_anchor.is_none());
	assert!(run.context.recovery.is_initial());
	assert!(!matches!(run.state, RunState::ToolCall(_)));
}

#[tokio::test]
async fn singleton_guard_survives_acceptance_and_another_anchor_but_permits_changed_renditions() {
	let first = page("book.pdf", 1, "version", "original");
	let mut smaller = first.clone();
	smaller.page_image = "smaller".into();
	let (mut run, backend) = fixture_run(vec![ModelMedia::PageImage(first.clone())]);
	let token = run.lease_owner.unwrap();
	push_page_read(&mut run.context, &first);
	backend
		.0
		.infer_outcomes
		.lock()
		.unwrap()
		.push_back(Err(Error::ContextOverflow));
	for _ in 0..2 {
		advance(&backend, &mut run, token).await.unwrap();
	}
	assert!(run.context.recovery.is_initial());
	assert!(run.context.accepted_page_images.is_empty());
	assert!(!run.context.rejected_media.is_empty());
	for (image, allowed) in [(first, false), (smaller, true)] {
		run.context = serde_json::from_value(serde_json::to_value(&run.context).unwrap()).unwrap();
		push_page_read(&mut run.context, &image);
		run.state = RunState::Thinking(ThinkingState {
			selected_media: vec![ModelMedia::PageImage(image.clone())],
			..Default::default()
		});
		advance(&backend, &mut run, token).await.unwrap();
		let requests = backend.0.requests.lock().unwrap();
		let request = requests.last().unwrap();
		assert_eq!(
			media_history::accepted_page_images(request).contains(&image),
			allowed
		);
		assert_eq!(run.context.accepted_page_images.contains(&image), allowed);
		if !allowed {
			assert!(
				request
					.input_body()
					.to_string()
					.contains("could not fit in the rejected request")
			);
			assert!(run.state.tool().unwrap().inferred_selected_media.is_empty());
		}
	}
}

struct FakePageReadTool;

#[async_trait]
impl ExecutionTool for FakePageReadTool {
	fn agent_result(
		&self,
		receipt: Value,
		replay_safe: bool,
	) -> aidash_domain::agent_result::AgentResult {
		crate::agent::test_receipts::read(receipt, replay_safe)
	}
	fn specification(&self) -> aidash_domain::provider::ToolSpec {
		aidash_domain::provider::ToolSpec {
			name: "file_read".into(),
			description: "Read page image".into(),
			parameters: json!({
				"type": "object",
				"properties": {
					"file_id": {"type": "string"},
					"page": {"type": "integer"},
					"representation": {"type": "string"}
				},
				"required": ["file_id", "page", "representation"]
			}),
		}
	}

	fn contract(&self) -> aidash_domain::tool::ToolContract {
		use aidash_domain::tool::{
			Concurrency, Continuation, DisclosureBoundary, ToolAuthorization, ToolBehavior,
			ToolContract, ToolEffect, ToolIdentity, ToolReach,
		};
		ToolContract {
			provider_owned: false,
			identity: ToolIdentity::Builtin("builtin:file_read".into()),
			authorization: ToolAuthorization {
				flag: None,
				core: None,
				requirements: vec![],
			},
			behavior: ToolBehavior {
				connection_request: false,
				effect: ToolEffect::ReadOnly,
				fitting: None,
				continuation: Continuation::Ordinary,
				catch_up: false,
				media_pending: true,
				yields_model_media: true,
				tool_call_approval: false,
				read_only_operation: false,
				concurrency: Concurrency::Sequential,
				exposure_update: false,
				authority_change: false,
			},
			disclosure: DisclosureBoundary::Local,
			reach: ToolReach::ReceiverMaterial,
		}
	}

	fn replay_safe(&self) -> bool {
		true
	}

	async fn invoke(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: &Run,
		input: Value,
		_: &str,
	) -> Result<Value> {
		let p = input["page"].as_u64().unwrap_or(1) as u32;
		Ok(json!({
			"status": "completed",
			"metadata": {"file_id": input["file_id"], "path": "book.pdf"},
			"selection": page("book.pdf", p, "src-v1", &format!("img-{p}")),
		}))
	}
}

#[tokio::test]
async fn twenty_sequential_media_selections_resolve_o_n_not_o_n_squared() {
	let (mut run, backend) = fixture_run(vec![]);
	backend
		.0
		.tools_map
		.lock()
		.unwrap()
		.insert("file_read".into(), Arc::new(FakePageReadTool));
	let file_id = Uuid::new_v4();
	let calls: Vec<ToolCall> = (1..=20)
		.map(|p| ToolCall {
			id: format!("read-{p}"),
			name: "file_read".into(),
			arguments: json!({
				"file_id": file_id,
				"page": p,
				"representation": "page_image"
			}),
		})
		.collect();
	run.state = RunState::ToolCall(Box::new(ToolCallState {
		waiting_since: None,
		wait_result: None,
		connection: None,
		response: ModelResponse {
			tool_calls: calls,
			..Default::default()
		},
		response_epoch: 1,
		cursor: 0,
		included_input_seq: 0,
		request_window: 272_000,
		request_tokens: 1_000,
		finalizing: false,
		abandoning: vec![],
		media_inferred_seq_before_response: 0,
		observed_input_seq_before_response: 0,
		inferred_selected_media: vec![],
		deferred_selected_media: vec![],
		selected_media: vec![],
		deferred_human_media: false,
		media_inferred_through_seq: None,
		media_intake_through_seq: 0,
		required_run_message_reads: vec![],
		references_read_at_inference: false,
		run_message_catchup: false,
		run_message_summary_end_seq: 0,
		run_message_summary_limit: 0,
		deferred_reads: ThinkingState::default(),
		thread_read_plan: None,
		skill_read_plan: None,
		workspace_observation_plan: None,
		home_approval: None,
		approval: None,
		batch_end: None,
		mcp: None,
	}));
	let token = run.lease_owner.unwrap();
	let mut steps = 0usize;
	while matches!(run.state, RunState::ToolCall(_)) {
		steps += 1;
		assert!(steps <= 25, "tool execution did not converge");
		advance(&backend, &mut run, token).await.unwrap();
	}
	let batch_sizes = backend.0.model_media_batch_sizes.lock().unwrap().clone();
	// Tool-time selection MUST resolve only the newly selected item on each
	// tool call: 20 calls of size 1 (total 20), never 1+2+...+20 (210).
	assert_eq!(batch_sizes, vec![1; 20]);
	assert_eq!(batch_sizes.iter().sum::<usize>(), 20);
	match &run.state {
		RunState::Thinking(state) => assert_eq!(state.selected_media.len(), 20),
		other => panic!("expected Thinking after 20 tool calls, got {other:?}"),
	}
}
