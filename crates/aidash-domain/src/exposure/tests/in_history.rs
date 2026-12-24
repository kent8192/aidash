use super::*;
use crate::provider::ToolCall;

fn capability(alias: &str, kind: CapabilityKind, bytes: usize) -> Capability {
	let identity = CapabilityIdentity::Registry(reference(alias));
	Capability {
		alias: alias.into(),
		kind,
		identity,
		digest: format!("sha256:{alias}"),
		name: alias.into(),
		description: format!("{alias} does work"),
		bundle: None,
		companions: vec![],
		companion_bytes: vec![],
		definition_bytes: bytes,
		detail: json!({"origin": "test"}),
		mandatory: false,
		eager: false,
		budget_exempt: false,
	}
}
fn eager(alias: &str, bytes: usize) -> Capability {
	Capability {
		eager: true,
		..capability(alias, CapabilityKind::Tool, bytes)
	}
}
fn loaded(capability: &Capability, step: i32) -> ExposureUpdate {
	ExposureUpdate::Load(Loaded {
		alias: capability.alias.clone(),
		kind: capability.kind,
		identity: capability.identity.clone(),
		digest: capability.digest.clone(),
		step,
	})
}
fn unloaded(alias: &str) -> ExposureUpdate {
	ExposureUpdate::Unload {
		alias: alias.into(),
	}
}
fn in_history() -> ExposureState {
	let mut state = ExposureState::default();
	state.decide_delivery(true, true);
	state
}
fn started(catalog: &[Capability], budgets: &DeferredBudgets) -> ExposureState {
	let mut state = in_history();
	state.advance(budgets, catalog).unwrap();
	state
}

#[test]
fn journal_intrinsics_append_once_after_offload_and_rebase_only_when_needed() {
	let budgets = budgets(4096, 1200, 1000);
	let mut catalog = vec![
		eager("reader", 100),
		capability("search", CapabilityKind::Tool, 600),
	];
	let mut state = started(&catalog, &budgets);
	let initial = state.head.clone();
	state.stage(loaded(&catalog[1], 1));
	state.advance_with_journal(&budgets, &catalog).unwrap();
	state.stage(unloaded("search"));
	let mut crossing = state.clone();
	catalog.push(Capability {
		mandatory: true,
		..capability("journal_read", CapabilityKind::Tool, 200)
	});
	let change = state.advance_with_journal(&budgets, &catalog).unwrap();
	assert!(!change.rebased);
	let entry = change.entry.unwrap();
	assert_eq!(entry.tools, ["journal_read"]);
	assert_eq!(entry.unavailable, ["search"]);
	assert_eq!(state.head, initial);
	let mut resumed: ExposureState =
		serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
	assert!(
		resumed
			.advance_with_journal(&budgets, &catalog)
			.unwrap()
			.entry
			.is_none()
	);
	assert_eq!(resumed.visible_set(&catalog).schema_bytes, 900);
	let mut handed = started(&catalog, &budgets);
	assert!(
		handed
			.advance_with_journal(&budgets, &catalog)
			.unwrap()
			.entry
			.is_none()
	);
	assert!(handed.head_view().unwrap().tools.contains("journal_read"));
	catalog[2].definition_bytes = 600;
	let change = crossing.advance_with_journal(&budgets, &catalog).unwrap();
	assert!(change.rebased);
	assert!(change.entry.is_none());
	assert_eq!(crossing.head_generation, 1);
	assert!(crossing.head_view().unwrap().tools.contains("journal_read"));
	assert!(!crossing.head_view().unwrap().tools.contains("search"));
}

#[test]
fn delivery_is_decided_once_and_never_by_an_unsupported_route() {
	let mut state = ExposureState::default();
	state.decide_delivery(false, true);
	assert_eq!(state.delivery, None);
	state.decide_delivery(true, true);
	assert!(state.in_history());
	state.decide_delivery(false, true);
	assert!(state.in_history(), "a later route change never flips a Run");
}

