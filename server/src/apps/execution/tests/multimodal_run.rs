#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
use common::native_application as fixture;
use common::upstream_fixtures;
use reinhardt::ServerRouter as Router;
use reinhardt::query::ExprTrait as _;
use reinhardt::test::fixtures::server::TestServerGuard;
use upstream_fixtures::{reply, upstream};

use aidash_server::{federation::Federation, harness::Harness};

use base64::Engine;
use common::{bootstrap_subject, chat_media_parts, cleanup, request};
use serde_json::{Value, json};
use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
};
use tokio::sync::mpsc;

use uuid::Uuid;

// Assign the Root Task in a Node conversation to the selected Agent.
async fn media_run(
	f: &Federation,
	app: &common::TestApplication,
	token: &str,
	title: &str,
	request: &str,
	version: &str,
	scratch_space_id: Option<Value>,
) -> aidash_server::domain::Run {
	let (status, opened) = common::post(
		app,
		token,
		"/api/threads",
		json!({"title":title,"request":request,"target_kind":"node","scratch_space_id":scratch_space_id,
			"target":{"id":aidash_domain::nodes::NodeName::derived("acme"),"version":"1"}}),
	)
	.await;
	assert_eq!(status, 200, "{opened}");
	let task: Uuid = serde_json::from_value(opened["task"]["id"].clone()).unwrap();
	let (status, delegated) = common::post(
		app,
		token,
		&format!("/api/tasks/{task}/delegate"),
		json!({"node_id":f.config.deployment,"agent":{"id":"research","version":version}}),
	)
	.await;
	assert_eq!(status, 200, "{delegated}");
	aidash_server::database::test_root(async |outside| f.store.runs(outside, &TEST_FIXTURE).await)
		.await
		.unwrap()
		.into_iter()
		.find(|run| run.task_id == task)
		.expect("the media task has a Run")
}

const PNG: &[u8] = include_bytes!("support/media/pixel.png");
const JPEG: &[u8] = include_bytes!("support/media/pixel.jpg");

fn wav_bytes(size: usize) -> Vec<u8> {
	let size = size.max(45);
	let mut bytes = vec![0_u8; size];
	bytes[..4].copy_from_slice(b"RIFF");
	bytes[4..8].copy_from_slice(&((size - 8) as u32).to_le_bytes());
	bytes[8..12].copy_from_slice(b"WAVE");
	bytes[12..16].copy_from_slice(b"fmt ");
	bytes[16..20].copy_from_slice(&16_u32.to_le_bytes());
	bytes[20..22].copy_from_slice(&1_u16.to_le_bytes());
	bytes[22..24].copy_from_slice(&1_u16.to_le_bytes());
	bytes[24..28].copy_from_slice(&48_000_u32.to_le_bytes());
	bytes[28..32].copy_from_slice(&48_000_u32.to_le_bytes());
	bytes[32..34].copy_from_slice(&1_u16.to_le_bytes());
	bytes[34..36].copy_from_slice(&8_u16.to_le_bytes());
	bytes[36..40].copy_from_slice(b"data");
	bytes[40..44].copy_from_slice(&((size - 44) as u32).to_le_bytes());
	bytes
}

async fn upload_response(
	app: &common::TestApplication,
	token: &str,
	thread: &str,
	name: &str,
	mime: &str,
	bytes: &[u8],
) -> (u16, Value) {
	common::tus_attach(app, token, thread, name, mime, bytes).await
}

async fn upload(
	app: &common::TestApplication,
	token: &str,
	thread: &str,
	name: &str,
	mime: &str,
	bytes: &[u8],
) -> Value {
	let (status, body) = upload_response(app, token, thread, name, mime, bytes).await;
	assert_eq!(status, 200, "{body}");
	body
}

#[tokio::test]
async fn fixture_pod_lifecycle_requires_matching_root_and_placement_fields() {
	let pods = Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<
		String,
		Value,
	>::new()));
	let space = Uuid::new_v4();
	let other_space = Uuid::new_v4();
	let task = Uuid::new_v4();
	let seed = |pods: &std::sync::Mutex<std::collections::BTreeMap<String, Value>>,
	            pod_id: &str,
	            generation: u64| {
		pods.lock().unwrap().insert(
			pod_id.to_owned(),
			json!({
				"pod_id": pod_id,
				"pod_generation": generation,
				"scratch_space_id": space,
			}),
		);
	};
	seed(&pods, "pod-stop", 7);
	seed(&pods, "pod-delete", 9);

	let state = Arc::clone(&pods);
	let handler = upstream_fixtures::any_handler(move |request: reinhardt::Request| {
		let state = Arc::clone(&state);
		async move {
			match request.json::<Value>() {
				Ok(input) => handle_pod_lifecycle(&state, &input),
				Err(error) => reinhardt::Response::new(http::StatusCode::BAD_REQUEST)
					.with_json(&json!({"error": error.to_string()}))
					.unwrap(),
			}
		}
	});
	let peer = upstream(Arc::new(Router::new().handler("/{*rest}", handler))).await;
	let client = reqwest::Client::new();
	let stop_url = format!("{}/v3/tasks/{task}/pods/stop", peer.url);
	let delete_url = format!("{}/v3/tasks/{task}/pods/delete", peer.url);

	// Missing root pod_generation must be rejected without retiring the Pod.
	let missing_gen = client
		.post(&stop_url)
		.json(&json!({
			"scratch_space_id": space,
			"placement": {
				"pod_id": "pod-stop",
				"scratch_space_id": space,
				"pod_generation": 7,
			}
		}))
		.send()
		.await
		.unwrap();
	assert_eq!(missing_gen.status(), http::StatusCode::BAD_REQUEST);
	assert!(pods.lock().unwrap().contains_key("pod-stop"));

	// Mismatched root vs placement pod_generation must be rejected without retiring the Pod.
	let mut mismatched_gen = aidash_application::ports::capabilities::runner::pod_lifecycle(
		space,
		std::num::NonZeroU64::new(8).unwrap(),
	);
	mismatched_gen["placement"] = json!({
		"pod_id": "pod-stop",
		"scratch_space_id": space,
		"pod_generation": 7,
	});
	let mismatched_gen = client
		.post(&stop_url)
		.json(&mismatched_gen)
		.send()
		.await
		.unwrap();
	assert_eq!(mismatched_gen.status(), http::StatusCode::BAD_REQUEST);
	assert!(pods.lock().unwrap().contains_key("pod-stop"));

	// Missing or mismatched root scratch_space_id must be rejected without retiring the Pod.
	let mut mismatched_space = aidash_application::ports::capabilities::runner::pod_lifecycle(
		other_space,
		std::num::NonZeroU64::new(9).unwrap(),
	);
	mismatched_space["placement"] = json!({
		"pod_id": "pod-delete",
		"scratch_space_id": space,
		"pod_generation": 9,
	});
	let mismatched_space = client
		.post(&delete_url)
		.json(&mismatched_space)
		.send()
		.await
		.unwrap();
	assert_eq!(mismatched_space.status(), http::StatusCode::BAD_REQUEST);
	assert!(pods.lock().unwrap().contains_key("pod-delete"));

	// Valid stop/delete requests built with pod_lifecycle() retire their respective Pods.
	let mut valid_stop = aidash_application::ports::capabilities::runner::pod_lifecycle(
		space,
		std::num::NonZeroU64::new(7).unwrap(),
	);
	valid_stop["placement"] = json!({
		"pod_id": "pod-stop",
		"scratch_space_id": space,
		"pod_generation": 7,
	});
	let stopped = client
		.post(&stop_url)
		.json(&valid_stop)
		.send()
		.await
		.unwrap();
	assert_eq!(stopped.status(), http::StatusCode::OK);
	assert_eq!(
		stopped.json::<Value>().await.unwrap(),
		json!({"gone": true})
	);
	assert!(!pods.lock().unwrap().contains_key("pod-stop"));

	let mut valid_delete = aidash_application::ports::capabilities::runner::pod_lifecycle(
		space,
		std::num::NonZeroU64::new(9).unwrap(),
	);
	valid_delete["placement"] = json!({
		"pod_id": "pod-delete",
		"scratch_space_id": space,
		"pod_generation": 9,
	});
	let deleted = client
		.post(&delete_url)
		.json(&valid_delete)
		.send()
		.await
		.unwrap();
	assert_eq!(deleted.status(), http::StatusCode::OK);
	assert_eq!(
		deleted.json::<Value>().await.unwrap(),
		json!({"gone": true})
	);
	assert!(!pods.lock().unwrap().contains_key("pod-delete"));

	drop(peer);
}

struct AudioBatchCase<'a> {
	agent_version: &'a str,
	first_audio: &'a [u8],
	with_text: bool,
	leading_text: Option<&'a str>,
}

async fn verify_audio_batches(
	app: &common::TestApplication,
	f: &Federation,
	worker: &Harness,
	received: &mut mpsc::UnboundedReceiver<Value>,
	member: &str,
	case: AudioBatchCase<'_>,
) {
	let audio_run = media_run(
		f,
		app,
		member,
		"Audio batching",
		"Inspect both clips",
		case.agent_version,
		None,
	)
	.await;
	let audio_thread = audio_run.thread_id.to_string();
	// Both clips are admitted. The provider rejects requests containing
	// both clips, forcing whole-message intake and then replay eviction.
	let message_limit = test_root(async |outside| f.run_message_limit(outside, &audio_run).await)
		.await
		.unwrap();
	let message_text = |index| {
		if case.with_text {
			format!("Clip {index}: {}", "a".repeat(message_limit / 3))
		} else {
			String::new()
		}
	};
	let leading_text = case
		.leading_text
		.map(|text| text.chars().take(message_limit / 2).collect::<String>());
	let first_audio = wav_bytes(case.first_audio.len());
	if let Some(content) = &leading_text {
		let (status, sent) = common::post(
			app,
			member,
			&format!("/api/executions/{}/message", audio_run.id),
			json!({"content":content,"idempotency_key":Uuid::new_v4()}),
		)
		.await;
		assert_eq!(status, 200, "{sent}");
	}
	let mut second_audio = first_audio.clone();
	*second_audio.last_mut().unwrap() = 1;
	let first = upload(
		app,
		member,
		&audio_thread,
		"first.wav",
		"audio/wav",
		&first_audio,
	)
	.await;
	let second = upload(
		app,
		member,
		&audio_thread,
		"second.wav",
		"audio/wav",
		&second_audio,
	)
	.await;
	for (index, attachment) in [first, second].into_iter().enumerate() {
		let (status, sent) = common::post(app, member, &format!("/api/executions/{}/message", audio_run.id), json!({"content":message_text(index), "idempotency_key":Uuid::new_v4(), "attachment_ids":[attachment["id"]]}))
		.await;
		assert_eq!(status, 200, "{sent}");
	}
	let mut audio_batches = Vec::new();
	let mut saw_prefix_batch = false;
	let mut saw_rejection = false;
	let mut prefix_tools = None;
	for _ in 0..12 {
		assert!(
			worker.worker_once().await.unwrap(),
			"audio Run after {} batches: {:?}",
			audio_batches.len(),
			aidash_server::database::test_root(async |outside| f
				.store
				.run(outside, &TEST_FIXTURE, audio_run.id)
				.await)
			.await
			.unwrap()
			.causes
		);
		while let Ok(body) = received.try_recv() {
			let parts = chat_media_parts(&body);
			let audio: Vec<String> = parts
				.iter()
				.filter_map(|part| part["input_audio"]["data"].as_str().map(str::to_owned))
				.collect();
			if audio.len() == 2 {
				assert_eq!(
					audio[0],
					base64::engine::general_purpose::STANDARD.encode(&first_audio)
				);
				assert_eq!(
					audio[1],
					base64::engine::general_purpose::STANDARD.encode(&second_audio)
				);
				saw_rejection = true;
				continue;
			}
			if audio.is_empty() {
				if let Some(prefix) = &leading_text
					&& body["messages"].to_string().contains(prefix.as_str())
				{
					if audio_run.context.cache_features().rendering {
						// Preserve declarations but prohibit calls during media intake.
						assert_eq!(body["tool_choice"], "none");
						assert!(!body["tools"].as_array().unwrap().is_empty());
						prefix_tools = Some(body["tools"].clone());
					} else {
						assert!(body.get("tools").is_none());
					}
					saw_prefix_batch = true;
				}
			} else {
				assert_eq!(audio.len(), 1, "audio messages must fit individually");
				if let Some(tools) = &prefix_tools {
					assert_eq!(&body["tools"], tools);
				}
				if case.with_text {
					let context = common::captured_context(&body);
					let messages = context["snapshot"]["run_messages"].as_array().unwrap();
					let expected_text = message_text(audio_batches.len());
					assert!(messages.iter().any(|message| {
						message["content"]
							.as_str()
							.is_some_and(|text| text.contains(&expected_text))
					}));
				}
				audio_batches.push(audio[0].clone());
			}
		}
		if audio_batches.len() == 2 {
			break;
		}
	}
	assert!(
		saw_rejection,
		"the provider must see the complete batch first"
	);
	assert_eq!(
		audio_batches,
		vec![
			base64::engine::general_purpose::STANDARD.encode(&first_audio),
			base64::engine::general_purpose::STANDARD.encode(&second_audio),
		]
	);
	if leading_text.is_some() {
		assert!(
			saw_prefix_batch,
			"the leading text must be deferred separately"
		);
	}
	for _ in 0..4 {
		if aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, audio_run.id).await
		})
		.await
		.unwrap()
		.phase()
		.as_str() == "COMPLETED"
		{
			break;
		}
		assert!(worker.worker_once().await.unwrap());
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, audio_run.id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"COMPLETED"
	);
}

