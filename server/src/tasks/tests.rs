use super::*;
use crate::{
	database::test_root,
	testing::{connect, hire, workspace},
};
use aidash_application::{
	external_operations::{Action, DispatchDecision},
	ports::blob_store::{
		BlobReader, BlobStore, OutsideIo, PutResult, StagedBlob, StorageGeneration,
	},
};
use aidash_domain::{
	Artifact,
	capabilities::Digest,
	consent::CallEffect,
	external_operations::{OperationState, Payload},
	ids::{ConnectionId, OperationId},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Duration;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use sqlx::Connection as _;
use std::{ops::Range, sync::Arc};

#[derive(Clone, Copy)]
struct Api<'a> {
	store: &'a Store,
	ws: WorkspaceId,
	person: IdentityId,
}

impl Api<'_> {
	fn actor(&self, run: Option<RunAuthority>) -> Actor {
		Actor {
			person: self.person,
			subject: "author".into(),
			email: None,
			run,
			script: None,
		}
	}

	async fn request(
		&self,
		outside: &mut OutsideTx,
		run: Option<RunAuthority>,
		route: &str,
		body: Option<Value>,
	) -> crate::Result<Reply> {
		let actor = self.actor(run);
		let (route, query) = route.split_once('?').unwrap_or((route, ""));
		let path: Vec<_> = route.split('/').collect();
		let req = Request {
			method: if body.is_some() { "POST" } else { "GET" }.into(),
			path: format!("/api/workspaces/{}/{}", self.ws, route),
			query: query
				.split_once('=')
				.map(|(k, v)| (k.into(), v.into()))
				.into_iter()
				.collect(),
			headers: Default::default(),
			body: body.map(|v| v.to_string()).unwrap_or_default().into(),
		};
		handle(self.store, outside, &actor, self.ws, &path, &req).await
	}

	async fn json(
		&self,
		outside: &mut OutsideTx,
		run: Option<RunAuthority>,
		route: &str,
		body: Option<Value>,
	) -> Value {
		let response = self.request(outside, run, route, body).await.unwrap();
		assert_eq!(response.status, StatusCode::OK);
		serde_json::from_slice(&response.body).unwrap()
	}

	async fn start(&self, outside: &mut OutsideTx) -> Vec<RunAuthority> {
		hire(self.store, outside, self.ws, "peer", "Write a report.").await;
		let task = self
			.json(
				outside,
				None,
				"tasks",
				Some(json!({"request":"Prepare a report."})),
			)
			.await;
		assert_eq!(task["initial_participants"], 3);
		assert_eq!(task["current_goal_revision"], 1);
		let id: TaskId = serde_json::from_value(task["id"].clone()).unwrap();
		let detail = self.json(outside, None, &format!("tasks/{id}"), None).await;
		assert_eq!(detail["goals"][0]["text"], "Prepare a report.");
		assert_eq!(detail["runs"].as_array().unwrap().len(), 3);
		self.store
			.transact(outside, self.ws, |s, now| {
				let ids = s.task(id)?.runs.keys().copied().collect::<Vec<_>>();
				ids.into_iter()
					.map(|run| s.acquire(id, run, "worker", Duration::minutes(3), now))
					.collect()
			})
			.await
			.unwrap()
	}
}

fn trust(store: &mut Store, connection: ConnectionId) -> EncodingKey {
	let key = rcgen::KeyPair::generate().unwrap();
	let public = key.public_key_raw();
	let jwk = json!({
		"kty":"EC","crv":"P-256",
		"x":URL_SAFE_NO_PAD.encode(&public[1..33]),
		"y":URL_SAFE_NO_PAD.encode(&public[33..])
	});
	store.receipt_keys =
		ReceiptKeys::parse(&json!({(connection.to_string()):jwk}).to_string()).unwrap();
	EncodingKey::from_ec_der(key.serialized_der())
}

#[tokio::test]
async fn only_a_person_confirms_an_uncertain_call_and_only_that_one() {
	let (_fixture, mut store, ws, person) = workspace().await;
	let connection = Uuid::new_v4().into();
	let service = trust(&mut store, connection);
	let api = Api {
		store: &store,
		ws,
		person,
	};
	test_root(async |outside| Box::pin(receipts(&api, outside, connection, service)).await).await;
}

