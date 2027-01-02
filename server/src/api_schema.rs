//! HTTP operations exported by both the management CLI and the server.
use serde_json::{Value, json};

const TENANTS: &str = "/api/tenants/{tenant}";
const WORKSPACES: &str = "/api/workspaces/{ws}";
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
	("/.well-known/oauth-authorization-server", "get"),
	("/.well-known/oauth-protected-resource", "get"),
	("/.well-known/oauth-protected-resource/mcp", "get"),
	("/oauth/authorize", "get"),
	("/oauth/consent", "get post"),
	("/oauth/token", "post"),
	("/oauth/revoke", "post"),
	("/api/mcp-clients", "get"),
	("/api/mcp-clients/{id}", "patch delete"),
	("/mcp", "get post delete"),
	("/api/inbox", "get"),
	("/api/invitations/{token}", "get"),
	("/api/invitations/{token}/accept", "post"),
	("/api/tenants", "get post"),
	("/api/workspaces", "get"),
];
const TENANT: &[(&str, &str)] = &[
	("", "get patch delete"),
	("/members", "get"),
	("/members/{identity_id}", "patch delete"),
	("/invitations", "post"),
	("/improvements/{id}", "get post"),
	("/workspaces", "get post"),
	("/connections", "get post"),
	("/connections/{id}", "patch delete"),
	("/connections/{id}/secret", "post"),
	("/plan-connections/chatgpt", "get put delete"),
	("/external-agent-profiles", "get"),
	("/external-agent-profiles/{harness}", "delete"),
	("/external-agent-profiles/{harness}/sign-in", "post"),
	("/external-agent-profiles/{harness}/callback", "post"),
	("/secrets", "get"),
	("/secrets/{name}", "put delete"),
	("/models", "get post"),
	("/models/{id}", "delete"),
	("/skills", "get post"),
	("/skills/{id}", "patch delete"),
	("/agents", "get post"),
	("/agents/{agent_id}", "patch delete"),
	("/plugins", "get post"),
	("/plugins/{id}/test", "post"),
	("/plugins/{id}/enable", "post"),
	("/plugins/{id}/disable", "post"),
	("/scripts", "get post"),
	("/scripts/{id}", "patch delete"),
	("/configurator/status", "get"),
	("/configurator/model", "put"),
	("/configurator/sessions", "get post"),
	("/configurator/sessions/{session_id}", "get"),
	("/configurator/sessions/{session_id}/messages", "post"),
	("/dependency-policy", "get put"),
	("/dependency-policy/toml", "get post"),
	("/dependency-policy/exceptions", "post"),
	("/dependency-policy/exceptions/{id}", "delete"),
	("/audit", "get"),
	("/images", "get post"),
	("/images/{id}", "get delete"),
	("/images/{id}/retry", "post"),
	("/images/{id}/inspection", "get"),
	("/images/{id}/sbom", "get"),
	("/images/{id}/recheck", "post"),
];
const SCOPED: &[(&str, &str)] = &[
	("", "get patch delete"),
	("/members", "get post"),
	("/join", "post"),
	("/members/{identity_id}", "delete"),
	("/connections", "get"),
	("/models", "get"),
	("/agents", "get"),
	("/skills", "get"),
	("/plugins", "get"),
	("/images", "get"),
	("/images/{id}/approval", "put delete"),
	("/plugin-data/{agent_id}/{plugin_id}", "get put"),
	("/uploads", "options post"),
	("/uploads/{id}", "head patch delete"),
	("/files", "get post"),
	("/files/{id}", "delete"),
	("/files/{file_id}/versions/{ver}/content", "get"),
	("/tasks/{task_id}/artifacts", "get post"),
	("/artifacts/{artifact_id}/versions/{ver}/content", "get"),
	("/tasks", "get post"),
	("/tasks/{task_id}", "get"),
	("/tasks/{task_id}/timeline", "get"),
	("/tasks/{task_id}/activities/{activity_id}", "get"),
	("/tasks/{task_id}/runs/{run_id}/stop", "post"),
	("/tasks/{task_id}/runs/{run_id}/pause", "post"),
	("/tasks/{task_id}/runs/{run_id}/resume", "post"),
	("/tasks/{task_id}/runs/{run_id}/redo", "post"),
	("/tasks/{task_id}/runs/{run_id}/alerts/acknowledge", "post"),
	("/tasks/{task_id}/goal", "post"),
	("/tasks/{task_id}/stop", "post"),
	("/tasks/{task_id}/messages", "get post"),
	("/tasks/{task_id}/improvements/{id}", "get post"),
	("/tasks/{task_id}/proposals/{id}", "get post"),
	("/memory/policy", "get patch"),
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
	("/scripts", "get"),
	("/scripts/{id}/invoke", "post"),
	("/duties", "get post"),
	("/duties/{id}/enable", "post"),
	("/duties/{id}/stop", "post"),
	("/duties/{id}/takeover", "post"),
	("/duties/{id}/advance-consents", "post"),
	("/duties/{id}/webhook", "post"),
	("/usage", "get"),
	("/monitoring", "get"),
];

