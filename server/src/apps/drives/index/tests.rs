//! Exercise the real publication, policy, provider and PostgreSQL commit boundaries.
use super::*;
use crate::database::fixture::AccessFixture as _;
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use crate::{
	apps::{
		execution::test_database, identity::services::embedding_settings_command,
		registry::repositories::Registry,
	},
	authorization::{Authorization, access::Access},
};
use aidash_application::{drive::Change, ports::blob_store::BlobStore};
use aidash_domain::{
	capabilities::Digest,
	drive::{NewFile, PublishBase},
	nodes::NodeName,
	tenancy::TenantName,
};
use aidash_integrations::blob_store::LocalBlobStore;
use reinhardt::test::{fixtures::server::test_server_guard, stub::StubRouter};
use serde_json::{Value, json};
use sha2::Digest as _;
use std::sync::{Arc, Mutex};

mod documents;
mod publication;

const TENANT: &str = "acme";
const TARGET: &str = "fixture-embedding@1.0.0";

struct Fixture {
	store: Store,
	blobs: Arc<LocalBlobStore>,
	_directory: tempfile::TempDir,
	database: test_database::DatabaseFixture,
}

fn policy(alice: bool) -> Value {
	let mut policy = json!({
		"tenant":TENANT,
		"subjects":{"bob":{"kind":"user"}},
		"policies":[{"id":"work","effect":"allow","subjects":{"any":true},
					"actions":["*"],"resources":{"kinds":["*"]}}]
	});
	if alice {
		policy["subjects"]["alice"] = json!({"kind":"user"});
	}
	policy
}

fn reference(version: &str) -> EmbeddingRef {
	EmbeddingRef {
		id: "fixture-embedding".into(),
		version: version.into(),
	}
}

impl Fixture {
	async fn new(database: test_database::DatabaseFixture, endpoint: &str) -> Self {
		let pool = database.pool().await;
		let mut store = Store::from_pool(
			pool.fixture_driver().clone(),
			"aidash://drive-test".parse().unwrap(),
		)
		.await
		.unwrap();
		let directory = tempfile::tempdir().unwrap();
		let blobs = Arc::new(LocalBlobStore::new(directory.path()).unwrap());
		store.capabilities = store.capabilities.clone().with_blob_store(blobs.clone());
		store.keyless.permit_origin_of(endpoint).unwrap();
		let fixture = Self {
			store,
			blobs,
			_directory: directory,
			database,
		};
		fixture.setup_tenant(TENANT, endpoint).await;
		fixture
	}

	async fn restart(&self, endpoint: &str) -> Store {
		let pool = self.database.pool().await;
		let mut store = Store::from_pool(
			pool.fixture_driver().clone(),
			"aidash://drive-test".parse().unwrap(),
		)
		.await
		.unwrap();
		store.capabilities = store
			.capabilities
			.clone()
			.with_blob_store(self.blobs.clone());
		store.keyless.permit_origin_of(endpoint).unwrap();
		store
	}

	async fn setup_tenant(&self, tenant: &str, endpoint: &str) {
		self.database.tenant(tenant).await;
		let store = &self.store;
		let pool = self.database.pool().await;
		let mut bundle = policy(true);
		bundle["tenant"] = json!(tenant);
		Authorization { pool }
			.replace(
				tenant,
				0,
				serde_json::from_value(bundle).unwrap(),
				"fixture",
			)
			.await
			.unwrap();
		let registry = Registry::new(store.pool.clone(), &store.deployment)
			.unwrap()
			.with_keyless_origins(store.keyless.clone());
		for (version, model_version) in [("1.0.0", "1"), ("2.0.0", "2")] {
			let definition = json!({
				"id":"fixture-embedding","version":version,"kind":"embedding",
				"name":{"en":"Fixture embedding"},"description":{"en":"Local embedding fixture"},
				"config":{"provider":"openai_compatible","endpoint":format!("{endpoint}/v1"),
					"model":"fixture","model_version":model_version,"dimensions":3,"inputs":["text"]}
			});
			test_root(async |outside| {
				registry
					.register(
						outside,
						&TenantName::new(tenant).unwrap(),
						serde_json::from_value(definition).unwrap(),
					)
					.await
			})
			.await
			.unwrap();
		}
		let settings = test_root(async |outside| {
			embedding_settings_command::set(outside, &store.pool, tenant, reference("1.0.0")).await
		})
		.await
		.unwrap();
		assert_eq!(embedding_key(&settings.active), TARGET);
	}

	async fn access(&self, who: &str) -> Access {
		Access::begin_subject(&self.store, TENANT, who, false)
			.await
			.unwrap()
	}

	async fn publish(&self, prefix: &str, count: usize) -> Pending {
		self.publish_for(TENANT, prefix, count).await
	}

