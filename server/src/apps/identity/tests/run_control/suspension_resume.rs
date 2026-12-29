//! ADR 0132 and ADR 0130 at a Run's saved dashboard origin: the identity
//! status refresh asks the Authentication Server, through the real mTLS
//! client, whether paused work may go on. Restoring an Account with
//! `resume_paused_work` resumes only the Runs that suspension paused, after
//! the owner's manual-resume checks; restoring without it resumes nothing. A
//! Run an outage paused resumes once the server answers again.
//!
//! The pause itself is a worker boundary's job; as in the owner's resume test
//! above, the fixture records it the way `pause_for_execution` does.
use super::authentication_peer::{self, Peer};
use super::*;
use common::native_application as fixture;
use futures_util::StreamExt as _;
use std::time::Duration;

struct Suspension {
	w: World,
	peer: Peer,
	/// The Deployment with common sign-in on.
	f: Federation,
	mapping: Uuid,
	_server: authentication_peer::Server,
}

async fn suspension(fixture: common::ApplicationFixture) -> Suspension {
	let w = world(fixture).await;
	let peer = Peer::new(Uuid::new_v4());
	let pool = w.f.store.pool.fixture_driver();
	sqlx::query(
		"INSERT INTO dashboard_identities (id, issuer, subject, last_valid_at) \
		 VALUES ($1, $2, 'suspension-fixture', clock_timestamp())",
	)
	.bind(peer.source)
	.bind(authentication_peer::ISSUER)
	.execute(pool)
	.await
	.unwrap();
	// The person's Mapping holds alice, whose credential admitted the Run.
	let mapping = Uuid::new_v4();
	sqlx::query(
		"INSERT INTO dashboard_mappings (id, identity_id, tenant, subject, credential_id, enabled, revision) \
		 SELECT $1, $2, tenant, root_subject, credential_id, true, 1 FROM authorization_execution WHERE run_id = $3",
	)
	.bind(mapping)
	.bind(peer.source)
	.bind(w.run)
	.execute(pool)
	.await
	.unwrap();
	// Admitted before any suspension: epoch 0 of the person's Account.
	sqlx::query(
		"INSERT INTO dashboard_execution_origins \
		 (run_id, tenant, identity_id, mapping_id, account_id, suspension_epoch, source_disable_epoch) \
		 VALUES ($1, 'acme', $2, $3, $4, 0, 0)",
	)
	.bind(w.run)
	.bind(peer.source)
	.bind(mapping)
	.bind(peer.account_id)
	.execute(pool)
	.await
	.unwrap();
	let (client, server) = authentication_peer::serve(&peer, 30).await;
	let mut f = w.f.clone();
	f.config.oidc = Some(aidash_server::config::OidcConfig {
		issuer: authentication_peer::ISSUER.into(),
		client_id: "aidash".into(),
		client_secret: "test-secret".into(),
		public_origin: "https://127.0.0.1:8080".into(),
		session_absolute_seconds: 43_200,
		session_idle_seconds: 1_800,
	});
	f.config.common_auth = Some(std::sync::Arc::new(client));
	f.config.common_issuers = Some(authentication_peer::issuers(30));
	f.store = f
		.store
		.clone()
		.with_dashboard_policy(f.config.dashboard_policy());
	Suspension {
		w,
		peer,
		f,
		mapping,
		_server: server,
	}
}

impl Suspension {
	/// One pass of the identity status refresh.
	async fn refresh(&self) {
		let (stop, stopping) = tokio::sync::watch::channel(false);
		let pass = tokio::spawn(aidash_server::dashboard_auth::refresh_active(
			self.f.clone(),
			stopping,
		));
		stop.send(true).unwrap();
		pass.await.unwrap().unwrap();
	}
	async fn control(&self) -> String {
		let (status, body) = self.w.management(&self.w.alice).await;
		assert_eq!(status, 200, "{body}");
		body["control"].as_str().unwrap().to_owned()
	}
	/// The saved origin's account, epoch and recorded refusal.
	async fn origin(&self) -> (Option<Uuid>, Option<i64>, Option<String>) {
		sqlx::query_as(
			"SELECT account_id, suspension_epoch, suspension_resume_refusal \
			 FROM dashboard_execution_origins WHERE run_id = $1 AND mapping_id = $2",
		)
		.bind(self.w.run)
		.bind(self.mapping)
		.fetch_one(self.w.f.store.pool.fixture_driver())
		.await
		.unwrap()
	}
	async fn pause_for(&self, error: &str) {
		let (status, body) = self.w.control(&self.w.alice, "pause").await;
		assert_eq!(status, 200, "{body}");
		self.w.paused_for(error).await;
	}
}

