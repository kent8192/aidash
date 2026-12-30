//! The API as a signed-in browser uses it. Every JSON answer is held against the document that the
//! web client's own types make.
use super::*;
use crate::{
	api_schema::conformance::{answers, conforms},
	database::test_root,
	identity::People,
	testing::{hire, rival, workspace},
};
use aidash_domain::{
	RunAuthority,
	budgets::{NewReservation, Purpose},
	ids::TaskId,
	message::{BoardEntryKind, NewMessage},
	provider::usage::{ProviderCost, ReportedUsage},
};
use http_body_util::BodyExt;
use rstest::rstest;
use uuid::Uuid;

/// One person's browser.
#[derive(Clone)]
pub(super) struct Browser {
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

#[tokio::test]
async fn what_a_tenant_owns_is_listed_where_its_workspaces_may_use_it() {
	let (_db, mut store, _, _) = workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let [owner] = Browser::some(&mut store, &people, outside, ["owner"]).await;
		let session = owner.get(outside, "/api/session").await;
		let personal = session["default_tenant_id"].as_str().unwrap();
		assert_eq!(owner.get(outside, "/api/tenants").await[0]["id"], personal);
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
		let (_, ws) = owner.tenant(outside).await;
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
		let limit = json!({"budget_limit_nanocredits": 5_000_000_000_i64});
		let task = owner.json(outside, "PATCH", &at_task(""), limit).await;
		assert_eq!(task["budget_limit_nanocredits"], 5_000_000_000_i64);
		let usage = owner.get(outside, &at("usage")).await;
		assert_eq!(usage["attempts"][0]["actual_nanocredits"], 70_000);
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
		for path in [content, format!("{ws}/approvals")] {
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
				estimate_nanocredits: 100_000,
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
			"trigger": {
				"trigger_kind": "schedule",
				"trigger_config": {"kind": "cron", "expression": "0 7 * * *", "time_zone": "Asia/Tokyo"},
			},
			"connection_id": null, "poll_script_tool_id": null, "filter_script_tool_id": null,
			"coalesce_by_key": false, "initial_participants": 1, "max_concurrency": 2,
			"budget_limit_nanocredits": null,
		});
		let duty = owner.post(outside, &at("duties"), definition.clone()).await;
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

/// Whichever Budget stopped a Run, more room in it is enough for the Run to go on.
#[rstest]
#[case::of_the_tenant(true)]
#[case::of_the_workspace(false)]
#[tokio::test]
async fn a_raised_budget_wakes_the_run_that_waited_for_it(#[case] is_tenants: bool) {
	let (_db, mut store, _, _) = workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let [owner] = Browser::some(&mut store, &people, outside, ["owner"]).await;
		let (tenant, ws) = owner.tenant(outside).await;
		let id = workspace_of(&ws);
		let path = if is_tenants { &tenant } else { &ws };
		hire(&store, outside, id, "reader", "Read.").await;
		let new = json!({"request": "Read", "initial_participants": 1, "max_concurrency": 1});
		let task = owner.post(outside, &format!("{ws}/tasks"), new).await;
		let task = task_of(&task);
		let budget = |amount: i64| json!({"monthly_budget_nanocredits": amount});
		// What is kept for the Goal judge comes out of the same Budget.
		let little = aidash_domain::task::DEFAULT_JUDGE_HEADROOM_NANOCREDITS;
		owner
			.json(outside, "PATCH", path, budget(little + 500_000))
			.await;
		store
			.transact(outside, id, move |state, now| {
				let run = *state.task(task)?.runs.keys().next().unwrap();
				let lease = chrono::Duration::minutes(5);
				let auth = state.acquire(task, run, "worker", lease, now)?;
				state.wait_budget(auth, 1_000_000, now)
			})
			.await
			.unwrap();
		assert_eq!(
			store.worker_demand(outside).await.unwrap().released_waits,
			0
		);
		let detail = owner.get(outside, &format!("{ws}/tasks/{task}")).await;
		assert_eq!(detail["runs"][0]["wait_reason"], "budget");
		let inbox = owner.get(outside, "/api/inbox").await;
		assert_eq!(inbox["items"][0]["kind"], "budget_exhausted");

		owner
			.json(outside, "PATCH", path, budget(little + 1_000_000))
			.await;
		assert_eq!(
			store.worker_demand(outside).await.unwrap().released_waits,
			1
		);
		let next = store
			.transact(outside, id, |state, now| {
				state.acquire_next("worker", chrono::Duration::minutes(5), now)
			})
			.await
			.unwrap();
		assert_eq!(next.map(|auth| auth.task_id), Some(task));
	})
	.await;
}

#[tokio::test]
async fn a_member_keeps_no_more_for_the_judge_than_usual_without_a_workspace_budget() {
	let (_db, mut store, _, _) = workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let names = ["owner", "member"];
		let [owner, member] = Browser::some(&mut store, &people, outside, names).await;
		let (tenant, ws) = owner.tenant(outside).await;
		let invite = json!({
			"role": "member", "workspace_ids": [], "history_disclosure_accepted": true,
		});
		let invitation = owner
			.post(outside, &format!("{tenant}/invitations"), invite)
			.await;
		let accept = format!(
			"/api/invitations/{}/accept",
			invitation["token"].as_str().unwrap()
		);
		let yes = json!({"history_disclosure_accepted": true});
		member.post(outside, &accept, yes).await;
		hire(&store, outside, workspace_of(&ws), "first", "Read.").await;

		let usual = aidash_domain::task::DEFAULT_JUDGE_HEADROOM_NANOCREDITS;
		let tasks = format!("{ws}/tasks");
		let new = |headroom: Option<i64>, limit: Option<i64>| {
			let mut new =
				json!({"request": "Read", "initial_participants": 1, "max_concurrency": 1});
			if let Some(kept) = headroom {
				new["judge_headroom_nanocredits"] = json!(kept);
			}
			if let Some(limit) = limit {
				new["budget_limit_nanocredits"] = json!(limit);
			}
			new
		};
		let much = new(Some(usual + 1), None);
		assert_eq!(
			member.refused(outside, "POST", &tasks, much.clone()).await,
			403
		);
		let task = member.post(outside, &tasks, new(Some(usual), None)).await;
		assert_eq!(task["judge_headroom_nanocredits"], usual);
		// A high limit does not raise it by itself either.
		let task = member
			.post(outside, &tasks, new(None, Some(usual * 100)))
			.await;
		assert_eq!(task["judge_headroom_nanocredits"], usual);
		let task = owner.post(outside, &tasks, much.clone()).await;
		assert_eq!(task["judge_headroom_nanocredits"], usual + 1);
		let budget = json!({"monthly_budget_nanocredits": usual * 1_000});
		owner.json(outside, "PATCH", &ws, budget).await;
		let task = member.post(outside, &tasks, much).await;
		assert_eq!(task["judge_headroom_nanocredits"], usual + 1);

		// A Task that names no Agents takes every one there is, whoever worked on the last one.
		let second = hire(&store, outside, workspace_of(&ws), "second", "Read.").await;
		let mut named = new(None, None);
		named["agents"] = json!([second]);
		owner.post(outside, &tasks, named).await;
		let mut both = new(None, None);
		both["initial_participants"] = json!(2);
		both["max_concurrency"] = json!(2);
		let task = owner.post(outside, &tasks, both).await;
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
