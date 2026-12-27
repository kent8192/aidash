use crate::config::openapi::openapi;
use rstest::{fixture, rstest};
use serde_json::{Value, json, to_value};
use std::collections::BTreeSet;

#[fixture]
fn document() -> Value {
	to_value(openapi().expect("valid endpoint contracts")).expect("serializable document")
}

#[rstest]
fn openapi_describes_authenticated_management_routes_and_streams(document: Value) {
	assert!(document["components"]["schemas"]["Policy"]["properties"]["actions"].is_object());
	assert!(
		document["components"]["schemas"]["GenerationPolicy"]["properties"]["spec"].is_object()
	);
	let paths = document["paths"].as_object().unwrap();
	for (path, method) in [
		("/api/marketplace/packages", "get"),
		("/api/marketplace/packages/{key}", "get"),
		("/api/marketplace/packages", "post"),
		("/api/marketplace/sources", "get"),
		("/api/marketplace/packages/{key}/install", "post"),
		("/api/marketplace/packages/{key}/recall", "post"),
		("/api/marketplace/packages/{key}/audience", "put"),
		("/api/marketplace/packages/{key}/consents/{tenant}", "put"),
		("/api/marketplace/packages/{key}/consents/{tenant}", "get"),
		("/api/marketplace/installations", "get"),
		("/api/marketplace/installations/{id}", "get"),
		("/api/marketplace/installations/{id}", "post"),
		("/api/marketplace/installations/{id}/activation", "post"),
		("/api/marketplace/administration", "get"),
		("/api/marketplace/publication-access", "post"),
		("/api/threads", "post"),
		("/api/threads/{id}/topology", "get"),
		("/api/threads/{id}/topology/history", "get"),
		("/api/threads/{id}/topology/requests", "post"),
		("/api/threads/{id}/queues/{queue}/limit", "put"),
		("/api/nodes/{node}/kanban", "get"),
		("/api/tenants/{tenant}/conductor-model", "get"),
		("/api/tenants/{tenant}/conductor-model", "put"),
		("/api/threads/{id}/channel-messages", "post"),
		("/api/threads/{id}/message-history", "get"),
		("/api/threads/{id}/attachments", "post"),
		("/api/threads/{id}/attachments/{attachment_id}", "get"),
		("/api/providers/openrouter/models", "get"),
		("/api/agents/personal", "post"),
		("/api/workbench/drafts", "post"),
		("/api/workbench/drafts/{id}", "put"),
		("/api/workbench/drafts/{id}/register", "post"),
		("/api/workbench/drafts/{id}/tests", "post"),
		("/api/workbench/versions/{id}/{version}", "get"),
		("/api/workbench/versions/{id}/{version}/report", "get"),
		("/api/registry/mcp-tool-hint", "post"),
		("/api/skills/import", "post"),
		("/api/agent-plugins/import", "post"),
		("/api/tasks", "get"),
		("/api/tasks/{id}/remote-grants", "post"),
		("/api/tasks/{id}/remote-grants/{grant}/revoke", "post"),
		("/api/authorization/{tenant}/peer-mappings", "get"),
		("/api/authorization/{tenant}/peer-mappings", "post"),
		("/api/authorization/{tenant}/peer-mapping-history", "get"),
		("/api/tasks/{task}/remote-executions", "get"),
		("/api/tasks/{task}/remote-grants/{id}/messages", "post"),
	] {
		assert!(
			document["paths"][path][method].is_object(),
			"{method} {path}"
		);
	}
	for retired in [
		"/api/federation/graph",
		"/api/federation/graph/peers",
		"/federation/v0.1/scoped/graph",
		// Posting goes through channel-messages only (#1406).
		"/api/threads/{id}/messages",
	] {
		assert!(!paths.contains_key(retired), "{retired}");
	}
	let mut operation_ids = BTreeSet::new();
	for (path, operations) in paths {
		// Public browser endpoints that publish a typed contract: desktop
		// sign-in, and an Invitation holder opening or redeeming a link.
		// A Duty webhook authenticates by its signature (#1011).
		let public = path.starts_with("/auth/desktop/")
			|| path.starts_with("/auth/invitations/")
			|| path.starts_with("/hooks/duties/");
		assert!(
			path.starts_with("/api/") || path.starts_with("/federation/v0.1/") || public,
			"{path}"
		);
		for operation in operations.as_object().unwrap().values() {
			let id = operation["operationId"].as_str().expect("named operation");
			assert!(operation_ids.insert(id), "duplicate operation {id}");
			if public {
				assert_eq!(operation["security"], json!([{}]), "{path}");
			} else {
				assert_eq!(operation["security"][0]["bearer_auth"], json!([]));
			}
		}
	}
	assert!(document["paths"]["/api/events/stream"]["get"]["responses"]["200"]["content"]["text/event-stream"].is_object());
	assert!(document["components"]["schemas"]["StateResponse"]["properties"]["tasks"].is_object());
	assert_eq!(
		document["components"]["schemas"]["Request_Search"]["additionalProperties"],
		false
	);
}

