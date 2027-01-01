use super::*;
use crate::{
	database::test_root,
	testing::{connect, hire, in_tenant, tenant_of, workspace},
};
use aidash_application::{
	duties::PollSettlement,
	memory::Dreaming,
	script_tools::{
		ScriptAdmission, ScriptOutcome, ScriptReceipt, ScriptRepository, ScriptStatus,
		ScriptVersion,
	},
	workspaces::Settings,
};
use aidash_domain::{
	NoteContent,
	consent::CallEffect,
	duties::{Definition, EventOutcome},
	memory::{
		SourceItem, SourceKind,
		dreaming::{Combination, ReadNote},
		lookup::Lookup,
	},
	registry::bindings::QualifiedRef,
	task::{GoalText, NewTask},
};
use chrono::Duration;
use http::StatusCode;
use serde_json::json;

fn request(method: &str, body: &[u8]) -> Request {
	Request {
		method: method.into(),
		path: String::new(),
		headers: Default::default(),
		query: Default::default(),
		body: body.to_vec().into(),
	}
}

fn member(person: IdentityId) -> Actor {
	Actor {
		person,
		subject: "member".into(),
		email: None,
		run: None,
		script: None,
	}
}

fn content(text: &str) -> NoteContent {
	NoteContent {
		title: "Measurements".into(),
		body: text.into(),
		tags: ["measure".into()].into(),
	}
}

#[tokio::test]
async fn deleting_a_widely_read_source_hides_every_derived_episode_before_rebuild() {
	let (_fixture, store, ws, owner) = workspace().await;
	test_root(async |outside| {
		use base64::{Engine as _, engine::general_purpose::STANDARD};
		let mut req = request("POST", b"");
		req.headers
			.insert("tus-resumable", "1.0.0".parse().unwrap());
		req.headers.insert("upload-length", "6".parse().unwrap());
		let digest = aidash_domain::digest::raw_hex_sha256(b"abcdef");
		req.headers.insert(
			"upload-metadata",
			format!("filename YS50eHQ=,sha256 {}", STANDARD.encode(&digest))
				.parse()
				.unwrap(),
		);
		let created = files::upload(&store, outside, owner, ws, &["uploads"], &req)
			.await
			.unwrap();
		assert_eq!(created.status, StatusCode::CREATED);
		let id = created.headers["location"]
			.to_str()
			.unwrap()
			.rsplit('/')
			.next()
			.unwrap();
		let path = ["uploads", id];
		req.method = "PATCH".into();
		req.headers.insert(
			"content-type",
			"application/offset+octet-stream".parse().unwrap(),
		);
		for (offset, part, next) in [(0, "abc", "3"), (3, "def", "6"), (6, "", "6")] {
			req.headers
				.insert("upload-offset", offset.to_string().parse().unwrap());
			req.body = part.into();
			let received = files::upload(&store, outside, owner, ws, &path, &req)
				.await
				.unwrap();
			assert_eq!(received.status, StatusCode::NO_CONTENT);
			assert_eq!(received.headers["upload-offset"], next);
		}
		let by = Principal::Person(owner);
		let (source, kept) = store
			.transact(outside, ws, |state, now| {
				let file = state.publish_file(owner, id.parse().unwrap(), "a.txt", None, now)?;
				assert_eq!(file.content.sha256, digest);
				let source = SourceItem {
					kind: SourceKind::WorkspaceFile,
					id: file.id.get(),
					version: file.version,
				};
				for index in 0..130 {
					state.create_note(
						by,
						content(&format!("Derived value {index}")),
						Some(source),
						now,
					)?;
				}
				let kept = state.create_note(by, content("Independent reading"), None, now)?;
				Ok((source, kept))
			})
			.await
			.unwrap();
		let cached = store
			.transact(outside, ws, |state, now| {
				assert_eq!(state.memory.len(), 131);
				let found = state.memory_lookup(
					by,
					&Lookup {
						query: Some("Derived".into()),
						..Default::default()
					},
					now,
				)?;
				assert!(found.has_more);
				assert!(!found.notes.is_empty());
				state.delete_file(owner, source.id.into(), now)?;
				Ok(found)
			})
			.await
			.unwrap();
		store
			.transact(outside, ws, |state, now| {
				assert!(state.recheck_lookup(by, cached, now)?.notes.is_empty());
				let found = state.memory_lookup(by, &Lookup::default(), now)?;
				assert!(!found.has_more);
				assert_eq!(found.notes.len(), 1);
				assert_eq!(found.notes[0].id, kept);
				let editor = memory::show(
					state,
					&member(owner),
					by,
					&["memory", "notes"],
					&request("GET", b""),
					now,
				)?;
				assert_eq!(editor, json!([state.memory[&kept]]));
				assert!(
					state
						.create_note(by, content("Late value"), Some(source), now)
						.is_err()
				);
				Ok(())
			})
			.await
			.unwrap();
	})
	.await;
}

