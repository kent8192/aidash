use super::*;
use crate::tools::ToolClients;
use aidash_application::{
	Result,
	egress::{ScopeSettings, Transfer},
	external_operations::{Action, Approval, OperationReply, send_external},
	provider_access::KeylessAccess,
	test_support::{MemoryRepository, participants},
	workspace_secrets::SecretRoute,
};
use aidash_domain::{
	ConnectionScope,
	agent_plugin::schema_digest,
	consent::CallEffect,
	egress::{ExternalService, ScopeId},
	external_operations::{
		OperationState::{self, *},
		Payload,
	},
	keyless::PermittedOrigins,
	tool::Replay,
};
use axum::{
	Json, Router,
	http::{HeaderMap, StatusCode},
	response::{IntoResponse, Response},
	routing::post,
};
use std::sync::Mutex;

struct Authority {
	repo: Arc<MemoryRepository>,
	scope: ScopeSettings,
	endpoint: String,
	route: Option<SecretRoute>,
}

#[async_trait]
impl ScopeAuthority for Authority {
	async fn authenticate(&self, credential: &str) -> Result<ScopeSettings> {
		assert_eq!(credential, "opaque");
		Ok(self.scope.clone())
	}
	async fn current(&self, scope: &ScopeSettings) -> Result<ScopeSettings> {
		assert_eq!(self.scope.id, scope.id);
		Ok(self.scope.clone())
	}
	async fn admit_external(
		&self,
		scope: &ScopeSettings,
		service: &str,
		permit: DispatchPermit,
	) -> Result<ExternalAdmission> {
		let transfer = Transfer::admit(&self.repo.snapshot(), scope, service, &permit, Utc::now())?;
		Ok(ExternalAdmission::Admitted(Box::new(Admission {
			permit,
			request: Uuid::new_v4(),
			service: service.into(),
			destination: Destination::Permitted,
			definition: ExternalService {
				base_url: self.endpoint.clone(),
				secret: Some("api-key".into()),
				oauth_connection: None,
				authentication: Authentication::Bearer,
				methods: vec!["POST".into()],
				limits: None,
			},
			expires_at: Utc::now() + chrono::Duration::minutes(1),
			credential: self.route.is_none().then(|| "upstream".into()),
			route: self.route.clone(),
			meter: Arc::new(Active {
				repo: self.repo.clone(),
				scope: scope.clone(),
				transfer,
			}),
		})))
	}
}

struct Active {
	repo: Arc<MemoryRepository>,
	scope: ScopeSettings,
	transfer: Transfer,
}

#[async_trait]
impl Meter for Active {
	async fn check_active(&self) -> Result<()> {
		self.transfer
			.check_active(&self.repo.snapshot(), &self.scope, Utc::now())
	}
	async fn charge(&self, _: Direction, _: usize) -> Result<()> {
		self.check_active().await
	}
	async fn finish(&self, _: u16, _: RequestTimes, _: Option<&str>) -> Result<()> {
		Ok(())
	}
}