#[rstest]
fn openapi_distinguishes_input_defaults_from_serialized_responses(document: Value) {
	let schemas = &document["components"]["schemas"];
	// Control answers without content, because stopping a Run does not depend on
	// being able to read it.
	assert_eq!(
		document["paths"]["/api/executions/{id}/control"]["post"]["responses"]["200"]["content"]["application/json"]
			["schema"],
		json!({"$ref":"#/components/schemas/RunManagement"})
	);
	// Run reads return the restricted inspection. Advertising the stored Run would
	// publish source payloads and private execution state in the generated client
	// contract even though HTTP serialization omits them.
	assert_eq!(
		document["paths"]["/api/executions/{id}"]["get"]["responses"]["200"]["content"]["application/json"]
			["schema"],
		json!({"$ref":"#/components/schemas/RunDetails"})
	);
	let details = &schemas["RunDetails"];
	for next in ["next_stints_after", "next_model_calls_after"] {
		assert!(details["properties"][next].is_object());
		assert!(
			!details["required"]
				.as_array()
				.unwrap()
				.contains(&json!(next))
		);
	}
	for field in [
		"source_contributions",
		"source_selections",
		"source_observation",
		"source_deliveries",
	] {
		assert!(
			schemas["InspectionContext"]["properties"]
				.get(field)
				.is_none(),
			"private source execution field {field} is not a public API contract"
		);
	}
	assert!(schemas["GenerationRequest"]["properties"].is_object());
	let output_required = schemas["Entry"]["required"].as_array().unwrap();
	let input_required = schemas["Request_Entry"]["required"].as_array().unwrap();
	for field in ["config", "capabilities", "languages"] {
		assert!(
			output_required.contains(&json!(field)),
			"serialized field {field} is always present"
		);
		assert!(
			!input_required.contains(&json!(field)),
			"input field {field} has a serde default"
		);
	}
	assert!(
		schemas["GenerationRequest"]["properties"]
			.get("credential_id")
			.is_none()
	);
	assert_eq!(
		schemas["AtomicTransaction"]["properties"]["manifest"]["$ref"],
		"#/components/schemas/TransactionManifest"
	);
	assert!(schemas.get("PackageRecord").is_none());
	// A Thread takes a finished upload by its id (ADR 0168); the bytes go to
	// the tus endpoint as `application/offset+octet-stream` parts.
	let upload = &document["paths"]["/api/threads/{id}/attachments"]["post"];
	assert_eq!(
		upload["requestBody"]["content"]["application/json"]["schema"]["$ref"],
		"#/components/schemas/Request_ChannelAttachmentFromUpload"
	);
	let part = &document["paths"]["/api/uploads/{id}"]["patch"];
	assert_eq!(
		part["requestBody"]["content"]["application/offset+octet-stream"]["schema"]["format"],
		"binary"
	);
	let parameters =
		document["paths"]["/api/authorization/{tenant}/credentials"]["get"]["parameters"]
			.as_array()
			.unwrap();
	assert!(
		parameters
			.iter()
			.any(|parameter| parameter["name"] == "offset" && parameter["in"] == "query")
	);
	for (path, method, schema) in [
		(
			"/api/marketplace/packages/{key}/install",
			"post",
			"MarketplaceInstallationRevision",
		),
		(
			"/api/marketplace/installations/{id}",
			"post",
			"MarketplaceInstallationRevision",
		),
		(
			"/api/marketplace/publication-access",
			"post",
			"MarketplacePublicationPreview",
		),
	] {
		assert_eq!(
			document["paths"][path][method]["responses"]["200"]["content"]["application/json"]["schema"]
				["$ref"],
			format!("#/components/schemas/{schema}"),
			"Marketplace responses preserve the dashboard contract at {path}"
		);
	}
	for path in [
		"/api/marketplace/sources",
		"/api/marketplace/administration",
	] {
		assert_eq!(
			document["paths"][path]["get"]["responses"]["200"]["headers"]["x-aidash-next-offset"]["schema"]
				["type"],
			"integer"
		);
	}
	let plan = &schemas["TaskPlanSnapshot"]["properties"]["playbooks"];
	assert_eq!(
		schemas["TaskPlanSnapshot"]["properties"]["unconfirmed"]["type"],
		"boolean"
	);
	let card = &schemas["KanbanCard"]["properties"]["playbooks"];
	assert_eq!(
		plan["anyOf"],
		json!([{"$ref":"#/components/schemas/PlaybookView"},{"type":"null"}])
	);
	assert_eq!(plan["anyOf"], card["anyOf"]);
	let playbooks = schemas["PlaybookView"]["properties"].as_object().unwrap();
	assert_eq!(
		playbooks
			.keys()
			.map(String::as_str)
			.collect::<std::collections::BTreeSet<_>>(),
		["use", "items", "departures", "seat_filled", "tasks"]
			.into_iter()
			.collect()
	);
	let thread_input = &schemas["Request_ThreadInput"]["properties"];
	assert_eq!(thread_input["playbooks"]["maxItems"], 3);
	assert!(thread_input["playbook_use"].is_object());
	let recall = &document["paths"]["/api/marketplace/packages/{key}/recall"]["post"];
	assert_eq!(recall["operationId"], "marketplace-playbook-recall");
	let draft = &document["paths"]["/api/threads/{id}/drafts"]["post"];
	assert_eq!(draft["operationId"], "thread-playbook-draft");
	assert_eq!(
		draft["responses"]["202"]["content"]["application/json"]["schema"]["$ref"],
		"#/components/schemas/DraftPending"
	);
	assert_eq!(
		draft["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
		"#/components/schemas/RegistryCreateResult"
	);
	assert_eq!(
		draft["responses"]["409"]["content"]["application/json"]["schema"]["$ref"],
		"#/components/schemas/DraftConflict"
	);
	let import = &document["paths"]["/api/registry/playbooks/import"]["post"];
	assert_eq!(import["operationId"], "registry-playbook-import");
	let team = &document["components"]["schemas"]["Request_PlaybookTeam"]["properties"];
	assert!(team.get("shape").is_none());
	assert_eq!(
		team["threads"]["items"]["$ref"],
		"#/components/schemas/Request_TopologyThread"
	);
	assert_eq!(
		import["responses"]["400"]["content"]["application/json"]["schema"]["$ref"],
		"#/components/schemas/PlaybookRefusal"
	);
	assert_eq!(
		recall["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
		"#/components/schemas/MarketplacePlaybookRecall"
	);
	assert_references_resolve(&document, &document);
}

#[rstest]
#[case(
	"/api/executions/{id}/semantic",
	"get",
	"remote-semantic-execution-provenance"
)]
#[case(
	"/api/tasks/{task}/remote-grants/{id}/semantic",
	"get",
	"remote-semantic-home-provenance"
)]
#[case(
	"/api/tasks/{task}/remote-grants/{id}/follow-up",
	"post",
	"remote-execution-follow-up"
)]
#[case(
	"/api/tasks/{id}/remote-generation",
	"post",
	"remote-generation-prepare"
)]
#[case(
	"/api/tasks/{id}/remote-generation/{intent}/cancel",
	"post",
	"remote-generation-cancel"
)]
#[case(
	"/api/completion-reviews/{id}/decide",
	"post",
	"decide_completion_review"
)]
fn openapi_retains_current_management_endpoints(
	document: Value,
	#[case] path: &str,
	#[case] method: &str,
	#[case] operation_id: &str,
) {
	let operation = &document["paths"][path][method];
	assert_eq!(operation["operationId"], operation_id);
	assert!(operation["responses"]["200"].is_object());
	let parameters = operation["parameters"].as_array().expect("path parameters");
	assert_eq!(parameters.len(), path.matches('{').count());
	assert!(parameters.iter().all(|parameter| parameter["in"] == "path"
		&& parameter["required"] == true
		&& parameter["schema"]["format"] == "uuid"));
}

