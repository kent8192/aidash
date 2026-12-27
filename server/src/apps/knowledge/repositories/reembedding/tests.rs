//! Real PostgreSQL transactions, the semantic worker and an HTTP embedding endpoint.
//! Stop between preparation and activation to control the order of competing writes.
use super::*;
use crate::database::fixture::AccessFixture as _;
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use crate::{
	apps::{
		drives::repository::publish_test_file,
		execution::test_database::{DatabaseFixture, database},
		identity::services::embedding_settings_command,
		knowledge::repositories::fixture::{administrator, bounds, reference, setup_endpoint},
	},
	authorization::{Authorization, access::Access, identity::Actor},
	semantic::{self, PutEntry, Source, service},
};
use aidash_application::embedding::default_embedding;
use aidash_domain::{memory::Bounds, tenancy::TenantName};
use reinhardt::test::{
	fixtures::server::{TestServerGuard, test_server_guard},
	stub::StubRouter,
};
use rstest::rstest;
use serde_json::Value;
use std::sync::{
	Arc,
	atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::sync::Notify;

const TENANT: &str = "acme";

#[derive(Default)]
struct Provider {
	count: AtomicUsize,
	delay: AtomicBool,
	accepted: Notify,
	release: Notify,
}

struct Fixture {
	store: Store,
	thread: Uuid,
	actor: Actor,
	original: Index,
	source: semantic::Entry,
	revision: i64,
	provider: Arc<Provider>,
	_server: TestServerGuard,
}

fn document(text: &str, expected_revision: i64) -> PutEntry {
	PutEntry {
		key: "handbook".into(),
		expected_revision,
		source: Source::Memory { text: text.into() },
		agent: None,
		metadata: json!({}),
	}
}

impl Fixture {
	async fn new(database: &DatabaseFixture, bounds: Bounds) -> Self {
		let provider = Arc::new(Provider::default());
		let capture = provider.clone();
		let router = StubRouter::new()
			.post("/v1/embeddings", move |request: reinhardt::Request| {
				let input = request.json::<Value>().unwrap();
				let capture = capture.clone();
				async move {
					capture.count.fetch_add(1, Ordering::SeqCst);
					if capture.delay.load(Ordering::SeqCst) {
						capture.accepted.notify_one();
						capture.release.notified().await;
					}
					Ok(reinhardt::Response::ok()
						.with_json(&json!({
							"model":input["model"],
							"data":[{"index":0,"embedding":[1.0,0.0,0.0]}],
							"usage":{"prompt_tokens":1,"total_tokens":1}
						}))
						.unwrap())
				}
			})
			.into_server_router();
		let server = test_server_guard(router).await;
		let endpoint = format!("{}/v1", server.url);
		let (store, _, thread) = setup_endpoint(database, bounds, &endpoint).await;
		let actor = administrator(&store).await;
		let original = crate::database::run_owner(crate::database::run_root(async |outside| {
			service::get_index(outside, &store, &actor, thread).await
		}))
		.await
		.unwrap();
		crate::database::run_owner(crate::database::run_root(async |outside| {
			service::put(outside, &store, &actor, thread, document("Annual leave", 0)).await
		}))
		.await
		.unwrap();
		semantic::worker::sweep(&store).await.unwrap();
		let entries = crate::database::run_owner(crate::database::run_root(async |outside| {
			service::entries(outside, &store, &actor, thread).await
		}))
		.await
		.unwrap();
		assert_eq!(entries.len(), 1);
		let source = entries.into_iter().next().unwrap();
		assert_eq!(source.state, "READY");
		assert_eq!(provider.count.swap(0, Ordering::SeqCst), 1);
		let settings = test_root(async |outside| {
			embedding_settings_command::set(outside, &store.pool, TENANT, reference("e")).await
		})
		.await
		.unwrap();
		assert_eq!(settings.pending, Some(reference("e")));
		Self {
			store,
			thread,
			actor,
			original,
			source,
			revision: settings.revision,
			provider,
			_server: server,
		}
	}

	fn calls(&self) -> usize {
		self.provider.count.load(Ordering::SeqCst)
	}

	async fn stage(&self) -> PreparedSwitch {
		let build = prepare(&self.store, TENANT, self.revision)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(self.calls(), 1);
		build
	}

	async fn add_index(&self) -> Index {
		let thread = self
			.store
			.create_thread(
				&TenancyScope::tenant(TENANT).unwrap(),
				"alice",
				"New handbook",
			)
			.await
			.unwrap();
		crate::database::run_owner(crate::database::run_root(async |outside| {
			service::configure(
				outside,
				&self.store,
				&self.actor,
				thread.id,
				semantic::ConfigureIndex {
					expected_revision: 0,
					spec: self.original.configuration().unwrap(),
				},
			)
			.await
		}))
		.await
		.unwrap()
	}

	async fn assert_pending(&self) {
		let scope = TenancyScope::tenant(TENANT).unwrap();
		self.store
			.pool
			.atomic(&scope, async |tx| {
				let settings = embedding_settings::read(tx, TENANT).await?;
				assert_eq!(settings.active, default_embedding());
				assert_eq!(settings.pending, Some(reference("e")));
				assert_eq!(settings.revision, self.revision);
				let current = tenant_indexes(tx, TENANT).await?;
				let index = current
					.iter()
					.find(|index| index.thread_id == self.thread)
					.unwrap();
				assert_eq!(index.collection, self.original.collection);
				assert_eq!(index.revision, self.original.revision);
				let sql = Query::select()
					.column(Alias::new("collection"))
					.from(Alias::new("semantic_vectors"))
					.and_where(Expr::col("thread_id").eq(Expr::value(self.thread)))
					.and_where(Expr::col("collection").ne(self.original.collection.as_str()))
					.to_string(PostgresQueryBuilder);
				assert!(native::query(&sql).fetch_optional(tx).await?.is_none());
				Ok(())
			})
			.await
			.unwrap();
	}

	async fn expire(&self) {
		let sql = Query::update()
			.table(Alias::new("tenant_embedding_settings"))
			.value_expr(Alias::new("next_attempt"), Expr::current_timestamp())
			.and_where(Expr::col("tenant").eq(TENANT))
			.and_where(Expr::col("revision").eq(self.revision))
			.to_string(PostgresQueryBuilder);
		self.update_one(&sql).await;
	}

	async fn update_one(&self, sql: &str) {
		let scope = TenancyScope::tenant(TENANT).unwrap();
		let rows = native::query(sql)
			.execute(self.store.pool.in_scope(&scope))
			.await
			.unwrap()
			.rows_affected();
		assert_eq!(rows, 1);
	}
}

#[rstest]
#[tokio::test]
async fn only_the_current_owner_can_publish_even_after_reclaiming_the_same_revision(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let f = Fixture::new(&database, bounds).await;
	let mut results = crate::database::provider_io::map_isolated_roots([0, 1], 2, |_| {
		let store = f.store.clone();
		let revision = f.revision;
		move |outside| {
			Box::pin(async move { prepare_with_outside(&store, outside, TENANT, revision).await })
		}
	})
	.await;
	let b = results.pop().unwrap().unwrap();
	let a = results.pop().unwrap().unwrap();
	let old = match (a.unwrap(), b.unwrap()) {
		(Some(build), None) | (None, Some(build)) => build,
		_ => panic!("exactly one sweep must own the switch"),
	};
	assert_eq!(f.calls(), 1);
	f.assert_pending().await;
	f.expire().await;
	let scope = TenancyScope::tenant(TENANT).unwrap();
	assert!(matches!(
		f.store
			.pool
			.atomic(&scope, async |tx| old.claim.renew(tx).await)
			.await,
		Err(Error::Conflict(_))
	));
	let current = f.stage().await;
	assert!(matches!(
		crate::database::test_root(async |outside| old.activate(outside, &f.store).await).await,
		Err(Error::Conflict(_))
	));
	f.assert_pending().await;
	crate::database::test_root(async |outside| current.activate(outside, &f.store).await)
		.await
		.unwrap();
	crate::database::test_root(async |outside| sweep(outside, &f.store).await)
		.await
		.unwrap();
	let settings = f
		.store
		.pool
		.atomic(&scope, async |tx| {
			embedding_settings::read(tx, TENANT).await
		})
		.await
		.unwrap();
	assert_eq!(settings.revision, f.revision + 1);
	assert_eq!(settings.active, reference("e"));
	assert_eq!(settings.pending, None);
	let live = crate::database::run_owner(crate::database::run_root(async |outside| {
		service::get_index(outside, &f.store, &f.actor, f.thread).await
	}))
	.await
	.unwrap();
	assert_eq!(live.revision, f.original.revision + 1);
	assert_ne!(live.collection, f.original.collection);
	let entries = crate::database::run_owner(crate::database::run_root(async |outside| {
		service::entries(outside, &f.store, &f.actor, f.thread).await
	}))
	.await
	.unwrap();
	assert_eq!(entries[0].index_revision, live.revision);
	assert_eq!(entries[0].state, "READY");
	assert_ne!(entries[0].point_id, f.source.point_id);
	assert_eq!(
		f.calls(),
		1,
		"the second owner must adopt the saved receipt"
	);
}

#[derive(Debug)]
enum Change {
	Revoke,
	Edit,
	Delete,
	NewIndex,
	LoseReceipt,
}

#[rstest]
#[case::source_authority_revoked(Change::Revoke)]
#[case::document_replaced(Change::Edit)]
#[case::document_deleted(Change::Delete)]
#[case::another_thread_index_created(Change::NewIndex)]
#[case::receipt_removed_before_publication(Change::LoseReceipt)]
#[tokio::test]
async fn stale_preparation_leaves_the_active_generation_and_retry_intact(
	#[case] change: Change,
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let f = Fixture::new(&database, bounds).await;
	let build = f.stage().await;
	match change {
		Change::Revoke => {
			let Actor::Subject(identity) = &f.actor else {
				panic!("expected a publisher")
			};
			test_root(async |outside| {
				Authorization {
					pool: f.store.pool.clone(),
				}
				.revoke_credential(outside, TENANT, identity.credential_id)
				.await
			})
			.await
			.unwrap();
		}
		Change::Edit => {
			let updated = crate::database::run_owner(crate::database::run_root(async |outside| {
				service::put(
					outside,
					&f.store,
					&f.actor,
					f.thread,
					document("Parental leave", f.source.revision),
				)
				.await
			}))
			.await
			.unwrap();
			assert_eq!(updated.revision, f.source.revision + 1);
		}
		Change::Delete => {
			let deleted = crate::database::run_owner(crate::database::run_root(async |outside| {
				service::change(
					outside,
					&f.store,
					&f.actor,
					f.thread,
					f.source.id,
					f.source.revision,
					true,
				)
				.await
			}))
			.await
			.unwrap();
			assert!(deleted.deleted);
		}
		Change::NewIndex => {
			f.add_index().await;
		}
		Change::LoseReceipt => {
			let sql = Query::update()
				.table(Alias::new("embedding_attempts"))
				.value_expr(Alias::new("vector"), Expr::null())
				.and_where(Expr::col("tenant").eq(TENANT))
				.and_where(Expr::col("source_id").eq(Expr::value(f.source.id)))
				.and_where(Expr::col("state").eq("saved"))
				.to_string(PostgresQueryBuilder);
			f.update_one(&sql).await;
		}
	}
	assert!(
		crate::database::test_root(async |outside| build.activate(outside, &f.store).await)
			.await
			.is_err()
	);
	f.assert_pending().await;
	let sql = Query::select()
		.column(Alias::new("tenant"))
		.from(Alias::new("tenant_embedding_settings"))
		.and_where(Expr::col("tenant").eq(TENANT))
		.and_where(Expr::col("next_attempt").gt(Expr::cust("clock_timestamp()")))
		.to_string(PostgresQueryBuilder);
	let scope = TenancyScope::tenant(TENANT).unwrap();
	assert!(
		native::query(&sql)
			.fetch_optional(f.store.pool.in_scope(&scope))
			.await
			.unwrap()
			.is_some()
	);
	assert_eq!(f.calls(), 1);
}

#[rstest]
#[case::not_ready_yet(false)]
#[case::became_ready_during_thread_work(true)]
#[tokio::test]
async fn activation_uses_the_current_ready_drive_set(
	#[case] ready: bool,
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let f = Fixture::new(&database, bounds).await;
	let build = f.stage().await;
	// Exercise the actual Drive readiness query on a new publication. The
	// personal worker's status is the race input. There is no replacement
	// passage or completed build for this digest under the target model.
	let mut access = Access::begin_subject(&f.store, TENANT, "alice", false)
		.await
		.unwrap();
	let file = publish_test_file(&mut access).await;
	let sql = Query::update()
		.table(Alias::new("drive_entries"))
		.value_expr(Alias::new("indexed"), Expr::value(true))
		.and_where(Expr::col("id").eq(Expr::value(file.entry_id)))
		.to_string(PostgresQueryBuilder);
	assert_eq!(
		native::query(&sql)
			.execute(&mut **access.tx)
			.await
			.unwrap()
			.rows_affected(),
		1
	);
	let sql = Query::insert()
		.into_table(Alias::new("drive_index_requests"))
		.columns(["id", "tenant", "drive_id", "version", "requester", "state"].map(Alias::new))
		.values_panic([
			Expr::value(Uuid::now_v7()),
			Expr::value(TENANT),
			Expr::value(file.drive_id),
			Expr::value(file.version),
			Expr::value("alice"),
			Expr::value(if ready { "ready" } else { "pending" }),
		])
		.to_string(PostgresQueryBuilder);
	native::query(&sql).execute(&mut **access.tx).await.unwrap();
	access.finish(Ok(())).await.unwrap();

	let result =
		crate::database::test_root(async |outside| build.activate(outside, &f.store).await).await;
	if ready {
		assert!(matches!(result, Err(Error::Conflict(_))));
		f.assert_pending().await;
	} else {
		result.unwrap();
		let index = crate::database::run_owner(crate::database::run_root(async |outside| {
			service::get_index(outside, &f.store, &f.actor, f.thread).await
		}))
		.await
		.unwrap();
		assert_eq!(index.revision, f.original.revision + 1);
	}
	assert_eq!(f.calls(), 1);
}

async fn decision(f: &Fixture, attempt: Uuid, decision: paid::Decision) -> Result<()> {
	let scope = TenancyScope::tenant(TENANT)?;
	let answer = paid::Answer { attempt, decision };
	let update = embedding_settings::Update {
		embedding: reference("e"),
		expected_revision: f.revision,
		confirm: false,
		retry: Some(answer),
	};
	f.store
		.pool
		.atomic(&scope, async |tx| {
			embedding_settings::decide_retry(
				tx,
				TENANT,
				"alice",
				&update,
				update.retry.as_ref().unwrap(),
			)
			.await
		})
		.await
}

async fn age_dispatch(f: &Fixture) -> Uuid {
	let sql = Query::update()
		.table(Alias::new("embedding_attempts"))
		.value_expr(
			Alias::new("started_at"),
			Expr::cust("clock_timestamp() - INTERVAL '2 minutes'"),
		)
		.and_where(Expr::col("tenant").eq(TENANT))
		.and_where(Expr::col("source_id").eq(Expr::value(f.source.id)))
		.and_where(Expr::col("state").eq("sending"))
		.to_string(PostgresQueryBuilder);
	f.update_one(&sql).await;
	let scope = TenancyScope::tenant(TENANT).unwrap();
	let retry = f
		.store
		.pool
		.atomic(&scope, async |tx| {
			paid::pending(tx, TENANT, paid::Build::Switch(f.revision)).await
		})
		.await
		.unwrap()
		.unwrap();
	assert_eq!(retry.source, "thread");
	retry.attempt
}

#[rstest]
#[tokio::test]
async fn late_receipt_cannot_activate_a_cancelled_or_repeated_switch(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let f = Fixture::new(&database, bounds).await;
	f.provider.delay.store(true, Ordering::SeqCst);
	let (result, revision) = tokio::time::timeout(Duration::from_secs(10), async {
		// The rebuild has a root of its own, so it runs on a task of its own.
		let rebuilt = tokio::spawn({
			let (store, revision) = (f.store.clone(), f.revision);
			async move { rebuild(&store, TENANT, revision).await }
		});
		tokio::join!(async { rebuilt.await.unwrap() }, async {
			f.provider.accepted.notified().await;
			let attempt = age_dispatch(&f).await;
			decision(&f, attempt, paid::Decision::Decline)
				.await
				.unwrap();
			let again = test_root(async |outside| {
				embedding_settings_command::set(outside, &f.store.pool, TENANT, reference("e"))
					.await
			})
			.await
			.unwrap();
			assert_eq!(again.active, default_embedding());
			assert_eq!(again.pending, Some(reference("e")));
			assert!(again.revision > f.revision);
			for answer in [paid::Decision::Approve, paid::Decision::Decline] {
				assert!(matches!(
					decision(&f, attempt, answer).await,
					Err(Error::Conflict(_))
				));
			}
			f.provider.delay.store(false, Ordering::SeqCst);
			f.provider.release.notify_one();
			again.revision
		})
	})
	.await
	.expect("cancellation must not wait on the worker's job transaction");
	assert!(matches!(result, Err(Error::Conflict(_))));
	let scope = TenancyScope::tenant(TENANT).unwrap();
	let settings = f
		.store
		.pool
		.atomic(&scope, async |tx| {
			embedding_settings::read(tx, TENANT).await
		})
		.await
		.unwrap();
	assert_eq!(settings.active, default_embedding());
	assert_eq!(settings.revision, revision);
	assert_eq!(settings.pending, Some(reference("e")));
	let index = crate::database::run_owner(crate::database::run_root(async |outside| {
		service::get_index(outside, &f.store, &f.actor, f.thread).await
	}))
	.await
	.unwrap();
	assert_eq!(index.collection, f.original.collection);
	// Only a fresh owner can adopt that exact private receipt.
	rebuild(&f.store, TENANT, revision).await.unwrap();
	let index = crate::database::run_owner(crate::database::run_root(async |outside| {
		service::get_index(outside, &f.store, &f.actor, f.thread).await
	}))
	.await
	.unwrap();
	assert_eq!(index.revision, f.original.revision + 1);
	assert_eq!(f.calls(), 1);
}

#[rstest]
#[tokio::test]
async fn interrupted_dispatch_stays_held_after_claim_expiry_until_an_explicit_retry(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let f = Fixture::new(&database, bounds).await;
	f.provider.delay.store(true, Ordering::SeqCst);
	tokio::time::timeout(Duration::from_secs(10), async {
		tokio::select! {
			result = rebuild(&f.store, TENANT, f.revision) => panic!("provider returned early: {result:?}"),
			_ = f.provider.accepted.notified() => {}
		}
	})
	.await
	.unwrap();
	f.provider.delay.store(false, Ordering::SeqCst);
	f.provider.release.notify_one();
	f.expire().await;
	let attempt = age_dispatch(&f).await;
	crate::database::test_root(async |outside| sweep(outside, &f.store).await)
		.await
		.unwrap();
	f.assert_pending().await;
	assert_eq!(f.calls(), 1);
	decision(&f, attempt, paid::Decision::Approve)
		.await
		.unwrap();
	crate::database::test_root(async |outside| sweep(outside, &f.store).await)
		.await
		.unwrap();
	let index = crate::database::run_owner(crate::database::run_root(async |outside| {
		service::get_index(outside, &f.store, &f.actor, f.thread).await
	}))
	.await
	.unwrap();
	assert_eq!(index.revision, f.original.revision + 1);
	assert_eq!(f.calls(), 2);
	assert!(matches!(
		decision(&f, attempt, paid::Decision::Approve).await,
		Err(Error::Conflict(_))
	));
}

#[rstest]
#[tokio::test]
async fn a_replaced_claim_cannot_dispatch_after_provider_preflight(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let f = Fixture::new(&database, bounds).await;
	let scope = TenancyScope::tenant(TENANT).unwrap();
	let (old, source) = f
		.store
		.pool
		.atomic(&scope, async |tx| {
			let claim = embedding_settings::claim(tx, TENANT, f.revision)
				.await?
				.unwrap();
			Ok((claim, sources(tx, &f.original, false).await?.pop().unwrap()))
		})
		.await
		.unwrap();
	let digest = aidash_domain::semantic::indexing::content_digest("Annual leave");
	let replacement = paid::Replacement::claimed(&old, &source.entry, &source.authority, &digest);
	// Renewal changes only ownership. Neither the model nor the request,
	// source identity or settings revision can distinguish this stale send.
	let result = test_root(async |outside| {
		paid::run_index(
			outside,
			&f.store,
			Some(replacement),
			async |_outside, dispatch: Option<paid::Attempt>| {
				let current = f
					.store
					.pool
					.atomic(&scope, async |tx| old.renew(tx).await)
					.await
					.unwrap();
				f.store
					.pool
					.atomic(&scope, async |tx| current.require(tx, false).await)
					.await
					.unwrap();
				dispatch.unwrap().0.begin(None).await?;
				panic!("a superseded claim was admitted");
			},
		)
		.await
	})
	.await;
	assert!(result.is_err());
	let sql = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("embedding_attempts"))
		.and_where(Expr::col("tenant").eq(TENANT))
		.and_where(Expr::col("source_id").eq(Expr::value(f.source.id)))
		.to_string(PostgresQueryBuilder);
	assert!(
		native::query(&sql)
			.fetch_optional(f.store.pool.in_scope(&scope))
			.await
			.unwrap()
			.is_none()
	);
	assert_eq!(f.calls(), 0);
	f.expire().await;
	let staged = f.stage().await;
	crate::database::test_root(async |outside| staged.activate(outside, &f.store).await)
		.await
		.unwrap();
	assert_eq!(f.calls(), 1);
}

