//! Isolated first-reading enforcement for Work Queue `independent_reading` (ADR 0211).

use super::*;
use aidash_domain::{
	media::{IndependentReadingReceipt, MediaSourceRef, ModelMedia},
	provider::{ToolCall, ToolSpec},
	tool::{ToolContract, ToolIdentity},
};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub(super) const ISOLATION_TURN_INSTRUCTION: &str = "Independent first reading is active: inspect only the assigned page image(s) with file_read(representation=\"page_image\") and submit your reading privately with work_return including independent_reading: {source, page}. Other tools, inherited memory, other participants' messages, and normal completion are unavailable until all required readers have committed every page.";
const MAX_COMPLETION_NUDGES: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IsolatedTool {
	FileRead,
	WorkReturn,
}

/// Identify whether `contract` is `file_read` or `work_return` (never a provider or tenant tool).
pub(super) fn identify_tool(run: &Run, contract: &ToolContract) -> Option<IsolatedTool> {
	if contract.provider_owned || contract.behavior.tenant_tool_call() {
		return None;
	}
	match &contract.identity {
		ToolIdentity::Builtin(name) => match name.strip_prefix("builtin:") {
			Some("file_read") => Some(IsolatedTool::FileRead),
			Some("work_return") => Some(IsolatedTool::WorkReturn),
			_ => None,
		},
		ToolIdentity::Descriptor(identity) => {
			if let Some(snapshot) = run.context.binding_snapshot.as_deref() {
				let binding = snapshot
					.bindings
					.iter()
					.find(|b| b.excluded_reason.is_none() && b.identity == *identity)?;
				if binding.narrow.provider_tool.is_some()
					|| binding.definition.config["provider"]
						.as_str()
						.and_then(aidash_domain::tool::provider_tools::declaration)
						.is_some()
				{
					return None;
				}
				let op = binding.definition.config["operation"].as_str();
				let provider = binding.definition.config["provider"].as_str();
				if op == Some("file_read") && provider == Some("core.files@1") {
					return Some(IsolatedTool::FileRead);
				}
				if identity.id == "aidash.work_return" || op == Some("work_return") {
					return Some(IsolatedTool::WorkReturn);
				}
				None
			} else {
				match identity.id.as_str() {
					"aidash.file_read" => Some(IsolatedTool::FileRead),
					"aidash.work_return" => Some(IsolatedTool::WorkReturn),
					_ => None,
				}
			}
		}
		ToolIdentity::Registry(_) | ToolIdentity::AgentPlugin(_) => None,
	}
}

pub(super) fn is_work_return(run: &Run, tool: &dyn ExecutionTool) -> bool {
	identify_tool(run, &tool.contract()) == Some(IsolatedTool::WorkReturn)
}

/// Narrow `tool`'s specification to what the model is offered while
/// `independent_pages` is non-empty, or `None` when `tool` is not offered.
pub(super) fn offered_specification(run: &Run, tool: &dyn ExecutionTool) -> Option<ToolSpec> {
	let pages = &run.context.independent_pages;
	match identify_tool(run, &tool.contract())? {
		IsolatedTool::FileRead => Some(narrow_file_read_spec(tool.specification(), pages)),
		IsolatedTool::WorkReturn => Some(narrow_work_return_spec(tool.specification(), pages)),
	}
}

/// Filter and narrow tool specifications offered to the model while `independent_pages` is non-empty.
pub(super) fn offered_specifications(run: &Run, tools: &Tools) -> Vec<ToolSpec> {
	tools
		.values()
		.filter_map(|tool| offered_specification(run, tool.as_ref()))
		.collect()
}

fn unique_sources_and_pages(pages: &[(MediaSourceRef, u32)]) -> (Vec<MediaSourceRef>, Vec<u32>) {
	let mut sources = BTreeSet::new();
	let mut page_nums = BTreeSet::new();
	for (source, page) in pages {
		sources.insert(source.clone());
		page_nums.insert(*page);
	}
	(
		sources.into_iter().collect(),
		page_nums.into_iter().collect(),
	)
}

fn narrow_file_read_spec(mut spec: ToolSpec, pages: &[(MediaSourceRef, u32)]) -> ToolSpec {
	let (sources, page_nums) = unique_sources_and_pages(pages);
	let drives: Vec<_> = sources
		.iter()
		.filter_map(|s| match s {
			MediaSourceRef::Drive { node, path } => Some(json!({"node":node,"path":path})),
			_ => None,
		})
		.collect();
	spec.parameters = json!({"type":"object","additionalProperties":false,"required":["representation","drive","page"],"properties":{
	"representation":{"type":"string","enum":["page_image"]},"page":{"type":"integer","enum":page_nums},
	"drive":{"type":"object","properties":{"node":{"type":"string"},"path":{"type":"string"}},"required":["node","path"],"additionalProperties":false,"enum":drives}
	}});
	spec.description.push_str(
		"\nIsolated independent reading mode: only representation=\"page_image\" for the assigned source and page is permitted.",
	);
	spec
}

fn narrow_work_return_spec(mut spec: ToolSpec, pages: &[(MediaSourceRef, u32)]) -> ToolSpec {
	let (sources, page_nums) = unique_sources_and_pages(pages);
	if !spec.parameters.is_object() {
		spec.parameters = json!({"type": "object"});
	}
	if let Some(params) = spec.parameters.as_object_mut() {
		let props = params
			.entry("properties")
			.or_insert_with(|| json!({}))
			.as_object_mut();
		if let Some(props) = props {
			for forbidden in ["question", "request_id", "continue_work", "result", "files"] {
				props.remove(forbidden);
			}
			props
				.entry("content")
				.or_insert_with(|| json!({"type": "string", "minLength": 1}));
			props.insert(
				"independent_reading".into(),
				json!({
					"type": "object",
					"required": ["source", "page"],
					"properties": {
						"source": {"type": "object", "enum": sources},
						"page": {"type": "integer", "minimum": 1, "enum": page_nums}
					},
					"additionalProperties": false,
					"description": "Privately commit the first reading in content before comparison."
				}),
			);
		}
		params.remove("not");
		params.insert("required".into(), json!(["content", "independent_reading"]));
		params
			.entry("additionalProperties")
			.or_insert_with(|| json!(false));
	}
	spec.description.push_str(
		"\nIsolated independent reading mode: include independent_reading: {source, page} matching your assigned page.",
	);
	spec
}

/// Fail-closed execution enforcement for any tool call while `independent_pages` is non-empty.
pub(super) fn validate_tool_call(
	run: &Run,
	call: &ToolCall,
	tool: &dyn ExecutionTool,
) -> std::result::Result<(), String> {
	if !run.context.unresolved_independent_pages.is_empty() {
		return Err("A legacy independent page needs an authorized source before reading.".into());
	}
	if !run.context.is_independent_reading() {
		return Ok(());
	}
	let pages = &run.context.independent_pages;
	let Some(kind) = identify_tool(run, &tool.contract()) else {
		return Err(format!(
			"tool {} is unavailable during isolated independent reading",
			call.name
		));
	};
	match kind {
		IsolatedTool::FileRead => validate_file_read(pages, &call.arguments),
		IsolatedTool::WorkReturn => validate_work_return(pages, &call.arguments),
	}
}

