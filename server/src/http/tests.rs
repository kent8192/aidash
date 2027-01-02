//! The API as a signed-in browser uses it. Every JSON answer is held against the document that the
//! web client's own types make.
use super::*;
use crate::{
	api_schema::conformance::{answers, conforms},
	database::test_root,
	identity::People,
	registry::Runner,
	testing::{hire, rival, workspace},
};
use aidash_application::coordination::WorkspaceState;
use aidash_domain::{
	RunAuthority,
	budgets::{NewReservation, Payment, Purpose},
	ids::TaskId,
	message::{BoardEntryKind, NewMessage},
	provider::usage::{ProviderCost, ReportedUsage},
};
use aidash_integrations::runner::RunnerHttp;
use chrono::Utc;
use http_body_util::BodyExt;
use uuid::Uuid;

mod inspection;
mod lock_free;

/// One person's browser.
#[derive(Clone)]
pub(crate) struct Browser {
	pub store: Store,
	pub person: IdentityId,
	headers: HeaderMap,
}

impl Browser {
	/// `count` people who have signed in, one browser for each.
	pub async fn some<const COUNT: usize>(
		store: &mut Store,
		people: &People,
		outside: &mut OutsideTx,
		names: [&str; COUNT],
	) -> [Self; COUNT] {
		let mut signed_in = Vec::new();
		for name in names {
			signed_in.push(people.sign_in(store, outside, name).await);
		}
		let mut signed_in = signed_in.into_iter();
		[(); COUNT].map(|()| {
			let (person, headers) = signed_in.next().unwrap();
			Self {
				store: store.clone(),
				person,
				headers,
			}
		})
	}

	pub fn request(&self, method: &str, path: &str, body: Value) -> Request {
		let (path, query) = path.split_once('?').unwrap_or((path, ""));
		Request {
			method: method.into(),
			path: path.into(),
			headers: self.headers.clone(),
			body: if body.is_null() {
				Bytes::new()
			} else {
				body.to_string().into()
			},
			query: reqwest::Url::parse(&format!("http://test/?{query}"))
				.unwrap()
				.query_pairs()
				.into_owned()
				.collect(),
		}
	}

	pub async fn send(
		&self,
		outside: &mut OutsideTx,
		method: &str,
		path: &str,
		body: Value,
	) -> Result<Reply> {
		let request = self.request(method, path, body);
		Box::pin(dispatch(&self.store, outside, &request)).await
	}

	/// The JSON that the client is promised.
	pub async fn json(
		&self,
		outside: &mut OutsideTx,
		method: &str,
		path: &str,
		body: Value,
	) -> Value {
		let reply = match self.send(outside, method, path, body).await {
			Ok(reply) => reply,
			Err(error) => panic!("{method} {path}: {error:?}"),
		};
		assert_eq!(reply.status, StatusCode::OK, "{method} {path}");
		let value = serde_json::from_slice(&reply.body).unwrap();
		answers(method, path.split('?').next().unwrap(), &value);
		value
	}

	pub async fn get(&self, outside: &mut OutsideTx, path: &str) -> Value {
		self.json(outside, "GET", path, Value::Null).await
	}

	pub async fn post(&self, outside: &mut OutsideTx, path: &str, body: Value) -> Value {
		self.json(outside, "POST", path, body).await
	}

	pub async fn put(&self, outside: &mut OutsideTx, path: &str, body: Value) -> Value {
		self.json(outside, "PUT", path, body).await
	}

	/// The status of a request that is refused.
	pub async fn refused(
		&self,
		outside: &mut OutsideTx,
		method: &str,
		path: &str,
		body: Value,
	) -> u16 {
		match self.send(outside, method, path, body).await {
			Ok(reply) => panic!("{method} {path} was not refused: {:?}", reply.body),
			Err(error) => error.http_response().status.as_u16(),
		}
	}

	/// `body` is refused once it has `field` as well, and for nothing else.
	async fn unknown(&self, outside: &mut OutsideTx, path: &str, body: &Value, field: &str) {
		let mut body = body.clone();
		body[field] = json!(1);
		let Err(error) = self.send(outside, "POST", path, body).await else {
			panic!("{path} takes {field}");
		};
		let reason = error.to_string();
		assert!(
			reason.contains(&format!("unknown field `{field}`")),
			"{reason}"
		);
	}

	pub async fn delete(&self, outside: &mut OutsideTx, path: &str) {
		let reply = self.send(outside, "DELETE", path, Value::Null).await;
		assert_eq!(reply.unwrap().status, StatusCode::NO_CONTENT, "{path}");
	}

	/// The paths of a new Shared Tenant and its first Workspace.
	pub async fn tenant(&self, outside: &mut OutsideTx) -> (String, String) {
		let made = self
			.post(outside, "/api/tenants", json!({"label": "Books"}))
			.await;
		let id = |value: &Value| value["id"].as_str().unwrap().to_owned();
		(
			format!("/api/tenants/{}", id(&made["tenant"])),
			format!("/api/workspaces/{}", id(&made["default_workspace"])),
		)
	}
}

pub(super) fn workspace_of(path: &str) -> WorkspaceId {
	path.rsplit('/').next().unwrap().parse().unwrap()
}

fn task_of(task: &Value) -> TaskId {
	serde_json::from_value(task["id"].clone()).unwrap()
}

/// The web app offers only what the Runner of the deployment can start.
#[tokio::test]
async fn a_session_names_the_external_agents_that_the_deployment_can_run() {
	let (_db, mut store, _, _) = workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let [mut owner] = Browser::some(&mut store, &people, outside, ["owner"]).await;
		owner.store.runner = Some(Runner::at(RunnerHttp {
			endpoint: "https://runner.test".into(),
			tls: Default::default(),
		}));
		let session = owner.get(outside, "/api/session").await;
		let all = json!(["claude_code", "codex", "antigravity"]);
		assert_eq!(session["harnesses"], all);
		owner.store.runner = Some(Runner::without_external_agents());
		let session = owner.get(outside, "/api/session").await;
		assert_eq!(session["harnesses"], json!([]));
	})
	.await;
}

