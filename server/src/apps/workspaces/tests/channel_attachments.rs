//! HTTP regressions using Reinhardt server, API client, DI and database fixtures.
use crate::channel_fixtures::{ScopedChannel, client_for, request, scoped_channel};
use crate::endpoint::{EndpointFixture, endpoint};
use serde_json::{Value, json};
use uuid::Uuid;

#[path = "../../execution/tests/support/statements.rs"]
mod statements;
#[path = "../../execution/tests/support/tus.rs"]
mod tus;

pub(crate) async fn tus_upload(
	app: &EndpointFixture,
	token: &str,
	filename: &str,
	media_type: &str,
	bytes: &[u8],
) -> String {
	let client = client_for(&app.server.url, token).await;
	tus::tus_upload(&client, filename, media_type, bytes).await
}

/// Attaches a finished upload to the Thread.
async fn attach(
	app: &EndpointFixture,
	token: &str,
	thread: &str,
	upload_id: &str,
	description: Option<&str>,
) -> (u16, Value) {
	request(
		app,
		token,
		"POST",
		&format!("/api/threads/{thread}/attachments"),
		json!({"upload_id": upload_id, "description": description}),
	)
	.await
}

/// Uploads `bytes` as `evidence.txt` and attaches them to the Thread.
async fn upload(app: &EndpointFixture, token: &str, thread: &str, bytes: &[u8]) -> (u16, Value) {
	let upload_id = tus_upload(app, token, "evidence.txt", "text/plain", bytes).await;
	attach(app, token, thread, &upload_id, None).await
}

