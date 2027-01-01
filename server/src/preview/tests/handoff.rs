//! What the dashboard asks of the server: tickets for a file, an Artifact and a Live preview, and
//! the state of a Run's Live preview. The gateway of the same process then opens them.
use super::*;
use crate::registry::tests::participant;
use aidash_domain::preview::live::{Limits, LivePreview};
use aidash_test_infra::isolated::isolated_process;
use api::Authority as _;

/// A person at the dashboard, whose requests reach `handle` as the router sends them.
struct Dashboard<'a> {
	store: &'a Store,
	by: Actor,
}

impl Dashboard<'_> {
	async fn send(
		&self,
		outside: &mut OutsideTx,
		method: &str,
		path: &str,
		credential: Option<(&'static str, String)>,
		body: Value,
	) -> Result<(http::HeaderMap, Value)> {
		let mut headers = http::HeaderMap::new();
		if let Some((name, value)) = credential {
			headers.insert(name, http::HeaderValue::from_str(&value).unwrap());
		}
		let request = Request {
			method: method.into(),
			path: path.into(),
			headers,
			body: serde_json::to_vec(&body).unwrap().into(),
			query: Default::default(),
		};
		let path: Vec<&str> = path.split('/').collect();
		let reply = Box::pin(handle(self.store, outside, &self.by, &path, &request)).await?;
		let body = serde_json::from_slice(&reply.body).unwrap_or_default();
		Ok((reply.headers, body))
	}

	async fn get(&self, outside: &mut OutsideTx, path: &str) -> Result<Value> {
		let (_, body) = self.send(outside, "GET", path, None, Value::Null).await?;
		Ok(body)
	}
}

fn actor(person: IdentityId, run: Option<RunAuthority>) -> Actor {
	Actor {
		person,
		subject: "person".into(),
		email: None,
		run,
		script: None,
	}
}