/// One route serves a Tenant Subject and a Deployment Administrator's Safety
/// Stop (ADR 0101), so each side's contract is a separate schema.
#[rstest]
fn openapi_separates_the_subject_and_safety_stop_management_contracts(document: Value) {
	let schemas = &document["components"]["schemas"];
	let get = &document["paths"]["/api/executions/{id}/management"]["get"];
	let post = &document["paths"]["/api/executions/{id}/management"]["post"];
	assert_eq!(get["operationId"], "execution-management-get");
	assert_eq!(post["operationId"], "execution-management-control");
	let named = |operation: &Value, location: &str| -> Vec<String> {
		operation["parameters"]
			.as_array()
			.unwrap()
			.iter()
			.filter(|parameter| parameter["in"] == location)
			.map(|parameter| parameter["name"].as_str().unwrap().to_owned())
			.collect()
	};
	assert_eq!(named(get, "path"), ["id"]);
	assert_eq!(named(get, "query"), ["tenant"]);
	assert_eq!(named(post, "path"), ["id"]);
	assert_eq!(named(post, "header"), ["Idempotency-Key"]);
	// An administrator's metadata is its own projection, never RunManagement.
	let facts = schemas["RunControlFacts"]["properties"]
		.as_object()
		.unwrap();
	let mut fields = facts.keys().map(String::as_str).collect::<Vec<_>>();
	fields.sort_unstable();
	assert_eq!(
		fields,
		[
			"control",
			"control_revision",
			"control_source",
			"id",
			"phase"
		]
	);
	let receipt = schemas["SafetyStopReceipt"]["properties"]
		.as_object()
		.unwrap();
	let mut fields = receipt.keys().map(String::as_str).collect::<Vec<_>>();
	fields.sort_unstable();
	assert_eq!(
		fields,
		["action", "operation_id", "outcome", "run_id", "tenant"]
	);
	assert_eq!(schemas["SafetyStopInput"]["additionalProperties"], false);
	assert!(
		schemas["SafetyStopInput"]["required"]
			.as_array()
			.unwrap()
			.iter()
			.any(|name| name == "reason")
	);
	assert!(document["paths"]["/api/authorization/{tenant}/safety-stops"]["get"].is_object());
}

