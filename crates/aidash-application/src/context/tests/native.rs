//! Native Runs retain and summarize whole Model Turns (ADR 0015); the
//! decision gate's tests cover how they are pruned.
use super::*;
use aidash_domain::projection::{
	CacheScope,
	native::{NativeMessage, check_model_turns, native_context},
};

/// A soft trigger must preserve the protected turn. A provider refusal
/// enables the stronger reduction path tested by the recovery fixtures.
fn reject_current(context: &mut Context, fitting: &Fitting<'_>) {
	use aidash_domain::context::recovery::{InputRejection, InputShape, RejectedInput};
	let request = fitting.budget.request(context, fitting.pinned);
	context.recovery.retry_limit = fitting.policy.overflow_retries;
	context.recovery.rejected.push(RejectedInput {
		cause: InputRejection::ContextOverflow,
		shape: InputShape {
			projection: request.inference_digest(),
			text_bytes: request.projection_bytes(),
			compactions: context.compactions,
			..Default::default()
		},
	});
}

fn call(id: &str) -> provider::ToolCall {
	provider::ToolCall {
		id: id.into(),
		name: "read".into(),
		arguments: json!({"path": id}),
	}
}

/// `turns` Model Turns of two calls each with large results. Even turns
/// carry text; odd ones only call tools. Everything reached an inference.
fn turns(turns: usize) -> Context {
	let mut context = Context::default();
	context.push(ContextEvent::Human {
		request: "Never deploy on Fridays".into(),
		request_kind: "INFORMATION_REQUEST".into(),
		response: json!("acknowledged"),
	});
	for turn in 0..turns {
		let ids = [format!("t{turn}-a"), format!("t{turn}-b")];
		context.push(ContextEvent::Assistant {
			provider_activity: vec![],
			epoch: turn as i64,
			text: if turn % 2 == 0 {
				format!("Step {turn}")
			} else {
				String::new()
			},
			calls: ids.to_vec(),
			reasoning: None,
		});
		for id in &ids {
			context.push(ContextEvent::tool(call(id), json!("r".repeat(600))));
		}
	}
	context.journal.inferred_through = context.journal.head;
	context
}

/// The call IDs of every assistant message the projection renders, which
/// must also hold the Model Turn invariant.
fn rendered_turns(context: &Context) -> Vec<Vec<String>> {
	let native = native_context(context, &json!({}));
	check_model_turns(&native.history).unwrap();
	native
		.history
		.iter()
		.filter_map(|message| match message {
			NativeMessage::Assistant { tool_calls, .. } => {
				Some(tool_calls.iter().map(|call| call.id.clone()).collect())
			}
			_ => None,
		})
		.collect()
}

fn turn_ids(turn: usize) -> Vec<String> {
	vec![format!("t{turn}-a"), format!("t{turn}-b")]
}

static NATIVE: std::sync::LazyLock<RequestProjection> = std::sync::LazyLock::new(|| {
	RequestProjection::Native(CacheScope {
		tenant: "tenant-a".into(),
		key_version: 1,
	})
});

fn budget(window: usize) -> RequestBudget<'static> {
	RequestBudget {
		input_format: Default::default(),
		window,
		instructions: "Work on the task",
		tools: &[],

		projection: &NATIVE,
	}
}

#[rstest::rstest]
fn native_summary_candidates_are_whole_turns_outside_the_protected_tail() {
	// Arrange
	let context = turns(10);
	// Act
	let candidates = native_summary_candidates(&context, 6);
	// Assert: four whole turns of three entries each, never the Human answer.
	assert_eq!(
		candidates.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
		(2..=13).collect::<Vec<_>>()
	);
	// A turn that did not fully reach an inference stops the set before it.
	let mut partial = turns(10);
	partial.journal.inferred_through = 9; // inside the third turn (seq 8..=10)
	assert_eq!(
		native_summary_candidates(&partial, 6)
			.iter()
			.map(|entry| entry.seq)
			.collect::<Vec<_>>(),
		(2..=7).collect::<Vec<_>>()
	);
}

#[test]
fn a_large_recent_tail_cannot_protect_all_older_turns() {
	let context = turns(4);
	let count = super::super::bounded_native_tail(&context, 6, 1);
	assert_eq!(count, 1);
	let candidates = native_summary_candidates(&context, count);
	assert_eq!(candidates.len(), 9);
	assert!(
		candidates
			.iter()
			.all(|entry| entry.seq < context.journal.head - 2)
	);
}