fn is_absent_or_null(args: &serde_json::Map<String, Value>, key: &str) -> bool {
	args.get(key).is_none_or(Value::is_null)
}

fn validate_file_read(
	pages: &[(MediaSourceRef, u32)],
	arguments: &Value,
) -> std::result::Result<(), String> {
	let Some(args) = arguments.as_object() else {
		return Err(
			"file_read arguments must be an object during isolated independent reading".into(),
		);
	};
	if args.get("representation").and_then(Value::as_str) != Some("page_image") {
		return Err(
			"file_read requires representation=\"page_image\" during isolated independent reading"
				.into(),
		);
	}
	let Some(page) = args
		.get("page")
		.and_then(Value::as_u64)
		.and_then(|p| u32::try_from(p).ok())
		.filter(|&p| p >= 1)
	else {
		return Err(
			"file_read requires a positive one-based page during isolated independent reading"
				.into(),
		);
	};
	for forbidden in [
		"file_id",
		"attachment_id",
		"scope",
		"task",
		"offset",
		"max_bytes",
	] {
		if !is_absent_or_null(args, forbidden) {
			return Err(format!(
				"file_read parameter {forbidden} is forbidden during isolated independent reading"
			));
		}
	}
	if !args
		.get("snapshot_prefix")
		.is_none_or(|v| v.is_null() || v.as_bool() == Some(false))
	{
		return Err(
			"file_read parameter snapshot_prefix is forbidden during isolated independent reading"
				.into(),
		);
	}
	if args
		.get("visual")
		.is_some_and(|v| !v.is_null() && v.get("list_sheets") == Some(&json!(true)))
	{
		return Err(
			"file_read visual.list_sheets is forbidden during isolated independent reading".into(),
		);
	}

	let drive = &arguments["drive"];
	let matches_target = arguments["path"].is_null()
		&& drive.as_object().is_some_and(|fields| fields.len() == 2)
		&& match (drive["node"].as_str(), drive["path"].as_str()) {
			(Some(node), Some(path)) => MediaSourceRef::drive(node, path)
				.is_ok_and(|source| pages.contains(&(source, page))),
			_ => false,
		};
	if !matches_target {
		return Err(
			"file_read target does not match an assigned independent reading (source, page) during isolated independent reading"
				.into(),
		);
	}
	Ok(())
}

fn validate_work_return(
	pages: &[(MediaSourceRef, u32)],
	arguments: &Value,
) -> std::result::Result<(), String> {
	let Some(args) = arguments.as_object() else {
		return Err(
			"work_return arguments must be an object during isolated independent reading".into(),
		);
	};
	if args
		.get("content")
		.and_then(Value::as_str)
		.is_none_or(|text| text.trim().is_empty())
	{
		return Err(
			"work_return requires non-empty content during isolated independent reading".into(),
		);
	}
	for forbidden in ["question", "request_id", "result", "files"] {
		if !is_absent_or_null(args, forbidden) {
			return Err(format!(
				"work_return parameter {forbidden} is forbidden during isolated independent reading"
			));
		}
	}
	if !args
		.get("continue_work")
		.is_none_or(|v| v.is_null() || v.as_bool() == Some(false))
	{
		return Err(
			"work_return continue_work is forbidden during isolated independent reading".into(),
		);
	}
	let Some(reading) = args.get("independent_reading").and_then(Value::as_object) else {
		return Err(
			"work_return requires independent_reading: {source, page} during isolated independent reading"
				.into(),
		);
	};
	if reading.len() != 2 {
		return Err(
			"work_return independent_reading must contain only source and page during isolated independent reading"
				.into(),
		);
	}
	let source: MediaSourceRef =
		serde_json::from_value(arguments["independent_reading"]["source"].clone())
			.map_err(|e| format!("invalid independent reading source: {e}"))?;
	let Some(page) = reading
		.get("page")
		.and_then(Value::as_u64)
		.and_then(|p| u32::try_from(p).ok())
		.filter(|&p| p >= 1)
	else {
		return Err(
			"work_return independent_reading.page must be a positive integer during isolated independent reading"
				.into(),
		);
	};
	if !pages.iter().any(|(src, p)| src == &source && *p == page) {
		return Err(
			"work_return independent_reading does not match an assigned (source, page) during isolated independent reading"
				.into(),
		);
	}
	Ok(())
}

/// Fail-closed check for media selected by a tool execution during isolated reading.
pub(super) fn permits_selected_media(pages: &[(MediaSourceRef, u32)], media: &ModelMedia) -> bool {
	match media {
		ModelMedia::PageImage(page) => pages
			.iter()
			.any(|(source, num)| source == &page.origin.source_ref() && *num == page.page),
		_ => false,
	}
}

/// Drop `RunInput` records originating from other participants, subnodes, or thread continuations.
pub(super) fn permits_run_input(input: &aidash_domain::run_input::RunInput) -> bool {
	use aidash_domain::run_input::{
		CONFIRMED_PLAN_INPUT_PREFIX, NODE_QUESTION_PREFIX, SUBNODE_RESULT_PREFIX,
		TEAM_FILE_EXCHANGE_SUFFIX, TEAM_NOTICE_PREFIX, THREAD_CONTINUATION_PREFIX,
	};
	let key = input.idempotency_key.as_str();
	!(key.starts_with(SUBNODE_RESULT_PREFIX)
		|| key.starts_with(NODE_QUESTION_PREFIX)
		|| key.starts_with(CONFIRMED_PLAN_INPUT_PREFIX)
		|| key.starts_with(THREAD_CONTINUATION_PREFIX)
		|| (key.starts_with(TEAM_NOTICE_PREFIX) && key.ends_with(TEAM_FILE_EXCHANGE_SUFFIX)))
}

/// Only a trusted reading receipt can release isolation or park the reader:
/// the reader's own `work_return` while it still holds assigned pages.
pub(super) fn trusted_receipt(
	run: &Run,
	tool: &dyn ExecutionTool,
	output: &Value,
	resumed_operation: bool,
) -> Option<IndependentReadingReceipt> {
	if resumed_operation || run.context.independent_pages.is_empty() || !is_work_return(run, tool) {
		return None;
	}
	serde_json::from_value(output.clone()).ok()
}