	async fn publish_for(&self, tenant: &str, prefix: &str, count: usize) -> Pending {
		let mut access = Access::begin_subject(&self.store, tenant, "alice", false)
			.await
			.unwrap();
		let (drive, grant) = db::drive(&mut access, &NodeName::derived(tenant), true)
			.await
			.unwrap();
		let mut changes = Vec::new();
		for n in 1..=count {
			changes.push(
				self.put(
					&mut access,
					format!("{prefix}-{n}.txt"),
					format!("{prefix} input {n}"),
				)
				.await,
			);
		}
		self.commit_files(access, drive, grant, changes).await
	}

	async fn put(&self, access: &mut Access, path: String, body: String) -> Change {
		let tenant = access.identity.tenant.clone();
		let bytes = body.into_bytes();
		let digest = Digest::from_bytes(sha2::Sha256::digest(&bytes).into());
		let size = bytes.len() as i64;
		self.blobs
			.put_if_absent(
				&tenant,
				digest,
				size as u64,
				Box::pin(std::io::Cursor::new(bytes)),
			)
			.await
			.unwrap();
		db::insert(
			access.tx.as_mut(),
			"core_blobs",
			["tenant", "digest", "size", "storage_generation"],
			[
				tenant.into(),
				digest.to_string().into(),
				size.into(),
				1_i64.into(),
			],
		)
		.await
		.unwrap();
		Change::Put {
			path,
			digest: digest.to_string(),
			size,
			media_type: "text/plain".into(),
			index: true,
		}
	}

	async fn commit_files(
		&self,
		access: Access,
		drive: db::Drive,
		grant: db::Grant,
		changes: Vec<Change>,
	) -> Pending {
		self.commit_at(
			access,
			drive,
			grant,
			changes,
			PublishBase::New(NewFile::New),
		)
		.await
	}

	async fn commit_at(
		&self,
		mut access: Access,
		drive: db::Drive,
		grant: db::Grant,
		changes: Vec<Change>,
		base: PublishBase,
	) -> Pending {
		let result = db::publish(
			access.tx.native_mut(),
			&drive,
			&grant,
			&base,
			changes,
			db::Provenance {
				author: "alice",
				requester: "alice",
				run_id: None,
				operation_id: None,
				task_id: None,
				sources: None,
			},
		)
		.await;
		let db::Publication::Published { version } = access.finish(result).await.unwrap() else {
			panic!("expected new files")
		};
		self.request_in(&grant.tenant, version.version).await
	}

	async fn request_in(&self, tenant: &str, version: i64) -> Pending {
		let mut tx = self
			.store
			.pool
			.begin(&TenancyScope::tenant(tenant).unwrap())
			.await
			.unwrap();
		let request = db::rows::<Pending>(
			tx.as_mut(),
			db::select("drive_index_requests", tenant).and_where(db::col("version").eq(version)),
		)
		.await
		.unwrap()
		.pop()
		.unwrap();
		tx.commit().await.unwrap();
		request
	}

	async fn hits(&self, who: &str) -> Vec<Hit> {
		let mut access = self.access(who).await;
		let (key, _) = config(access.tx.as_mut(), TENANT).await.unwrap();
		// Use the provider fixture's unit vector to read the actual active
		// passages without adding query traffic to its dispatch count.
		let result = ranked_hits(
			&mut access,
			&db::select("drives", TENANT),
			"semantic only",
			Some((key, vec![1., 0., 0.])),
			100,
		)
		.await;
		access.finish(result).await.unwrap()
	}

	async fn rows<T: serde::de::DeserializeOwned>(
		&self,
		query: &reinhardt::query::SelectStatement,
	) -> Vec<T> {
		let mut tx = self
			.store
			.pool
			.begin(&TenancyScope::tenant(TENANT).unwrap())
			.await
			.unwrap();
		let rows = db::rows(tx.as_mut(), query).await.unwrap();
		tx.commit().await.unwrap();
		rows
	}

	async fn request(&self, version: i64) -> Pending {
		self.request_in(TENANT, version).await
	}

	async fn claim(&self, request: &Pending) -> staging::Plan {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				with_request_lock(outside, &self.store, request, async |tx| {
					let settings = embedding_settings::read(tx.as_mut(), TENANT).await?;
					let plan = staging::claim(
						tx.as_mut(),
						TENANT,
						IndexWork::Personal(request),
						TARGET.into(),
						settings.revision,
					)
					.await?
					.expect("plan claimed");
					Ok(plan)
				})
				.await
				.unwrap()
				.unwrap()
			},
		))
		.await
	}

	async fn entry(&self, request: &Pending) -> db::Entry {
		self.rows::<db::Entry>(
			db::select("drive_entries", TENANT)
				.and_where(db::col("added_in_version").eq(request.version)),
		)
		.await
		.pop()
		.unwrap()
	}

	async fn records(&self, table: &str) -> Vec<Value> {
		self.rows::<Value>(&db::select(table, TENANT)).await
	}

	async fn prompts(&self, who: &str) -> Vec<consent::Prompt> {
		self.status(who).await.0
	}

	async fn status(&self, who: &str) -> (Vec<consent::Prompt>, Vec<Progress>) {
		let mut access = self.access(who).await;
		let (drive, grant) = db::drive(&mut access, &NodeName::derived(TENANT), false)
			.await
			.unwrap();
		let result = consent::status(&mut access, drive.id, &grant).await;
		access.finish(result).await.unwrap()
	}

	async fn answer(
		&self,
		who: &str,
		id: Uuid,
		attempt: Uuid,
		decision: paid::Decision,
	) -> Result<()> {
		let mut access = self.access(who).await;
		let (drive, grant) = db::drive(&mut access, &NodeName::derived(TENANT), false).await?;
		let result = consent::decide(
			&mut access,
			&drive,
			&grant,
			id,
			&paid::Answer { attempt, decision },
		)
		.await;
		access.finish(result).await
	}
}