#[tokio::test]
async fn what_a_tenant_owns_is_listed_where_its_workspaces_may_use_it() {
	let (_db, mut store, _, _) = workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let [mut owner] = Browser::some(&mut store, &people, outside, ["owner"]).await;
		let session = owner.get(outside, "/api/session").await;
		let personal = session["default_tenant_id"].as_str().unwrap();
		assert_eq!(owner.get(outside, "/api/tenants").await[0]["id"], personal);
		assert_eq!(session["harnesses"], json!([]), "no Runner has them here");
		let (tenant, ws) = owner.tenant(outside).await;
		let at = |tail: &str| format!("{tenant}/{tail}");

		// A Connection without its key is there, and waits for it.
		let new = json!({
			"name": "Claude", "provider": "anthropic", "destinations": ["api.anthropic.com"],
			"operations": ["inference"], "workspace_scope": {"kind": "all"},
		});
		let made = owner.post(outside, &at("connections"), new).await;
		assert_eq!(made["state"], "pending");
		let connection = made["id"].as_str().unwrap().to_owned();
		let secret = at(&format!("connections/{connection}/secret"));
		let made = owner
			.post(outside, &secret, json!({"credential": "sk-1"}))
			.await;
		assert_eq!(made["state"], "active");
		assert!(!made.to_string().contains("sk-1"));

		// Aidash's own Agent Loop reaches models through OpenRouter only.
		let new = json!({
			"name": "Router", "provider": "openrouter", "destinations": ["openrouter.ai"],
			"operations": ["inference"], "workspace_scope": {"kind": "all"},
		});
		let router = owner.post(outside, &at("connections"), new).await;
		let router = router["id"].as_str().unwrap().to_owned();
		let secret = at(&format!("connections/{router}/secret"));
		owner
			.post(outside, &secret, json!({"credential": "sk-2"}))
			.await;
		let source = json!({"kind": "connection", "connection_id": router});
		let new =
			json!({"label": "Sonnet", "slug": "anthropic/claude-sonnet-5-6", "source": source});
		let model = owner.post(outside, &at("models"), new).await;
		assert_eq!(model["source"], source);
		let new = json!({"name": "Cite", "description": "Cites pages", "instructions": "Cite."});
		let skill = owner.post(outside, &at("skills"), new).await;
		let new = json!({
			"name": "Reader", "description": "Reads", "instructions": "Read.",
			"engine": {"kind": "internal_model", "model_id": model["id"]},
			"skill_ids": [skill["id"]], "plugin_ids": [], "removed_default_tools": [],
		});
		let agent = owner.post(outside, &at("agents"), new.clone()).await;
		assert_eq!(agent["skill_ids"], json!([skill["id"]]));
		let mut visitor = new;
		visitor["name"] = json!("Visitor");
		visitor["engine"] = json!({
			"kind": "external_acp", "harness": "claude_code", "model": null,
			"connection_id": connection,
		});
		// Without a Runner/Egress gateway that isolates credentials, External Agent registration
		// is refused at registration time (ADR 0295 OA6).
		assert_eq!(
			owner
				.refused(outside, "POST", &at("agents"), visitor.clone())
				.await,
			403
		);
		owner.store.runner = Some(Runner::with_gateway_only());
		owner.post(outside, &at("agents"), visitor.clone()).await;
		// Nobody's own account pays for a Shared Tenant.
		visitor["engine"]["connection_id"] = Value::Null;
		assert_eq!(
			owner.refused(outside, "POST", &at("agents"), visitor).await,
			422
		);

		let path = at(&format!("agents/{}", agent["id"].as_str().unwrap()));
		let patch = json!({"instructions": "Read twice."});
		let changed = owner.json(outside, "PATCH", &path, patch).await;
		assert_eq!(changed["id"], agent["id"]);
		assert_ne!(changed["version"], agent["version"]);
		assert_eq!(changed["name"], "Reader");
		let path = at(&format!("skills/{}", skill["id"].as_str().unwrap()));
		let changed = owner
			.json(
				outside,
				"PATCH",
				&path,
				json!({"description": "Cites chapters"}),
			)
			.await;
		assert_eq!(changed["instructions"], "Cite.");

		for list in ["connections", "models", "skills", "agents"] {
			let all = owner.get(outside, &at(list)).await;
			assert_eq!(
				owner.get(outside, &format!("{ws}/{list}")).await,
				all,
				"{list}"
			);
		}
		for list in ["plugins", "scripts"] {
			assert_eq!(owner.get(outside, &at(list)).await, json!([]));
			assert_eq!(owner.get(outside, &format!("{ws}/{list}")).await, json!([]));
		}
		// Another Workspace may use nothing of a Connection that is not for it.
		let new = json!({"label": "Aside"});
		let aside = owner.post(outside, &at("workspaces"), new).await;
		let only = json!({"workspace_scope": {
			"kind": "selected", "workspace_ids": [aside["id"]],
		}});
		let path = at(&format!("connections/{connection}"));
		let changed = owner.json(outside, "PATCH", &path, only.clone()).await;
		assert_eq!(changed["workspace_scope"], only["workspace_scope"]);
		let left = owner.get(outside, &format!("{ws}/connections")).await;
		assert_eq!(left.as_array().unwrap().len(), 1);
		assert_eq!(left[0]["id"], router);
		let left = owner.get(outside, &format!("{ws}/agents")).await;
		assert_eq!(left.as_array().unwrap().len(), 1);
		assert_eq!(left[0]["name"], "Reader");

		let path = at(&format!("agents/{}", agent["id"].as_str().unwrap()));
		owner.delete(outside, &path).await;
		let left = owner.get(outside, &at("agents")).await;
		assert_eq!(left.as_array().unwrap().len(), 1);

		// Only a Personal Tenant uses the accounts of a person.
		let plan = "plan-connections/chatgpt";
		assert_eq!(
			owner.refused(outside, "GET", &at(plan), Value::Null).await,
			403
		);
		let plan = owner
			.get(outside, &format!("/api/tenants/{personal}/{plan}"))
			.await;
		assert_eq!(plan["connection"], Value::Null);
		let accounts = format!("/api/tenants/{personal}/external-agent-profiles");
		assert_eq!(owner.get(outside, &accounts).await, json!([]));
		let status = owner.get(outside, &at("configurator/status")).await;
		assert_eq!(status["tenant_kind"], "shared");
		owner.get(outside, &tenant).await;
		owner.get(outside, "/api/previews/availability").await;
	})
	.await;
}