#[rstest::rstest]
fn a_turn_that_renders_nothing_takes_no_protected_slot() {
	// Arrange: the latest response's only call was deferred before it ran.
	let mut context = turns(10);
	context.push(ContextEvent::Assistant {
		provider_activity: vec![],
		epoch: 10,
		text: String::new(),
		calls: vec!["deferred".into()],
		reasoning: None,
	});
	context.journal.inferred_through = context.journal.head;
	// Act
	let candidates = native_summary_candidates(&context, 6);
	// Assert: the six latest rendered turns stay protected, as without it.
	assert_eq!(
		candidates.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
		(2..=13).collect::<Vec<_>>()
	);
}

#[rstest::rstest]
#[tokio::test]
async fn native_summaries_absorb_whole_turns_and_keep_the_recent_ones() {
	// Arrange: pruning keeps everything, so only the Summary Stage can fit.
	let context = turns(12);
	let pinned = json!({"task": {"description": "Ship the release"}});
	let mut retained = context.clone();
	let candidates = native_summary_candidates(&context, 6);
	retained.history.retain(|entry| {
		!candidates
			.iter()
			.any(|candidate| candidate.seq == entry.seq)
	});
	let window = budget(usize::MAX)
		.request(&retained, &pinned)
		.projection_bytes()
		+ 2_000;
	let budget = budget(window);
	let policy = recovery_policy(true);
	let fitting = Fitting {
		budget: &budget,
		pinned: &pinned,
		policy: &policy,
	};
	// Act
	let plan = *super::super::summary_plan(context.clone(), &fitting).unwrap();
	let (adopted, _) = summary_candidate(
		&plan,
		&summary_text(&[], &[], &[]),
		Default::default(),
		summarizer(),
		&fitting,
	)
	.unwrap();
	// Assert
	assert_eq!(plan.absorbed.len() % 3, 0, "only whole turns are absorbed");
	let absorbed_turns = plan.absorbed.len() / 3;
	assert!((6..12).contains(&absorbed_turns));
	assert_eq!(
		rendered_turns(&adopted),
		(absorbed_turns..12).map(turn_ids).collect::<Vec<_>>()
	);
	assert!(adopted.execution_summary.is_some());
	assert!(matches!(
		adopted.events().next(),
		Some(ContextEvent::Human { .. })
	));
}

#[test]
fn only_a_provider_rejection_reduces_the_protected_tail_to_the_newest_turn() {
	let mut context = turns(3);
	let pinned = json!({"task": {"description": "x".repeat(500_000)}});
	let budget = budget(100_000);
	let policy = recovery_policy(true);
	let fitting = Fitting {
		budget: &budget,
		pinned: &pinned,
		policy: &policy,
	};
	assert!(matches!(
		super::super::compact(&context, &fitting, fitting.budget.window, 0).unwrap(),
		Compaction::Fits
	));
	reject_current(&mut context, &fitting);
	let result = super::super::compact(&context, &fitting, fitting.budget.window, 0).unwrap();
	let Compaction::NeedsSummary(plan, _) = result else {
		panic!("older turns remain reducible")
	};
	assert_eq!(plan.absorbed.len(), 6);
}

#[rstest::rstest]
fn a_turn_with_a_verbatim_result_is_never_absorbed_in_part() {
	// Arrange
	let mut absorbed = turns(3).history[1..].to_vec();
	// Act: the second turn's first result must stay verbatim.
	retain_summarizable_turns(
		&mut absorbed,
		|event| !matches!(event, ContextEvent::Tool { call, .. } if call.id == "t1-a"),
	);
	// Assert
	assert_eq!(
		absorbed.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
		[2, 3, 4, 8, 9, 10]
	);
}

/// `turns(count)` with each turn's reasoning recorded (#942).
fn turns_with_reasoning(count: usize) -> Context {
	let mut context = turns(count);
	for entry in &mut context.history {
		if let ContextEvent::Assistant {
			epoch, reasoning, ..
		} = &mut entry.event
		{
			*reasoning = Some(provider::reasoning::Reasoning::ChatDetails {
				details: vec![
					json!({"type":"reasoning.text","text":format!("thinking {epoch}"),"index":0}),
				],
			});
		}
	}
	context
}

/// Whether each rendered Model Turn, oldest first, still carries reasoning.
fn reasoning_by_turn(context: &Context) -> Vec<bool> {
	native_context(context, &json!({}))
		.history
		.iter()
		.filter_map(|message| match message {
			NativeMessage::Assistant { reasoning, .. } => Some(reasoning.is_some()),
			_ => None,
		})
		.collect()
}