async fn receipts(
	api: &Api<'_>,
	outside: &mut OutsideTx,
	connection: ConnectionId,
	service: EncodingKey,
) {
	let Api { store, ws, person } = *api;
	let peers = api.start(outside).await;
	let auth = peers[0];
	let task = auth.task_id;
	let action = |target: &str, title: &str| Action {
		request: None,
		connection_id: connection,
		operation: "send".into(),
		target: target.into(),
		payload: Payload {
			destination: "mail.example".into(),
			arguments: json!({"title":title}),
		},
		effect: CallEffect::Changes,
		claim: None,
		attempt_id: None,
	};
	connect(store, outside, ws, connection, "mail.example", "send").await;
	store
		.transact(outside, ws, |s, now| {
			for target in ["editor", "publisher", "archive"] {
				s.reserve_external(auth, action(target, "report"), now)?;
			}
			Ok(())
		})
		.await
		.unwrap();

	// A peer suggests different arguments. Choosing either proposal
	// invalidates the first question and asks for a new exact consent.
	let conflict = store
		.transact(outside, ws, |s, now| {
			s.reserve_external(peers[1], action("editor", "revision"), now)
		})
		.await
		.unwrap();
	let pending = api.json(outside, None, "approvals", None).await;
	let row = pending
		.as_array()
		.unwrap()
		.iter()
		.find(|a| a["id"] == json!(conflict.id))
		.unwrap();
	assert_eq!(row["state"], "payload_conflict");
	let choice = json!({
		"kind":"operation","resolution":"pick_call",
		"operation_id":conflict.id,"call":row["conflicting"]["call"]
	});
	let selected = api
		.json(
			outside,
			None,
			&format!("approvals/{}", conflict.id),
			Some(choice),
		)
		.await;
	assert_eq!(selected["arguments"]["title"], "revision");
	assert_eq!(selected["state"], "consent_pending");
	let pending = api.json(outside, None, "approvals", None).await;
	let history = pending.as_array().unwrap();
	let invalidated = history
		.iter()
		.find(|a| a["status"] == "invalidated")
		.unwrap();
	assert_eq!(invalidated["operation_id"], json!(conflict.id));
	assert!(invalidated["arguments"].is_null());
	let approvals: Vec<_> = history
		.iter()
		.filter(|a| a["status"] == "pending")
		.collect();
	assert_eq!(approvals.len(), 3);
	let mut dispatched = Vec::new();
	for approval in approvals {
		let id = approval["id"].as_str().unwrap();
		let decision = match approval["call"]["target"].as_str().unwrap() {
			"archive" => "deny",
			"publisher" => "grant",
			_ => "approve",
		};
		let route = if decision == "approve" {
			format!("approvals/{id}/respond")
		} else {
			format!("approvals/{id}")
		};
		let consent = json!({"kind":"consent","decision":decision,"call":approval["call"]});
		let mut changed = consent.clone();
		changed["call"]["target"] = json!("different");
		assert!(matches!(
			api.request(outside, None, &route, Some(changed)).await,
			Err(crate::Error::Conflict(_))
		));
		let approved = api.json(outside, None, &route, Some(consent)).await;
		if decision == "deny" {
			assert_eq!(approved["status"], "denied");
			continue;
		}
		assert_eq!(approved["status"], "approved");
		let operation_id: OperationId =
			serde_json::from_value(approved["operation_id"].clone()).unwrap();
		let decision = store
			.transact(outside, ws, |s, now| {
				s.dispatch_external(auth, operation_id, CallEffect::Changes, now)
			})
			.await
			.unwrap();
		assert!(matches!(decision, DispatchDecision::Send(_)));
		dispatched.push(operation_id);
	}
	let (first, second) = (dispatched[0], dispatched[1]);
	let first_route = format!("approvals/{first}/respond");
	let second_route = format!("approvals/{second}/respond");
	let open = api.json(outside, None, "approvals", None).await;
	let row = open
		.as_array()
		.unwrap()
		.iter()
		.find(|a| a["id"] == json!(first))
		.unwrap();
	let payload = json!({
		"aud":"aidash-operation-receipt/v1","exp":Utc::now().timestamp()+600,
		"workspace_id":ws,"task_id":task,"operation_id":first,
		"dispatched_at":row["dispatched_at"],"call":row["call"],"outcome":"succeeded"
	});
	let signed = encode(&Header::new(Algorithm::ES256), &payload, &service).unwrap();
	let receipt = |id: OperationId, reference: &str| json!({"kind":"operation","operation_id":id,"resolution":"attach_receipt","reference":reference});
	// A Message may name both calls, but it supplies no service evidence.
	api.json(
		outside,
		None,
		&format!("tasks/{task}/messages"),
		Some(json!({
			"body":format!("I think {first} happened and {second} was not sent.")
		})),
	)
	.await;
	let assertion = json!({"kind":"operation","operation_id":first,"resolution":"not_delivered"});
	assert!(matches!(
		api.request(outside, None, &first_route, Some(assertion))
			.await,
		Err(crate::Error::Unprocessable(_))
	));
	assert!(matches!(
		api.request(
			outside,
			None,
			&first_route,
			Some(receipt(first, "not sent"))
		)
		.await,
		Err(crate::Error::Unprocessable(_))
	));
	assert!(matches!(
		api.request(outside, None, &second_route, Some(receipt(first, &signed)))
			.await,
		Err(crate::Error::Unprocessable(_))
	));
	let absent = OperationId::from(Uuid::new_v4());
	assert!(matches!(
		api.request(
			outside,
			None,
			&format!("approvals/{absent}"),
			Some(receipt(absent, &signed))
		)
		.await,
		Err(crate::Error::NotFound(_))
	));
	assert!(matches!(
		api.request(outside, None, &second_route, Some(receipt(second, &signed)))
			.await,
		Err(crate::Error::Unprocessable(_))
	));
	assert!(matches!(
		api.request(
			outside,
			Some(auth),
			&first_route,
			Some(receipt(first, &signed))
		)
		.await,
		Err(crate::Error::Unauthorized)
	));
	store
		.transact(outside, ws, |s, now| {
			for id in [first, second] {
				assert!(s.take_dispatch(auth, id, None, now).is_err());
				assert!(
					s.dispatch_external(auth, id, CallEffect::Changes, now)
						.is_err()
				);
			}
			Ok(())
		})
		.await
		.unwrap();
	let settled = api
		.json(outside, None, &first_route, Some(receipt(first, &signed)))
		.await;
	assert_eq!(settled["state"], "succeeded");
	assert!(matches!(
		api.request(outside, None, &first_route, Some(receipt(first, &signed)))
			.await,
		Err(crate::Error::Conflict(_))
	));
	let approvals = api.json(outside, None, "approvals", None).await;
	let rows = approvals.as_array().unwrap();
	assert_eq!(rows.iter().filter(|a| a["status"] == "approved").count(), 2);
	assert!(
		rows.iter()
			.any(|a| a["status"] == "denied" && a["call"]["target"] == "archive")
	);
	assert!(
		rows.iter()
			.any(|a| a["state"] == "stopped" && a["call"]["target"] == "archive")
	);
	let completed = rows.iter().find(|a| a["id"] == json!(first)).unwrap();
	assert_eq!(completed["state"], "succeeded");
	assert_eq!(completed["receipts"][0]["reference"], signed);
	let pending: Vec<_> = rows
		.iter()
		.filter(|a| a["state"] == "dispatched_outcome_unknown")
		.collect();
	assert_eq!(pending.len(), 1);
	assert_eq!(pending[0]["operation_id"], json!(second));
	let stop = json!({"kind":"operation","operation_id":second,"resolution":"stop"});
	let stopped = api
		.json(outside, None, &format!("approvals/{second}"), Some(stop))
		.await;
	assert!(stopped["dependent_work_stopped_at"].is_string());
	let history = api.json(outside, None, "approvals", None).await;
	assert!(history.as_array().unwrap().contains(&stopped));
	store
		.transact(outside, ws, |s, _| {
			let ops = &s.task(task)?.operations;
			let a = ops.iter().find(|o| o.id == first).unwrap();
			let b = ops.iter().find(|o| o.id == second).unwrap();
			assert_eq!(a.state, OperationState::Succeeded);
			assert_eq!(a.receipts.len(), 1);
			assert_eq!(a.receipts[0].supplied_by, Some(person));
			assert_eq!(b.state, OperationState::DispatchedOutcomeUnknown);
			assert!(b.is_stopped() && b.receipts.is_empty());
			assert!(s.approvals(person)?.is_empty());
			Ok(())
		})
		.await
		.unwrap();

	// Stopping a dependency is final even if the service later confirms
	// that nothing left. The exact receipt can still settle the history.
	let mut proof = payload;
	proof["operation_id"] = json!(second);
	proof["call"] = stopped["call"].clone();
	proof["dispatched_at"] = stopped["dispatched_at"].clone();
	proof["outcome"] = json!("not_sent");
	let late = encode(&Header::new(Algorithm::ES256), &proof, &service).unwrap();
	let resolved = api
		.json(outside, None, &second_route, Some(receipt(second, &late)))
		.await;
	assert_eq!(resolved["state"], "definitely_not_sent");
	assert_eq!(
		resolved["dependent_work_stopped_at"],
		stopped["dependent_work_stopped_at"]
	);
	store
		.transact(outside, ws, |s, now| {
			assert!(s.take_dispatch(auth, second, None, now).is_err());
			assert!(
				s.dispatch_external(auth, second, CallEffect::Changes, now)
					.is_err()
			);
			Ok(())
		})
		.await
		.unwrap();
}

#[tokio::test]
async fn published_work_renews_once_and_only_the_active_submitter_can_replace_it() {
	let (_fixture, store, ws, person) = workspace().await;
	let api = Api {
		store: &store,
		ws,
		person,
	};
	test_root(async |outside| Box::pin(shared_task(&api, outside)).await).await;
}