async fn assert_idle(store: &Store) {
	// Pool returns are asynchronous. With the work parked, no request should
	// retain a connection or a transaction while awaiting a human.
	tokio::time::timeout(std::time::Duration::from_secs(3), async {
		loop {
			if [&store.pool, &store.control_pool].iter().all(|pool| {
				let usage = pool.usage();
				usage.open as usize == usage.idle
			}) {
				return;
			}
			tokio::task::yield_now().await;
		}
	})
	.await
	.expect("waiting for consent held a database connection");
}

async fn provider_losing_reply(
	lose: usize,
) -> (
	reinhardt::test::fixtures::server::TestServerGuard,
	Arc<Mutex<Vec<String>>>,
) {
	provider_with_pause(lose, None).await
}

#[derive(Default)]
struct Pause {
	received: tokio::sync::Notify,
	resume: tokio::sync::Notify,
}

async fn provider_with_pause(
	lose: usize,
	pause: Option<Arc<Pause>>,
) -> (
	reinhardt::test::fixtures::server::TestServerGuard,
	Arc<Mutex<Vec<String>>>,
) {
	let log = Arc::new(Mutex::new(Vec::new()));
	let received = log.clone();
	let router = StubRouter::new()
		.post("/v1/embeddings", move |request: reinhardt::Request| {
			let input = request.json::<Value>().unwrap();
			let mut calls = received.lock().unwrap();
			calls.push(input["input"].as_str().unwrap().to_string());
			let response = if calls.len() == lose {
				// The upstream accepted this billable input. Its vector never arrived.
				json!({"unexpected":true})
			} else {
				json!({
					"model":input["model"],
					"data":[{"index":0,"embedding":[1.0,0.0,0.0]}],
					"usage":{"prompt_tokens":1,"total_tokens":1}
				})
			};
			let pause = pause.clone().filter(|_| input["input"] == "slow input 1");
			async move {
				if let Some(pause) = pause {
					pause.received.notify_one();
					pause.resume.notified().await;
				}
				Ok(reinhardt::Response::ok().with_json(&response).unwrap())
			}
		})
		.into_server_router();
	(test_server_guard(router).await, log)
}

