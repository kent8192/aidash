//! Receiving trust is owned by actual HTTP admission and PostgreSQL CAS. Crypto
//! details are covered by capability; this fixture owns persistence/lifecycle.
#![allow(clippy::disallowed_methods)] // This fixture verifies persisted key transitions.
#[path = "../../execution/tests/support/fixtures.rs"]
mod common;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::federation::Federation;
use common::{bootstrap, cleanup};
use serde_json::{Value, json};
use uuid::Uuid;
const SOURCE: &str = "aidash://source";
async fn credential(f: &Federation, _app: &common::TestApplication, tenant: &str) -> Uuid {
	let issued = common::issued_credential(&f.store, tenant, "alice").await;
	issued["credential"]["id"]
		.as_str()
		.unwrap()
		.parse()
		.unwrap()
}

async fn viewer(
	f: &Federation,
	app: &common::TestApplication,
) -> (&'static str, Uuid, common::Source) {
	let source = common::register_source(f, app, SOURCE, "acme").await;
	let id = credential(f, app, "acme").await;
	let (status, mapping) = common::set_peer_mapping(
		f,
		"acme",
		"alice",
		json!({
			"node":source.receiver.node,"source_node":source.address(),"source_subject":"source-subject",
			"credential_id":id,"enabled":true,"expected_revision":0,
		}),
	)
	.await;
	assert_eq!(status, 200, "{mapping}");
	("source-subject", id, source)
}

use aidash_application::federation::key::{DeploymentKey, Signing};
use aidash_application::{
	federation::inbound::{self, RequestDigest},
	ports::federation::inbound::{InboundRepository, ReceivingKeyOwner},
};
use aidash_capability::{
	InMemorySigner, TokenSigner,
	federation::{
		FederationClaims, body_digest,
		rollover::{RolloverClaims, mint_transition},
	},
};
use aidash_domain::{
	nodes::{
		DeploymentKeyId, NodeAddress, NodeName,
		keys::{PublicDeploymentKey, RolloverSchedule},
	},
	tenancy::TenantName,
};
use aidash_integrations::federation::key::FileDeploymentKey;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use secrecy::ExposeSecret;

fn successor() -> InMemorySigner {
	let temporary = InMemorySigner::new("temporary".into(), [9; 32]);
	InMemorySigner::new(
		DeploymentKeyId::of_public_key(&temporary.public_key().to_bytes()).to_string(),
		[9; 32],
	)
}

async fn proof(predecessor: &dyn DeploymentKey, successor: &InMemorySigner, now: u64) -> String {
	mint_transition(
		&RolloverClaims {
			deployment: SOURCE.into(),
			predecessor_kid: predecessor.key_id().to_string(),
			successor_kid: successor.kid().into(),
			successor_public_key: URL_SAFE_NO_PAD.encode(successor.public_key().to_bytes()),
			published_at: now - 90_000,
			activates_at: now - 3_600,
			retires_at: now - 3_600 + 604_800,
		},
		&Signing(predecessor),
	)
	.await
	.unwrap()
}

async fn token(
	signer: &dyn TokenSigner,
	sender: &str,
	receiver: &str,
	subject: &str,
	request: &RequestDigest<'_>,
	proof: Option<String>,
	now: u64,
) -> String {
	FederationClaims {
		iss: SOURCE.into(),
		sub: sender.into(),
		aud: receiver.into(),
		subject: subject.into(),
		iat: now,
		exp: now + 60,
		jti: Uuid::new_v4(),
		kid: signer.kid().into(),
		protocol: aidash_domain::federation::protocol::CURRENT.into(),
		method: request.method.into(),
		path: request.path.into(),
		body: body_digest(request.body),
		transition: proof,
	}
	.mint(signer)
	.await
	.unwrap()
	.expose_secret()
	.to_owned()
}