async fn input_ids(f: &Federation, run: Uuid) -> Vec<(i64, Option<Uuid>, String)> {
	test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run).await)
		.await
		.unwrap()
		.into_iter()
		.map(|input| (input.seq, input.message_id, input.idempotency_key))
		.collect()
}

async fn verify_attachment_labels_do_not_gate_inference(
	app: &common::TestApplication,
	f: &Federation,
	member: &str,
) {
	let run = media_run(
		f,
		app,
		member,
		"Media label budget",
		"Inspect audio",
		"1.0.1",
		None,
	)
	.await;
	let thread = run.thread_id.to_string();
	let initial = input_ids(f, run.id).await;
	let short_name = "s.wav";
	let long_name = format!("{}.wav", "x".repeat(251));
	let audio = wav_bytes(1_000_000);
	let long = upload(app, member, &thread, &long_name, "audio/wav", &audio).await;
	let short = upload(app, member, &thread, short_name, "audio/wav", &audio).await;
	let path = format!("/api/executions/{}/message", run.id);
	let (status, accepted) = common::post(
		app,
		member,
		&path,
		json!({"content":"", "idempotency_key":Uuid::new_v4(), "attachment_ids":[long["id"]]}),
	)
	.await;
	assert_eq!(status, 200, "{accepted}");
	let (status, sent) = common::post(
		app,
		member,
		&path,
		json!({"content":"", "idempotency_key":Uuid::new_v4(), "attachment_ids":[short["id"]]}),
	)
	.await;
	assert_eq!(status, 200, "{sent}");
	let accepted = input_ids(f, run.id).await;
	assert!(accepted.starts_with(&initial));
	assert_eq!(accepted.len(), initial.len() + 2);
	let (seq, message, _) = accepted.last().unwrap();
	assert!(*seq > initial.last().map_or(0, |input| input.0));
	assert!(message.is_some());
}