#[test]
fn an_ordinary_step_keeps_every_turns_reasoning() {
	let context = turns_with_reasoning(10);
	let pinned = json!({});
	let budget = budget(1_000_000);
	let policy = recovery_policy(true);
	let fitting = Fitting {
		budget: &budget,
		pinned: &pinned,
		policy: &policy,
	};
	assert!(matches!(
		super::super::compact(&context, &fitting, fitting.budget.window, 0).unwrap(),
		Compaction::Fits
	));
	assert!(reasoning_by_turn(&context).iter().all(|kept| *kept));
}

#[test]
fn a_compaction_step_drops_reasoning_only_before_the_protected_tail() {
	// Arrange: a request just over the window must be reduced.
	let context = turns_with_reasoning(10);
	let pinned = json!({});
	let full = budget(usize::MAX)
		.request(&context, &pinned)
		.projection_bytes();
	let budget = budget(full - 1);
	let policy = recovery_policy(true);
	let fitting = Fitting {
		budget: &budget,
		pinned: &pinned,
		policy: &policy,
	};
	// Act
	let compacted =
		match super::super::compact(&context, &fitting, fitting.budget.window, 0).unwrap() {
			Compaction::Offloaded { context, .. } => *context,
			Compaction::NeedsSummary(plan, _) => plan.pruned,
			Compaction::Fits => panic!("the request does not fit"),
		};
	// Assert: older turns lost their reasoning, the protected tail and the
	// newest turn kept theirs, and the journal-backed original is untouched.
	let kept = reasoning_by_turn(&compacted);
	assert_eq!(kept.len(), 10);
	assert!(!kept[0], "the oldest turn's reasoning is dropped");
	assert!(kept[9], "the newest turn keeps its reasoning");
	let first_kept = kept.iter().position(|kept| *kept).unwrap();
	assert!(kept[first_kept..].iter().all(|kept| *kept));
	assert!(compacted.compactions > context.compactions);
	assert!(reasoning_by_turn(&context).iter().all(|kept| *kept));
}

#[test]
fn turns_a_summary_absorbs_carry_no_reasoning_into_it() {
	let mut context = turns_with_reasoning(3);
	let pinned = json!({"task": {"description": "x".repeat(500_000)}});
	let budget = budget(100_000);
	let policy = recovery_policy(true);
	let fitting = Fitting {
		budget: &budget,
		pinned: &pinned,
		policy: &policy,
	};
	reject_current(&mut context, &fitting);
	let Compaction::NeedsSummary(plan, _) =
		super::super::compact(&context, &fitting, fitting.budget.window, 0).unwrap()
	else {
		panic!("older turns remain reducible")
	};
	assert!(!plan.absorbed.is_empty());
	assert!(plan.absorbed.iter().all(|entry| !matches!(
		&entry.event,
		ContextEvent::Assistant {
			reasoning: Some(_),
			..
		}
	)));
	assert_eq!(reasoning_by_turn(&plan.pruned).last(), Some(&true));
}

/// Whether each rendered Model Turn still resends its recorded reasoning in
/// full, rather than nothing or an empty stand-in.
fn full_reasoning_by_turn(context: &Context) -> Vec<bool> {
	native_context(context, &json!({}))
		.history
		.iter()
		.filter_map(|message| match message {
			NativeMessage::Assistant { reasoning, .. } => Some(matches!(
				reasoning,
				Some(provider::reasoning::Reasoning::ChatDetails { .. })
			)),
			_ => None,
		})
		.collect()
}

/// `turns_with_reasoning(count)` whose second turn's first result was revoked.
fn revoked_in_second_turn(count: usize) -> Context {
	let mut context = turns_with_reasoning(count);
	for entry in &mut context.history {
		if let ContextEvent::Tool { call, result, .. } = &mut entry.event
			&& call.id == "t1-a"
		{
			*result = ContextEvent::revoked_result(&call.id);
		}
	}
	context.withhold_reasoning_after_withheld_results();
	context
}

