//! A browser opens an exact file version over a real gateway connection.
//! Changing hosts, replaying a ticket, or ending login must cut off access.
use super::*;
use crate::{database::test_root, testing::workspace};
use app::workspace_files::NewUpload;
use chrono::Duration;
use sha2::{Digest as _, Sha256};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	net::{TcpListener, TcpStream},
};

mod handoff;
mod pods;

async fn get(addr: std::net::SocketAddr, host: &str, path: &str, cookie: &str) -> String {
	let mut connection = TcpStream::connect(addr).await.unwrap();
	let request = format!(
		"GET {path} HTTP/1.1\r\nHost: {host}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"
	);
	connection.write_all(request.as_bytes()).await.unwrap();
	let mut body = String::new();
	connection.read_to_string(&mut body).await.unwrap();
	body
}

/// A dashboard login of `person` on `http://localhost:8080`, and the token of its cookie.
async fn signed_in(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
) -> (Uuid, PreviewSecret) {
	let token = PreviewSecret::generate().unwrap();
	let id = Uuid::new_v4();
	store
		.pool
		.atomic_with(outside, &DatabaseScope::Global, async |tx| {
			let identity = Identities::objects()
				.filter(Identities::field_id().eq(person.get()))
				.all_with_executor(tx)
				.await?
				.pop()
				.unwrap();
			let now = database::postgres_timestamp(Utc::now());
			OidcExchanges {
				id,
				issuer: identity.issuer,
				callback_uri: "http://localhost:8080/auth/oidc/callback".into(),
				state_hash: vec![2; 32],
				browser_hash: vec![1; 32],
				nonce: "login".into(),
				return_to: "/".into(),
				pkce_verifier: String::new(),
				created_at: now,
				expires_at: now + Duration::minutes(2),
				consumed_at: Some(now),
				identity_id: Some(person.get()),
				auth_time: Some(now),
				provider_session: None,
				session_token_hash: Some(Sha256::digest(token.expose()).to_vec()),
				csrf_hash: Some(vec![3; 32]),
				session_expires_at: Some(now + Duration::hours(1)),
				session_last_seen_at: Some(now),
				session_ended_at: None,
			}
			.add(tx)
			.await
		})
		.await
		.unwrap();
	(id, token)
}

/// A published text file of `person`, by its id and version.
async fn published(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	person: IdentityId,
	bytes: &'static [u8],
) -> (FileId, i32) {
	let (upload, patch) = store
		.transact(outside, ws, |state, now| {
			let id = state.create_upload(
				person,
				NewUpload {
					file_name: "report.txt".into(),
					media_type: "text/plain".into(),
					total_bytes: bytes.len() as i64,
					expires_at: now + Duration::hours(1),
				},
				now,
			)?;
			Ok((
				id,
				state.begin_patch(person, id, 0, Duration::minutes(1), now)?,
			))
		})
		.await
		.unwrap();
	let stored = patch
		.store(outside, store.blobs.clone(), Box::pin(bytes))
		.await
		.unwrap();
	let file = store
		.transact(outside, ws, |state, now| {
			state.finish_patch(&stored, now)?;
			state.publish_file(person, upload, "report.txt", None, now)
		})
		.await
		.unwrap();
	(file.id, file.version)
}