#[rstest::rstest]
#[tokio::test]
async fn lost_fortieth_reply_preserves_work_and_stops_only_its_publication(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	let (provider, log) = provider_losing_reply(40).await;
	let f = Fixture::new(database.await, &provider.url).await;
	let first = f.publish("batch", 100).await;

	// Act through the actual worker tick. The 39 receipts are private.
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	let calls = log.lock().unwrap().clone();
	assert_eq!(calls.len(), 40);
	let records = f.records("embedding_attempts").await;
	assert_eq!(
		records
			.iter()
			.filter(|row| row["vector"] == json!([1.0, 0.0, 0.0]))
			.count(),
		39
	);
	assert_eq!(
		records
			.iter()
			.filter(|row| row["state"] == "uncertain")
			.count(),
		1
	);
	assert!(f.records("drive_passages").await.is_empty());
	assert_eq!(f.records("budget_spend").await[0]["unpriced_calls"], 40);
	let (mut prompts, progress) = f.status("alice").await;
	assert_eq!(progress.len(), 1);
	assert_eq!(
		(progress[0].version, progress[0].prepared, progress[0].total),
		(first.version, 39, 100)
	);
	assert!(f.status("bob").await.1.is_empty());
	assert_eq!(f.records("drive_index_parts").await.len(), 39);
	assert!(f.hits("alice").await.is_empty());
	let prompt = prompts.pop().unwrap();
	assert_eq!(prompt.id, first.id);
	let expected_path = format!("batch-{}.txt", calls[39].split_whitespace().last().unwrap());
	assert_eq!(prompt.path, Some(expected_path));
	assert_eq!(prompt.retry.cost_micros, None);
	let attempt = prompt.retry.attempt;
	assert!(f.prompts("bob").await.is_empty());
	assert!(matches!(
		f.answer("bob", first.id, attempt, paid::Decision::Approve)
			.await,
		Err(Error::NotFound(_))
	));
	let mut access = f.access("alice").await;
	let (drive, grant) = db::drive(&mut access, &NodeName::derived(TENANT), false)
		.await
		.unwrap();
	let ordinary = confirm(access.tx.as_mut(), drive.id, &grant, first.id).await;
	assert!(matches!(
		access.finish(ordinary).await,
		Err(Error::NotFound(_))
	));

	// A stale worker may have selected the request before it was paused.
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| process(&f.store, outside, &first).await,
	))
	.await
	.unwrap();
	assert_idle(&f.store).await;
	let other = f.publish("independent", 1).await;
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	assert_eq!(f.request(other.version).await.state.as_str(), "ready");
	assert_eq!(f.request(first.version).await.state.as_str(), "pending");
	assert_eq!(f.records("drive_passages").await.len(), 1);
	assert_eq!(log.lock().unwrap().len(), 41);
	let (left, right) = tokio::join!(
		f.answer("alice", first.id, attempt, paid::Decision::Approve),
		f.answer("alice", first.id, attempt, paid::Decision::Approve),
	);
	assert!(matches!(
		(left, right),
		(Ok(()), Err(Error::Conflict(_))) | (Err(Error::Conflict(_)), Ok(()))
	));
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	assert_eq!(f.request(first.version).await.state.as_str(), "ready");
	assert!(f.prompts("alice").await.is_empty());
	assert_eq!(f.records("drive_passages").await.len(), 101);
	assert!(f.records("drive_index_parts").await.is_empty());
	assert!(f.status("alice").await.1.is_empty());
	let all = log.lock().unwrap().clone();
	assert_eq!(all.len(), 102);
	assert_eq!(all.iter().collect::<BTreeSet<_>>().len(), 101);
	assert_eq!(all[41], calls[39]);
	let records = f.records("embedding_attempts").await;
	let decision = records.iter().find(|r| r["id"] == json!(attempt)).unwrap();
	assert_eq!(decision["decided_by"], "alice");
	assert_eq!(decision["state"], "consumed");
	assert_eq!(
		records
			.iter()
			.filter(|r| r["approval"] == json!(attempt))
			.count(),
		1
	);
}

fn part(entry: &db::Entry, owner: &paid::DriveOwner, ordinal: i64) -> paid::Portion {
	paid::Portion::drive(
		TARGET,
		entry.id,
		&entry.file,
		ordinal,
		"same input",
		owner.clone(),
	)
}

