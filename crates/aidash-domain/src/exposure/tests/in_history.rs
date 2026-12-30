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
fn in_history() -> ExposureState {
	let mut state = ExposureState::default();
	state.decide_delivery(true, true);
	state
}
fn started(catalog: &[Capability]) -> ExposureState {
	let mut state = in_history();
	state.advance(catalog);
	state
}

#[test]
fn journal_intrinsics_append_once_after_offload_without_rebasing() {
	let mut catalog = vec![
		eager("reader", 100),
		capability("search", CapabilityKind::Tool, 600),
	];
	let mut state = started(&catalog);
	let initial = state.head.clone();
	state.stage(loaded(&catalog[1], 1));
	state.advance_with_journal(&catalog).unwrap();
	catalog.push(Capability {
		mandatory: true,
		..capability("journal_read", CapabilityKind::Tool, 2_000)
	});
	let change = state.advance_with_journal(&catalog).unwrap();
	assert!(!change.rebased);
	let entry = change.entry.unwrap();
	assert_eq!(entry.tools, ["journal_read"]);
	assert_eq!(state.head, initial);
	let mut resumed: ExposureState =
		serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
	assert!(
		resumed
			.advance_with_journal(&catalog)
			.unwrap()
			.entry
			.is_none()
	);
	assert_eq!(resumed.visible_set(&catalog).schema_bytes, 2_700);
	let mut handed = started(&catalog);
	assert!(
		handed
			.advance_with_journal(&catalog)
			.unwrap()
			.entry
			.is_none()
	);
	assert!(handed.head_view().unwrap().tools.contains("journal_read"));
}

#[test]
fn mandatory_coordination_tool_changes_rebase_the_head() {
	let mut work_return = Capability {
		mandatory: true,
		..capability("work_return", CapabilityKind::Tool, 600)
	};
	let mut catalog = vec![
		eager("base", 100),
		work_return.clone(),
		capability("search", CapabilityKind::Tool, 200),
	];
	let mut state = started(&catalog);
	state.stage(loaded(&catalog[2], 1));
	let first = state.advance(&catalog);
	assert!(!first.rebased && first.entry.is_some());
	assert_eq!(state.head_generation, 0);

	// Topology Migration changes work_return's projected schema digest (e.g., adds request_id).
	work_return.digest = "sha256:work_return_v2".into();
	catalog[1] = work_return;
	let changed = state.advance(&catalog);
	assert!(changed.rebased && changed.entry.is_none());
	assert_eq!(state.head_generation, 1);
	assert!(state.appended.is_empty());
	assert!(state.head_view().unwrap().tools.contains("search"));
	assert!(
		state
			.head_view()
			.unwrap()
			.exposed
			.contains(&("work_return".into(), "sha256:work_return_v2".into()))
	);

	// Topology Migration adds `pass` to the Participant.
	catalog.push(Capability {
		mandatory: true,
		..capability("pass", CapabilityKind::Tool, 300)
	});
	let added = state.advance(&catalog);
	assert!(added.rebased && added.entry.is_none());
	assert_eq!(state.head_generation, 2);
	assert!(state.head_view().unwrap().tools.contains("pass"));

	// Topology Migration removes `pass` from the Participant.
	catalog.pop();
	let removed = state.advance(&catalog);
	assert!(removed.rebased && removed.entry.is_none());
	assert_eq!(state.head_generation, 3);
	assert!(!state.head_view().unwrap().tools.contains("pass"));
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
	let mut state = started(&catalog);
	let head = state.head.clone().unwrap();
	assert!(head.tools.contains("base") && !head.tools.contains("search"));
	assert!(
		head.index.contains("search"),
		"hidden capabilities are indexed"
	);

	state.stage(loaded(&catalog[1], 1));
	state.stage(loaded(&catalog[2], 1));
	let advance = state.advance(&catalog);
	assert!(!advance.rebased);
	let plan = advance.entry.unwrap();
	assert_eq!(plan.tools, ["search"]);
	assert_eq!(plan.skills, ["notes"]);
	assert_eq!(state.head.as_ref().unwrap(), &head, "the head is unchanged");
	let selection = select(&catalog, &state);
	assert!(selection.tools.contains("search"), "the call is allowed");
	let visible = state.visible_set(&catalog);
	assert_eq!((visible.schema_bytes, visible.skill_bytes), (300, 300));
}

#[test]
fn a_definition_evicted_by_overflow_recovery_is_sent_again_on_reload() {
	let catalog = [
		eager("base", 100),
		capability("search", CapabilityKind::Tool, 200),
	];
	let mut state = started(&catalog);
	state.stage(loaded(&catalog[1], 1));
	state.advance(&catalog);

	assert_eq!(state.evict_loaded(1), 1);
	assert_eq!(state.head_generation, 1);
	assert!(state.advance(&catalog).entry.is_none());
	let head = state.head.clone().unwrap();
	assert!(!head.tools.contains("search"), "the rewrite freed it");
	assert_eq!(state.visible_set(&catalog).schema_bytes, 100);

	state.stage(loaded(&catalog[1], 4));
	let plan = state.advance(&catalog).entry.unwrap();
	assert_eq!(plan.tools, ["search"]);
}

