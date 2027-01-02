//! What an administrator changes and removes in the Registry of a Tenant, and who reads it.
use super::*;
use crate::{
	database::test_root,
	http::tests::{Browser, workspace_of},
	identity::People,
	registry::tests::participant,
	testing::{in_tenant, workspace},
};
use aidash_domain::{RunAuthority, ids::ConnectionId};
use bytes::Bytes;

/// Why the author of a definition has to correct it.
async fn wrong(
	browser: &Browser,
	outside: &mut OutsideTx,
	method: &str,
	path: &str,
	body: Value,
) -> String {
	match browser.send(outside, method, path, body.clone()).await {
		Ok(reply) => panic!("{method} {path} {body} was not refused: {:?}", reply.body),
		Err(Error::Unprocessable(reason)) => reason,
		Err(other) => panic!("{method} {path} {body}: {other:?}"),
	}
}

fn text(value: &Value) -> &str {
	value.as_str().unwrap()
}

#[tokio::test]
async fn a_skill_changes_in_a_new_version_and_goes_with_every_version() {
	let (_db, mut store, _, _) = workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let [owner] = Browser::some(&mut store, &people, outside, ["owner"]).await;
		let (tenant, _) = owner.tenant(outside).await;
		let skills = format!("{tenant}/skills");
		let new = json!({"name": "Cite", "description": "Cites pages", "instructions": "Cite."});
		let first = owner.post(outside, &skills, new).await;
		let former = format!("{skills}/{}", text(&first["id"]));
		let patch = json!({"name": " Quote ", "instructions": "Quote."});
		let second = owner.json(outside, "PATCH", &former, patch).await;
		let current = format!("{skills}/{}", text(&second["id"]));
		assert_eq!(first["version"], "1.0.0");
		assert_eq!(second["version"], "1.1.0");
		assert_eq!(second["name"], "Quote");
		assert_eq!(second["description"], "Cites pages");
		assert_eq!(second["instructions"], "Quote.");

		// Neither of these leaves a version behind.
		for patch in [json!({"name": " "}), json!({"instructions": " "})] {
			wrong(&owner, outside, "PATCH", &current, patch).await;
		}
		let unknown = wrong(&owner, outside, "PATCH", &current, json!({"slug": "x"})).await;
		assert!(unknown.contains("unknown field `slug`"), "{unknown}");
		let listed = owner.get(outside, &skills).await;
		assert_eq!(listed.as_array().unwrap().len(), 1);
		assert_eq!(listed[0]["id"], second["id"]);

		// The earlier version would come back if only the named one went.
		owner.delete(outside, &current).await;
		assert_eq!(owner.get(outside, &skills).await, json!([]));
		let nobody = format!("{skills}/{}", Uuid::new_v4());
		for (method, path, body) in [
			("PATCH", &former, json!({"name": "Back"})),
			("PATCH", &nobody, json!({"name": "Back"})),
			("DELETE", &nobody, Value::Null),
			("PUT", &former, json!({"name": "Back"})),
			("POST", &former, json!({"name": "Back"})),
		] {
			let status = owner.refused(outside, method, path, body).await;
			assert_eq!(status, 404, "{method} {path}");
		}
	})
	.await;
}