#[rstest]
#[tokio::test]
async fn a_slow_embedding_does_not_serialize_other_tenant_switches(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let f = Fixture::new(&database, bounds).await;
	let other = database.tenant("other").await;
	let registry =
		crate::registry::Registry::new(f.store.pool.clone(), &f.store.deployment).unwrap();
	let target = crate::database::test_root(async |outside| {
		registry
			.get(outside, &TenantName::new(TENANT).unwrap(), "e", "1.0.0")
			.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		registry
			.register(outside, &TenantName::new("other").unwrap(), target)
			.await
	})
	.await
	.unwrap();
	// Reproduce a second due switch whose last indexed document was deleted.
	// It needs only local activation. Its deadline follows the slow job's.
	let pending = Query::insert()
		.into_table(Alias::new("tenant_embedding_settings"))
		.columns(["tenant", "active", "pending", "revision", "next_attempt"].map(Alias::new))
		.values_expr(vec![
			Expr::value("other").into(),
			Expr::value(serde_json::to_value(default_embedding()).unwrap()).into(),
			Expr::value(serde_json::to_value(reference("e")).unwrap()).into(),
			Expr::value(1_i64).into(),
			Expr::current_timestamp().into(),
		])
		.expect("one value per settings column")
		.to_string(PostgresQueryBuilder);
	native::query(&pending)
		.execute(f.store.pool.in_scope(&other))
		.await
		.unwrap();
	f.provider.delay.store(true, Ordering::SeqCst);

	let observe = async {
		f.provider.accepted.notified().await;
		loop {
			let current = f
				.store
				.pool
				.atomic(&other, async |tx| {
					embedding_settings::read(tx, "other").await
				})
				.await
				.unwrap();
			if current.pending.is_none() {
				assert_eq!(current.active, reference("e"));
				assert_eq!(current.revision, 2);
				break;
			}
			tokio::time::sleep(Duration::from_millis(25)).await;
		}
		f.assert_pending().await;
		f.provider.release.notify_one();
	};
	let sweep_task = tokio::spawn({
		let store = f.store.clone();
		async move { crate::database::test_root(async |outside| sweep(outside, &store).await).await }
	});
	let (result, ()) = tokio::time::timeout(Duration::from_secs(15), async {
		let (joined, ()) = tokio::join!(sweep_task, observe);
		(joined.unwrap(), ())
	})
	.await
	.expect("a second ready Tenant must activate before the first reply");
	result.unwrap();
	let current = crate::database::run_owner(crate::database::run_root(async |outside| {
		service::get_index(outside, &f.store, &f.actor, f.thread).await
	}))
	.await
	.unwrap();
	assert_eq!(current.revision, f.original.revision + 1);
	assert_eq!(f.calls(), 1);
}