#[test]
fn a_run_with_model_turns_before_the_switch_stays_on_head_rebuild() {
	let mut state = ExposureState::default();
	state.decide_delivery(true, false);
	assert_eq!(state.delivery, Some(ExposureDelivery::HeadRebuild));
	state.decide_delivery(true, true);
	assert!(
		!state.in_history(),
		"the mode fixed at Run start never flips later"
	);
}

#[test]
fn a_load_keeps_the_head_and_appends_one_entry() {
	let catalog = [
		eager("base", 100),
		capability("search", CapabilityKind::Tool, 200),
		capability("notes", CapabilityKind::Skill, 300),
	];
	let budgets = budgets(4096, 1000, 1000);
	let mut state = started(&catalog, &budgets);
	let head = state.head.clone().unwrap();
	assert!(head.tools.contains("base") && !head.tools.contains("search"));
	assert!(
		head.index.contains("search"),
		"hidden capabilities are indexed"
	);

	state.stage(loaded(&catalog[1], 1));
	state.stage(loaded(&catalog[2], 1));
	let advance = state.advance(&budgets, &catalog).unwrap();
	assert!(!advance.rebased);
	let plan = advance.entry.unwrap();
	assert_eq!(plan.tools, ["search"]);
	assert_eq!(plan.skills, ["notes"]);
	assert_eq!(state.head.as_ref().unwrap(), &head, "the head is unchanged");
	let selection = select(&budgets, &catalog, &state).unwrap();
	assert!(selection.tools.contains("search"), "the call is allowed");
	// Entries make the definitions visible, so the visible set counts them.
	let visible = state.visible_set(&catalog);
	assert_eq!((visible.schema_bytes, visible.skill_bytes), (300, 300));
}

#[test]
fn unload_is_a_notice_and_reload_needs_no_definition() {
	let catalog = [
		eager("base", 100),
		capability("search", CapabilityKind::Tool, 200),
	];
	let budgets = budgets(4096, 1000, 1000);
	let mut state = started(&catalog, &budgets);
	state.stage(loaded(&catalog[1], 1));
	state.advance(&budgets, &catalog).unwrap();

	state.stage(unloaded("search"));
	let plan = state.advance(&budgets, &catalog).unwrap().entry.unwrap();
	assert_eq!(plan.unavailable, ["search"]);
	assert!(plan.tools.is_empty());
	assert!(
		!select(&budgets, &catalog, &state)
			.unwrap()
			.tools
			.contains("search")
	);
	assert_eq!(
		state.visible_set(&catalog).schema_bytes,
		300,
		"an unload frees no visible budget"
	);

	state.stage(loaded(&catalog[1], 3));
	let plan = state.advance(&budgets, &catalog).unwrap().entry.unwrap();
	assert_eq!(plan.available_again, ["search"]);
	assert!(plan.tools.is_empty() && plan.skills.is_empty());

	// An eager binding unloaded and loaded again shows the same way.
	state.stage(unloaded("base"));
	state.advance(&budgets, &catalog).unwrap();
	state.stage(loaded(&catalog[0], 5));
	let plan = state.advance(&budgets, &catalog).unwrap().entry.unwrap();
	assert_eq!(plan.available_again, ["base"]);
}

#[test]
fn a_definition_removed_by_a_head_rewrite_is_sent_again() {
	let catalog = [
		eager("base", 100),
		capability("search", CapabilityKind::Tool, 200),
	];
	let budgets = budgets(4096, 1000, 1000);
	let mut state = started(&catalog, &budgets);
	state.stage(loaded(&catalog[1], 1));
	state.advance(&budgets, &catalog).unwrap();
	state.stage(unloaded("search"));
	state.advance(&budgets, &catalog).unwrap();

	state.rewrite_head();
	assert_eq!(state.head_generation, 1);
	assert!(state.advance(&budgets, &catalog).unwrap().entry.is_none());
	let head = state.head.clone().unwrap();
	assert!(!head.tools.contains("search"), "the rewrite freed it");
	assert_eq!(state.visible_set(&catalog).schema_bytes, 100);

	state.stage(loaded(&catalog[1], 4));
	let plan = state.advance(&budgets, &catalog).unwrap().entry.unwrap();
	assert_eq!(plan.tools, ["search"]);
}