#[rstest::rstest]
#[case::before_decision(false)]
#[case::after_decision(true)]
#[tokio::test]
async fn crashed_worker_needs_a_decision_but_a_late_receipt_prevents_dispatch(
	#[case] approve: bool,
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	let f = Fixture::new(database.await, "http://127.0.0.1:9").await;
	let request = f.publish("crash", 1).await;
	let entry = f.entry(&request).await;
	let owner = f.claim(&request).await.claim.owner;
	let build = paid::Build::Drive(request.id);
	// A refusal in provider preflight precedes any possible charge.
	let refused = test_root(async |outside| {
		paid::run(
			outside,
			&f.store,
			TENANT,
			build,
			part(&entry, &owner, 0),
			async |_, _| {
				Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::PolicyDenied,
				))
			},
		)
		.await
	})
	.await;
	assert!(matches!(&refused, Err(error) if error.is_forbidden()));
	assert!(f.records("embedding_attempts").await.is_empty());

	// Drop the sender just beyond the durable dispatch boundary, without
	// running its error path. A second process sees the committed intent.
	let (sent, receipt) = tokio::sync::oneshot::channel();
	let late = tokio::select! {
		result=test_root(async |outside|paid::run(outside,&f.store,TENANT,build,part(&entry,&owner,0),async move |_outside, paid::Attempt(dispatch)| {
			dispatch.begin(None).await?;
			assert!(sent.send(dispatch).is_ok());
			std::future::pending().await
		}).await) => panic!("unexpected completion: {result:?}"),
		late=receipt=>late.unwrap(),
	};
	let records = f.records("embedding_attempts").await;
	assert_eq!(records.len(), 1);
	assert_eq!(records[0]["state"], "sending");
	let id: Uuid = serde_json::from_value(records[0]["id"].clone()).unwrap();
	assert!(f.prompts("alice").await.is_empty());
	assert!(matches!(
		f.answer("alice", request.id, id, paid::Decision::Approve)
			.await,
		Err(Error::Conflict(_))
	));
	let mut tx = f
		.store
		.pool
		.begin(&TenancyScope::tenant(TENANT).unwrap())
		.await
		.unwrap();
	db::update(
		tx.as_mut(),
		"embedding_attempts",
		TENANT,
		id,
		[(
			"started_at",
			Expr::value(chrono::Utc::now() - chrono::Duration::minutes(10)).into(),
		)],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(f.prompts("alice").await[0].retry.attempt, id);
	// Time alone must not let the remaining passages proceed.
	assert!(
		test_root(async |outside| paid::run(
			outside,
			&f.store,
			TENANT,
			build,
			part(&entry, &owner, 1),
			async |_, _| { panic!("started another paid operation while paused") }
		)
		.await)
		.await
		.is_err()
	);
	if approve {
		f.answer("alice", request.id, id, paid::Decision::Approve)
			.await
			.unwrap();
	}
	let expected = vec![0.0, 1.0, 0.0];
	late.received(None, &expected).await.unwrap();
	assert!(f.prompts("alice").await.is_empty());
	assert!(matches!(
		f.answer("alice", request.id, id, paid::Decision::Decline)
			.await,
		Err(Error::Conflict(_))
	));
	let reused = test_root(async |outside| {
		paid::run(
			outside,
			&f.store,
			TENANT,
			build,
			part(&entry, &owner, 0),
			async |_, _| panic!("late result must be reused"),
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(reused, expected);
	assert_eq!(f.records("embedding_attempts").await.len(), 1);
	assert_eq!(f.records("budget_spend").await[0]["unpriced_calls"], 1);
}

/// A receipt whose transaction lost its connection may have been stored. The
/// same owner must not write another record over it (#2015).
#[rstest::rstest]
#[tokio::test]
async fn a_receipt_that_ended_without_confirmation_is_not_followed_by_a_write(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	let database = database.await;
	let f = Fixture::new(database, "http://127.0.0.1:9").await;
	// Only the superuser may end the server role's connection.
	let admin = test_database::admin_pool(f.store.pool.fixture_driver()).await;
	let request = f.publish("severed", 1).await;
	let entry = f.entry(&request).await;
	let owner = f.claim(&request).await.claim.owner;
	let pool = &admin;
	let result = test_root(async |outside| {
		paid::run(
			outside,
			&f.store,
			TENANT,
			paid::Build::Drive(request.id),
			part(&entry, &owner, 0),
			async move |outside, paid::Attempt(dispatch)| {
				dispatch.begin(Some(&mut *outside)).await?;
				let mut held = pool.begin().await.unwrap();
				sqlx::raw_sql("LOCK TABLE embedding_attempts IN ACCESS EXCLUSIVE MODE")
					.execute(&mut *held)
					.await
					.unwrap();
				let sever = async {
					loop {
						let severed: Vec<bool> = sqlx::query_scalar(
							"SELECT pg_terminate_backend(pid) FROM pg_locks \
							 WHERE NOT granted AND relation = 'embedding_attempts'::regclass",
						)
						.fetch_all(pool)
						.await
						.unwrap();
						if !severed.is_empty() {
							break;
						}
						tokio::time::sleep(std::time::Duration::from_millis(10)).await;
					}
				};
				let vector = [0.0, 1.0, 0.0];
				let (received, ()) =
					tokio::join!(dispatch.received(Some(&mut *outside), &vector), sever);
				held.rollback().await.unwrap();
				assert!(received.is_err());
				assert!(!outside.is_usable());
				received.map(|()| Vec::new())
			},
		)
		.await
	})
	.await;
	assert!(result.is_err());
	let records = f.records("embedding_attempts").await;
	assert_eq!(records.len(), 1);
	assert_eq!(records[0]["state"], "sending");
}

#[rstest::rstest]
#[tokio::test]
async fn competing_senders_cannot_spend_the_same_approval_twice(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	let f = Fixture::new(database.await, "http://127.0.0.1:9").await;
	let request = f.publish("contended", 1).await;
	let entry = f.entry(&request).await;
	let owner = f.claim(&request).await.claim.owner;
	let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
	let sent = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
	let invoke = || {
		let (barrier, sent) = (barrier.clone(), sent.clone());
		async move |_: &mut aidash_application::OutsideTx,
		            paid::Attempt(dispatch): paid::Attempt| {
			barrier.wait().await;
			dispatch.begin(None).await?;
			sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
			Err(aidash_application::Error::Unavailable("reply lost".into()))
		}
	};
	let build = paid::Build::Drive(request.id);
	let race = || async {
		// Both preflights have passed when the barrier opens.
		let (left, right) = tokio::join!(
			async {
				tokio::spawn({
					let (store, entry, owner, invoke) =
						(f.store.clone(), entry.clone(), owner.clone(), invoke());
					async move {
						test_root(async |outside| {
							paid::run(
								outside,
								&store,
								TENANT,
								build,
								part(&entry, &owner, 0),
								invoke,
							)
							.await
						})
						.await
					}
				})
				.await
				.unwrap()
			},
			test_root(async |outside| paid::run(
				outside,
				&f.store,
				TENANT,
				build,
				part(&entry, &owner, 0),
				invoke()
			)
			.await)
		);
		assert!(left.is_err() && right.is_err());
	};
	race().await;
	assert_eq!(sent.load(std::sync::atomic::Ordering::SeqCst), 1);
	let first = f.prompts("alice").await[0].retry.attempt;
	f.answer("alice", request.id, first, paid::Decision::Approve)
		.await
		.unwrap();
	race().await;
	assert_eq!(sent.load(std::sync::atomic::Ordering::SeqCst), 2);
	let second = f.prompts("alice").await[0].retry.attempt;
	assert_ne!(first, second);
	assert!(matches!(
		f.answer("alice", request.id, first, paid::Decision::Approve)
			.await,
		Err(Error::Conflict(_))
	));
	assert_eq!(f.records("embedding_attempts").await.len(), 2);
	assert_eq!(f.records("budget_spend").await[0]["unpriced_calls"], 2);

	// A dispatch refused before it was sent spends neither budget nor consent.
	f.answer("alice", request.id, second, paid::Decision::Approve)
		.await
		.unwrap();
	let before = f.records("embedding_attempts").await;
	let refused = test_root(async |outside| {
		paid::run(
			outside,
			&f.store,
			TENANT,
			build,
			part(&entry, &owner, 0),
			async move |_outside, paid::Attempt(dispatch)| {
				dispatch.begin(None).await?;
				dispatch.withdraw(None).await?;
				Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::PolicyDenied,
				))
			},
		)
		.await
	})
	.await;
	assert!(matches!(&refused, Err(error) if error.is_forbidden()));
	let after = f.records("embedding_attempts").await;
	assert_eq!(after.len(), before.len());
	assert!(before.iter().all(|row| after.contains(row)), "{after:?}");
	assert_eq!(f.records("budget_spend").await[0]["unpriced_calls"], 2);
	race().await;
	assert_eq!(sent.load(std::sync::atomic::Ordering::SeqCst), 3);
}

#[rstest::rstest]
#[case::decline(false)]
#[case::confirmed_access_loss(true)]
#[tokio::test]
async fn personal_pause_survives_silence_then_ends_without_removing_the_old_index(
	#[case] revoke: bool,
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	let (provider, log) = provider_losing_reply(3).await;
	let f = Fixture::new(database.await, &provider.url).await;
	let previous = f.publish("previous", 1).await;
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	assert_eq!(f.request(previous.version).await.state.as_str(), "ready");
	let request = f.publish("paused", 2).await;
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	let attempt = f.prompts("alice").await[0].retry.attempt;
	let mut access = f.access("alice").await;
	access.mark_peer_unavailable("aidash://test/remote");
	let result = consent::verified(&access, false);
	assert!(matches!(
		access.finish(result).await,
		Err(Error::Unavailable(_))
	));
	assert_eq!(f.request(request.version).await.state.as_str(), "pending");
	assert_eq!(f.prompts("alice").await[0].retry.attempt, attempt);
	let expected = if revoke {
		Authorization {
			pool: f.store.pool.clone(),
		}
		.replace(
			TENANT,
			1,
			serde_json::from_value(policy(false)).unwrap(),
			"fixture",
		)
		.await
		.unwrap();
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| process(&f.store, outside, &request).await,
		))
		.await
		.unwrap();
		"access_lost"
	} else {
		f.answer("alice", request.id, attempt, paid::Decision::Decline)
			.await
			.unwrap();
		"declined"
	};
	// A previously selected item cannot restart a terminated request.
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| process(&f.store, outside, &request).await,
	))
	.await
	.unwrap();
	assert_eq!(f.request(request.version).await.state.as_str(), expected);
	assert_eq!(f.request(previous.version).await.state.as_str(), "ready");
	assert_eq!(f.records("drive_entries").await.len(), 3);
	assert_eq!(f.records("drive_passages").await.len(), 1);
	let records = f.records("embedding_attempts").await;
	assert_eq!(records.len(), 3);
	assert_eq!(
		records
			.iter()
			.filter(|row| row["vector"].is_array())
			.count(),
		2
	);
	assert_eq!(log.lock().unwrap().len(), 3);
	if !revoke {
		// Same file, new path, new publication. The previous refusal is
		// spending evidence, never permission to send the input again.
		let lost = records
			.iter()
			.find(|row| row["id"] == json!(attempt))
			.unwrap();
		let mut access = f.access("alice").await;
		let (drive, grant) = db::drive(&mut access, &NodeName::derived(TENANT), true)
			.await
			.unwrap();
		let entry = db::rows::<db::Entry>(
			access.tx.as_mut(),
			db::select("drive_entries", TENANT).and_where(db::col("id").eq(Expr::value(
				serde_json::from_value::<Uuid>(lost["source_id"].clone()).unwrap(),
			))),
		)
		.await
		.unwrap()
		.pop()
		.unwrap();
		let copy = f
			.commit_files(
				access,
				drive,
				grant,
				vec![Change::Put {
					path: "copy.txt".into(),
					digest: entry.file.digest,
					size: entry.file.size,
					media_type: entry.file.media_type,
					index: true,
				}],
			)
			.await;
		crate::database::test_root(async |outside| tick(outside, &f.store).await)
			.await
			.unwrap();
		let prompt = f.prompts("alice").await.pop().unwrap();
		assert_eq!(prompt.id, copy.id);
		assert_eq!(prompt.path.as_deref(), Some("copy.txt"));
		assert_ne!(prompt.retry.attempt, attempt);
		assert_eq!(log.lock().unwrap().len(), 3);
		assert!(matches!(
			f.answer("alice", copy.id, attempt, paid::Decision::Approve)
				.await,
			Err(Error::Conflict(_))
		));
		f.answer(
			"alice",
			copy.id,
			prompt.retry.attempt,
			paid::Decision::Approve,
		)
		.await
		.unwrap();
		crate::database::test_root(async |outside| tick(outside, &f.store).await)
			.await
			.unwrap();
		assert_eq!(log.lock().unwrap().len(), 4);
		assert_eq!(f.request(copy.version).await.state.as_str(), "ready");
		assert_eq!(f.request(request.version).await.state.as_str(), "declined");
	}
}