#[tokio::test]
async fn preview_is_one_time_bound_to_the_origin_version_and_active_login() {
	let (fixture, store, ws, person) = workspace().await;
	let login = database::test_database::with_login(&fixture.url, "aidash_preview");
	let replica = Store::new(
		database::runtime::connect_preview(&login).await.unwrap(),
		store.blobs.clone(),
	);
	let gateway = Arc::new(Gateway {
		store: store.clone(),
		domain: "localhost".into(),
		port: None,
	});
	let (id, issued) = test_root(async |outside| {
		let (id, token) = signed_in(&store, outside, person).await;
		let (file_id, version) = published(&store, outside, ws, person, b"report").await;
		assert!(
			gateway
				.issue(
					outside,
					person,
					token.expose(),
					ws,
					Pin::File {
						file_id,
						version: version + 1
					}
				)
				.await
				.is_err()
		);
		let pin = Pin::File { file_id, version };
		let issued = gateway
			.issue(outside, person, token.expose(), ws, pin)
			.await
			.unwrap();
		(id, issued)
	})
	.await;
	let url = reqwest::Url::parse(&issued.url).unwrap();
	let host = url.host_str().unwrap();
	let path = &issued.url[issued.url.find("/__aidash/").unwrap()..];
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	let (send, recv) = watch::channel(false);
	let client = async {
		let wrong = "abcdefghijklmnopqrstuvwxyz23.localhost";
		assert!(get(addr, wrong, path, "").await.starts_with("HTTP/1.1 403"));
		let redirect = get(addr, host, path, "").await;
		assert!(redirect.starts_with("HTTP/1.1 303"), "{redirect}");
		let cookie = redirect
			.lines()
			.find_map(|line| line.strip_prefix("set-cookie: "))
			.unwrap()
			.split(';')
			.next()
			.unwrap();
		assert!(cookie.starts_with("__Host-aidash-preview="));
		assert!(get(addr, host, path, "").await.starts_with("HTTP/1.1 403"));
		assert!(
			get(addr, wrong, "/", cookie)
				.await
				.starts_with("HTTP/1.1 403")
		);
		let page = get(addr, host, "/", cookie).await;
		assert!(
			page.contains("frame-ancestors http://localhost:8080"),
			"{page}"
		);
		assert!(page.ends_with("\r\n\r\nreport"));
		test_root(async |outside| {
			// The standalone gateway can read the pinned bytes but has no
			// privilege to look up the underlying dashboard credential.
			let permit = gateway
				.permit(outside, host, cookie.split_once('=').unwrap().1, false)
				.await
				.unwrap();
			assert_eq!(
				remote::read(&replica, outside, &permit)
					.await
					.unwrap()
					.bytes,
				b"report"
			);
			let lookup = replica
				.pool
				.atomic_with(outside, &DatabaseScope::Global, async |tx| {
					OidcExchanges::rows(tx).await
				})
				.await;
			assert!(lookup.unwrap_err().has_database_code("42501"));
			store
				.pool
				.atomic_with(outside, &DatabaseScope::Global, async |tx| {
					let mut login = OidcExchanges::objects()
						.filter(OidcExchanges::field_id().eq(id))
						.all_with_executor(tx)
						.await?
						.pop()
						.unwrap();
					login.session_ended_at = Some(database::postgres_timestamp(Utc::now()));
					login.put(tx).await
				})
				.await
				.unwrap()
		})
		.await;
		assert!(
			get(addr, host, "/", cookie)
				.await
				.starts_with("HTTP/1.1 403")
		);
		send.send_replace(true);
	};
	let (result, ()) = tokio::join!(
		aidash_integrations::preview::serve(listener, gateway.clone(), recv),
		client
	);
	result.unwrap();
}

#[tokio::test]
async fn a_live_origin_is_fenced_by_the_run_generation_and_never_exposes_the_pod() {
	use crate::models::TaskRuns;
	use aidash_domain::{
		preview::live::{Limits, LivePreview, StopReason},
		task::{GoalText, NewTask, TaskLimits},
	};
	let (fixture, store, ws, person) = workspace().await;
	let login = database::test_database::with_login(&fixture.url, "aidash_preview");
	let replica = database::runtime::connect_preview(&login).await.unwrap();
	let id = Uuid::new_v4();
	let port = live::pod_port().unwrap();
	test_root(async |outside| {
		let agent = crate::testing::hire(&store, outside, ws, "preview", "Make a report.").await;
		let auth = store
			.transact(outside, ws, |state, now| {
				let task = state.start_task(
					NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws,
						requester: person,
						title: "Report".into(),
						goal: GoalText::parse("Show a report")?,
						limits: TaskLimits {
							initial_participants: 1,
							..Default::default()
						},
						duty_event_id: None,
					},
					&[agent],
					now,
				)?;
				let run = *state.task(task)?.runs.keys().next().unwrap();
				let auth = state.acquire(task, run, "first", Duration::minutes(2), now)?;
				let mut preview = LivePreview::starting(id, ws, run, port, Limits::default(), now)?;
				preview.serving("10.0.0.9", now);
				live::save(state, auth, &preview, None)?;
				Ok(auth)
			})
			.await
			.unwrap();
		let dashboard = live::management(&store, outside, person, auth.run_id, false)
			.await
			.unwrap();
		let status: Value = serde_json::from_slice(&dashboard.body).unwrap();
		assert_eq!(status["live_preview"]["state"], "running");
		assert_eq!(status["live_preview"]["id"], json!(id));
		assert!(!status.to_string().contains("10.0.0.9"));
		let scope = store.scope(outside, ws).await.unwrap();
		let row = replica
			.atomic_with(outside, &scope, async |tx| {
				Ok(TaskRuns::rows(tx, ws.get()).await?.pop().unwrap())
			})
			.await
			.unwrap();
		assert_eq!(
			live::upstream(row, ws, id).unwrap(),
			Some(format!("10.0.0.9:{port}"))
		);
		store
			.transact(outside, ws, |state, now| {
				state
					.task_mut(auth.task_id)?
					.runs
					.get_mut(&auth.run_id)
					.unwrap()
					.lease_expires_at = Some(now);
				state.acquire(
					auth.task_id,
					auth.run_id,
					"second",
					Duration::minutes(2),
					now,
				)?;
				let (_, old, _) = live::by_id(state, id, now)?.unwrap();
				assert_eq!(old.stop_reason(), Some(StopReason::RunAuthorityRevoked));
				assert!(!old.admits(now));
				Ok(())
			})
			.await
			.unwrap();
		let row = replica
			.atomic_with(outside, &scope, async |tx| {
				Ok(TaskRuns::rows(tx, ws.get()).await?.pop().unwrap())
			})
			.await
			.unwrap();
		assert!(live::upstream(row, ws, id).is_err());
	})
	.await;
}