// ADR 0132: a suspension pauses the Run under epoch 1. While the Account is
// suspended the refresh leaves it paused. Restoring with
// `resume_paused_work=true` resumes it and rebinds the origin to the epoch
// the administrator authorized. Without that epoch's authorization the
// origin stays as it was, for the owner's own resume.
#[rstest::rstest]
#[case::resume_paused_work(Some(1))]
#[case::without_resume_paused_work(None)]
#[case::another_suspension_was_authorized(Some(2))]
#[tokio::test]
async fn restoring_an_account_resumes_its_suspension_paused_run_only_when_the_administrator_says_so(
	#[case] authorized_epoch: Option<u64>,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let s = suspension(fixture).await;
	s.peer.suspend();
	s.pause_for("account_suspended").await;

	s.refresh().await;
	assert_eq!(s.control().await, "PAUSED");
	assert!(s.peer.origin_calls() >= 1, "the refresh asked the server");

	s.peer.restore(authorized_epoch == Some(1));
	if authorized_epoch == Some(2) {
		s.peer.suspend();
		s.peer.restore(true);
	}
	s.refresh().await;
	if authorized_epoch == Some(1) {
		assert_eq!(s.control().await, "ACTIVE");
		assert_eq!(s.origin().await, (Some(s.peer.account_id), Some(1), None));
	} else {
		assert_eq!(s.control().await, "PAUSED");
		assert_eq!(s.origin().await, (Some(s.peer.account_id), Some(0), None));
	}
}

// ADR 0101 and ADR 0132: a person or a Safety Stop may pause a Run that a
// suspension already holds. Lifting the suspension undoes neither, and the
// owner's action for suspended work does not offer the Run.
#[rstest::rstest]
#[case::a_person(false)]
#[case::a_safety_stop(true)]
#[tokio::test]
async fn lifting_a_suspension_keeps_a_pause_placed_after_it(
	#[case] safety_stop: bool,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let s = suspension(fixture).await;
	s.peer.suspend();
	s.pause_for("account_suspended").await;
	if safety_stop {
		let administrator = common::administrator_token(&s.w.f.store.pool).await;
		let revision: i64 =
			sqlx::query_scalar("SELECT control_revision FROM task_executions WHERE id = $1")
				.bind(s.w.run)
				.fetch_one(s.w.f.store.pool.fixture_driver())
				.await
				.unwrap();
		let response = s
			.w
			.app
			.api_http
			.request(
				"POST".parse().unwrap(),
				&format!("/api/executions/{}/management", s.w.run),
			)
			.header("Authorization", format!("Bearer {administrator}"))
			.header("Idempotency-Key", Uuid::new_v4().to_string())
			.json(&json!({"tenant":"acme","action":"pause","expected_control_revision":revision,"reason":"runaway spend"}))
			.send()
			.await
			.unwrap();
		assert_eq!(response.status_code(), 200);
	} else {
		let (status, body) = s.w.control(&s.w.alice, "pause").await;
		assert_eq!(status, 200, "{body}");
	}

	s.peer.restore(true);
	s.refresh().await;
	assert_eq!(s.control().await, "PAUSED");
	let (status, body) = s.w.resume_suspended(&s.w.alice).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["runs"], json!([]));
	assert_eq!(s.control().await, "PAUSED");
}