#[tokio::test]
async fn an_agent_changes_its_engine_and_what_it_uses_in_a_new_version() {
	let (_db, mut store, _, _) = workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let [owner] = Browser::some(&mut store, &people, outside, ["owner"]).await;
		let (tenant, ws) = owner.tenant(outside).await;
		let at = |tail: &str| format!("{tenant}/{tail}");
		let mut connections = Vec::new();
		for (provider, host) in [
			("openrouter", "openrouter.ai"),
			("anthropic", "api.anthropic.com"),
		] {
			let new = json!({
				"name": provider, "provider": provider, "destinations": [host],
				"operations": ["inference"], "workspace_scope": {"kind": "all"},
			});
			let made = owner.post(outside, &at("connections"), new).await;
			connections.push(text(&made["id"]).to_owned());
		}
		let [router, anthropic]: [String; 2] = connections.try_into().unwrap();
		let new = json!({
			"label": "Sonnet", "slug": "anthropic/claude-sonnet-5-6",
			"source": {"kind": "connection", "connection_id": router},
		});
		let model = owner.post(outside, &at("models"), new).await;
		let mut skills = Vec::new();
		for name in ["Cite", "Judge"] {
			let new = json!({"name": name, "description": name, "instructions": name});
			let made = owner.post(outside, &at("skills"), new).await;
			skills.push(made["id"].clone());
		}
		let internal = json!({"kind": "internal_model", "model_id": model["id"]});
		let new = json!({
			"name": "Reader", "description": "Reads", "instructions": "Read.",
			"engine": internal, "skill_ids": [skills[0]],
		});
		let first = owner.post(outside, &at("agents"), new).await;
		let path = at(&format!("agents/{}", text(&first["id"])));

		let external = |connection: &str| {
			json!({
				"kind": "external_acp", "harness": "claude_code", "model": null,
				"connection_id": connection,
			})
		};
		let patch = json!({
			"name": " Critic ", "description": "Judges", "engine": external(&anthropic),
			"skill_ids": [skills[1]], "plugin_ids": [], "removed_default_tools": ["web_search"],
		});
		let second = owner.json(outside, "PATCH", &path, patch).await;
		assert_eq!(second["id"], first["id"]);
		assert_eq!(first["version"], "1");
		assert_eq!(second["version"], "2");
		assert_eq!(second["name"], "Critic");
		assert_eq!(second["description"], "Judges");
		assert_eq!(second["instructions"], "Read.");
		assert_eq!(second["engine"], external(&anthropic));
		assert_eq!(second["model_id"], Value::Null);
		assert_eq!(second["skill_ids"], json!([skills[1]]));
		assert_eq!(second["removed_default_tools"], json!(["web_search"]));
		// The key of the former engine is not left with the Agent.
		let id = workspace_of(&ws);
		let used = in_tenant(&store, outside, id, |state, _| {
			let agents = state.registry.current_agents();
			Ok(agents[0].definition.uses.connections.clone())
		})
		.await;
		let payer = anthropic.parse::<ConnectionId>().unwrap();
		assert_eq!(used, BTreeSet::from([payer]));

		let nobody = Uuid::new_v4().to_string();
		for (patch, reason) in [
			(
				json!({"skill_ids": [nobody]}),
				format!("Skill {nobody} is not available"),
			),
			(
				json!({"plugin_ids": [nobody]}),
				format!("enabled Plugin {nobody} is not available"),
			),
			(
				json!({"engine": external(&nobody)}),
				"Connection is not available".into(),
			),
			(
				json!({"engine": {"kind": "internal_model", "model_id": nobody}}),
				"Model is not available".into(),
			),
			(
				json!({"instructions": " "}),
				"An Agent needs a pinned version, a name and instructions".into(),
			),
		] {
			assert_eq!(wrong(&owner, outside, "PATCH", &path, patch).await, reason);
		}

		// A version that is no number has no next one, so the first free number follows.
		in_tenant(&store, outside, id, |state, now| {
			let person = state.tenant.owner_identity_id;
			let mut next = state.registry.current_agents()[0].definition.clone();
			next.agent.agent_version = "draft".into();
			state.register_agent(person, next, now)
		})
		.await;
		let third = json!({"engine": internal, "instructions": "Read twice."});
		let third = owner.json(outside, "PATCH", &path, third).await;
		assert_eq!(third["version"], "3");
		assert_eq!(third["model_id"], model["id"]);

		// Nothing offers an Agent whose Model is gone, and the Tenant still has it.
		let gone = at(&format!("models/{}", text(&model["id"])));
		let offered = owner.get(outside, &format!("{ws}/agents")).await;
		assert_eq!(offered[0]["version"], "3");
		owner.delete(outside, &gone).await;
		assert_eq!(
			owner.get(outside, &at("models")).await,
			json!({"models": []})
		);
		assert_eq!(owner.get(outside, &format!("{ws}/agents")).await, json!([]));
		assert_eq!(
			owner.get(outside, &at("agents")).await[0]["id"],
			first["id"]
		);
		assert_eq!(
			owner.refused(outside, "DELETE", &gone, Value::Null).await,
			404
		);
		owner.delete(outside, &path).await;
		for (method, body) in [("PATCH", json!({"name": "Back"})), ("DELETE", Value::Null)] {
			assert_eq!(owner.refused(outside, method, &path, body).await, 404);
		}
	})
	.await;
}

#[tokio::test]
async fn a_run_reads_what_its_workspace_offers_while_it_takes_part() {
	let (_db, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let auth = participant(&store, outside, ws, person, "alpha", Default::default()).await;
		let actor = |run| Actor {
			person,
			subject: String::new(),
			email: None,
			run: Some(run),
			script: None,
		};
		let request = |method: &str| Request {
			method: method.into(),
			path: String::new(),
			headers: HeaderMap::new(),
			body: Bytes::new(),
			query: Default::default(),
		};
		let live = actor(auth);
		let read = mirror(&store, outside, &live, ws, &["agents"], &request("GET")).await;
		let agents: Value = serde_json::from_slice(&read.unwrap().body).unwrap();
		assert_eq!(agents.as_array().unwrap().len(), 1);
		assert_eq!(agents[0]["id"], "alpha");
		let change = mirror(&store, outside, &live, ws, &["agents"], &request("POST")).await;
		assert!(matches!(change, Err(Error::NotFound(_))));

		// Another Worker has taken the Run over since.
		let former = actor(RunAuthority {
			generation: auth.generation.next().unwrap(),
			..auth
		});
		let Err(refused) = mirror(&store, outside, &former, ws, &["agents"], &request("GET")).await
		else {
			panic!("a Run reads with an authority that it does not hold");
		};
		assert_eq!(refused.http_response().status.as_u16(), 422);
	})
	.await;
}
