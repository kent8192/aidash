use serde_json::json;

#[rstest::rstest]
fn tenant_cache_diagnostics_publish_all_filters_and_the_redacted_response() {
	let document =
		serde_json::to_value(aidash_server::config::openapi::openapi().unwrap()).unwrap();
	let operation = &document["paths"]["/api/tenants/{tenant}/cache-diagnostics"]["get"];
	assert_eq!(operation["security"], json!([{"bearer_auth": []}]));
	let mut names: Vec<_> = operation["parameters"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|p| p["in"] == "query")
		.map(|p| p["name"].as_str().unwrap())
		.collect();
	names.sort_unstable();
	assert_eq!(
		names,
		[
			"agent", "from", "model", "purpose", "run", "through", "version"
		]
	);
	assert_eq!(
		operation["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
		"#/components/schemas/NativeCacheReport"
	);
	let schemas = &document["components"]["schemas"];
	for key in ["overall", "by_agent", "by_model", "by_purpose", "by_run"] {
		assert!(schemas["NativeCacheReport"]["properties"][key].is_object());
	}
	for key in ["hit", "previous_input", "reuse", "preservation", "coverage"] {
		assert!(schemas["NativeCacheBreakdown"]["properties"][key].is_object());
	}
	for key in [
		"digest",
		"snapshot",
		"body",
		"instructions",
		"previous",
		"previous_input_tokens",
		"features",
	] {
		assert!(schemas["NativeCacheBreakdown"]["properties"][key].is_null());
	}
}

/// The published contract of a completion report keeps both tags of an entry
/// about files, and accepts what the Home really sends.
#[rstest::rstest]
fn a_completion_report_entry_is_published_with_every_tag_it_is_sent_with() {
	use aidash_domain::agent_result::{CompletionNotice, PodNotice};
	// Arrange
	let document =
		serde_json::to_value(aidash_server::config::openapi::openapi().unwrap()).unwrap();
	let validator = jsonschema::validator_for(&json!({
		"$ref": "#/components/schemas/CompletionNotice",
		"components": document["components"],
	}))
	.unwrap();
	let child = uuid::Uuid::now_v7();
	let files = [
		PodNotice::NotFolded {
			paths: vec!["target/a".into()],
			more: 2,
		},
		PodNotice::FoldConflicts {
			child,
			conflicts: vec!["a.txt: changed by both".into()],
		},
		PodNotice::ChildWithheld {
			child,
			reason: "its Layer vanished".into(),
		},
	];
	let own = [
		CompletionNotice::CouldNot {
			reason: "no access".into(),
		},
		CompletionNotice::Abandoned {
			titles: vec!["Write tests".into()],
			more: 0,
		},
	];
	// Act and assert: an entry passes as it is sent, and without a tag it does not.
	for (notice, tags) in files
		.into_iter()
		.map(|pod| (CompletionNotice::Files(pod), &["report", "pod"][..]))
		.chain(own.into_iter().map(|notice| (notice, &["report"][..])))
	{
		let sent = serde_json::to_value(&notice).unwrap();
		assert!(validator.is_valid(&sent), "{sent}");
		for tag in tags {
			let mut broken = sent.clone();
			broken.as_object_mut().unwrap().remove(*tag).unwrap();
			assert!(!validator.is_valid(&broken), "without {tag}: {broken}");
		}
	}
}