// ADR 0132: the automatic resume goes through the owner's manual-resume
// checks. A withdrawn Agent blocks it: the Run stays paused and the refusal
// is recorded once, not again on the next pass. Once nothing blocks it, the
// next pass resumes it and clears the refusal.
#[rstest::rstest]
#[tokio::test]
async fn an_authorized_resume_that_the_owners_checks_refuse_is_recorded_once_and_retried(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let s = suspension(fixture).await;
	s.peer.suspend();
	s.pause_for("account_suspended").await;
	s.w.approve_entry("fixture-agent", false).await;
	s.peer.restore(true);

	let pool = s.w.f.store.pool.fixture_driver();
	let decisions = || {
		sqlx::query_scalar::<_, i64>("SELECT count(*) FROM authorization_decisions").fetch_one(pool)
	};
	let before = decisions().await.unwrap();
	s.refresh().await;
	let (_, epoch, refusal) = s.origin().await;
	assert_eq!(epoch, Some(0), "a refused resume does not rebind");
	let refusal = refusal.expect("the refusal is recorded");
	let first = decisions().await.unwrap();
	assert!(
		first > before,
		"the first refusal records authorization decisions"
	);

	// A management read also records authorization decisions. Read the Run
	// over HTTP only after the audit check for the refresh pass itself.
	s.refresh().await;
	assert_eq!(s.origin().await.2.as_deref(), Some(refusal.as_str()));
	assert_eq!(
		decisions().await.unwrap(),
		first,
		"an unchanged refusal is not audited again"
	);
	assert_eq!(s.control().await, "PAUSED");

	s.w.approve_entry("fixture-agent", true).await;
	s.refresh().await;
	assert_eq!(s.control().await, "ACTIVE");
	assert_eq!(s.origin().await, (Some(s.peer.account_id), Some(1), None));
}

// ADR 0130: a Run paused because the Authentication Server could not answer
// stays paused while it still cannot, and resumes on the first pass after it
// answers again. A suspension that began after such a pause is not lifted by
// that pass: the Run waits for the suspension's own resume.
#[rstest::rstest]
#[case::server_answers_again(false)]
#[case::account_suspended_meanwhile(true)]
#[tokio::test]
async fn a_run_an_outage_paused_resumes_when_the_server_answers_again(
	#[case] suspended_meanwhile: bool,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let s = suspension(fixture).await;
	s.peer.set_unavailable(true);
	s.pause_for("identity status unavailable").await;

	s.refresh().await;
	assert_eq!(s.control().await, "PAUSED");

	s.peer.set_unavailable(false);
	if suspended_meanwhile {
		s.peer.suspend();
		s.peer.restore(false);
	}
	s.refresh().await;
	let expected = if suspended_meanwhile {
		"PAUSED"
	} else {
		"ACTIVE"
	};
	assert_eq!(s.control().await, expected);
}

// ADR 0130: frames on an admitted stream reuse the online admission even
// during an outage. A new HTTP request checks online, and an explicit
// denial there invalidates the stream's cached success immediately.
#[rstest::rstest]
#[tokio::test]
async fn an_admitted_stream_reuses_validity_until_a_new_request_is_refused(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let s = suspension(fixture).await;
	let session_cookie = "validity-cache-fixture";
	sqlx::query(
		"INSERT INTO dashboard_sessions \
		 (id, identity_id, token_hash, csrf_hash, provider_sid, created_at, last_activity_at, expires_at) \
		 VALUES ($1, $2, $3, $4, $5, clock_timestamp(), clock_timestamp(), clock_timestamp() + interval '1 hour')",
	)
	.bind(Uuid::new_v4())
	.bind(s.peer.source)
	.bind(common::browser_session_digest(session_cookie))
	.bind(vec![0_u8; 32])
	.bind(s.peer.session.to_string())
	.execute(s.f.store.pool.fixture_driver())
	.await
	.unwrap();
	let app = common::application(s.f.clone()).await;
	let thread = s.w.thread;
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let mut sequences = Vec::new();
	for number in 1..=3 {
		let event = aidash_server::database::test_root(async |outside| {
			s.f.store
				.emit(
					outside,
					&scope,
					Some(thread),
					"thread.updated",
					json!({"id":thread,"number":number}),
				)
				.await
		})
		.await
		.unwrap();
		sequences.push(event.sequence);
	}
	let request = |path: &str| {
		http::Request::get(path)
			.header("cookie", format!("__Host-aidash-session={session_cookie}"))
			.header("x-aidash-context", format!("mapping:acme:{}", s.mapping))
			.body(bytes::Bytes::new())
			.unwrap()
	};
	let path = format!(
		"/api/events/stream?after={}&thread_id={thread}",
		sequences[0] - 1
	);
	let mut response = app.clone().native_oneshot(request(&path)).await.unwrap();
	assert_eq!(response.status, 200);
	let mut frames = response.take_stream_body().unwrap();
	let admitted = s.peer.interactive_calls();
	assert!(admitted > 0, "admission checked the Product Session online");

	s.peer.set_unavailable(true);
	for sequence in &sequences[..2] {
		let frame = tokio::time::timeout(Duration::from_secs(10), frames.next())
			.await
			.unwrap()
			.expect("an admitted stream still has a current validity check")
			.unwrap();
		let text = String::from_utf8_lossy(&frame);
		assert!(text.contains(&format!("id: {sequence}\n")), "{text}");
	}
	assert_eq!(s.peer.interactive_calls(), admitted);

	s.peer.set_unavailable(false);
	s.peer.suspend();
	let refused = app.native_oneshot(request("/api/session")).await.unwrap();
	assert_eq!(refused.status, 403);
	assert!(s.peer.interactive_calls() > admitted);
	// A per-frame browser check closes silently. The authority monitor can
	// win the race and send one terminal error. Neither may emit event three.
	tokio::time::timeout(Duration::from_secs(10), async {
		if let Some(frame) = frames.next().await {
			assert_eq!(
				&frame.unwrap()[..],
				b"event: error\ndata: event stream interrupted\n\n"
			);
			assert!(
				frames.next().await.is_none(),
				"a frame followed the terminal error"
			);
		}
	})
	.await
	.expect("the suspended stream did not close");
}