fn reply(case: &str, body: &Value, headers: &HeaderMap, calls: &Mutex<Vec<Value>>) -> Response {
	if case == "broker" {
		assert!(!headers.contains_key("authorization"));
		assert_eq!(headers[broker::SECRET_CALL], "broker-only");
	} else {
		assert_eq!(headers["authorization"], "Bearer upstream");
		assert!(!headers.contains_key(broker::SECRET_CALL));
	}
	let id = &body["id"];
	let success =
		|result: Value| Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response();
	match body["method"].as_str() {
		Some("initialize") => {
			if case == "setup" {
				return StatusCode::SERVICE_UNAVAILABLE.into_response();
			}
			let mut response = success(json!({
				"protocolVersion":body["params"]["protocolVersion"],"capabilities":{"tools":{}},
				"serverInfo":{"name":"fixture","version":"1.0.0"}
			}));
			response
				.headers_mut()
				.insert("mcp-session-id", "session".parse().unwrap());
			return response;
		}
		Some(method) => {
			assert_eq!(headers["mcp-session-id"], "session");
			match method {
				"notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
				"tools/list" => {
					return success(json!({"tools":[{"name":"send",
                    "inputSchema":{"type":if case=="changed" {"string"} else {"object"}}}]}));
				}
				"tools/call" => calls
					.lock()
					.unwrap()
					.push(body["params"]["arguments"].clone()),
				_ => panic!("unexpected RPC"),
			}
		}
		None => {
			assert!(headers.contains_key("idempotency-key"));
			calls.lock().unwrap().push(body.clone());
		}
	}
	match case {
		"broker" if body.get("id").is_some() => success(json!({"content":[]})),
		"broker" | "idle" | "ok" => {
			Json(json!({"error":{"kind":"not_delivered"},"outcome":"failed"})).into_response()
		}
		"error" | "result" => success(json!({"content":[],"isError":case=="error"})),
		"bad" => success(json!({"isError":false})),
		"wrong" => {
			Json(json!({"jsonrpc":"2.0","id":"other","result":{"content":[]}})).into_response()
		}
		"rpc" | "params" => Json(json!({"jsonrpc":"2.0","id":id,
            "error":{"code":if case=="params"{-32602}else{-32603},"message":"call rejected"}}))
		.into_response(),
		"sse" | "truncated" => {
			let data = json!({"jsonrpc":"2.0","id":id,"result":{"content":[]}});
			let tail = if case == "truncated" { "" } else { "\n\n" };
			(
				[("content-type", "text/event-stream")],
				format!("data: {data}{tail}"),
			)
				.into_response()
		}
		status => (
			StatusCode::from_u16(status.parse().unwrap()).unwrap(),
			[("retry-after", "60")],
			"fixture failure",
		)
			.into_response(),
	}
}

async fn check(mcp: bool, case: &'static str, expected: OperationState, sent: bool) {
	let calls = Arc::new(Mutex::new(Vec::new()));
	let upstream = calls.clone();
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let origin = format!("http://{}", listener.local_addr().unwrap());
	let endpoint = format!("{origin}/send");
	let now = Utc::now();
	let (mut state, runs) = participants(1, now);
	let auth = runs[0];
	let owner = state.workspace.owner_identity_id;
	let connection_id = Uuid::new_v4().into();
	state
		.add_connection(
			owner,
			ConnectionScope {
				connection_id,
				workspace_id: auth.workspace_id,
				destinations: ["127.0.0.1".into()].into(),
				operations: ["send".into()].into(),
				revoked_at: None,
			},
		)
		.unwrap();
	let arguments = json!({"text":"hello","key":"approved"});
	let op = state
		.reserve_external(
			auth,
			Action {
				connection_id,
				request: None,
				operation: "send".into(),
				target: "inbox".into(),
				payload: Payload {
					destination: "127.0.0.1".into(),
					arguments: arguments.clone(),
				},
				effect: CallEffect::Changes,
				claim: None,
				attempt_id: None,
			},
			now,
		)
		.unwrap();
	let Approval::Consent { consent, .. } = state.approvals(owner).unwrap().pop().unwrap() else {
		panic!()
	};
	state
		.decide_consent(owner, auth.task_id, consent.id, &op.call(), true, now)
		.unwrap();
	let repo = Arc::new(MemoryRepository::new(state));
	let upstream_repo = repo.clone();
	let route = matches!(case, "broker" | "wrong_route").then(|| SecretRoute {
		workspace_id: if case == "wrong_route" {
			Uuid::new_v4().into()
		} else {
			auth.workspace_id
		},
		base: Url::parse(&format!("{origin}/v1/forward")).unwrap(),
		token: "broker-only".into(),
	});
	let app = Router::new().route(
		if route.is_some() {
			"/v1/forward/send"
		} else {
			"/send"
		},
		post(
			move |headers: HeaderMap, Json(body): Json<Value>| async move {
				let response = reply(case, &body, &headers, &upstream);
				if case == "idle" && (!mcp || body["method"] == "tools/call") {
					// The call has reached its recipient. A revocation while it is
					// waiting for the first byte must leave the result unknown.
					use aidash_application::ports::WorkspaceRepository;
					OutsideTx::test_root(async |outside| {
						upstream_repo
							.transact(outside, auth.workspace_id, move |state, now| {
								state.revoke_connection(owner, connection_id, now)
							})
							.await
					})
					.await
					.unwrap();
					return std::future::pending().await;
				}
				response
			},
		),
	);
	let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	let scope = ScopeSettings {
		id: ScopeId {
			workspace_id: auth.workspace_id,
			run_id: auth.run_id,
		},
		execution_generation: if case == "stale" {
			auth.generation.next().unwrap()
		} else {
			auth.generation
		},
		allowed_hosts: Default::default(),
		budget: Default::default(),
		anomaly: Default::default(),
		services: Some(["mail".into()].into()),
		operator_allows_all: false,
		tunnel_limits: Default::default(),
	};
	let replay = Replay::Idempotent;
	let configuration = if mcp {
		ToolConfig::Mcp {
			endpoint: endpoint.clone(),
			tool_name: "send".into(),
			replay,
			schema_digest: schema_digest(&json!({"type":"object"})),
			idempotency_argument: Some("key".into()),
		}
	} else {
		ToolConfig::Http {
			endpoint: endpoint.clone(),
			replay,
		}
	};
	let tools = HttpTools::new(
		auth.workspace_id,
		KeylessAccess::permitting(PermittedOrigins::parse([origin]).unwrap()),
		ToolClients::new().unwrap(),
	);
	let mut transport = WorkspaceTools {
		tools,
		credential: "opaque".into(),
		service: "mail".into(),
		expected: op.call(),
		configuration,
		authority: Arc::new(Authority {
			repo: repo.clone(),
			scope,
			endpoint,
			route,
		}),
	};
	if case == "target" {
		transport.expected.target = "changed".into();
	}
	let result = tokio::time::timeout(
		Duration::from_secs(10),
		OutsideTx::test_root(async |outside| {
			send_external(
				outside,
				&*repo,
				&transport,
				auth,
				op.id,
				CallEffect::Changes,
			)
			.await
		}),
	)
	.await
	.expect("revoked operation stalled")
	.unwrap();
	let OperationReply::Observed {
		state,
		output,
		retry_after,
	} = result
	else {
		panic!()
	};
	assert_eq!(state, expected, "{case} {output}");
	assert_eq!(
		repo.snapshot().tasks[&auth.task_id].operations[0].state,
		expected
	);
	assert_eq!(
		retry_after,
		(case == "429").then_some(Duration::from_secs(60))
	);
	if case == "422" {
		assert_eq!(output["error"]["body"], "fixture failure");
	}
	let observed = calls.lock().unwrap();
	assert_eq!(observed.len(), usize::from(sent), "{case}");
	if sent {
		assert_eq!(observed[0], arguments);
	}
	server.abort();
}