/// Absorbing a revoked result's placeholder into a summary does not bring
/// back the reasoning of the turns after it: the mark outlives the placeholder.
#[rstest::rstest]
#[tokio::test]
async fn reasoning_stays_withheld_after_a_summary_absorbs_the_revoked_result() {
	// Arrange
	let context = revoked_in_second_turn(12);
	let mark = context.reasoning_withheld_from_seq;
	assert_eq!(mark, Some(6), "the first result of the second turn");
	assert_eq!(
		full_reasoning_by_turn(&context),
		[true, true]
			.into_iter()
			.chain([false; 10])
			.collect::<Vec<_>>()
	);
	let pinned = json!({"task": {"description": "Ship the release"}});
	let mut retained = context.clone();
	let candidates = native_summary_candidates(&context, 6);
	retained.history.retain(|entry| {
		!candidates
			.iter()
			.any(|candidate| candidate.seq == entry.seq)
	});
	let window = budget(usize::MAX)
		.request(&retained, &pinned)
		.projection_bytes()
		+ 2_000;
	let budget = budget(window);
	let policy = recovery_policy(true);
	let fitting = Fitting {
		budget: &budget,
		pinned: &pinned,
		policy: &policy,
	};
	// Act
	let plan = *super::super::summary_plan(context.clone(), &fitting).unwrap();
	let (adopted, _) = summary_candidate(
		&plan,
		&summary_text(&[], &[], &[]),
		Default::default(),
		summarizer(),
		&fitting,
	)
	.unwrap();
	let adopted: Context = serde_json::from_value(serde_json::to_value(&adopted).unwrap()).unwrap();
	// Assert: the placeholder is gone, the mark is not, and no later turn
	// resends its reasoning.
	assert!(!adopted.history.iter().any(|entry| matches!(
		&entry.event,
		ContextEvent::Tool { result, .. } if ContextEvent::is_withheld_result(result)
	)));
	assert_eq!(adopted.reasoning_withheld_from_seq, mark);
	let kept = full_reasoning_by_turn(&adopted);
	assert!(!kept.is_empty());
	assert!(kept.iter().all(|full| !full));
}

/// Offloading at a compaction step keeps the mark, and later turns still
/// withhold their reasoning.
#[test]
fn reasoning_stays_withheld_after_offloading() {
	let context = revoked_in_second_turn(10);
	let pinned = json!({});
	let full = budget(usize::MAX)
		.request(&context, &pinned)
		.projection_bytes();
	let budget = budget(full - 1);
	let policy = recovery_policy(false);
	let fitting = Fitting {
		budget: &budget,
		pinned: &pinned,
		policy: &policy,
	};
	let Compaction::Offloaded {
		context: offloaded,
		batch,
	} = super::super::compact(&context, &fitting, fitting.budget.window, 0).unwrap()
	else {
		panic!("offloading fits the request")
	};
	assert!(!batch.ranges.is_empty());
	assert_eq!(offloaded.reasoning_withheld_from_seq, Some(6));
	assert!(
		full_reasoning_by_turn(&offloaded)[2..]
			.iter()
			.all(|full| !full)
	);
}