async fn switch_answer(
	f: &Fixture,
	revision: i64,
	attempt: Uuid,
	decision: paid::Decision,
) -> Result<()> {
	let update = embedding_settings::Update {
		embedding: reference("2.0.0"),
		expected_revision: revision,
		confirm: false,
		retry: Some(paid::Answer { attempt, decision }),
	};
	f.store
		.pool
		.atomic(&TenancyScope::tenant(TENANT)?, async |tx| {
			embedding_settings::decide_retry(
				tx,
				TENANT,
				"bob",
				&update,
				update.retry.as_ref().unwrap(),
			)
			.await
		})
		.await
}

#[rstest::rstest]
#[tokio::test]
async fn switch_decline_does_not_clear_ambiguity_for_the_same_target_in_a_new_revision(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	use crate::apps::knowledge::repositories::reembedding;
	let (provider, log) = provider_losing_reply(2).await;
	let f = Fixture::new(database.await, &provider.url).await;
	let request = f.publish("original", 1).await;
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	assert_eq!(f.request(request.version).await.state.as_str(), "ready");
	let target = reference("2.0.0");
	let select = || {
		test_root(async |outside| {
			embedding_settings_command::set(outside, &f.store.pool, TENANT, reference("2.0.0"))
				.await
		})
	};
	let first = select().await.unwrap();
	assert_eq!(first.pending.as_ref(), Some(&target));
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	let records = f.records("embedding_attempts").await;
	let lost = records
		.iter()
		.find(|row| row["state"] == "uncertain")
		.unwrap();
	let attempt = serde_json::from_value(lost["id"].clone()).unwrap();
	assert_eq!(lost["build"], format!("switch/{}", first.revision));
	assert!(f.prompts("alice").await.is_empty());
	// An already prepared Thread item observes the Drive pause before
	// entering its provider or reserving a further call.
	let thread_entry = crate::apps::knowledge::serializers::contracts::Entry {
		id: Uuid::new_v4(),
		thread_id: Uuid::new_v4(),
		key: "cars".into(),
		source: json!({"kind":"memory","text":"cars"}),
		agent: None,
		metadata: json!({}),
		revision: 1,
		point_id: Uuid::new_v4(),
		index_revision: 1,
		deleted: false,
		state: "READY".into(),
		attempts: 0,
		last_error: None,
		created_by: "alice".into(),
		updated_at: chrono::Utc::now(),
	};
	let thread = paid::Replacement {
		tenant: TENANT.into(),
		revision: first.revision,
		portion: paid::Portion::thread(&embedding_key(&target), &thread_entry, "cars"),
	};
	assert!(
		test_root(async |outside| paid::run_index(
			outside,
			&f.store,
			Some(thread),
			async |_, _| { panic!("Thread work crossed the Drive pause") }
		)
		.await)
		.await
		.is_err()
	);
	assert_idle(&f.store).await;
	// Host confirmation is still allowed as an idempotent model choice.
	assert_eq!(select().await.unwrap().revision, first.revision);
	assert!(matches!(
		test_root(async |outside| embedding_settings_command::set(
			outside,
			&f.store.pool,
			TENANT,
			reference("1.0.0")
		)
		.await)
		.await,
		Err(Error::Conflict(_))
	));
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	test_root(async |outside| reembedding::sweep(outside, &f.store).await)
		.await
		.unwrap();
	assert_eq!(f.records("drive_passages").await.len(), 1);
	assert_eq!(log.lock().unwrap().len(), 2);
	switch_answer(&f, first.revision, attempt, paid::Decision::Decline)
		.await
		.unwrap();
	let cancelled = &f.records("tenant_embedding_settings").await[0];
	assert!(cancelled["pending"].is_null());
	assert_eq!(cancelled["active"]["version"], "1.0.0");
	assert_eq!(f.records("drive_passages").await.len(), 1);

	let second = select().await.unwrap();
	assert!(second.revision > first.revision);
	assert_eq!(second.pending.as_ref(), Some(&target));
	assert!(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				with_pending_lock(
					outside,
					&f.store,
					TENANT,
					&target,
					first.revision,
					async |_| Ok(()),
				)
				.await
			}
		))
		.await
		.unwrap()
		.is_none()
	);
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	let records = f.records("embedding_attempts").await;
	assert_eq!(records.len(), 3);
	let held = records
		.iter()
		.find(|row| row["state"] == "uncertain")
		.unwrap();
	let fresh: Uuid = serde_json::from_value(held["id"].clone()).unwrap();
	assert_ne!(fresh, attempt);
	assert_eq!(held["origin"], json!(attempt));
	assert_eq!(log.lock().unwrap().len(), 2);
	for decision in [paid::Decision::Approve, paid::Decision::Decline] {
		assert!(matches!(
			switch_answer(&f, first.revision, attempt, decision).await,
			Err(Error::Conflict(_))
		));
		assert!(matches!(
			switch_answer(&f, second.revision, attempt, decision).await,
			Err(Error::Conflict(_))
		));
	}
	switch_answer(&f, second.revision, fresh, paid::Decision::Approve)
		.await
		.unwrap();
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	test_root(async |outside| reembedding::sweep(outside, &f.store).await)
		.await
		.unwrap();
	let current = &f.records("tenant_embedding_settings").await[0];
	assert!(current["pending"].is_null());
	assert_eq!(current["active"]["version"], "2.0.0");
	assert_eq!(log.lock().unwrap().len(), 3);
	let records = f.records("embedding_attempts").await;
	assert_eq!(
		records
			.iter()
			.filter(|r| r["approval"] == json!(fresh))
			.count(),
		1
	);
	assert_eq!(
		records.iter().filter(|r| r["decided_by"] == "bob").count(),
		2
	);
}