/// Upload `text` and give the id of the finished upload.
async fn upload(browser: &Browser, outside: &mut OutsideTx, ws: &str, text: &str) -> String {
	let mut request = browser.request("POST", &format!("{ws}/uploads"), Value::Null);
	let set = |request: &mut Request, name: &'static str, value: &str| {
		request.headers.insert(name, value.parse().unwrap());
	};
	set(&mut request, "tus-resumable", "1.0.0");
	set(&mut request, "upload-length", &text.len().to_string());
	// `filetype text/plain`
	set(&mut request, "upload-metadata", "filetype dGV4dC9wbGFpbg==");
	let made = dispatch(&browser.store, outside, &request).await.unwrap();
	assert_eq!(made.status, StatusCode::CREATED);
	let path = made.headers["location"].to_str().unwrap().to_owned();
	let mut request = browser.request("PATCH", &path, Value::Null);
	set(&mut request, "tus-resumable", "1.0.0");
	set(&mut request, "upload-offset", "0");
	set(
		&mut request,
		"content-type",
		"application/offset+octet-stream",
	);
	request.body = Bytes::from(text.to_owned());
	let sent = dispatch(&browser.store, outside, &request).await.unwrap();
	assert_eq!(sent.status, StatusCode::NO_CONTENT);
	path.rsplit('/').next().unwrap().to_owned()
}

#[tokio::test]
async fn a_file_and_the_whole_story_of_a_task_come_back_as_the_client_reads_them() {
	let (_db, mut store, _, _) = workspace().await;
	let people = People::start().await;
	let (owner, ws, task, message, content) = test_root(async |outside| {
		let [owner] = Browser::some(&mut store, &people, outside, ["owner"]).await;
		let session = owner.get(outside, "/api/session").await;
		let personal = session["default_tenant_id"].as_str().unwrap();
		assert_eq!(owner.get(outside, "/api/tenants").await[0]["id"], personal);
		assert_eq!(session["harnesses"], json!([]), "no Runner has them here");
		let (tenant, ws) = owner.tenant(outside).await;
		let at = |tail: &str| format!("{ws}/{tail}");
		let id = workspace_of(&ws);
		hire(&store, outside, id, "reader", "Read.").await;

		let upload_id = upload(&owner, outside, &ws, "Chapter one.").await;
		let new = json!({"upload_id": upload_id, "path": "book/one.txt"});
		let file = owner.post(outside, &at("files"), new).await;
		assert_eq!(owner.get(outside, &at("files")).await, json!([file]));
		let content = at(&format!(
			"files/{}/versions/1/content",
			file["id"].as_str().unwrap()
		));
		let reply = owner
			.send(outside, "GET", &content, Value::Null)
			.await
			.unwrap();
		assert_eq!(reply.body, "Chapter one.");
		assert_eq!(reply.headers["content-type"], "text/plain");
		assert_eq!(reply.headers["content-disposition"], "attachment");
		assert_eq!(reply.headers["x-content-type-options"], "nosniff");

		// The client names no Agents, so the Workspace's own are taken.
		let new = json!({
			"request": "Summarize the book", "initial_participants": 2, "max_concurrency": 4,
			"input_file_ids": [file["id"]],
		});
		let task = owner.post(outside, &at("tasks"), new).await;
		assert_eq!(task["max_concurrency"], 4);
		let task_id = task_of(&task);
		let at_task = |tail: &str| format!("{ws}/tasks/{task_id}{tail}");
		let auth = store
			.transact(outside, id, move |state, now| {
				let run = *state.task(task_id)?.runs.keys().next().unwrap();
				state.acquire(task_id, run, "worker", chrono::Duration::minutes(5), now)
			})
			.await
			.unwrap();
		let tenant_id = crate::testing::tenant_of(&store, outside, id).await;
		let claim = work(&store, outside, tenant_id, auth).await;

		let detail = owner.get(outside, &at_task("")).await;
		let runs = detail["runs"].as_array().unwrap();
		let of = |kind: &str| runs.iter().filter(|run| run["role_kind"] == kind).count();
		assert_eq!((of("participant"), of("goal_judge")), (2, 1));
		for run in runs {
			assert!(run["created_at"].is_string() && run["phase_changed_at"].is_string());
		}
		let story = owner.get(outside, &at_task("/timeline")).await;
		// The last grant of it, and the one before.
		for (list, generation) in [("claims", 2), ("past_claims", 1)] {
			assert_eq!(story[list].as_array().unwrap().len(), 1, "{list}");
			assert_eq!(story[list][0]["id"], json!(claim));
			assert_eq!(story[list][0]["claim_generation"], generation);
			assert!(story[list][0]["released_at"].is_string());
		}
		conforms("WorkClaim[]", &story["past_claims"]);
		assert_eq!(story["candidates"][0]["answer_text"], "A summary.");
		assert_eq!(story["approvals"], json!([]));

		let new = json!({"body": "Mention the author."});
		let message = owner.post(outside, &at_task("/messages"), new).await;
		owner.get(outside, &at_task("/messages")).await;
		owner.get(outside, &at_task("/messages?view=board")).await;
		owner.get(outside, &at_task("/claims")).await;
		owner.get(outside, &at_task("/candidates")).await;
		owner.get(outside, &at_task("/judgments")).await;
		owner.get(outside, &at_task("/artifacts")).await;
		owner.get(outside, &at("approvals")).await;
		let goal = json!({"text": "Summarize it in Japanese", "expected_revision": 1});
		let goal = owner.post(outside, &at_task("/goal"), goal).await;
		assert_eq!(goal["revision"], 2);
		let gone = owner
			.refused(outside, "PATCH", &at_task(""), json!({}))
			.await;
		assert_eq!(gone, 404, "nothing of a Task can be patched");
		// Every key that the client may read, and none besides.
		let mut spent = json!({
			"spent_nanocredits": 70_000, "unknown_cost_calls": 0, "included_calls": 0,
			"input_tokens": 5, "output_tokens": 3,
		});
		let usage = owner.get(outside, &at("usage")).await;
		let attempt = &usage["attempts"][0];
		assert!(attempt["created_at"].is_string() && attempt["settled_at"].is_string());
		let mut of_task = spent.clone();
		of_task["task_id"] = json!(task_id);
		of_task["title"] = json!("Summarize the book");
		assert_eq!(
			usage,
			json!({
				"month": Utc::now().format("%Y-%m").to_string(),
				"workspace": spent,
				"tasks": [of_task],
				"attempts": [{
					"attempt_id": attempt["attempt_id"], "task_id": task_id, "run_id": auth.run_id,
					"purpose": "work", "payment": "included", "state": "completed",
					"actual_nanocredits": 70_000, "model": "local",
					"input_tokens": 5, "output_tokens": 3, "cache_read_tokens": null,
					"created_at": attempt["created_at"], "settled_at": attempt["settled_at"],
				}],
			})
		);
		let of_tenant = owner.get(outside, &tenant).await;
		spent["month"] = usage["month"].clone();
		spent["stored_bytes"] = json!(0);
		assert_eq!(of_tenant["usage_summary"], spent);
		let stopped = owner.post(outside, &at_task("/stop"), json!({})).await;
		assert_eq!(stopped["status"], "stopped");
		let tasks = owner.get(outside, &at("tasks")).await;
		assert_eq!(tasks.as_array().unwrap().len(), 1);
		let inbox = owner.get(outside, "/api/inbox").await;
		assert_eq!(inbox, json!({"items": [], "total": 0}));
		(owner, ws, task_id, message, content)
	})
	.await;

	// None of what follows changes anything, so it waits for nobody who does.
	let rival = rival(&store, workspace_of(&ws)).await;
	let soon = std::time::Duration::from_secs(20);
	test_root(async |outside| {
		let mirrored = ["agents", "connections", "models", "skills"];
		let mirrored = mirrored.map(|what| format!("{ws}/{what}"));
		for path in [content, format!("{ws}/approvals")]
			.into_iter()
			.chain(mirrored)
		{
			let read = owner.send(outside, "GET", &path, Value::Null);
			let reply = tokio::time::timeout(soon, read)
				.await
				.unwrap_or_else(|_| panic!("{path} waited for the lock"))
				.unwrap();
			assert_eq!(reply.status, StatusCode::OK, "{path}");
		}
	})
	.await;

	// Both ways to follow it: a list for whoever asks once, and a stream.
	for path in [format!("{ws}/tasks/{task}/events"), format!("{ws}/events")] {
		let request = owner.request("GET", &path, Value::Null);
		let listed = tokio::time::timeout(soon, events::respond(owner.store.clone(), request))
			.await
			.unwrap_or_else(|_| panic!("{path} waited for the lock"))
			.unwrap();
		let listed = listed.into_body().collect().await.unwrap().to_bytes();
		let listed: Value = serde_json::from_slice(&listed).unwrap();
		answers("GET", &path, &listed);
		assert!(listed.as_array().unwrap().contains(&message), "{path}");

		let mut request = owner.request("GET", &path, Value::Null);
		request.headers.insert(
			"accept",
			http::HeaderValue::from_static("text/event-stream"),
		);
		let stream = events::respond(owner.store.clone(), request).await.unwrap();
		assert_eq!(stream.headers()["content-type"], "text/event-stream");
		let first = stream.into_body().frame().await.unwrap().unwrap();
		let first = String::from_utf8(first.into_data().unwrap().to_vec()).unwrap();
		assert!(first.contains("Mention the author."), "{path}: {first}");
	}
	rival.rollback().await.unwrap();
}