#[test]
fn a_native_summary_request_continues_the_main_request() {
	// Arrange: a recorded step state and evidence, then four turns; the plan
	// folds the two oldest.
	let mut context = Context::default();
	let mut pinned = json!({
		"identity": {"agent_id": "agent"},
		"task": {"id": "t", "title": "Task"},
		"agent_state": {"phase": "THINKING"},
		"thread": {"tasks": [{"title": "Task"}]},
		"semantic_memory": {"fact": "observed"},
	});
	aidash_domain::projection::native::record_step_state(&mut context, &pinned);
	aidash_domain::projection::native::record_evidence(&mut context, &mut pinned, usize::MAX);
	for event in turns(4).history.into_iter().map(|entry| entry.event) {
		context.push(event);
	}
	context.journal.inferred_through = context.journal.head;
	let tools = [provider::ToolSpec {
		name: "read".into(),
		description: "Read a file".into(),
		parameters: json!({"type": "object"}),
	}];
	let budget = RequestBudget {
		tools: &tools,
		..budget(usize::MAX)
	};
	let policy = policy::Effective::of(None);
	let fitting = Fitting {
		budget: &budget,
		pinned: &pinned,
		policy: &policy,
	};
	let absorbed = native_summary_candidates(&context, 2);
	let through = absorbed.last().unwrap().seq;
	let plan = SummaryPlan {
		pruned: context.clone(),
		absorbed,
		people: vec![],
		before_bytes: 0,
	};
	// Act
	let main = budget.request(&context, &pinned);
	let summary = summary_continuation(&plan, &fitting).unwrap();
	// Assert: the same instructions and tools, the main messages through the
	// last folded turn, then only the summary instruction.
	assert_eq!(summary.instructions, main.instructions);
	assert_eq!(json!(summary.tools), json!(main.tools));
	assert_eq!(summary.cache_scope, main.cache_scope);
	assert_eq!(
		summary.response_format,
		Some(aidash_domain::context::summary::SummaryContent::response_format())
	);
	assert_eq!(summary.max_output_tokens, None);
	let main = main.input_body()["messages"].as_array().unwrap().clone();
	let sent = summary.input_body()["messages"].as_array().unwrap().clone();
	let (last, prefix) = sent.split_last().unwrap();
	assert_eq!(prefix, &main[..prefix.len()]);
	// System, attachments, the step state, the evidence, the Human answer and
	// two turns of three messages each.
	assert_eq!(prefix.len(), 5 + 2 * 3);
	assert!(
		prefix.last().unwrap()["content"]
			.as_str()
			.unwrap()
			.contains(&format!("\"revision\":{through}"))
	);
	let parts = last["content"].as_array().unwrap();
	let fold: aidash_domain::projection::native::Envelope =
		serde_json::from_str(parts[0]["text"].as_str().unwrap()).unwrap();
	assert_eq!(fold.trust, aidash_domain::projection::native::Trust::Data);
	assert_eq!(
		fold.content["summary_request"]["call_ids"],
		json!(["t0-a", "t0-b", "t1-a", "t1-b"])
	);
	assert!(!parts[0]["text"].as_str().unwrap().contains("observed"));
	let instruction: aidash_domain::projection::native::Envelope =
		serde_json::from_str(parts[1]["text"].as_str().unwrap()).unwrap();
	assert_eq!(
		instruction.trust,
		aidash_domain::projection::native::Trust::Aidash
	);
	assert!(
		instruction.content["instruction"]
			.as_str()
			.unwrap()
			.contains("Do not call tools")
	);
}

#[test]
fn a_main_request_with_provider_tools_is_never_continued() {
	let context = turns(4);
	let absorbed = native_summary_candidates(&context, 2);
	let plan = SummaryPlan {
		pruned: context.clone(),
		absorbed,
		people: vec![],
		before_bytes: 0,
	};
	let pinned = json!({"task": {"id": "t"}});
	let main = budget(usize::MAX).request(&context, &pinned);
	assert!(super::super::continue_request(main.clone(), &plan, &pinned).is_some());
	let mut with_provider_tools = main;
	with_provider_tools.provider_tools = vec![aidash_domain::tool::provider_tools::PinnedTool {
		tool_type: "openrouter:web_search".into(),
		binding: aidash_domain::tool::provider_tools::Parameters {
			max_tool_calls: 1,
			parameters: json!({}),
		},
	}];
	assert!(super::super::continue_request(with_provider_tools, &plan, &pinned).is_none());
}

#[test]
fn equal_window_offloads_newest_turn_results_after_saving_and_reconstructing() {
	// Arrange: one Model Turn whose two tool results each fit intake's 25%
	// share alone, while together with instructions they exceed
	// the equal fitting window.
	let mut context = Context::default();
	context.push(ContextEvent::Assistant {
		provider_activity: vec![],
		epoch: 1,
		text: String::new(),
		calls: vec!["big".into(), "small".into()],
		reasoning: None,
	});
	context.push(ContextEvent::tool(call("big"), json!("b".repeat(16_000))));
	context.push(ContextEvent::tool(call("small"), json!("s".repeat(4_000))));
	context.journal.inferred_through = context.journal.head;

	let pinned = json!({"task": {"id": "t", "description": "Fit equal window"}});
	let policy = recovery_policy(true);
	let instructions = "i".repeat(83_000);
	let window = 100_000;
	let budget = RequestBudget {
		input_format: Default::default(),
		window,
		instructions: &instructions,
		tools: &[],

		projection: &NATIVE,
	};
	let fitting = Fitting {
		budget: &budget,
		pinned: &pinned,
		policy: &policy,
	};
	assert!(!fitting.fits(&context));
	assert!(budget.request(&context, &pinned).projection_bytes() > window);

	assert!(matches!(
		super::super::compact(&context, &fitting, window, 1).unwrap(),
		Compaction::Fits
	));
	reject_current(&mut context, &fitting);
	// Act: equal intake and fitting windows still offload only the largest
	// eligible result of the newest turn until the request fits.
	let Compaction::Offloaded {
		context: offloaded,
		batch,
	} = super::super::compact(&context, &fitting, window, 1).unwrap()
	else {
		panic!("expected newest-turn offload to fit the equal window");
	};

	// Assert: exact new range, call/result pairing intact, smaller result kept.
	assert_eq!(
		batch.ranges,
		vec![super::super::offload::JournalRange {
			from_seq: 2,
			through_seq: 2,
		}]
	);
	assert!(matches!(
		&offloaded.history[1].event,
		ContextEvent::Tool { call, result, .. } if call.id == "big" && super::super::offload::is_marker(result)
	));
	assert!(matches!(
		&offloaded.history[2].event,
		ContextEvent::Tool { call, result, .. } if call.id == "small" && result == &json!("s".repeat(4_000))
	));

	// Save and reconstruct the durable context and verify request fitting.
	let reconstructed: Context =
		serde_json::from_value(serde_json::to_value(&*offloaded).unwrap()).unwrap();
	assert!(fitting.fits(&reconstructed));
	let request = budget.request(&reconstructed, &pinned);
	assert!(request.projection_bytes() <= window);
	let aidash_domain::provider::ModelContext::Native(native) = &request.context else {
		panic!("expected native request");
	};
	check_model_turns(&native.history).unwrap();
	assert!(matches!(
		super::super::compact(&reconstructed, &fitting, window, 2).unwrap(),
		Compaction::Fits
	));
}

