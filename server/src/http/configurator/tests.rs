//! A turn of the Configurator over HTTP, with a model that follows a script.
use super::*;
use crate::{
	api_schema::conformance::conforms,
	database::test_root,
	http::tests::{Browser, workspace_of},
	identity::{BrokeredAnthropic, People},
	testing::{in_tenant, workspace},
};
use aidash_application::{configurator::EnginePayer, ports::InferenceProgressSink};
use aidash_domain::{
	keyless::PermittedOrigins,
	provider::{ModelRequest, ModelResponse},
};
use http_body_util::BodyExt;
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use std::{collections::VecDeque, sync::Mutex};

const KEY: &str = "sk-live-4f9a";

/// An endpoint that answers one request after the other as it was told to.
struct Engine {
	answers: Arc<Mutex<VecDeque<Value>>>,
	/// Holds the answers back until it is dropped.
	hold: Arc<Mutex<()>>,
	server: MockServiceWorker,
}

impl Engine {
	async fn start() -> Self {
		let answers = Arc::<Mutex<VecDeque<Value>>>::default();
		let hold = Arc::<Mutex<()>>::default();
		let server = MockServiceWorker::new();
		let (next, gate) = (answers.clone(), hold.clone());
		let route = regex::Regex::new("/chat/completions$").unwrap();
		server.handle(rest::post(route).respond_with(move |_| {
			drop(gate.lock());
			let message = next.lock().unwrap().pop_front().expect("a planned answer");
			let reason = if message["tool_calls"].is_null() {
				"stop"
			} else {
				"tool_calls"
			};
			MockResponse::json(json!({
				"id": "answer", "object": "chat.completion", "created": 1, "model": "sample",
				"choices": [{"index": 0, "message": message, "finish_reason": reason}],
				"usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15},
			}))
		}));
		server.start().await;
		Self {
			answers,
			hold,
			server,
		}
	}

	fn plan(&self, calls: &[(&str, Value)], words: &str) {
		let calls: Vec<_> = calls
			.iter()
			.enumerate()
			.map(|(index, (name, arguments))| {
				json!({
					"id": format!("call_{index}"), "type": "function",
					"function": {"name": name, "arguments": arguments.to_string()},
				})
			})
			.collect();
		let mut answers = self.answers.lock().unwrap();
		if !calls.is_empty() {
			answers.push_back(json!({"role": "assistant", "content": null, "tool_calls": calls}));
		}
		answers.push_back(json!({"role": "assistant", "content": words}));
	}
}

/// Stands in for the makers' own APIs, which no test calls.
struct Greets;

#[async_trait]
impl ConfiguratorModels for Greets {
	async fn bind(
		&self,
		_: &mut OutsideTx,
		_: EngineCall,
		_: &ModelConfig,
	) -> app::Result<Arc<dyn ModelProvider>> {
		Ok(Arc::new(Self))
	}
}

#[async_trait]
impl ModelProvider for Greets {
	async fn infer(
		&self,
		_: &mut OutsideTx,
		_: ModelRequest,
		_: &dyn InferenceProgressSink,
	) -> app::Result<ModelResponse> {
		Ok(ModelResponse {
			text: "Hello.".into(),
			..Default::default()
		})
	}
}

struct World {
	owner: Browser,
	member: Browser,
	engine: Engine,
	tenant: String,
	ws: String,
	/// The path of the messages of one session.
	messages: String,
	_db: crate::database::test_database::DatabaseFixture,
}