async fn shared_task(api: &Api<'_>, outside: &mut OutsideTx) {
	let peers = api.start(outside).await;
	let (author, other) = (peers[0], peers[1]);
	human_reply(api, outside, peers[2]).await;
	let task = format!("tasks/{}", author.task_id);
	let usage = api.json(outside, None, "usage", None).await;
	assert_eq!(usage["tasks"][0]["task_id"], json!(author.task_id));
	assert_eq!(usage["workspace"]["spent_nanocredits"], 0);
	let claims = format!("{task}/claims");
	let resource = json!({"resource_kind":"page","resource_key":"one","input_version":"book-v2"});
	let grant = api
		.json(outside, Some(author), &claims, Some(resource.clone()))
		.await;
	let queued = api
		.json(outside, Some(other), &claims, Some(resource))
		.await;
	assert_eq!(queued["id"], grant["id"]);
	assert_eq!(queued["waiting_run_ids"], json!([other.run_id]));
	let hold = json!({"claim_id":grant["id"],"claim_generation":grant["claim_generation"]});
	let data = json!({
		"invocation_id":Uuid::new_v4(),
		"name":"report.txt",
		"claim":hold,
		"media_type":"text/plain",
		"completed_range":{"unit":"page","from":1,"through":1}
	});
	let bytes = b"Findings on page one.";
	let version = publish(api.store, outside, author, data.clone(), bytes.to_vec())
		.await
		.unwrap();
	let repeated = publish(api.store, outside, author, data.clone(), bytes.to_vec())
		.await
		.unwrap();
	assert_eq!(version.reference(), repeated.reference());
	let mut different_grant = data.clone();
	different_grant["claim"]["claim_generation"] = json!(2);
	assert!(matches!(
		publish(api.store, outside, author, different_grant, bytes.to_vec()).await,
		Err(Error::Conflict(_))
	));
	assert!(matches!(
		publish(api.store, outside, author, data, b"changed".to_vec()).await,
		Err(Error::Conflict(_))
	));
	let list = api
		.json(outside, None, &format!("{task}/artifacts"), None)
		.await;
	assert_eq!(list, json!([public(&version)]));
	assert!(list[0].get("storage_key").is_none());
	let route = format!("artifacts/{}/versions/1/content", version.id);
	let response = api.request(outside, None, &route, None).await.unwrap();
	assert_eq!(response.body.as_ref(), bytes);
	let board = api
		.json(outside, None, &format!("{task}/messages?view=board"), None)
		.await;
	let item = board
		.as_array()
		.unwrap()
		.iter()
		.find(|e| e["message"]["board_kind"] == "handover")
		.unwrap();
	assert_eq!(
		item["message"]["artifact_refs"],
		json!([version.reference()])
	);
	let renew = format!("{claims}/{}/renew", grant["id"].as_str().unwrap());
	let progress = json!({
		"claim_generation":grant["claim_generation"],
		"progress_fingerprint":format!("artifact:sha256:{}",version.sha256)
	});
	let renewed = api
		.json(outside, Some(author), &renew, Some(progress.clone()))
		.await;
	assert_eq!(renewed["hard_cap_at"], grant["hard_cap_at"]);
	assert!(matches!(
		api.request(outside, Some(author), &renew, Some(progress))
			.await,
		Err(crate::Error::Conflict(_))
	));
	let candidates = format!("{task}/candidates");
	let submission = |answer: &str| json!({"answer_text":answer,"goal_revision":1,"artifact_versions":[version.reference()]});
	let first = api
		.json(
			outside,
			Some(author),
			&candidates,
			Some(submission("Page one")),
		)
		.await;
	assert_eq!(first["status"], "pending_judgment");
	let attempts = api
		.json(outside, None, &format!("{task}/judgments"), None)
		.await;
	assert_eq!(attempts[0]["candidate_id"], first["id"]);
	let run = serde_json::from_value(attempts[0]["judge_run_id"].clone()).unwrap();
	let judge = api
		.store
		.transact(outside, api.ws, |s, now| {
			s.acquire(author.task_id, run, "judge", Duration::minutes(3), now)
		})
		.await
		.unwrap();
	let draft = uploaded_draft(api, outside, author, hold).await;
	assert_eq!((draft.artifact_id, draft.version), (version.id, 2));
	assert_eq!(
		read(api.store, outside, judge, version.reference())
			.await
			.unwrap(),
		bytes
	);
	assert!(matches!(
		read(api.store, outside, judge, draft).await,
		Err(Error::NotFound(_))
	));
	let queued = api
		.json(
			outside,
			Some(other),
			&candidates,
			Some(submission("Alternate")),
		)
		.await;
	assert_eq!(queued["status"], "queued");
	let mut replacement = submission("Page one, revised");
	replacement["replaces_candidate_id"] = first["id"].clone();
	let refusal = api
		.request(outside, Some(other), &candidates, Some(replacement.clone()))
		.await;
	assert!(
		matches!(refusal, Err(crate::Error::Application(e)) if matches!(*e, Error::ToolRefused(_)))
	);
	let active = api
		.json(
			outside,
			Some(author),
			&candidates,
			Some(replacement.clone()),
		)
		.await;
	assert_eq!(active["status"], "pending_judgment");
	assert_ne!(active["id"], first["id"]);
	let attempts = api
		.json(outside, None, &format!("{task}/judgments"), None)
		.await;
	assert_eq!(attempts[0]["state"], "discarded");
	assert_eq!(attempts[1]["candidate_id"], active["id"]);
	let Err(stale) = api
		.request(outside, Some(author), &candidates, Some(replacement))
		.await
	else {
		panic!("Only the first replacement wins");
	};
	let stale = stale.http_response();
	assert_eq!(stale.status, StatusCode::CONFLICT);
	let body: Value = serde_json::from_slice(&stale.body).unwrap();
	assert_eq!(body["current"], active["id"]);
	assert_eq!(body["goal_revision"], 1);
	let revised = api
		.json(
			outside,
			None,
			&format!("{task}/goal"),
			Some(json!({"expected_revision":1,"text":"Write a shorter report."})),
		)
		.await;
	assert_eq!(revised["revision"], 2);
	let candidates = api.json(outside, None, &candidates, None).await;
	let rows = candidates.as_array().unwrap();
	assert_eq!(rows.len(), 3);
	assert!(rows.iter().all(|row| row["status"] == "superseded"));

	let release = format!("{claims}/{}/release", grant["id"].as_str().unwrap());
	let response = api
		.request(
			outside,
			Some(author),
			&release,
			Some(json!({"claim_generation":grant["claim_generation"]})),
		)
		.await
		.unwrap();
	assert_eq!(response.status, StatusCode::NO_CONTENT);
	let stopped = api
		.json(outside, None, &format!("{task}/stop"), Some(json!({})))
		.await;
	assert_eq!(stopped["status"], "stopped");
	assert!(
		read(api.store, outside, author, version.reference())
			.await
			.is_err()
	);
	let visible = api.request(outside, None, &route, None).await.unwrap();
	assert_eq!(visible.body.as_ref(), bytes);
}