#[tokio::test]
async fn sections_stay_editable_after_synthesis_and_after_clearing() {
	let (_fixture, store, ws, owner) = workspace().await;
	let by = Principal::Person(owner);
	test_root(async |outside| {
		let agent = hire(&store, outside, ws, "analyst", "Analyze reports").await;
		let (auth, first, second) = store
			.transact(outside, ws, |state, now| {
				let task = state.start_task(
					NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws,
						requester: owner,
						title: "Measure".into(),
						goal: GoalText::parse("Compare the reports")?,
						limits: Default::default(),
						duty_event_id: None,
					},
					std::slice::from_ref(&agent),
					now,
				)?;
				state.stop_task(task, owner, now)?;
				state.change_settings(
					owner,
					Settings {
						dreaming_enabled: Some(true),
						..Default::default()
					},
					now,
				)?;
				let Dreaming::Started(run) = state.start_dreaming(task, now)? else {
					panic!("Expected learning")
				};
				let auth = state.acquire(task, run, "learner", Duration::minutes(5), now)?;
				let extraction = serde_json::from_value(json!({"facts":[
					{"title":"Release","text":"Check the build","kind":"world","learning":"procedure","source":0},
					{"title":"Tag","text":"Create a tag","kind":"world","learning":"procedure","source":0}
				]}))?;
				let ids =
					state.save_extraction(auth, &[SourceItem::of_task(task)], extraction, now)?;
				Ok((auth, ids[0], ids[1]))
			})
			.await
			.unwrap();
		let combination = || Combination {
			read: vec![
				ReadNote {
					id: first,
					revision: 1,
				},
				ReadNote {
					id: second,
					revision: 1,
				},
			],
			content: content("Check then tag"),
		};
		store
			.transact(outside, ws, |state, now| {
				state.combine_notes(auth, combination(), now)
			})
			.await
			.unwrap();
		for (expected, body) in [(2, "Check twice"), (3, "Tag after checks")] {
			store
				.transact(outside, ws, |state, now| {
					assert!(state.memory[&second].deleted_at.is_some());
					assert!(state.memory[&second].content.title.is_empty());
					state.edit_note(owner, first, expected, content(body), now)
				})
				.await
				.unwrap();
		}
		let fresh = store
			.transact(outside, ws, |state, now| {
				assert!(state.combine_notes(auth, combination(), now).is_err());
				let found = state.memory_lookup(by, &Lookup::default(), now)?;
				assert_eq!(found.notes.len(), 1);
				assert_eq!(found.notes[0].body, "Tag after checks");
				state.delete_note(owner, first, 4, now)?;
				state.create_note(by, content("New policy"), None, now)
			})
			.await
			.unwrap();
		store
			.transact(outside, ws, |state, now| {
				assert!(
					state
						.edit_note(owner, first, 5, content("Old policy"), now)
						.is_err()
				);
				state.edit_note(owner, fresh, 1, content("Revised policy"), now)
			})
			.await
			.unwrap();
		store
			.transact(outside, ws, |state, now| {
				let found = state.memory_lookup(by, &Lookup::default(), now)?;
				assert_eq!(found.notes.len(), 1);
				assert_eq!(found.notes[0].body, "Revised policy");
				Ok(())
			})
			.await
			.unwrap();
		let actor = member(owner);
		let note = fresh.to_string();
		let path = ["memory", "notes", &note];
		let stale = request("PATCH", br#"{"expected_revision":1,"body":"Stale edit"}"#);
		assert!(matches!(
			handle(&store, outside, &actor, ws, &path, &stale).await,
			Err(Error::Conflict(_))
		));
		let mut get = request("GET", b"");
		get.query.insert("q".into(), "Revised".into());
		for search in [
			get,
			request("POST", br#"{"query":"Revised"}"#),
			request("POST", br#"{"q":"Revised"}"#),
		] {
			let reply = handle(&store, outside, &actor, ws, &["memory", "search"], &search)
				.await
				.unwrap();
			let result: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
			assert_eq!(result["has_more"], false);
			assert_eq!(result["notes"][0]["body"], "Revised policy");
			assert!(result["notes"][0].get("updated_by_kind").is_none());
		}
		let bad = request("POST", br#"{"limit":0}"#);
		assert!(matches!(
			handle(&store, outside, &actor, ws, &["memory", "search"], &bad).await,
			Err(Error::Unprocessable(_))
		));
		let delete = request("DELETE", b"");
		handle(&store, outside, &actor, ws, &path, &delete)
			.await
			.unwrap();
		assert!(matches!(
			handle(&store, outside, &actor, ws, &path, &delete).await,
			Err(Error::NotFound(_))
		));
	})
	.await;
}

async fn finish_script(
	store: &Store,
	call: &aidash_application::script_tools::ScriptCall,
	receipt: serde_json::Value,
) {
	let ScriptAdmission::Execute { operation_id, .. } = store
		.reserve(call, &call.request_sha256().unwrap())
		.await
		.unwrap()
	else {
		panic!("Fresh operation expected")
	};
	store
		.settle(
			call,
			operation_id,
			ScriptOutcome::Ended(ScriptReceipt {
				operation_id,
				status: ScriptStatus::Completed,
				ok: true,
				output: Some(receipt),
				error: None,
				image_digest: Some(format!("sha256:{}", "a".repeat(64))),
				termination_confirmed: true,
			}),
		)
		.await
		.unwrap();
}

#[tokio::test]
async fn malformed_watcher_output_settles_once_and_the_next_poll_can_start_work() {
	let (_fixture, store, ws, owner) = workspace().await;
	let connection = Uuid::new_v4().into();
	let script = Uuid::new_v4();
	let definition: Definition = serde_json::from_value(json!({
		"title":"Releases","goal":"Review the release",
		"roster":[{"agent":{"agent_id":"analyst","agent_version":"1.0.0"},"count":3}],"initial_participants":3,"trigger":{"trigger_kind":"poll","trigger_config":{"every_seconds":3600}},
		"poll_script_tool_id":script,"connection_id":connection
	}))
	.unwrap();
	test_root(async |outside| {
		hire(&store, outside, ws, "analyst", "Analyze reports").await;
		connect(&store, outside, ws, connection, "example.org", "read").await;
		let access = in_tenant(&store, outside, ws, |state, _| state.access(owner)).await;
		let version = ScriptVersion {
			tenant_id: access.tenant_id(),
			description: "List new builds".into(),
			id: script,
			reference: QualifiedRef {
				id: "poll".into(),
				version: "1.0.0".into(),
			},
			config: serde_json::from_value(json!({
				"language":"python","source":"print('{}')","replay":"read_only",
				"input_schema":{},"output_schema":{},
				"examples":[{"name":"empty","input":{},"expected_output":{}}]
			}))
			.unwrap(),
			artifacts: Vec::new(),
		};
		ScriptRepository::save(&store, access, &version)
			.await
			.unwrap();
		let (id, first) = store
			.transact(outside, ws, |state, now| {
				// Leave room to advance the due time in this fixture without sleeping.
				let initial = now - Duration::minutes(2);
				let id = state.draft_duty(Principal::Person(owner), definition.clone(), initial)?;
				state.enable_duty(owner, id, &definition, initial)?;
				let call = scheduler::poll_read(state, &state.duties.duties[&id])?;
				Ok((
					id,
					state.prepare_poll(id, call, CallEffect::KnownRead, initial)?,
				))
			})
			.await
			.unwrap();
		let grant = json!({
			"connection_id":connection,
			"destination":"example.org",
			"operation":"read",
			"target":"builds",
			"expires_at":Utc::now()+Duration::days(1)
		});
		let authorized = handle(
			&store,
			outside,
			&member(owner),
			ws,
			&["duties", &id.to_string(), "advance-consents"],
			&request("POST", &serde_json::to_vec(&grant).unwrap()),
		)
		.await
		.unwrap();
		let issued: aidash_domain::AdvanceConsent =
			serde_json::from_slice(&authorized.body).unwrap();
		assert_eq!(issued.duty_id, id);
		assert_eq!(issued.granted_by, owner);
		let good = json!({"external_event_key":"build-19","payload":{"build":19}});
		let malformed = json!({"events":[good,{}],"cursor":1});
		finish_script(&store, &first.call, malformed).await;
		advance(&store, outside, ws).await.unwrap();
		advance(&store, outside, ws).await.unwrap();
		let receipt = json!({"events":[good],"cursor":2});
		let next = store
			.transact(outside, ws, |state, now| {
				assert_eq!(
					state.settle_poll(&first, receipt.clone(), now)?,
					PollSettlement::Stale
				);
				assert!(state.duties.events.is_empty());
				assert!(state.duties.cursors.is_empty());
				assert_eq!(state.duties.advance_consents, std::slice::from_ref(&issued));
				assert!(state.tasks.is_empty());
				let due = state
					.duties
					.duties
					.get_mut(&id)
					.unwrap()
					.next_due_at
					.as_mut()
					.unwrap();
				assert!(*due > now);
				// Fire the next tick now, keeping its key distinct from the original.
				*due = now;
				let call = scheduler::poll_read(state, &state.duties.duties[&id])?;
				Ok(state
					.prepare_poll(id, call, CallEffect::KnownRead, now)?
					.call)
			})
			.await
			.unwrap();
		assert_ne!(first.call.idempotency_key, next.idempotency_key);
		assert_eq!(next.input, json!({"cursor":null}));
		// Recovery starts after the Runner's second receipt has committed.
		finish_script(&store, &next, receipt).await;
		advance(&store, outside, ws).await.unwrap();
		advance(&store, outside, ws).await.unwrap();
		store
			.transact(outside, ws, |state, _| {
				assert_eq!(state.duties.cursors[&id], 2);
				assert_eq!(state.duties.events.len(), 1);
				let event = &state.duties.events[0];
				assert_eq!(event.outcome, EventOutcome::Started);
				assert_eq!(event.payload, json!({"build":19}));
				assert_eq!(state.tasks.len(), 1);
				let task = state.tasks.values().next().unwrap();
				assert_eq!(task.task.duty_event_id, Some(event.id));
				assert!(
					task.duty_input
						.as_ref()
						.unwrap()
						.as_str()
						.unwrap()
						.contains("build-19")
				);
				Ok(())
			})
			.await
			.unwrap();
	})
	.await;
}

#[tokio::test]
async fn webhook_enable_reveals_once_and_receipt_binds_body_and_signing_version() {
	use aidash_application::duties::{DutyWebhook, ManagedWebhookSecrets, Webhooks};
	use hmac::{Hmac, Mac};
	use serde_json::Value;
	use std::sync::Arc;
	let (_fixture, store, ws, owner) = workspace().await;
	let mut managed = store.clone();
	managed.webhook_secrets = Some(Arc::new(signing::Keys(store.clone())));
	// The selected provider has no encryption key. The default provider on
	// the outer Store is healthy, so any fallback would accept both calls.
	let mut unavailable = store.clone();
	unavailable.webhook_secrets = Some(Arc::new(signing::Keys(Store::new(
		store.pool.clone(),
		store.blobs.clone(),
	))));
	let definition: Definition = serde_json::from_value(json!({
		"title":"Incoming builds","goal":"Compare build reports",
		"roster":[{"agent":{"agent_id":"analyst","agent_version":"1.0.0"},"count":3}],"initial_participants":3,"trigger":{"trigger_kind":"webhook","trigger_config":{}}
	}))
	.unwrap();
	let reviewed = || duties::Reviewed::read(json!(definition)).unwrap();
	test_root(async |outside| {
		let actor = member(owner);
		let review = request("POST", &serde_json::to_vec(&definition).unwrap());
		let draft = handle(&store, outside, &actor, ws, &["duties"], &review)
			.await
			.unwrap();
		let draft: Value = serde_json::from_slice(&draft.body).unwrap();
		let mut shown = json!(definition);
		shown["max_concurrency"] = json!(definition.limits().max_concurrency);
		assert_eq!(draft["definition"], shown);
		let raw = draft["id"].as_str().unwrap();
		let id = raw.parse().unwrap();
		let path = ["duties", raw, "enable"];
		let mut changed = definition.clone();
		changed.title.push('!');
		let stale = request("POST", &serde_json::to_vec(&changed).unwrap());
		assert!(matches!(
			handle(&store, outside, &actor, ws, &path, &stale).await,
			Err(Error::Conflict(_))
		));
		assert!(
			handle(&unavailable, outside, &actor, ws, &path, &review)
				.await
				.is_err()
		);
		let reply = handle(&store, outside, &actor, ws, &path, &review)
			.await
			.unwrap();
		assert_eq!(reply.headers["cache-control"], "no-store");
		let enabled: Value = serde_json::from_slice(&reply.body).unwrap();
		let secret = enabled["webhook_secret"].as_str().unwrap();
		let repeated = webhook::enable(&store, outside, owner, ws, id, reviewed())
			.await
			.unwrap();
		let repeated: Value = serde_json::from_slice(&repeated.body).unwrap();
		assert!(repeated.get("webhook_secret").is_none());
		let mut req = request(
			"POST",
			br#"{"external_event_key":"build-4","payload":{"build":4}}"#,
		);
		let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
		mac.update(&req.body);
		let signature = format!("sha256={:x}", mac.finalize().into_bytes());
		req.headers.insert(
			aidash_capability::webhook::SIGNATURE_HEADER,
			signature.parse().unwrap(),
		);
		let body = req.body.clone();
		req.body = br#"{"external_event_key":"build-4","payload":{"build":5}}"#
			.as_slice()
			.into();
		assert!(matches!(
			webhook(&store, outside, ws, id, &req).await,
			Err(Error::Unauthorized)
		));
		req.body = body;
		assert!(webhook(&unavailable, outside, ws, id, &req).await.is_err());
		for duplicate in [false, true] {
			if duplicate {
				req.headers
					.remove(aidash_capability::webhook::SIGNATURE_HEADER);
				req.headers
					.insert("x-hub-signature-256", signature.parse().unwrap());
			}
			let reply = webhook(&store, outside, ws, id, &req).await.unwrap();
			let accepted: Value = serde_json::from_slice(&reply.body).unwrap();
			assert_eq!(accepted["duplicate"], duplicate);
		}
		assert_eq!(store.worker_demand(outside).await.unwrap().due_duties, 1);
		store
			.transact(outside, ws, |state, now| {
				assert_eq!(state.duties.events.len(), 1);
				assert_eq!(state.duties.events[0].payload, json!({"build":4}));
				state.stop_duty(owner, id, now)
			})
			.await
			.unwrap();
		assert_eq!(store.worker_demand(outside).await.unwrap().due_duties, 0);
		let renewed = webhook::enable(&managed, outside, owner, ws, id, reviewed())
			.await
			.unwrap();
		let renewed: Value = serde_json::from_slice(&renewed.body).unwrap();
		let new_secret = renewed["webhook_secret"].as_str().unwrap();
		assert!(new_secret != secret);
		assert!(matches!(
			webhook(&managed, outside, ws, id, &req).await,
			Err(Error::Unauthorized)
		));
		let mut mac = Hmac::<sha2::Sha256>::new_from_slice(new_secret.as_bytes()).unwrap();
		mac.update(&req.body);
		req.headers.insert(
			"x-hub-signature-256",
			format!("sha256={:x}", mac.finalize().into_bytes())
				.parse()
				.unwrap(),
		);
		webhook(&managed, outside, ws, id, &req).await.unwrap();
		let keys = signing::Keys(store.clone());
		let hook = DutyWebhook {
			tenant_id: tenant_of(&store, outside, ws).await,
			workspace_id: ws,
			duty_id: id,
		};
		let webhooks = Webhooks {
			repository: &store,
			secrets: &keys,
		};
		let rotated = "rotated-secret";
		webhooks
			.rotate(outside, ws, id, owner, &rotated.into())
			.await
			.unwrap();
		let mut mac = Hmac::<sha2::Sha256>::new_from_slice(rotated.as_bytes()).unwrap();
		mac.update(&req.body);
		let signature = format!("sha256={:x}", mac.finalize().into_bytes());
		assert!(
			keys.verify(hook, "3", &req.body, Some(&signature))
				.await
				.unwrap()
		);
		let staged = keys
			.add_version(outside, hook, &"staged".into())
			.await
			.unwrap();
		keys.destroy(outside, hook, &staged).await.unwrap();
		assert!(keys.destroy(outside, hook, "3").await.is_err());
		keys.disable(outside, hook, "3").await.unwrap();
		assert!(
			!keys
				.verify(hook, "3", &req.body, Some(&signature))
				.await
				.unwrap()
		);
		keys.delete(outside, hook).await.unwrap();
	})
	.await;
}

#[tokio::test]
async fn a_busy_duty_keeps_distinct_events_and_its_tasks_have_the_reviewed_concurrency() {
	use aidash_domain::duties::EventInput;
	let (_fixture, store, ws, owner) = workspace().await;
	let definition: Definition = serde_json::from_value(json!({
		"title":"Changed files","goal":"Review each file",
		"roster":[{"agent":{"agent_id":"analyst","agent_version":"1.0.0"},"count":3,"auto_update":true}],"initial_participants":3,"trigger":{"trigger_kind":"workspace_event","trigger_config":{"topic":"file.published"}},
		"coalesce_by_key":true
	}))
	.unwrap();
	test_root(async |outside| {
		let first = hire(&store, outside, ws, "analyst", "Analyze reports").await;
		in_tenant(&store, outside, ws, |state, now| {
			let mut next = state.registry.agents[&first].definition.clone();
			next.agent.agent_version = "2.0.0".into();
			state.register_agent(owner, next, now)
		})
		.await;
		let actor = member(owner);
		let post = |body: &serde_json::Value| request("POST", &serde_json::to_vec(body).unwrap());
		let mut narrow = json!(definition);
		narrow["max_concurrency"] = json!(1);
		assert!(matches!(
			handle(&store, outside, &actor, ws, &["duties"], &post(&narrow)).await,
			Err(Error::Unprocessable(_))
		));
		let mut review = json!(definition);
		review["max_concurrency"] = json!(5);
		let draft = handle(&store, outside, &actor, ws, &["duties"], &post(&review))
			.await
			.unwrap();
		let draft: serde_json::Value = serde_json::from_slice(&draft.body).unwrap();
		assert_eq!(draft["definition"]["max_concurrency"], 5);
		let id: aidash_domain::ids::DutyId = draft["id"].as_str().unwrap().parse().unwrap();
		let raw = id.to_string();
		let path = ["duties", &raw, "enable"];
		assert!(matches!(
			handle(
				&store,
				outside,
				&actor,
				ws,
				&path,
				&post(&json!(definition))
			)
			.await,
			Err(Error::Conflict(_))
		));
		handle(&store, outside, &actor, ws, &path, &post(&review))
			.await
			.unwrap();
		for (key, file) in [("a1", "a"), ("b1", "b"), ("c1", "c"), ("b2", "b")] {
			store
				.transact(outside, ws, |state, now| {
					state.workspace_event(
						"file.published",
						EventInput {
							external_event_key: key.into(),
							payload: json!({"name":file}),
						},
						Some(file.to_string()),
						now,
					)?;
					Ok(())
				})
				.await
				.unwrap();
			if key == "a1" {
				advance(&store, outside, ws).await.unwrap();
			}
		}
		advance(&store, outside, ws).await.unwrap();
		for expected in ["a1", "c1", "b2"] {
			store
				.transact(outside, ws, |state, now| {
					let pending = &state.duties.events;
					assert_eq!(pending.len(), 4);
					assert_eq!(pending[1].outcome, EventOutcome::Superseded);
					assert_eq!(pending[1].superseded_by_id, Some(pending[3].id));
					let mut open = state
						.tasks
						.values()
						.filter(|task| task.task.status.is_open());
					let active = open.next().unwrap();
					assert_eq!(active.agents.len(), 1);
					assert_eq!(active.agents[0].agent_version, "2.0.0");
					let current = &active.task;
					assert_eq!(current.max_concurrency, 5);
					assert!(open.next().is_none());
					let event = pending
						.iter()
						.find(|e| Some(e.id) == current.duty_event_id)
						.unwrap();
					assert_eq!(event.duty_id, id);
					assert_eq!(event.external_event_key, expected);
					assert_eq!(state.duties.due(&state.tasks, now), 0);
					state.stop_task(current.id, owner, now)
				})
				.await
				.unwrap();
			advance(&store, outside, ws).await.unwrap();
		}
		store
			.transact(outside, ws, |state, now| {
				assert_eq!(state.tasks.len(), 3);
				assert_eq!(state.duties.due(&state.tasks, now), 0);
				Ok(())
			})
			.await
			.unwrap();
	})
	.await;
}

#[tokio::test]
async fn tus_preserves_offset_on_conflict_and_removes_a_failed_checksum() {
	use base64::{Engine as _, engine::general_purpose::STANDARD};
	let (_fixture, store, ws, owner) = workspace().await;
	let actor = member(owner);
	test_root(async |outside| {
		let mut req = request("POST", b"");
		req.headers
			.insert("tus-resumable", "1.0.0".parse().unwrap());
		req.headers.insert("upload-length", "2".parse().unwrap());
		req.headers.insert(
			"upload-metadata",
			format!("sha256 {}", STANDARD.encode("0".repeat(64)))
				.parse()
				.unwrap(),
		);
		let created = handle(&store, outside, &actor, ws, &["uploads"], &req)
			.await
			.unwrap();
		assert_eq!(created.status, StatusCode::CREATED);
		let id = created.headers["location"]
			.to_str()
			.unwrap()
			.rsplit('/')
			.next()
			.unwrap();
		let path = ["uploads", id];
		req.method = "PATCH".into();
		req.headers.insert(
			"content-type",
			"application/offset+octet-stream".parse().unwrap(),
		);
		req.headers.insert("upload-offset", "0".parse().unwrap());
		req.body = "a".into();
		for status in [StatusCode::NO_CONTENT, StatusCode::CONFLICT] {
			let result = handle(&store, outside, &actor, ws, &path, &req)
				.await
				.unwrap();
			assert_eq!(result.status, status);
			assert_eq!(result.headers["tus-resumable"], "1.0.0");
		}
		req.method = "HEAD".into();
		req.body = Default::default();
		let head = handle(&store, outside, &actor, ws, &path, &req)
			.await
			.unwrap();
		assert_eq!(head.headers["upload-offset"], "1");
		assert_eq!(head.headers["upload-length"], "2");
		assert!(head.headers.contains_key("upload-expires"));
		req.method = "PATCH".into();
		req.headers.insert("upload-offset", "1".parse().unwrap());
		req.body = "b".into();
		let bad = handle(&store, outside, &actor, ws, &path, &req)
			.await
			.unwrap();
		assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
		req.method = "HEAD".into();
		req.body = Default::default();
		let head = handle(&store, outside, &actor, ws, &path, &req)
			.await
			.unwrap();
		assert_eq!(head.status, StatusCode::NOT_FOUND);
	})
	.await;
}

#[tokio::test]
async fn accepting_inbox_work_starts_one_independent_task_with_the_final_choices() {
	let (_fixture, store, ws, owner) = workspace().await;
	test_root(async |outside| {
		let agent = hire(&store, outside, ws, "analyst", "Review invoices").await;
		let (task, id) = store
			.transact(outside, ws, |state, now| {
				let task = state.start_task(
					NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws,
						requester: owner,
						title: "First".into(),
						goal: GoalText::parse("Inventory")?,
						limits: Default::default(),
						duty_event_id: None,
					},
					std::slice::from_ref(&agent),
					now,
				)?;
				let run = *state.tasks[&task].runs.keys().next().unwrap();
				let auth = state.acquire(task, run, "analyst", Duration::minutes(2), now)?;
				let id = state.propose_task(
					auth,
					"Invoice".into(),
					GoalText::parse("Check payment")?,
					"New invoice".into(),
					now,
				)?;
				state.stop_task(task, owner, now)?;
				Ok((task, id))
			})
			.await
			.unwrap();
		let actor = member(owner);
		let origin = task.to_string();
		let item = id.to_string();
		let path = ["tasks", &origin, "proposals", &item];
		let reply = crate::tasks::handle(&store, outside, &actor, ws, &path, &request("GET", &[]))
			.await
			.unwrap();
		let mut review: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
		review["start"]["request"] = json!("Verify payment terms");
		review["start"]["case_keys"] = json!(["vendor:invoice-3"]);
		let post = request("POST", &serde_json::to_vec(&review["start"]).unwrap());
		crate::tasks::handle(&store, outside, &actor, ws, &path, &post)
			.await
			.unwrap();
		assert!(
			crate::tasks::handle(&store, outside, &actor, ws, &path, &post)
				.await
				.is_err()
		);
		store
			.read_workspace(outside, ws, |state, _| {
				assert_eq!(state.tasks.len(), 2);
				let next = state.tasks.values().find(|s| s.task.id != task).unwrap();
				assert!(next.discovery.cases.contains("vendor:invoice-3"));
				assert_eq!(next.goals[0].text.as_str(), "Verify payment terms");
				assert_eq!(
					state.tasks[&task].discovery.proposals[&id].request.as_str(),
					"Check payment"
				);
				assert!(state.pending_task(owner, task, id).is_err());
				Ok(())
			})
			.await
			.unwrap();
	})
	.await;
}

#[tokio::test]
async fn only_the_reviewed_diff_reaches_the_tenant_once() {
	let (_fixture, store, ws, owner) = workspace().await;
	let by = Principal::Person(owner);
	test_root(async |outside| {
		let agent = hire(&store, outside, ws, "analyst", "Analyze reports").await;
		let (task, id, revision) = store
			.transact(outside, ws, |state, now| {
				let task = state.start_task(
					NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws,
						requester: owner,
						title: "Measure".into(),
						goal: GoalText::parse("Compare the reports")?,
						limits: Default::default(),
						duty_event_id: None,
					},
					std::slice::from_ref(&agent),
					now,
				)?;
				state.stop_task(task, owner, now)?;
				state.change_settings(
					owner,
					Settings {
						dreaming_enabled: Some(true),
						..Default::default()
					},
					now,
				)?;
				let Dreaming::Started(run) = state.start_dreaming(task, now)? else {
					panic!("Expected learning")
				};
				let auth = state.acquire(task, run, "learner", Duration::minutes(5), now)?;

				let first = state.create_note(
					by,
					NoteContent {
						title: "Invoice".into(),
						body: "Private client A".into(),
						tags: Default::default(),
					},
					None,
					now,
				)?;
				let second = state.create_note(
					by,
					NoteContent {
						title: "Invoice".into(),
						body: "Private client B".into(),
						tags: Default::default(),
					},
					None,
					now,
				)?;
				let conclusions = serde_json::from_value(json!([{
				"title":"Repeat",
				"text":"Private evidence",
				"support":[0,1],
				"proposed_goal":"",
				"improvement":{
				"kind":"agent",
				"target":agent.agent_id,
				"replacement":"Check the invoice date",
				"rationale":"Missed dates",
				"benefit":"Reduce corrections"}
				}]))?;
				state.synthesize(auth, &[(first, 1), (second, 1)], conclusions, now)?;
				let id = *state.tasks[&task]
					.discovery
					.improvements
					.keys()
					.next()
					.unwrap();
				Ok((task, id, state.review_revision(owner, task, id)?))
			})
			.await
			.unwrap();
		in_tenant(&store, outside, ws, |state, _| {
			assert!(state.registry_proposals.is_empty());
			Ok(())
		})
		.await;
		let mut decision = json!({"approve":revision});
		decision["approve"]["before"] = json!("stale");
		assert!(
			store
				.review_improvement(outside, ws, owner, task, id, decision)
				.await
				.is_err()
		);
		let approve = json!({"approve":revision});
		store
			.review_improvement(outside, ws, owner, task, id, approve.clone())
			.await
			.unwrap();
		assert!(
			store
				.review_improvement(outside, ws, owner, task, id, approve)
				.await
				.is_err()
		);
		in_tenant(&store, outside, ws, move |state, _| {
			assert_eq!(state.registry_proposals.len(), 1);
			assert_eq!(state.registry_proposals.values().next(), Some(&revision));
			assert!(
				!json!(state.registry_proposals)
					.to_string()
					.contains("Private")
			);
			Ok(())
		})
		.await;
	})
	.await;
}