/// What a Run leaves behind: a page that it had twice and gave back, a Message, a Candidate and a paid call.
async fn work(
	store: &Store,
	outside: &mut OutsideTx,
	tenant_id: aidash_domain::TenantId,
	auth: RunAuthority,
) -> Uuid {
	let ws = auth.workspace_id;
	let actor = Actor {
		person: store
			.transact(outside, ws, move |state, _| {
				Ok(state.task(auth.task_id)?.task.requester_identity_id)
			})
			.await
			.unwrap(),
		subject: String::new(),
		email: None,
		run: Some(auth),
		script: None,
	};
	let mut act = async |tail: &[&str], body: Value| {
		let task = auth.task_id.to_string();
		let tail: Vec<_> = ["tasks", &task]
			.into_iter()
			.chain(tail.iter().copied())
			.collect();
		let request = Request {
			method: "POST".into(),
			path: String::new(),
			headers: HeaderMap::new(),
			body: body.to_string().into(),
			query: Default::default(),
		};
		let reply = tasks::handle(store, outside, &actor, ws, &tail, &request)
			.await
			.unwrap();
		serde_json::from_slice::<Value>(&reply.body).unwrap_or_default()
	};
	let page = json!({"resource_kind": "page", "resource_key": "one", "input_version": "v1"});
	let mut id = String::new();
	for _ in 0..2 {
		let claim = act(&["claims"], page.clone()).await;
		conforms("WorkClaim", &claim);
		id = claim["id"].as_str().unwrap().to_owned();
		let generation = json!({"claim_generation": claim["claim_generation"]});
		act(&["claims", &id, "release"], generation).await;
	}
	let answer = json!({"goal_revision": 1, "answer_text": "A summary.", "artifact_versions": []});
	act(&["candidates"], answer).await;
	store
		.transact(outside, ws, move |state, now| {
			let new = NewMessage {
				recipient_run_ids: vec![],
				priority: Default::default(),
				reason: None,
				task_seq: 0,
				id: Uuid::new_v4().into(),
				reply_to: None,
				board_kind: Some(BoardEntryKind::Finding),
				body: "The book has two parts.".into(),
				artifact_refs: Vec::new(),
			};
			state.post_run(auth, new, now)?;
			let attempt = Uuid::new_v4().into();
			let reservation = NewReservation {
				tenant_id,
				attempt_id: attempt,
				authority: auth,
				purpose: Purpose::Participant,
				request_digest: "e".repeat(64),
				payment: Payment::Included,
			};
			let route = aidash_application::coordination::InferenceRoute {
				model: "local".into(),
				connection_id: None,
			};
			state.reserve_inference(reservation, route, now)?;
			let report = ReportedUsage {
				input_tokens: Some(5),
				output_tokens: Some(3),
				cost: Some(ProviderCost {
					nanocredits: 70_000,
					upstream_nanocredits: None,
				}),
				..Default::default()
			};
			state.record_usage(attempt, report, now)
		})
		.await
		.unwrap();
	id.parse().unwrap()
}

