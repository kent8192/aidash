//! HTTP operations exported by both the management CLI and the server.
use serde_json::{Value, json};

const ROOT: &[(&str, &str)] = &[
	("/health", "get"),
	("/api/scaling/worker-demand", "get"),
	("/auth/oidc/start", "post"),
	("/auth/oidc/callback", "get post"),
	("/api/session", "get"),
	("/api/previews/availability", "get"),
	("/api/previews/live-tickets", "post"),
	("/api/previews/file-tickets", "post"),
	("/api/previews/artifact-tickets", "post"),
	("/api/executions/{run}/live-preview", "get"),
	("/api/executions/{run}/live-preview/stop", "post"),
	("/auth/logout", "post"),
	("/auth/logout-all", "post"),
	("/auth/connections/callback", "get"),
	("/auth/backchannel-logout", "post"),
	("/auth/config", "get"),
	("/auth/activity", "post"),
	("/auth/desktop/start", "post"),
	("/auth/desktop/authorize", "get post"),
	("/auth/desktop/exchange", "post"),
	("/auth/desktop/refresh", "post"),
	("/auth/desktop/revoke", "post"),
	("/api/workspaces", "get post"),
	("/api/invitations/{token}/accept", "post"),
];
const SCOPED: &[(&str, &str)] = &[
	("", "get patch delete"),
	("/transfer-ownership", "post"),
	("/members", "get"),
	("/members/{identity_id}", "delete"),
	("/invitations", "post"),
	("/connections", "get post"),
	("/connections/{id}", "delete"),
	("/plan-connections/chatgpt", "get put delete"),
	("/secrets", "get"),
	("/secrets/{name}", "put delete"),
	("/models", "get post"),
	("/agents", "get post"),
	("/skills", "get post"),
	("/plugins", "get post"),
	("/plugins/{id}/test", "post"),
	("/plugins/{id}/enable", "post"),
	("/plugin-data/{agent_id}/{plugin_id}", "get put"),
	("/uploads", "options post"),
	("/uploads/{id}", "head patch delete"),
	("/files", "get post"),
	("/files/{id}", "delete"),
	("/tasks/{task_id}/artifacts", "get post"),
	("/artifacts/{artifact_id}/versions/{ver}/content", "get"),
	("/tasks", "get post"),
	("/tasks/{task_id}", "get"),
	("/tasks/{task_id}/goal", "post"),
	("/tasks/{task_id}/stop", "post"),
	("/tasks/{task_id}/messages", "get post"),
	("/tasks/{task_id}/claims", "get post"),
	("/tasks/{task_id}/claims/{claim_id}/renew", "post"),
	("/tasks/{task_id}/claims/{claim_id}/release", "post"),
	("/tasks/{task_id}/candidates", "get post"),
	("/tasks/{task_id}/judgments", "get"),
	("/approvals", "get"),
	("/approvals/{id}/respond", "post"),
	("/approvals/{id}", "post"),
	("/events", "get"),
	("/events/stream", "get"),
	("/tasks/{task_id}/events", "get"),
	("/tasks/{task_id}/events/stream", "get"),
	("/memory/search", "get post"),
	("/memory/notes", "get post"),
	("/memory/notes/{id}", "patch delete"),
	("/collections", "get post"),
	("/collections/{slug}/records", "get post"),
	("/collections/{slug}/records/{id}", "patch"),
	("/scripts", "get post"),
	("/scripts/{id}/invoke", "post"),
	("/duties", "get post"),
	("/duties/{id}/enable", "post"),
	("/duties/{id}/stop", "post"),
	("/duties/{id}/takeover", "post"),
	("/duties/{id}/advance-consents", "post"),
	("/duties/{id}/webhook", "post"),
	("/usage", "get"),
];