/// The dashboard polls these for as long as a preview is open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_preview_is_found_without_waiting_for_the_tenant() {
	use crate::testing::{PATIENCE, rival, running};
	use aidash_domain::preview::live::{Limits, LivePreview};
	let (_db, store, ws, person) = workspace().await;
	let id = Uuid::new_v4();
	let port = live::pod_port().unwrap();
	let auth = test_root(async |outside| {
		let auth = running(&store, outside, ws, person).await;
		store
			.transact(outside, ws, |state, now| {
				let mut preview =
					LivePreview::starting(id, ws, auth.run_id, port, Limits::default(), now)?;
				preview.serving("10.0.0.9", now);
				live::save(state, auth, &preview, None)
			})
			.await
			.unwrap();
		auth
	})
	.await;
	let by = Actor {
		person,
		subject: String::new(),
		email: None,
		run: None,
		script: None,
	};
	let run = auth.run_id.to_string();
	let request = |method: &str, body: Value| Request {
		method: method.into(),
		path: String::new(),
		headers: Default::default(),
		body: serde_json::to_vec(&body).unwrap().into(),
		query: Default::default(),
	};

	let rival = rival(&store, ws).await;
	let (shown, ticket, unknown) = test_root(async |outside| {
		let path = ["api", "executions", &run, "live-preview"];
		let get = request("GET", json!({}));
		let shown = handle(&store, outside, &by, &path, &get);
		let shown = tokio::time::timeout(PATIENCE, shown).await;
		let path = ["api", "previews", "live-tickets"];
		let post = request("POST", json!({"live_preview_id": id}));
		let ticket = handle(&store, outside, &by, &path, &post);
		let ticket = tokio::time::timeout(PATIENCE, ticket).await;
		let post = request("POST", json!({"live_preview_id": Uuid::new_v4()}));
		let unknown = handle(&store, outside, &by, &path, &post);
		let unknown = tokio::time::timeout(PATIENCE, unknown).await;
		(shown, ticket, unknown)
	})
	.await;
	rival.rollback().await.unwrap();
	let shown = shown.expect("waited for the lock of the Tenant").unwrap();
	let shown: Value = serde_json::from_slice(&shown.body).unwrap();
	assert_eq!(shown["live_preview"]["id"], json!(id));
	assert_eq!(shown["live_preview"]["state"], "running");
	// The preview was found. Only then does the request need the session that the ticket is for.
	assert!(matches!(
		ticket.expect("waited for the lock of the Tenant"),
		Err(Error::Unauthorized)
	));
	assert!(matches!(
		unknown.expect("waited for the lock of the Tenant"),
		Err(Error::ForbiddenBecause(_))
	));

	test_root(async |outside| {
		let path = ["api", "executions", &run, "live-preview", "stop"];
		// Ending the process needs a Runner, which this has none of. The preview is closed first.
		let _ = handle(&store, outside, &by, &path, &request("POST", json!({}))).await;
		let is_open = store
			.read_workspace(outside, ws, |state, now| {
				let (_, preview, _) = live::by_id(state, id, now)?.unwrap();
				Ok(preview.running())
			})
			.await
			.unwrap();
		assert!(!is_open);
	})
	.await;
}