#[rstest]
#[tokio::test]
async fn an_edit_commits_during_provider_io_and_fences_the_old_result(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let mut f = Fixture::new(&database, bounds).await;
	let other = database.tenant("other").await;
	let registry =
		crate::registry::Registry::new(f.store.pool.clone(), &f.store.deployment).unwrap();
	let target = crate::database::test_root(async |outside| {
		registry
			.get(outside, &TenantName::new(TENANT).unwrap(), "e", "1.0.0")
			.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		registry
			.register(outside, &TenantName::new("other").unwrap(), target)
			.await
	})
	.await
	.unwrap();

	// The authority for acme may keep one Work connection. A second Tenant
	// can commit with the remaining one while the provider remains stalled.
	f.store.pool = crate::database::runtime::connect(&database.url, 2)
		.await
		.unwrap()
		.into_postgres()
		.unwrap()
		.into();
	f.provider.delay.store(true, Ordering::SeqCst);
	let (result, updated) = tokio::time::timeout(Duration::from_secs(10), async {
		// The rebuild has a root of its own, so it runs on a task of its own.
		let rebuilt = tokio::spawn({
			let (store, revision) = (f.store.clone(), f.revision);
			async move { rebuild(&store, TENANT, revision).await }
		});
		tokio::join!(async { rebuilt.await.unwrap() }, async {
			f.provider.accepted.notified().await;
			let changed = test_root(async |outside| {
				embedding_settings_command::set(outside, &f.store.pool, "other", reference("e"))
					.await
			})
			.await
			.unwrap();
			assert_eq!(changed.active, reference("e"));
			let committed = f
				.store
				.pool
				.atomic(&other, async |tx| {
					embedding_settings::read(tx, "other").await
				})
				.await
				.unwrap();
			assert_eq!(committed.revision, 1);
			assert_eq!(committed.active, reference("e"));
			assert_eq!(committed.pending, None);
			let updated = crate::database::run_owner(crate::database::run_root(async |outside| {
				service::put(
					outside,
					&f.store,
					&f.actor,
					f.thread,
					document("Parental leave", f.source.revision),
				)
				.await
			}))
			.await
			.unwrap();
			f.provider.delay.store(false, Ordering::SeqCst);
			f.provider.release.notify_one();
			updated
		})
	})
	.await
	.expect("the provider must not hold the active index or entry lock");
	assert!(matches!(result, Err(Error::Conflict(_))));
	f.assert_pending().await;
	let entries = crate::database::run_owner(crate::database::run_root(async |outside| {
		service::entries(outside, &f.store, &f.actor, f.thread).await
	}))
	.await
	.unwrap();
	assert_eq!(entries[0].point_id, updated.point_id);
	assert_eq!(entries[0].revision, f.source.revision + 1);
	assert_eq!(entries[0].state, "PENDING");
	assert_eq!(f.calls(), 1);
	semantic::worker::sweep(&f.store).await.unwrap();
	assert_eq!(f.calls(), 2);
	f.expire().await;
	rebuild(&f.store, TENANT, f.revision).await.unwrap();
	assert_eq!(f.calls(), 3, "the edit needs its own replacement receipt");
	let entries = crate::database::run_owner(crate::database::run_root(async |outside| {
		service::entries(outside, &f.store, &f.actor, f.thread).await
	}))
	.await
	.unwrap();
	assert_eq!(entries[0].index_revision, f.original.revision + 1);
	assert_eq!(entries[0].revision, updated.revision);
	assert_eq!(entries[0].state, "READY");
	f.store.pool.close().await;
}