#[tokio::test]
async fn notes_records_and_duties_are_written_with_the_bodies_the_client_sends() {
	let (_db, mut store, _, _) = workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let [owner] = Browser::some(&mut store, &people, outside, ["owner"]).await;
		let (_, ws) = owner.tenant(outside).await;
		let at = |tail: &str| format!("{ws}/{tail}");
		hire(&store, outside, workspace_of(&ws), "reader", "Read.").await;

		let note = json!({"title": "House style", "body": "Short sentences.", "tags": ["style"]});
		let mut saved = owner.post(outside, &at("memory/notes"), note).await;
		let path = at(&format!("memory/notes/{}", saved["id"].as_str().unwrap()));
		let patch = json!({
			"title": "House style", "body": "Very short sentences.", "tags": [],
			"expected_revision": saved["revision"],
		});
		saved = owner.json(outside, "PATCH", &path, patch).await;
		assert_eq!(
			owner.get(outside, &at("memory/notes")).await[0]["id"],
			saved["id"]
		);
		let found = owner.get(outside, &at("memory/search?q=sentences")).await;
		assert_eq!(found["notes"][0]["id"], saved["id"]);
		owner.delete(outside, &path).await;

		let new = json!({
			"label": "Books", "slug": "books",
			"rules": [{"field_path": "title", "kind": "required"}],
		});
		let books = owner.post(outside, &at("collections"), new).await;
		assert_eq!(books["rules"][0]["kind"], "required");
		owner.get(outside, &at("collections")).await;
		let new = json!({
			"data": {"title": "Emma"}, "expected_version": 0, "idempotency_key": "one",
		});
		let record = owner
			.post(outside, &at("collections/books/records"), new)
			.await;
		let path = at(&format!(
			"collections/books/records/{}",
			record["id"].as_str().unwrap()
		));
		let patch = json!({
			"patch": {"year": 1815}, "expected_version": record["version"],
			"idempotency_key": "two",
		});
		let record = owner.json(outside, "PATCH", &path, patch).await;
		assert_eq!(record["data"], json!({"title": "Emma", "year": 1815}));
		owner.get(outside, &at("collections/books/records")).await;

		let definition = json!({
			"title": "Morning news", "goal": "Report what is new", "input": {},
			"roster":[{"agent":{"agent_id":"reader","agent_version":"1.0.0"},"count":1,"auto_update":false}],"trigger": {
				"trigger_kind": "schedule",
				"trigger_config": {"kind": "cron", "expression": "0 7 * * *", "time_zone": "Asia/Tokyo"},
			},
			"connection_id": null, "poll_script_tool_id": null, "filter_script_tool_id": null,
			"coalesce_by_key": false, "initial_participants": 1, "max_concurrency": 2,
		});
		let duty = owner.post(outside, &at("duties"), definition.clone()).await;
		owner
			.unknown(
				outside,
				&at("duties"),
				&definition,
				"budget_limit_nanocredits",
			)
			.await;
		assert_eq!(duty["definition"], definition);
		let at_duty = |tail: &str| at(&format!("duties/{}/{tail}", duty["id"].as_str().unwrap()));
		let enabled = owner.post(outside, &at_duty("enable"), definition).await;
		assert_eq!(enabled["status"], "enabled");
		assert_eq!(enabled["definition"]["max_concurrency"], 2);
		owner.post(outside, &at_duty("stop"), json!({})).await;
		let duties = owner.get(outside, &at("duties")).await;
		assert_eq!(duties[0]["status"], "stopped");
	})
	.await;
}

#[tokio::test]
async fn a_task_takes_every_agent_there_is_unless_it_names_some() {
	let (_db, mut store, _, _) = workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let [owner] = Browser::some(&mut store, &people, outside, ["owner"]).await;
		let (_, ws) = owner.tenant(outside).await;
		let tasks = format!("{ws}/tasks");
		let new =
			|agents: i32| json!({"request": "Read", "initial_participants": agents, "max_concurrency": agents});
		hire(&store, outside, workspace_of(&ws), "first", "Read.").await;
		owner.post(outside, &tasks, new(1)).await;
		for gone in ["budget_limit_nanocredits", "judge_headroom_nanocredits"] {
			owner.unknown(outside, &tasks, &new(1), gone).await;
		}
		// Whoever worked on the last one says nothing about the next.
		let second = hire(&store, outside, workspace_of(&ws), "second", "Read.").await;
		let mut named = new(1);
		named["agents"] = json!([second]);
		owner.post(outside, &tasks, named).await;
		let task = owner.post(outside, &tasks, new(2)).await;
		let path = format!("{tasks}/{}", task["id"].as_str().unwrap());
		let detail = owner.get(outside, &path).await;
		let mut took: Vec<_> = detail["runs"]
			.as_array()
			.unwrap()
			.iter()
			.map(|run| run["agent_id"].as_str().unwrap())
			.collect();
		took.sort_unstable();
		assert_eq!(took, ["first", "second"]);
	})
	.await;
}

async fn stream_task(
	db: &mut Store,
	people: &People,
	outside: &mut OutsideTx,
	count: u32,
) -> (Browser, String, TaskId) {
	let [owner] = Browser::some(db, people, outside, ["owner"]).await;
	let (_, ws) = owner.tenant(outside).await;
	hire(db, outside, workspace_of(&ws), "reader", "Read.").await;
	let task = owner
		.post(
			outside,
			&format!("{ws}/tasks"),
			json!({"request":"Read","initial_participants":count,"max_concurrency":count}),
		)
		.await;
	(owner, ws, task_of(&task))
}

async fn next_frame(stream: &mut ResponseBody) -> String {
	let frame = stream
		.body_mut()
		.frame()
		.await
		.unwrap()
		.unwrap()
		.into_data()
		.unwrap();
	String::from_utf8(frame.to_vec()).unwrap()
}

async fn first_frame(browser: &Browser, path: &str, after: Option<&str>) -> String {
	let mut req = browser.request("GET", path, Value::Null);
	if let Some(cursor) = after {
		req.headers.insert("last-event-id", cursor.parse().unwrap());
	}
	let mut stream = events::respond(browser.store.clone(), req).await.unwrap();
	next_frame(&mut stream).await
}