#[test]
fn a_rewrite_puts_every_loaded_capability_into_the_head() {
	let catalog = [
		eager("base", 100),
		capability("search", CapabilityKind::Tool, 200),
		capability("notes", CapabilityKind::Skill, 300),
	];
	let budgets = budgets(4096, 1000, 1000);
	let mut state = started(&catalog, &budgets);
	state.stage(loaded(&catalog[1], 1));
	state.stage(loaded(&catalog[2], 1));
	state.advance(&budgets, &catalog).unwrap();
	state.rewrite_head();
	state.advance(&budgets, &catalog).unwrap();
	let head = state.head.unwrap();
	assert!(head.tools.contains("search"));
	assert_eq!(head.skills, ["notes"]);
	assert!(state.appended.is_empty());
}

#[test]
fn a_load_over_the_visible_budget_rebases_the_head() {
	let catalog = [
		eager("base", 400),
		capability("one", CapabilityKind::Tool, 400),
		capability("two", CapabilityKind::Tool, 400),
		capability("big", CapabilityKind::Tool, 700),
	];
	let budgets = budgets(4096, 1200, 1000);
	let mut state = started(&catalog, &budgets);
	state.stage(loaded(&catalog[1], 1));
	assert!(state.advance(&budgets, &catalog).unwrap().entry.is_some());
	state.stage(unloaded("one"));
	state.advance(&budgets, &catalog).unwrap();

	// Visible: base, one = 800; `two` makes 1200, still within the budget.
	state.stage(loaded(&catalog[2], 3));
	assert!(!state.advance(&budgets, &catalog).unwrap().rebased);
	state.stage(unloaded("two"));
	state.advance(&budgets, &catalog).unwrap();
	// Visible 1200, exposure set 400: `big` fits only after a rebase.
	let load = load(
		&budgets,
		&catalog,
		&state.effective(),
		"big",
		"sha256:big",
		5,
	)
	.unwrap();
	assert_eq!(load["status"], "loaded");
	state.stage(loaded(&catalog[3], 5));
	let advance = state.advance(&budgets, &catalog).unwrap();
	assert!(advance.rebased && advance.entry.is_none());
	assert_eq!(state.head_generation, 1);
	assert!(state.appended.is_empty());
	let head = state.head.unwrap();
	assert!(head.tools.contains("big") && !head.tools.contains("one"));
}

#[test]
fn a_load_that_never_fits_is_refused_even_with_a_rebase() {
	let catalog = [
		eager("base", 400),
		capability("one", CapabilityKind::Tool, 400),
		capability("big", CapabilityKind::Tool, 900),
	];
	let budgets = budgets(4096, 1200, 1000);
	let mut state = started(&catalog, &budgets);
	state.stage(loaded(&catalog[1], 1));
	state.advance(&budgets, &catalog).unwrap();
	let refused = load(&budgets, &catalog, &state, "big", "sha256:big", 2).unwrap();
	assert_eq!(
		refused["refusal"]["knowledge"]["reason"],
		"capability_budget"
	);
}

#[test]
fn loading_and_unloading_in_one_step_leaves_no_trace() {
	let catalog = [
		eager("base", 100),
		capability("search", CapabilityKind::Tool, 200),
	];
	let budgets = budgets(4096, 1000, 1000);
	let mut state = started(&catalog, &budgets);
	state.stage(loaded(&catalog[1], 1));
	state.stage(unloaded("search"));
	assert!(state.advance(&budgets, &catalog).unwrap().entry.is_none());
	assert!(state.appended.is_empty());
}

#[test]
fn companions_are_defined_once() {
	let mut shell = capability("shell", CapabilityKind::Tool, 300);
	shell.companions = vec!["shell_poll".into()];
	shell.companion_bytes = vec![100];
	let catalog = [eager("base", 100), shell];
	let budgets = budgets(4096, 1000, 1000);
	let mut state = started(&catalog, &budgets);
	state.stage(loaded(&catalog[1], 1));
	let plan = state.advance(&budgets, &catalog).unwrap().entry.unwrap();
	assert_eq!(plan.tools, ["shell", "shell_poll"]);
}

