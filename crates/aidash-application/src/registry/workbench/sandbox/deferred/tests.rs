use super::*;
use aidash_domain::{
	agent_result::AgentResult, capabilities::faults::PodFault, tool::KnowledgeRefusal,
};

fn snapshot() -> BindingSnapshot {
	let mut agent = crate::test_support::agent("agent");
	agent.config["exposure"] = json!({"version":"deferred@1"});
	crate::test_support::resolve("aidash://local", &agent, false, vec![])
}
fn binding<'a>(snapshot: &'a BindingSnapshot, alias: &str) -> &'a ResolvedBinding {
	snapshot
		.bindings
		.iter()
		.find(|binding| binding.alias.as_deref() == Some(alias))
		.unwrap()
}
fn call(name: &str, arguments: Value) -> ToolCall {
	ToolCall {
		id: "call".into(),
		name: name.into(),
		arguments,
	}
}

fn rejected(fault: PodFault) -> Value {
	json!(AgentResult::rejected(&fault))
}

#[test]
fn exposure_tools_are_evaluated_and_staged_while_other_calls_follow_their_request() {
	// Arrange
	let snapshot = snapshot();
	let deferred = Deferred::new(&snapshot, None).unwrap();

	let mut state = ExposureState::default();
	let evaluate = |name: &str, arguments: Value, state: &mut ExposureState| {
		deferred
			.evaluate(
				Some(binding(&snapshot, name)),
				&call(name, arguments),
				state,
				0,
				&|_, _| true,
			)
			.unwrap()
			.map(|evaluated| match evaluated {
				Evaluated::Result(output) => output,
				Evaluated::NoRoom => panic!("an unlimited session always has room"),
			})
	};
	// Act / Assert: an unadvertised capability is answered, not simulated.
	let mut not_loaded = rejected(PodFault::CapabilityNotLoaded {
		alias: "thread_observe".into(),
	});
	// The refusal offers the tool that loads it.
	not_loaded["error"]["available"] = json!(["capability_load"]);
	assert_eq!(
		evaluate("thread_observe", json!({}), &mut state),
		Some(not_loaded)
	);
	assert_eq!(
		evaluate(
			"capability_load",
			json!({"alias":"thread_observe","digest":"stale"}),
			&mut state
		),
		Some(json!(AgentResult::rejected(
			&KnowledgeRefusal::CapabilityChanged
		)))
	);
	assert!(state.is_empty());
	let loaded = evaluate(
		"capability_load",
		json!({"alias":"thread_observe"}),
		&mut state,
	)
	.unwrap();
	assert_eq!(loaded["status"], "loaded");
	assert_eq!(state.pending.len(), 1);
	assert_eq!(
		evaluate(
			"capability_search",
			json!({"query":"thread_observe"}),
			&mut state
		)
		.unwrap()["results"][0]["loaded"],
		true
	);
	state.activate();
	assert_eq!(evaluate("thread_observe", json!({}), &mut state), None);
	let (text, tools) = deferred.request(&snapshot, &state).unwrap();
	assert!(tools.iter().any(|tool| tool.name == "thread_observe"));
	assert!(!text.contains("thread_observe [tool]"));
}

#[test]
fn descriptions_and_search_pages_are_fitted_before_the_session_retains_them() {
	// Arrange: the next test request carries at most `limit` result bytes.
	let snapshot = snapshot();
	let deferred = Deferred::new(&snapshot, None).unwrap();
	let evaluate = |name: &str, arguments: Value, limit: usize| {
		let fits = |result: &Value, reserve: usize| result.to_string().len() + reserve <= limit;
		deferred
			.evaluate(
				Some(binding(&snapshot, name)),
				&call(name, arguments),
				&mut ExposureState::default(),
				0,
				&fits,
			)
			.unwrap()
			.unwrap()
	};
	let result = |evaluated| match evaluated {
		Evaluated::Result(output) => output,
		Evaluated::NoRoom => panic!("expected a retained result"),
	};
	let describe = |limit| {
		evaluate(
			"capability_describe",
			json!({"alias":"thread_observe"}),
			limit,
		)
	};
	let whole = result(describe(usize::MAX));
	let bytes = whole["bytes"].as_u64().unwrap() as usize;
	let needed = whole.to_string().len() + bytes;
	// Act / Assert: a description is kept only with room for its later Load.
	assert_eq!(result(describe(needed)), whole);
	let omitted = result(describe(needed - 1));
	assert!(omitted.get("detail").is_none(), "{omitted}");
	assert_eq!(omitted["deferred"], true);
	assert_eq!(
		(&omitted["alias"], &omitted["bytes"]),
		(&whole["alias"], &whole["bytes"])
	);
	// Not even the omitted description fits: nothing is retained.
	assert_eq!(describe(omitted.to_string().len() - 1), Evaluated::NoRoom);
	// A search page keeps only its leading results that fit.
	let page = result(evaluate("capability_search", json!({}), usize::MAX));
	let results = page["results"].as_array().unwrap();
	assert!(results.len() > 1);
	let first = crate::execution::capability_search_result(&page, 0, 1);
	let cut = result(evaluate(
		"capability_search",
		json!({}),
		first.to_string().len(),
	));
	assert_eq!(cut, first);
	assert_eq!(cut["next_cursor"], "1");
	let empty = crate::execution::capability_search_result(&page, 0, 0);
	// With digest-free listings a single row can be smaller than the deferral notice.
	let minimum = empty.to_string().len().min(first.to_string().len());
	assert_eq!(
		evaluate("capability_search", json!({}), minimum - 1),
		Evaluated::NoRoom
	);
	if minimum == empty.to_string().len() {
		assert_eq!(
			result(evaluate("capability_search", json!({}), minimum)),
			empty
		);
	}
}