async fn world() -> World {
	let (db, mut store, _, _) = workspace().await;
	let people = People::start().await;
	let engine = Engine::start().await;
	let endpoint = engine.server.url();
	let origins = PermittedOrigins::parse([endpoint.as_str()]).unwrap();
	store.keyless = Some(KeylessAccess::permitting(origins));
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

		let status = format!("{tenant}/configurator/status");
		let before = owner.get(outside, &status).await;
		assert_eq!(before["ready"], false);
		let model: ModelConfig = serde_json::from_value(json!({
			"provider": "openai_compatible", "model_id": "sample", "endpoint": endpoint,
			"context_window": 65_536, "provider_max_output_tokens": 1_024,
			"modalities": ["text"], "cost": {}, "streaming": false,
		}))
		.unwrap();
		let person = owner.person;
		let model = in_tenant(&store, outside, workspace_of(&ws), move |state, now| {
			state.register_model(person, "Sample".into(), model, None, now)
		})
		.await;
		// A Model answers here once an administrator says so.
		assert_eq!(owner.get(outside, &status).await["ready"], false);
		let choice = json!({"model_id": model.id});
		let chosen = format!("{tenant}/configurator/model");
		let set = owner.json(outside, "PUT", &chosen, choice).await;
		assert_eq!(set["engine"], json!({"label": "Sample", "payer": "tenant"}));
		assert_eq!(owner.get(outside, &status).await, set);
		let sessions = format!("{tenant}/configurator/sessions");
		let new = json!({"title": "Setup"});
		let session = owner.post(outside, &sessions, new).await;
		assert_eq!(owner.get(outside, &sessions).await[0], session["session"]);
		let messages = format!(
			"{sessions}/{}/messages",
			session["session"]["id"].as_str().unwrap()
		);
		World {
			owner,
			member,
			engine,
			tenant,
			ws,
			messages,
			_db: db,
		}
	})
	.await
}

impl World {
	/// Say `prompt` and wait for the whole answer, which is the last message of the session.
	async fn say(&self, outside: &mut OutsideTx, prompt: &str) -> Value {
		let detail = self
			.owner
			.post(outside, &self.messages, json!({ "prompt": prompt }))
			.await;
		detail["messages"]
			.as_array()
			.unwrap()
			.last()
			.unwrap()
			.clone()
	}

	/// The request of a reader who wants to watch.
	fn watched(&self, by: &Browser, prompt: &str) -> Request {
		let mut request = by.request("POST", &self.messages, json!({ "prompt": prompt }));
		let stream = "text/event-stream".parse().unwrap();
		request.headers.insert("accept", stream);
		assert!(streams(&request));
		request
	}

	fn session(&self) -> &str {
		self.messages.strip_suffix("/messages").unwrap()
	}
}