async fn human_reply(api: &Api<'_>, outside: &mut OutsideTx, run: RunAuthority) {
	let thread = format!("tasks/{}/messages", run.task_id);
	let question = api
		.json(
			outside,
			Some(run),
			&thread,
			Some(json!({"body":"Which edition?","board_kind":"question"})),
		)
		.await;
	api.store
		.transact(outside, api.ws, |s, now| {
			s.leave(
				run,
				aidash_domain::task::Leave::Wait(aidash_domain::task::WaitReason::HumanQuestion),
				now,
			)?;
			s.task_mut(run.task_id)?
				.wait_keys
				.insert(run.run_id, question["id"].as_str().unwrap().to_owned());
			Ok(())
		})
		.await
		.unwrap();
	api.json(outside, None, &thread, Some(json!({"body":"Unrelated"})))
		.await;
	api.store
		.transact(outside, api.ws, |s, _| {
			assert_eq!(
				s.task(run.task_id)?.run(run.run_id)?.phase,
				aidash_domain::RunPhase::WaitingForHuman
			);
			Ok(())
		})
		.await
		.unwrap();
	api.json(
		outside,
		None,
		&thread,
		Some(json!({"body":"Second edition","reply_to_id":question["id"]})),
	)
	.await;
	api.store
		.transact(outside, api.ws, |s, _| {
			let task = s.task(run.task_id)?;
			assert_eq!(task.run(run.run_id)?.phase, aidash_domain::RunPhase::Ready);
			assert_eq!(task.wait_inputs[&run.run_id], "Second edition");
			assert!(task.released_waits.contains(&run.run_id));
			Ok(())
		})
		.await
		.unwrap();
}

async fn uploaded_draft(
	api: &Api<'_>,
	outside: &mut OutsideTx,
	author: RunAuthority,
	hold: Value,
) -> ArtifactVersionRef {
	let mut request = Request {
		method: "POST".into(),
		path: format!("/api/workspaces/{}/uploads", api.ws),
		query: Default::default(),
		headers: Default::default(),
		body: Default::default(),
	};
	request
		.headers
		.insert("tus-resumable", "1.0.0".parse().unwrap());
	request
		.headers
		.insert("upload-length", "9".parse().unwrap());
	let actor = api.actor(None);
	let created =
		crate::resources::handle(api.store, outside, &actor, api.ws, &["uploads"], &request)
			.await
			.unwrap();
	assert_eq!(created.status, StatusCode::CREATED);
	request.path = created.headers["location"].to_str().unwrap().to_owned();
	let id = request.path.rsplit('/').next().unwrap();
	let route = format!("tasks/{}/artifacts", author.task_id);
	let metadata = json!({"upload_id":id,"name":"report.txt","claim":hold});
	assert!(matches!(
		api.request(outside, Some(author), &route, Some(metadata.clone()))
			.await,
		Err(crate::Error::Conflict(_))
	));
	request.method = "PATCH".into();
	request
		.headers
		.insert("upload-offset", "0".parse().unwrap());
	request.headers.insert(
		"content-type",
		"application/offset+octet-stream".parse().unwrap(),
	);
	request.body = "New draft".into();
	let appended = crate::resources::handle(
		api.store,
		outside,
		&actor,
		api.ws,
		&["uploads", id],
		&request,
	)
	.await
	.unwrap();
	assert_eq!(appended.status, StatusCode::NO_CONTENT);
	assert!(matches!(
		api.request(outside, None, &route, Some(metadata.clone()))
			.await,
		Err(crate::Error::Unauthorized)
	));
	let draft = api
		.json(outside, Some(author), &route, Some(metadata))
		.await;
	let artifact_id = serde_json::from_value(draft["id"].clone()).unwrap();
	let version = serde_json::from_value(draft["version"].clone()).unwrap();
	let route = format!("artifacts/{artifact_id}/versions/{version}/content");
	let reply = api.request(outside, None, &route, None).await.unwrap();
	assert_eq!(reply.body.as_ref(), b"New draft");
	ArtifactVersionRef {
		artifact_id,
		version,
	}
}

/// One published file of a Task at work.
async fn published(api: &Api<'_>, outside: &mut OutsideTx) -> (Vec<RunAuthority>, Artifact) {
	let runs = api.start(outside).await;
	let data = json!({
		"invocation_id":Uuid::new_v4(),"name":"SKILL.md","media_type":"text/markdown"
	});
	let version = publish(api.store, outside, runs[0], data, b"Read this.".to_vec())
		.await
		.unwrap();
	(runs, version)
}

fn read_routes(task: TaskId, file: &Artifact) -> Vec<String> {
	let mut routes: Vec<_> = [
		"artifacts",
		"messages",
		"messages?view=board",
		"claims",
		"candidates",
		"judgments",
	]
	.map(|tail| format!("tasks/{task}/{tail}"))
	.into();
	routes.push(format!(
		"artifacts/{}/versions/{}/content",
		file.id, file.version
	));
	routes
}

/// Regression: opening a small file waited for every Run that was saving its step.
#[tokio::test]
async fn reading_a_workspace_waits_for_nobody_who_writes_in_it() {
	use crate::database::lock_order::{self, SortedIds};
	let (_fixture, store, ws, person) = workspace().await;
	let api = Api {
		store: &store,
		ws,
		person,
	};
	let (runs, file, scope) = test_root(async |outside| {
		let (runs, file) = Box::pin(published(&api, outside)).await;
		(runs, file, store.scope(outside, ws).await.unwrap())
	})
	.await;
	let task = runs[0].task_id;
	let mut rival = store.pool.begin_elsewhere(&scope).await.unwrap();
	lock_order::lock_rows::<lock_order::Tenants, lock_order::Update>(
		&mut *rival,
		SortedIds::new([scope.tenant().unwrap()]),
	)
	.await
	.unwrap();
	lock_order::lock_rows::<lock_order::Workspaces, lock_order::Update>(
		&mut *rival,
		SortedIds::new([ws.get()]),
	)
	.await
	.unwrap();
	lock_order::lock_rows::<lock_order::Tasks, lock_order::Update>(
		&mut *rival,
		SortedIds::new([task.get()]),
	)
	.await
	.unwrap();
	let local = tokio::task::LocalSet::new();
	local
		.run_until(async {
			let writing = store.clone();
			let writer = tokio::task::spawn_local(async move {
				test_root(async |outside| writing.transact(outside, ws, |_, _| Ok(())).await).await
			});
			test_root(async |outside| {
				let mut routes = read_routes(task, &file);
				routes.extend(["tasks".into(), "usage".into()]);
				for route in routes {
					for run in [None, Some(runs[0])] {
						let reply = tokio::time::timeout(
							std::time::Duration::from_secs(20),
							api.request(outside, run, &route, None),
						)
						.await
						.unwrap_or_else(|_| panic!("{route} waited for the lock"))
						.unwrap();
						assert_eq!(reply.status, StatusCode::OK, "{route}");
					}
				}
			})
			.await;
			assert!(!writer.is_finished(), "a change still waits for its turn");
			rival.rollback().await.unwrap();
			writer.await.unwrap().unwrap();
		})
		.await;
}