#[tokio::test]
async fn a_late_commit_with_an_older_activity_resumes_both_streams() {
	use crate::{store, tasks_db};
	use aidash_domain::run_activity::{NewActivity, RunActivityKind};
	let (_fixture, mut db, _, _) = workspace().await;
	let people = People::start().await;
	let (browser, ws, task, runs, message) = test_root(async |outside| {
		let (browser, ws, task) = stream_task(&mut db, &people, outside, 2).await;
		let detail = browser.get(outside, &format!("{ws}/tasks/{task}")).await;
		let runs = detail["runs"]
			.as_array()
			.unwrap()
			.iter()
			.map(|r| serde_json::from_value::<aidash_domain::RunId>(r["id"].clone()).unwrap())
			.collect::<Vec<_>>();
		let message = browser
			.post(
				outside,
				&format!("{ws}/tasks/{task}/messages"),
				json!({"body":"First"}),
			)
			.await;
		(
			browser,
			ws,
			task,
			runs,
			message["id"].as_str().unwrap().to_owned(),
		)
	})
	.await;
	let id = workspace_of(&ws);
	let (early, late) = (runs[0], runs[1]);
	let record = move |s: &mut WorkspaceState, run, now, label: &str| {
		s.record_activity(
			task,
			run,
			NewActivity {
				kind: RunActivityKind::CoordinationCall,
				label: label.into(),
				status: None,
				started_at: now,
				finished_at: Some(now),
				usage: Default::default(),
				payload: Default::default(),
			},
		)?;
		Ok::<_, aidash_application::Error>(s.task(task)?.activities.last().unwrap().id)
	};
	let (staged, ready) = tokio::sync::oneshot::channel();
	let (release, continue_commit) = tokio::sync::oneshot::channel();
	let writer = db.clone();
	let person = browser.person;
	let second = database::provider_io::isolated_task(async move {
		test_root(async |outside| {
			writer
				.workspace_tx(outside, id, async move |tx| {
					let (mut before, _) = store::load(tx, id).await?;
					before.tasks.clear();
					let loaded = tasks_db::Conversations::Loaded;
					let metadata = tasks_db::load(tx, &mut before, Some(task), loaded).await?;
					let mut after = before.clone();
					let now = store::clock(tx).await?;
					after.post_person(
						person,
						task,
						NewMessage {
							id: Uuid::now_v7().into(),
							body: "Late message".into(),
							recipient_run_ids: vec![],
							priority: Default::default(),
							reason: None,
							task_seq: 0,
							reply_to: None,
							board_kind: None,
							artifact_refs: vec![],
						},
						now,
					)?;
					let older = record(&mut after, late, now, "Late publication")?;
					// The Message FK would hold a key-share lock on the Task and block A's
					// scoped write. Stage B's IDs and timestamps before taking that lock.
					staged.send(older).unwrap();
					continue_commit.await.unwrap();
					tasks_db::save(tx, &before, &after, metadata, now).await?;
					tasks_db::stream::publish(tx, &before, &after, now).await
				})
				.await
				.unwrap();
		})
		.await;
	});
	let paths = [
		format!("{ws}/events/stream"),
		format!("{ws}/tasks/{task}/events/stream"),
	];
	let first = async {
		let older = ready.await.unwrap();
		let newer = test_root(async |outside| {
			db.transact_task(outside, id, task, |s, now| {
				record(s, early, now, "Early publication")
			})
			.await
			.unwrap()
		})
		.await;
		assert!(older < newer);
		let mut cursors = Vec::new();
		for path in &paths {
			let first = first_frame(&browser, path, None).await;
			assert!(first.contains("Early publication"));
			assert!(!first.contains("Late publication"));
			let ids: Vec<_> = first
				.lines()
				.filter_map(|l| l.strip_prefix("id: s."))
				.map(|seq| seq.parse::<i64>().unwrap())
				.collect();
			assert_eq!(ids.len(), 3, "{first}");
			assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
			cursors.push(format!("s.{}", ids[2]));
		}
		release.send(()).unwrap();
		(cursors, newer)
	};
	let ((cursors, newer), ()) = tokio::time::timeout(
		std::time::Duration::from_secs(20),
		futures_util::future::join(first, second),
	)
	.await
	.unwrap();
	for (path, cursor) in paths.iter().zip(cursors) {
		for resume in [
			cursor.clone(),
			format!("{message}.{newer}"),
			format!("-.{newer}"),
		] {
			let next = first_frame(&browser, path, Some(&resume)).await;
			assert_eq!(next.matches("event: activity").count(), 1, "{next}");
			assert!(next.contains("Late publication") && !next.contains("Early publication"));
			assert_eq!(next.matches("event: message").count(), 1);
			assert!(next.contains("Late message") && !next.contains("First"));
			let seq = next
				.lines()
				.next()
				.unwrap()
				.strip_prefix("id: s.")
				.unwrap()
				.parse::<i64>()
				.unwrap();
			assert!(seq > cursor[2..].parse::<i64>().unwrap());
		}
		let next = first_frame(&browser, path, Some(&message)).await;
		assert_eq!(next.matches("event: message").count(), 1);
		assert!(next.contains("Late message") && !next.contains("First"));
		assert_eq!(next.matches("event: activity").count(), 2);
		let missing = first_frame(&browser, path, Some(&Uuid::new_v4().to_string())).await;
		assert_eq!(missing.matches("event: message").count(), 2);
		let request = || {
			let mut req =
				browser.request("GET", path.strip_suffix("/stream").unwrap(), Value::Null);
			req.headers.insert("last-event-id", cursor.parse().unwrap());
			req
		};
		let reply = events::respond(browser.store.clone(), request())
			.await
			.unwrap();
		let body = reply.into_body().collect().await.unwrap().to_bytes();
		let messages: Vec<Value> = serde_json::from_slice(&body).unwrap();
		assert_eq!(messages.len(), 1);
		assert_eq!(messages[0]["body"], "Late message");
		let mut request = request();
		request
			.headers
			.insert("accept", "text/event-stream".parse().unwrap());
		let mut stream = events::respond(browser.store.clone(), request)
			.await
			.unwrap();
		let resumed = next_frame(&mut stream).await;
		assert!(resumed.contains("Late message") && !resumed.contains("Early publication"));
		assert_eq!(resumed.matches("event: activity").count(), 1);
	}
}