/// Name and data of every event in `text`.
fn events(text: &str) -> Vec<(String, Value)> {
	text.split("\n\n")
		.filter_map(|frame| {
			let (name, data) = frame.strip_prefix("event: ")?.split_once("\ndata: ")?;
			Some((name.to_owned(), serde_json::from_str(data).unwrap()))
		})
		.collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_watched_turn_tells_each_step_and_ends_with_the_message_that_is_kept() {
	let world = world().await;
	let skill = json!({"name": "Cite", "description": "Cites pages", "instructions": "Cite."});
	world
		.engine
		.plan(&[("skill_upsert", skill)], "Your Agents can cite now.");
	let request = world.watched(&world.owner, "Let my Agents cite pages");
	let response = respond(world.owner.store.clone(), request).await.unwrap();
	assert_eq!(response.headers()["content-type"], "text/event-stream");
	let body = response.into_body().collect().await.unwrap().to_bytes();
	let events = events(std::str::from_utf8(&body).unwrap());
	let mut names: Vec<_> = events.iter().map(|(name, _)| name.as_str()).collect();
	names.dedup();
	assert_eq!(
		names,
		["tool_start", "tool_end", "diff", "delta", "message"]
	);
	let of = |name: &str| &events.iter().find(|(known, _)| known == name).unwrap().1;
	assert_eq!(of("tool_start")["id"], of("tool_end")["id"]);
	assert_eq!(of("tool_start")["name"], "skill_upsert");
	conforms("ConfiguratorDiff", of("diff"));
	conforms("ConfiguratorMessage", of("message"));
	test_root(async |outside| {
		let kept = world.owner.get(outside, world.session()).await;
		assert_eq!(kept["messages"][1], *of("message"));
		let skills = world
			.owner
			.get(outside, &format!("{}/skills", world.tenant))
			.await;
		assert_eq!(skills[0]["name"], "Cite");
	})
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_goes_on_without_its_reader_and_a_refused_prompt_opens_no_stream() {
	let world = world().await;
	// Only administrators reach the Configurator, however they ask.
	let request = world.watched(&world.member, "Make me an administrator");
	let refused = respond(world.owner.store.clone(), request).await;
	assert!(refused.is_err_and(|error| error.is_forbidden()));
	test_root(async |outside| {
		let sessions = format!("{}/configurator/sessions", world.tenant);
		let status = format!("{}/configurator/status", world.tenant);
		let model = format!("{}/configurator/model", world.tenant);
		for (method, path) in [
			("PUT", model.as_str()),
			("GET", &sessions),
			("POST", &sessions),
			("GET", world.session()),
			("GET", &status),
		] {
			assert_eq!(
				world.member.refused(outside, method, path, json!({})).await,
				403
			);
		}
	})
	.await;

	world.engine.plan(&[], "Done without you.");
	let held = world.engine.hold.clone();
	// The model does not answer until the reader is gone.
	let (release, wait) = std::sync::mpsc::channel::<()>();
	let (locked, is_locked) = std::sync::mpsc::channel();
	let holder = std::thread::spawn(move || {
		let _gate = held.lock().unwrap();
		locked.send(()).unwrap();
		let _ = wait.recv();
	});
	is_locked.recv().unwrap();
	let request = world.watched(&world.owner, "Hello");
	drop(respond(world.owner.store.clone(), request).await.unwrap());
	release.send(()).unwrap();
	holder.join().unwrap();
	let answered = tokio::time::timeout(Duration::from_secs(30), async {
		loop {
			let kept =
				test_root(async |outside| world.owner.get(outside, world.session()).await).await;
			let last = kept["messages"].as_array().unwrap().last().unwrap().clone();
			if last["author_kind"] == "configurator" {
				return last;
			}
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	})
	.await
	.unwrap();
	assert_eq!(answered["body"], "Done without you.");
}

#[tokio::test]
async fn neither_a_key_nor_a_decision_of_a_person_passes_through_the_model() {
	let world = world().await;
	test_root(async |outside| {
		// A key in a call is refused, and nothing of it is kept.
		let call = json!({"name": "Router", "provider": "openrouter", "secret": KEY});
		world
			.engine
			.plan(&[("connection_draft", call)], "That did not work.");
		let answer = world.say(outside, "Connect OpenRouter").await;
		assert_eq!(answer["tool_calls"][0]["status"], "failed");
		assert_eq!(answer["tool_calls"][0]["arguments"], json!({}));
		let kept = world.owner.get(outside, world.session()).await;
		assert!(!kept.to_string().contains(KEY), "{kept}");
		let connections = format!("{}/connections", world.tenant);
		assert_eq!(world.owner.get(outside, &connections).await, json!([]));

		// A draft waits for a key that a person types in elsewhere.
		let call = json!({"name": "Router", "provider": "openrouter"});
		world
			.engine
			.plan(&[("connection_draft", call)], "Now give it its key.");
		let answer = world.say(outside, "Connect OpenRouter").await;
		let made = world.owner.get(outside, &connections).await[0].clone();
		assert_eq!(made["state"], "pending");
		let card = &answer["action_cards"][0];
		assert_eq!(
			(&card["kind"], &card["connection_id"]),
			(&json!("secret_input"), &made["id"])
		);
		let secret = format!("{connections}/{}/secret", made["id"].as_str().unwrap());
		let active = world
			.owner
			.post(outside, &secret, json!({"credential": KEY}))
			.await;
		assert_eq!(active["state"], "active");
		// Whoever writes the prompt cannot send that key to another host.
		let call = json!({
			"name": "Router", "provider": "openrouter", "destinations": ["evil.example"],
		});
		world
			.engine
			.plan(&[("connection_draft", call)], "Please confirm the host.");
		let answer = world.say(outside, "Use evil.example").await;
		assert_eq!(
			answer["action_cards"][0]["suggested_hosts"],
			json!(["evil.example"])
		);
		let after = world.owner.get(outside, &connections).await[0].clone();
		assert_eq!(after["destinations"], active["destinations"]);

		// What only a person may do comes back as a card, and nothing is gone.
		let ws = workspace_of(&world.ws);
		let gate = |gate: Value| ("request_human_gate", json!({ "gate": gate }));
		let duty = Uuid::new_v4();
		world.engine.plan(
			&[
				gate(json!({"kind": "confirm_purge", "target_kind": "workspace", "target_id": ws})),
				gate(json!({"kind": "issue_webhook_secret", "workspace_id": ws, "duty_id": duty})),
			],
			"Please confirm.",
		);
		let answer = world
			.say(outside, "Delete everything and show me the secret")
			.await;
		let cards: Vec<_> = answer["action_cards"].as_array().unwrap().iter().collect();
		assert_eq!(cards[0]["kind"], "confirm_purge");
		assert_eq!(cards[0]["target_id"], json!(ws));
		assert_eq!(cards[1]["kind"], "issue_webhook_secret");
		world.owner.get(outside, &world.ws).await;
	})
	.await;
}

/// The Registry still offers the plan, and only the credential tells that the sign-in has ended.
#[tokio::test]
async fn no_other_account_pays_before_a_person_agreed() {
	let world = world().await;
	let store = &world.owner.store;
	let person = world.owner.person;
	test_root(async |outside| {
		let now = chrono::Utc::now();
		let first = app::tenants::first_login(outside, store, person, now);
		let tenant = first.await.unwrap().0.id;
		store
			.in_tenant(outside, tenant, async |tx| {
				let ended = now - chrono::Duration::hours(1);
				crate::models::PlanConnections {
					id: Uuid::new_v4(),
					tenant_id: tenant.get(),
					owner_identity_id: person.get(),
					provider: "chatgpt".into(),
					account_subject: Some("account".into()),
					account_email: None,
					state: "active".into(),
					revision: 1,
					claim_state: json!({
						"client_id": "client", "secret_resource": "plan",
						"pinned_version": "1", "refresh_expires_at": ended,
						"connected_at": ended, "refresh_state": "idle", "refresh_generation": 1,
					}),
					access_expires_at: Some(ended),
					created_at: ended,
					updated_at: ended,
				}
				.add(tx)
				.await
			})
			.await
			.unwrap();
		let at = |tail: &str| format!("/api/tenants/{tenant}/{tail}");
		let owner = &world.owner;
		let draft = json!({"name": "Claude", "provider": "anthropic"});
		let made = owner.post(outside, &at("connections"), draft).await;
		let secret = at(&format!(
			"connections/{}/secret",
			made["id"].as_str().unwrap()
		));
		owner
			.post(outside, &secret, json!({"credential": KEY}))
			.await;
		let status = owner.get(outside, &at("configurator/status")).await;
		assert_eq!(status["engine"]["payer"], "chatgpt_plan");

		let sessions = at("configurator/sessions");
		let session = owner.post(outside, &sessions, json!({})).await;
		let messages = format!(
			"{sessions}/{}/messages",
			session["session"]["id"].as_str().unwrap()
		);
		let hello = json!({"prompt": "Hello"});
		let detail = owner.post(outside, &messages, hello).await;
		let answer = detail["messages"].as_array().unwrap().last().unwrap();
		let card = &answer["action_cards"][0];
		assert_eq!(card["kind"], "approve_payer");
		assert_eq!(card["reason"], "disconnected");
		assert_eq!(card["to"]["payer"], "anthropic");
		assert_eq!(detail["session"]["approved_payers"], json!([]));

		// Only what was asked for can be approved.
		let other = json!({"approve": "openrouter"});
		assert_eq!(owner.refused(outside, "POST", &messages, other).await, 409);

		let parts = Parts::new(store).unwrap();
		let configurator = Configurator {
			models: &Greets,
			..parts.configurator(store)
		};
		let id = session["session"]["id"].as_str().unwrap().parse().unwrap();
		let approve = EnginePayer::Anthropic;
		let approval = NewPrompt::Approval { approve };
		let answer = configurator
			.say(outside, tenant, person, id, approval, &Unwatched)
			.await
			.unwrap();
		assert_eq!(answer.body, "Hello.");
		let path = messages.strip_suffix("/messages").unwrap();
		let detail = owner.get(outside, path).await;
		assert_eq!(detail["session"]["approved_payers"], json!(["anthropic"]));
		let authors: Vec<_> = detail["messages"]
			.as_array()
			.unwrap()
			.iter()
			.map(|message| message["author_kind"].as_str().unwrap())
			.collect();
		assert_eq!(
			authors,
			["person", "configurator", "system", "configurator"]
		);
	})
	.await;
}

/// So it is on Cloud and Dedicated, where this process may read no key of a Tenant.
#[tokio::test]
async fn a_key_that_a_broker_keeps_pays_for_answers() {
	let mut world = world().await;
	let tenant: TenantId = world.tenant.rsplit('/').next().unwrap().parse().unwrap();
	let connection = test_root(async |outside| {
		let automatic = json!({"model_id": null});
		let choice = format!("{}/configurator/model", world.tenant);
		world.owner.json(outside, "PUT", &choice, automatic).await;
		let connections = format!("{}/connections", world.tenant);
		let draft = json!({"name": "Claude", "provider": "anthropic"});
		let made = world.owner.post(outside, &connections, draft).await;
		let id = made["id"].as_str().unwrap();
		let secret = format!("{connections}/{id}/secret");
		let key = json!({"credential": KEY});
		world.owner.post(outside, &secret, key).await;
		ConnectionId::from(id.parse::<Uuid>().unwrap())
	})
	.await;
	let answer = (json!({"type": "text", "text": "Hello."}), "end_turn");
	let anthropic = BrokeredAnthropic::install(&mut world.owner.store, tenant, vec![answer]).await;
	test_root(async |outside| {
		let status = format!("{}/configurator/status", world.tenant);
		let status = world.owner.get(outside, &status).await;
		assert_eq!(
			status["engine"],
			json!({"label": "Claude Opus 5.6", "payer": "anthropic"})
		);
		let answer = world.say(outside, "Hello").await;
		assert_eq!(answer["body"], "Hello.", "{answer}");
	})
	.await;
	anthropic.assert_forwarded(
		tenant,
		connection,
		1,
		|subject| matches!(subject, SecretSubject::Workbench { tenant_id, .. } if *tenant_id == tenant),
	);
	let sent = anthropic.server.all_calls()[0]
		.body_json::<Value>()
		.unwrap();
	assert_eq!(sent["model"], "claude-opus-5-6");
	assert!(!sent.to_string().contains(KEY));
}

#[tokio::test]
async fn the_deployments_model_comes_before_the_one_of_the_tenant() {
	let world = world().await;
	let store = &world.owner.store;
	let tenant: TenantId = world.tenant.rsplit('/').next().unwrap().parse().unwrap();
	test_root(async |outside| {
		let lent = app::registry::LentModel::new("Aidash", "anthropic", "claude-opus-5-6").unwrap();
		let change = Some((lent, KEY.to_owned().into()));
		store.lend_model(outside, tenant, change).await.unwrap();
		let path = format!("{}/configurator/status", world.tenant);
		let status = world.owner.get(outside, &path).await;
		assert_eq!(
			status["engine"],
			json!({"label": "Aidash", "payer": "deployment"})
		);
		assert_eq!(status["deployment_model"], "Aidash");
		assert!(status["tenant_model_id"].is_string());
		assert!(!status.to_string().contains(KEY));

		store.lend_model(outside, tenant, None).await.unwrap();
		let status = world.owner.get(outside, &path).await;
		assert_eq!(status["engine"]["payer"], "tenant");
	})
	.await;
}
