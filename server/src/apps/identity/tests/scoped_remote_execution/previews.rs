//! Federated Live preview inspection, ticket exchange and serving on the hosting Node.
use super::*;
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};

/// Give the hosting Node a preview domain and pin
/// the Home's dashboard origin in its Node Registration, as `[preview]` and a
/// registration that names its dashboard would.
async fn host_previews(p: &Pair) -> Federation {
	let mut b = p.b.clone();
	b.config.preview = Some(
		aidash_server::apps::execution::serializers::preview::PreviewConfig {
			domain: "localhost".into(),
			listen: "127.0.0.1:8960".parse().unwrap(),
			in_process: false,
			public_port: None,
			pod_port: 3000,
			handover_port: 6080,
			federation_hold_days: 30,
		},
	);
	b.store.preview_domain = Some("localhost".into());
	p.ba.context.set_singleton(b.clone());
	sqlx::query(
		"UPDATE node_registrations SET source_dashboard_origin = $1 WHERE source_node = $2",
	)
	.bind(&p.a.config.dashboard_origin)
	.bind(node_of(&p.a))
	.execute(p.b.store.pool.fixture_driver())
	.await
	.unwrap();
	b
}

#[rstest::rstest]
#[tokio::test]
async fn the_home_opens_a_live_preview_on_its_hosting_node(#[future(awt)] scoped_pair: Pair) {
	let p = scoped_pair;
	p.step().await;
	p.step().await;
	let mut host_node = host_previews(&p).await;
	let pod = MockServiceWorker::new();
	pod.handle(rest::get("/").respond(MockResponse::text("remote preview")));
	pod.start().await;
	let port = reqwest::Url::parse(&pod.url()).unwrap().port().unwrap();
	let live = Uuid::new_v4();
	sqlx::query(
		"INSERT INTO core_live_previews (id, tenant, run_id, port, state, idle_seconds,
		 absolute_seconds, started_at, last_request_at, expires_at, pod_host)
		 VALUES ($1, 'acme', $2, $3, 'running', 900, 7200, now(), now(), now() + interval '2 hours', '127.0.0.1')",
	)
	.bind(live).bind(p.admission).bind(i32::from(port))
	.execute(p.b.store.pool.fixture_driver()).await.unwrap();
	let (status, inspection) = request(
		&p.aa,
		&p.token,
		"GET",
		&format!("/api/executions/{}/remote-preview", p.admission),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{inspection}");
	assert_eq!(
		inspection,
		json!({"preview_available":true,"live_preview":{"id":live,"state":"running"}})
	);
	let tickets = format!("/api/executions/{}/preview-tickets", p.admission);
	let target = |id: Uuid| json!({"kind":"live","live_preview_id":id});
	let (status, body) = request(&p.aa, &p.token, "POST", &tickets, target(Uuid::new_v4())).await;
	assert_eq!(status, 403, "only the Run's current preview: {body}");
	let (status, ticket) = request(&p.aa, &p.token, "POST", &tickets, target(live)).await;
	assert_eq!(status, 200, "{ticket}");
	assert_eq!(ticket["preview_domain"], "localhost");
	let url = reqwest::Url::parse(ticket["url"].as_str().unwrap()).unwrap();
	let host = url.host_str().unwrap().to_owned();
	assert!(host.ends_with(".localhost"), "{host}");
	let secret = url
		.query_pairs()
		.find(|(name, _)| name == "t")
		.unwrap()
		.1
		.into_owned();

	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = listener.local_addr().unwrap();
	let (stop, stopping) = tokio::sync::watch::channel(false);
	let pool = sqlx::PgPool::connect(&common::with_login(
		&host_node.config.database_url,
		"aidash_preview",
	))
	.await
	.unwrap();
	host_node.store =
		aidash_server::store::Store::from_pool(pool, host_node.config.deployment.clone())
			.await
			.unwrap()
			.with_dashboard_policy(host_node.config.dashboard_policy())
			.with_preview(Some("localhost".to_owned()), Some(3000));
	let gateway = tokio::spawn(aidash_integrations::preview::serve(
		listener,
		aidash_server::capabilities::federation_preview_gateway_for_test(host_node, "localhost"),
		stopping,
	));
	let client = reqwest::Client::builder()
		.no_proxy()
		.redirect(reqwest::redirect::Policy::none())
		.build()
		.unwrap();
	let get = |path: String, cookie: Option<String>| {
		let mut request = client
			.get(format!("http://{address}{path}"))
			.header("host", &host);
		if let Some(cookie) = cookie {
			request = request.header("cookie", cookie);
		}
		request.send()
	};
	let exchanged = get(format!("/__aidash/ticket?t={secret}"), None)
		.await
		.unwrap();
	assert_eq!(exchanged.status(), 303);
	let cookie = exchanged.headers()["set-cookie"]
		.to_str()
		.unwrap()
		.split(';')
		.next()
		.unwrap()
		.to_owned();
	let page = get("/".into(), Some(cookie)).await.unwrap();
	assert_eq!(page.status(), 200);

	let policy = page.headers()["content-security-policy"]
		.to_str()
		.unwrap()
		.to_owned();
	let home = aidash_domain::preview::origin(&p.a.config.dashboard_origin).unwrap();
	assert!(
		policy.contains(&format!("frame-ancestors {home};")),
		"only the Home's dashboard frames it: {policy}"
	);
	assert_eq!(page.text().await.unwrap(), "remote preview");
	assert_eq!(pod.calls_to("/").count(), 1);
	let sessions: Vec<(String, Option<String>, Option<Uuid>)> =
		sqlx::query_as("SELECT origin, peer_sender, peer_run_id FROM core_preview_sessions")
			.fetch_all(p.b.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(sessions.len(), 1, "{sessions:?}");
	assert_eq!(sessions[0].0, home);
	assert!(
		sessions[0].1.is_some(),
		"the session is the peer's: {sessions:?}"
	);
	assert_eq!(sessions[0].2, Some(p.admission));
	stop.send_replace(true);
	gateway.await.unwrap().unwrap();
	p.close().await;
}