#[rstest::rstest]
#[case::without_summary(false)]
#[case::with_summary(true)]
fn grouped_old_step_states_and_evidence_fit_and_survive_reconstruction(#[case] with_summary: bool) {
	// Arrange: 150 historical steps whose states and evidence are below the
	// individual marker size or already offloaded, plus one Model Turn and
	// latest state.
	let mut context = Context::default();
	let mut tasks = Vec::new();
	for step in 0..150 {
		tasks.push(json!({"title": format!("task-{step}"), "note": "n".repeat(120)}));
		let mut step_pinned = json!({
			"task": {"description": "Ship the release"},
			"agent_state": {"step": step, "note": "s".repeat(120)},
			"thread": {"tasks": tasks.clone()},
		});
		aidash_domain::projection::native::record_step_state(&mut context, &step_pinned);
		aidash_domain::projection::native::record_evidence(
			&mut context,
			&mut step_pinned,
			usize::MAX,
		);
		if with_summary {
			let id = format!("turn-{step}");
			context.push(ContextEvent::Assistant {
				provider_activity: vec![],
				epoch: step as i64,
				text: String::new(),
				calls: vec![id.clone()],
				reasoning: None,
			});
			context.push(ContextEvent::tool(call(&id), json!("ok")));
		}
	}
	if !with_summary {
		context.push(ContextEvent::Assistant {
			provider_activity: vec![],
			epoch: 150,
			text: String::new(),
			calls: vec!["latest-turn".into()],
			reasoning: None,
		});
		context.push(ContextEvent::tool(call("latest-turn"), json!("ok")));
	}
	context.journal.inferred_through = context.journal.head;

	if with_summary {
		// Absorb the first 149 turns into an Execution Summary, leaving their
		// historical step states and evidence outside the summary and one
		// remaining Model Turn after it.
		let summary_pinned = json!({"task": {"description": "Ship the release"}});
		let big_budget = budget(1_000_000);
		let policy = recovery_policy(true);
		let big_fitting = Fitting {
			budget: &big_budget,
			pinned: &summary_pinned,
			policy: &policy,
		};
		let mut plan = *super::super::summary_plan(context.clone(), &big_fitting).unwrap();
		// Keep only 1 turn out of the 150 turns so 1 turn remains after summary.
		plan.absorbed = native_summary_candidates(&context, 1);
		let (adopted, _) = summary_candidate(
			&plan,
			&summary_text(&[], &[], &[]),
			Default::default(),
			summarizer(),
			&big_fitting,
		)
		.unwrap();
		context = adopted;
	}

	// Pre-offload the oldest StepState so we also verify no re-offloads.
	let pre_offloaded_seq = context.history[0].seq;
	if let ContextEvent::StepState { state, .. } = &mut context.history[0].event {
		*state = super::super::offload::marker(pre_offloaded_seq, state);
	}

	let latest_pinned = json!({
		"task": {"description": "Ship the release"},
		"agent_state": {"step": 149, "note": "s".repeat(120)},
		"thread": {"tasks": tasks},
	});
	// Size the window above the grouped + latest request, but well below the
	// baseline ungrouped history and individual headless markers.
	let baseline_tokens = budget(usize::MAX)
		.request(&context, &latest_pinned)
		.projection_bytes();
	let window = baseline_tokens / 2;
	assert!(baseline_tokens > window);
	let budget = budget(window);
	let policy = recovery_policy(true);
	let fitting = Fitting {
		budget: &budget,
		pinned: &latest_pinned,
		policy: &policy,
	};
	assert!(!fitting.fits(&context));

	// Act
	let Compaction::Offloaded {
		context: offloaded,
		batch,
	} = super::super::compact(&context, &fitting, window, 150).unwrap()
	else {
		panic!("expected historical state/evidence reduction to fit");
	};

	// Assert: exact newly offloaded seqs, no re-offloads, latest state intact.
	assert!(!batch.ranges.is_empty());
	assert!(batch.ranges.iter().all(|r| r.from_seq == r.through_seq));
	assert!(!batch.ranges.iter().any(|r| r.from_seq == pre_offloaded_seq));

	let mut reconstructed: Context =
		serde_json::from_value(serde_json::to_value(&*offloaded).unwrap()).unwrap();
	assert!(fitting.fits(&reconstructed));
	let request = budget.request(&reconstructed, &latest_pinned);
	assert!(request.projection_bytes() <= window);
	let aidash_domain::provider::ModelContext::Native(native) = &request.context else {
		panic!("expected native request");
	};
	check_model_turns(&native.history).unwrap();
	assert!(native.history.iter().any(|msg| matches!(
		msg,
		NativeMessage::Data { envelope, .. }
			if envelope.content["contract"] == aidash_domain::context::offload::RANGE_MARKER_CONTRACT
	)));

	// Latest state, evidence digests, and delivery status stay consistent.
	assert!(!aidash_domain::projection::native::record_step_state(
		&mut reconstructed,
		&latest_pinned
	));
	let mut probe_pinned = latest_pinned.clone();
	assert_eq!(
		aidash_domain::projection::native::record_evidence(
			&mut reconstructed,
			&mut probe_pinned,
			usize::MAX
		),
		0
	);
	assert_eq!(reconstructed.history.len(), offloaded.history.len());
	let delivered = aidash_domain::projection::native::delivered_evidence(
		&reconstructed,
		&latest_pinned,
		"thread",
	)
	.unwrap();
	assert_eq!(delivered["tasks"][0], Value::Null);
	assert!(matches!(
		super::super::compact(&reconstructed, &fitting, window, 151).unwrap(),
		Compaction::Fits
	));
}