#[tokio::test]
async fn task_stream_reports_interruptions_presentations_and_peer_waits_without_a_new_cursor() {
	use aidash_domain::{PeerWait, PeerWaitCondition};
	let (_fixture, mut db, _, _) = workspace().await;
	let people = People::start().await;
	let (owner, path, run) = test_root(async |outside| {
		let (owner, ws, task) = stream_task(&mut db, &people, outside, 1).await;
		let id = workspace_of(&ws);
		let run = db
			.transact_task(outside, id, task, |s, now| {
				let run = *s.task(task)?.runs.keys().next().unwrap();
				s.acquire(task, run, "worker", chrono::Duration::minutes(3), now)
			})
			.await
			.unwrap();
		let path = format!("{ws}/tasks/{task}");
		owner
			.post(
				outside,
				&format!("{path}/goal"),
				json!({"text":"Summarize","expected_revision":1}),
			)
			.await;
		(owner, path, run)
	})
	.await;
	let request = owner.request("GET", &format!("{path}/events/stream"), Value::Null);
	let mut stream = events::respond(db.clone(), request).await.unwrap();
	let first = next_frame(&mut stream).await;
	assert!(first.contains("event: notice") && first.contains(r#""kind":"goal_revised""#));
	assert!(first.contains(r#""delivery_state":"pending""#));
	let change = async |apply: fn(
		&mut WorkspaceState,
		RunAuthority,
		chrono::DateTime<Utc>,
	) -> aidash_application::Result<()>| {
		test_root(async |outside| {
			db.transact_task(outside, run.workspace_id, run.task_id, |s, now| {
				apply(s, run, now)
			})
			.await
			.unwrap();
		})
		.await;
	};
	let refresh = async |stream: &mut ResponseBody| {
		let update = next_frame(stream).await;
		assert!(!update.contains("id: s."), "{update}");
		assert!(update.contains("event: state"), "{update}");
		update
	};
	change(|s, run, now| {
		let notice = s.next_urgent(run, now)?.unwrap();
		assert!(s.note_urgent_interruption(run, notice.id, now)?);
		Ok(())
	})
	.await;
	assert!(refresh(&mut stream).await.contains(r#""interrupted_at":""#));
	change(|s, run, now| s.turn(run, now).map(|_| ())).await;
	assert!(
		refresh(&mut stream)
			.await
			.contains(r#""delivery_state":"presented""#)
	);
	change(|s, run, now| {
		s.peer_wait(
			run,
			PeerWait {
				any_of: vec![PeerWaitCondition::Elapsed { seconds: 120 }],
				timeout_seconds: Some(300),
			},
			now,
		)?;
		Ok(())
	})
	.await;
	assert!(!refresh(&mut stream).await.contains("event: notice"));
}

#[tokio::test]
async fn an_mcp_client_signs_in_through_oauth_and_works_over_http_within_selected_tenants() {
	use crate::identity::mcp_oauth::tests::CimdServer;
	use secrecy::SecretString;
	use tokio::{net::TcpListener, sync::watch};

	let (_fixture, mut store, _, _) = workspace().await;
	let people = People::start().await;
	let (cimd, client_id) =
		CimdServer::start("Integrated Editor", vec!["http://127.0.0.1/callback"]).await;
	cimd.permit(&mut store);

	let (owner, personal_tenant, shared_tenant, shared_ws) = test_root(async |outside| {
		let [owner] = Browser::some(&mut store, &people, outside, ["owner"]).await;
		let session = owner.get(outside, "/api/session").await;
		let personal_tenant = session["default_tenant_id"].as_str().unwrap().to_owned();
		let personal_ws = session["default_workspace_id"].as_str().unwrap().to_owned();
		hire(
			&store,
			outside,
			personal_ws.parse().unwrap(),
			"personal-reader",
			"Read.",
		)
		.await;
		let (shared_path, shared_ws_path) = owner.tenant(outside).await;
		let shared_tenant = shared_path.rsplit('/').next().unwrap().to_owned();
		let shared_ws = shared_ws_path.rsplit('/').next().unwrap().to_owned();
		hire(
			&store,
			outside,
			shared_ws.parse().unwrap(),
			"shared-reader",
			"Read.",
		)
		.await;
		(owner, personal_tenant, shared_tenant, shared_ws)
	})
	.await;

	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let base = format!("http://{}", listener.local_addr().unwrap());
	let (stop_tx, stop_rx) = watch::channel(false);
	let server_store = store.clone();
	let server_task = tokio::spawn(async move {
		serve(server_store, listener, stop_rx, false).await.unwrap();
	});

	let http = reqwest::Client::builder()
		.redirect(reqwest::redirect::Policy::none())
		.no_proxy()
		.build()
		.unwrap();

	let unauth = http
		.post(format!("{base}/mcp"))
		.json(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}))
		.send()
		.await
		.unwrap();
	assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
	let challenge = unauth.headers()["www-authenticate"].to_str().unwrap();
	assert!(challenge.contains("/.well-known/oauth-protected-resource/mcp"));

	let prm: Value = http
		.get(format!("{base}/.well-known/oauth-protected-resource/mcp"))
		.send()
		.await
		.unwrap()
		.json()
		.await
		.unwrap();
	answers("GET", "/.well-known/oauth-protected-resource/mcp", &prm);
	let asm: Value = http
		.get(format!("{base}/.well-known/oauth-authorization-server"))
		.send()
		.await
		.unwrap()
		.json()
		.await
		.unwrap();
	answers("GET", "/.well-known/oauth-authorization-server", &asm);
	let origin = asm["issuer"].as_str().unwrap().to_owned();

	let verifier = "integrated-mcp-pkce-verifier-0123456789abcdef0123456789";
	let challenge_s256 =
		aidash_application::provider_authorization::challenge(&SecretString::from(verifier));
	let redirect_uri = "http://127.0.0.1:49152/callback";
	let authorize_res = http
		.get(format!("{base}/oauth/authorize"))
		.query(&[
			("response_type", "code"),
			("client_id", client_id.as_str()),
			("redirect_uri", redirect_uri),
			("code_challenge", challenge_s256.as_str()),
			("code_challenge_method", "S256"),
			("state", "e2e-state"),
			("resource", &format!("{origin}/mcp")),
		])
		.send()
		.await
		.unwrap();
	assert_eq!(authorize_res.status(), StatusCode::SEE_OTHER);
	let consent_loc = authorize_res.headers()["location"]
		.to_str()
		.unwrap()
		.to_owned();
	let request_id = reqwest::Url::parse(&format!("{base}{consent_loc}"))
		.unwrap()
		.query_pairs()
		.find(|(k, _)| k == "request")
		.unwrap()
		.1
		.into_owned();

	let consent_get = http
		.get(format!("{base}{consent_loc}"))
		.headers(owner.headers.clone())
		.send()
		.await
		.unwrap();
	assert_eq!(consent_get.status(), StatusCode::OK);
	let consent_html = consent_get.text().await.unwrap();
	assert!(consent_html.contains("Integrated Editor"));

	let csrf = owner.headers["x-aidash-csrf"].to_str().unwrap();
	let consent_body = format!(
		"request={request_id}&csrf={csrf}&decision=allow&tenant_id={personal_tenant}&tenant_id={shared_tenant}"
	);
	let consent_post = http
		.post(format!("{base}/oauth/consent"))
		.headers(owner.headers.clone())
		.header("content-type", "application/x-www-form-urlencoded")
		.body(consent_body)
		.send()
		.await
		.unwrap();
	assert_eq!(consent_post.status(), StatusCode::SEE_OTHER);
	let callback_url =
		reqwest::Url::parse(consent_post.headers()["location"].to_str().unwrap()).unwrap();
	let code = callback_url
		.query_pairs()
		.find(|(k, _)| k == "code")
		.unwrap()
		.1
		.into_owned();

	let token_res = http
		.post(format!("{base}/oauth/token"))
		.header("content-type", "application/x-www-form-urlencoded")
		.body(format!(
			"grant_type=authorization_code&code={code}&client_id={}&redirect_uri={}&code_verifier={verifier}",
			percent_encoding::utf8_percent_encode(&client_id, percent_encoding::NON_ALPHANUMERIC),
			percent_encoding::utf8_percent_encode(redirect_uri, percent_encoding::NON_ALPHANUMERIC),
		))
		.send()
		.await
		.unwrap();
	assert_eq!(token_res.status(), StatusCode::OK);
	let tokens: Value = token_res.json().await.unwrap();
	answers("POST", "/oauth/token", &tokens);
	let access_token = tokens["access_token"].as_str().unwrap().to_owned();

	let api_rejected = http
		.get(format!("{base}/api/workspaces"))
		.bearer_auth(&access_token)
		.send()
		.await
		.unwrap();
	assert_eq!(api_rejected.status(), StatusCode::UNAUTHORIZED);

	let init_res = http
		.post(format!("{base}/mcp"))
		.bearer_auth(&access_token)
		.json(&json!({
			"jsonrpc": "2.0",
			"id": 1,
			"method": "initialize",
			"params": {
				"protocolVersion": "2026-07-28",
				"capabilities": {},
				"clientInfo": {"name": "e2e", "version": "1.0"}
			}
		}))
		.send()
		.await
		.unwrap();
	assert_eq!(init_res.status(), StatusCode::OK);
	let mcp_session = init_res.headers()["mcp-session-id"]
		.to_str()
		.unwrap()
		.to_owned();

	let start_res: Value = http
		.post(format!("{base}/mcp"))
		.bearer_auth(&access_token)
		.header("mcp-session-id", &mcp_session)
		.json(&json!({
			"jsonrpc": "2.0",
			"id": 2,
			"method": "tools/call",
			"params": {
				"name": "start_task",
				"arguments": {
					"workspace_id": shared_ws,
					"request": "Summarize via HTTP MCP",
					"initial_participants": 1,
					"max_concurrency": 1
				}
			}
		}))
		.send()
		.await
		.unwrap()
		.json()
		.await
		.unwrap();
	assert_ne!(start_res["result"]["isError"], json!(true), "{start_res}");

	test_root(async |outside| {
		let tasks = owner
			.get(outside, &format!("/api/workspaces/{shared_ws}/tasks"))
			.await;
		assert_eq!(
			tasks[0]["mcp_client"],
			json!({"client_id": client_id, "client_name": "Integrated Editor"})
		);

		let clients = owner.get(outside, "/api/mcp-clients").await;
		assert_eq!(clients.as_array().unwrap().len(), 1);
		let mcp_client_id = clients[0]["id"].as_str().unwrap().to_owned();

		let disabled = owner
			.json(
				outside,
				"PATCH",
				&format!("/api/tenants/{shared_tenant}"),
				json!({"mcp_clients_enabled": false}),
			)
			.await;
		assert_eq!(disabled["mcp_clients_enabled"], false);

		let blocked: Value = http
			.post(format!("{base}/mcp"))
			.bearer_auth(&access_token)
			.header("mcp-session-id", &mcp_session)
			.json(&json!({
				"jsonrpc": "2.0",
				"id": 3,
				"method": "tools/call",
				"params": {
					"name": "list_tasks",
					"arguments": {"workspace_id": shared_ws}
				}
			}))
			.send()
			.await
			.unwrap()
			.json()
			.await
			.unwrap();
		assert_eq!(blocked["result"]["isError"], json!(true), "{blocked}");

		let patched = owner
			.json(
				outside,
				"PATCH",
				&format!("/api/mcp-clients/{mcp_client_id}"),
				json!({"selected_tenant_ids": [personal_tenant]}),
			)
			.await;
		assert_eq!(patched["selected_tenant_ids"], json!([personal_tenant]));

		owner
			.delete(outside, &format!("/api/mcp-clients/{mcp_client_id}"))
			.await;
		assert_eq!(owner.get(outside, "/api/mcp-clients").await, json!([]));
	})
	.await;

	let after_revoke = http
		.post(format!("{base}/mcp"))
		.bearer_auth(&access_token)
		.header("mcp-session-id", &mcp_session)
		.json(&json!({"jsonrpc": "2.0", "id": 4, "method": "tools/list"}))
		.send()
		.await
		.unwrap();
	assert_eq!(after_revoke.status(), StatusCode::UNAUTHORIZED);

	let _ = stop_tx.send(true);
	server_task.await.unwrap();
}