#[rstest]
#[tokio::test]
async fn a_sibling_reconfiguration_prevents_a_partial_tenant_cutover(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let f = Fixture::new(&database, bounds).await;
	let sibling = f.add_index().await;
	crate::database::run_owner(crate::database::run_root(async |outside| {
		service::put(
			outside,
			&f.store,
			&f.actor,
			sibling.thread_id,
			document("Travel allowance", 0),
		)
		.await
	}))
	.await
	.unwrap();
	semantic::worker::sweep(&f.store).await.unwrap();
	assert_eq!(f.provider.count.swap(0, Ordering::SeqCst), 1);
	let old = prepare(&f.store, TENANT, f.revision)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(old.generations.len(), 2);
	assert_eq!(f.calls(), 2);

	let mut spec = sibling.configuration().unwrap();
	spec.max_results += 1;
	let changed = crate::database::run_owner(crate::database::run_root(async |outside| {
		service::configure(
			outside,
			&f.store,
			&f.actor,
			sibling.thread_id,
			semantic::ConfigureIndex {
				expected_revision: sibling.revision,
				spec,
			},
		)
		.await
	}))
	.await
	.unwrap();
	assert_eq!(changed.revision, sibling.revision + 1);
	assert!(matches!(
		crate::database::test_root(async |outside| old.activate(outside, &f.store).await).await,
		Err(Error::Conflict(_))
	));
	f.assert_pending().await;
	let current = crate::database::run_owner(crate::database::run_root(async |outside| {
		service::get_index(outside, &f.store, &f.actor, sibling.thread_id).await
	}))
	.await
	.unwrap();
	assert_eq!(current.collection, changed.collection);
	assert_eq!(current.revision, changed.revision);

	semantic::worker::sweep(&f.store).await.unwrap();
	f.expire().await;
	rebuild(&f.store, TENANT, f.revision).await.unwrap();
	let scope = TenancyScope::tenant(TENANT).unwrap();
	f.store
		.pool
		.atomic(&scope, async |tx| {
			let settings = embedding_settings::read(tx, TENANT).await?;
			assert_eq!(settings.active, reference("e"));
			assert_eq!(settings.revision, f.revision + 1);
			assert!(settings.pending.is_none());
			let indexes = tenant_indexes(tx, TENANT).await?;
			assert_eq!(indexes.len(), 2);
			for before in [&f.original, &changed] {
				let index = indexes
					.iter()
					.find(|row| row.thread_id == before.thread_id)
					.unwrap();
				assert_ne!(index.collection, before.collection);
				assert_eq!(index.revision, before.revision + 1);
				assert_eq!(
					index.configuration()?.max_results,
					before.configuration()?.max_results
				);
				let live = sources(tx, index, false).await?;
				assert_eq!(live.len(), 1);
				assert_eq!(live[0].entry.state, "READY");
				assert_eq!(live[0].entry.index_revision, index.revision);
			}
			Ok(())
		})
		.await
		.unwrap();
}

