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

#[rstest::rstest]
fn policy_management_routes_publish_authenticated_typed_contracts() {
	let document =
		serde_json::to_value(aidash_server::config::openapi::openapi().unwrap()).unwrap();
	for (path, method) in [
		("/api/authorization/{tenant}", "get"),
		("/api/authorization/{tenant}", "post"),
		("/api/authorization/{tenant}/evaluate", "post"),
		("/api/authorization/{tenant}/simulate", "post"),
		("/api/authorization/{tenant}/revisions", "get"),
		("/api/authorization/{tenant}/decisions", "get"),
		("/api/authorization/{tenant}/credentials", "get"),
		("/api/authorization/{tenant}/credentials", "post"),
		("/api/authorization/{tenant}/catalog", "get"),
		("/api/authorization/{tenant}/catalog", "post"),
		("/api/authorization/{tenant}/catalog/approvals", "post"),
		("/api/authorization/{tenant}/catalog/review", "get"),
		("/api/authorization/{tenant}/catalog/review", "post"),
		("/api/authorization/{tenant}/catalog/impact", "get"),
		("/api/authorization/{tenant}/catalog/requests", "post"),
		(
			"/api/authorization/{tenant}/catalog/requests/{id}/withdraw",
			"post",
		),
		(
			"/api/authorization/{tenant}/catalog/requests/{id}/decline",
			"post",
		),
		("/api/authorization/{tenant}/catalog/requests/mine", "get"),
		(
			"/api/authorization/{tenant}/catalog/requests/pending",
			"get",
		),
		(
			"/api/authorization/{tenant}/credentials/{id}/revoke",
			"post",
		),
	] {
		let operation = &document["paths"][path][method];
		assert!(operation.is_object(), "missing {method} {path}");
		assert_eq!(operation["security"], json!([{"bearer_auth":[]}]));
		assert!(operation["responses"]["200"]["content"]["application/json"]["schema"].is_object());
	}
	assert!(document["components"]["schemas"]["PolicyBundle"].is_object());
	let condition = &document["components"]["schemas"]["Condition"];
	assert!(condition.is_object());
	assert!(
		condition
			.to_string()
			.contains("#/components/schemas/Condition"),
		"recursive conditions must retain their type"
	);
}

#[rstest::rstest]
fn invitation_holder_endpoints_publish_typed_contracts() {
	let document =
		serde_json::to_value(aidash_server::config::openapi::openapi().unwrap()).unwrap();
	for path in ["/auth/invitations/inspect", "/auth/invitations/redeem"] {
		let operation = &document["paths"][path]["post"];
		assert!(
			operation["requestBody"]["content"]["application/json"]["schema"].is_object(),
			"{path}"
		);
		assert!(
			operation["responses"]["200"]["content"]["application/json"]["schema"].is_object(),
			"{path}"
		);
	}
}

#[rstest::rstest]
fn invitation_approval_notifications_publish_an_authenticated_typed_contract() {
	let document =
		serde_json::to_value(aidash_server::config::openapi::openapi().unwrap()).unwrap();
	let operation = &document["paths"]["/api/tenants/{tenant}/invitation-approvals"]["get"];
	assert_eq!(operation["security"], json!([{"bearer_auth": []}]));
	assert!(operation["responses"]["200"]["content"]["application/json"]["schema"].is_object());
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