#[test]
fn head_rebuild_runs_activate_without_entries() {
	let catalog = [
		eager("base", 100),
		capability("search", CapabilityKind::Tool, 200),
	];
	let budgets = budgets(4096, 1000, 1000);
	let mut state = ExposureState::default();
	state.stage(loaded(&catalog[1], 1));
	let advance = state.advance(&budgets, &catalog).unwrap();
	assert_eq!(advance, Advance::default());
	assert!(state.head.is_none() && state.appended.is_empty());
	assert_eq!(state.loaded.len(), 1);
	assert!(state.visible_generation().is_none());
}

#[test]
fn fallback_rebuilds_the_head_for_good() {
	let catalog = [eager("base", 100)];
	let budgets = budgets(4096, 1000, 1000);
	let mut state = started(&catalog, &budgets);
	state.fall_back();
	assert!(!state.in_history() && state.fallback);
	assert!(state.head_view().is_none() && state.visible_generation().is_none());
	state.decide_delivery(true, true);
	assert!(
		!state.in_history(),
		"a Run that fell back stays on head rebuild"
	);
}

#[test]
fn the_state_keeps_its_old_bytes_without_in_history_fields() {
	let mut state = ExposureState::default();
	assert_eq!(
		serde_json::to_value(&state).unwrap(),
		json!({"loaded": [], "unloaded_eager": []})
	);
	state.decide_delivery(true, true);
	let value = serde_json::to_value(&state).unwrap();
	assert_eq!(value["delivery"], "in_history");
	assert_eq!(
		serde_json::from_value::<ExposureState>(value).unwrap(),
		state
	);
}

