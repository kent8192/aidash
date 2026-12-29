use super::*;
use crate::{database::test_root, testing::workspace};
use aidash_application::external_operations::{Action, DispatchDecision};
use aidash_domain::{
	ConnectionScope,
	consent::CallEffect,
	external_operations::{OperationState, Payload},
	ids::{ConnectionId, OperationId},
	task::specialist::NewSpecialist,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Duration;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};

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
		self.store
			.transact(outside, self.ws, |s, now| {
				s.register_agent(
					self.person,
					NewSpecialist {
						agent: AgentRef {
							agent_id: "peer".into(),
							agent_version: "1.0.0".into(),
						},
						name: "Peer".into(),
						instructions: "Write a report.".into(),
						uses: Default::default(),
					},
					now,
				)
			})
			.await
			.unwrap();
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
	store
		.transact(outside, ws, |s, now| {
			s.add_connection(
				person,
				ConnectionScope {
					connection_id: connection,
					workspace_id: ws,
					destinations: ["mail.example".into()].into(),
					operations: ["send".into()].into(),
					revoked_at: None,
				},
			)?;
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
			s.leave(run, aidash_domain::task::Leave::ForHuman, now)?;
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