async fn verify_expired_route_retry(
	app: &common::TestApplication,
	f: &Federation,
	worker: &Harness,
	member: &str,
) {
	let mut model = crate::common::registry_entry(
		&f.registry,
		&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
		"model",
		"1.0.1",
	)
	.await;
	model.version = "1.0.2".into();
	// The first message must arrive while the route is current; a loaded runner
	// has taken more than 3 s to set up the Agent and upload the image.
	let route_expires_at = chrono::Utc::now() + chrono::Duration::seconds(20);
	model.config["media_routes"][0]["expires_at"] = json!(route_expires_at);
	let (status, body) = common::post(app, member, "/api/registry", json!(model)).await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = common::post(app, member, "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"model","version":"1.0.2"},"expected_revision":0,"enabled":true}))
	.await;
	assert_eq!(status, 200, "{body}");
	let mut agent = crate::common::registry_entry(
		&f.registry,
		&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
		"research",
		"1.0.1",
	)
	.await;
	agent.version = "1.0.2".into();
	agent.binding_normalization = None;
	agent.config["model"]["version"] = json!("1.0.2");
	let (status, body) = common::post(app, member, "/api/registry", json!(agent)).await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = common::post(app, member, "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"research","version":"1.0.2"},"expected_revision":0,"enabled":true}))
	.await;
	assert_eq!(status, 200, "{body}");
	let run = media_run(
		f,
		app,
		member,
		"Retry after route expiry",
		"Inspect media",
		"1.0.2",
		None,
	)
	.await;
	let thread = run.thread_id.to_string();
	let image = upload(app, member, &thread, "retry.png", "image/png", PNG).await;
	let key = Uuid::new_v4();
	let input = json!({"content":"retry", "idempotency_key":key, "attachment_ids":[image["id"]]});
	let path = format!("/api/executions/{}/message", run.id);
	let initial = input_ids(f, run.id).await;
	let (status, body) = common::post(app, member, &path, input.clone()).await;
	assert_eq!(status, 200, "{body}");
	let accepted = input_ids(f, run.id).await;
	assert_eq!(accepted.len(), initial.len() + 1);
	assert!(accepted.starts_with(&initial));
	let expired = (route_expires_at - chrono::Utc::now() + chrono::Duration::seconds(1))
		.to_std()
		.unwrap_or_default();
	tokio::time::sleep(expired).await;
	let (status, body) = common::post(app, member, &path, input).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(input_ids(f, run.id).await, accepted);
	assert!(worker.worker_once().await.unwrap());
	assert!(worker.worker_once().await.unwrap());
	let paused = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(paused.control.as_str(), "PAUSED");
	assert_eq!(paused.phase().as_str(), "THINKING");
	assert_eq!(paused.context.media_inferred_seq, 0);
	assert_eq!(input_ids(f, run.id).await, accepted);
}

async fn verify_separate_format_routes(
	app: &common::TestApplication,
	f: &Federation,
	worker: &Harness,
	received: &mut mpsc::UnboundedReceiver<Value>,
	member: &str,
) {
	let mut model = crate::common::registry_entry(
		&f.registry,
		&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
		"model",
		"1.0.1",
	)
	.await;
	model.version = "1.0.3".into();
	model.config["media_routes"] = json!([
		{"tag":"fixture/png", "formats":["image/png"], "source":"mock provider contract",
		 "verified_at":chrono::Utc::now() - chrono::Duration::hours(1),
		 "expires_at":chrono::Utc::now() + chrono::Duration::hours(1)},
		{"tag":"fixture/jpeg", "formats":["image/jpeg"], "source":"mock provider contract",
		 "verified_at":chrono::Utc::now() - chrono::Duration::hours(1),
		 "expires_at":chrono::Utc::now() + chrono::Duration::hours(1)}
	]);
	let (status, body) = common::post(app, member, "/api/registry", json!(model)).await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = common::post(app, member, "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"model","version":"1.0.3"},"expected_revision":0,"enabled":true}))
	.await;
	assert_eq!(status, 200, "{body}");
	let mut agent = crate::common::registry_entry(
		&f.registry,
		&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
		"research",
		"1.0.1",
	)
	.await;
	agent.version = "1.0.3".into();
	agent.binding_normalization = None;
	agent.config["model"]["version"] = json!("1.0.3");
	let (status, body) = common::post(app, member, "/api/registry", json!(agent)).await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = common::post(app, member, "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"research","version":"1.0.3"},"expected_revision":0,"enabled":true}))
	.await;
	assert_eq!(status, 200, "{body}");
	let run = media_run(
		f,
		app,
		member,
		"Separate media routes",
		"Inspect both images",
		"1.0.3",
		None,
	)
	.await;
	let thread = run.thread_id.to_string();
	let thread = thread.as_str();
	let images = [
		("first.png", "image/png", PNG, "fixture/png"),
		("second.jpg", "image/jpeg", JPEG, "fixture/jpeg"),
	];
	for (name, mime, bytes, _) in images {
		let attachment = upload(app, member, thread, name, mime, bytes).await;
		let (status, sent) = common::post(
			app,
			member,
			&format!("/api/executions/{}/message", run.id),
			json!({"content":"", "idempotency_key":Uuid::new_v4(), "attachment_ids":[attachment["id"]]}),
		)
		.await;
		assert_eq!(status, 200, "{sent}");
	}
	let mut seen = Vec::new();
	for _ in 0..12 {
		assert!(worker.worker_once().await.unwrap());
		while let Ok(body) = received.try_recv() {
			let parts = chat_media_parts(&body);
			let urls: Vec<_> = parts
				.iter()
				.filter_map(|part| part["image_url"]["url"].as_str())
				.collect();
			if urls.is_empty() {
				continue;
			}
			assert_eq!(urls.len(), 1, "each request needs one common media route");
			// The fixture model is a Keyless endpoint, which receives no
			// OpenRouter `provider.only` (#1169); each format still travels
			// in a request of its own route.
			assert!(body.get("provider").is_none());
			for (index, (_, mime, bytes, _tag)) in images.iter().enumerate() {
				let expected = format!(
					"data:{mime};base64,{}",
					base64::engine::general_purpose::STANDARD.encode(bytes)
				);
				if urls[0] == expected && !seen.contains(&index) {
					seen.push(index);
				}
			}
		}
		if seen.len() == 2 {
			break;
		}
	}
	assert_eq!(seen, vec![0, 1], "both formats must reach their own route");
	for _ in 0..4 {
		if aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run.id).await
		})
		.await
		.unwrap()
		.phase()
		.as_str() == "COMPLETED"
		{
			break;
		}
		assert!(worker.worker_once().await.unwrap());
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"COMPLETED"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn human_media_only_run_input_reaches_the_first_model_request_in_order(
	#[future(awt)] fixture: common::ApplicationFixture,
	media_requests: MediaRequests,
	#[from(empty_media_observation)] _empty_media: Arc<AtomicBool>,
	#[from(media_router)]
	#[with(media_requests.clone(), _empty_media.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	server: TestServerGuard,
) {
	let mut received = media_requests.receiver.lock().unwrap().take().unwrap();

	let endpoint = server.url.clone();
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut policy, token) = bootstrap_subject(&f, &app, &endpoint).await;
	for version in ["1.0.1", "1.0.4"] {
		policy["subjects"][aidash_server::domain::qualified_agent(
			&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"),
			"research",
			version,
		)] = json!({"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")});
	}
	let (status, body) = common::post(
		&app,
		&common::administrator_token(&f.store.pool).await,
		"/api/authorization/acme",
		json!({"expected_revision":1,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let mut model = crate::common::registry_entry(
		&f.registry,
		&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
		"model",
		"1.0.0",
	)
	.await;
	model.version = "1.0.1".into();
	// The ten-image request needs about 90k with the full tool set, Native
	// history and Reply Room. Keep the paired audio clips over the window.
	model.config["context_window"] = json!(96_000);
	model.config["modalities"] = json!(["text", "image", "audio"]);
	model.config["media_routes"] = json!([{
		"tag":"fixture/verified", "formats":["image/png", "wav"],
		"source":"mock provider contract", "verified_at": chrono::Utc::now() - chrono::Duration::hours(1),
		"expires_at": chrono::Utc::now() + chrono::Duration::hours(1)
	}]);
	let (status, body) = common::post(&app, &token, "/api/registry", json!(model)).await;
	assert_eq!(status, 200, "{body}");
	// Later versions are approved explicitly below, so this approval opts out of
	// Version Carry-over (ADR 0128); otherwise registering them carries it.
	let (status, body) = common::post(&app, &token, "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"model","version":"1.0.1"},"expected_revision":0,"enabled":true,"carry_over":false}))
	.await;
	assert_eq!(status, 200, "{body}");
	let mut agent = crate::common::registry_entry(
		&f.registry,
		&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
		"research",
		"1.0.0",
	)
	.await;
	agent.version = "1.0.1".into();
	agent.binding_normalization = None;
	agent.config["model"]["version"] = json!("1.0.1");
	let (status, body) = common::post(&app, &token, "/api/registry", json!(agent)).await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = common::post(&app, &token, "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"research","version":"1.0.1"},"expected_revision":0,"enabled":true,"carry_over":false}))
	.await;
	assert_eq!(status, 200, "{body}");
	// Deferred exposure leaves unused capabilities out of the request head,
	// leaving room at dispatch for the preceding Native evidence.
	agent.version = "1.0.4".into();
	agent.config["exposure"] = json!({"version":"deferred@1"});
	let (status, body) = common::post(&app, &token, "/api/registry", json!(agent)).await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = common::post(&app, &token, "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"research","version":"1.0.4"},"expected_revision":0,"enabled":true,"carry_over":false}))
	.await;
	assert_eq!(status, 200, "{body}");
	let run = media_run(
		&f,
		&app,
		&token,
		"Media input",
		"Inspect media",
		"1.0.1",
		None,
	)
	.await;
	let thread = run.thread_id.to_string();
	let (status, details) = request(
		&app,
		&token,
		"GET",
		&format!("/api/executions/{}", run.id),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{details}");
	assert!(
		details["media_input_routes"][0]
			.as_array()
			.unwrap()
			.contains(&json!("image/png"))
	);
	assert!(
		details["media_input_routes"][0]
			.as_array()
			.unwrap()
			.contains(&json!("audio/wav"))
	);
	assert!(
		details["media_input_routes"][0]
			.as_array()
			.unwrap()
			.contains(&json!("audio/mpeg"))
	);
	let (status, rejected) =
		upload_response(&app, &token, &thread, "bad.png", "image/png", b"not a png").await;
	assert_eq!(status, 400, "{rejected}");
	assert_eq!(rejected["error"], "MEDIA_UNDECODABLE");
	let path = format!("/api/executions/{}/message", run.id);
	assert!(
		test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap()
			.is_empty()
	);
	// Long audio and large attachments are not refused beforehand (#1168
	// decision 12); the media unit tests cover that, and a provider that
	// refuses the size says so itself. The large audio is used by later batches.
	let large_audio = wav_bytes(512 * 1024);
	let audio = upload(
		&app,
		&token,
		&thread,
		"sample.wav",
		"audio/wav",
		&wav_bytes(100),
	)
	.await;
	let image = upload(&app, &token, &thread, "sample.png", "image/png", PNG).await;
	assert_eq!(
		common::post(
			&app,
			&token,
			&format!("/api/executions/{}/message", Uuid::new_v4()),
			json!({"content":"","idempotency_key":Uuid::new_v4(),"attachment_ids":[image["id"]]})
		)
		.await
		.0,
		403
	);
	let key = Uuid::new_v4();
	let input =
		json!({"content":"", "idempotency_key":key, "attachment_ids":[audio["id"],image["id"]]});
	let (status, body) = common::post(&app, &token, &path, input.clone()).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(
		common::post(&app, &token, &path, input.clone()).await.0,
		200
	);
	assert_eq!(
		common::post(
			&app,
			&token,
			&path,
			json!({"content":"","idempotency_key":key,"attachment_ids":[]})
		)
		.await
		.0,
		409
	);
	let mut reversed = input;
	reversed["attachment_ids"] = json!([image["id"], audio["id"]]);
	assert_eq!(common::post(&app, &token, &path, reversed).await.0, 409);
	let (status, details) = request(
		&app,
		&token,
		"GET",
		&format!("/api/executions/{}", run.id),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{details}");
	assert!(
		details["stints"]
			.as_array()
			.unwrap()
			.iter()
			.all(|stint| stint["model_calls"].as_array().unwrap().is_empty()),
		"local attachment checks must not be recorded as provider calls: {details}"
	);

	let worker = Harness {
		federation: f.clone(),
	};
	let mut saw_subject_media = false;
	for _ in 0..6 {
		assert!(worker.worker_once().await.unwrap());
		if let Ok(body) = received.try_recv() {
			let parts = chat_media_parts(&body);
			let types: Vec<_> = parts
				.iter()
				.map(|part| part["type"].as_str().unwrap())
				.collect();
			assert!(
				types.ends_with(&["text", "input_audio", "text", "image_url"]),
				"{types:?}"
			);
			// A Keyless endpoint gets no OpenRouter routing (#1169).
			assert!(body.get("provider").is_none());
			saw_subject_media = true;
			break;
		}
	}
	assert!(
		saw_subject_media,
		"model request did not include the accepted run media"
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"TOOL_CALL"
	);
	let (status, correction) = common::post(
		&app,
		&token,
		&path,
		json!({"content":"Please reconsider the media", "idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 200, "{correction}");
	assert!(worker.worker_once().await.unwrap());
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"THINKING"
	);
	assert!(worker.worker_once().await.unwrap());
	let retried = received.try_recv().expect("stale media was not reinferred");
	let retried_types: Vec<_> = chat_media_parts(&retried)
		.iter()
		.map(|part| part["type"].as_str().unwrap())
		.collect();
	assert!(
		retried_types.ends_with(&["text", "input_audio", "text", "image_url"]),
		"{retried_types:?}"
	);
	for _ in 0..4 {
		if aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run.id).await
		})
		.await
		.unwrap()
		.phase()
		.as_str() == "COMPLETED"
		{
			break;
		}
		assert!(worker.worker_once().await.unwrap());
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"COMPLETED"
	);
	let member = token.clone();
	let member_run = media_run(
		&f,
		&app,
		&member,
		"Subject media",
		"Inspect image",
		"1.0.1",
		None,
	)
	.await;
	let member_thread = member_run.thread_id.to_string();
	let member_thread = member_thread.as_str();
	let mut image_ids = Vec::new();
	let mut expected_urls = Vec::new();
	for index in 0..10_u8 {
		let mut bytes = PNG.to_vec();
		bytes.push(b'0' + index);
		let uploaded = upload(
			&app,
			&member,
			member_thread,
			&format!("member-{index}.png"),
			"image/png",
			&bytes,
		)
		.await;
		image_ids.push(uploaded["id"].as_str().unwrap().to_owned());
		expected_urls.push(format!(
			"data:image/png;base64,{}",
			base64::engine::general_purpose::STANDARD.encode(&bytes)
		));
	}
	let original_inputs = test_root(async |outside| {
		f.store
			.run_inputs(outside, &TEST_FIXTURE, member_run.id)
			.await
	})
	.await
	.unwrap()
	.len();
	let (status, rejected) = common::post(
		&app,
		&member,
		&format!("/api/executions/{}/message", member_run.id),
		// A repeated id is refused before anything is recorded; the number of
		// attachments is not (#1168 decision 12).
		json!({"content":"", "idempotency_key":Uuid::new_v4(), "attachment_ids":[&image_ids[0], &image_ids[0]]}),
	)
	.await;
	assert_eq!(status, 400, "{rejected}");
	assert_eq!(
		test_root(async |outside| f
			.store
			.run_inputs(outside, &TEST_FIXTURE, member_run.id)
			.await)
		.await
		.unwrap()
		.len(),
		original_inputs
	);
	for ids in image_ids.chunks(5) {
		let (status, sent) = common::post(
			&app,
			&member,
			&format!("/api/executions/{}/message", member_run.id),
			json!({"content":"","idempotency_key":Uuid::new_v4(),"attachment_ids":ids}),
		)
		.await;
		assert_eq!(status, 200, "{sent}");
	}
	let mut media_batches = Vec::new();
	for _ in 0..12 {
		let advanced = worker.worker_once().await.unwrap();
		while let Ok(body) = received.try_recv() {
			let parts = chat_media_parts(&body);
			let urls: Vec<String> = parts
				.iter()
				.filter_map(|part| part["image_url"]["url"].as_str().map(str::to_owned))
				.collect();
			if !urls.is_empty() {
				// Whole messages of five; no count cap splits them (#1168).
				assert_eq!(urls.len() % 5, 0, "{urls:?}");
				// A Keyless endpoint gets no OpenRouter routing (#1169).
				assert!(body.get("provider").is_none());
				media_batches.push(urls);
			}
		}
		if media_batches.concat().len() >= expected_urls.len() || !advanced {
			break;
		}
	}
	let final_member_run = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, member_run.id).await
	})
	.await
	.unwrap();
	// With no count cap both messages fit one request: nothing is deferred
	// and no media-only observation is retried (#1168 decision 12).
	assert!(
		media_batches.len() == 1,
		"subject run sent {} media batches instead of one request with both accepted messages: {} {} {:?} {:?} lease={:?} until={:?} task={:?}",
		media_batches.len(),
		final_member_run.phase().as_str(),
		final_member_run.control,
		final_member_run.causes,
		final_member_run.state,
		final_member_run.lease_owner,
		sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>(
			"SELECT until FROM run_leases WHERE run_id = $1"
		)
		.bind(final_member_run.id)
		.fetch_optional(f.store.pool.fixture_driver())
		.await
		.unwrap(),
		aidash_server::database::test_root(async |outside| f
			.store
			.task(outside, &TEST_FIXTURE, final_member_run.task_id)
			.await)
		.await
		.unwrap()
		.status
	);
	assert_eq!(media_batches[0], expected_urls);
	// The Run finishes the step that answered the media.
	for _ in 0..4 {
		if aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, member_run.id).await
		})
		.await
		.unwrap()
		.phase()
		.as_str() == "COMPLETED"
		{
			break;
		}
		assert!(worker.worker_once().await.unwrap());
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, member_run.id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"COMPLETED"
	);
	Box::pin(verify_audio_batches(
		&app,
		&f,
		&worker,
		&mut received,
		&member,
		AudioBatchCase {
			agent_version: "1.0.1",
			first_audio: &large_audio,
			with_text: false,
			leading_text: None,
		},
	))
	.await;
	Box::pin(verify_audio_batches(
		&app,
		&f,
		&worker,
		&mut received,
		&member,
		AudioBatchCase {
			agent_version: "1.0.1",
			first_audio: &large_audio[..380 * 1024],
			with_text: true,
			leading_text: None,
		},
	))
	.await;
	let near_window_audio = wav_bytes(700 * 1024);
	let leading_text = "retain this instruction ".repeat(450);
	Box::pin(verify_audio_batches(
		&app,
		&f,
		&worker,
		&mut received,
		&member,
		AudioBatchCase {
			agent_version: "1.0.4",
			first_audio: &near_window_audio,
			with_text: false,
			leading_text: Some(&leading_text),
		},
	))
	.await;
	Box::pin(verify_separate_format_routes(
		&app,
		&f,
		&worker,
		&mut received,
		&member,
	))
	.await;
	Box::pin(verify_expired_route_retry(&app, &f, &worker, &member)).await;
	Box::pin(verify_attachment_labels_do_not_gate_inference(
		&app, &f, &member,
	))
	.await;
	// A route which only accepts WAV gets one immutable cached rendition of an MP3.
	let run = media_run(
		&f,
		&app,
		&member,
		"Audio rendition",
		"Inspect audio",
		"1.0.1",
		None,
	)
	.await;
	let thread = run.thread_id.to_string();
	let thread = thread.as_str();
	let source = include_bytes!("support/media/short.mp3");
	let attachment = upload(&app, &member, thread, "sample.mp3", "audio/mpeg", source).await;
	let attachment_id: Uuid = attachment["id"].as_str().unwrap().parse().unwrap();
	let key = Uuid::new_v4();
	let path = format!("/api/executions/{}/message", run.id);
	let input = json!({"content":"", "idempotency_key":key, "attachment_ids":[attachment_id]});
	let (status, body) = common::post(&app, &member, &path, input.clone()).await;
	assert_eq!(status, 200, "{body}");
	let cached: (Uuid, Uuid, String, i64) = sqlx::query_as("SELECT object_id, wav_object_id, wav_sha256, wav_size_bytes FROM channel_attachments WHERE id = $1")
		.bind(attachment_id).fetch_one(f.store.pool.fixture_driver()).await.unwrap();
	assert_ne!(cached.0, cached.1);
	assert!(cached.3 > 44);
	// Attachment objects are content-addressed blobs in the local store.
	let blob = async |object: Uuid| {
		let (tenant, digest, generation): (String, String, i64) =
			sqlx::query_as("SELECT o.tenant, o.digest, b.storage_generation FROM core_objects o JOIN core_blobs b USING (tenant, digest) WHERE o.id = $1")
				.bind(object)
				.fetch_one(f.store.pool.fixture_driver())
				.await
				.unwrap();
		f.store
			.capabilities
			.0
			.storage
			.join("tenants")
			.join(aidash_server::capabilities::objects::digest(
				tenant.as_bytes(),
			))
			.join("sha256-g")
			.join(&digest[..2])
			.join(&digest[2..4])
			.join(&digest)
			.join(format!("g{generation}"))
	};
	assert_eq!(tokio::fs::read(blob(cached.0).await).await.unwrap(), source);
	let wav = tokio::fs::read(blob(cached.1).await).await.unwrap();
	assert_eq!(&wav[..4], b"RIFF");
	assert_eq!(&wav[8..12], b"WAVE");
	assert_eq!(wav.len() as i64, cached.3);
	assert_eq!(common::post(&app, &member, &path, input).await.0, 200);
	while received.try_recv().is_ok() {}
	let mut saw_rendition = false;
	for _ in 0..8 {
		assert!(worker.worker_once().await.unwrap());
		if let Ok(body) = received.try_recv() {
			let parts = chat_media_parts(&body);
			assert!(
				parts
					.iter()
					.any(|part| part["input_audio"]["format"] == "wav"),
				"{parts:?}"
			);
			saw_rendition = true;
			break;
		}
	}
	assert!(saw_rendition, "model did not receive the WAV rendition");
	let again: (Uuid, Uuid, String, i64) = sqlx::query_as("SELECT object_id, wav_object_id, wav_sha256, wav_size_bytes FROM channel_attachments WHERE id = $1")
		.bind(attachment_id).fetch_one(f.store.pool.fixture_driver()).await.unwrap();
	assert_eq!(again, cached);
	// Removing the attachment releases both immutable objects through reclamation.
	sqlx::query("DELETE FROM channel_attachments WHERE id = $1")
		.bind(attachment_id)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	let (stop, rx) = tokio::sync::watch::channel(false);
	let reclaim = tokio::spawn(aidash_server::capabilities::reclamation::run(
		f.store.clone(),
		rx,
	));
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
	loop {
		let (count,): (i64,) =
			sqlx::query_as("SELECT count(*) FROM core_objects WHERE id = $1 OR id = $2")
				.bind(cached.0)
				.bind(cached.1)
				.fetch_one(f.store.pool.fixture_driver())
				.await
				.unwrap();
		if count == 0 {
			break;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"attachment objects were not reclaimed"
		);
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	}
	stop.send(true).unwrap();
	reclaim.await.unwrap().unwrap();
	drop(server);
	cleanup(f, &url, &schema).await;
}

#[derive(Clone)]
struct MediaRequests {
	sender: mpsc::UnboundedSender<Value>,
	receiver: Arc<std::sync::Mutex<Option<mpsc::UnboundedReceiver<Value>>>>,
}
#[rstest::fixture]
fn media_requests() -> MediaRequests {
	let (sender, receiver) = mpsc::unbounded_channel();
	MediaRequests {
		sender,
		receiver: Arc::new(std::sync::Mutex::new(Some(receiver))),
	}
}
#[rstest::fixture]
fn empty_media_observation() -> Arc<AtomicBool> {
	Arc::new(AtomicBool::new(true))
}
#[rstest::fixture]
fn media_router(
	media_requests: MediaRequests,
	empty_media_observation: Arc<AtomicBool>,
) -> Arc<Router> {
	let sent = media_requests.sender;
	Arc::new(reinhardt::test::stub::StubRouter::new()
.route("/v1/models/fixture/endpoints", http::Method::GET, reply(|_request: reinhardt::Request| async { reinhardt::Response::ok().with_json(&json!({"data":{"architecture":{"input_modalities":["text","image","audio"]},"endpoints":[{"tag":"fixture/verified","context_length":128000},{"tag":"fixture/png","context_length":128000},{"tag":"fixture/jpeg","context_length":128000}]}})).unwrap() }))
.route("/v1/endpoints/zdr", http::Method::GET, reply(|_request: reinhardt::Request| async { reinhardt::Response::ok().with_json(&json!({"data":[{"model_id":"fixture","tag":"fixture/verified"},{"model_id":"fixture","tag":"fixture/png"},{"model_id":"fixture","tag":"fixture/jpeg"}]})).unwrap() }))
.route("/v1/chat/completions", http::Method::POST, reply(move |request: reinhardt::Request| {let body = request.json::<Value>().unwrap();
			let sent = sent.clone();
			let empty_media_observation = empty_media_observation.clone();
			async move {
				let image_count = chat_media_parts(&body)
					.iter()
					.filter(|part| part["type"] == "image_url")
					.count();
				let no_tools = body.get("tools").is_none();
				let audio_count = chat_media_parts(&body)
					.iter()
					.filter(|part| part["type"] == "input_audio")
					.count();
				sent.send(body).unwrap();
				if audio_count > 1 {
					return reinhardt::Response::new(http::StatusCode::PAYLOAD_TOO_LARGE)
						.with_json(&json!({})).unwrap();
				}
				if image_count == 5 && empty_media_observation.swap(false, Ordering::SeqCst) {
					assert!(no_tools, "media intake must not advertise task tools");
					return reinhardt::Response::ok().with_json(&json!({"choices":[{"finish_reason":"tool_calls","message":{"content":null,"tool_calls":[{"id":"ignored-media-call","function":{"name":"thread_read","arguments":"{}"}}]}}],"usage":{"prompt_tokens":10,"completion_tokens":2}})).unwrap();
				}
				reinhardt::Response::ok().with_json(&json!({"choices":[{"finish_reason":"stop","message":{"content":"Done"}}],"usage":{"prompt_tokens":10,"completion_tokens":2}})).unwrap()
			}
		})).into_server_router())
}

#[derive(Clone)]
struct SelectedThreadRequests {
	sender: mpsc::UnboundedSender<Value>,
	receiver: Arc<std::sync::Mutex<Option<mpsc::UnboundedReceiver<Value>>>>,
	attachment: Arc<std::sync::Mutex<Option<String>>>,
	revision: Arc<std::sync::Mutex<i64>>,
}
#[rstest::fixture]
fn selected_thread_requests() -> SelectedThreadRequests {
	let (sender, receiver) = mpsc::unbounded_channel();
	SelectedThreadRequests {
		sender,
		receiver: Arc::new(std::sync::Mutex::new(Some(receiver))),
		attachment: Arc::new(std::sync::Mutex::new(None)),
		revision: Arc::new(std::sync::Mutex::new(0)),
	}
}
#[rstest::fixture]
fn selected_thread_router(
	#[from(selected_thread_requests)] requests: SelectedThreadRequests,
) -> Arc<Router> {
	let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
	Arc::new(reinhardt::test::stub::StubRouter::new()
	.route("/v1/models/fixture/endpoints", http::Method::GET, reply(|_request: reinhardt::Request| async { reinhardt::Response::ok().with_json(&json!({"data":{"architecture":{"input_modalities":["text","image"]},"endpoints":[{"tag":"fixture/verified","context_length":128000}]}})).unwrap() }))
	.route("/v1/endpoints/zdr", http::Method::GET, reply(|_request: reinhardt::Request| async { reinhardt::Response::ok().with_json(&json!({"data":[{"model_id":"fixture","tag":"fixture/verified"}]})).unwrap() }))
	.route("/v1/chat/completions", http::Method::POST, reply(move |request: reinhardt::Request| {
		let body = request.json::<Value>().unwrap();
		let requests = requests.clone();
		let count = count.clone();
		async move {
			requests.sender.send(body).unwrap();
			let step = count.fetch_add(1, Ordering::SeqCst);
			let call = match step {
				0 => Some(("thread_observe", json!({}))),
				1 | 6 | 7 | 9 => Some(("thread_read", json!({"kind":"attachment", "id":requests.attachment.lock().unwrap().as_ref().unwrap(), "representation":"model_input"}))),
				2 => Some(("attachment_copy", json!({"id":requests.attachment.lock().unwrap().as_ref().unwrap(), "path":"copied.png", "idempotency_key":Uuid::new_v4()}))),
				3 => Some(("thread_message", json!({"content":"Agent snapshot", "files":["copied.png"], "image_descriptions":{"copied.png":"A single pixel"}}))),
				5 => Some(("thread_observe", json!({}))),
				_ => None,
			};
			let message = match call {
				Some((name, arguments)) => json!({"content":if step == 2 { Some("The image is a pixel.") } else { None },"tool_calls":[{"id":format!("call-{step}"),"type":"function","function":{"name":name,"arguments":arguments.to_string()}}]}),
				None => json!({"content":"Done"}),
			};
			reinhardt::Response::ok().with_json(&json!({"choices":[{"finish_reason":if matches!(step, 0..=3 | 5..=7 | 9) {"tool_calls"} else {"stop"},"message":message}],"usage":{"prompt_tokens":10,"completion_tokens":2}})).unwrap()
		}
	})).into_server_router())
}

async fn register_image_agents(
	f: &Federation,
	app: &common::TestApplication,
	endpoint: &str,
) -> String {
	let (mut policy, token, _) = common::bootstrap_unassigned(f, app, endpoint, false, true).await;
	policy["subjects"][aidash_server::domain::qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"),
		"research",
		"1.0.1",
	)] = json!({"kind":"agent", "node":aidash_domain::nodes::NodeName::derived("acme")});
	policy["subjects"][aidash_server::domain::qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"),
		"research-peer",
		"1.0.1",
	)] = json!({"kind":"agent", "node":aidash_domain::nodes::NodeName::derived("acme")});
	let (status, body) = common::post(
		app,
		&common::administrator_token(&f.store.pool).await,
		"/api/authorization/acme",
		json!({"expected_revision":1,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut model = crate::common::registry_entry(&f.registry, &tenant, "model", "1.0.0").await;
	model.version = "1.0.1".into();
	model.config["max_images_per_request"] = json!(100);
	model.config["modalities"] = json!(["text", "image"]);
	model.config["media_routes"] = json!([{"tag":"fixture/verified", "formats":["image/png"], "source":"fixture", "verified_at":chrono::Utc::now() - chrono::Duration::hours(1), "expires_at":chrono::Utc::now() + chrono::Duration::hours(1)}]);
	let (status, body) = common::post(app, &token, "/api/registry", json!(model)).await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = common::post(app, &token, "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"model","version":"1.0.1"},"expected_revision":0,"enabled":true})).await;
	assert_eq!(status, 200, "{body}");
	let mut agent = crate::common::registry_entry(&f.registry, &tenant, "research", "1.0.0").await;
	agent.version = "1.0.1".into();
	agent.binding_normalization = None;
	agent.config["model"]["version"] = json!("1.0.1");
	let mut peer = agent.clone();
	peer.id = "research-peer".into();
	let (status, body) = common::post(app, &token, "/api/registry", json!(agent)).await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = common::post(app, &token, "/api/registry", json!(peer)).await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = common::post(app, &token, "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"research-peer","version":"1.0.1"},"expected_revision":0,"enabled":true})).await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = common::post(app, &token, "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"research","version":"1.0.1"},"expected_revision":0,"enabled":true})).await;
	assert_eq!(status, 200, "{body}");
	token
}

#[rstest::rstest]
#[tokio::test]
async fn drive_model_input_reaches_inference(
	#[future(awt)] fixture: common::ApplicationFixture,
	media_requests: MediaRequests,
	#[from(media_router)]
	#[with(media_requests.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	server: TestServerGuard,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let token = register_image_agents(&f, &app, &server.url).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let upload = common::tus_upload(&app, &token, "drive.png", "image/png", PNG).await;
	let (status, body) = common::post(
		&app,
		&token,
		&format!("/api/nodes/{node}/drive/uploads"),
		json!({"upload_id":upload,"path":"drive.png","base_version":"new","index":false}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let run = media_run(
		&f,
		&app,
		&token,
		"Drive image",
		"Inspect the Drive image",
		"1.0.1",
		None,
	)
	.await;
	let worker = Harness {
		federation: f.clone(),
	};
	assert!(worker.worker_once().await.unwrap());
	let selected = run_tool(&f,run.id,1,"file_read",json!({"drive":{"node":node,"path":"drive.png"},"expected_digest":aidash_server::capabilities::objects::digest(PNG),"representation":"model_input"})).await;
	assert_eq!(selected["status"], "completed", "{selected}");
	let mut received = media_requests.receiver.lock().unwrap().take().unwrap();
	for _ in 0..4 {
		assert!(worker.worker_once().await.unwrap());
		if let Ok(request) = received.try_recv() {
			let image_url = format!(
				"data:image/png;base64,{}",
				base64::engine::general_purpose::STANDARD.encode(PNG)
			);
			assert!(
				chat_media_parts(&request)
					.iter()
					.any(|part| part["image_url"]["url"] == image_url),
				"{request}"
			);
			cleanup(f, &url, &schema).await;
			return;
		}
	}
	panic!("the Drive image did not reach inference");
}

fn handle_pod_lifecycle(
	pods: &std::sync::Mutex<std::collections::BTreeMap<String, Value>>,
	input: &Value,
) -> reinhardt::Response {
	let bad = |reason: &str| {
		reinhardt::Response::new(http::StatusCode::BAD_REQUEST)
			.with_json(&json!({"error": reason}))
			.unwrap()
	};
	let Some(root_space) = input["scratch_space_id"]
		.as_str()
		.filter(|value| Uuid::parse_str(value).is_ok())
	else {
		return bad("missing or invalid scratch_space_id");
	};
	let Some(placement_space) = input["placement"]["scratch_space_id"].as_str() else {
		return bad("missing placement.scratch_space_id");
	};
	if root_space != placement_space {
		return bad("mismatched scratch_space_id");
	}
	let Some(root_generation) = input["pod_generation"].as_u64() else {
		return bad("missing pod_generation");
	};
	let Some(placement_generation) = input["placement"]["pod_generation"].as_u64() else {
		return bad("missing placement.pod_generation");
	};
	if root_generation != placement_generation {
		return bad("mismatched pod_generation");
	}
	let Some(id) = input["placement"]["pod_id"]
		.as_str()
		.filter(|value| !value.is_empty())
	else {
		return bad("missing placement.pod_id");
	};
	let mut pods = pods.lock().unwrap();
	if let Some(pod) = pods.get(id)
		&& pod["pod_generation"].as_u64() != Some(root_generation)
	{
		return reinhardt::Response::new(http::StatusCode::CONFLICT)
			.with_json(&json!({"error": "stale pod_generation"}))
			.unwrap();
	}
	pods.remove(id);
	reinhardt::Response::ok()
		.with_json(&json!({"gone": true}))
		.unwrap()
}

/// File operations issued by the real attachment-copy and message paths share
/// this Pod filesystem. The server still owns staging, visibility and replay.
async fn file_pod(
	f: &mut Federation,
) -> (
	TestServerGuard,
	aidash_integrations::runner::fixture::Fixture,
) {
	use base64::engine::general_purpose::STANDARD;
	use sha2::{Digest, Sha256};
	let files =
		std::sync::Mutex::new(std::collections::BTreeMap::<(String, String), Vec<u8>>::new());
	let instance = Uuid::new_v4();
	let staged = std::sync::Mutex::new(std::collections::BTreeMap::<String, usize>::new());
	// Pods this Runner ensured; the observation poll lists them as started.
	let pods = std::sync::Mutex::new(std::collections::BTreeMap::<String, Value>::new());
	let handler = upstream_fixtures::any_handler(move |request: reinhardt::Request| {
		let path = request.uri.path();
		let response = if path.ends_with("/layer/checkpoint") {
			// An empty upper: two zero blocks end the archive (#1731).
			reinhardt::Response::ok()
				.with_header("content-type", "application/x-tar")
				.with_body(vec![0_u8; 1024])
		} else if path.starts_with("/v3/spaces/")
			&& let Some((_, digest)) = path.split_once("/base/blobs/")
		{
			let mut staged = staged.lock().unwrap();
			if request.method == http::Method::HEAD {
				let head = reinhardt::Response::ok().with_header("Tus-Resumable", "1.0.0");
				match staged.get(digest) {
					Some(size) => head
						.with_header("Upload-Offset", &size.to_string())
						.with_header("Upload-Length", &size.to_string()),
					None => head.with_header("Upload-Offset", "0"),
				}
			} else {
				assert_eq!(request.method, http::Method::PATCH);
				assert_eq!(request.headers["upload-offset"], "0");
				let bytes = request.body();
				assert_eq!(request.headers["upload-length"], bytes.len().to_string());
				assert_eq!(format!("{:x}", Sha256::digest(bytes)), digest);
				staged.insert(digest.to_owned(), bytes.len());
				reinhardt::Response::no_content()
					.with_header("Tus-Resumable", "1.0.0")
					.with_header("Upload-Offset", &bytes.len().to_string())
			}
		} else if path.ends_with("/pods/stop") || path.ends_with("/pods/delete") {
			match request.json::<Value>() {
				Ok(input) => handle_pod_lifecycle(&pods, &input),
				Err(error) => reinhardt::Response::new(http::StatusCode::BAD_REQUEST)
					.with_json(&json!({"error": error.to_string()}))
					.unwrap(),
			}
		} else {
			let payload = match path {
				"/v1/health" => json!({"instance":instance}),
				"/v2/storage-capacity" => json!({"largest_free_bytes":null}),
				"/v1/allocations/receipts" => json!({
					"instance":instance,"receipts":[],"next_after":"","pending_evidence":0,
				}),
				"/v3/task-pods/observations" => {
					let pods: Vec<Value> = pods.lock().unwrap().values().cloned().collect();
					let volumes: Vec<Value> = pods
						.iter()
						.map(|pod| json!({"task_layer_id": pod["task_layer_id"], "claim_uid": pod["claim_uid"], "bytes": null}))
						.collect();
					json!({"boot": Uuid::from_u128(1), "next": 0,
						"observed_at": chrono::Utc::now().timestamp(),
						"settled_at": chrono::Utc::now().timestamp(), "complete": true,
						"snapshot": {"pods": pods, "volumes": volumes,
							"nodes": [{"name": "node", "uid": "n", "boot_id": "b"}]},
						"observations": []})
				}
				_ if path.ends_with("/pods/ensure") => {
					let input = request.json::<Value>().unwrap();
					let placement = &input["placement"];
					let layer = placement["layer_id"]
						.as_str()
						.unwrap_or_default()
						.to_owned();
					pods.lock().unwrap().insert(
						placement["pod_id"].as_str().unwrap_or_default().to_owned(),
						json!({
							"pod_id": placement["pod_id"], "task_layer_id": layer,
							"pod_generation": placement["pod_generation"],
							"task_generation": placement["task_generation"],
							"uid": "pod", "node": "node", "ready": true,
							"claim_uid": format!("claim-{layer}"),
							"reservation": null, "capacity": null,
						}),
					);
					json!({"protocol":"aidash-runner/3","pod":"pod","claim":format!("claim-{layer}")})
				}
				_ => {
					let input = request
						.json::<Value>()
						.unwrap_or_else(|error| panic!("invalid Runner body for {path}: {error}"));
					let space = input["scratch_space_id"]
						.as_str()
						.or_else(|| input["placement"]["scratch_space_id"].as_str())
						.unwrap_or_else(|| {
							panic!("Runner request for {path} omitted scratch_space_id")
						})
						.to_owned();
					let mut files = files.lock().unwrap();
					match path.splitn(5, '/').nth(4) {
						Some("files/write") => {
							assert_eq!(input["offset"], 0);
							assert_eq!(input["final"], true);
							let bytes = STANDARD.decode(input["data"].as_str().unwrap()).unwrap();
							let size = bytes.len();
							files
								.insert((space, input["path"].as_str().unwrap().to_owned()), bytes);
							json!({"size":size})
						}
						Some("files/manifest") => {
							let path = input["root"].as_str().unwrap();
							let bytes = &files[&(space, path.to_owned())];
							json!({
								"files":[{"path":path,"size":bytes.len(),"sha256":format!("{:x}",Sha256::digest(bytes))}],
								"skipped_symlinks":[],"truncated":false,
							})
						}
						Some("files/read") => {
							let bytes =
								&files[&(space, input["path"].as_str().unwrap().to_owned())];
							assert_eq!(input["offset"], 0);
							json!({"data":STANDARD.encode(bytes),"size":bytes.len(),"next_offset":bytes.len(),"eof":true})
						}
						Some("layer/release") => json!({"released":true}),
						Some("runs/stop" | "runs/stop_sessions") => json!({"stopped": []}),
						_ => panic!("unexpected Pod request {path}"),
					}
				}
			};
			reinhardt::Response::ok().with_json(&payload).unwrap()
		};
		async move { response }
	});
	let router = Router::new().handler("/{*rest}", handler);
	let peer = upstream(Arc::new(router)).await;
	let mut profile = (*f.store.capabilities.0).clone();
	profile.runner = Some(
		serde_json::from_value(
			json!({"endpoint":peer.url,"image":"fixture","runtime_class":"fixture","namespace":"fixture"}),
		)
		.unwrap(),
	);
	let (runtime, fixture) = common::runner_stub(profile).await;
	f.store.capabilities = runtime;
	(peer, fixture)
}

async fn named_space(app: &common::TestApplication, token: &str) -> Value {
	let (status, body) = common::post(
		app,
		token,
		"/api/scratch-spaces",
		json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"name":"Message files"}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	body["id"].clone()
}

#[rstest::rstest]
#[tokio::test]
async fn visible_thread_attachment_is_replayed_at_its_tool_result(
	#[future(awt)] fixture: common::ApplicationFixture,
	selected_thread_requests: SelectedThreadRequests,
	#[from(selected_thread_router)]
	#[with(selected_thread_requests.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	server: TestServerGuard,
) {
	let mut received = selected_thread_requests
		.receiver
		.lock()
		.unwrap()
		.take()
		.unwrap();
	let (mut f, url, schema) = fixture.runtime.parts();
	let _pod = file_pod(&mut f).await;
	let app = common::application(f.clone()).await;
	let token = register_image_agents(&f, &app, &server.url).await;
	let run = media_run(
		&f,
		&app,
		&token,
		"Thread image",
		"Inspect the image",
		"1.0.1",
		Some(named_space(&app, &token).await),
	)
	.await;
	let thread = run.thread_id.to_string();
	let (status, area) = common::get(
		&app,
		&token,
		&format!("/api/executions/{}/execution-scope", run.id),
	)
	.await;
	assert_eq!(status, 200, "{area}");
	*selected_thread_requests.revision.lock().unwrap() = area["revision"].as_i64().unwrap();
	let attachment = upload(&app, &token, &thread, "selected.png", "image/png", PNG).await;
	assert_eq!(
		attachment["no_assigned_agent_can_read"], false,
		"{attachment}"
	);
	let pdf = upload(
		&app,
		&token,
		&thread,
		"notes.pdf",
		"application/pdf",
		b"test file",
	)
	.await;
	assert_eq!(pdf["no_assigned_agent_can_read"], false, "{pdf}");
	*selected_thread_requests.attachment.lock().unwrap() =
		Some(attachment["id"].as_str().unwrap().to_owned());
	let (status, body) = common::post(&app, &token, &format!("/api/threads/{thread}/channel-messages"), json!({"content":"Please inspect", "idempotency_key":Uuid::new_v4(), "attachment_ids":[attachment["id"], pdf["id"]]})).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(
		body["attachments"][0]["no_assigned_agent_can_read"], false,
		"{body}"
	);
	// An unrelated corrupt attachment must not prevent copying the selected one.
	sqlx::query("UPDATE channel_attachments SET sha256 = $1 WHERE id = $2")
		.bind("0".repeat(64))
		.bind(Uuid::parse_str(pdf["id"].as_str().unwrap()).unwrap())
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	// Child Tasks take snapshots of the parent's live Layer. Run the
	// normal lease reconciliation throughout the multi-Agent exchange.
	let (stop, stopping) = tokio::sync::watch::channel(false);
	let operations = tokio::spawn(aidash_server::capabilities::operations::run(
		f.store.clone(),
		stopping,
	));
	let worker = Harness {
		federation: f.clone(),
	};
	let mut requests = Vec::new();
	for _ in 0..30 {
		worker.worker_once().await.unwrap();
		while let Ok(body) = received.try_recv() {
			requests.push(body);
		}
		if requests.len() >= 5 {
			break;
		}
	}
	assert!(requests.len() >= 5, "provider requests: {requests:?}");
	let observation = requests[1].to_string();
	assert!(observation.contains("selected.png"), "{observation}");
	assert!(!observation.contains(&base64::engine::general_purpose::STANDARD.encode(PNG)));
	assert!(
		requests[2].to_string().contains("image_url"),
		"{}",
		requests[2]
	);
	for request in &requests[2..=4] {
		let messages = request["messages"].as_array().unwrap();
		let anchor = messages
			.iter()
			.position(|message| message["tool_call_id"] == "call-1")
			.expect("the selected attachment's read result");
		assert!(
			messages[anchor + 1]["content"]
				.as_array()
				.unwrap()
				.iter()
				.any(|part| part["type"] == "image_url"),
			"{request}"
		);
	}

	let observed_run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|item| item.id == run.id)
	.unwrap();
	assert_eq!(observed_run.context.media_inferred_seq, 0);
	assert!(
		observed_run.context.history.iter().any(|entry| matches!(
			&entry.event,
			aidash_domain::context::ContextEvent::ModelMediaObservation {
				through_seq: None,
				text,
				..
			} if text == "The image is a pixel."
		)),
		"selected media observation was not recorded"
	);
	let (status, history) = common::get(
		&app,
		&token,
		&format!("/api/threads/{thread}/message-history"),
	)
	.await;
	assert_eq!(status, 200, "{history}");
	assert_eq!(
		history["messages"]
			.as_array()
			.unwrap()
			.iter()
			.find(|item| item["message"]["content"] == "Please inspect")
			.unwrap()["attachments"][0]["no_assigned_agent_can_read"],
		false
	);
	let posted = history["messages"]
		.as_array()
		.unwrap()
		.iter()
		.find(|item| item["message"]["content"] == "Agent snapshot")
		.expect("Agent A posted its file snapshot");
	let posted_id = posted["attachments"][0]["id"].as_str().unwrap().to_owned();
	assert_ne!(posted_id, attachment["id"].as_str().unwrap());
	*selected_thread_requests.attachment.lock().unwrap() = Some(posted_id);
	let (status, task) = common::post(
		&app,
		&token,
		&format!("/api/threads/{thread}/tasks"),
		json!({"title":"Peer", "description":"Inspect Agent A's image","parent_id":run.task_id}),
	)
	.await;
	assert_eq!(status, 200, "{task}");
	let (status, body) = common::post(
		&app,
		&token,
		&format!("/api/tasks/{}/delegate", task["id"].as_str().unwrap()),
		json!({"node_id":f.config.deployment, "agent":{"id":"research-peer", "version":"1.0.1"}}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	for _ in 0..30 {
		worker.worker_once().await.unwrap();
		while let Ok(body) = received.try_recv() {
			requests.push(body);
		}
		if requests.len() >= 8 {
			break;
		}
	}
	assert!(requests.len() >= 8, "provider requests: {requests:?}");
	assert!(requests[6].to_string().contains("Agent snapshot"));
	assert!(
		requests[7].to_string().contains("image_url"),
		"{}",
		requests[7]
	);
	assert!(
		requests[7]
			.to_string()
			.contains(&base64::engine::general_purpose::STANDARD.encode(PNG))
	);
	let peer_run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.task_id.to_string() == task["id"].as_str().unwrap())
	.unwrap();
	let selected_id = selected_thread_requests
		.attachment
		.lock()
		.unwrap()
		.clone()
		.unwrap();
	let mut ready = false;
	for _ in 0..10 {
		worker.worker_once().await.unwrap();
		let current = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, peer_run.id).await
		})
		.await
		.unwrap();
		if let aidash_server::domain::RunState::Thinking(state) = &current.state
			&& !state.selected_media.is_empty()
		{
			ready = true;
			break;
		}
	}
	assert!(ready, "Agent B did not retain its second selection");
	sqlx::query("DELETE FROM channel_attachments WHERE id = $1")
		.bind(Uuid::parse_str(&selected_id).unwrap())
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	for _ in 0..10 {
		worker.worker_once().await.unwrap();
		while let Ok(body) = received.try_recv() {
			requests.push(body);
		}
		if requests.len() >= 9 {
			break;
		}
	}
	assert!(requests.len() >= 9, "provider requests: {requests:?}");
	assert!(
		requests[8]
			.to_string()
			.contains("image no longer available"),
		"{}",
		requests[8]
	);
	*selected_thread_requests.attachment.lock().unwrap() =
		Some(attachment["id"].as_str().unwrap().to_owned());
	let (status, task) = common::post(
		&app,
		&token,
		&format!("/api/threads/{thread}/tasks"),
		json!({"title":"Text-only", "description":"Try the image","parent_id":run.task_id}),
	)
	.await;
	assert_eq!(status, 200, "{task}");
	let (status, body) = common::post(
		&app,
		&token,
		&format!("/api/tasks/{}/delegate", task["id"].as_str().unwrap()),
		json!({"node_id":f.config.deployment, "agent":{"id":"research", "version":"1.0.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	for _ in 0..30 {
		worker.worker_once().await.unwrap();
		while let Ok(body) = received.try_recv() {
			requests.push(body);
		}
		if requests.len() >= 11 {
			break;
		}
	}
	assert!(requests.len() >= 11, "provider requests: {requests:?}");
	// A text-only model opening an image gets its words, not an error and not
	// the image (#622 decision 6).
	assert!(
		requests[10]
			.to_string()
			.contains("this model cannot read images"),
		"{}",
		requests[10]
	);
	assert!(
		requests[10].to_string().contains("Please inspect"),
		"the message text comes with it: {}",
		requests[10]
	);
	assert!(
		!requests[10].to_string().contains("image_url"),
		"{}",
		requests[10]
	);
	let text_run = media_run(&f, &app, &token, "Text only", "Inspect", "1.0.0", None).await;
	let text_thread = text_run.thread_id.to_string();
	let text_task = text_run.task_id;
	let text_image = upload(
		&app,
		&token,
		&text_thread,
		"unreadable.png",
		"image/png",
		PNG,
	)
	.await;
	assert_eq!(
		text_image["no_assigned_agent_can_read"], true,
		"{text_image}"
	);
	let (status, message) = common::post(
		&app,
		&token,
		&format!("/api/threads/{text_thread}/channel-messages"),
		json!({"content":"Image", "idempotency_key":Uuid::new_v4(), "attachment_ids":[text_image["id"]]}),
	)
	.await;
	assert_eq!(status, 200, "{message}");
	assert_eq!(
		message["attachments"][0]["no_assigned_agent_can_read"],
		true
	);
	let (status, next_task) = common::post(
		&app,
		&token,
		&format!("/api/threads/{text_thread}/tasks"),
		json!({"title":"Image reader","description":"Inspect","parent_id":text_task}),
	)
	.await;
	assert_eq!(status, 200, "{next_task}");
	let (status, body) = common::post(
		&app,
		&token,
		&format!("/api/tasks/{}/delegate", next_task["id"].as_str().unwrap()),
		json!({"node_id":f.config.deployment, "agent":{"id":"research-peer", "version":"1.0.1"}}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let (status, listing) = common::get(
		&app,
		&token,
		&format!("/api/threads/{text_thread}/message-history"),
	)
	.await;
	assert_eq!(status, 200, "{listing}");
	let listed = listing["messages"]
		.as_array()
		.unwrap()
		.iter()
		.find(|entry| entry["message"]["content"] == "Image")
		.unwrap();
	assert_eq!(
		listed["attachments"][0]["no_assigned_agent_can_read"], false,
		"{listing}"
	);
	stop.send(true).unwrap();
	operations.await.unwrap().unwrap();
	drop(server);
	cleanup(f, &url, &schema).await;
}

/// Run one scripted tool call and return what the Run recorded for it. The
/// invocation key is `run:epoch:cursor`, so `epoch` names the call.
async fn run_tool(f: &Federation, run: Uuid, epoch: u64, name: &str, arguments: Value) -> Value {
	common::tool_receipt(&stored_result(f, run, epoch, name, arguments).await)
}

/// The same call with its result as the Run keeps it, which has the code of a refusal.
async fn stored_result(
	f: &Federation,
	run: Uuid,
	epoch: u64,
	name: &str,
	arguments: Value,
) -> Value {
	let call = format!("call-{epoch}");
	let response = json!({"text":"","tool_calls":[{"id":call,"name":name,"arguments":arguments}],"input_tokens":0,"output_tokens":0});
	// Thread messages reach the Root Task's Run as inputs (#1251); a response
	// that predates one is discarded, so this one includes them all.
	let included = test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run).await)
		.await
		.unwrap()
		.last()
		.map_or(0, |input| input.seq);
	let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let pending = common::tool_pending(
		json!({"response":response,"response_epoch":epoch,"cursor":0,"request_window":120000,"request_tokens":0,"included_input_seq":included}),
	);
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("phase", "TOOL_CALL")
				.value("pending", pending)
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(run)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let worker = Harness {
		federation: f.clone(),
	};
	// Thread messages are delivered to the Root Task's Run (#1251), so its
	// worker may first admit that input before it runs the call.
	for _ in 0..10 {
		worker.worker_once().await.unwrap();
		let saved = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run).await
		})
		.await
		.unwrap();
		if let Some(result) = json!(saved.context)["history"]
			.as_array()
			.unwrap()
			.iter()
			.rev()
			.find(|entry| entry["event"]["call"]["id"] == call)
			.map(|entry| entry["event"]["result"].clone())
		{
			return result;
		}
	}
	let saved = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run).await
	})
	.await
	.unwrap();
	panic!(
		"missing result of {call}: phase {:?}, error {:?}",
		saved.phase(),
		saved.causes
	)
}