#[test]
fn mandatory_content_over_window_survives_optional_offloading() {
	let mut context = Context::default();
	let mut pinned = json!({
		"task": {"description": "Mandatory"},
		"agent_state": {"step": 1},
		"run_messages": [{"seq": 1, "content": "m".repeat(5_000)}],
	});
	aidash_domain::projection::native::record_step_state(&mut context, &pinned);
	aidash_domain::projection::native::record_evidence(&mut context, &mut pinned, usize::MAX);
	context.push(ContextEvent::Assistant {
		provider_activity: vec![],
		epoch: 1,
		text: String::new(),
		calls: vec!["only".into()],
		reasoning: None,
	});
	context.push(ContextEvent::tool(call("only"), json!("r".repeat(20_000))));
	// Even after newest tool offload, mandatory instructions +
	// un-inferred run_messages exceed the window, and no older turn exists.
	let instructions = "i".repeat(30_000);
	let window = 20_000;
	let budget = RequestBudget {
		input_format: Default::default(),
		window,
		instructions: &instructions,
		tools: &[],

		projection: &NATIVE,
	};
	let policy = recovery_policy(true);
	let fitting = Fitting {
		budget: &budget,
		pinned: &pinned,
		policy: &policy,
	};
	let before = context.clone();
	let Compaction::Offloaded {
		context: smaller, ..
	} = super::super::compact(&context, &fitting, window, 1).unwrap()
	else {
		panic!("expected an offloaded result");
	};
	assert!(matches!(
		super::super::compact(&smaller, &fitting, window, 1),
		Ok(Compaction::Fits)
	));
	assert_eq!(json!(context), json!(before));
}