#[rstest]
#[tokio::test]
async fn returning_embedding_waits_for_reconfiguration_before_reclaim(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	use crate::apps::knowledge::repositories::{access::Lease, contention};
	let database = database.await;
	let f = Fixture::new(&database, bounds).await;
	let pending = crate::database::run_owner(crate::database::run_root(async |outside| {
		service::put(
			outside,
			&f.store,
			&f.actor,
			f.thread,
			document("Updated leave", 1),
		)
		.await
	}))
	.await
	.unwrap();
	f.provider.delay.store(true, Ordering::SeqCst);
	let repository = crate::bootstrap::semantic_indexing_repository(&f.store);
	let vector = crate::bootstrap::semantic_transport(&f.store);
	let worker = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			aidash_application::semantic::process(outside, &repository, &vector, pending.id).await
		},
	));
	let writer = async {
		f.provider.accepted.notified().await;
		// Stop configuration between its Thread lock and active entry locks
		// only after the worker has reached the provider call.
		let (gate_pid_tx, gate_pid_rx) = tokio::sync::oneshot::channel();
		let (release_tx, release_rx) = tokio::sync::oneshot::channel();
		let gate_store = f.store.clone();
		let gate_thread = f.thread;
		let gate_task = tokio::spawn(async move {
			crate::database::run_owner(crate::database::run_root(async |outside| {
				Lease::scoped_within(
					outside,
					&gate_store,
					&TenancyScope::tenant(TENANT).unwrap(),
					async |gate| {
						service::index(gate.tx(), gate_thread, true).await.unwrap();
						let holder = contention::pid(gate).await;
						gate_pid_tx.send(holder).unwrap();
						release_rx.await.unwrap();
						Ok(())
					},
				)
				.await
				.unwrap();
			}))
			.await;
		});
		let holder = gate_pid_rx.await.unwrap();
		let mut spec = f.original.configuration().unwrap();
		spec.auto_context = !spec.auto_context;
		let configure = tokio::spawn({
			let store = f.store.clone();
			let actor = f.actor.clone();
			let thread = f.thread;
			let expected_revision = f.original.revision;
			async move {
				crate::database::run_owner(crate::database::run_root(async |outside| {
					service::configure(
						outside,
						&store,
						&actor,
						thread,
						semantic::ConfigureIndex {
							expected_revision,
							spec,
						},
					)
					.await
				}))
				.await
			}
		});
		let release = async {
			let config_pid = contention::waiter(&f.store, holder).await;
			f.provider.release.notify_one();
			contention::waiter(&f.store, config_pid).await;
			release_tx.send(()).unwrap();
			gate_task.await.unwrap();
		};
		let (changed, ()) = tokio::join!(configure, release);
		assert_eq!(changed.unwrap().unwrap().revision, f.original.revision + 1);
	};
	let (processed, ()) = tokio::time::timeout(Duration::from_secs(30), async {
		tokio::join!(worker, writer)
	})
	.await
	.unwrap();
	assert!(processed.unwrap());
	let entries = crate::database::run_owner(crate::database::run_root(async |outside| {
		service::entries(outside, &f.store, &f.actor, f.thread).await
	}))
	.await
	.unwrap();
	assert_eq!(entries[0].state, "PENDING");
	assert_ne!(entries[0].point_id, pending.point_id);
	let sql = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("semantic_vectors"))
		.and_where(Expr::col("id").eq(Expr::value(pending.point_id)))
		.to_string(PostgresQueryBuilder);
	assert!(
		native::query(&sql)
			.fetch_optional(
				f.store
					.pool
					.in_scope(&TenancyScope::tenant(TENANT).unwrap())
			)
			.await
			.unwrap()
			.is_none()
	);
}