/// The model takes no JSON file as input. The refusal names the copy tool, which makes the
/// file readable in the Scratch Space (#2738).
#[rstest::rstest]
#[tokio::test]
async fn a_file_the_model_cannot_take_is_refused_with_the_copy_tool_as_a_way_forward(
	#[future(awt)] fixture: common::ApplicationFixture,
	#[from(selected_thread_requests)] _requests: SelectedThreadRequests,
	#[from(selected_thread_router)]
	#[with(_requests.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	server: TestServerGuard,
) {
	// Arrange
	let (mut f, url, schema) = fixture.runtime.parts();
	let _pod = file_pod(&mut f).await;
	let app = common::application(f.clone()).await;
	let token = register_image_agents(&f, &app, &server.url).await;
	let space = named_space(&app, &token).await;
	let run = media_run(
		&f,
		&app,
		&token,
		"Thread file",
		"Read the items",
		"1.0.1",
		Some(space),
	)
	.await;
	let thread = run.thread_id.to_string();
	let file = upload(
		&app,
		&token,
		&thread,
		"items.json",
		"application/json",
		b"[]",
	)
	.await;
	let (status, body) = common::post(
		&app,
		&token,
		&format!("/api/threads/{thread}/channel-messages"),
		json!({"content":"The items", "idempotency_key":Uuid::new_v4(), "attachment_ids":[file["id"]]}),
	)
	.await;
	assert_eq!(status, 200, "{body}");

	// Act
	let refused = stored_result(
		&f,
		run.id,
		1,
		"thread_read",
		json!({"kind":"attachment","id":file["id"],"representation":"model_input"}),
	)
	.await;

	// Assert
	let error = &refused["error"];
	assert_eq!(error["code"], "attachment_not_model_input", "{refused}");
	assert_eq!(error["available"], json!(["attachment_copy"]), "{refused}");
	drop(server);
	cleanup(f, &url, &schema).await;
}