#[test]
fn equal_windows_recover_one_result_after_the_summary_without_limiting_output() {
	let pinned = json!({"task":{"description":"Continue the task plan"}});
	let mut policy = recovery_policy(true);
	policy.preserve_recent = 1;
	let mut budget = budget(272_000);

	budget.instructions = "";
	let fitting = Fitting {
		budget: &budget,
		pinned: &pinned,
		policy: &policy,
	};
	let plan = super::super::summary_plan(turns(8), &fitting).unwrap();
	let (mut context, _) = summary_candidate(
		&plan,
		&summary_text(&[], &[], &[]),
		Default::default(),
		summarizer(),
		&fitting,
	)
	.unwrap();
	// Replace the single recent turn with a fresh task-plan read.
	let through = context
		.execution_summary
		.as_ref()
		.unwrap()
		.source
		.through_seq;
	context.history.retain(|entry| entry.seq <= through);
	context.journal.head = through;
	context.journal.inferred_through = through;
	context.push(ContextEvent::Assistant {
		provider_activity: vec![],
		epoch: 9,
		text: "Check progress".into(),
		calls: vec!["plan".into()],
		reasoning: None,
	});
	let original = json!("z".repeat(32_000));
	context.push(ContextEvent::tool(call("plan"), original.clone()));
	assert!(
		super::super::offload::intake(&mut context.clone(), budget.window, 1, 108)
			.ranges
			.is_empty()
	);
	let padding = "p".repeat(budget.window + 1 - fitting.size(&context));
	budget.instructions = &padding;
	let fitting = Fitting {
		budget: &budget,
		pinned: &pinned,
		policy: &policy,
	};
	assert_eq!(fitting.size(&context), budget.window + 1);
	assert!(matches!(
		super::super::compact(&context, &fitting, budget.window, 108).unwrap(),
		Compaction::Fits
	));
	reject_current(&mut context, &fitting);
	let Compaction::Offloaded {
		context: reduced,
		batch,
	} = super::super::compact(&context, &fitting, budget.window, 108).unwrap()
	else {
		panic!("the last result must be eligible")
	};
	assert_eq!(batch.ranges.len(), 1);
	assert_eq!(batch.ranges[0].from_seq, through + 2);
	assert_eq!(batch.ranges[0].through_seq, through + 2);
	assert_eq!(rendered_turns(&reduced), vec![vec!["plan".to_owned()]]);
	assert_eq!(reduced.execution_summary, context.execution_summary);
	assert!(
		matches!(context.events().last(), Some(ContextEvent::Tool {result,..}) if result == &original)
	);
	assert!(fitting.fits(&reduced));
	assert_eq!(budget.request(&reduced, &pinned).max_output_tokens, None);
	assert!(matches!(
		super::super::compact(&reduced, &fitting, budget.window, 108),
		Ok(Compaction::Fits)
	));
}

#[test]
fn compaction_bounds_the_observations_of_a_pinned_run() {
	use aidash_domain::projection::rollout::{Features, Pin};
	// Arrange: a pinned Run whose observations exceed their budget. The last
	// one has not reached an inference yet.
	let mut context = turns(1);
	context.cache_pin = Some(Pin {
		features: Features {
			rendering: true,
			..Default::default()
		},
		task_state: false,
		salt_version: 1,
	});
	let observe = |context: &mut Context, seq: i64| {
		crate::execution::record_media_observation(context, &"o".repeat(2000), Some(seq), 512);
	};
	for seq in 1..=20 {
		observe(&mut context, seq);
	}
	context.journal.inferred_through = context.journal.head;
	observe(&mut context, 21);
	let observed = |context: &Context| -> Vec<i64> {
		context
			.events()
			.filter_map(|event| match event {
				ContextEvent::ModelMediaObservation { through_seq, .. } => *through_seq,
				_ => None,
			})
			.collect()
	};
	assert_eq!(observed(&context).len(), 21);
	let pinned = json!({});
	let policy = policy::Effective::of(None);
	let size = budget(usize::MAX)
		.request(&context, &pinned)
		.projection_bytes();
	let limited = budget(size - 1);
	let fitting = Fitting {
		budget: &limited,
		pinned: &pinned,
		policy: &policy,
	};
	let rewrites = context.prefix_rewrites();
	// Act
	let Compaction::Offloaded {
		context: compacted, ..
	} = compact(&context, &fitting, 8192, 1).unwrap()
	else {
		panic!("the observations can be trimmed")
	};
	// Assert: only the newest observation stays and the rewrite is declared.
	assert_eq!(observed(&compacted), [21]);
	assert_eq!(compacted.prefix_rewrites(), rewrites + 1);
	assert!(compacted.offloaded.is_some());
	assert!(fitting.fits(&compacted));
}