fn operation(path: &str, method: &str) -> Value {
	let name = path
		.split('/')
		.filter(|p| !p.is_empty())
		.map(|p| p.trim_matches(['{', '}']).replace('-', "_"))
		.collect::<Vec<_>>()
		.join("_");
	let mut parameters = Vec::new();
	for segment in path.split('/').filter(|s| s.starts_with('{')) {
		let key = segment.trim_matches(['{', '}']);
		let schema = match key {
			"ver" => json!({"type":"integer","minimum":1}),
			"token" | "slug" | "name" | "agent_id" | "id" => json!({"type":"string"}),
			_ => json!({"type":"string","format":"uuid"}),
		};
		parameters.push(json!({"in":"path","name":key,"required":true,"schema":schema}));
	}
	if method == "get" && path.ends_with("/messages") {
		parameters.push(json!({"in":"query","name":"view","schema":{"enum":["board"]}}));
	}
	if method == "get" && path.ends_with("/memory/search") {
		parameters
			.push(json!({"in":"query","name":"q","required":true,"schema":{"type":"string"}}));
	}
	let tus = path.contains("/uploads");
	if tus && method != "options" {
		parameters.push(
			json!({"in":"header","name":"Tus-Resumable","required":true,"schema":{"enum":["1.0.0"]}}),
		);
		if matches!(method, "post" | "patch") {
			parameters.push(json!({"in":"header","name":if method=="post"{"Upload-Length"}else{"Upload-Offset"},"required":true,"schema":{"type":"integer","minimum":0}}));
		}
	}
	let mut spec = json!({"operationId":format!("{method}_{name}"),"parameters":parameters,
        "responses":{"400":{"description":"Invalid request"},"401":{"description":"Sign in required"},"403":{"description":"Insufficient Workspace access"},"404":{"description":"Resource not found"},"409":{"description":"Concurrent change or stale generation","content":{"application/json":{"schema":{"type":"object","properties":{"current_version":{"type":"integer"},"error":{"type":"string"}}}}}},"422":{"description":"Invalid state or reference"}}});
	let media = if path.ends_with("/stream") {
		"text/event-stream"
	} else if path.ends_with("/content") {
		"application/octet-stream"
	} else {
		"application/json"
	};
	let result = match (path, method) {
		("/api/scaling/worker-demand", _) => json!({"$ref":"#/components/schemas/WorkerDemand"}),
		("/api/workspaces", "get") => {
			json!({"type":"array","items":{"$ref":"#/components/schemas/Workspace"}})
		}
		("/api/workspaces" | "/api/workspaces/{ws}", "get" | "patch" | "post") => {
			json!({"$ref":"#/components/schemas/Workspace"})
		}
		_ if media != "application/json" => json!({"type":"string","format":"binary"}),
		_ => response_schema(path, method),
	};
	let empty = method == "head"
		|| (method == "delete" && !path.ends_with("/chatgpt"))
		|| path.ends_with("/release")
		|| matches!(
			path,
			"/auth/activity" | "/api/executions/{run}/live-preview/stop" | "/auth/desktop/revoke"
		) || path.contains("/auth/logout")
		|| tus;
	if path == "/auth/oidc/callback" {
		spec["responses"]["303"] = json!({"description":"Return to the original page","headers":{"Location":{"schema":{"type":"string"}}}});
	} else if empty {
		let status = if method == "head" {
			"200"
		} else if method == "post" && tus {
			"201"
		} else {
			"204"
		};
		spec["responses"][status] = json!({"description":"Success"});
	} else {
		spec["responses"]["200"] =
			json!({"description":"Success","content":{(media):{"schema":result}}});
	}
	if matches!(method, "put" | "patch" | "post")
		|| (method == "delete" && path.ends_with("/chatgpt"))
	{
		let mut schema = input_schema(path);
		let mut media = "application/json";
		if tus && method == "patch" {
			media = "application/offset+octet-stream";
			schema = json!({"type":"string","format":"binary"});
		}
		if path.ends_with("/invitations") || path.ends_with("/accept") {
			schema = json!({"type":"object","properties":{"history_disclosure_accepted":{"type":"boolean","enum":[true]}},"required":["history_disclosure_accepted"]});
			if path.ends_with("/invitations") {
				schema["properties"]["email"] = json!({"type":"string"});
				schema["required"] = json!(["history_disclosure_accepted", "email"]);
			}
		}
		if path.contains("/records") {
			let key = if method == "post" { "data" } else { "patch" };
			schema = json!({"type":"object","required":["expected_version","idempotency_key",key],"properties":{"expected_version":if method=="post"{json!({"enum":[0]})}else{json!({"type":"integer","minimum":1})},"idempotency_key":{"type":"string"},(key):{"type":"object"}}});
		}
		if path.ends_with("/invoke") {
			schema = json!({"type":"object","required":["version","input","idempotency_key"],"properties":{"version":{"type":"string"},"input":{},"idempotency_key":{"type":"string"}}});
		}
		if !(tus && method == "post") {
			spec["requestBody"] = json!({"content":{(media):{"schema":schema}}});
		}
	}
	if path.starts_with("/auth/oidc/")
		|| path == "/health"
		|| path.ends_with("/worker-demand")
		|| path.ends_with("/webhook")
	{
		spec["security"] = json!([]);
	}
	spec
}