async fn message_history(app: &common::TestApplication, token: &str, thread: &str) -> Vec<Value> {
	let (status, history) = common::get(
		app,
		token,
		&format!("/api/threads/{thread}/message-history"),
	)
	.await;
	assert_eq!(status, 200, "{history}");
	history["messages"].as_array().unwrap().clone()
}

fn with_content<'a>(messages: &'a [Value], content: &str) -> Vec<&'a Value> {
	messages
		.iter()
		.filter(|item| item["message"]["content"] == content)
		.collect()
}

async fn attachment_status(
	app: &common::TestApplication,
	token: &str,
	thread: &str,
	attachment: &str,
) -> u16 {
	app.api_http
		.request(
			http::Method::GET,
			&format!("/api/threads/{thread}/attachments/{attachment}"),
		)
		.header("Authorization", format!("Bearer {token}"))
		.send()
		.await
		.unwrap()
		.status_code()
}

/// Replace the rule that hides from Alice the messages `path` says `value` wrote.
async fn hide_from_alice(
	f: &Federation,
	app: &common::TestApplication,
	policy: &mut Value,
	revision: i64,
	path: &str,
	value: &str,
) {
	let policies = policy["policies"].as_array_mut().unwrap();
	policies.retain(|rule| rule["id"] != "hide-by-sender");
	policies.push(json!({"id":"hide-by-sender","effect":"deny","subjects":{"ids":["alice"]},"actions":["message.read"],"resources":{"kinds":["message"]},"condition":{"op":"eq","left":{"source":"resource","path":path},"right":{"source":"literal","value":value}}}));
	let (status, body) = common::post(
		app,
		&common::administrator_token(&f.store.pool).await,
		"/api/authorization/acme",
		json!({"expected_revision":revision,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
}

/// A Run holds its lease in the name of the person who started it, yet what its
/// Agent writes is sent by the Agent, with or without files, and rules on the
/// sender decide who reads it.
#[rstest::rstest]
#[tokio::test]
async fn an_agents_message_with_files_is_sent_by_the_agent(
	#[future(awt)] fixture: common::ApplicationFixture,
	#[from(selected_thread_requests)] _requests: SelectedThreadRequests,
	#[from(selected_thread_router)]
	#[with(_requests.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	server: TestServerGuard,
) {
	let (mut f, url, schema) = fixture.runtime.parts();
	let _pod = file_pod(&mut f).await;
	let app = common::application(f.clone()).await;
	let (mut policy, token, _) = common::bootstrap_with_area(&f, &app, &server.url).await;
	policy["subjects"]["bob"] = json!({"kind":"user"});
	let (status, body) = common::post(
		&app,
		&common::administrator_token(&f.store.pool).await,
		"/api/authorization/acme",
		json!({"expected_revision":1,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let bob = common::issued_credential(&f.store, "acme", "bob").await;
	let bob = bob["token"].as_str().unwrap();
	// The messages are posted before the Thread has a Root Task. Once it has
	// one, a composer message is delivered to it as input (#1251), and the Run
	// would read Alice's note too; it also refuses a second person's message.
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let created = f
		.store
		.create_thread(&scope, "alice", "Report")
		.await
		.unwrap();
	let thread = created.id.to_string();
	// The Run reads Bob's original, because its outputs stay hidden from a
	// reader who may not read what it read. Alice's own message stays out of
	// that.
	let attachment = upload(&app, bob, &thread, "selected.png", "image/png", PNG).await;
	let (status, body) = common::post(&app, bob, &format!("/api/threads/{thread}/channel-messages"), json!({"content":"Please inspect", "idempotency_key":Uuid::new_v4(), "attachment_ids":[attachment["id"]]})).await;
	assert_eq!(status, 200, "{body}");
	let own = upload(&app, &token, &thread, "own.png", "image/png", PNG).await;
	let (status, body) = common::post(
		&app,
		&token,
		&format!("/api/threads/{thread}/channel-messages"),
		json!({"content":"Alice's note", "idempotency_key":Uuid::new_v4(), "attachment_ids":[own["id"]]}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let task = f
		.store
		.create_task(
			&scope,
			created.id,
			&serde_json::from_value(json!({"title":"Report","description":"Report with a file"}))
				.unwrap(),
			"alice",
			None,
		)
		.await
		.unwrap();
	let (status, body) = common::post(
		&app,
		&token,
		&format!("/api/tasks/{}/delegate", task.id),
		json!({"node_id":f.config.deployment, "agent":{"id":"research", "version":"1.0.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.thread_id.to_string() == thread)
	.unwrap();
	let agent = run.executor_subject(f.config.deployment.as_str());
	let (status, area) = common::get(
		&app,
		&token,
		&format!("/api/executions/{}/execution-scope", run.id),
	)
	.await;
	assert_eq!(status, 200, "{area}");
	let copied = run_tool(
		&f,
		run.id,
		1,
		"attachment_copy",
		json!({"id":attachment["id"], "path":"copied.png", "idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(copied["path"], "copied.png", "{copied}");
	// An Agent describes every image it posts (#622 decision 7).
	let undescribed = run_tool(
		&f,
		run.id,
		10,
		"thread_message",
		json!({"content":"No words", "files":["copied.png"]}),
	)
	.await;
	assert!(
		undescribed.to_string().contains("Image Description"),
		"{undescribed}"
	);
	let with_files = json!({"content":"Agent snapshot", "files":["copied.png"], "image_descriptions":{"copied.png":"A single grey pixel"}});
	let sent = run_tool(&f, run.id, 2, "thread_message", with_files.clone()).await;
	assert_eq!(sent["sent"], true, "{sent}");
	let sent = run_tool(
		&f,
		run.id,
		3,
		"thread_message",
		json!({"content":"Agent note"}),
	)
	.await;
	assert_eq!(sent["sent"], true, "{sent}");
	// A worker can stop after the message commits and before its journal entry
	// does, so the retried call finds the message and must recognize it.
	let forgotten =
		sqlx::query("DELETE FROM invocations WHERE run_id = $1 AND idempotency_key = $2")
			.bind(run.id)
			.bind(format!("{}:2:0", run.id))
			.execute(f.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(forgotten.rows_affected(), 1);
	let retried = run_tool(&f, run.id, 2, "thread_message", with_files).await;
	assert_eq!(retried["sent"], true, "{retried}");

	let messages = message_history(&app, &token, &thread).await;
	let posted = with_content(&messages, "Agent snapshot");
	assert_eq!(posted.len(), 1, "{messages:?}");
	assert_eq!(
		posted[0]["attachments"][0]["description"], "A single grey pixel",
		"{messages:?}"
	);
	assert!(
		with_content(&messages, "No words").is_empty(),
		"{messages:?}"
	);
	assert_eq!(posted[0]["message"]["sender"], json!(agent));
	assert_eq!(posted[0]["message"]["run_id"], json!(run.id));
	let note = with_content(&messages, "Agent note");
	assert_eq!(note[0]["message"]["sender"], json!(agent));
	let person = with_content(&messages, "Alice's note");
	assert_eq!(person[0]["message"]["sender"], "alice");
	let posted_file = posted[0]["attachments"][0]["id"]
		.as_str()
		.unwrap()
		.to_owned();
	let own_file = own["id"].as_str().unwrap();

	// A rule naming the person no longer reaches what the Agent wrote.
	hide_from_alice(&f, &app, &mut policy, 2, "/sender", "alice").await;
	let messages = message_history(&app, &token, &thread).await;
	assert!(
		with_content(&messages, "Alice's note").is_empty(),
		"{messages:?}"
	);
	assert_eq!(
		with_content(&messages, "Agent snapshot").len(),
		1,
		"{messages:?}"
	);
	assert_eq!(
		attachment_status(&app, &token, &thread, own_file).await,
		404
	);
	assert_eq!(
		attachment_status(&app, &token, &thread, &posted_file).await,
		200
	);

	// A rule naming the Agent reaches it, and the message's file with it.
	hide_from_alice(&f, &app, &mut policy, 3, "/created_by", &agent).await;
	let messages = message_history(&app, &token, &thread).await;
	assert!(
		with_content(&messages, "Agent snapshot").is_empty(),
		"{messages:?}"
	);
	assert!(
		with_content(&messages, "Agent note").is_empty(),
		"{messages:?}"
	);
	assert_eq!(
		with_content(&messages, "Alice's note").len(),
		1,
		"{messages:?}"
	);
	assert_eq!(
		attachment_status(&app, &token, &thread, &posted_file).await,
		404
	);
	assert_eq!(
		attachment_status(&app, &token, &thread, own_file).await,
		200
	);
	cleanup(f, &url, &schema).await;
}

// This proxy forwards the actual harness request unchanged, adding only the
// test credential. It records the ID of the inference that carried the media;
// OpenRouter's generation API is the independent assertion at the boundary.
#[derive(Clone, Default)]
struct LiveMediaGenerations(Arc<std::sync::Mutex<Vec<String>>>);

#[rstest::fixture]
fn live_media_generations() -> LiveMediaGenerations {
	LiveMediaGenerations::default()
}

fn live_media_model() -> String {
	std::env::var("AIDASH_LIVE_MEDIA_MODEL")
		.unwrap_or_else(|_| "google/gemini-3.1-flash-lite".into())
}

async fn live_discovery(path: &str) -> reinhardt::Response {
	let key = std::env::var("OPENROUTER_API_KEY").expect("OPENROUTER_API_KEY is required");
	let response = reqwest::Client::new()
		.get(format!("https://openrouter.ai/api/v1/{path}"))
		.bearer_auth(key)
		.send()
		.await
		.expect("OpenRouter route discovery");
	let status = response.status();
	let answer: Value = response.json().await.expect("OpenRouter discovery JSON");
	assert!(
		status.is_success(),
		"OpenRouter discovery HTTP {status}: {answer}"
	);
	reinhardt::Response::ok().with_json(&answer).unwrap()
}

#[rstest::fixture]
fn live_media_router(
	#[from(live_media_generations)] generations: LiveMediaGenerations,
) -> Arc<Router> {
	let discovery_path = format!("models/{}/endpoints", live_media_model());
	let discovery_route = format!("/v1/{discovery_path}");
	Arc::new(
		reinhardt::test::stub::StubRouter::new()
			.route(
				&discovery_route,
				http::Method::GET,
				reply(move |_| {
					let path = discovery_path.clone();
					async move { live_discovery(&path).await }
				}),
			)
			.route(
				"/v1/endpoints/zdr",
				http::Method::GET,
				reply(|_| async { live_discovery("endpoints/zdr").await }),
			)
			.route(
				"/v1/chat/completions",
				http::Method::POST,
				reply(move |request: reinhardt::Request| {
					let body = request.json::<Value>().unwrap();
					let generations = generations.clone();
					async move {
						let key = std::env::var("OPENROUTER_API_KEY")
							.expect("OPENROUTER_API_KEY is required for live tests");
						let response = reqwest::Client::new()
							.post("https://openrouter.ai/api/v1/chat/completions")
							.bearer_auth(key)
							.json(&body)
							.send()
							.await
							.expect("OpenRouter request");
						let status = response.status();
						let answer: Value =
							response.json().await.expect("OpenRouter JSON response");
						assert!(status.is_success(), "OpenRouter HTTP {status}: {answer}");
						let media = body["messages"].as_array().is_some_and(|messages| {
							messages.iter().any(|message| {
								message["content"].as_array().is_some_and(|parts| {
									parts.iter().any(|part| {
										part["type"] == "image_url" || part["type"] == "input_audio"
									})
								})
							})
						});
						if media {
							generations
								.0
								.lock()
								.unwrap()
								.push(answer["id"].as_str().expect("generation ID").to_owned());
						}
						reinhardt::Response::ok().with_json(&answer).unwrap()
					}
				}),
			)
			.into_server_router(),
	)
}

/// Run explicitly with `OPENROUTER_API_KEY=... cargo test -p aidash-server
/// --test multimodal_run live_openrouter_thread_attachment -- --ignored --nocapture`.
#[rstest::rstest]
#[case::image("image/png", "selected.png", "num_media_prompt")]
#[case::audio("audio/wav", "selected.wav", "num_input_audio_prompt")]
#[tokio::test]
#[ignore = "live: incurs OpenRouter charges and needs OPENROUTER_API_KEY"]
async fn live_openrouter_thread_attachment(
	#[case] mime: &str,
	#[case] filename: &str,
	#[case] stats_field: &str,
	#[from(common::native_application)] fixture: common::ApplicationFuture,
	live_media_generations: LiveMediaGenerations,
	#[from(live_media_router)]
	#[with(live_media_generations.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	server: TestServerGuard,
) {
	let Ok(key) = std::env::var("OPENROUTER_API_KEY") else {
		eprintln!("SKIP live OpenRouter attachment test: OPENROUTER_API_KEY is not set");
		return;
	};
	if key.trim().is_empty() {
		eprintln!("SKIP live OpenRouter attachment test: OPENROUTER_API_KEY is empty");
		return;
	}
	let fixture = fixture.await;
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut policy, token, _) = common::bootstrap_with_area(&f, &app, &server.url).await;
	policy["subjects"][aidash_server::domain::qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"),
		"research",
		"1.0.1",
	)] = json!({"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")});
	let (status, body) = common::post(
		&app,
		&common::administrator_token(&f.store.pool).await,
		"/api/authorization/acme",
		json!({"expected_revision":1,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut model = crate::common::registry_entry(&f.registry, &tenant, "model", "1.0.0").await;
	model.version = "1.0.1".into();
	model.config["model_id"] = json!(live_media_model());
	model.config["modalities"] = json!(["text", "image", "audio"]);
	model.config["streaming"] = json!(false);
	model.config["provider_max_output_tokens"] = json!(256);
	model.config["media_routes"] = json!([{"tag":std::env::var("AIDASH_LIVE_MEDIA_ROUTE").unwrap_or_else(|_| "google-vertex/us".into()), "formats":["image/png", "wav"], "source":"live-test", "verified_at":chrono::Utc::now() - chrono::Duration::minutes(1), "expires_at":chrono::Utc::now() + chrono::Duration::hours(1)}]);
	let (status, body) = common::post(&app, &token, "/api/registry", json!(model)).await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = common::post(&app, &token, "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"model","version":"1.0.1"},"expected_revision":0,"enabled":true})).await;
	assert_eq!(status, 200, "{body}");
	let mut agent = crate::common::registry_entry(&f.registry, &tenant, "research", "1.0.0").await;
	agent.version = "1.0.1".into();
	agent.binding_normalization = None;
	agent.config["model"]["version"] = json!("1.0.1");
	agent.config["instructions"] = json!(
		"Use thread_observe to find the attachment. Call thread_read with kind attachment, its id, and representation model_input. Then describe the media briefly. Do not finish before viewing it."
	);
	let (status, body) = common::post(&app, &token, "/api/registry", json!(agent)).await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = common::post(&app, &token, "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"research","version":"1.0.1"},"expected_revision":0,"enabled":true})).await;
	assert_eq!(status, 200, "{body}");
	let run = media_run(
		&f,
		&app,
		&token,
		"Live attachment",
		"Inspect the attached media using thread_read representation model_input",
		"1.0.1",
		None,
	)
	.await;
	let thread = run.thread_id.to_string();
	let thread = thread.as_str();
	let bytes = if mime.starts_with("image/") {
		PNG.to_vec()
	} else {
		wav_bytes(48_044)
	};
	let attachment = upload(&app, &token, thread, filename, mime, &bytes).await;
	let (status, message) = common::post(&app, &token, &format!("/api/threads/{thread}/channel-messages"), json!({"content":format!("Read attachment {} with thread_read kind attachment representation model_input, then describe it.", attachment["id"].as_str().unwrap()), "idempotency_key":Uuid::new_v4(), "attachment_ids":[attachment["id"]]})).await;
	assert_eq!(status, 200, "{message}");
	let worker = Harness {
		federation: f.clone(),
	};
	for _ in 0..40 {
		worker.worker_once().await.unwrap();
		if !live_media_generations.0.lock().unwrap().is_empty() {
			break;
		}
	}
	let generation = live_media_generations
		.0
		.lock()
		.unwrap()
		.first()
		.cloned()
		.expect("Agent must select the attachment and send it to OpenRouter");
	let client = reqwest::Client::new();
	let mut stats = Value::Null;
	for _ in 0..10 {
		let response = client
			.get("https://openrouter.ai/api/v1/generation")
			.query(&[("id", &generation)])
			.bearer_auth(&key)
			.send()
			.await
			.unwrap();
		if response.status().is_success() {
			stats = response.json().await.unwrap();
			if stats["data"][stats_field].as_u64().unwrap_or(0) >= 1 {
				break;
			}
		}
		tokio::time::sleep(std::time::Duration::from_secs(2)).await;
	}
	assert!(
		stats["data"][stats_field].as_u64().unwrap_or(0) >= 1,
		"OpenRouter generation {generation}: {stats}"
	);
	drop(server);
	cleanup(f, &url, &schema).await;
}

/// Model and embedding stubs for Thread Attachment image retrieval (#622). The
/// model stops at once, so tools run only when the test schedules them; every
/// model request is kept. Text naming a car or vehicle shares one direction
/// with an image described as a car; an image without words has its own.
#[derive(Clone, Default)]
struct AttachmentSearchRequests(Arc<std::sync::Mutex<Vec<Value>>>);
#[rstest::fixture]
fn attachment_search_requests() -> AttachmentSearchRequests {
	AttachmentSearchRequests::default()
}
#[rstest::fixture]
fn attachment_search_router(
	#[from(attachment_search_requests)] requests: AttachmentSearchRequests,
) -> Arc<Router> {
	Arc::new(reinhardt::test::stub::StubRouter::new()
	.route("/v1/models/fixture/endpoints", http::Method::GET, reply(|_request: reinhardt::Request| async { reinhardt::Response::ok().with_json(&json!({"data":{"architecture":{"input_modalities":["text","image"]},"endpoints":[{"tag":"fixture/verified","context_length":128000}]}})).unwrap() }))
	.route("/v1/endpoints/zdr", http::Method::GET, reply(|_request: reinhardt::Request| async { reinhardt::Response::ok().with_json(&json!({"data":[{"model_id":"fixture","tag":"fixture/verified"}]})).unwrap() }))
	.route("/v1/chat/completions", http::Method::POST, reply(move |request: reinhardt::Request| {
		let requests = requests.clone();
		async move {
			requests.0.lock().unwrap().push(request.json::<Value>().unwrap());
			reinhardt::Response::ok().with_json(&json!({"choices":[{"finish_reason":"stop","message":{"content":"Done"}}],"usage":{"prompt_tokens":10,"completion_tokens":2}})).unwrap()
		}
	}))
	.route("/v1/embeddings", http::Method::POST, reply(|request: reinhardt::Request| async move {
		let input = request.json::<Value>().unwrap();
		let words = match &input["input"] {
			Value::String(text) => text.to_lowercase(),
			Value::Array(items) => items
				.iter()
				.flat_map(|item| item["content"].as_array().cloned().unwrap_or_default())
				.filter_map(|part| part["text"].as_str().map(str::to_lowercase))
				.collect::<Vec<_>>()
				.join(" "),
			_ => String::new(),
		};
		let vector = if words.contains("car") || words.contains("vehicle") {
			vec![1.0, 0.0, 0.0]
		} else if words.is_empty() {
			vec![0.0, 1.0, 0.0]
		} else {
			vec![0.0, 0.0, 1.0]
		};
		reinhardt::Response::ok().with_json(&json!({"model":input["model"],"data":[{"index":0,"embedding":vector}],"usage":{"prompt_tokens":1,"total_tokens":1}})).unwrap()
	}))
	.into_server_router())
}

#[rstest::rstest]
#[tokio::test]
async fn a_posted_image_is_found_by_its_description_and_queried_only_after_selection(
	#[future(awt)] fixture: common::ApplicationFixture,
	attachment_search_requests: AttachmentSearchRequests,
	#[from(attachment_search_router)]
	#[with(attachment_search_requests.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	server: TestServerGuard,
) {
	// Arrange: an image-capable Agent, an index that accepts images, and an
	// image a person posted with an Image Description.
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut policy, token, _) = common::bootstrap_with_area(&f, &app, &server.url).await;
	policy["subjects"][aidash_server::domain::qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"),
		"research",
		"1.0.1",
	)] = json!({"kind":"agent", "node":aidash_domain::nodes::NodeName::derived("acme")});
	let (status, body) = common::post(
		&app,
		&common::administrator_token(&f.store.pool).await,
		"/api/authorization/acme",
		json!({"expected_revision":1,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut model = crate::common::registry_entry(&f.registry, &tenant, "model", "1.0.0").await;
	model.version = "1.0.1".into();
	model.config["modalities"] = json!(["text", "image"]);
	model.config["media_routes"] = json!([{"tag":"fixture/verified", "formats":["image/png"], "source":"fixture", "verified_at":chrono::Utc::now() - chrono::Duration::hours(1), "expires_at":chrono::Utc::now() + chrono::Duration::hours(1)}]);
	let (status, body) = common::post(&app, &token, "/api/registry", json!(model)).await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = common::post(&app, &token, "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"model","version":"1.0.1"},"expected_revision":0,"enabled":true})).await;
	assert_eq!(status, 200, "{body}");
	let mut agent = crate::common::registry_entry(&f.registry, &tenant, "research", "1.0.0").await;
	agent.version = "1.0.1".into();
	agent.binding_normalization = None;
	agent.config["model"]["version"] = json!("1.0.1");
	let (status, body) = common::post(&app, &token, "/api/registry", json!(agent)).await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = common::post(&app, &token, "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"research","version":"1.0.1"},"expected_revision":0,"enabled":true})).await;
	assert_eq!(status, 200, "{body}");
	let run = media_run(&f, &app, &token, "Street", "Find the photo", "1.0.1", None).await;
	let thread = run.thread_id.to_string();
	let spec = json!({"embedding":{"provider":"openai_compatible","endpoint":format!("{}/v1", server.url),"model":"fixture","model_version":"1","dimensions":3,"inputs":["text","image"]},
		"vector":{"provider":"postgres","endpoint":"local","credential_env":null},"enabled":true,"auto_context":false,
		"max_sources":64,"max_results":10,"max_result_tokens":4096,"max_input_bytes":8192});
	// The HTTP index settings take their model from the Tenant, so this fixture
	// configures its own embedding endpoint through the service, as the
	// semantic suite does.
	let actor = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: f.store.pool.clone(),
		}
		.authenticate(outside, &token)
		.await
	})
	.await
	.unwrap();
	let (status, index) = common::get(
		&app,
		&token,
		&format!("/api/threads/{thread}/semantic/index"),
	)
	.await;
	assert_eq!(status, 404, "{index}");
	assert_eq!(index["error"], "semantic index");
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::semantic::service::configure(
			outside,
			&f.store,
			&actor,
			thread.parse().unwrap(),
			serde_json::from_value(json!({"expected_revision":0,"spec":spec})).unwrap(),
		)
		.await
	}))
	.await
	.unwrap();
	let (status, index) = common::get(
		&app,
		&token,
		&format!("/api/threads/{thread}/semantic/index"),
	)
	.await;
	assert_eq!(status, 200, "{index}");
	assert_eq!(index["revision"], 1);
	let (status, photo) = upload_described(
		&app,
		&token,
		&thread,
		"street.png",
		PNG,
		"A red car parked by the shop",
	)
	.await;
	assert_eq!(status, 200, "{photo}");
	assert_eq!(photo["description"], "A red car parked by the shop");
	let (status, body) = common::post(&app, &token, &format!("/api/threads/{thread}/channel-messages"), json!({"content":"Photo from this morning", "idempotency_key":Uuid::new_v4(), "attachment_ids":[photo["id"]]})).await;
	assert_eq!(status, 200, "{body}");
	let photo_id = photo["id"].as_str().unwrap().to_owned();
	// An unrelated image, so the description is what finds the photo.
	let (status, soup) = upload_described(
		&app,
		&token,
		&thread,
		"soup.png",
		PNG,
		"A bowl of soup on a table",
	)
	.await;
	assert_eq!(status, 200, "{soup}");
	let (status, body) = common::post(
		&app,
		&token,
		&format!("/api/threads/{thread}/channel-messages"),
		json!({"content":"Lunch", "idempotency_key":Uuid::new_v4(), "attachment_ids":[soup["id"]]}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let messages = message_history(&app, &token, &thread).await;
	assert_eq!(
		with_content(&messages, "Photo from this morning")[0]["attachments"][0]["index_state"],
		"pending"
	);
	aidash_server::semantic::worker::sweep(&f.store)
		.await
		.unwrap();
	let messages = message_history(&app, &token, &thread).await;
	let posted = with_content(&messages, "Photo from this morning")[0].clone();
	assert_eq!(
		posted["attachments"][0]["index_state"], "indexed",
		"{posted}"
	);
	let message_id = posted["message"]["id"].clone();

	// Act: the Agent searches by words, then tries the image as a query before
	// and after it selected the image for its own inference.
	let found = run_tool(
		&f,
		run.id,
		1,
		"thread_search",
		json!({"query":"a vehicle on the street"}),
	)
	.await;
	let early = run_tool(&f, run.id, 2, "thread_search", json!({"image":{"attachment_id":photo_id,"message_id":message_id,"expected_digest":aidash_domain::semantic::indexing::content_digest_bytes(PNG)}})).await;
	let opened = run_tool(
		&f,
		run.id,
		3,
		"thread_read",
		json!({"kind":"attachment","id":photo_id,"representation":"model_input"}),
	)
	.await;
	let before = attachment_search_requests.0.lock().unwrap().len();
	let worker = Harness {
		federation: f.clone(),
	};
	for _ in 0..10 {
		worker.worker_once().await.unwrap();
		if attachment_search_requests.0.lock().unwrap().len() > before {
			break;
		}
	}
	let inference = attachment_search_requests.0.lock().unwrap()[before..].to_vec();
	let later = run_tool(
		&f,
		run.id,
		4,
		"thread_search",
		json!({"image":opened["selection"]}),
	)
	.await;

	// Assert: the match points at the message and attachment with its words,
	// never the image; an unseen image is refused; the opened one reaches the
	// next inference and may then be a query.
	let matched = &found["matches"][0];
	assert_eq!(
		matched["metadata"]["attachment_id"],
		json!(photo_id),
		"{found}"
	);
	assert_eq!(matched["metadata"]["message_id"], message_id, "{found}");
	let ranked: Vec<&Value> = found["matches"]
		.as_array()
		.unwrap()
		.iter()
		.map(|item| &item["metadata"]["attachment_id"])
		.collect();
	assert_eq!(ranked, vec![&json!(photo_id), &soup["id"]], "{found}");
	assert!(
		found["matches"][0]["score"].as_f64() > found["matches"][1]["score"].as_f64(),
		"{found}"
	);
	assert_eq!(
		matched["metadata"]["message_text"],
		"Photo from this morning"
	);
	assert_eq!(
		matched["metadata"]["description"],
		"A red car parked by the shop"
	);
	let encoded = base64::engine::general_purpose::STANDARD.encode(PNG);
	assert!(!found.to_string().contains(&encoded), "{found}");
	assert!(
		early.get("matches").is_none(),
		"an unseen image must be refused: {early}"
	);
	assert!(
		early
			.to_string()
			.contains(aidash_application::semantic::retrieval::ATTACHMENT_NOT_SEEN),
		"the refusal names the missing selection: {early}"
	);
	assert_eq!(
		opened["selection"]["attachment_id"],
		json!(photo_id),
		"{opened}"
	);
	assert!(!inference.is_empty(), "no inference followed the selection");
	assert!(
		inference[0].to_string().contains(&encoded),
		"the next inference carries the selected image"
	);
	assert!(
		later["matches"].as_array().is_some_and(|matches| matches
			.iter()
			.any(|item| item["metadata"]["attachment_id"] == json!(photo_id))),
		"{later}"
	);
	cleanup(f, &url, &schema).await;
}

async fn upload_described(
	app: &common::TestApplication,
	token: &str,
	thread: &str,
	name: &str,
	bytes: &[u8],
	description: &str,
) -> (u16, Value) {
	let (status, uploaded) = upload_response(app, token, thread, name, "image/png", bytes).await;
	if status != 200 {
		return (status, uploaded);
	}
	let id = uploaded["id"].as_str().unwrap();
	common::request(
		app,
		token,
		"PUT",
		&format!("/api/threads/{thread}/attachments/{id}/description"),
		json!({"description":description}),
	)
	.await
}