#[test]
fn a_rewrite_puts_every_loaded_capability_into_the_head() {
	let catalog = [
		eager("base", 100),
		capability("search", CapabilityKind::Tool, 200),
		capability("notes", CapabilityKind::Skill, 300),
	];
	let mut state = started(&catalog);
	state.stage(loaded(&catalog[1], 1));
	state.stage(loaded(&catalog[2], 1));
	state.advance(&catalog);
	state.rewrite_head();
	state.advance(&catalog);
	let head = state.head.unwrap();
	assert!(head.tools.contains("search"));
	assert_eq!(head.skills, ["notes"]);
	assert!(state.appended.is_empty());
}

#[test]
fn companions_are_defined_once() {
	let mut shell = capability("shell", CapabilityKind::Tool, 300);
	shell.companions = vec!["shell_poll".into()];
	shell.companion_bytes = vec![100];
	let catalog = [eager("base", 100), shell];
	let mut state = started(&catalog);
	state.stage(loaded(&catalog[1], 1));
	let plan = state.advance(&catalog).entry.unwrap();
	assert_eq!(plan.tools, ["shell", "shell_poll"]);
}

#[test]
fn head_rebuild_runs_activate_without_entries() {
	let catalog = [
		eager("base", 100),
		capability("search", CapabilityKind::Tool, 200),
	];
	let mut state = ExposureState::default();
	state.stage(loaded(&catalog[1], 1));
	let advance = state.advance(&catalog);
	assert_eq!(advance, Advance::default());
	assert!(state.head.is_none() && state.appended.is_empty());
	assert_eq!(state.loaded.len(), 1);
	assert!(state.visible_generation().is_none());
}