#[test]
fn an_entry_renders_definitions_bodies_and_notices() {
	let entry = ExposureEntry {
		generation: 0,
		tools: vec![ToolSpec {
			name: "search".into(),
			description: "Search".into(),
			parameters: json!({"type": "object"}),
		}],
		skills: vec![EntrySkill {
			alias: "notes".into(),
			text: "\nSkill notes:\nBody\n".into(),
		}],
		withdrawn: vec!["old".into()],
		available_again: vec!["back".into()],
	};
	let text = entry.chat_text();
	assert!(text.starts_with("Capability update:"));
	assert!(text.contains(r#""name":"search""#) && text.contains("Skill notes:"));
	assert!(text.contains("old") && text.contains("back"));
	assert_eq!(text, entry.chat_text(), "the bytes are stable");
	let empty = ExposureEntry {
		tools: vec![],
		skills: vec![],
		withdrawn: vec![],
		available_again: vec![],
		..entry
	};
	assert!(empty.tools_text().is_empty() && empty.notice_text().is_empty());
}

fn wrapped(arguments: Value) -> ToolCall {
	ToolCall {
		id: "call-1".into(),
		name: CAPABILITY_CALL.into(),
		arguments,
	}
}

#[test]
fn capability_call_unwraps_into_the_aliased_call() {
	let mut call = wrapped(json!({"alias": "search", "arguments": {"q": "x"}}));
	assert!(unwrap_capability_call(&mut call));
	assert_eq!(
		(call.name.as_str(), &call.arguments),
		("search", &json!({"q": "x"}))
	);
	assert_eq!(call.id, "call-1");

	let mut stringly = wrapped(json!({"alias": "search", "arguments": "{\"q\":1}"}));
	assert!(unwrap_capability_call(&mut stringly));
	assert_eq!(stringly.arguments, json!({"q": 1}));

	let mut bare = wrapped(json!({"alias": "search"}));
	assert!(unwrap_capability_call(&mut bare));
	assert_eq!(bare.arguments, json!({}));
}

#[rstest]
#[case::no_alias(json!({"arguments": {}}))]
#[case::alias_not_text(json!({"alias": 3, "arguments": {}}))]
#[case::arguments_not_object(json!({"alias": "search", "arguments": [1]}))]
#[case::arguments_bad_text(json!({"alias": "search", "arguments": "nope"}))]
fn a_malformed_dispatch_stays_for_the_refusal(#[case] arguments: Value) {
	let mut call = wrapped(arguments.clone());
	assert!(!unwrap_capability_call(&mut call));
	assert_eq!(
		(call.name.as_str(), call.arguments),
		(CAPABILITY_CALL, arguments)
	);
}

#[test]
fn other_calls_are_not_unwrapped() {
	let mut call = ToolCall {
		id: "c".into(),
		name: "search".into(),
		arguments: json!({"alias": "x"}),
	};
	assert!(!unwrap_capability_call(&mut call));
	assert_eq!(call.name, "search");
	let spec = capability_call_spec();
	assert_eq!(spec.name, CAPABILITY_CALL);
	assert_eq!(spec.parameters["required"], json!(["alias", "arguments"]));
}

/// A provider-owned tool reaches the upstream only through the request's own
/// tool list, so loading or unloading one rewrites the head instead of
/// appending an Entry that could not enable or withdraw it (ADR 0188).
#[test]
fn a_provider_owned_load_or_unload_rewrites_the_head() {
	let catalog = [
		eager("base", 100),
		capability("search", CapabilityKind::Tool, 200),
		capability("provider_web_search", CapabilityKind::Tool, 200),
	];
	let budgets = budgets(4096, 1000, 1000);
	let provider_owned = |alias: &str| alias == "provider_web_search";
	let mut state = started(&catalog, &budgets);

	state.stage(loaded(&catalog[1], 1));
	assert!(!state.rebase_for_provider_tools(provider_owned));
	assert!(state.advance(&budgets, &catalog).unwrap().entry.is_some());

	let generation = state.head_generation;
	state.stage(loaded(&catalog[2], 2));
	assert!(state.rebase_for_provider_tools(provider_owned));
	let advance = state.advance(&budgets, &catalog).unwrap();
	assert!(advance.entry.is_none(), "no Entry advertises it");
	assert_eq!(state.head_generation, generation + 1);
	let head = state.head.clone().unwrap();
	assert!(head.tools.contains("provider_web_search"));
	assert!(head.tools.contains("search"), "earlier loads join the head");
	assert!(state.appended.is_empty());

	state.stage(unloaded("provider_web_search"));
	assert!(state.rebase_for_provider_tools(provider_owned));
	state.advance(&budgets, &catalog).unwrap();
	assert!(
		!state
			.head
			.as_ref()
			.unwrap()
			.tools
			.contains("provider_web_search")
	);

	let mut rebuild = ExposureState::default();
	rebuild.stage(loaded(&catalog[2], 1));
	assert!(
		!rebuild.rebase_for_provider_tools(provider_owned),
		"head rebuild already sends it"
	);
}

#[test]
fn third_call_and_reload_preserve_the_head_until_the_budget_crossing() {
	let catalog = [
		eager("base", 400),
		capability("one", CapabilityKind::Tool, 400),
		capability("two", CapabilityKind::Tool, 400),
		capability("big", CapabilityKind::Tool, 700),
	];
	let budgets = budgets(4096, 1200, 1000);
	let mut state = started(&catalog, &budgets);
	let head = state.head.clone();
	for (ordinal, update) in [
		loaded(&catalog[1], 1),
		unloaded("one"),
		loaded(&catalog[1], 3),
		unloaded("one"),
		loaded(&catalog[2], 5),
		unloaded("two"),
	]
	.into_iter()
	.enumerate()
	{
		state.stage(update);
		let delta = state.advance(&budgets, &catalog).unwrap();
		assert!(!delta.rebased);
		assert_eq!(state.head, head);
		assert!(delta.entry.is_some());
		if ordinal % 2 == 1 {
			assert_eq!(select(&budgets, &catalog, &state).unwrap().tools.len(), 1);
		}
	}
	state.stage(loaded(&catalog[3], 7));
	assert!(state.advance(&budgets, &catalog).unwrap().rebased);
	assert_eq!(state.head_generation, 1);
}