#[rstest]
#[case::saved(true)]
#[case::blocked(false)]
#[tokio::test]
async fn unsent_switch_preserves_embedding_calls(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	#[case] saved: bool,
) {
	let database = database.await;
	let f = Fixture::new(&database, bounds).await;
	let build = f.stage().await;
	let point = &build.generations[0].points[0];
	if !saved {
		let sql = Query::update()
			.table(Alias::new("embedding_attempts"))
			.value_expr(Alias::new("state"), Expr::value("uncertain"))
			.value_expr(Alias::new("vector"), Expr::value(Option::<Value>::None))
			.and_where(Expr::col("source_id").eq(Expr::value(f.source.id)))
			.to_string(PostgresQueryBuilder);
		f.update_one(&sql).await;
	}
	let replacement = paid::Replacement::claimed(
		&build.claim,
		&point.source.entry,
		&point.source.authority,
		point.digest.as_ref().unwrap(),
	);
	let embedding_calls = AtomicUsize::new(0);
	let result = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			paid::run_reserved_index(
				outside,
				&f.store,
				Some(replacement),
				async |_| {
					embedding_calls.fetch_add(1, Ordering::SeqCst);
					Ok(None)
				},
				async |_, _| panic!("unsent replacement reached provider"),
			)
			.await
		},
	))
	.await;
	if saved {
		assert_eq!(result.unwrap(), vec![1.0, 0.0, 0.0]);
	} else {
		assert!(result.is_err());
	}
	assert_eq!(embedding_calls.load(Ordering::SeqCst), 0);
}