#[tokio::test]
async fn a_read_without_a_lock_refuses_whom_a_change_refuses() {
	let (fixture, store, ws, person) = workspace().await;
	let elsewhere = WorkspaceId::from(fixture.workspace("elsewhere").await.workspace().unwrap());
	let api = Api {
		store: &store,
		ws,
		person,
	};
	test_root(async |outside| {
		Box::pin(async {
			let (runs, file) = published(&api, outside).await;
			let (first, task) = (runs[0], runs[0].task_id);
			let routes = read_routes(task, &file);

			let stranger = IdentityId::from(Uuid::new_v4());
			let refusal = store
				.transact(outside, ws, |state, _| state.access(stranger).map(|_| ()))
				.await
				.unwrap_err();
			let refused = semantic(refusal).http_response().status;
			let strange = Api {
				person: stranger,
				..api
			};
			for route in routes.iter().map(String::as_str).chain(["tasks", "usage"]) {
				let Err(error) = strange.request(outside, None, route, None).await else {
					panic!("{route} let a stranger in");
				};
				assert_eq!(error.http_response().status, refused, "{route}");
			}

			// The rows of the other Workspace are out of reach there.
			let owner = store
				.transact(outside, elsewhere, |state, _| {
					Ok(state.tenant.owner_identity_id)
				})
				.await
				.unwrap();
			let other = Api {
				store: &store,
				ws: elsewhere,
				person: owner,
			};
			assert_eq!(other.json(outside, None, "tasks", None).await, json!([]));
			let usage = other.json(outside, None, "usage", None).await;
			assert_eq!(usage["tasks"], json!([]));
			for route in &routes {
				let Err(error) = other.request(outside, None, route, None).await else {
					panic!("{route} showed another Workspace");
				};
				assert_eq!(error.http_response().status, StatusCode::NOT_FOUND);
			}

			let next = store
				.transact(outside, ws, move |state, now| take_over(state, first, now))
				.await
				.unwrap();
			for route in &routes {
				assert!(
					api.request(outside, Some(first), route, None)
						.await
						.is_err(),
					"{route} served a Run that lost its lease"
				);
				api.request(outside, Some(next), route, None).await.unwrap();
			}

			let version = file.reference();
			store
				.transact(outside, ws, move |state, now| {
					state.withdraw_artifact(task, person, version, now)
				})
				.await
				.unwrap();
			let listed = api.json(outside, None, &routes[0], None).await;
			assert_eq!(listed, json!([]));
			let content = routes.last().unwrap();
			for run in [None, Some(next)] {
				assert!(matches!(
					api.request(outside, run, content, None).await,
					Err(crate::Error::NotFound(_))
				));
			}
		})
		.await
	})
	.await;
}

fn take_over(
	state: &mut WorkspaceState,
	first: RunAuthority,
	now: DateTime<Utc>,
) -> Result<RunAuthority> {
	let run = state.task_mut(first.task_id)?.runs.get_mut(&first.run_id);
	run.unwrap().lease_expires_at = Some(now);
	state.acquire(
		first.task_id,
		first.run_id,
		"replacement",
		Duration::minutes(3),
		now,
	)
}

/// Whoever loses access while the bytes are on their way does not get them.
#[tokio::test]
async fn a_loss_of_access_during_the_blob_read_keeps_the_bytes_back() {
	let (_fixture, mut store, ws, person) = workspace().await;
	let gate = Arc::new(Gate {
		inner: store.blobs.clone(),
		reached: Default::default(),
		go: Default::default(),
	});
	let (runs, file) = {
		let api = Api {
			store: &store,
			ws,
			person,
		};
		test_root(async |outside| Box::pin(published(&api, outside)).await).await
	};
	store.blobs = gate.clone();
	let (first, version) = (runs[0], file.reference());
	let read = async |run, change: fn(&mut WorkspaceState, Loss, DateTime<Utc>) -> Result<()>| {
		let reading = store.clone();
		let reader = tokio::task::spawn_local(async move {
			let api = Api {
				store: &reading,
				ws,
				person,
			};
			let route = format!(
				"artifacts/{}/versions/{}/content",
				version.artifact_id, version.version
			);
			test_root(async |outside| api.request(outside, run, &route, None).await).await
		});
		gate.reached.notified().await;
		let loss = Loss {
			person,
			run: first,
			version,
		};
		test_root(async |outside| {
			store
				.transact(outside, ws, move |state, now| change(state, loss, now))
				.await
				.unwrap()
		})
		.await;
		gate.go.notify_one();
		reader.await.unwrap()
	};
	tokio::task::LocalSet::new()
		.run_until(async {
			let kept = read(Some(first), |_, _, _| Ok(())).await.unwrap();
			assert_eq!(kept.body.as_ref(), b"Read this.");
			let lease = read(Some(first), |state, loss, now| {
				take_over(state, loss.run, now).map(|_| ())
			})
			.await;
			assert!(lease.is_err());
			let membership = read(None, |state, loss, _| {
				state.workspace.access_mode = aidash_domain::WorkspaceAccessMode::Restricted;
				state.members.remove(&loss.person);
				Ok(())
			})
			.await;
			assert!(membership.is_err());
			test_root(async |outside| {
				store
					.transact(outside, ws, |state, _| {
						state.workspace.access_mode = aidash_domain::WorkspaceAccessMode::Open;
						Ok(())
					})
					.await
					.unwrap()
			})
			.await;
			let withdrawal = read(None, |state, loss, now| {
				state.withdraw_artifact(loss.run.task_id, loss.person, loss.version, now)
			})
			.await;
			assert!(matches!(withdrawal, Err(crate::Error::NotFound(_))));
		})
		.await;
}

#[derive(Clone, Copy)]
struct Loss {
	person: IdentityId,
	run: RunAuthority,
	version: ArtifactVersionRef,
}