#[test]
fn replay_uses_only_results_the_session_evaluated() {
	// Arrange
	let update = |alias: &str| json!({"load":{"alias":alias,"kind":"tool","identity":{"registry":{"registry_deployment":"aidash://local","id":alias,"version":"1.0.0"}},"digest":"d","step":0}});
	let conversation = [
		json!({"role":"user","content":"start"}),
		json!({"role":"tool","content":{"outcome":EVALUATED,"result":{"exposure_update":update("evaluated")}}}),
		json!({"role":"tool","content":{"outcome":"simulated","fixture":{"response":{"exposure_update":update("fixture")}}}}),
		json!({"role":"tool","content":{"outcome":EVALUATED,"result":{"exposure_update":update("again")}}}),
	];
	// Act
	let public = model_conversation(&conversation);
	assert!(
		public[1]["content"]["result"]
			.get("exposure_update")
			.is_none()
	);
	let state = replayed(&conversation).unwrap();
	// Assert
	assert_eq!(
		state
			.loaded
			.iter()
			.map(|loaded| loaded.alias.as_str())
			.collect::<Vec<_>>(),
		["evaluated", "again"]
	);
	assert!(state.pending.is_empty());

	// Pre-0138 sessions that called retired `capability_unload` remain continuable:
	// unloading a previously loaded dynamic alias removes it from `loaded`, while
	// unloading an eager/untracked alias is a no-op; unknown variants still error.
	let with_historical_unloads = [
		json!({"role":"tool","content":{"outcome":EVALUATED,"result":{"exposure_update":update("evaluated")}}}),
		json!({"role":"tool","content":{"outcome":EVALUATED,"result":{"exposure_update":update("kept")}}}),
		json!({"role":"tool","content":{"outcome":EVALUATED,"result":{"exposure_update":{"unload":{"alias":"evaluated"}}}}}),
		json!({"role":"tool","content":{"outcome":EVALUATED,"result":{"exposure_update":{"unload":{"alias":"eager_tool"}}}}}),
	];
	let replayed_after_unload = replayed(&with_historical_unloads).unwrap();
	assert_eq!(
		replayed_after_unload
			.loaded
			.iter()
			.map(|loaded| loaded.alias.as_str())
			.collect::<Vec<_>>(),
		["kept"]
	);

	let bogus = [
		json!({"role":"tool","content":{"outcome":EVALUATED,"result":{"exposure_update":{"bogus":{"alias":"x"}}}}}),
	];
	assert!(replayed(&bogus).is_err());
}

#[test]
fn plugin_skills_are_discoverable_in_a_deferred_draft() {
	let plugin = crate::test_support::stored_plugin("acme-tools", &[("lint", "Lint it.")]);
	let mut agent = crate::test_support::agent("agent");
	agent.config["exposure"] = json!({"version":"deferred@1"});
	agent.config["agent_plugins"] = json!([crate::test_support::plugin_reference(&plugin)]);
	let snapshot = crate::test_support::resolve_with_plugins(
		"aidash://local",
		&agent,
		false,
		vec![],
		vec![plugin],
	);
	let deferred = Deferred::new(&snapshot, None).unwrap();

	let (resident, _) = deferred
		.request(&snapshot, &ExposureState::default())
		.unwrap();

	assert!(resident.contains("Does lint."), "{resident}");
}