/// The Node a read is made for and the paging of the Node Registration reads
/// are part of the contract, so the generated web client sends them.
#[rstest]
#[case("/api/discover", "post", &[("node", false)])]
#[case("/api/authorization/{tenant}/catalog", "get", &[("node", true)])]
#[case("/api/registry/versions", "get", &[("node", true), ("offset", false)])]
#[case(
	"/api/nodes/{node}/kanban",
	"get",
	&[("planning", false), ("your_turn", false), ("doing", false), ("stuck", false), ("ended", false)]
)]
#[case(
	"/api/tenants/{tenant}/nodes/{node}/registrations",
	"get",
	&[("offset", false), ("limit", false)]
)]
#[case(
	"/api/tenants/{tenant}/nodes/{node}/registration-history",
	"get",
	&[("after", false), ("limit", false)]
)]
#[case(
	"/api/executions/{id}",
	"get",
	&[("offset", false), ("stints_after", false), ("model_calls_after", false)]
)]
fn openapi_declares_the_node_and_paging_queries(
	document: Value,
	#[case] path: &str,
	#[case] method: &str,
	#[case] queries: &[(&str, bool)],
) {
	let parameters = document["paths"][path][method]["parameters"]
		.as_array()
		.expect("parameters");
	for (name, required) in queries {
		let parameter = parameters
			.iter()
			.find(|parameter| parameter["name"] == *name && parameter["in"] == "query")
			.unwrap_or_else(|| panic!("{method} {path} declares the query {name}"));
		assert_eq!(parameter["required"], *required, "{method} {path} {name}");
	}
}

#[rstest]
fn the_state_names_its_deployment_and_no_node(document: Value) {
	let state = &document["components"]["schemas"]["StateResponse"];
	assert_eq!(
		state["properties"]["deployment"]["$ref"],
		"#/components/schemas/DeploymentIdentity"
	);
	assert!(state["properties"].get("node").is_none());
	assert!(
		document["components"]["schemas"]
			.get("NodeIdentity")
			.is_none()
	);
}