pub fn document() -> Value {
	let mut schemas: Value =
		serde_json::from_str(include_str!("api_schema/models.json")).expect("Workspace DTOs");
	schemas["WorkerDemand"] = json!(schemars::schema_for!(aidash_domain::scaling::WorkerDemand));
	let mut doc = json!({"openapi":"3.1.0","info":{"title":"Aidash Workspace API","version":env!("CARGO_PKG_VERSION")},"paths":{},
        "components":{"securitySchemes":{"session":{"type":"apiKey","in":"cookie","name":"aidash-session"},"bearer":{"type":"http","scheme":"bearer"}},
            "schemas":schemas},
        "security":[{"session":[]},{"bearer":[]}]});
	for (prefix, entries) in [("", ROOT), ("/api/workspaces/{ws}", SCOPED)] {
		for &(suffix, methods) in entries {
			let path = format!("{prefix}{suffix}");
			for method in methods.split_whitespace() {
				doc["paths"][&path][method] = operation(&path, method);
			}
		}
	}
	doc
}
fn reference(name: &str) -> Value {
	if let Some(item) = name.strip_suffix("[]") {
		return json!({"type":"array","items":reference(item)});
	}
	json!({"$ref":format!("#/components/schemas/{name}")})
}
fn response_schema(path: &str, method: &str) -> Value {
	let path = path.strip_prefix("/api/workspaces/{ws}").unwrap_or(path);
	let get = method == "get";
	let name = match path {
		"/api/session" => "Session",
		"/api/previews/availability" => "PreviewAvailability",
		"/api/executions/{run}/live-preview" => "LivePreviewStatus",
		"/api/invitations/{token}/accept" | "/transfer-ownership" => "Workspace",
		"/members" => "Member[]",
		"/invitations" => "Invitation",
		"/connections" if get => "Connection[]",
		"/connections" => "CreatedConnection",
		"/plan-connections/chatgpt" if get => "PlanConnectionStatus",
		"/plan-connections/chatgpt" if method == "delete" => "PlanDisconnection",
		"/plan-connections/chatgpt" => {
			return json!({"anyOf":[reference("PlanAuthorizationStarted"),reference("PlanAuthorizationCompleted"),reference("PlanAuthorizationReceived")]});
		}
		"/models" if get => {
			return json!({"type":"object","required":["models"],"properties":{"models":reference("Model[]")}});
		}
		"/models" => "Model",
		"/agents" if get => "Agent[]",
		"/agents" => "Agent",
		"/skills" if get => "Skill[]",
		"/skills" => "Skill",
		"/plugins" if get => "Plugin[]",
		"/plugins" | "/plugins/{id}/enable" => "Plugin",
		"/plugins/{id}/test" => "PluginCheck",
		"/plugin-data/{agent_id}/{plugin_id}" => "PluginData",
		"/files" if get => "WorkspaceFile[]",
		"/files" => "WorkspaceFile",
		"/tasks/{task_id}/artifacts" if get => "Artifact[]",
		"/tasks/{task_id}/artifacts" => "Artifact",
		"/tasks" if get => "Task[]",
		"/tasks" | "/tasks/{task_id}/stop" => "Task",
		"/tasks/{task_id}" => "TaskDetail",
		"/tasks/{task_id}/goal" => "GoalRevision",
		"/tasks/{task_id}/messages" if get => {
			return json!({"anyOf":[reference("Message[]"),reference("BoardEntry[]")]});
		}
		"/tasks/{task_id}/messages" => "Message",
		"/tasks/{task_id}/claims" if get => "WorkClaim[]",
		"/tasks/{task_id}/claims" | "/tasks/{task_id}/claims/{claim_id}/renew" => "WorkClaim",
		"/tasks/{task_id}/candidates" if get => "CompletionCandidate[]",
		"/tasks/{task_id}/candidates" => "CompletionCandidate",
		"/tasks/{task_id}/judgments" => "Judgment[]",
		"/approvals" => "Approval[]",
		"/approvals/{id}" | "/approvals/{id}/respond" => "Approval",
		"/memory/search" => "FoundNotes",
		"/memory/notes" if get => "MemoryNote[]",
		"/memory/notes" | "/memory/notes/{id}" => "MemoryNote",
		"/collections" if get => "Collection[]",
		"/collections" => "Collection",
		"/collections/{slug}/records" if get => "CollectionRecord[]",
		"/collections/{slug}/records" | "/collections/{slug}/records/{id}" => "CollectionRecord",
		"/scripts" if get => "Script[]",
		"/scripts" => "Script",
		"/scripts/{id}/invoke" => {
			return json!({"type":"object","required":["output"],"properties":{"output":{}}});
		}
		"/duties" if get => "Duty[]",
		"/duties" | "/duties/{id}/takeover" | "/duties/{id}/stop" => "Duty",
		"/duties/{id}/enable" => "EnabledDuty",
		"/duties/{id}/advance-consents" => "AdvanceConsent",
		"/usage" => "Usage",
		"/events" | "/tasks/{task_id}/events" => "Message[]",
		_ => return json!({"type":"object"}),
	};
	reference(name)
}
fn input_schema(path: &str) -> Value {
	let path = path.strip_prefix("/api/workspaces/{ws}").unwrap_or(path);
	let name = match path {
		"/api/workspaces" => {
			return json!({"type":"object","required":["label"],"properties":{"label":{"type":"string"},"slug":{"type":"string"}}});
		}
		"" => "WorkspacePatch",
		"/transfer-ownership" => {
			return json!({"type":"object","required":["new_owner_identity_id"],"properties":{"new_owner_identity_id":{"type":"string","format":"uuid"}}});
		}
		"/connections" => "NewConnection",
		"/models" => "NewModel",
		"/agents" => "NewAgent",
		"/skills" => "NewSkill",
		"/plugins" => "NewPlugin",
		"/plugins/{id}/test" => "PluginTrial",
		"/plugin-data/{agent_id}/{plugin_id}" => "NewPluginData",
		"/files" => "NewWorkspaceFile",
		"/tasks/{task_id}/artifacts" => "NewArtifact",
		"/tasks" => "NewTask",
		"/tasks/{task_id}/goal" => "NewGoal",
		"/tasks/{task_id}/messages" => "NewMessage",
		"/tasks/{task_id}/claims" => "NewClaim",
		"/tasks/{task_id}/claims/{claim_id}/renew" => "ClaimRenewal",
		"/tasks/{task_id}/claims/{claim_id}/release" => {
			return json!({"type":"object","required":["claim_generation"],"properties":{"claim_generation":{"type":"integer"}}});
		}
		"/tasks/{task_id}/candidates" => "NewCandidate",
		"/approvals/{id}" | "/approvals/{id}/respond" => "ApprovalResponse",
		"/memory/notes" => "NewMemoryNote",
		"/memory/notes/{id}" => "MemoryNotePatch",
		"/collections" => "NewCollection",
		"/scripts" => "NewScript",
		"/scripts/{id}/invoke" => "ScriptInvocation",
		"/duties" | "/duties/{id}/enable" => "DutyDefinition",
		"/duties/{id}/advance-consents" => "NewAdvanceConsent",
		_ => return json!({"type":"object"}),
	};
	reference(name)
}