async fn post(app: &common::TestApplication, raw: &str, body: &Value) -> (u16, Value) {
	let response = common::peering::post_as(
		&app.client(),
		"unused",
		common::peering::Bearer::Raw(raw),
		"unused",
		"/federation/v0.1/scoped/discover",
		body,
	)
	.await;
	(
		response.status_code(),
		response.json_value().unwrap_or(Value::Null),
	)
}

#[path = "../../execution/tests/support/federation_clock.rs"]
mod federation_clock;
use federation_clock::Clock;

#[rstest::rstest]
#[tokio::test]
async fn receiving_rollover_survives_discovery_outage_restart(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	bootstrap(&f, &app, "http://localhost:1").await;
	let (_, _, source) = viewer(&f, &app).await;
	let predecessor = FileDeploymentKey::load(&source.remote.key.path).unwrap();
	let sender = NodeAddress::parse(&source.address()).unwrap();
	let receiver = source.receiver.clone();
	let endpoint = source.remote.endpoint.clone();
	drop(source); // Actual well-known endpoint is now unavailable.
	assert!(
		reqwest::Client::new()
			.get(format!("{endpoint}/.well-known/aidash"))
			.send()
			.await
			.is_err()
	);
	let next = successor();
	let now = chrono::Utc::now().timestamp() as u64;
	let proof = proof(&predecessor, &next, now).await;
	let owner = ReceivingKeyOwner::Registration {
		tenant: TenantName::new("acme").unwrap(),
		node: receiver.node.clone(),
		source_node: sender.clone(),
	};
	let subject_first = json!({"search":{}});
	let pred = token(
		&Signing(&predecessor),
		&sender.to_string(),
		&receiver.to_string(),
		"source-subject",
		&RequestDigest {
			method: "POST",
			path: "/scoped/discover",
			body: subject_first.to_string().as_bytes(),
		},
		None,
		now,
	)
	.await;
	let (status, first) = post(&app, &pred, &subject_first).await;
	assert_eq!(status, 200, "{first}");
	let body = subject_first;

	let before = test_root(async |outside| f.receiving_keys(outside, &owner).await)
		.await
		.unwrap()
		.unwrap();

	let bad = token(
		&next,
		&sender.to_string(),
		&receiver.to_string(),
		"source-subject",
		&RequestDigest {
			method: "DELETE",
			path: "/scoped/discover",
			body: body.to_string().as_bytes(),
		},
		Some(proof.clone()),
		now,
	)
	.await;
	assert_eq!(post(&app, &bad, &body).await.0, 401);
	assert_eq!(
		test_root(async |outside| f.receiving_keys(outside, &owner).await)
			.await
			.unwrap()
			.unwrap(),
		before
	);
	let raw = token(
		&next,
		&sender.to_string(),
		&receiver.to_string(),
		"source-subject",
		&RequestDigest {
			method: "POST",
			path: "/scoped/discover",
			body: body.to_string().as_bytes(),
		},
		Some(proof.clone()),
		now,
	)
	.await;
	let (status, page) = post(&app, &raw, &body).await;
	assert_eq!(status, 200, "{page}");
	let learned = test_root(async |outside| f.receiving_keys(outside, &owner).await)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(learned.keys.current.key_id.as_str(), next.kid());
	assert_eq!(learned.keys_revision, before.keys_revision + 1);
	assert_eq!(
		test_root(async |outside| f
			.registration(
				outside,
				&TenantName::new("acme").unwrap(),
				&receiver.node,
				&sender
			)
			.await)
		.await
		.unwrap()
		.unwrap()
		.revision,
		1
	);
	// The same token again is a replay and is refused (#989). A fresh token
	// carrying the same rollover proof is a duplicate request: it is answered
	// and does not advance the keys again.
	assert_eq!(post(&app, &raw, &body).await.0, 401);
	let duplicate = token(
		&next,
		&sender.to_string(),
		&receiver.to_string(),
		"source-subject",
		&RequestDigest {
			method: "POST",
			path: "/scoped/discover",
			body: body.to_string().as_bytes(),
		},
		Some(proof.clone()),
		now,
	)
	.await;
	let (status, page) = post(&app, &duplicate, &body).await;
	assert_eq!(status, 200, "{page}");
	assert_eq!(
		test_root(async |outside| f.receiving_keys(outside, &owner).await)
			.await
			.unwrap()
			.unwrap(),
		learned
	);
	let history: i64 =
		sqlx::query_scalar("SELECT count(*) FROM node_registration_history WHERE tenant='acme'")
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(history, 1);

	let mut restarted = f.clone();
	restarted.store = aidash_server::store::Store::from_pool(
		sqlx::PgPool::connect(&url).await.unwrap(),
		f.config.deployment.clone(),
	)
	.await
	.unwrap();
	common::peering::carry_over(&mut restarted, &f);
	let after_overlap = now + 604_800;
	let clock = Clock(&restarted, after_overlap);
	let raw = token(
		&next,
		&sender.to_string(),
		&receiver.to_string(),
		"source-subject",
		&RequestDigest {
			method: "POST",
			path: "/scoped/discover",
			body: body.to_string().as_bytes(),
		},
		None,
		after_overlap,
	)
	.await;
	let body_bytes = body.to_string();
	let digest = RequestDigest {
		method: "POST",
		path: "/scoped/discover",
		body: body_bytes.as_bytes(),
	};
	let admitted = aidash_server::database::test_root(async |outside| {
		inbound::accept(
			outside,
			inbound::Inbound {
				receiver: receiver.clone(),
				sender: sender.clone(),
				subject: "source-subject".into(),
				proof: inbound::Proof::Token(raw),
			},
			&digest,
			&clock,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(admitted.sender, sender);
	let old_raw = token(
		&Signing(&predecessor),
		&sender.to_string(),
		&receiver.to_string(),
		"source-subject",
		&RequestDigest {
			method: "POST",
			path: "/scoped/discover",
			body: body.to_string().as_bytes(),
		},
		None,
		after_overlap,
	)
	.await;
	assert!(matches!(
		aidash_server::database::test_root(async |outside| inbound::accept(
			outside,
			inbound::Inbound {
				receiver: receiver.clone(),
				sender: sender.clone(),
				subject: "source-subject".into(),
				proof: inbound::Proof::Token(old_raw)
			},
			&digest,
			&clock
		)
		.await)
		.await,
		Err(aidash_application::Error::Unauthorized)
	));
	restarted.store.pool.close().await;
	restarted.store.control_pool.close().await;
	drop(app);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn receiving_cas_preserves_concurrent_disable_quarantine_and_newer_keys(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	bootstrap(&f, &app, "http://localhost:1").await;
	let source = common::register_source(&f, &app, SOURCE, "acme").await;
	let owner = ReceivingKeyOwner::Registration {
		tenant: TenantName::new("acme").unwrap(),
		node: source.receiver.node.clone(),
		source_node: NodeAddress::parse(&source.address()).unwrap(),
	};
	let initial = test_root(async |outside| f.receiving_keys(outside, &owner).await)
		.await
		.unwrap()
		.unwrap();
	let next = successor();
	let mut candidate = initial.keys.clone();
	candidate
		.accept_successor(
			&initial.keys.current.key_id,
			PublicDeploymentKey::new(
				DeploymentKeyId::parse(next.kid()).unwrap(),
				next.public_key().to_bytes(),
			)
			.unwrap(),
			RolloverSchedule::new(chrono::Utc::now() - chrono::Duration::hours(25)).unwrap(),
			chrono::Utc::now(),
		)
		.unwrap();
	let (one, two) = tokio::join!(
		async {
			tokio::spawn({
				let (f, owner, revision, candidate) = (
					f.clone(),
					owner.clone(),
					initial.keys_revision,
					candidate.clone(),
				);
				async move {
					test_root(async |outside| {
						f.advance_keys(outside, &owner, revision, 1, &candidate)
							.await
					})
					.await
				}
			})
			.await
			.unwrap()
		},
		test_root(async |outside| f
			.advance_keys(outside, &owner, initial.keys_revision, 1, &candidate)
			.await)
	);
	assert_ne!(one.unwrap(), two.unwrap(), "exactly one CAS wins");
	let current = test_root(async |outside| f.receiving_keys(outside, &owner).await)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(current.keys_revision, initial.keys_revision + 1);
	assert!(
		!test_root(async |outside| f
			.advance_keys(outside, &owner, initial.keys_revision, 1, &candidate)
			.await)
		.await
		.unwrap()
	);

	let name = NodeName::derived("permission-edit").to_string();
	let source_node = source.remote.node(&name);
	let path = common::peering::registration_path("acme", source.receiver.node.as_str());
	let (status, body) =
		common::administer_node(&f, "acme", &path, source.remote.registration(&name)).await;
	assert_eq!(status, 200, "{body}");
	let edit_owner = ReceivingKeyOwner::Registration {
		tenant: TenantName::new("acme").unwrap(),
		node: source.receiver.node.clone(),
		source_node: NodeAddress::parse(&source_node).unwrap(),
	};
	// Create the Mapping before holding the registration row: its setup takes
	// Tenant authority, which the concurrent key advancement also holds.
	let administrator = common::BrowserMapping::new(&f, "acme", "alice").await;
	let mut blocker = f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	let pid: i32 = aidash_server::database::native::query_scalar("SELECT pg_backend_pid()")
		.scalar_one(&mut *blocker)
		.await
		.unwrap();
	{
		use reinhardt::query::{Alias, Expr, ExprTrait as _, Query};
		aidash_server::database::lock_order::scalar_one::<i32>(
			blocker.as_mut(),
			aidash_server::database::lock_order::LockResource::NodeRegistrations,
			vec![aidash_server::database::lock_order::LockKey::Text(format!(
				"{}:{source_node}",
				source.receiver.node
			))],
			aidash_server::database::lock_order::LockMode::Update,
			None,
			Query::select()
				.expr(Expr::value(1_i32))
				.from(Alias::new("node_registrations"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value("acme")))
				.and_where(
					Expr::col(Alias::new("source_node")).eq(Expr::value(source_node.as_str())),
				)
				.to_owned(),
		)
		.await
		.unwrap();
	}
	let owned_f = f.clone();
	let owned_owner = edit_owner.clone();
	let owned_candidate = candidate.clone();
	let advancement = tokio::spawn(async move {
		test_root(async |outside| {
			owned_f
				.advance_keys(outside, &owned_owner, 1, 1, &owned_candidate)
				.await
		})
		.await
	});
	common::wait_for_blocked(&f.store.pool, pid, 1).await;
	let mut input = source.remote.registration(&name);
	input["expected_revision"] = json!(1);
	input["atomic_transactions"] = json!(true);
	// Registrations are Tenant administration, held through a Mapping (#484).
	let edit = tokio::spawn(async move { administrator.send("POST", &path, input).await });
	common::wait_for_blocked(&f.store.pool, pid, 2).await;
	blocker.commit().await.unwrap();
	assert!(advancement.await.unwrap().unwrap());
	let (status, edited) = edit.await.unwrap();
	assert_eq!(status, 200, "{edited}");
	assert_eq!(edited["key_id"], next.kid());
	assert_eq!(edited["revision"], 2);
	assert_eq!(edited["atomic_transactions"], true);
	let retained = test_root(async |outside| f.receiving_keys(outside, &edit_owner).await)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(retained.keys.current.key_id.as_str(), next.kid());
	assert_eq!(retained.keys_revision, 2);

	// Each negative control uses fresh, valid predecessor trust and candidate,
	// so refusing cannot be explained by a duplicate or retired predecessor.

	for failure in ["auth_revision", "keys_revision", "disable", "quarantine"] {
		let name = NodeName::derived(failure).to_string();
		let source_node = source.remote.node(&name);
		let (status, body) = common::administer_node(
			&f,
			"acme",
			&common::peering::registration_path("acme", source.receiver.node.as_str()),
			source.remote.registration(&name),
		)
		.await;
		assert_eq!(status, 200, "{body}");
		let scoped_owner = ReceivingKeyOwner::Registration {
			tenant: TenantName::new("acme").unwrap(),
			node: source.receiver.node.clone(),
			source_node: NodeAddress::parse(&source_node).unwrap(),
		};
		match failure {
			"auth_revision" => {
				sqlx::query(
					"UPDATE node_registrations SET revision=2 WHERE tenant='acme' AND source_node=$1",
				)
				.bind(&source_node)
				.execute(f.store.pool.fixture_driver())
				.await
				.unwrap();
				assert!(
					!test_root(async |outside| f
						.advance_keys(outside, &scoped_owner, 1, 1, &candidate)
						.await)
					.await
					.unwrap()
				);
				assert!(
					test_root(async |outside| f
						.advance_keys(outside, &scoped_owner, 1, 2, &candidate)
						.await)
					.await
					.unwrap()
				);
			}
			"keys_revision" => {
				sqlx::query(
					"UPDATE node_registrations SET keys_revision=2 WHERE tenant='acme' AND source_node=$1",
				)
				.bind(&source_node)
				.execute(f.store.pool.fixture_driver())
				.await
				.unwrap();
				assert!(
					!test_root(async |outside| f
						.advance_keys(outside, &scoped_owner, 1, 1, &candidate)
						.await)
					.await
					.unwrap()
				);
				assert!(
					test_root(async |outside| f
						.advance_keys(outside, &scoped_owner, 2, 1, &candidate)
						.await)
					.await
					.unwrap()
				);
			}
			_ => {
				let mut writer = f.store.pool.fixture_driver().begin().await.unwrap();
				let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
					.fetch_one(&mut *writer)
					.await
					.unwrap();
				let mut quarantined = initial.keys.clone();
				quarantined.quarantine();
				if failure == "disable" {
					sqlx::query("UPDATE node_registrations SET enabled=false,revision=2 WHERE tenant='acme' AND source_node=$1").bind(&source_node).execute(&mut *writer).await.unwrap();
				} else {
					sqlx::query("UPDATE node_registrations SET source_keys=$1,keys_revision=2 WHERE tenant='acme' AND source_node=$2").bind(serde_json::to_string(&quarantined).unwrap()).bind(&source_node).execute(&mut *writer).await.unwrap();
				}
				let owned_f = f.clone();
				let owned_owner = scoped_owner.clone();
				let owned_candidate = candidate.clone();
				let stale = tokio::spawn(async move {
					test_root(async |outside| {
						owned_f
							.advance_keys(outside, &owned_owner, 1, 1, &owned_candidate)
							.await
					})
					.await
				});
				common::wait_for_blocked(&f.store.pool, pid, 1).await;
				writer.commit().await.unwrap();
				assert!(!stale.await.unwrap().unwrap(), "{failure}");
				if failure == "disable" {
					assert!(
						!test_root(async |outside| f
							.advance_keys(outside, &scoped_owner, 1, 2, &candidate)
							.await)
						.await
						.unwrap()
					);
					assert_eq!(
						test_root(async |outside| f.receiving_keys(outside, &scoped_owner).await)
							.await
							.unwrap()
							.unwrap()
							.keys,
						initial.keys
					);
				} else {
					assert!(
						!test_root(async |outside| f
							.advance_keys(outside, &scoped_owner, 2, 1, &candidate)
							.await)
						.await
						.unwrap()
					);
					assert_eq!(
						test_root(async |outside| f.receiving_keys(outside, &scoped_owner).await)
							.await
							.unwrap()
							.unwrap()
							.keys,
						quarantined
					);
				}
			}
		}
	}

	drop(source);
	drop(app);
	cleanup(f, &url, &schema).await;
}