#[rstest]
fn openapi_retains_dashboard_component_names(document: Value) {
	let schemas = &document["components"]["schemas"];
	for (schema, fields) in [
		("Thread", &["created_at", "title"][..]),
		("Draft", &["documents", "entry"][..]),
		("Participant", &["agent"][..]),
		(
			"KanbanCard",
			&["number", "conducted", "why", "participant_count"][..],
		),
		("KanbanPage", &["cards", "next_cursor"][..]),
		("ThreadDetail", &["card_number", "conducted"][..]),
		(
			"ThreadCardTopology",
			&[
				"conducted",
				"conductor",
				"topology",
				"participants",
				"thread_ids",
				"can_write",
				"unconfirmed",
			][..],
		),
	] {
		for field in fields {
			assert!(
				schemas[schema]["properties"][*field].is_object(),
				"{schema}.{field}"
			);
		}
	}
	for name in [
		"ReferenceDocument",
		"Evaluation",
		"RemoteSemanticStatus",
		"RemoteSemanticProvenance",
		"RemoteSemanticFailure",
		"RunManagement",
		"GenerationAction",
		"GenerationRequest",
		"GenerationSpec",
		"GenerationRemoteApprovals",
		"PeerMappingInput",
		"RemoteGenerationInput",
		"RemoteGenerationPrepared",
		"SemanticThreadIndexOptions",
		"SemanticSource",
	] {
		assert!(
			schemas[name].is_object(),
			"missing dashboard component {name}"
		);
	}
	assert_eq!(schemas["BTreeMap"]["type"], "object");
	assert_eq!(
		schemas["BTreeMap"]["additionalProperties"]["type"],
		"string"
	);
	for name in [
		"ReferenceDocument",
		"Evaluation",
		"GenerationAction",
		"PeerMappingInput",
		"RemoteGenerationInput",
		"SemanticThreadIndexOptions",
		"SemanticSource",
	] {
		assert_eq!(
			schemas[name],
			schemas[format!("Request_{name}")],
			"input-only aliases preserve defaults for {name}"
		);
	}
	assert!(
		!schemas["GenerationRequest"]["properties"]
			.as_object()
			.unwrap()
			.contains_key("foreign_intent")
	);
	assert_references_resolve(&document, &document);
}

fn assert_references_resolve(value: &Value, document: &Value) {
	match value {
		Value::Object(fields) => {
			if let Some(Value::String(reference)) = fields.get("$ref")
				&& let Some(pointer) = reference.strip_prefix('#')
			{
				assert!(
					document.pointer(pointer).is_some(),
					"unresolved schema {reference}"
				);
			}
			for child in fields.values() {
				assert_references_resolve(child, document);
			}
		}
		Value::Array(values) => {
			for child in values {
				assert_references_resolve(child, document);
			}
		}
		_ => {}
	}
}

#[rstest]
fn every_upload_consumer_takes_an_upload_id(document: Value) {
	let schemas = &document["components"]["schemas"];
	for (path, schema) in [
		("/api/references", "Request_ReferenceFromUpload"),
		("/api/nodes/{node}/drive/uploads", "Request_DriveUploadSpec"),
		(
			"/api/threads/{id}/attachments",
			"Request_ChannelAttachmentFromUpload",
		),
	] {
		assert_eq!(
			document["paths"][path]["post"]["requestBody"]["content"]["application/json"]["schema"]
				["$ref"],
			format!("#/components/schemas/{schema}"),
			"{path}"
		);
		assert!(
			schemas[schema]["properties"]["upload_id"].is_object(),
			"{schema}"
		);
	}
	for retired in [
		"/api/references/uploads",
		"/api/references/{id}/chunks",
		"/api/references/{id}/commit",
		"/api/references/batch",
		"/api/nodes/{node}/drive/uploads/{id}/chunks",
		"/api/nodes/{node}/drive/uploads/{id}/commit",
	] {
		assert!(document["paths"][retired].is_null(), "{retired}");
	}
	assert!(schemas["Request_ReferenceChunk"].is_null());
}

#[rstest]
fn openapi_describes_declining_a_paused_call(document: Value) {
	let decline = &document["paths"]["/api/executions/{id}/declined-calls"]["post"];
	// It answers what `/control` answers.
	assert_eq!(
		decline["responses"]["200"]["content"]["application/json"]["schema"],
		json!({"$ref":"#/components/schemas/RunManagement"})
	);
	let schemas = &document["components"]["schemas"];
	assert_eq!(schemas["DeclineCallInput"]["required"], json!(["call"]));
	assert_eq!(schemas["DeclineCallInput"]["additionalProperties"], false);
	// The call is offered beside the Run, and only to someone who may decline it.
	assert!(schemas["RunDetails"]["properties"]["declinable_call"].is_object());
	assert!(
		document["paths"]["/api/tasks/{task}/remote-grants/{id}/declined-calls"]["post"]
			.is_object()
	);
}