#[rstest::rstest]
#[tokio::test]
async fn switch_keeps_even_completed_drive_batches_private_until_activation(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	use crate::apps::knowledge::repositories::reembedding;
	let (provider, log) = provider_losing_reply(usize::MAX).await;
	let f = Fixture::new(database.await, &provider.url).await;
	let request = f.publish("library", 17).await;
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	assert_eq!(f.request(request.version).await.state.as_str(), "ready");
	let target = reference("2.0.0");
	let settings = test_root(async |outside| {
		embedding_settings_command::set(outside, &f.store.pool, TENANT, target.clone()).await
	})
	.await
	.unwrap();
	assert_eq!(settings.pending.as_ref(), Some(&target));

	// A switch processes at most 16 files a tick. Even an old reader that
	// knows only the public cache must see no incomplete replacement.
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	assert_eq!(log.lock().unwrap().len(), 33);
	let visible = f.records("drive_passages").await;
	assert_eq!(visible.len(), 17);
	assert!(visible.iter().all(|row| row["embedding_key"] == TARGET));
	assert_eq!(f.records("drive_index_files").await.len(), 17);

	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	assert_eq!(log.lock().unwrap().len(), 34);
	assert_eq!(f.records("drive_passages").await.len(), 17);
	assert_eq!(
		f.records("tenant_embedding_settings").await[0]["active"]["version"],
		"1.0.0"
	);
	test_root(async |outside| reembedding::sweep(outside, &f.store).await)
		.await
		.unwrap();
	assert_eq!(
		f.records("tenant_embedding_settings").await[0]["active"]["version"],
		"2.0.0"
	);
	let visible = f.records("drive_passages").await;
	assert_eq!(visible.len(), 34);
	assert_eq!(
		visible
			.iter()
			.filter(|p| p["embedding_key"] == embedding_key(&target))
			.count(),
		17
	);
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	assert_eq!(log.lock().unwrap().len(), 34);
}