/// Local blob store file holding an attachment object's content-addressed bytes.
async fn object_blob(app: &EndpointFixture, object_id: Uuid) -> std::path::PathBuf {
	let (tenant, digest): (String, String) =
		sqlx::query_as("SELECT tenant, digest FROM core_objects WHERE id = $1")
			.bind(object_id)
			.fetch_one(app.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
	// The upload stored the bytes at one generation (ADR 0255 §1a).
	let generations = app
		.runtime
		.store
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
		.join(&digest);
	std::fs::read_dir(&generations)
		.into_iter()
		.flatten()
		.flatten()
		.map(|entry| entry.path())
		.next()
		.unwrap_or(generations)
}

#[rstest::rstest]
#[tokio::test]
async fn attachment_upload_is_idempotent_and_download_requires_current_message_access(
	#[future] scoped_channel: ScopedChannel,
) {
	let ScopedChannel {
		app,
		mut policy,
		token: alice,
		thread,
	} = Box::pin(scoped_channel).await;
	let deployment_administrator =
		crate::endpoint::administrator_token(&app.runtime.store.pool).await;
	let upload_id = tus_upload(
		&app,
		&alice,
		"evidence.txt",
		"text/plain",
		b"Source evidence",
	)
	.await;
	let (status, file) = attach(&app, &alice, &thread, &upload_id, None).await;
	assert_eq!(status, 200, "{file}");
	// Taking the same upload again answers with the same attachment.
	let (status, replay) = attach(&app, &alice, &thread, &upload_id, None).await;
	assert_eq!(status, 200, "{replay}");
	assert_eq!(file["id"], replay["id"]);
	assert_eq!(
		attach(&app, &alice, &thread, &Uuid::new_v4().to_string(), None)
			.await
			.0,
		404,
		"an upload nobody started"
	);
	let attachment = file["id"].as_str().unwrap();
	let message_key = Uuid::new_v4();
	let message_path = format!("/api/threads/{thread}/channel-messages");
	policy["subjects"]["bob"] = json!({"kind":"user"});
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"bob-post-only", "effect":"deny", "subjects":{"ids":["bob"]},
		"actions":["thread.read","message.read"],
		"resources":{"kinds":["thread","message"]}
	}));
	let (status, changed) = request(
		&app,
		&deployment_administrator,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":1,"bundle":policy.clone()}),
	)
	.await;
	assert_eq!(status, 200, "{changed}");
	// A Deployment Administrator holds no Tenant authority: the shared bearer is
	// refused on Tenant credentials, and Bob's first credential comes from the host (#484).
	let (refused, body) = request(
		&app,
		&deployment_administrator,
		"POST",
		"/api/authorization/acme/credentials",
		json!({"subject":"bob"}),
	)
	.await;
	assert_eq!(refused, 403, "{body}");
	let bob = &crate::endpoint::subject_credential(&app.runtime.store, "acme", "bob").await;
	let (status, foreign) = request(
		&app,
		bob,
		"POST",
		&message_path,
		json!({"content":"Borrowed upload", "idempotency_key":Uuid::new_v4(),
			"attachment_ids":[attachment]}),
	)
	.await;
	assert_eq!(status, 404, "{foreign}");
	let (status, posted) = request(
		&app,
		bob,
		"POST",
		&message_path,
		json!({"content":"Post-only note", "idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 200, "{posted}");
	assert_eq!(
		request(
			&app,
			bob,
			"GET",
			&format!("/api/threads/{thread}/message-history"),
			Value::Null
		)
		.await
		.0,
		404
	);
	let body = json!({
		"content":"Review this source",
		"idempotency_key":message_key, "attachment_ids":[attachment]
	});
	let (status, message) = request(&app, &alice, "POST", &message_path, body.clone()).await;
	assert_eq!(status, 200, "{message}");
	assert_eq!(message["attachments"][0]["filename"], "evidence.txt");
	assert_eq!(message["attachments"][0]["size_bytes"], 15);
	let (status, replay) = request(&app, &alice, "POST", &message_path, body).await;
	assert_eq!(status, 200, "{replay}");
	assert_eq!(message["message"]["id"], replay["message"]["id"]);
	policy["policies"]
		.as_array_mut()
		.unwrap()
		.iter_mut()
		.find(|rule| rule["id"] == "bob-post-only")
		.unwrap()["actions"] = json!(["message.read"]);
	let (status, changed) = request(
		&app,
		&deployment_administrator,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":2,"bundle":policy.clone()}),
	)
	.await;
	assert_eq!(status, 200, "{changed}");
	let (status, posted_without_message_read) = request(
		&app,
		bob,
		"POST",
		&message_path,
		json!({"content":"Read-only thread post", "idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 200, "{posted_without_message_read}");
	let download = format!("/api/threads/{thread}/attachments/{attachment}");
	let alice_client = client_for(&app.server.url, &alice).await;
	let response = alice_client.get(&download).await.unwrap();
	assert_eq!(response.status_code(), 200, "{}", response.text());
	assert_eq!(response.header("x-content-type-options"), Some("nosniff"));
	assert!(
		response
			.header("content-disposition")
			.unwrap()
			.starts_with("attachment;")
	);
	assert_eq!(response.body().as_ref(), b"Source evidence");
	// New uploads persist an immutable object and never retain inline bytes.
	let attachment_id: Uuid = attachment.parse().unwrap();
	let (object_id, inline): (Uuid, Option<Vec<u8>>) =
		sqlx::query_as("SELECT object_id, content FROM channel_attachments WHERE id = $1")
			.bind(attachment_id)
			.fetch_one(app.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
	assert!(inline.is_none());
	let object_path = object_blob(&app, object_id).await;
	assert_eq!(
		tokio::fs::read(&object_path).await.unwrap(),
		b"Source evidence"
	);
	// Blobs are verified when written and not re-hashed on every read (#697),
	// so a read refuses bytes whose size no longer matches the object.
	tokio::fs::write(&object_path, b"Tampered").await.unwrap();
	assert_ne!(
		alice_client.get(&download).await.unwrap().status_code(),
		200
	);
	tokio::fs::write(&object_path, b"Source evidence")
		.await
		.unwrap();

	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"hide-file-message", "effect":"deny", "subjects":{"any":true},
		"actions":["message.read"],
		"resources":{"kinds":["message"],"ids":[message["message"]["id"]]}
	}));
	let changed = request(
		&app,
		&deployment_administrator,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":3,"bundle":policy}),
	)
	.await;
	assert_eq!(changed.0, 200);
	assert_eq!(
		request(&app, &alice, "GET", &download, Value::Null).await.0,
		404
	);
}

#[rstest::rstest]
#[tokio::test]
async fn attachments_cannot_be_rebound_or_linked_from_another_channel(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let token = crate::endpoint::tenant_token(&app.runtime.store, "acme").await;
	let client = client_for(&app.server.url, &token).await;
	let a = crate::endpoint::node_thread(&client, "acme", "A").await;
	let b = crate::endpoint::node_thread(&client, "acme", "B").await;
	let a = a["id"].as_str().unwrap();
	let b = b["id"].as_str().unwrap();
	let (status, file) = upload(&app, &token, a, b"one").await;
	assert_eq!(status, 200, "{file}");
	let attachment = file["id"].as_str().unwrap();
	let body = |key| json!({"content":"File", "idempotency_key":key,"attachment_ids":[attachment]});
	let other = request(
		&app,
		&token,
		"POST",
		&format!("/api/threads/{b}/channel-messages"),
		body(Uuid::new_v4()),
	)
	.await;
	assert_eq!(other.0, 404);
	let path = format!("/api/threads/{a}/channel-messages");
	assert_eq!(
		request(&app, &token, "POST", &path, body(Uuid::new_v4()))
			.await
			.0,
		200
	);
	assert_eq!(
		request(&app, &token, "POST", &path, body(Uuid::new_v4()))
			.await
			.0,
		409
	);
	let (status, _) = upload(&app, &token, a, b"").await;
	assert_eq!(status, 400);
}

#[rstest::rstest]
#[tokio::test]
async fn media_only_channel_message_preserves_attachment_order_and_retry_identity(
	#[future] endpoint: EndpointFixture,
) {
	let app = Box::pin(endpoint).await;
	let f = app.runtime.clone();
	let token = crate::endpoint::tenant_token(&f.store, "acme").await;

	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let thread = f
		.store
		.create_thread(&scope, "alice", "Media")
		.await
		.unwrap()
		.id
		.to_string();
	let thread = thread.as_str();
	let (_, first) = upload(&app, &token, thread, b"first").await;
	let (_, second) = upload(&app, &token, thread, b"second").await;
	let mut ids = [
		second["id"].as_str().unwrap(),
		first["id"].as_str().unwrap(),
	];
	ids.sort_unstable();
	ids.reverse();
	let path = format!("/api/threads/{thread}/channel-messages");
	let key = Uuid::new_v4();
	let body = json!({"content":"","idempotency_key":key,"attachment_ids":ids});
	// Keep the initial post on the recorder's task through the same production router.
	let client = reinhardt::test::APIClient::from_handler(app.router.clone());
	client.cleanup().await;
	let post = client
		.request(http::Method::POST, &path)
		.header("Authorization", format!("Bearer {token}"))
		.json(&body);
	let (response, sql) = statements::recorded(post.send()).await;
	let (status, posted) = crate::channel_fixtures::decoded(response.unwrap());
	assert_eq!(status, 200, "{posted}");
	assert_eq!(
		sql.iter()
			.filter(|s| s.contains("channel_message_context"))
			.count(),
		1,
		"a new post should write its attachment digest without reading it back"
	);
	assert_eq!(posted["attachments"][0]["id"], ids[0]);
	assert_eq!(posted["attachments"][1]["id"], ids[1]);
	let (status, replay) = request(&app, &token, "POST", &path, body).await;
	assert_eq!(status, 200, "{replay}");
	assert_eq!(replay["message"]["id"], posted["message"]["id"]);
	let (status, _) = request(
		&app,
		&token,
		"POST",
		&path,
		json!({"content":"","idempotency_key":key,"attachment_ids":[ids[1],ids[0]]}),
	)
	.await;
	assert_eq!(status, 409);
	let (status, history) = request(
		&app,
		&token,
		"GET",
		&format!("/api/threads/{thread}/message-history"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{history}");
	let saved = history["messages"]
		.as_array()
		.unwrap()
		.iter()
		.find(|item| item["message"]["id"] == posted["message"]["id"])
		.unwrap();
	assert_eq!(saved["attachments"][0]["id"], ids[0]);
	assert_eq!(saved["attachments"][1]["id"], ids[1]);
	// A pre-upgrade message has a sorted digest and all migrated positions at
	// zero. Its original unsorted submission must remain replayable.
	let message_id: Uuid = posted["message"]["id"].as_str().unwrap().parse().unwrap();
	let mut canonical = ids;
	canonical.sort_unstable();
	let legacy_digest = format!("{:x}", Sha256::digest(canonical.join("\n").as_bytes()));
	{
		let query_bind_1 = message_id;
		let query_bind_2 = legacy_digest;
		sqlx::query(
			&Query::update()
				.table(Alias::new("channel_message_context"))
				.value_expr(
					Alias::new("attachment_digest"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_2.to_owned()).into()],
					),
				)
				.and_where(
					reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("message_id"))).eq(
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						),
					),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	{
		let query_bind_1 = message_id;
		sqlx::query(
			&Query::update()
				.table(Alias::new("channel_attachments"))
				.value_expr(Alias::new("position"), Expr::cust("0"))
				.and_where(
					reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("message_id"))).eq(
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						),
					),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let (status, replay) = request(
		&app,
		&token,
		"POST",
		&path,
		json!({"content":"","idempotency_key":key,"attachment_ids":ids}),
	)
	.await;
	assert_eq!(status, 200, "{replay}");
	assert_eq!(replay["message"]["id"], posted["message"]["id"]);
}

use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use sha2::{Digest, Sha256};

use reinhardt::query::SimpleExpr;

#[rstest::rstest]
#[tokio::test]
async fn attachment_upload_accepts_a_file_larger_than_one_part(
	#[future] scoped_channel: ScopedChannel,
) {
	// Arrange: past the former 8 MiB cap (#1168 decision 12), in two parts.
	let ScopedChannel {
		app, token, thread, ..
	} = Box::pin(scoped_channel).await;
	let bytes = vec![b'x'; 9 * 1024 * 1024];
	// Act
	let (status, body) = upload(&app, &token, &thread, &bytes).await;
	// Assert
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["size_bytes"], 9 * 1024 * 1024);
}

#[rstest::rstest]
#[tokio::test]
async fn startup_backfills_legacy_bytes_and_replay_keeps_the_same_object(
	#[future] scoped_channel: ScopedChannel,
) {
	let ScopedChannel {
		app, token, thread, ..
	} = Box::pin(scoped_channel).await;
	let (status, uploaded) = upload(&app, &token, &thread, b"legacy bytes").await;
	assert_eq!(status, 200, "{uploaded}");
	let id: Uuid = uploaded["id"].as_str().unwrap().parse().unwrap();
	// Restore the row to its pre-upgrade representation before restarting.
	sqlx::query("UPDATE channel_attachments SET content = $1, object_id = NULL WHERE id = $2")
		.bind(b"legacy bytes".as_slice())
		.bind(id)
		.execute(app.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	let mut settings = crate::endpoint::settings_for(&app.database.url);
	settings.deployment.id = app.runtime.config.deployment.to_string();
	let start = || async {
		let context =
			reinhardt::InjectionContext::builder(reinhardt::SingletonScope::new()).build();
		aidash_server::bootstrap::initialize(&context, &settings, app.database.connection.clone())
			.await
			.unwrap();
	};
	start().await;
	let (first, inline): (Uuid, Option<Vec<u8>>) =
		sqlx::query_as("SELECT object_id, content FROM channel_attachments WHERE id = $1")
			.bind(id)
			.fetch_one(app.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
	assert!(inline.is_none());
	let path = object_blob(&app, first).await;
	assert_eq!(tokio::fs::read(path).await.unwrap(), b"legacy bytes");
	start().await;
	let (second,): (Uuid,) =
		sqlx::query_as("SELECT object_id FROM channel_attachments WHERE id = $1")
			.bind(id)
			.fetch_one(app.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(first, second);

	// A corrupt legacy digest fails startup without deleting its original bytes.
	let (status, corrupt) = upload(&app, &token, &thread, b"legacy bad").await;
	assert_eq!(status, 200, "{corrupt}");
	let corrupt_id: Uuid = corrupt["id"].as_str().unwrap().parse().unwrap();
	sqlx::query(
		"UPDATE channel_attachments SET content = $1, object_id = NULL, sha256 = $2 WHERE id = $3",
	)
	.bind(b"legacy bad".as_slice())
	.bind("0".repeat(64))
	.bind(corrupt_id)
	.execute(app.runtime.store.pool.fixture_driver())
	.await
	.unwrap();
	let context = reinhardt::InjectionContext::builder(reinhardt::SingletonScope::new()).build();
	assert!(
		aidash_server::bootstrap::initialize(&context, &settings, app.database.connection.clone())
			.await
			.is_err()
	);
	let (object, original): (Option<Uuid>, Vec<u8>) =
		sqlx::query_as("SELECT object_id, content FROM channel_attachments WHERE id = $1")
			.bind(corrupt_id)
			.fetch_one(app.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
	assert!(object.is_none());
	assert_eq!(original, b"legacy bad");
}

#[rstest::rstest]
#[tokio::test]
async fn deleting_a_thread_reclaims_its_attachment_object(#[future] scoped_channel: ScopedChannel) {
	let ScopedChannel {
		app, token, thread, ..
	} = Box::pin(scoped_channel).await;
	let (status, file) = upload(&app, &token, &thread, b"delete me").await;
	assert_eq!(status, 200, "{file}");
	let id: Uuid = file["id"].as_str().unwrap().parse().unwrap();
	let (object_id,): (Uuid,) =
		sqlx::query_as("SELECT object_id FROM channel_attachments WHERE id = $1")
			.bind(id)
			.fetch_one(app.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
	let path = object_blob(&app, object_id).await;
	assert!(path.exists());
	let (status, message) = request(
		&app,
		&token,
		"POST",
		&format!("/api/threads/{thread}/channel-messages"),
		json!({"content":"root", "idempotency_key":Uuid::new_v4(), "attachment_ids":[id]}),
	)
	.await;
	assert_eq!(status, 200, "{message}");
	let (status, deleted) = request(
		&app,
		&token,
		"POST",
		&format!("/api/threads/{thread}/delete"),
		json!({"idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 200, "{deleted}");
	let (stop, rx) = tokio::sync::watch::channel(false);
	let worker = tokio::spawn(aidash_server::capabilities::reclamation::run(
		app.runtime.store.clone(),
		rx,
	));
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
	while path.exists() {
		assert!(
			tokio::time::Instant::now() < deadline,
			"attachment object was not reclaimed"
		);
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	}
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	let (remaining,): (i64,) = sqlx::query_as("SELECT count(*) FROM core_objects WHERE id = $1")
		.bind(object_id)
		.fetch_one(app.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(remaining, 0);
}

#[rstest::rstest]
#[tokio::test]
async fn media_upload_validates_decoded_content_and_records_measurements(
	#[future] scoped_channel: ScopedChannel,
) {
	let ScopedChannel {
		app, token, thread, ..
	} = Box::pin(scoped_channel).await;
	async fn send(
		app: &EndpointFixture,
		token: &str,
		thread: &str,
		mime: &str,
		bytes: &[u8],
	) -> (u16, Value) {
		let upload_id = tus_upload(app, token, "sample", mime, bytes).await;
		attach(app, token, thread, &upload_id, None).await
	}
	let png = include_bytes!("../../execution/tests/support/media/pixel.png");
	let (status, body) = send(&app, &token, &thread, "image/png", png).await;
	assert_eq!(status, 200, "{body}");
	let id: Uuid = body["id"].as_str().unwrap().parse().unwrap();
	let dimensions: (Option<i32>, Option<i32>, Option<i64>) =
		sqlx::query_as("SELECT width, height, duration_ms FROM channel_attachments WHERE id = $1")
			.bind(id)
			.fetch_one(app.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(dimensions, (Some(1), Some(1), None));
	let wav = include_bytes!("../../execution/tests/support/media/one-second.wav");
	let (status, body) = send(&app, &token, &thread, "audio/wav", wav).await;
	assert_eq!(status, 200, "{body}");
	let id: Uuid = body["id"].as_str().unwrap().parse().unwrap();
	let (duration,): (Option<i64>,) =
		sqlx::query_as("SELECT duration_ms FROM channel_attachments WHERE id = $1")
			.bind(id)
			.fetch_one(app.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(duration, Some(1000));
	let mut too_long = wav.to_vec();
	too_long.resize(44 + 8_000 * 601, 128);
	let total = too_long.len() as u32;
	too_long[4..8].copy_from_slice(&(total - 8).to_le_bytes());
	too_long[40..44].copy_from_slice(&(total - 44).to_le_bytes());
	let (status, refusal) = send(&app, &token, &thread, "audio/wav", &too_long).await;
	assert_eq!(status, 400);
	assert_eq!(refusal["error"], "MEDIA_TOO_LARGE");

	let (status, refusal) = send(
		&app,
		&token,
		&thread,
		"image/png",
		b"\x89PNG\r\n\x1a\nbroken",
	)
	.await;
	assert_eq!(status, 400);
	assert_eq!(refusal["error"], "MEDIA_UNDECODABLE");
	let oversized = include_bytes!("../../execution/tests/support/media/oversized.png");
	let (status, refusal) = send(&app, &token, &thread, "image/png", oversized).await;
	assert_eq!(status, 400);
	assert_eq!(refusal["error"], "MEDIA_TOO_LARGE");
	let (status, refusal) = send(
		&app,
		&token,
		&thread,
		"audio/wav",
		b"RIFF\0\0\0\0WAVEbroken",
	)
	.await;
	assert_eq!(status, 400);
	assert_eq!(refusal["error"], "MEDIA_UNDECODABLE");
}

/// Compressed audio is decoded before it is stored: each supported container
/// records its decoded duration, and bytes that do not decode as the declared
/// type are refused without a row (#602).
#[rstest::rstest]
#[tokio::test]
async fn compressed_audio_is_decoded_and_measured_and_mislabelled_media_is_refused(
	#[future] scoped_channel: ScopedChannel,
) {
	// Arrange
	let ScopedChannel {
		app, token, thread, ..
	} = Box::pin(scoped_channel).await;
	let send = async |mime: &str, bytes: &[u8]| {
		let id = tus_upload(&app, &token, "sample", mime, bytes).await;
		attach(&app, &token, &thread, &id, None).await
	};
	macro_rules! fixture {
		($name:literal) => {
			include_bytes!(concat!(
				"../../../../../crates/aidash-integrations/src/media/fixtures/",
				$name
			))
			.as_slice()
		};
	}
	let supported = [
		("audio/mpeg", fixture!("short.mp3")),
		("audio/flac", fixture!("short.flac")),
		("audio/ogg", fixture!("short.ogg")),
		("audio/aac", fixture!("short.aac")),
		("audio/mp4", fixture!("short.m4a")),
		("audio/ogg", fixture!("short-opus.ogg")),
		("audio/webm", fixture!("short-opus.webm")),
	];

	let count = async || -> i64 {
		sqlx::query_scalar("SELECT count(*) FROM channel_attachments")
			.fetch_one(app.runtime.store.pool.fixture_driver())
			.await
			.unwrap()
	};
	let before = count().await;

	// Act
	let mut stored = Vec::new();
	for (mime, bytes) in supported {
		let (status, body) = send(mime, bytes).await;
		assert_eq!(status, 200, "{mime}: {body}");
		stored.push((mime, body["id"].as_str().unwrap().parse::<Uuid>().unwrap()));
	}
	let refused = [
		send("audio/flac", fixture!("short.mp3")).await,
		send("audio/mpeg", b"ID3 but not audio at all").await,
		send("audio/x-unknown", fixture!("short.mp3")).await,
		send(
			"image/jpeg",
			include_bytes!("../../execution/tests/support/media/pixel.png"),
		)
		.await,
		send("image/bmp", b"BM not supported").await,
	];

	// Assert
	for (mime, id) in stored {
		let (duration, width): (Option<i64>, Option<i32>) =
			sqlx::query_as("SELECT duration_ms, width FROM channel_attachments WHERE id = $1")
				.bind(id)
				.fetch_one(app.runtime.store.pool.fixture_driver())
				.await
				.unwrap();
		// The fixtures contain about 100 ms of audio, with codec padding.
		assert!(
			duration.is_some_and(|ms| (80..=160).contains(&ms)),
			"{mime}: {duration:?}"
		);
		assert_eq!(width, None, "{mime}");
	}
	for (status, refusal) in refused {
		assert_eq!(status, 400, "{refusal}");
		assert_eq!(refusal["error"], "MEDIA_UNDECODABLE", "{refusal}");
	}
	assert_eq!(
		count().await - before,
		7,
		"only the decodable uploads are stored"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn startup_grandfathers_legacy_attachments_above_retained_limit(
	#[future] scoped_channel: ScopedChannel,
) {
	let ScopedChannel {
		app, token, thread, ..
	} = Box::pin(scoped_channel).await;
	let (status, uploaded) = upload(&app, &token, &thread, b"original").await;
	assert_eq!(status, 200, "{uploaded}");
	let id: Uuid = uploaded["id"].as_str().unwrap().parse().unwrap();
	let legacy = b"legacy content over quota";
	let digest = aidash_server::capabilities::objects::digest(legacy);
	sqlx::query(
		"UPDATE channel_attachments SET content=$1, object_id=NULL, sha256=$2, size_bytes=$3 WHERE id=$4",
	)
	.bind(legacy.as_slice())
	.bind(&digest)
	.bind(legacy.len() as i64)
	.bind(id)
	.execute(app.runtime.store.pool.fixture_driver())
	.await
	.unwrap();
	// The Tenant is at its storage limit (#1168: a Deployment Administrator sets it).
	let limit = 10_i64 << 30;
	sqlx::query("INSERT INTO core_capacity_limits (tenant, retained_bytes, revision) SELECT tenant, $1, 1 FROM channel_attachments WHERE id=$2")
        .bind(limit).bind(id).execute(app.runtime.store.pool.fixture_driver()).await.unwrap();
	sqlx::query("UPDATE core_quotas SET used_bytes=$1 WHERE tenant=(SELECT tenant FROM channel_attachments WHERE id=$2)")
        .bind(limit).bind(id).execute(app.runtime.store.pool.fixture_driver()).await.unwrap();
	let mut settings = crate::endpoint::settings_for(&app.database.url);
	settings.deployment.id = app.runtime.config.deployment.to_string();
	let context = reinhardt::InjectionContext::builder(reinhardt::SingletonScope::new()).build();
	aidash_server::bootstrap::initialize(&context, &settings, app.database.connection.clone())
		.await
		.expect("existing inline bytes must not prevent startup");
	let (object, inline): (Uuid, Option<Vec<u8>>) =
		sqlx::query_as("SELECT object_id, content FROM channel_attachments WHERE id=$1")
			.bind(id)
			.fetch_one(app.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
	assert!(inline.is_none());
	assert_eq!(
		tokio::fs::read(object_blob(&app, object).await)
			.await
			.unwrap(),
		legacy
	);
	let charged: i64 = sqlx::query_scalar("SELECT used_bytes FROM core_quotas WHERE tenant=(SELECT tenant FROM channel_attachments WHERE id=$1)")
        .bind(id).fetch_one(app.runtime.store.pool.fixture_driver()).await.unwrap();
	assert_eq!(charged, limit + legacy.len() as i64);
}

#[rstest::rstest]
#[tokio::test]
async fn metered_storage_counts_stored_attachments_once_and_inline_bytes_separately(
	#[future] scoped_channel: ScopedChannel,
) {
	let ScopedChannel {
		app, token, thread, ..
	} = Box::pin(scoped_channel).await;
	let thread_id = Uuid::parse_str(&thread).unwrap();
	let tenant: String = sqlx::query_scalar("SELECT tenant FROM threads WHERE id=$1")
		.bind(thread_id)
		.fetch_one(app.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	async fn sampled(app: &crate::endpoint::EndpointFixture, tenant: &str) -> u64 {
		aidash_server::database::test_root(async |outside| {
			aidash_server::apps::execution::services::storage_usage::samples(
				outside,
				&app.runtime.store,
				chrono::Utc::now(),
			)
			.await
		})
		.await
		.unwrap()
		.into_iter()
		.find(|s| s.tenant == tenant)
		.unwrap()
		.bytes
	}
	let before = sampled(&app, &tenant).await;
	let bytes = b"stored and metered";
	let (status, uploaded) = upload(&app, &token, &thread, bytes).await;
	assert_eq!(status, 200, "{uploaded}");
	assert_eq!(sampled(&app, &tenant).await, before + bytes.len() as u64);
	let id: Uuid = uploaded["id"].as_str().unwrap().parse().unwrap();
	let inline = b"inline";
	sqlx::query("INSERT INTO channel_attachments (id,tenant,thread_id,uploaded_by,idempotency_key,filename,media_type,sha256,size_bytes,content) SELECT $1,tenant,thread_id,uploaded_by,$2,'inline','text/plain',$3,$4,$5 FROM channel_attachments WHERE id=$6")
        .bind(Uuid::new_v4()).bind(Uuid::new_v4())
        .bind(aidash_server::capabilities::objects::digest(inline)).bind(inline.len() as i64)
        .bind(inline.as_slice()).bind(id).execute(app.runtime.store.pool.fixture_driver()).await.unwrap();
	assert_eq!(
		sampled(&app, &tenant).await,
		before + bytes.len() as u64 + inline.len() as u64
	);
}

/// The index entry of a posted image, as (state, last_error, revision, deleted).
async fn image_entry(
	app: &EndpointFixture,
	attachment: &str,
) -> Option<(String, Option<String>, i64, bool)> {
	sqlx::query_as(
		"SELECT state, last_error, revision, deleted FROM semantic_entries WHERE key = $1",
	)
	.bind(format!("attachment-image:{attachment}"))
	.fetch_optional(app.runtime.store.pool.fixture_driver())
	.await
	.unwrap()
}

/// Upload a PNG and, if given, describe it through the JSON endpoint before
/// it is posted, as the dashboard does.
async fn upload_image(
	app: &EndpointFixture,
	token: &str,
	thread: &str,
	description: Option<&str>,
) -> (u16, Value) {
	let png = include_bytes!("../../execution/tests/support/media/pixel.png");
	let upload_id = tus_upload(app, token, "photo.png", "image/png", png).await;
	let (status, uploaded) = attach(app, token, thread, &upload_id, None).await;
	match description {
		Some(text) if status == 200 => {
			let id = uploaded["id"].as_str().unwrap();
			request(
				app,
				token,
				"PUT",
				&format!("/api/threads/{thread}/attachments/{id}/description"),
				json!({"description":text}),
			)
			.await
		}
		_ => (status, uploaded),
	}
}

#[rstest::rstest]
#[tokio::test]
async fn posted_images_enter_the_index_with_the_description_only_their_writer_edits(
	#[future] scoped_channel: ScopedChannel,
) {
	// Arrange: an image posted before the Thread had an index, and a second
	// person who may read and post but did not post the image.
	let ScopedChannel {
		app,
		mut policy,
		token: alice,
		thread,
	} = Box::pin(scoped_channel).await;
	let message_path = format!("/api/threads/{thread}/channel-messages");
	let (status, early) = upload_image(&app, &alice, &thread, Some("A red bicycle")).await;
	assert_eq!(status, 200, "{early}");
	assert_eq!(early["description"], "A red bicycle");
	let (status, first) = request(&app, &alice, "POST", &message_path,
		json!({"content":"Before the index", "idempotency_key":Uuid::new_v4(), "attachment_ids":[early["id"]]})).await;
	assert_eq!(status, 200, "{first}");
	let early_id = early["id"].as_str().unwrap();
	assert!(image_entry(&app, early_id).await.is_none());
	policy["subjects"]["bob"] = json!({"kind":"user"});
	let (status, changed) = request(
		&app,
		&crate::endpoint::administrator_token(&app.runtime.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":1,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{changed}");
	let bob = crate::endpoint::subject_credential(&app.runtime.store, "acme", "bob").await;

	// Act: configure a text-only index, post a second image, and index both.
	// Over HTTP an index takes the Tenant's embedding; pin a text-only model
	// through the service, as the semantic tests do.
	let spec = json!({"embedding":{"provider":"openai_compatible","endpoint":"http://localhost:9","model":"fixture","model_version":"1","dimensions":8},
		"vector":{"provider":"postgres","endpoint":"local","credential_env":null},"enabled":true,"auto_context":false,
		"max_sources":10,"max_results":5,"max_result_tokens":128,"max_input_bytes":256});
	let actor = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: app.runtime.store.pool.clone(),
		}
		.authenticate(outside, &alice)
		.await
	})
	.await
	.unwrap();
	let index =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::semantic::service::configure(
				outside,
				&app.runtime.store,
				&actor,
				thread.parse().unwrap(),
				serde_json::from_value(json!({"expected_revision":0,"spec":spec})).unwrap(),
			)
			.await
		}))
		.await;
	assert!(index.is_ok(), "{index:?}");
	let backfilled = image_entry(&app, early_id).await;
	let (status, late) = upload_image(&app, &alice, &thread, None).await;
	assert_eq!(status, 200, "{late}");
	let (status, second) = request(&app, &alice, "POST", &message_path,
		json!({"content":"After the index", "idempotency_key":Uuid::new_v4(), "attachment_ids":[late["id"]]})).await;
	assert_eq!(status, 200, "{second}");
	let late_id = late["id"].as_str().unwrap();
	let posted = image_entry(&app, late_id).await;
	aidash_server::semantic::worker::sweep(&app.runtime.store)
		.await
		.unwrap();
	let (_, history) = request(
		&app,
		&alice,
		"GET",
		&format!("/api/threads/{thread}/message-history"),
		Value::Null,
	)
	.await;
	let description_path = format!("/api/threads/{thread}/attachments/{late_id}/description");
	let (foreign_status, _) = request(
		&app,
		&bob,
		"PUT",
		&description_path,
		json!({"description":"Not mine"}),
	)
	.await;
	let (own_status, described) = request(
		&app,
		&alice,
		"PUT",
		&description_path,
		json!({"description":"A blue door"}),
	)
	.await;
	let redescribed = image_entry(&app, late_id).await;

	// Assert
	assert_eq!(backfilled.map(|entry| entry.0), Some("PENDING".to_owned()));
	assert_eq!(posted.map(|entry| entry.0), Some("PENDING".to_owned()));
	let listed: Vec<&Value> = history["messages"]
		.as_array()
		.unwrap()
		.iter()
		.flat_map(|message| message["attachments"].as_array().unwrap())
		.collect();
	assert_eq!(listed.len(), 2, "{history}");
	for attachment in &listed {
		assert_eq!(attachment["index_state"], "unsupported", "{history}");
	}
	assert_eq!(
		image_entry(&app, early_id).await.unwrap().1.as_deref(),
		Some("modality")
	);
	assert_eq!(foreign_status, 403);
	assert_eq!(own_status, 200, "{described}");
	assert_eq!(described["description"], "A blue door");
	let redescribed = redescribed.unwrap();
	assert_eq!(
		redescribed.0, "PENDING",
		"an edited description is indexed again"
	);
	assert_eq!(redescribed.2, 2);
}

#[rstest::rstest]
#[tokio::test]
async fn an_image_leaves_the_index_with_its_thread(#[future] scoped_channel: ScopedChannel) {
	// Arrange
	let ScopedChannel {
		app, token, thread, ..
	} = Box::pin(scoped_channel).await;
	let spec = json!({"vector":{"provider":"postgres","endpoint":"local","credential_env":null},"enabled":true,"auto_context":false,
		"max_sources":10,"max_results":5,"max_result_tokens":128,"max_input_bytes":256});
	let (status, index) = request(
		&app,
		&token,
		"POST",
		&format!("/api/threads/{thread}/semantic/index"),
		json!({"expected_revision":0,"spec":spec}),
	)
	.await;
	assert_eq!(status, 200, "{index}");
	let (status, image) = upload_image(&app, &token, &thread, Some("A harbour at dusk")).await;
	assert_eq!(status, 200, "{image}");
	let (status, message) = request(
		&app,
		&token,
		"POST",
		&format!("/api/threads/{thread}/channel-messages"),
		json!({"content":"root", "idempotency_key":Uuid::new_v4(), "attachment_ids":[image["id"]]}),
	)
	.await;
	assert_eq!(status, 200, "{message}");
	let id = image["id"].as_str().unwrap();
	assert_eq!(
		image_entry(&app, id).await.map(|entry| entry.3),
		Some(false)
	);

	// Act
	let (status, deleted) = request(
		&app,
		&token,
		"POST",
		&format!("/api/threads/{thread}/delete"),
		json!({"idempotency_key":Uuid::new_v4()}),
	)
	.await;

	// Assert
	assert_eq!(status, 200, "{deleted}");
	let entry = image_entry(&app, id).await.unwrap();
	assert_eq!((entry.0.as_str(), entry.3), ("DELETED", true));
}

#[rstest::rstest]
#[tokio::test]
async fn only_an_image_takes_a_description(#[future] scoped_channel: ScopedChannel) {
	// Arrange
	let ScopedChannel {
		app, token, thread, ..
	} = Box::pin(scoped_channel).await;
	let (status, notes) = upload(&app, &token, &thread, b"plain notes").await;
	assert_eq!(status, 200, "{notes}");
	let described = tus_upload(&app, &token, "notes.txt", "text/plain", b"described notes").await;

	// Act
	let (text_status, text_refusal) = request(
		&app,
		&token,
		"PUT",
		&format!(
			"/api/threads/{thread}/attachments/{}/description",
			notes["id"].as_str().unwrap()
		),
		json!({"description":"Notes"}),
	)
	.await;
	let (body_status, body_refusal) =
		attach(&app, &token, &thread, &described, Some("Words")).await;
	let (long_status, long_refusal) =
		upload_image(&app, &token, &thread, Some(&"画".repeat(2001))).await;
	let (full_status, full) = upload_image(&app, &token, &thread, Some(&"画".repeat(2000))).await;

	// Assert: only an image is described, and the limit is 2,000 characters
	// however many bytes they take.
	assert_eq!(text_status, 400, "{text_refusal}");
	assert_eq!(body_status, 400, "{body_refusal}");
	assert_eq!(long_status, 400, "{long_refusal}");
	assert_eq!(full_status, 200, "{full}");
}

async fn post_image(app: &EndpointFixture, token: &str, thread: &str, content: &str) -> String {
	let (status, image) = upload_image(app, token, thread, None).await;
	assert_eq!(status, 200, "{image}");
	let (status, message) = request(
		app,
		token,
		"POST",
		&format!("/api/threads/{thread}/channel-messages"),
		json!({"content":content, "idempotency_key":Uuid::new_v4(), "attachment_ids":[image["id"]]}),
	)
	.await;
	assert_eq!(status, 200, "{message}");
	image["id"].as_str().unwrap().to_owned()
}

#[rstest::rstest]
#[tokio::test]
async fn a_posted_image_over_the_index_byte_limit_is_kept_without_being_embedded(
	#[future] scoped_channel: ScopedChannel,
) {
	let ScopedChannel {
		app, token, thread, ..
	} = Box::pin(scoped_channel).await;
	let provider = reinhardt_test::msw::MockServiceWorker::new();
	provider.start().await;
	app.runtime
		.store
		.keyless
		.permit_origin_of(&provider.url())
		.unwrap();
	let actor = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: app.runtime.store.pool.clone(),
		}
		.authenticate(outside, &token)
		.await
	})
	.await
	.unwrap();
	// Pin an image-capable embedding so only the byte limit can refuse the image.
	let spec = json!({
		"embedding":{"provider":"openai_compatible","endpoint":format!("{}/v1",provider.url()),
			"model":"fixture","model_version":"1","dimensions":8,"inputs":["text","image"]},
		"vector":{"provider":"postgres","endpoint":"local","credential_env":null},
		"enabled":true,"auto_context":false,"max_sources":10,"max_results":5,
		"max_result_tokens":128,"max_input_bytes":256,"max_image_bytes":1
	});
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::semantic::service::configure(
			outside,
			&app.runtime.store,
			&actor,
			thread.parse().unwrap(),
			serde_json::from_value(json!({"expected_revision":0,"spec":spec})).unwrap(),
		)
		.await
	}))
	.await
	.unwrap();

	let attachment = post_image(&app, &token, &thread, "An image above the index limit").await;
	let pending = image_entry(&app, &attachment).await.unwrap();
	assert_eq!(pending.0, "PENDING");
	for _ in 0..2 {
		aidash_server::semantic::worker::sweep(&app.runtime.store)
			.await
			.unwrap();
		assert_eq!(
			image_entry(&app, &attachment).await,
			Some((
				"UNSUPPORTED".to_owned(),
				Some("too_large".to_owned()),
				pending.2,
				false
			)),
		);
	}
	provider.calls_to("/v1/embeddings").assert_not_called();
	let (status, history) = request(
		&app,
		&token,
		"GET",
		&format!("/api/threads/{thread}/message-history"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{history}");
	let retained = history["messages"]
		.as_array()
		.unwrap()
		.iter()
		.flat_map(|message| message["attachments"].as_array().unwrap())
		.find(|image| image["id"] == attachment)
		.unwrap_or_else(|| panic!("{history}"));
	assert_eq!(retained["index_state"], "unsupported");
}

#[rstest::rstest]
#[tokio::test]
async fn posted_images_use_the_image_limit_not_the_text_source_quota(
	#[future] scoped_channel: ScopedChannel,
) {
	// Arrange: room for one text source and one image.
	let ScopedChannel {
		app, token, thread, ..
	} = Box::pin(scoped_channel).await;
	let index_path = format!("/api/threads/{thread}/semantic/index");
	let mut spec = json!({"vector":{"provider":"postgres","endpoint":"local","credential_env":null},"enabled":true,"auto_context":false,
		"max_sources":1,"max_results":5,"max_result_tokens":128,"max_input_bytes":256,"max_images":1});
	let (status, index) = request(
		&app,
		&token,
		"POST",
		&index_path,
		json!({"expected_revision":0,"spec":spec}),
	)
	.await;
	assert_eq!(status, 200, "{index}");
	let first = post_image(&app, &token, &thread, "First").await;
	let second = post_image(&app, &token, &thread, "Second").await;

	// Act: add the one text source, then reconfigure the index.
	let (text_status, text) = request(&app, &token, "POST", &format!("/api/threads/{thread}/semantic/entries"),
		json!({"key":"note","source":{"kind":"memory","text":"A note"},"expected_revision":0,"metadata":{}})).await;
	spec["max_results"] = json!(4);
	let (reconfigured, body) = request(
		&app,
		&token,
		"POST",
		&index_path,
		json!({"expected_revision":1,"spec":spec}),
	)
	.await;

	// Assert: images never counted against the text quota, and the image the
	// limit turned away stays turned away after the rebuild.
	assert_eq!(text_status, 200, "{text}");
	assert_eq!(reconfigured, 200, "{body}");
	assert_eq!(image_entry(&app, &first).await.unwrap().0, "PENDING");
	let limited = image_entry(&app, &second).await.unwrap();
	assert_eq!(
		(limited.0.as_str(), limited.1.as_deref()),
		("UNSUPPORTED", Some("limit"))
	);
}

#[rstest::rstest]
#[tokio::test]
async fn backfill_pages_past_images_the_configuring_person_cannot_read(
	#[future] scoped_channel: ScopedChannel,
) {
	// Arrange: Bob posts the oldest image, in a message Alice may not read;
	// Alice posts a newer one. The index has room for one image.
	let ScopedChannel {
		app,
		mut policy,
		token: alice,
		thread,
	} = Box::pin(scoped_channel).await;
	policy["subjects"]["bob"] = json!({"kind":"user"});
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"hide-bob","effect":"deny","subjects":{"ids":["alice"]},"actions":["message.read"],"resources":{"kinds":["message"]},"condition":{"op":"eq","left":{"source":"resource","path":"/sender"},"right":{"source":"literal","value":"bob"}}}));
	let (status, changed) = request(
		&app,
		&crate::endpoint::administrator_token(&app.runtime.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":1,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{changed}");
	let bob = crate::endpoint::subject_credential(&app.runtime.store, "acme", "bob").await;
	let hidden = post_image(&app, &bob, &thread, "Bob's photo").await;
	let visible = post_image(&app, &alice, &thread, "Alice's photo").await;
	let spec = json!({"vector":{"provider":"postgres","endpoint":"local","credential_env":null},"enabled":true,"auto_context":false,
		"max_sources":10,"max_results":5,"max_result_tokens":128,"max_input_bytes":256,"max_images":1});

	// Act: Alice configures the index.
	let (status, index) = request(
		&app,
		&alice,
		"POST",
		&format!("/api/threads/{thread}/semantic/index"),
		json!({"expected_revision":0,"spec":spec}),
	)
	.await;

	// Assert: Bob's image stays out; Alice's newer image still enters.
	assert_eq!(status, 200, "{index}");
	assert!(image_entry(&app, &hidden).await.is_none());
	assert_eq!(
		image_entry(&app, &visible)
			.await
			.map(|entry| entry.0)
			.as_deref(),
		Some("PENDING")
	);
}

#[rstest::rstest]
#[tokio::test]
async fn image_entry_keys_are_reserved_and_text_entries_hold_no_image_slot(
	#[future] scoped_channel: ScopedChannel,
) {
	// Arrange: room for one image, and a text entry whose key looks like an
	// image's, as one written before the prefix was reserved would.
	let ScopedChannel {
		app, token, thread, ..
	} = Box::pin(scoped_channel).await;
	let spec = json!({"vector":{"provider":"postgres","endpoint":"local","credential_env":null},"enabled":true,"auto_context":false,
		"max_sources":10,"max_results":5,"max_result_tokens":128,"max_input_bytes":256,"max_images":1});
	let (status, index) = request(
		&app,
		&token,
		"POST",
		&format!("/api/threads/{thread}/semantic/index"),
		json!({"expected_revision":0,"spec":spec}),
	)
	.await;
	assert_eq!(status, 200, "{index}");
	let entries_path = format!("/api/threads/{thread}/semantic/entries");
	let (text_status, text) = request(&app, &token, "POST", &entries_path,
		json!({"key":"note","source":{"kind":"memory","text":"A note"},"expected_revision":0,"metadata":{}})).await;
	assert_eq!(text_status, 200, "{text}");
	sqlx::query("UPDATE semantic_entries SET key = $1 WHERE key = 'note'")
		.bind(format!("attachment-image:{}", Uuid::new_v4()))
		.execute(app.runtime.store.pool.fixture_driver())
		.await
		.unwrap();

	// Act
	let mut refusals = vec![];
	for key in [
		format!("attachment-image:{}", Uuid::new_v4()),
		format!("working-image:{}:1", Uuid::new_v4()),
	] {
		refusals.push(
			request(&app, &token, "POST", &entries_path,
				json!({"key":key,"source":{"kind":"memory","text":"Squatter"},"expected_revision":0,"metadata":{}}))
			.await
			.0,
		);
	}
	let image = post_image(&app, &token, &thread, "Photo").await;

	// Assert: public writes cannot take an image key, and only image entries
	// take image slots.
	assert_eq!(refusals, [400, 400]);
	assert_eq!(
		image_entry(&app, &image)
			.await
			.map(|entry| entry.0)
			.as_deref(),
		Some("PENDING")
	);
}

#[rstest::rstest]
#[tokio::test]
async fn backfill_admits_the_older_image_when_one_slot_remains(
	#[future] scoped_channel: ScopedChannel,
) {
	// Arrange: two slots, one held by an image posted while the index was
	// enabled; then two images posted while it was disabled.
	let ScopedChannel {
		app, token, thread, ..
	} = Box::pin(scoped_channel).await;
	let index_path = format!("/api/threads/{thread}/semantic/index");
	let mut spec = json!({"vector":{"provider":"postgres","endpoint":"local","credential_env":null},"enabled":true,"auto_context":false,
		"max_sources":10,"max_results":5,"max_result_tokens":128,"max_input_bytes":256,"max_images":2});
	let (status, index) = request(
		&app,
		&token,
		"POST",
		&index_path,
		json!({"expected_revision":0,"spec":spec}),
	)
	.await;
	assert_eq!(status, 200, "{index}");
	let held = post_image(&app, &token, &thread, "Indexed").await;
	spec["enabled"] = json!(false);
	let (status, index) = request(
		&app,
		&token,
		"POST",
		&index_path,
		json!({"expected_revision":1,"spec":spec}),
	)
	.await;
	assert_eq!(status, 200, "{index}");
	// Post the image with the larger ID first, so posting order and ID order
	// disagree.
	let mut ids = vec![];
	for _ in 0..2 {
		let (status, image) = upload_image(&app, &token, &thread, None).await;
		assert_eq!(status, 200, "{image}");
		ids.push(image["id"].as_str().unwrap().to_owned());
	}
	ids.sort_by_key(|id| std::cmp::Reverse(id.parse::<Uuid>().unwrap()));
	for (content, id) in ["Older", "Newer"].into_iter().zip(&ids) {
		let (status, message) = request(
			&app,
			&token,
			"POST",
			&format!("/api/threads/{thread}/channel-messages"),
			json!({"content":content, "idempotency_key":Uuid::new_v4(), "attachment_ids":[id]}),
		)
		.await;
		assert_eq!(status, 200, "{message}");
	}

	// Act: enabling the index again backfills both.
	spec["enabled"] = json!(true);
	let (status, index) = request(
		&app,
		&token,
		"POST",
		&index_path,
		json!({"expected_revision":2,"spec":spec}),
	)
	.await;

	// Assert: the older image takes the last slot.
	assert_eq!(status, 200, "{index}");
	assert_eq!(image_entry(&app, &held).await.unwrap().0, "PENDING");
	assert_eq!(image_entry(&app, &ids[0]).await.unwrap().0, "PENDING");
	let newer = image_entry(&app, &ids[1]).await.unwrap();
	assert_eq!(
		(newer.0.as_str(), newer.1.as_deref()),
		("UNSUPPORTED", Some("limit"))
	);
}

#[rstest::rstest]
#[tokio::test]
async fn a_description_edit_requeues_an_image_its_writer_could_not_index(
	#[future] scoped_channel: ScopedChannel,
) {
	// Arrange: Bob may post but not write to the index; his image enters it
	// under Alice's authority when she configures the index.
	let ScopedChannel {
		app,
		mut policy,
		token: alice,
		thread,
	} = Box::pin(scoped_channel).await;
	policy["subjects"]["bob"] = json!({"kind":"user"});
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"bob-cannot-index","effect":"deny","subjects":{"ids":["bob"]},"actions":["semantic.write"],"resources":{"kinds":["*"]}}));
	let (status, changed) = request(
		&app,
		&crate::endpoint::administrator_token(&app.runtime.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":1,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{changed}");
	let bob = crate::endpoint::subject_credential(&app.runtime.store, "acme", "bob").await;
	let image = post_image(&app, &bob, &thread, "Bob's photo").await;
	let spec = json!({"vector":{"provider":"postgres","endpoint":"local","credential_env":null},"enabled":true,"auto_context":false,
		"max_sources":10,"max_results":5,"max_result_tokens":128,"max_input_bytes":256});
	let (status, index) = request(
		&app,
		&alice,
		"POST",
		&format!("/api/threads/{thread}/semantic/index"),
		json!({"expected_revision":0,"spec":spec}),
	)
	.await;
	assert_eq!(status, 200, "{index}");
	let before = image_entry(&app, &image).await.unwrap();

	// Act
	let (status, described) = request(
		&app,
		&bob,
		"PUT",
		&format!("/api/threads/{thread}/attachments/{image}/description"),
		json!({"description":"A lighthouse"}),
	)
	.await;

	// Assert: the entry is queued again for the new words, still under the
	// authority that admitted it.
	assert_eq!(status, 200, "{described}");
	let after = image_entry(&app, &image).await.unwrap();
	assert_eq!(after.0, "PENDING");
	assert_eq!(after.2, before.2 + 1, "the edit retires the old point");
	let authority: Value =
		sqlx::query_scalar("SELECT authority FROM semantic_entries WHERE key = $1")
			.bind(format!("attachment-image:{image}"))
			.fetch_one(app.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_ne!(authority["subject"], "bob", "{authority}");
}