#[rstest]
fn openapi_exposes_thread_back_passes_and_work_queue_members(document: Value) {
	let schemas = &document["components"]["schemas"];
	for name in ["Topology", "KanbanCard", "ScratchThreadCard"] {
		assert!(schemas[name]["properties"].is_object(), "{name}");
		assert!(schemas[name]["properties"].get("shape").is_none(), "{name}");
	}
	assert!(schemas.get("Shape").is_none());
	assert_eq!(
		schemas["TopologyThread"]["properties"]["back"]["items"]["$ref"],
		"#/components/schemas/BackPass"
	);
	let back = schemas["BackPass"]["anyOf"].as_array().unwrap();
	assert_eq!(back.len(), 2);
	assert_eq!(back[0]["required"], json!(["pair", "rounds"]));
	assert_eq!(back[0]["properties"]["rounds"]["type"], "integer");
	assert_eq!(
		back[0]["properties"]["control"]["$ref"],
		"#/components/schemas/LoopControl"
	);
	assert_eq!(back[1]["required"], json!(["pair"]));
	assert_eq!(
		back[1]["properties"]["control"]["enum"],
		json!(["break_continue"])
	);
	assert_eq!(back[1]["properties"]["rounds"]["type"], "null");
	assert_eq!(
		schemas["LoopControl"]["enum"],
		json!(["fixed", "break_continue"])
	);
	assert_eq!(
		schemas["LoadBalancing"]["properties"]["members"]["minItems"],
		1
	);
	assert!(
		schemas["LoadBalancing"]["required"]
			.as_array()
			.unwrap()
			.contains(&json!("members"))
	);
}

#[rstest]
fn openapi_skill_response_types_exclude_integrity_fields(document: Value) {
	let schemas = &document["components"]["schemas"];
	for name in [
		"PublicSkillMetadata",
		"PublicSkillFileEntry",
		"PublicSkillFileMetadata",
		"SkillLoadOutcome",
		"SkillReadOutcome",
		"SkillListOutcome",
	] {
		assert!(schemas[name].is_object(), "missing {name}");
		assert!(!schemas[name].to_string().contains(r#""digest""#), "{name}");
	}
}

#[rstest]
fn memory_reconciliation_publishes_its_typed_http_contracts(document: Value) {
	for (path, method, name, schema, parameters) in [
		(
			"/api/memory/reconciliation/supersessions",
			"get",
			"memory-reconciliation-supersessions-list",
			"SupersessionListResponse",
			&[
				("query", "include_shadow", "boolean"),
				("query", "include_undone", "boolean"),
			][..],
		),
		(
			"/api/memory/reconciliation/supersessions/{supersession}/undo",
			"post",
			"memory-reconciliation-supersession-undo",
			"UndoSupersessionResponse",
			&[("path", "supersession", "uuid")][..],
		),
		(
			"/api/memory/reconciliation/pins/{pin}/clear",
			"post",
			"memory-reconciliation-pin-clear",
			"ClearPinResponse",
			&[("path", "pin", "uuid")][..],
		),
		(
			"/api/memory/reconciliation/counter-evidence",
			"get",
			"memory-reconciliation-counter-evidence-list",
			"CounterEvidenceListResponse",
			&[
				("query", "include_acknowledged", "boolean"),
				("query", "include_shadow", "boolean"),
			][..],
		),
		(
			"/api/memory/reconciliation/counter-evidence/{counter_evidence}/acknowledge",
			"post",
			"memory-reconciliation-counter-evidence-acknowledge",
			"AcknowledgeCounterEvidenceResponse",
			&[("path", "counter_evidence", "uuid")][..],
		),
	] {
		let operation = &document["paths"][path][method];
		assert_eq!(operation["operationId"], name, "{path}");
		assert_eq!(operation["security"], json!([{"bearer_auth": []}]));
		assert_eq!(
			operation["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
			format!("#/components/schemas/{schema}")
		);
		assert!(document["components"]["schemas"][schema].is_object());
		let actual = operation["parameters"]
			.as_array()
			.expect("typed parameters");
		assert_eq!(actual.len(), parameters.len(), "{path}");
		for (location, name, kind) in parameters {
			let parameter = actual
				.iter()
				.find(|p| p["in"] == *location && p["name"] == *name)
				.unwrap_or_else(|| panic!("{path} missing {location} {name}"));
			if *location == "path" {
				assert_eq!(parameter["required"], true);
				assert_eq!(parameter["schema"]["format"], *kind);
			} else {
				assert_eq!(parameter["required"], false);
				assert_eq!(parameter["schema"]["type"], *kind);
			}
		}
	}
}