// ADR 0132: without the administrator's `resume_paused_work`, only the Run's
// person resumes a suspension-paused Run, from a browser session of the
// person's own identity that the Authentication Server confirms; a durable
// credential cannot stand in for that login. The resume rebinds the saved
// origin to the Account's current suspension epoch.
#[rstest::rstest]
#[tokio::test]
async fn after_a_plain_restore_only_the_owners_fresh_browser_session_resumes_the_run(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use sha2::Digest as _;
	let s = suspension(fixture).await;
	s.peer.suspend();
	s.pause_for("account_suspended").await;
	s.peer.restore(false);
	s.refresh().await;
	assert_eq!(s.control().await, "PAUSED");
	let app = common::application(s.f.clone()).await;
	let path = format!("/api/executions/{}/control", s.w.run);

	let (status, body) =
		common::request(&app, &s.w.alice, "POST", &path, json!({"action":"resume"})).await;
	assert_eq!(status, 403, "{body}");
	assert_eq!(s.control().await, "PAUSED");
	assert_eq!(s.origin().await, (Some(s.peer.account_id), Some(0), None));

	let (session, csrf) = ("manual-resume-session", "manual-resume-csrf");
	sqlx::query(
		"INSERT INTO dashboard_sessions \
		 (id, identity_id, token_hash, csrf_hash, provider_sid, created_at, last_activity_at, expires_at) \
		 VALUES ($1, $2, $3, $4, $5, clock_timestamp(), clock_timestamp(), clock_timestamp() + interval '1 hour')",
	)
	.bind(Uuid::new_v4())
	.bind(s.peer.source)
	.bind(common::browser_session_digest(session))
	.bind(sha2::Sha256::digest(csrf.as_bytes()).to_vec())
	.bind(s.peer.session.to_string())
	.execute(s.f.store.pool.fixture_driver())
	.await
	.unwrap();
	let before = s.peer.interactive_calls();
	let cookie = format!("__Host-aidash-session={session}");
	let context = format!("mapping:acme:{}", s.mapping);
	let resumed = common::http_response(
		&app,
		"POST",
		&path,
		&[
			("content-type", "application/json"),
			("cookie", &cookie),
			("origin", "https://127.0.0.1:8080"),
			("x-aidash-csrf", csrf),
			("x-aidash-context", &context),
		],
		json!({"action":"resume"}).to_string().as_bytes(),
	)
	.await;
	assert_eq!(
		resumed.status(),
		200,
		"{}",
		String::from_utf8_lossy(resumed.body())
	);
	assert!(
		s.peer.interactive_calls() > before,
		"the resume confirmed the Product Session online"
	);
	assert_eq!(s.control().await, "ACTIVE");
	assert_eq!(s.origin().await, (Some(s.peer.account_id), Some(1), None));
}