#[tokio::test]
async fn a_ticket_opens_exactly_what_the_dashboard_asked_for_and_only_once() {
	if !isolated_process(&[
		("AIDASH_PREVIEW_DOMAIN", "localhost"),
		("AIDASH_PREVIEW_PUBLIC_PORT", "8961"),
		("AIDASH_OIDC_PUBLIC_ORIGIN", "http://localhost:8080"),
	])
	.await
	{
		return;
	}
	// Arrange: a file, an Artifact and a Live preview that a Run serves.
	let (_db, store, ws, person) = workspace().await;
	let dashboard = Dashboard {
		store: &store,
		by: actor(person, None),
	};
	let id = Uuid::new_v4();
	let port = live::pod_port().unwrap();
	let urls = test_root(async |outside| {
		let (_, token) = signed_in(&store, outside, person).await;
		let (file_id, version) = published(&store, outside, ws, person, b"report").await;
		let auth = participant(&store, outside, ws, person, "author", Default::default()).await;
		let artifact = crate::tasks::publish(
			&store,
			outside,
			auth,
			json!({"name": "answer.md", "media_type": "text/markdown"}),
			b"# Answer".to_vec(),
		)
		.await
		.unwrap()
		.reference();
		store
			.transact(outside, ws, |state, now| {
				let mut preview =
					LivePreview::starting(id, ws, auth.run_id, port, Limits::default(), now)?;
				preview.serving("10.0.0.9", now);
				live::save(state, auth, &preview, None)
			})
			.await
			.unwrap();

		// Act + Assert: the dashboard reads the state, never the address of the Pod.
		let offered = dashboard
			.get(outside, "api/previews/availability")
			.await
			.unwrap();
		assert_eq!(
			offered,
			json!({"available": true, "preview_domain": "localhost"})
		);
		let run = auth.run_id;
		let shown = dashboard
			.get(outside, &format!("api/executions/{run}/live-preview"))
			.await
			.unwrap();
		assert_eq!(shown["may_stop"], true);
		assert_eq!(shown["live_preview"]["id"], json!(id));
		assert_eq!(shown["live_preview"]["state"], "running");
		assert!(!shown.to_string().contains("10.0.0.9"));

		// A browser shows its cookie, the desktop app a bearer token.
		let bearer = ("authorization", format!("Bearer {}", token.expose()));
		let cookie = (
			"cookie",
			format!("theme=dark; aidash-session={}", token.expose()),
		);
		let of_artifact = |version: i32| {
			let artifact_id = artifact.artifact_id;
			json!({"workspace_id": ws, "artifact_id": artifact_id, "version": version})
		};
		let mut urls = Vec::new();
		for (route, credential, body) in [
			(
				"file-tickets",
				&bearer,
				json!({"workspace_id": ws, "file_id": file_id, "version": version}),
			),
			("artifact-tickets", &cookie, of_artifact(artifact.version)),
			("live-tickets", &cookie, json!({"live_preview_id": id})),
		] {
			let path = format!("api/previews/{route}");
			let (headers, issued) = dashboard
				.send(outside, "POST", &path, Some(credential.clone()), body)
				.await
				.unwrap();
			assert_eq!(headers["cache-control"], "no-store", "{route}");
			let issued: api::Issued = serde_json::from_value(issued).unwrap();
			assert!(issued.expires_at > Utc::now(), "{route}");
			urls.push(reqwest::Url::parse(&issued.url).unwrap());
		}

		// Nobody gets a ticket without a login, or for what is not there.
		let live_ticket = json!({"live_preview_id": id});
		let unsigned = dashboard
			.send(
				outside,
				"POST",
				"api/previews/live-tickets",
				None,
				live_ticket,
			)
			.await;
		assert!(matches!(unsigned, Err(Error::Unauthorized)));
		let unknown = json!({"live_preview_id": Uuid::new_v4()});
		let hidden = dashboard
			.send(
				outside,
				"POST",
				"api/previews/live-tickets",
				Some(cookie.clone()),
				unknown,
			)
			.await;
		assert!(matches!(hidden, Err(Error::ForbiddenBecause(_))));
		let later = dashboard
			.send(
				outside,
				"POST",
				"api/previews/artifact-tickets",
				Some(cookie.clone()),
				of_artifact(artifact.version + 1),
			)
			.await;
		assert!(matches!(later, Err(Error::NotFound(_))));
		for path in [
			"api/previews/other-tickets".to_owned(),
			format!("api/executions/{}/live-preview", Uuid::new_v4()),
		] {
			let absent = dashboard.get(outside, &path).await;
			assert!(matches!(absent, Err(Error::NotFound(_))), "{path}");
		}
		// The Run that serves the page is not a viewer.
		let by_run = Dashboard {
			store: &store,
			by: actor(person, Some(auth)),
		};
		let refused = by_run.get(outside, "api/previews/availability").await;
		assert!(matches!(refused, Err(Error::ForbiddenBecause(_))));
		urls
	})
	.await;

	// Act: the browser follows each ticket to the gateway.
	let gateway = Gateway::configured(store.clone()).unwrap();
	let mut opened = Vec::new();
	for url in &urls {
		assert_eq!(url.port(), Some(8961));
		let host = format!("{}:8961", url.host_str().unwrap());
		assert!(host.ends_with(".localhost:8961"), "{host}");
		let (_, ticket) = url.query_pairs().find(|(name, _)| name == "t").unwrap();
		let exchanged = gateway.exchange(&host, &ticket).await.unwrap();
		assert!(gateway.exchange(&host, &ticket).await.is_err());
		opened.push((host, exchanged.cookie));
	}

	// Assert
	let mut sessions = Vec::new();
	for ((host, cookie), (bytes, media_type)) in opened.iter().zip([
		(&b"report"[..], "text/plain"),
		(&b"# Answer"[..], "text/markdown"),
	]) {
		let page = gateway.view(host, cookie.expose(), "/").await.unwrap();
		assert_eq!((&page.bytes[..], &*page.media_type), (bytes, media_type));
		assert_eq!(page.frame_ancestor, "http://localhost:8080");
		assert_eq!(page.workspace_id, ws);
		let proxy = gateway.live(host, cookie.expose(), true).await.unwrap();
		assert_eq!(proxy, None);
		let below = gateway.view(host, cookie.expose(), "/other").await;
		assert!(matches!(below, Err(app::Error::NotFound(_))));
		sessions.push(page.session);
	}
	let (host, cookie) = &opened[2];
	let proxy = gateway.live(host, cookie.expose(), true).await.unwrap();
	let proxy = proxy.unwrap();
	assert_eq!((proxy.preview_id, proxy.workspace_id), (id, ws));
	assert_eq!(proxy.upstream, format!("10.0.0.9:{port}"));
	assert!(gateway.view(host, cookie.expose(), "/").await.is_err());

	// The bytes of a page count for the session that got them.
	gateway.served(ws, sessions[0], 6).await.unwrap();
	gateway.served(ws, sessions[0], 4).await.unwrap();
	assert!(gateway.served(ws, Uuid::new_v4(), 1).await.is_err());
	let rows = test_root(async |outside| {
		store
			.pool
			.atomic_with(outside, &DatabaseScope::Global, async |tx| {
				OidcExchanges::rows(tx).await
			})
			.await
			.unwrap()
	})
	.await;
	let counted = |session: Uuid| {
		let row = rows.iter().find(|row| row.id == session).unwrap();
		serde_json::from_str::<Value>(&row.nonce).unwrap()["bytes"].clone()
	};
	assert_eq!(counted(sessions[0]), 10);
	assert_eq!(counted(sessions[1]), 0);
}

#[tokio::test]
async fn an_unusable_preview_configuration_is_refused_by_name() {
	if !isolated_process(&[
		("AIDASH_PREVIEW_DOMAIN", "example.com"),
		("AIDASH_OIDC_PUBLIC_ORIGIN", "https://app.example.com"),
		("AIDASH_PREVIEW_PUBLIC_PORT", "0"),
		("AIDASH_PREVIEW_POD_PORT", "80"),
		("AIDASH_ENDPOINT", "http://acme-backend.default.svc:8080"),
	])
	.await
	{
		return;
	}
	// A preview on the dashboard's own domain could read its cookies.
	let shared = domain().unwrap_err().to_string();
	assert!(shared.contains("share a registrable domain"), "{shared}");
	let public = port("AIDASH_PREVIEW_PUBLIC_PORT", 443).unwrap_err();
	assert_eq!(public.to_string(), "Invalid AIDASH_PREVIEW_PUBLIC_PORT");
	let pod = live::pod_port().unwrap_err();
	assert_eq!(pod.to_string(), "Invalid Live preview port");
	// The replica finds the issuer of its own Helm release.
	assert_eq!(remote::issuer().unwrap(), "acme-workload-issuer");
}