#[test]
fn fallback_rebuilds_the_head_for_good() {
	let catalog = [eager("base", 100)];
	let mut state = started(&catalog);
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
fn the_state_keeps_its_compact_bytes_without_in_history_fields() {
	let mut state = ExposureState::default();
	assert_eq!(serde_json::to_value(&state).unwrap(), json!({"loaded": []}));
	state.decide_delivery(true, true);
	let value = serde_json::to_value(&state).unwrap();
	assert_eq!(value["delivery"], "in_history");
	assert_eq!(
		serde_json::from_value::<ExposureState>(value).unwrap(),
		state
	);
}

#[test]
fn an_entry_renders_definitions_and_skill_bodies() {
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
	};
	let text = entry.chat_text();
	assert!(text.starts_with("Capability update:"));
	assert!(text.contains(r#""name":"search""#) && text.contains("Skill notes:"));
	assert_eq!(text, entry.chat_text(), "the bytes are stable");
	let empty = ExposureEntry {
		tools: vec![],
		skills: vec![],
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
/// tool list, so loading one rewrites the head instead of appending an Entry
/// that could not enable it (ADR 0188).
#[test]
fn a_provider_owned_load_rewrites_the_head() {
	let catalog = [
		eager("base", 100),
		capability("search", CapabilityKind::Tool, 200),
		capability("provider_web_search", CapabilityKind::Tool, 200),
	];
	let provider_owned = |alias: &str| alias == "provider_web_search";
	let mut state = started(&catalog);

	state.stage(loaded(&catalog[1], 1));
	assert!(!state.rebase_for_provider_tools(provider_owned));
	assert!(state.advance(&catalog).entry.is_some());

	let generation = state.head_generation;
	state.stage(loaded(&catalog[2], 2));
	assert!(state.rebase_for_provider_tools(provider_owned));
	let advance = state.advance(&catalog);
	assert!(advance.entry.is_none(), "no Entry advertises it");
	assert_eq!(state.head_generation, generation + 1);
	let head = state.head.clone().unwrap();
	assert!(head.tools.contains("provider_web_search"));
	assert!(head.tools.contains("search"), "earlier loads join the head");
	assert!(state.appended.is_empty());

	let mut rebuild = ExposureState::default();
	rebuild.stage(loaded(&catalog[2], 1));
	assert!(
		!rebuild.rebase_for_provider_tools(provider_owned),
		"head rebuild already sends it"
	);
}

#[test]
fn repeated_loads_preserve_the_head_without_budget_rebases() {
	let catalog = [
		eager("base", 400),
		capability("one", CapabilityKind::Tool, 4_000),
		capability("two", CapabilityKind::Tool, 4_000),
		capability("big", CapabilityKind::Tool, 12_000),
	];
	let mut state = started(&catalog);
	let head = state.head.clone();
	for (step, item) in catalog.iter().skip(1).enumerate() {
		state.stage(loaded(item, i32::try_from(step + 1).unwrap()));
		let delta = state.advance(&catalog);
		assert!(!delta.rebased);
		assert_eq!(state.head, head);
		assert!(delta.entry.is_some());
	}
	assert_eq!(state.head_generation, 0);
	assert_eq!(select(&catalog, &state).tools.len(), 4);
}

#[test]
fn eager_intrinsic_conductor_binding_does_not_rebase_unchanged_advances() {
	// Mirrors a deferred Conductor whose `queue_wave_read` is bound explicitly Eager
	// (mandatory = false) even though `is_intrinsic("queue_wave_read")` is true.
	let mut catalog = vec![
		Capability {
			mandatory: true,
			..capability("capability_describe", CapabilityKind::Tool, 200)
		},
		Capability {
			mandatory: true,
			..capability("capability_load", CapabilityKind::Tool, 200)
		},
		Capability {
			mandatory: true,
			..capability("capability_search", CapabilityKind::Tool, 200)
		},
		Capability {
			mandatory: true,
			..capability("thread_read", CapabilityKind::Tool, 200)
		},
		eager("queue_wave_read", 300),
		capability("topology_apply", CapabilityKind::Tool, 400),
	];
	let mut state = started(&catalog);
	let initial_head = state.head.clone();
	assert!(state.head_view().unwrap().tools.contains("queue_wave_read"));

	// Two successive unchanged advances must NOT rebase.
	for _ in 0..2 {
		let unchanged = state.advance(&catalog);
		assert!(
			!unchanged.rebased,
			"eager queue_wave_read must not trigger rebase"
		);
		assert!(unchanged.entry.is_none());
		assert_eq!(state.head_generation, 0);
		assert_eq!(state.head, initial_head);
	}

	// Changing a Mandatory tool digest causes exactly one rebase.
	catalog[3].digest = "sha256:thread_read_v2".into();
	let updated = state.advance(&catalog);
	assert!(updated.rebased);
	assert_eq!(state.head_generation, 1);
	let steady = state.advance(&catalog);
	assert!(!steady.rebased);
	assert_eq!(state.head_generation, 1);

	// Incremental Journal Query addition stays in-history without rebasing.
	catalog.push(Capability {
		mandatory: true,
		..capability("journal_read", CapabilityKind::Tool, 300)
	});
	let journal = state.advance_with_journal(&catalog).unwrap();
	assert!(!journal.rebased);
	assert_eq!(journal.entry.unwrap().tools, ["journal_read"]);
	assert_eq!(state.head_generation, 1);

	// A pre-0138 HeadSnapshot still listing retired `capability_unload` rebases once, then stabilizes.
	let mut legacy_state = state.clone();
	legacy_state
		.head
		.as_mut()
		.unwrap()
		.tools
		.insert("capability_unload".into());
	let migrated = legacy_state.advance(&catalog);
	assert!(migrated.rebased);
	assert!(
		!legacy_state
			.head_view()
			.unwrap()
			.tools
			.contains("capability_unload")
	);
	assert!(!legacy_state.advance(&catalog).rebased);
}

#[test]
fn stable_eager_lifecycle_tool_with_folded_companions_does_not_rebase_until_companion_changes() {
	let mut shell = eager("shell", 400);
	shell.companions = vec!["shell_poll".into(), "shell_cancel".into()];
	shell.companion_bytes = vec![120, 100];
	let mut catalog = vec![
		Capability {
			mandatory: true,
			..capability("thread_read", CapabilityKind::Tool, 200)
		},
		shell,
	];
	let mut state = started(&catalog);
	assert!(state.head_view().unwrap().tools.contains("shell"));
	assert!(state.head_view().unwrap().tools.contains("shell_poll"));
	assert!(state.head_view().unwrap().tools.contains("shell_cancel"));

	// Two consecutive unchanged Advances must NOT rebase for folded companions.
	for _ in 0..2 {
		let unchanged = state.advance(&catalog);
		assert!(
			!unchanged.rebased,
			"folded lifecycle companions must not trigger Head Rebase"
		);
		assert!(unchanged.entry.is_none());
		assert_eq!(state.head_generation, 0);
	}

	// Removing a lifecycle companion triggers exactly one Head Rebase.
	catalog[1].companions.retain(|name| name != "shell_cancel");
	catalog[1].companion_bytes.pop();
	let removed = state.advance(&catalog);
	assert!(removed.rebased);
	assert_eq!(state.head_generation, 1);
	assert!(!state.head_view().unwrap().tools.contains("shell_cancel"));
	assert!(state.head_view().unwrap().tools.contains("shell_poll"));
	assert!(!state.advance(&catalog).rebased);
	assert_eq!(state.head_generation, 1);
}