fn operation(path: &str, method: &str) -> Value {
	let name = path
		.split('/')
		.filter(|p| !p.is_empty())
		.map(|p| p.trim_matches(['{', '}', '.']).replace('-', "_"))
		.collect::<Vec<_>>()
		.join("_");
	let mut parameters = Vec::new();
	for segment in path.split('/').filter(|s| s.starts_with('{')) {
		let key = segment.trim_matches(['{', '}']);
		let schema = match key {
			"ver" => json!({"type":"integer","minimum":1}),
			"harness" => reference("AgentHarness"),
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
	if method == "get" && path.ends_with("/monitoring") {
		parameters.push(json!({"in":"query","name":"window_minutes","schema":{"type":"integer","minimum":15,"maximum":10080}}));
	}
	if method == "get" && path.ends_with("/audit") {
		parameters
			.push(json!({"in":"query","name":"before","schema":{"type":"string","format":"uuid"}}));
		parameters.push(
			json!({"in":"query","name":"limit","schema":{"type":"integer","minimum":1,"maximum":200}}),
		);
		parameters.push(json!({"in":"query","name":"subject_id","schema":{"type":"string"}}));
	}
	if method == "get" && path.ends_with("/dependency-policy/toml") {
		parameters.push(json!({"in":"query","name":"effective","schema":{"type":"boolean"}}));
	}
	if method == "get" && path.ends_with("/sbom") {
		parameters.push(json!({"in":"query","name":"platform","schema":{"type":"string"}}));
	}
	let consent = matches!(path, "/auth/desktop/authorize" | "/oauth/consent");
	let in_query: &[&str] = match path {
		"/auth/desktop/authorize" | "/oauth/consent" => &["request"],
		"/auth/oidc/callback" | "/auth/connections/callback" => &["state", "code"],
		"/oauth/authorize" => &[
			"response_type",
			"client_id",
			"redirect_uri",
			"code_challenge",
			"code_challenge_method",
		],
		_ => &[],
	};
	if method == "get" {
		for name in in_query {
			parameters
				.push(json!({"in":"query","name":name,"required":true,"schema":{"type":"string"}}));
		}
		if path == "/oauth/authorize" {
			for name in ["state", "resource"] {
				parameters.push(json!({"in":"query","name":name,"schema":{"type":"string"}}));
			}
		}
	}
	if path.ends_with("/events") || path.ends_with("/events/stream") {
		parameters.push(json!({
			"in": "header", "name":"Last-Event-ID", "schema":{"type":"string"},
			"description":"Resume after a committed event (s.<stream_seq>). Legacy Message UUID and Message UUID.Activity UUID cursors are also accepted. Mutable Task snapshots do not advance the cursor."
		}));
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
        "responses":{"400":{"description":"Invalid request"},"401":{"description":"Sign in required"},"403":{"description":"Insufficient access"},"404":{"description":"Resource not found"},"409":{"description":"Concurrent change or stale generation","content":{"application/json":{"schema":{"type":"object","properties":{"current_version":{"type":"integer"},"error":{"type":"string"}}}}}},"422":{"description":"Invalid state or reference"},"503":{"description":"Temporarily unavailable"}}});
	if tus {
		spec["responses"]["412"] =
			json!({"description":"Another version of the resumable upload protocol"});
		if method == "patch" {
			spec["responses"]["413"] = json!({"description":"Part too large"});
			spec["responses"]["415"] = json!({"description":"Not application/offset+octet-stream"});
		}
	}
	let media = if path.ends_with("/stream") || (path == "/mcp" && method == "get") {
		"text/event-stream"
	} else if consent {
		"text/html"
	} else if path.ends_with("/content") {
		"application/octet-stream"
	} else {
		"application/json"
	};
	let result = match (path, method) {
		("/api/scaling/worker-demand", _) => json!({"$ref":"#/components/schemas/WorkerDemand"}),
		_ if consent => json!({"type":"string"}),
		_ if media != "application/json" => json!({"type":"string","format":"binary"}),
		_ => response_schema(path, method),
	};
	let empty = method == "head"
		|| (method == "delete" && !path.ends_with("/chatgpt"))
		|| path.ends_with("/release")
		|| matches!(
			path,
			"/auth/activity"
				| "/api/executions/{run}/live-preview/stop"
				| "/auth/desktop/revoke"
				| "/oauth/revoke"
		) || path.contains("/auth/logout")
		|| tus;
	if matches!(path, "/auth/oidc/callback" | "/oauth/authorize") || consent {
		spec["responses"]["303"] = json!({"description":"Go on at the page that Location names","headers":{"Location":{"schema":{"type":"string"}}}});
	}
	if matches!(path, "/auth/oidc/callback" | "/oauth/authorize") || consent && method == "post" {
		// Such a request ends in the redirect alone.
	} else if empty {
		let status = if method == "head" || path == "/oauth/revoke" {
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
		if path == "/mcp" && method == "post" {
			spec["responses"]["202"] =
				json!({"description":"Notification or client response accepted"});
		}
		// These answer with a stream if the client accepts one.
		if path.contains("/configurator/") && method == "post" && path.ends_with("/messages")
			|| path.ends_with("/events")
			|| (path == "/mcp" && method == "post")
		{
			spec["responses"]["200"]["content"]["text/event-stream"] =
				json!({"schema":{"type":"string"}});
		}
	}
	if matches!(method, "put" | "patch" | "post")
		|| (method == "delete" && path.ends_with("/chatgpt"))
	{
		let mut schema = input_schema(path);
		let mut media = "application/json";
		let fields: &[&str] = match path {
			"/auth/desktop/authorize" => &["request", "csrf"],
			"/auth/backchannel-logout" => &["logout_token"],
			"/oauth/consent" => &["request", "csrf", "decision"],
			"/oauth/token" => &["grant_type"],
			_ => &[],
		};
		if !fields.is_empty() || path == "/oauth/revoke" {
			media = "application/x-www-form-urlencoded";
			let extra: &[&str] = match path {
				"/oauth/consent" => &["tenant_id"],
				"/oauth/token" => &[
					"code",
					"client_id",
					"redirect_uri",
					"code_verifier",
					"refresh_token",
					"resource",
				],
				"/oauth/revoke" => &["token", "token_type_hint", "client_id"],
				_ => &[],
			};
			let properties: serde_json::Map<_, _> = fields
				.iter()
				.chain(extra)
				.map(|&name| (name.to_owned(), json!({"type":"string"})))
				.collect();
			schema = json!({"type":"object","required":fields,"properties":properties});
		}
		if tus && method == "patch" {
			media = "application/offset+octet-stream";
			schema = json!({"type":"string","format":"binary"});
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
		|| path.starts_with("/.well-known/oauth-")
		|| matches!(path, "/oauth/authorize" | "/oauth/token" | "/oauth/revoke")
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
	schemas["WorkerDemand"] = described::<aidash_domain::scaling::WorkerDemand>();
	schemas["DutyEventInput"] = described::<aidash_domain::duties::events::EventInput>();
	schemas["TenantSecret"] = described::<aidash_application::workspace_secrets::Metadata>();
	let mut doc = json!({"openapi":"3.1.0","info":{"title":"Aidash Workspace API","version":env!("CARGO_PKG_VERSION")},"paths":{},
        "components":{"securitySchemes":{"session":{"type":"apiKey","in":"cookie","name":"aidash-session"},"bearer":{"type":"http","scheme":"bearer"}},
            "schemas":schemas},
        "security":[{"session":[]},{"bearer":[]}]});
	for (prefix, entries) in [("", ROOT), (TENANTS, TENANT), (WORKSPACES, SCOPED)] {
		for &(suffix, methods) in entries {
			let path = format!("{prefix}{suffix}");
			for method in methods.split_whitespace() {
				doc["paths"][&path][method] = operation(&path, method);
			}
		}
	}
	doc
}
/// A type that no client type describes. References into the schema itself would mean another place
/// in the document, so nothing is referred to. The client generator reads no `true` as a schema.
fn described<T: schemars::JsonSchema>() -> Value {
	let mut objects = schemars::transform::ReplaceBoolSchemas::default();
	objects.skip_additional_properties = true;
	let settings = schemars::generate::SchemaSettings::draft2020_12()
		.with(|to| to.inline_subschemas = true)
		.with_transform(objects);
	json!(settings.into_generator().into_root_schema_for::<T>())
}
fn reference(name: &str) -> Value {
	if let Some(item) = name.strip_suffix("[]") {
		return json!({"type":"array","items":reference(item)});
	}
	json!({"$ref":format!("#/components/schemas/{name}")})
}
/// The path below its Tenant or Workspace. What both have in common has one shape.
fn below(path: &str) -> &str {
	[TENANTS, WORKSPACES]
		.iter()
		.find_map(|prefix| path.strip_prefix(prefix).filter(|rest| !rest.is_empty()))
		.unwrap_or(path)
}
fn response_schema(full_path: &str, method: &str) -> Value {
	let is_workspace = full_path.starts_with(WORKSPACES);
	let path = below(full_path);
	let get = method == "get";
	let name = match path {
		"/api/session" => "Session",
		"/.well-known/oauth-authorization-server" => {
			return json!({
				"type": "object",
				"required": [
					"issuer",
					"authorization_endpoint",
					"token_endpoint",
					"revocation_endpoint",
					"response_types_supported",
					"response_modes_supported",
					"grant_types_supported",
					"code_challenge_methods_supported",
					"token_endpoint_auth_methods_supported",
					"revocation_endpoint_auth_methods_supported",
					"client_id_metadata_document_supported"
				],
				"properties": {
					"issuer": {"type": "string"},
					"authorization_endpoint": {"type": "string"},
					"token_endpoint": {"type": "string"},
					"revocation_endpoint": {"type": "string"},
					"response_types_supported": {"type": "array", "items": {"type": "string"}},
					"response_modes_supported": {"type": "array", "items": {"type": "string"}},
					"grant_types_supported": {"type": "array", "items": {"type": "string"}},
					"code_challenge_methods_supported": {"type": "array", "items": {"type": "string"}},
					"token_endpoint_auth_methods_supported": {"type": "array", "items": {"type": "string"}},
					"revocation_endpoint_auth_methods_supported": {"type": "array", "items": {"type": "string"}},
					"client_id_metadata_document_supported": {"type": "boolean"}
				}
			});
		}
		"/.well-known/oauth-protected-resource" | "/.well-known/oauth-protected-resource/mcp" => {
			return json!({
				"type": "object",
				"required": ["resource", "authorization_servers", "bearer_methods_supported"],
				"properties": {
					"resource": {"type": "string"},
					"authorization_servers": {"type": "array", "items": {"type": "string"}},
					"bearer_methods_supported": {"type": "array", "items": {"type": "string"}}
				}
			});
		}
		"/oauth/token" => {
			return json!({
				"type": "object",
				"required": ["access_token", "token_type", "expires_in", "refresh_token"],
				"properties": {
					"access_token": {"type": "string"},
					"token_type": {"type": "string"},
					"expires_in": {"type": "integer"},
					"refresh_token": {"type": "string"}
				}
			});
		}
		"/api/mcp-clients" => "AuthorizedMcpClient[]",
		"/api/mcp-clients/{id}" => "AuthorizedMcpClient",
		"/api/previews/availability" => "PreviewAvailability",
		"/api/executions/{run}/live-preview" => "LivePreviewStatus",
		"/api/inbox" => "InboxResponse",
		"/api/invitations/{token}" => "InvitationPreview",
		"/api/invitations/{token}/accept" => "AcceptedInvitation",
		"/api/tenants" if get => "TenantSummary[]",
		"/api/tenants" => "CreatedTenant",
		TENANTS if get => "TenantDetail",
		TENANTS => "TenantSummary",
		"/api/workspaces" => "Workspace[]",
		"/workspaces" if get => "Workspace[]",
		"/workspaces" | "/join" | WORKSPACES => "Workspace",
		"/members" if get => "Member[]",
		"/members" | "/members/{identity_id}" => "Member",
		"/invitations" => "Invitation",
		"/connections" if get => "Connection[]",
		"/connections" => "CreatedConnection",
		"/connections/{id}" | "/connections/{id}/secret" => "Connection",
		"/external-agent-profiles" => "ExternalAgentProfile[]",
		"/external-agent-profiles/{harness}/sign-in" => "ExternalAgentSignIn",
		"/external-agent-profiles/{harness}/callback" => "ExternalAgentProfile",
		"/plan-connections/chatgpt" if get => "PlanConnectionStatus",
		"/plan-connections/chatgpt" if method == "delete" => "PlanDisconnection",
		"/plan-connections/chatgpt" => {
			return json!({"anyOf":[reference("PlanAuthorizationStarted"),reference("PlanAuthorizationCompleted"),reference("PlanAuthorizationReceived")]});
		}
		"/secrets" => "TenantSecret[]",
		"/secrets/{name}" => "TenantSecret",
		"/models" if get => {
			return json!({"type":"object","required":["models"],"properties":{"models":reference("Model[]")}});
		}
		"/models" => "Model",
		"/agents" if get => "Agent[]",
		"/agents" | "/agents/{agent_id}" => "Agent",
		"/skills" if get => "Skill[]",
		"/skills" | "/skills/{id}" => "Skill",
		"/plugins" if get => "Plugin[]",
		"/plugins" | "/plugins/{id}/enable" | "/plugins/{id}/disable" => "Plugin",
		"/plugins/{id}/test" => "PluginCheck",
		"/plugin-data/{agent_id}/{plugin_id}" => "PluginData",
		"/files" if get => "WorkspaceFile[]",
		"/files" => "WorkspaceFile",
		"/tasks/{task_id}/artifacts" if get => "Artifact[]",
		"/tasks/{task_id}/artifacts" => "Artifact",
		"/tasks" if get => "Task[]",
		"/tasks" | "/tasks/{task_id}/stop" => "Task",
		"/tasks/{task_id}" if get => "TaskDetail",
		"/tasks/{task_id}" => "Task",
		"/tasks/{task_id}/timeline" => "TaskTimeline",
		"/tasks/{task_id}/activities/{activity_id}" => "RunActivityDetail",
		"/tasks/{task_id}/runs/{run_id}/stop"
		| "/tasks/{task_id}/runs/{run_id}/pause"
		| "/tasks/{task_id}/runs/{run_id}/resume" => "TaskDetail",
		"/tasks/{task_id}/runs/{run_id}/redo" => "RunRedoResult",
		"/tasks/{task_id}/runs/{run_id}/alerts/acknowledge" => "RunAlertAck",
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
		"/scripts" | "/scripts/{id}" => "Script",
		"/scripts/{id}/invoke" => {
			return json!({"type":"object","required":["output"],"properties":{"output":{}}});
		}
		"/duties" if get => "Duty[]",
		"/duties" | "/duties/{id}/takeover" | "/duties/{id}/stop" => "Duty",
		"/duties/{id}/enable" => "EnabledDuty",
		"/duties/{id}/advance-consents" => "AdvanceConsent",
		"/usage" => "Usage",
		"/monitoring" => "WorkspaceMonitoring",
		"/configurator/status" | "/configurator/model" => "ConfiguratorStatus",
		"/configurator/sessions" if get => "ConfiguratorSession[]",
		"/configurator/sessions" => "ConfiguratorSessionDetail",
		"/configurator/sessions/{session_id}" | "/configurator/sessions/{session_id}/messages" => {
			"ConfiguratorSessionDetail"
		}
		"/dependency-policy" => "DependencyPolicyView",
		"/dependency-policy/toml" if get => "DependencyPolicyToml",
		"/dependency-policy/toml" => "DependencyPolicyView",
		"/dependency-policy/exceptions" => "PolicyException",
		"/audit" => "AuditPage",
		"/images" if get && is_workspace => "SelectableImagesResponse",
		"/images" if get => "TenantImagesView",
		"/images" | "/images/{id}" | "/images/{id}/retry" | "/images/{id}/recheck" => "TenantImage",
		"/images/{id}/inspection" => "ImageInspection",
		"/images/{id}/sbom" => return json!({"type":"object"}),
		"/images/{id}/approval" => "ImageApproval",
		"/events" | "/tasks/{task_id}/events" => "Message[]",
		_ => return json!({"type":"object"}),
	};
	reference(name)
}
fn input_schema(path: &str) -> Value {
	let path = below(path);
	let name = match path {
		"/api/invitations/{token}/accept" | "/join" => "HistoryDisclosure",
		"/api/mcp-clients/{id}" => "McpClientPatch",
		"/api/tenants" => "NewTenant",
		TENANTS => "TenantPatch",
		WORKSPACES => "WorkspacePatch",
		"/workspaces" => "NewWorkspace",
		"/invitations" => "NewInvitation",
		"/members" => "NewMember",
		"/members/{identity_id}" => {
			return json!({"type":"object","required":["role"],"properties":{"role":reference("TenantRole")}});
		}
		"/connections" => "NewConnection",
		"/connections/{id}" => "ConnectionPatch",
		"/connections/{id}/secret" => "ConnectionSecret",
		"/secrets/{name}" => {
			return json!({"type":"object","required":["expected_revision"],"properties":{"expected_revision":{"type":"integer","minimum":0},"value":{"type":"string"},"hosts":{"type":"array","items":{"type":"string"}}}});
		}
		"/external-agent-profiles/{harness}/callback" => "ExternalAgentCallback",
		"/models" => "NewModel",
		"/agents" => "NewAgent",
		"/agents/{agent_id}" => "AgentPatch",
		"/skills" => "NewSkill",
		"/skills/{id}" => "SkillPatch",
		"/plugins" => "NewPlugin",
		"/plugins/{id}/test" => "PluginTrial",
		"/plugin-data/{agent_id}/{plugin_id}" => "NewPluginData",
		"/files" => "NewWorkspaceFile",
		"/tasks/{task_id}/artifacts" => "NewArtifact",
		"/tasks" => "NewTask",
		"/tasks/{task_id}/goal" => "NewGoal",
		"/tasks/{task_id}/runs/{run_id}/alerts/acknowledge" => "AcknowledgeRunAlert",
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
		"/scripts/{id}" => "ScriptPatch",
		"/scripts/{id}/invoke" => "ScriptInvocation",
		"/duties" | "/duties/{id}/enable" => "DutyDefinition",
		"/duties/{id}/advance-consents" => "NewAdvanceConsent",
		"/configurator/model" => "ConfiguratorModelChoice",
		"/duties/{id}/webhook" => "DutyEventInput",
		"/configurator/sessions" => "NewConfiguratorSession",
		"/configurator/sessions/{session_id}/messages" => "NewConfiguratorMessage",
		"/dependency-policy" => "UpdateDependencyPolicy",
		"/dependency-policy/toml" => "ImportDependencyPolicyToml",
		"/dependency-policy/exceptions" => "NewPolicyException",
		"/images" => "NewImage",
		"/images/{id}/approval" => "ApproveImage",
		_ => return json!({"type":"object"}),
	};
	reference(name)
}

#[cfg(test)]
pub(crate) mod conformance;