/// Stops each read of a published file until the test lets it go on.
struct Gate {
	inner: Arc<dyn BlobStore>,
	reached: tokio::sync::Notify,
	go: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl BlobStore for Gate {
	async fn get_at(
		&self,
		io: OutsideIo<'_>,
		ws: WorkspaceId,
		digest: Digest,
		generation: StorageGeneration,
		range: Option<Range<u64>>,
	) -> Result<Option<BlobReader>> {
		self.reached.notify_one();
		self.go.notified().await;
		self.inner.get_at(io, ws, digest, generation, range).await
	}
	async fn put_if_absent(
		&self,
		_: WorkspaceId,
		_: Digest,
		_: u64,
		_: BlobReader,
	) -> Result<PutResult> {
		unreachable!("only read")
	}
	async fn get(
		&self,
		_: WorkspaceId,
		_: Digest,
		_: Option<Range<u64>>,
	) -> Result<Option<BlobReader>> {
		unreachable!("only read at a generation")
	}
	async fn exists(&self, _: WorkspaceId, _: Digest) -> Result<bool> {
		unreachable!("only read")
	}
	async fn delete(&self, _: WorkspaceId, _: Digest) -> Result<()> {
		unreachable!("only read")
	}
	async fn delete_workspace(&self, _: WorkspaceId) -> Result<()> {
		unreachable!("only read")
	}
	async fn put_if_absent_at(
		&self,
		_: OutsideIo<'_>,
		_: WorkspaceId,
		_: Digest,
		_: u64,
		_: StorageGeneration,
		_: BlobReader,
	) -> Result<PutResult> {
		unreachable!("only read")
	}
	async fn exists_at(
		&self,
		_: OutsideIo<'_>,
		_: WorkspaceId,
		_: Digest,
		_: StorageGeneration,
	) -> Result<bool> {
		unreachable!("only read")
	}
	async fn delete_at(
		&self,
		_: OutsideIo<'_>,
		_: WorkspaceId,
		_: Digest,
		_: StorageGeneration,
	) -> Result<()> {
		unreachable!("only read")
	}
	async fn stage_stream_at(
		&self,
		_: OutsideIo<'_>,
		_: WorkspaceId,
		_: BlobReader,
	) -> Result<StagedBlob> {
		unreachable!("only read")
	}
	async fn publish_staged_at(
		&self,
		_: OutsideIo<'_>,
		_: StagedBlob,
		_: StorageGeneration,
	) -> Result<PutResult> {
		unreachable!("only read")
	}
	async fn abort_staged_at(&self, _: OutsideIo<'_>, _: StagedBlob) -> Result<()> {
		unreachable!("only read")
	}
}

/// Regression: the phase came from the transaction that made the change and its time from a later
/// one, so a Run that a Worker took in between was "ready" since the moment it began to run.
#[tokio::test]
async fn a_run_taken_right_after_a_stop_or_a_redo_is_shown_as_of_one_moment() {
	let (db, store, ws, person) = workspace().await;
	let api = Api {
		store: &store,
		ws,
		person,
	};
	let runs = test_root(async |outside| {
		let runs = api.start(outside).await;
		let waiting = runs[2];
		store
			.transact(outside, ws, move |state, now| {
				state.leave(waiting, aidash_domain::task::Leave::Yield, now)
			})
			.await
			.unwrap();
		runs
	})
	.await;
	// From now on a Worker takes every Run that is ready before anybody can read what a change left.
	// The trigger runs in the transaction of that change, under the Workspace lock that it holds.
	let mut owner = sqlx::PgConnection::connect(&db.owner_url).await.unwrap();
	sqlx::raw_sql(
		"CREATE FUNCTION public.test_take_runs() RETURNS trigger LANGUAGE plpgsql AS $$
		BEGIN
			UPDATE public.task_runs SET phase = 'running',
				execution_generation = execution_generation + 1,
				lease_holder_worker_id = 'rival', lease_expires_at = now() + interval '1 hour',
				phase_changed_at = clock_timestamp()
			WHERE workspace_id = NEW.workspace_id AND phase = 'ready';
			RETURN NULL;
		END $$;
		CREATE CONSTRAINT TRIGGER test_take_runs AFTER INSERT OR UPDATE ON public.task_runs
			DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (NEW.phase IN ('ready', 'stopped'))
			EXECUTE FUNCTION public.test_take_runs();",
	)
	.execute(&mut owner)
	.await
	.unwrap();
	let task = runs[0].task_id;
	test_root(async |outside| {
		for (run, action) in [(runs[1], "stop"), (runs[0], "redo")] {
			let route = format!("tasks/{task}/runs/{}/{action}", run.run_id);
			let reply = api.json(outside, None, &route, Some(json!({}))).await;
			let shown = if action == "redo" {
				&reply["task"]
			} else {
				&reply
			};
			let now = api
				.json(outside, None, &format!("tasks/{task}"), None)
				.await;
			assert_eq!(shown, &now, "{action}");
			let phases = shown["runs"].as_array().unwrap().iter();
			let taken = phases.filter(|run| run["phase"] == "running").count();
			assert_eq!(taken, 2, "{action}");
		}
	})
	.await;
}

#[tokio::test]
async fn addressed_messages_and_shared_notices_survive_reloading_the_timeline() {
	use crate::api_schema::conformance::conforms;
	use aidash_domain::{PeerWait, PeerWaitCondition};
	let (_fixture, store, ws, person) = workspace().await;
	let api = Api {
		store: &store,
		ws,
		person,
	};
	test_root(async |outside| {
		let runs = api.start(outside).await;
		let (sender, recipient, waiter) = (runs[0], runs[1], runs[2]);
		let id = sender.task_id;
		let task = format!("tasks/{id}");
		let path = format!("{task}/messages");
		let urgent = |body: &str| {
			json!({
				"body": body, "recipient_run_ids":[recipient.run_id],
				"priority":"urgent", "reason":"duplicate_work"
			})
		};
		let post = urgent("Already done");
		conforms("NewMessage", &post);
		let first = api.json(outside, Some(sender), &path, Some(post)).await;
		conforms("Message", &first);
		assert_eq!(first["recipient_run_ids"], json!([recipient.run_id]));
		assert_eq!(first["priority"], "urgent");
		assert_eq!(first["reason"], "duplicate_work");
		assert_eq!(first["task_seq"], 1);
		for body in [
			json!({"body":"No reason", "priority":"urgent", "recipient_run_ids":[recipient.run_id]}),
			json!({"body":"All", "priority":"urgent", "reason":"duplicate_work"}),
			json!({"body":"Two", "priority":"urgent", "reason":"duplicate_work",
				"recipient_run_ids":[recipient.run_id, waiter.run_id]}),
			json!({"body":"Self", "recipient_run_ids":[sender.run_id]}),
			json!({"body":"Unknown", "recipient_run_ids":[Uuid::new_v4()]}),
			json!({"body":"Typo", "recipients":[recipient.run_id]}),
		] {
			let error = api
				.request(outside, Some(sender), &path, Some(body))
				.await
				.err()
				.unwrap();
			assert_eq!(
				error.http_response().status,
				StatusCode::UNPROCESSABLE_ENTITY
			);
		}
		store
			.transact_task(outside, ws, id, |s, now| {
				let notice = s.next_urgent(recipient, now)?.unwrap();
				assert!(s.note_urgent_interruption(recipient, notice.id, now)?);
				s.turn(recipient, now)?;
				Ok(())
			})
			.await
			.unwrap();
		let second = api
			.json(
				outside,
				Some(sender),
				&path,
				Some(urgent("Check another source")),
			)
			.await;
		let broadcast = api
			.json(
				outside,
				None,
				&path,
				Some(json!({"body":"Pause", "priority":"urgent"})),
			)
			.await;
		api.json(
			outside,
			None,
			&format!("{task}/goal"),
			Some(json!({"text":"Check both sources","expected_revision":1})),
		)
		.await;
		store
			.transact_task(outside, ws, id, |s, now| {
				let goal = s.task(id)?.messages.last().unwrap().clone();
				s.presented_messages(sender, &[goal], now)?;
				s.turn(waiter, now)?;
				s.peer_wait(
					waiter,
					PeerWait {
						any_of: vec![PeerWaitCondition::Elapsed { seconds: 120 }],
						timeout_seconds: Some(300),
					},
					now,
				)?;
				Ok(())
			})
			.await
			.unwrap();
		let detail = api.json(outside, None, &task, None).await;
		let timeline = api
			.json(outside, None, &format!("{task}/timeline"), None)
			.await;
		conforms("TaskDetail", &detail);
		conforms("TaskTimeline", &timeline);
		let runs = detail["runs"].as_array().unwrap();
		conforms("TaskRun[]", &detail["runs"]);
		assert_eq!(
			runs.iter()
				.filter(|r| r.get("peer_wait") == Some(&Value::Null))
				.count(),
			2
		);
		let waiting = runs
			.iter()
			.find(|r| r["id"] == json!(waiter.run_id))
			.unwrap();
		assert_eq!(waiting["wait_reason"], "peer");
		assert_eq!(waiting["wait_detail"], "peer_wait");
		conforms("PeerWaitRegistration", &waiting["peer_wait"]);
		assert_eq!(
			waiting["peer_wait"]["any_of"][0],
			json!({"kind":"elapsed","seconds":120})
		);
		assert_eq!(timeline["task"]["runs"], detail["runs"]);
		assert_eq!(timeline["task"]["notices"], detail["notices"]);
		assert_eq!(timeline["notices"], detail["notices"]);
		conforms("TaskNoticeItem[]", &detail["notices"]);
		let notices = detail["notices"].as_array().unwrap();
		assert_eq!(notices.len(), 8);
		let directed = notices
			.iter()
			.find(|n| n["message_id"] == first["id"])
			.unwrap();
		assert_eq!(directed["run_id"], json!(recipient.run_id));
		assert_eq!(directed["kind"], "mention");
		assert_eq!(directed["delivery_state"], "presented");
		assert!(directed["interrupted_at"].is_string() && directed["presented_at"].is_string());
		let limited = notices
			.iter()
			.find(|n| n["message_id"] == second["id"])
			.unwrap();
		assert_eq!(limited["delivery_state"], "downgraded");
		assert_eq!(limited["priority"], "high");
		for run in [sender, recipient, waiter] {
			let shared: Vec<_> = notices
				.iter()
				.filter(|n| {
					n["run_id"] == json!(run.run_id)
						&& n["priority"] == "urgent"
						&& n["message_id"] != first["id"]
				})
				.collect();
			assert_eq!(shared.len(), 2);
			assert_eq!(shared[0]["message_id"], broadcast["id"]);
			assert_eq!(shared[0]["kind"], "broadcast");
			assert_eq!(shared[1]["kind"], "goal_revised");
			let broadcast_state = if run == waiter {
				"presented"
			} else {
				"pending"
			};
			assert_eq!(shared[0]["delivery_state"], broadcast_state);
			let goal_state = if run == recipient {
				"pending"
			} else {
				"presented"
			};
			assert_eq!(shared[1]["delivery_state"], goal_state);
			if run == sender {
				assert!(shared[1]["presented_at"].is_string());
			}
		}
		api.json(
			outside,
			None,
			&format!("{task}/runs/{}/stop", recipient.run_id),
			Some(json!({})),
		)
		.await;
		let left = api
			.request(outside, Some(sender), &path, Some(urgent("Again")))
			.await
			.err()
			.unwrap();
		assert!(left.to_string().contains("has left"), "{left}");
		assert_eq!(
			left.http_response().status,
			StatusCode::UNPROCESSABLE_ENTITY
		);
	})
	.await;
}

#[tokio::test]
async fn monitoring_counts_each_recipient_once_and_only_times_presentations() {
	use aidash_domain::{
		PeerWait, PeerWaitCondition,
		run_activity::{NewActivity, RunActivityKind},
	};
	let (_fixture, store, ws, person) = workspace().await;
	let api = Api {
		store: &store,
		ws,
		person,
	};
	test_root(async |outside| {
		let peers = api.start(outside).await;
		let (blocked, waiter, other) = (peers[0], peers[1], peers[2]);
		let task = blocked.task_id;
		let empty = api.json(outside, None, "monitoring", None).await;
		assert_eq!(empty["environments"], json!([]));
		store
			.transact_task(outside, ws, task, |state, now| {
				state.checkpoint_failed(
					blocked,
					aidash_domain::SaveFailureKind::Storage,
					aidash_domain::CheckpointPurpose::Release,
					true,
					now,
				)
			})
			.await
			.unwrap();
		let failed = api.json(outside, None, "monitoring", None).await;
		assert_eq!(
			failed["environments"][0]["run"]["run_id"],
			json!(blocked.run_id)
		);
		assert_eq!(failed["environments"][0]["save"]["state"], "unsaved");
		assert_eq!(failed["environments"][0]["save"]["reason"], "storage");
		assert!(failed["environments"][0]["save"]["since"].is_string());
		assert!(failed["environments"][0]["checkpoint"].is_null());
		assert!(failed["alerts"].as_array().unwrap().iter().any(|alert| {
			alert["kind"] == "scratch_unsaved"
				&& alert["run_id"] == json!(blocked.run_id)
				&& alert["subject"] == "storage"
		}));
		assert_eq!(
			empty["notice_delivery"],
			json!({
				"p50_ms":null,"p95_ms":null,"interruptions":0,"downgraded":0,
				"deferred":0,"peer_waiting_runs":0
			})
		);
		store
			.transact_task(outside, ws, task, |s, now| {
				s.peer_wait(
					waiter,
					PeerWait {
						any_of: vec![PeerWaitCondition::Elapsed { seconds: 200 }],
						timeout_seconds: Some(300),
					},
					now,
				)?;
				let since = now - Duration::minutes(7);
				s.task_mut(task)?
					.runs
					.get_mut(&blocked.run_id)
					.unwrap()
					.last_progress_at = since;
				s.post_person(
					person,
					task,
					NewMessage {
						id: Uuid::new_v4().into(),
						recipient_run_ids: vec![blocked.run_id],
						priority: NoticePriority::High,
						reason: None,
						task_seq: 0,
						reply_to: None,
						board_kind: None,
						body: "Still waiting".into(),
						artifact_refs: vec![],
					},
					since,
				)?;
				s.task_mut(task)?.keep(
					other.run_id,
					"acp",
					&json!({"open":{"deferred_urgent_count":3}}),
				)?;
				let id = Uuid::new_v4();
				for (run, notice, age, state, interrupted, latency) in [
					(blocked, id, 5, "pending", true, 1),
					(blocked, id, 4, "presented", true, 40),
					(other, id, 3, "downgraded", false, 80),
					(other, Uuid::new_v4(), 2, "presented", false, 150),
					(other, Uuid::new_v4(), 1, "pending", true, 300),
					(other, Uuid::new_v4(), 60, "downgraded", true, 900),
				] {
					let at = now - Duration::minutes(age);
					let shown = (state != "pending").then_some(at);
					let payload = json!({
						"notice_id":notice, "delivery_state":state,"latency_ms":latency,
						"presented_at":shown, "interrupted":interrupted
					});
					s.record_activity(
						task,
						run.run_id,
						NewActivity {
							kind: RunActivityKind::NoticeDelivered,
							label: "mention".into(),
							status: None,
							started_at: at,
							finished_at: Some(at),
							usage: Default::default(),
							payload: payload.as_object().unwrap().clone(),
						},
					)?;
				}
				Ok(())
			})
			.await
			.unwrap();
		let data = api
			.json(outside, None, "monitoring?window_minutes=15", None)
			.await;
		crate::api_schema::conformance::conforms("WorkspaceMonitoring", &data);
		assert_eq!(
			data["notice_delivery"],
			json!({
				"p50_ms":80,"p95_ms":150,"interruptions":2,"downgraded":1,
				"deferred":3,"peer_waiting_runs":1
			})
		);
		assert!(data["alerts"].as_array().unwrap().iter().any(|a| a["kind"]
			== "notice_delivery_blocked"
			&& a["run_id"] == json!(blocked.run_id)));
	})
	.await;
}

#[tokio::test]
async fn monitoring_surfaces_run_environments_and_package_history_persists_in_db() {
	use aidash_application::ports::WorkspaceRepository as _;
	use aidash_domain::{
		CheckpointPurpose, CheckpointRecord, OsPackageChange, OsPackageManager, PackageChangeKind,
		RuntimeKind, StoredArchive,
	};
	let (_fixture, store, ws, person) = workspace().await;
	let api = Api {
		store: &store,
		ws,
		person,
	};
	test_root(async |outside| {
		let peers = api.start(outside).await;
		let auth = peers[0];
		let (pod, _) = store
			.attach_pod(
				outside,
				auth,
				"ghcr.io/aidash/base@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
				RuntimeKind::Gvisor,
			)
			.await
			.unwrap();
		store
			.pod_attached(
				outside,
				auth,
				pod.pod_generation,
				Some("uid-1".into()),
				Some("node-a".into()),
				false,
			)
			.await
			.unwrap();
		store
			.transact_task(outside, ws, auth.task_id, move |state, now| {
				state.pin_image(
					auth,
					"ghcr.io/aidash/base@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
					now,
				)?;
				state.record_disk_usage(auth, 65536, 16384, 1 << 30, now)?;
				state.commit_checkpoint_with_quota(
					auth,
					CheckpointRecord {
						id: Uuid::new_v4(),
						purpose: CheckpointPurpose::Periodic,
						through_step: 2,
						generation: auth.generation,
						sha256: "b".repeat(64),
						bytes: 12000,
						archive: StoredArchive {
							sha256: "c".repeat(64),
							size: 4096,
							generation: 3,
						},
						saved_at: now,
						excluded: vec!["node_modules/".into()],
						excluded_more: 0,
						image_digest: None,
					},
					1 << 30,
					now,
				)?;
				state.record_packages(
					auth,
					vec![
						OsPackageChange {
							change: PackageChangeKind::Installed,
							manager: OsPackageManager::Dpkg,
							name: "ripgrep".into(),
							previous: None,
							version: Some("14.1.0".into()),
							source: Some("deb.debian.org/debian bookworm/main".into()),
							at: now,
						},
						OsPackageChange {
							change: PackageChangeKind::Upgraded,
							manager: OsPackageManager::Apk,
							name: "ca-certificates".into(),
							previous: Some("20240226".into()),
							version: Some("20250101".into()),
							source: Some("https://dl-cdn.alpinelinux.org/alpine/v3.20/main".into()),
							at: now,
						},
					],
					now,
				)?;
				Ok(())
			})
			.await
			.unwrap();

		let data = api.json(outside, None, "monitoring", None).await;
		crate::api_schema::conformance::conforms("WorkspaceMonitoring", &data);
		let env = data["environments"]
			.as_array()
			.unwrap()
			.iter()
			.find(|e| e["run"]["run_id"] == json!(auth.run_id))
			.expect("Run environment must appear in monitoring");
		assert_eq!(env["base_image"]["name"], "ghcr.io/aidash/base");
		assert_eq!(env["pod"]["state"], "running");
		assert_eq!(env["pod"]["node"], "node-a");
		assert_eq!(env["temporary_disk"]["used_bytes"], 65536);
		assert_eq!(env["temporary_disk"]["root_bytes"], 16384);
		assert_eq!(env["storage"]["used_bytes"], 4096);
		assert_eq!(env["checkpoint"]["purpose"], "periodic");
		assert_eq!(env["os_packages"]["installed"], 1);
		assert_eq!(env["os_packages"]["upgraded"], 1);

		let (history, omitted) = store.package_history(outside, auth, 1000).await.unwrap();
		assert_eq!(omitted, 0);
		assert_eq!(history.len(), 2);
		assert_eq!(history[0].name, "ripgrep");
		assert_eq!(history[1].name, "ca-certificates");

		// L2: Bounded DB query returns latest `limit` rows in chronological order + omitted count.
		let (bounded, omitted) = store.package_history(outside, auth, 1).await.unwrap();
		assert_eq!(omitted, 1);
		assert_eq!(bounded.len(), 1);
		assert_eq!(bounded[0].name, "ca-certificates");

		// M5: WorkspaceRepository::execution_pod shares the live execution_pods row with recovery_details.
		let live_pod = store.execution_pod(outside, auth).await.unwrap().unwrap();
		assert_eq!(live_pod.node.as_deref(), Some("node-a"));

		// M6: ACP WorkCheckpoints on another peer reports latest + fallback storage and Previous status.
		let acp_auth = peers[1];
		let op1: aidash_domain::ids::OperationId = Uuid::new_v4().into();
		store
			.transact_task(outside, ws, acp_auth.task_id, move |state, now| {
				state.task_mut(acp_auth.task_id)?.keep(
					acp_auth.run_id,
					"acp_work_checkpoints",
					&json!({
						"latest": { "operation": op1, "size": 3000, "saved_at": now, "digest": "1".repeat(64) },
						"fallback": { "operation": Uuid::new_v4(), "size": 2000, "saved_at": now, "digest": "2".repeat(64) },
						"failed_at": null,
						"recovery_gap": true
					}),
				)
			})
			.await
			.unwrap();
		let data2 = api.json(outside, None, "monitoring", None).await;
		crate::api_schema::conformance::conforms("WorkspaceMonitoring", &data2);
		let acp_env = data2["environments"]
			.as_array()
			.unwrap()
			.iter()
			.find(|e| e["run"]["run_id"] == json!(acp_auth.run_id))
			.expect("ACP Run environment must appear in monitoring");
		assert_eq!(acp_env["storage"]["used_bytes"], 5000);
		assert_eq!(acp_env["checkpoint"]["archive_bytes"], 3000);
		assert_eq!(acp_env["recovery"]["status"], "previous");
		assert_eq!(acp_env["recovery"]["gap"], true);
	})
	.await;
}