#[rstest::rstest]
#[tokio::test]
async fn exhausted_indexing_requires_explicit_retry_and_rechecks_cost(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	let (provider, log) = provider_losing_reply(40).await;
	let f = Fixture::new(database.await, &provider.url).await;
	let first = f.publish("limited", 1).await;
	for _ in 0..aidash_domain::retry::MAX_FAILURES {
		let current = f.request(first.version).await;
		assert_eq!(current.state, IndexState::Pending);
		crate::database::test_root(async |outside| defer(outside, &f.store, &current).await)
			.await
			.unwrap();
	}
	let failed = f.request(first.version).await;
	assert_eq!(failed.state, IndexState::Failed);
	assert_eq!(failed.attempts, aidash_domain::retry::MAX_FAILURES);
	// Neither an old selection nor a fresh sweep may spend more.
	crate::database::test_root(async |outside| process(&f.store, outside, &first).await)
		.await
		.unwrap();
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	assert!(log.lock().unwrap().is_empty());
	let mut access = f.access("alice").await;
	let (drive, grant) = db::drive(&mut access, &NodeName::derived(TENANT), false)
		.await
		.unwrap();
	let retry = confirm(access.tx.as_mut(), drive.id, &grant, first.id).await;
	access.finish(retry).await.unwrap();
	let retried = f.request(first.version).await;
	assert_eq!((retried.state, retried.attempts), (IndexState::Pending, 0));
}