#[tokio::test]
async fn http_outcomes_split_failed_not_delivered_and_uncertain_calls() {
	for (case, expected) in [
		("ok", Succeeded),
		("422", FailedAfterSend),
		("429", DefinitelyNotSent),
		("408", DispatchedOutcomeUnknown),
		("idle", DispatchedOutcomeUnknown),
		("broker", Succeeded),
		("500", DispatchedOutcomeUnknown),
		("503", DispatchedOutcomeUnknown),
	] {
		check(false, case, expected, true).await;
	}
	for case in ["target", "stale", "wrong_route"] {
		check(false, case, DefinitelyNotSent, false).await;
	}
}

#[tokio::test]
async fn mcp_outcomes_split_failed_not_delivered_and_uncertain_calls() {
	for (case, expected) in [
		("result", Succeeded),
		("sse", Succeeded),
		("error", FailedAfterSend),
		("params", FailedAfterSend),
		("422", FailedAfterSend),
		("429", DefinitelyNotSent),
		("408", DispatchedOutcomeUnknown),
		("idle", DispatchedOutcomeUnknown),
		("broker", Succeeded),
		("500", DispatchedOutcomeUnknown),
		("rpc", DispatchedOutcomeUnknown),
		("wrong", DispatchedOutcomeUnknown),
		("bad", DispatchedOutcomeUnknown),
		("truncated", DispatchedOutcomeUnknown),
	] {
		check(true, case, expected, true).await;
	}
	for case in ["setup", "changed", "stale", "wrong_route"] {
		check(true, case, DefinitelyNotSent, false).await;
	}
}