impl Executor<'_> {
	/// Hold normal completion while `independent_pages` is non-empty and redirect the model to `work_return`.
	pub(super) async fn hold_completion(
		&self,
		run: &mut Run,
		token: Uuid,
		store: &dyn ExecutionStore,
		answer_text: &str,
	) -> Result<()> {
		let repeated_nudges = run
			.context
			.events()
			.rev()
			.take_while(|event| !matches!(event, ContextEvent::Tool { .. }))
			.filter(|event| {
				matches!(
					event,
					ContextEvent::GoalFeedback {
						notice: GoalNotice::IndependentReadingHeld
					}
				)
			})
			.count();
		if repeated_nudges >= MAX_COMPLETION_NUDGES {
			return Err(Error::Invalid(
				"independent reading requires work_return with independent_reading before completion"
					.into(),
			));
		}
		record_model_turn(run, answer_text, &[])?;
		run.context.push(ContextEvent::GoalFeedback {
			notice: GoalNotice::IndependentReadingHeld,
		});
		run.step += 1;
		run.state = RunState::Thinking(ThinkingState::default());
		store
			.save_run(
				run,
				token,
				aidash_domain::run_state::RunEventKind::IndependentReadingRequired,
			)
			.await
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_application::ports::{
		InferenceProgressSink, ModelProvider, bindings::BindingResolver,
	};
	use aidash_domain::{
		context::{
			source::{MAX_SOURCE_BYTES, QueryMaterial},
			sources::{RetrievalKey, RetrievalScope},
		},
		media::PageImageSelection,
		provider::{ContentPart, ModelRequest, ModelResponse, usage::*},
		registry::{EntityRef, Entry},
		run_input::{
			CONFIRMED_PLAN_INPUT_PREFIX, RunInput, SUBNODE_RESULT_PREFIX,
			TEAM_FILE_EXCHANGE_SUFFIX, TEAM_NOTICE_PREFIX,
		},
		tool::builtin_contract,
	};
	use async_trait::async_trait;
	use std::collections::{BTreeMap, VecDeque};
	use std::sync::{
		Arc, Mutex,
		atomic::{AtomicBool, Ordering},
	};

	struct ScriptedTool {
		spec: ToolSpec,
		contract: ToolContract,
		calls: Mutex<Vec<Value>>,
		outputs: Mutex<VecDeque<Value>>,
		page_selection: Option<PageImageSelection>,
	}

	impl ScriptedTool {
		fn builtin(name: &str, parameters: Value) -> Arc<Self> {
			let contract = builtin_contract(name).expect("declared builtin tool");
			Arc::new(Self {
				spec: ToolSpec {
					name: name.into(),
					description: format!("Tool {name}"),
					parameters,
				},
				contract,
				calls: Mutex::new(vec![]),
				outputs: Mutex::new(VecDeque::new()),
				page_selection: None,
			})
		}

		fn push_output(&self, value: Value) {
			self.outputs.lock().unwrap().push_back(value);
		}
	}

	#[async_trait]
	impl ExecutionTool for ScriptedTool {
		fn agent_result(
			&self,
			receipt: Value,
			replay_safe: bool,
		) -> aidash_domain::agent_result::AgentResult {
			crate::agent::test_receipts::read(receipt, replay_safe)
		}
		fn specification(&self) -> ToolSpec {
			self.spec.clone()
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
			_: &Run,
			input: Value,
			_: &str,
		) -> Result<Value> {
			self.calls.lock().unwrap().push(input);
			if let Some(output) = self.outputs.lock().unwrap().pop_front() {
				return Ok(output);
			}
			if let Some(selection) = &self.page_selection {
				return Ok(json!({
					"status": "completed",
					"selection": selection,
				}));
			}
			Ok(json!({"status": "ok"}))
		}
	}

	#[derive(Clone)]
	struct TestBackend(Arc<TestState>);

	#[derive(Clone, Debug, Eq, PartialEq)]
	struct CapturedProbe {
		isolated_reading: bool,
		strict: bool,
		fixed_instruction_bytes: usize,
		previous_isolated: Option<bool>,
	}

	struct TestState {
		token: Uuid,
		task: Mutex<Task>,
		tools: Mutex<Tools>,
		start_memory_called: AtomicBool,
		semantic_source_called: AtomicBool,
		complete_called: AtomicBool,
		infer_outcomes: Mutex<VecDeque<Result<ModelResponse>>>,
		requests: Mutex<Vec<ModelRequest>>,
		cache_probes: Mutex<Vec<CapturedProbe>>,
		last_diagnostic: Mutex<Option<(Uuid, aidash_domain::provider::cache::Diagnostic)>>,
		writes: Mutex<Vec<(String, Run)>>,
		inputs: Mutex<Vec<RunInput>>,
	}

	impl TestBackend {
		fn new(run: &Run, tools: Tools) -> Self {
			let now = run.updated_at;
			Self(Arc::new(TestState {
				token: run.lease_owner.unwrap(),
				task: Mutex::new(Task {
					id: run.task_id,
					thread_id: run.thread_id,
					title: "OCR item".into(),
					description: "Read assigned page".into(),
					status: TaskStatus::Open,
					goal: Some("Verify reading".into()),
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
				tools: Mutex::new(tools),
				start_memory_called: AtomicBool::new(false),
				semantic_source_called: AtomicBool::new(false),
				complete_called: AtomicBool::new(false),
				infer_outcomes: Mutex::new(VecDeque::new()),
				requests: Mutex::new(vec![]),
				cache_probes: Mutex::new(vec![]),
				last_diagnostic: Mutex::new(None),
				writes: Mutex::new(vec![]),
				inputs: Mutex::new(vec![]),
			}))
		}

		fn model_entry(&self) -> Entry {
			let now = chrono::Utc::now();
			serde_json::from_value(json!({
				"id": "model",
				"version": "1.0.0",
				"kind": "model",
				"name": {"en": "model"},
				"description": {"en": "Fixture"},
				"config": {
					"provider": "openrouter",
					"model_id": "fixture",
					"endpoint": "https://example.com",
					"context_window": 128_000,
					"provider_max_output_tokens": 4096,
					"cost": {},
					"modalities": ["text", "image"],
					"media_routes": [{
						"tag": "image/png",
						"formats": ["image/png"],
						"source": "test",
						"verified_at": now - chrono::Duration::hours(1),
						"expires_at": now + chrono::Duration::hours(1)
					}]
				}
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
		async fn resume(&mut self) -> Result<()> {
			Ok(())
		}
	}

	#[async_trait]
	impl BindingResolver for TestBackend {
		async fn tools(&self, _: &Run) -> Result<Tools> {
			Ok(self.0.tools.lock().unwrap().clone())
		}
	}

	#[async_trait]
	impl ExecutionCatalog for TestBackend {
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
	impl ExecutionStore for TestBackend {
		async fn wait_events(
			&self,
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
		async fn emit(&self, thread: Option<Uuid>, kind: &str, data: Value) -> Result<Event> {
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
		async fn run_inputs(&self, _: Uuid) -> Result<Vec<RunInput>> {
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
		async fn reconciliation_request(
			&self,
			_: &mut Run,
			_: Uuid,
			_: &str,
			_: &str,
		) -> Result<()> {
			Ok(())
		}
		async fn record_usage_dispatch(&self, _: &Run, _: Uuid, _: &UsageDispatch) -> Result<()> {
			Ok(())
		}
		async fn complete_usage_record(&self, _: &Run, _: Uuid, _: &UsageOutcome) -> Result<()> {
			Ok(())
		}
		async fn previous_cache_request(
			&self,
			_: &Run,
			_: Uuid,
			_: UsagePurpose,
			_: Option<aidash_domain::model_call::Purpose>,
		) -> Result<aidash_domain::provider::cache::Previous> {
			use aidash_domain::provider::cache::{Baseline, Previous};
			Ok(match self.0.last_diagnostic.lock().unwrap().clone() {
				None => Previous::First,
				Some((attempt, diagnostic)) => Previous::Known(Box::new(Baseline {
					attempt,
					elapsed_ms: 10,
					snapshot: diagnostic.snapshot,
					input: Some(100),
					output: Some(10),
				})),
			})
		}
		async fn record_cache_diagnostic(
			&self,
			_: &Run,
			attempt: Uuid,
			diagnostic: &aidash_domain::provider::cache::Diagnostic,
		) -> Result<()> {
			*self.0.last_diagnostic.lock().unwrap() = Some((attempt, diagnostic.clone()));
			Ok(())
		}
		async fn run_message_has_media(&self, _: &[Uuid]) -> Result<bool> {
			Ok(false)
		}
		async fn context_journal(
			&self,
			_: Uuid,
			_: u64,
			_: u64,
		) -> Result<Vec<aidash_domain::context::HistoryEntry>> {
			Ok(vec![])
		}
		async fn journal_context(&self, _: &Run, _: Uuid) -> Result<()> {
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
	impl ExecutionHome for TestBackend {
		fn local(&self) -> bool {
			true
		}
		fn has_local_authority(&self) -> bool {
			true
		}
		async fn task(&self) -> Result<Task> {
			Ok(self.0.task.lock().unwrap().clone())
		}
		async fn claim(&self, _: &Task, _: &Entry) -> Result<Task> {
			Ok(self.0.task.lock().unwrap().clone())
		}
		async fn transition(&self, next: TaskStatus) -> Result<Task> {
			let mut task = self.0.task.lock().unwrap();
			task.status = next;
			Ok(task.clone())
		}
		async fn read_record(&self, _: &str, id: &str) -> Result<Value> {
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
		async fn read_record_chunk(&self, _: &str, _: &str, _: usize, _: usize) -> Result<Value> {
			unreachable!()
		}
		async fn observation(&self, _: usize, _: usize) -> Result<Value> {
			Ok(json!({}))
		}
		async fn step_observation(&self, _: usize, _: usize) -> Result<Value> {
			Ok(json!({}))
		}
		async fn observation_fitted(
			&self,
			_: usize,
			_: usize,
			_: &ObservationFit<'_>,
		) -> Result<Option<(usize, Value)>> {
			unreachable!()
		}
		async fn child_summary(&self, _: Uuid) -> Result<ChildTaskSummary> {
			Ok(ChildTaskSummary::default())
		}
		async fn complete(
			&self,
			_: &str,
			completion: &aidash_domain::deliverable::Completion,
			_: &[Uuid],
		) -> Result<aidash_domain::deliverable::Completion> {
			self.0.complete_called.store(true, Ordering::SeqCst);
			Ok(completion.clone())
		}
		async fn abandon_unassigned(&self, _: Uuid, _: &[Uuid]) -> Result<Vec<Uuid>> {
			Ok(vec![])
		}
		async fn report(&self, _: &str, _: &str, _: Value) -> Result<()> {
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
	impl InferenceReservation for TestBackend {
		async fn settle(
			self: Box<Self>,
			_: &mut aidash_application::OutsideTx,
			_: &ModelResponse,
		) -> Result<()> {
			Ok(())
		}
		async fn abort(self: Box<Self>) -> Result<()> {
			Ok(())
		}
	}

	#[async_trait]
	impl ExecutionAuthority for TestBackend {
		async fn share_lease(&self) -> aidash_application::task_group::LentLease {
			aidash_application::task_group::LentLease::unheld()
		}
		fn is_remote(&self) -> bool {
			false
		}
		async fn action(&self, _: &str, _: &str, _: Uuid) -> Result<()> {
			Ok(())
		}
		async fn inference(&self) -> Result<()> {
			Ok(())
		}
		async fn tool(&self, _: &ToolCall, _: &ToolContract) -> Result<()> {
			Ok(())
		}
		async fn human_read(&self, _: Uuid) -> Result<()> {
			Ok(())
		}
		async fn tool_call_approval(
			&self,
			_: &Run,
			_: aidash_application::ports::capabilities::approvals::ToolCallRequest,
		) -> Result<aidash_application::ports::capabilities::approvals::ToolCallApproval> {
			unreachable!()
		}
		async fn approval_mode(
			&self,
			_: &Run,
		) -> Result<Option<aidash_domain::approval_rules::ApprovalMode>> {
			Ok(None)
		}
		async fn answer_deadline(&self, _: &Run) -> Result<Option<i64>> {
			Ok(None)
		}
		async fn approval_judgement(
			&self,
			_: &Run,
			_: Uuid,
		) -> Result<Option<aidash_application::ports::capabilities::approvals::JudgeRequest>> {
			Ok(None)
		}
		async fn settle_judgement(
			&self,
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
			let mut parts = Vec::new();
			for selection in request.selections() {
				let label = match selection {
					ModelMedia::PageImage(page) => {
						format!("Page {} of {}", page.page, page.origin.source_ref())
					}
					_ => "Selected media".into(),
				};
				parts.push(ContentPart::Text(label));
				parts.push(ContentPart::Image {
					media_type: "image/png".into(),
					bytes: b"\x89PNG\r\n\x1a\nfixture".to_vec(),
				});
			}
			Ok(parts)
		}
		async fn human_message_media(
			&self,
			_: &mut aidash_application::OutsideTx,
			_: &[(i64, Uuid)],
			_: &ModelConfig,
		) -> Result<HumanMediaBatch> {
			Ok(HumanMediaBatch {
				references: vec![],
				parts: vec![],
				withheld: vec![],
				through_seq: None,
				has_more: false,
			})
		}
		async fn admit_inference(
			&self,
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
		async fn resume(&self) -> Result<()> {
			Ok(())
		}
	}

	#[async_trait]
	impl ModelProvider for TestBackend {
		async fn infer(
			&self,
			_outside: &mut aidash_application::OutsideTx,
			request: ModelRequest,
			progress: &dyn InferenceProgressSink,
		) -> Result<ModelResponse> {
			if let Some(probe) = progress.cache_probe() {
				use aidash_domain::provider::cache::{Diagnostic, Evidence, Previous, Snapshot};
				let previous_isolated = match &probe.previous {
					Previous::Known(baseline) => Some(baseline.snapshot.isolated_reading),
					Previous::First | Previous::Gap => None,
				};
				self.0.cache_probes.lock().unwrap().push(CapturedProbe {
					isolated_reading: probe.isolated_reading,
					strict: probe.strict,
					fixed_instruction_bytes: probe.fixed_instruction_bytes,
					previous_isolated,
				});
				probe.offer(Diagnostic {
					snapshot: Snapshot {
						key_version: probe.scope.key_version,
						isolated_reading: probe.isolated_reading,
						compactions: probe.compactions,
						generation: probe.generation,
						fallback: probe.fallback,
						..Default::default()
					},
					evidence: Evidence::default(),
				});
			}
			self.0.requests.lock().unwrap().push(request);
			if let Some(outcome) = self.0.infer_outcomes.lock().unwrap().pop_front() {
				return outcome;
			}
			Ok(ModelResponse {
				text: "Draft reading".into(),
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
	impl ExecutionEnvironment for TestBackend {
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
				reference_files: 3,
				model: EntityRef {
					id: "model".into(),
					version: "1.0.0".into(),
				},
				instructions: "Do the task".into(),
				knowledge_digest: None,
				tools: vec![],
				skills: vec![],
				conversation_memory: true,
				context_policy: None,
				tool_parallelism: 2,
				harness_contract: aidash_domain::harness_contract::HarnessContract::from_omitted(),
				prompt_cache: Default::default(),
				prompt_cache_ttl: Default::default(),
			})
		}
		fn provider(&self, _: ModelConfig) -> Result<Arc<dyn ModelProvider>> {
			Ok(Arc::new(self.clone()))
		}
		fn binding_resolver(&self) -> &dyn BindingResolver {
			self
		}
		fn context_source_plan(&self, _: &Run) -> Result<Vec<PlannedContextSource>> {
			Ok(vec![
				PlannedContextSource {
					handle: ContextSourceHandle::new("thread".into()),
					phase: ContextSourcePhase::SnapshotData,
					target: ContextSourceTarget::Pinned("thread".into()),
					cache: ContextSourceCache::None,
					contribution_slot: "thread".into(),
					sources: vec![],
					refresh_each_step: false,
				},
				PlannedContextSource {
					handle: ContextSourceHandle::new("semantic_memory".into()),
					phase: ContextSourcePhase::BudgetedData,
					target: ContextSourceTarget::Pinned("semantic_memory".into()),
					cache: ContextSourceCache::Retrieval,
					contribution_slot: "semantic_memory".into(),
					sources: vec![],
					refresh_each_step: false,
				},
			])
		}
		async fn run_start_memory(
			&self,
			_outside: &mut aidash_application::OutsideTx,
			_: &Run,
			_: &Task,
		) -> Result<Option<StartMemory>> {
			self.0.start_memory_called.store(true, Ordering::SeqCst);
			Ok(Some(StartMemory {
				sources: vec![],
				documents: vec![],
				content: json!({"facts": ["peer transcription"]}),
			}))
		}
		async fn context_source(
			&self,
			_outside: &mut aidash_application::OutsideTx,
			_: &Run,
			handle: &ContextSourceHandle,
			_: Uuid,
			_: ContextSourceFrame<'_>,
		) -> SemanticContextRead {
			self.0.semantic_source_called.store(true, Ordering::SeqCst);
			let _ = handle;
			SemanticContextRead {
				result: Ok(Some(json!({"leaked": "peer message"}))),
				contributions: vec![],
				selections: vec![],
				thread_retrieved: false,
			}
		}
		async fn recheck_source_observation(&self, _: &Run, _: &Value) -> Result<()> {
			Ok(())
		}
		async fn direct_skills(
			&self,
			_: &Run,
		) -> Result<Vec<aidash_domain::exposure::DirectSkill>> {
			Ok(vec![])
		}
		async fn direct_skill_body(&self, _: &Run, _: Uuid, _: &str) -> Result<Option<String>> {
			Ok(None)
		}
		async fn source_revision(&self, _: &ContextSourceHandle, _: &Run) -> Result<Option<i64>> {
			Ok(None)
		}
		async fn cache_scope(&self, _: &Run) -> Result<aidash_domain::projection::CacheScope> {
			Ok(aidash_domain::projection::CacheScope {
				tenant: "tenant-a".into(),
				key_version: 1,
			})
		}
		async fn retrieval_scope(&self, _: &Run) -> Result<RetrievalScope> {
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
			run: &Run,
			_: &str,
			frame: ContextSourceFrame<'_>,
		) -> Result<RetrievalKey> {
			self.0.semantic_source_called.store(true, Ordering::SeqCst);
			if run.context.is_independent_reading() {
				unreachable!("semantic retrieval must not run during independent reading");
			}
			Ok(RetrievalKey::new(
				run.id,
				&QueryMaterial::for_task(frame.task, frame.inputs, MAX_SOURCE_BYTES),
				vec![],
				frame.budget,
				"binding".into(),
				self.retrieval_scope(run).await?,
			))
		}
		async fn run_message_limit(&self, _: &Run) -> Result<usize> {
			Ok(16_000)
		}
		async fn deliver_run_messages(&self, _: &Run) -> Result<()> {
			Ok(())
		}
		async fn reconcile_run_messages(&self, _: &Run) -> Result<()> {
			Ok(())
		}
		async fn require_terminal_safe_delivery(&self, _: &Run) -> Result<()> {
			Ok(())
		}
		async fn transition_terminal_run_messages(&self, _: &Run, _: TaskStatus) -> Result<()> {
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
			_: &Run,
			_: &aidash_domain::context::summary::SummaryDependencies,
		) -> Result<bool> {
			Ok(true)
		}
	}

	fn default_tools() -> (
		Tools,
		Arc<ScriptedTool>,
		Arc<ScriptedTool>,
		Arc<ScriptedTool>,
	) {
		let file_read = ScriptedTool::builtin(
			"file_read",
			json!({
				"type": "object",
				"properties": {
					"path": {"type": "string"},
					"file_id": {"type": "string"},
					"attachment_id": {"type": "string"},
					"drive": {"type": "object"},
					"scope": {"type": "string"},
					"task": {"type": "string"},
					"representation": {"type": "string"},
					"page": {"type": "integer", "minimum": 1},
					"offset": {"type": "integer"},
					"max_bytes": {"type": "integer"},
					"snapshot_prefix": {"type": "boolean"}
				},
				"additionalProperties": false
			}),
		);
		let work_return = ScriptedTool::builtin(
			"work_return",
			aidash_application::tools::builtins()["work_return"]
				.specification()
				.parameters,
		);
		let shell = ScriptedTool::builtin(
			"shell",
			json!({
				"type": "object",
				"properties": {"command": {"type": "string"}},
				"required": ["command"],
				"additionalProperties": false
			}),
		);
		let mut tools: Tools = BTreeMap::new();
		tools.insert("file_read".into(), file_read.clone());
		tools.insert("work_return".into(), work_return.clone());
		tools.insert("shell".into(), shell.clone());
		(tools, file_read, work_return, shell)
	}

	fn isolated_run(state: RunState) -> Run {
		let now = "2026-10-02T00:00:00Z".parse().unwrap();
		Run {
			id: Uuid::new_v4(),
			task_id: Uuid::new_v4(),
			thread_id: Uuid::new_v4(),
			node: "brave-otter-k3m9q2xa".parse().unwrap(),
			home_node: "aidash://fixture".into(),
			agent_id: "agent".into(),
			agent_version: "1.0.0".into(),
			state_version: StateVersion::default(),
			state,
			recovery: RecoveryState::default(),
			control: RunControl::Active,
			context: Context {
				independent_pages: vec![(
					MediaSourceRef::drive("able-oak-abcd1234", "docs/scan.pdf").unwrap(),
					2,
				)],
				..Default::default()
			},
			step: 1,
			revision: 0,
			observed_input_seq: 0,
			ledger_worker_ready: true,
			control_revision: 0,
			control_source: Default::default(),
			causes: Default::default(),
			lease_owner: Some(Uuid::new_v4()),
			updated_at: now,
		}
	}

	#[tokio::test]
	async fn ready_and_thinking_skip_memory_thread_sources_and_narrow_offered_tools() {
		let (tools, _, _, _) = default_tools();
		let mut run = isolated_run(RunState::Ready(ReadyState {}));
		let backend = TestBackend::new(&run, tools);
		let msg_id = Uuid::new_v4();
		let peer_msg_id = Uuid::new_v4();
		*backend.0.inputs.lock().unwrap() = vec![
			RunInput {
				seq: 1,
				sender: "host".into(),
				content: "Read docs/scan.pdf page 2 independently.".into(),
				idempotency_key: format!("{TEAM_NOTICE_PREFIX}item-start"),
				message_id: Some(msg_id),
				reference_only: false,
				is_data: true,
			},
			RunInput {
				seq: 2,
				sender: "peer".into(),
				content: "Peer draft text".into(),
				idempotency_key: format!("{CONFIRMED_PLAN_INPUT_PREFIX}{peer_msg_id}"),
				message_id: Some(peer_msg_id),
				reference_only: false,
				is_data: true,
			},
			RunInput {
				seq: 3,
				sender: "subnode".into(),
				content: "Subnode draft".into(),
				idempotency_key: format!("{SUBNODE_RESULT_PREFIX}1"),
				message_id: Some(Uuid::new_v4()),
				reference_only: false,
				is_data: true,
			},
			RunInput {
				seq: 4,
				sender: "peer".into(),
				content: "Peer file exchange".into(),
				idempotency_key: format!("{TEAM_NOTICE_PREFIX}x{TEAM_FILE_EXCHANGE_SUFFIX}"),
				message_id: Some(Uuid::new_v4()),
				reference_only: false,
				is_data: true,
			},
		];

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
		assert!(!backend.0.start_memory_called.load(Ordering::SeqCst));
		assert!(matches!(run.state, RunState::Thinking(_)));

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
		assert!(!backend.0.semantic_source_called.load(Ordering::SeqCst));

		let requests = backend.0.requests.lock().unwrap();
		assert_eq!(requests.len(), 1);
		let req = &requests[0];
		assert!(req.provider_tools.is_empty());
		let offered: Vec<_> = req.tools.iter().map(|t| t.name.as_str()).collect();
		assert_eq!(offered, vec!["file_read", "work_return"]);

		let file_read_spec = req.tools.iter().find(|t| t.name == "file_read").unwrap();
		assert_eq!(
			file_read_spec.parameters["properties"]["representation"]["enum"],
			json!(["page_image"])
		);
		assert_eq!(
			file_read_spec.parameters["properties"]["drive"]["enum"],
			json!([{"node":"able-oak-abcd1234","path":"docs/scan.pdf"}])
		);
		assert_eq!(
			file_read_spec.parameters["properties"]["page"]["enum"],
			json!([2])
		);
		assert!(
			file_read_spec.parameters["properties"]
				.get("file_id")
				.is_none()
		);

		let work_return_spec = req.tools.iter().find(|t| t.name == "work_return").unwrap();
		assert_eq!(
			work_return_spec.parameters["required"],
			json!(["content", "independent_reading"])
		);

		let ctx_json = serde_json::to_string(&req.context).unwrap();
		assert!(ctx_json.contains("Read docs/scan.pdf page 2 independently."));
		assert!(!ctx_json.contains("Peer draft text"));
		assert!(!ctx_json.contains("Subnode draft"));
		assert!(!ctx_json.contains("Peer file exchange"));
		assert!(!ctx_json.contains("peer message"));
	}

	#[tokio::test]
	async fn refuses_unoffered_tools_and_mismatched_file_read_or_work_return_at_execution() {
		let (tools, file_read, work_return, shell) = default_tools();
		let calls = vec![
			ToolCall {
				id: "c1".into(),
				name: "shell".into(),
				arguments: json!({"command": "cat secret.txt"}),
			},
			ToolCall {
				id: "c2".into(),
				name: "file_read".into(),
				arguments: json!({"path": "docs/scan.pdf", "page": 2, "representation": "text"}),
			},
			ToolCall {
				id: "c3".into(),
				name: "file_read".into(),
				arguments: json!({"path": "docs/other.pdf", "page": 2, "representation": "page_image"}),
			},
			ToolCall {
				id: "c4".into(),
				name: "file_read".into(),
				arguments: json!({"path": "docs/scan.pdf", "page": 1, "representation": "page_image"}),
			},
			ToolCall {
				id: "c5".into(),
				name: "work_return".into(),
				arguments: json!({"content": "my draft"}),
			},
			ToolCall {
				id: "c6".into(),
				name: "work_return".into(),
				arguments: json!({
					"content": "my draft",
					"independent_reading": {"source": {"kind":"drive","node":"able-oak-abcd1234","path":"docs/scan.pdf"}, "page": 1}
				}),
			},
			ToolCall {
				id: "c7".into(),
				name: "work_return".into(),
				arguments: json!({
					"content": "my draft",
					"independent_reading": {"source": {"kind":"drive","node":"able-oak-abcd1234","path":"docs/scan.pdf"}, "page": 2},
					"files": ["other.txt"]
				}),
			},
		];
		let mut run = isolated_run(RunState::ToolCall(Box::new(ToolCallState {
			response: ModelResponse {
				tool_calls: calls,
				..Default::default()
			},
			response_epoch: 1,
			request_window: 128_000,
			..Default::default()
		})));
		let backend = TestBackend::new(&run, tools);
		let token = run.lease_owner.unwrap();

		for _ in 0..7 {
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
		}

		assert!(shell.calls.lock().unwrap().is_empty());
		assert!(file_read.calls.lock().unwrap().is_empty());
		assert!(work_return.calls.lock().unwrap().is_empty());
		assert_eq!(
			run.context.independent_pages,
			vec![(
				MediaSourceRef::drive("able-oak-abcd1234", "docs/scan.pdf").unwrap(),
				2
			)]
		);
	}

	#[tokio::test]
	async fn an_unresolved_stored_page_pauses_before_the_reader_acts() {
		let (tools, file_read, work_return, shell) = default_tools();
		let mut run = isolated_run(RunState::Thinking(Default::default()));
		let mut saved = json!(run.context);
		saved["independent_pages"] = json!([["docs/scan.pdf", 2]]);
		run.context = serde_json::from_value(saved).unwrap();
		let backend = TestBackend::new(&run, tools);
		let token = run.lease_owner.unwrap();
		let result =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					Executor::new(&backend)
						.advance(outside, &mut run, token, &mut NoVisibility)
						.await
				},
			))
			.await;
		assert!(matches!(result, Err(Error::AuthorityRefused(reason))
			if reason.check == RefusalCheck::IndependentPage && reason.call.is_none()));
		assert!(run.context.is_independent_reading());
		assert!(shell.calls.lock().unwrap().is_empty());
		assert!(file_read.calls.lock().unwrap().is_empty());
		assert!(work_return.calls.lock().unwrap().is_empty());
	}

	#[tokio::test]
	async fn disables_normal_completion_until_independent_reading_is_committed() {
		let (tools, _, _, _) = default_tools();
		let mut run = isolated_run(RunState::ToolCall(Box::new(ToolCallState {
			response: ModelResponse {
				text: "I am done".into(),
				..Default::default()
			},
			response_epoch: 1,
			request_window: 128_000,
			..Default::default()
		})));
		let backend = TestBackend::new(&run, tools);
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

		assert!(!backend.0.complete_called.load(Ordering::SeqCst));
		assert!(matches!(run.state, RunState::Thinking(_)));
		assert!(!run.context.independent_pages.is_empty());
		assert!(run.context.events().any(|event| matches!(
			event,
			ContextEvent::GoalFeedback {
				notice: GoalNotice::IndependentReadingHeld
			}
		)));
	}

	#[tokio::test]
	async fn work_return_clears_independent_pages_only_when_reading_committed_and_released() {
		// Unreleased reading keeps independent_pages and enters team_wait.
		let (tools, _, work_return_a, _) = default_tools();
		work_return_a.push_output(json!({
			"status":"waiting_for_peers","wait_seconds":3600
		}));
		let mut run_wait = isolated_run(RunState::ToolCall(Box::new(ToolCallState {
			response: ModelResponse {
				tool_calls: vec![ToolCall {
					id: "wr-1".into(),
					name: "work_return".into(),
					arguments: json!({
						"content": "Page 2 text",
						"independent_reading": {"source": {"kind":"drive","node":"able-oak-abcd1234","path":"docs/scan.pdf"}, "page": 2}
					}),
				}],
				..Default::default()
			},
			response_epoch: 1,
			request_window: 128_000,
			..Default::default()
		})));
		let backend_wait = TestBackend::new(&run_wait, tools);
		let token_wait = run_wait.lease_owner.unwrap();

		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				Executor::new(&backend_wait)
					.advance(outside, &mut run_wait, token_wait, &mut NoVisibility)
					.await
			},
		))
		.await
		.unwrap();

		assert!(run_wait.recovery.team_wait);
		assert!(matches!(
			run_wait.state,
			RunState::Waiting(ref wait) if matches!(wait.as_ref(), WaitingState::TaskWait { .. })
		));
		assert_eq!(
			run_wait.context.independent_pages,
			vec![(
				MediaSourceRef::drive("able-oak-abcd1234", "docs/scan.pdf").unwrap(),
				2
			)]
		);

		// Ordinary work_return output must NOT clear independent_pages.
		let (tools, _, work_return_other, _) = default_tools();
		work_return_other.push_output(json!({"status": "returned"}));
		let mut run_other = isolated_run(RunState::ToolCall(Box::new(ToolCallState {
			response: ModelResponse {
				tool_calls: vec![ToolCall {
					id: "wr-2".into(),
					name: "work_return".into(),
					arguments: json!({
						"content": "Page 2 text",
						"independent_reading": {"source": {"kind":"drive","node":"able-oak-abcd1234","path":"docs/scan.pdf"}, "page": 2}
					}),
				}],
				..Default::default()
			},
			response_epoch: 1,
			request_window: 128_000,
			..Default::default()
		})));
		let backend_other = TestBackend::new(&run_other, tools);
		let token_other = run_other.lease_owner.unwrap();

		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				Executor::new(&backend_other)
					.advance(outside, &mut run_other, token_other, &mut NoVisibility)
					.await
			},
		))
		.await
		.unwrap();
		assert_eq!(
			run_other.context.independent_pages,
			vec![(
				MediaSourceRef::drive("able-oak-abcd1234", "docs/scan.pdf").unwrap(),
				2
			)]
		);

		// Released reading_committed clears independent_pages.
		let (tools, _, work_return_rel, _) = default_tools();
		work_return_rel.push_output(json!({
			"status":"all_released"
		}));
		let mut run_rel = isolated_run(RunState::ToolCall(Box::new(ToolCallState {
			response: ModelResponse {
				tool_calls: vec![ToolCall {
					id: "wr-3".into(),
					name: "work_return".into(),
					arguments: json!({
						"content": "Page 2 text",
						"independent_reading": {"source": {"kind":"drive","node":"able-oak-abcd1234","path":"docs/scan.pdf"}, "page": 2}
					}),
				}],
				..Default::default()
			},
			response_epoch: 1,
			request_window: 128_000,
			..Default::default()
		})));
		let backend_rel = TestBackend::new(&run_rel, tools);
		let token_rel = run_rel.lease_owner.unwrap();

		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				Executor::new(&backend_rel)
					.advance(outside, &mut run_rel, token_rel, &mut NoVisibility)
					.await
			},
		))
		.await
		.unwrap();
		assert!(run_rel.context.independent_pages.is_empty());
	}

	/// ADR 0240 defects #7 and #8: an incomplete reading (`more_pages`) and a
	/// `work_return` that leaves held work go on at once. Neither the typed
	/// receipts nor the legacy contradictory ones (`wait_seconds: 0`, or
	/// `team_wait: false` with `wait_seconds: 3600`) park the reader.
	#[tokio::test]
	async fn incomplete_reading_and_more_held_work_continue_without_waiting() {
		for output in [
			aidash_domain::ToolOutcome::IndependentReading(IndependentReadingReceipt::MorePages)
				.receipt(),
			json!({"team_wait": false, "wait_seconds": 0}),
			aidash_domain::ToolOutcome::WorkReturn(aidash_domain::WorkReturnOutcome::MoreHeldWork)
				.receipt(),
			json!({"team_wait": false, "wait_seconds": 3600, "status": "returned"}),
		] {
			let (tools, _, work_return, _) = default_tools();
			work_return.push_output(output.clone());
			let mut run = isolated_run(RunState::ToolCall(Box::new(ToolCallState {
				response: ModelResponse {
					tool_calls: vec![ToolCall {
						id: "wr-more".into(),
						name: "work_return".into(),
						arguments: json!({
							"content": "Page 2 text",
							"independent_reading": {"source": {"kind":"drive","node":"able-oak-abcd1234","path":"docs/scan.pdf"}, "page": 2}
						}),
					}],
					..Default::default()
				},
				response_epoch: 1,
				request_window: 128_000,
				..Default::default()
			})));
			let backend = TestBackend::new(&run, tools);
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
			assert_ne!(run.phase(), RunPhase::Waiting, "{output} parked the reader");
			assert!(!run.recovery.team_wait, "{output}");
			assert_eq!(work_return.calls.lock().unwrap().len(), 1);
		}
	}

	#[test]
	fn drive_file_read_and_selected_media_enforce_exact_source_and_page() {
		let mut run = isolated_run(RunState::Ready(ReadyState {}));
		run.context.independent_pages = vec![(
			MediaSourceRef::drive("able-oak-abcd1234", "folder/doc.pdf").unwrap(),
			3,
		)];
		let (tools, _, _, _) = default_tools();
		let file_read = tools.get("file_read").unwrap().as_ref();

		let valid_drive = ToolCall {
			id: "d1".into(),
			name: "file_read".into(),
			arguments: json!({
				"drive": {"node": "able-oak-abcd1234", "path": "/folder/doc.pdf"},
				"page": 3,
				"representation": "page_image"
			}),
		};
		assert!(validate_tool_call(&run, &valid_drive, file_read).is_ok());

		let wrong_node = ToolCall {
			id: "d2".into(),
			name: "file_read".into(),
			arguments: json!({
				"drive": {"node": "able-oak-abcd1235", "path": "folder/doc.pdf"},
				"page": 3,
				"representation": "page_image"
			}),
		};
		assert!(validate_tool_call(&run, &wrong_node, file_read).is_err());

		let allowed_media = ModelMedia::PageImage(PageImageSelection {
			visual: None,
			page_image: "img".into(),
			page: 3,
			origin: aidash_domain::media::PageImageOrigin::Drive {
				node: "able-oak-abcd1234".into(),
				path: "folder/doc.pdf".into(),
				entry_id: Uuid::nil(),
			},
			source_digest: "src".into(),
		});
		assert!(permits_selected_media(
			&run.context.independent_pages,
			&allowed_media
		));

		let wrong_page_media = ModelMedia::PageImage(PageImageSelection {
			visual: None,
			page_image: "img".into(),
			page: 4,
			origin: aidash_domain::media::PageImageOrigin::Drive {
				node: "able-oak-abcd1234".into(),
				path: "folder/doc.pdf".into(),
				entry_id: Uuid::nil(),
			},
			source_digest: "src".into(),
		});
		assert!(!permits_selected_media(
			&run.context.independent_pages,
			&wrong_page_media
		));
	}

	#[tokio::test]
	async fn pinned_cache_run_releases_independent_reading_with_typed_isolation_boundary() {
		use aidash_domain::projection::{
			ProjectionVersion,
			rollout::{Features, Pin},
		};
		let (tools, _, work_return, _) = default_tools();
		work_return.push_output(json!({"status": "all_released"}));
		let mut run = isolated_run(RunState::Thinking(ThinkingState::default()));
		run.context.native_revision = ProjectionVersion::NativeV5;
		run.context.cache_pin = Some(Pin {
			features: Features {
				rendering: true,
				..Default::default()
			},
			salt_version: 1,
			task_state: true,
		});
		let backend = TestBackend::new(&run, tools);
		backend
			.0
			.infer_outcomes
			.lock()
			.unwrap()
			.push_back(Ok(ModelResponse {
				tool_calls: vec![ToolCall {
					id: "wr-1".into(),
					name: "work_return".into(),
					arguments: json!({
						"content": "Page 2 text",
						"independent_reading": {"source": {"kind":"drive","node":"able-oak-abcd1234","path":"docs/scan.pdf"}, "page": 2}
					}),
				}],
				usage_complete: true,
				reported: ReportedUsage {
					input_tokens: Some(100),
					output_tokens: Some(10),
					..Default::default()
				},
				..Default::default()
			}));
		backend
			.0
			.infer_outcomes
			.lock()
			.unwrap()
			.push_back(Ok(ModelResponse {
				tool_calls: vec![ToolCall {
					id: "sh-1".into(),
					name: "shell".into(),
					arguments: json!({"command": "echo ok"}),
				}],
				usage_complete: true,
				reported: ReportedUsage {
					input_tokens: Some(120),
					output_tokens: Some(10),
					..Default::default()
				},
				..Default::default()
			}));
		backend
			.0
			.infer_outcomes
			.lock()
			.unwrap()
			.push_back(Ok(ModelResponse {
				text: "done".into(),
				usage_complete: true,
				reported: ReportedUsage {
					input_tokens: Some(140),
					output_tokens: Some(10),
					..Default::default()
				},
				..Default::default()
			}));

		let token = run.lease_owner.unwrap();
		// Step 1: isolated first reading inference -> work_return tool call.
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
		assert!(matches!(run.state, RunState::ToolCall(_)));
		assert!(!run.context.independent_pages.is_empty());
		assert!(!backend.0.semantic_source_called.load(Ordering::SeqCst));

		// Step 2: work_return releases isolation and clears independent_pages,
		// then the following advance finishes the tool phase into Thinking.
		while matches!(run.state, RunState::ToolCall(_)) {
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
		}
		assert!(run.context.independent_pages.is_empty());
		assert!(matches!(run.state, RunState::Thinking(_)));

		// Step 3: first post-release inference runs in full mode with strict probe.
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
		assert!(matches!(run.state, RunState::ToolCall(_)));
		assert!(backend.0.semantic_source_called.load(Ordering::SeqCst));

		// Step 4: execute shell tool, return to Thinking, then run a second post-release inference.
		while matches!(run.state, RunState::ToolCall(_)) {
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
		}
		assert!(matches!(run.state, RunState::Thinking(_)));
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

		let probes = backend.0.cache_probes.lock().unwrap();
		assert_eq!(probes.len(), 3);
		assert_eq!(
			(
				probes[0].isolated_reading,
				probes[0].strict,
				probes[0].previous_isolated
			),
			(true, true, None)
		);
		assert_eq!(
			(
				probes[1].isolated_reading,
				probes[1].strict,
				probes[1].previous_isolated
			),
			(false, true, Some(true))
		);
		assert_eq!(
			(
				probes[2].isolated_reading,
				probes[2].strict,
				probes[2].previous_isolated
			),
			(false, true, Some(false))
		);
		let floor = probes[0].fixed_instruction_bytes;
		assert!(floor > 0);
		assert_eq!(probes[1].fixed_instruction_bytes, floor);
		assert_eq!(probes[2].fixed_instruction_bytes, floor);

		let requests = backend.0.requests.lock().unwrap();
		assert_eq!(requests.len(), 3);
		assert_eq!(
			requests[0]
				.tools
				.iter()
				.map(|t| t.name.as_str())
				.collect::<Vec<_>>(),
			vec!["file_read", "work_return"]
		);
		assert!(requests[1].tools.iter().any(|t| t.name == "shell"));
		assert_ne!(requests[0].instructions, requests[1].instructions);
		assert_eq!(
			&requests[0].instructions[..floor],
			&requests[1].instructions[..floor]
		);
		assert_eq!(
			&requests[1].instructions[..floor],
			&requests[2].instructions[..floor]
		);
		assert_eq!(requests[1].instructions, requests[2].instructions);
		assert_eq!(requests[1].tools, requests[2].tools);
	}

	#[test]
	fn validate_call_arguments_accepts_independent_reading_when_work_return_is_narrowed() {
		// Production `ProviderTool::specification()` narrows `work_return` via
		// `narrow_team_specification`, stripping `independent_reading` while keeping
		// `additionalProperties: false`. During isolated independent reading,
		// `validate_call_arguments` must validate against the offered isolated spec
		// so valid independent-reading commits pass while normal turns still reject them.
		let narrowed_spec = aidash_application::tools::narrow_team_specification(
			aidash_application::tools::builtins()["work_return"].specification(),
			Some(aidash_domain::topology::team::TeamToolShape::default()),
		);
		assert!(
			narrowed_spec.parameters["properties"]
				.get("independent_reading")
				.is_none()
		);
		let narrowed_work_return = ScriptedTool::builtin("work_return", narrowed_spec.parameters);
		let call = ToolCall {
			id: "call-ir-1".into(),
			name: "work_return".into(),
			arguments: json!({
				"content": "Page 2 independent reading.",
				"independent_reading": {
					"source": {"kind": "drive", "node": "able-oak-abcd1234", "path": "docs/scan.pdf"},
					"page": 2
				}
			}),
		};

		let isolated = isolated_run(RunState::Thinking(ThinkingState::default()));
		assert!(isolated.context.is_independent_reading());
		validate_call_arguments(&isolated, &call, narrowed_work_return.as_ref())
			.expect("isolated independent reading call must match offered isolated spec");

		// A page outside the assigned independent_pages is still rejected by the offered schema.
		let wrong_page = ToolCall {
			id: "call-ir-2".into(),
			name: "work_return".into(),
			arguments: json!({
				"content": "Page 99 independent reading.",
				"independent_reading": {
					"source": {"kind": "drive", "node": "able-oak-abcd1234", "path": "docs/scan.pdf"},
					"page": 99
				}
			}),
		};
		assert!(
			validate_call_arguments(&isolated, &wrong_page, narrowed_work_return.as_ref()).is_err()
		);

		// Outside isolated independent reading, the narrowed spec still rejects `independent_reading`.
		let mut normal = isolated;
		normal.context.independent_pages.clear();
		assert!(!normal.context.is_independent_reading());
		assert!(validate_call_arguments(&normal, &call, narrowed_work_return.as_ref()).is_err());
	}
}
