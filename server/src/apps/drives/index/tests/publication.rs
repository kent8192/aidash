//! Isolation, recovery and visibility at the public cache boundary.
use super::*;
use crate::database::leased_settlement::{SettlementClock, SettlementPolicy};
use crate::database::test_root;

/// Publishes on a task root of its own, as the indexing sweep does.
async fn publish_now(store: &Store, request: &Pending, claim: &staging::Claim) -> Result<()> {
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| publish(store, outside, request, claim).await,
	))
	.await
}

#[test]
fn pinned_input_foreign_key_matches_the_staging_columns() {
	use crate::apps::drives::models::DriveIndexInput;
	use reinhardt::db::orm::Model;

	// Pinning and admission use physical columns. Resolve the ORM's logical
	// constraint fields to the same composite key as migration 0077.
	let fields = DriveIndexInput::field_metadata();
	let columns = DriveIndexInput::constraint_fields("drive_index_inputs_build_id_fkey")
		.expect("the input must reference its build")
		.into_iter()
		.map(|name| {
			fields
				.iter()
				.find(|field| field.name == name)
				.expect("each foreign key field must be persisted")
				.db_column_name()
		})
		.collect::<Vec<_>>();
	assert_eq!(columns, ["tenant", "build_id"]);
}

#[test]
fn identical_bytes_are_reusable_only_under_the_same_interpretation() {
	let mut file = aidash_domain::drive::File {
		path: "notes.txt".into(),
		digest: aidash_domain::semantic::indexing::content_digest("notes"),
		size: 5,
		media_type: "text/plain".into(),
		added_in_version: 1,
	};
	// Keep the legacy plain-text key across renames and publications.
	assert_eq!(staging::cache_key(TARGET, &file), TARGET);
	file.path = "copy.txt".into();
	file.added_in_version += 1;
	assert_eq!(staging::cache_key(TARGET, &file), TARGET);
	file.media_type = "application/octet-stream".into();
	let unsupported = staging::cache_key(TARGET, &file);
	file.path = "code.rs".into();
	let text = staging::cache_key(TARGET, &file);
	file.path = "notes.docx".into();
	let document = staging::cache_key(TARGET, &file);
	let keys = BTreeSet::from([TARGET.to_owned(), unsupported, text, document]);
	assert_eq!(keys.len(), 4);
	assert!(!keys.contains(&staging::cache_key("fixture-embedding@2.0.0", &file)));
}

#[rstest::rstest]
#[tokio::test]
async fn copies_share_passages_but_unsupported_files_do_not_inherit_text(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	let (provider, log) = provider_losing_reply(usize::MAX).await;
	let f = Fixture::new(database.await, &provider.url).await;
	let mut access = f.access("alice").await;
	let (drive, grant) = db::drive(&mut access, &NodeName::derived(TENANT), true)
		.await
		.unwrap();
	let original = f.put(&mut access, "one.txt".into(), "shared".into()).await;
	let copy = |name: &str, media: &str| {
		let mut change = original.clone();
		let Change::Put {
			path, media_type, ..
		} = &mut change
		else {
			unreachable!()
		};
		*path = name.to_owned();
		*media_type = media.to_owned();
		change
	};
	let changes = vec![
		original.clone(),
		copy("two.txt", "text/plain"),
		copy("raw.bin", "application/octet-stream"),
	];
	let request = f.commit_files(access, drive, grant, changes).await;
	crate::database::test_root(async |outside| {
		crate::database::test_root(outside, async |outside| tick(outside, &f.store).await).await
	})
	.await
	.unwrap();
	assert_eq!(f.request(request.version).await.state, "ready");
	assert_eq!(log.lock().unwrap().as_slice(), &["shared"]);
	let hits = f.hits("alice").await;
	assert_eq!(
		hits.iter().map(|h| h.path.as_str()).collect::<Vec<_>>(),
		["one.txt", "two.txt"]
	);
	let files = f
		.rows::<db::Entry>(&db::select("drive_entries", TENANT))
		.await
		.into_iter()
		.map(|e| e.file)
		.collect::<Vec<_>>();
	let mut access = f.access("alice").await;
	let (drive, grant) = db::drive(&mut access, &NodeName::derived(TENANT), true)
		.await
		.unwrap();
	let states = file_states(access.tx.as_mut(), TENANT, drive.id, &files)
		.await
		.unwrap();
	assert_eq!(states.len(), 3);
	let raw = states.iter().find(|row| row.path == "raw.bin").unwrap();
	assert_eq!(raw.state, "not_indexed");
	assert!(raw.reason.as_deref().unwrap().contains("not indexed"));
	let later = f
		.commit_files(access, drive, grant, vec![copy("later.txt", "text/plain")])
		.await;
	let plan = f.claim(&later).await;
	assert!(plan.missing.is_empty());
	publish_now(&f.store, &later, &plan.claim).await.unwrap();
	assert_eq!(f.hits("alice").await.len(), 3);
	assert_eq!(log.lock().unwrap().len(), 1);
}

#[rstest::rstest]
#[tokio::test]
async fn slow_provider_releases_business_rows_and_another_tenant_finishes(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	let pause = Arc::new(Pause::default());
	let (provider, log) = provider_with_pause(usize::MAX, Some(pause.clone())).await;
	let f = Fixture::new(database.await, &provider.url).await;
	f.setup_tenant("neighbor", &provider.url).await;
	let first = f.publish("slow", 1).await;
	let other = f.publish_for("neighbor", "unrelated", 1).await;
	let observe = async {
		pause.received.notified().await;
		let mut tx = f
			.store
			.pool
			.begin_elsewhere(&TenancyScope::tenant(TENANT).unwrap())
			.await
			.unwrap();
		for (table, resource) in [
			("drives", crate::database::lock_order::LockResource::Drives),
			(
				"drive_entries",
				crate::database::lock_order::LockResource::DriveEntries,
			),
			(
				"drive_index_requests",
				crate::database::lock_order::LockResource::DriveIndexRequests,
			),
			(
				"drive_index_builds",
				crate::database::lock_order::LockResource::DriveIndexBuilds,
			),
			(
				"drive_index_inputs",
				crate::database::lock_order::LockResource::DriveIndexInputs,
			),
			(
				"tenant_embedding_settings",
				crate::database::lock_order::LockResource::TenantEmbeddingSettings,
			),
		] {
			let locked = crate::database::lock_order::query_all(
				tx.as_mut(),
				resource,
				vec![crate::database::lock_order::LockKey::All],
				crate::database::lock_order::LockMode::Update,
				Some(crate::database::lock_order::NonBlocking::Nowait),
				db::select(table, TENANT).to_owned(),
				None,
				None,
			)
			.await
			.unwrap();
			assert_eq!(locked.len(), 1, "expected one unlocked {table} row");
		}
		tx.commit().await.unwrap();
		loop {
			if f.request_in("neighbor", other.version).await.state == "ready" {
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(10)).await;
		}
		assert_eq!(f.request(first.version).await.state, "pending");
		assert!(f.records("drive_passages").await.is_empty());
		pause.resume.notify_one();
	};
	let (worker, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
		tokio::join!(
			crate::database::test_root(async |outside| tick(outside, &f.store).await),
			observe
		)
	})
	.await
	.expect("the slow provider blocked the neighboring Tenant");
	worker.unwrap();
	assert_eq!(f.request(first.version).await.state, "ready");
	assert_eq!(log.lock().unwrap().len(), 2);
	assert_idle(&f.store).await;
}

#[rstest::rstest]
#[tokio::test]
async fn last_file_failure_then_restart_publishes_only_surviving_versions(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	use aidash_domain::drive::BaseVersion;
	let (provider, log) = provider_losing_reply(5).await;
	let f = Fixture::new(database.await, &provider.url).await;
	let previous = f.publish("previous", 1).await;
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	let batch = f.publish("report", 4).await;
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	let first = log.lock().unwrap().clone();
	assert_eq!(first.len(), 5);
	assert_eq!(f.records("drive_index_parts").await.len(), 3);
	assert_eq!(f.records("drive_passages").await.len(), 1);
	let hits = f.hits("alice").await;
	assert_eq!(hits.len(), 1);
	assert_eq!(hits[0].version, previous.version);
	let prompt = f.prompts("alice").await.pop().unwrap();

	// Delete one completed input and replace a second at its original
	// path. The fourth input still needs consent. Discovery order is by id.
	let path = |n: usize| format!("report-{}.txt", first[n].split_whitespace().last().unwrap());
	let mut access = f.access("alice").await;
	let (drive, grant) = db::drive(&mut access, &NodeName::derived(TENANT), true)
		.await
		.unwrap();
	let replacement = f.put(&mut access, path(2), "new edition".into()).await;
	let base = PublishBase::Paths(BTreeMap::from([
		(path(1), BaseVersion::Version(batch.version)),
		(path(2), BaseVersion::Version(batch.version)),
	]));
	let next = f
		.commit_at(
			access,
			drive,
			grant,
			vec![Change::Trash { path: path(1) }, replacement],
			base,
		)
		.await;
	let restarted = f.restart(&provider.url).await;
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| process(&restarted, outside, &batch).await,
	))
	.await
	.unwrap();
	assert_eq!(*log.lock().unwrap(), first);
	assert_eq!(f.hits("alice").await.len(), 1);
	let progress = f.status("alice").await.1;
	assert_eq!((progress[0].prepared, progress[0].total), (1, 2));
	f.answer(
		"alice",
		batch.id,
		prompt.retry.attempt,
		paid::Decision::Approve,
	)
	.await
	.unwrap();
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| process(&restarted, outside, &batch).await,
	))
	.await
	.unwrap();
	assert_eq!(f.request(batch.version).await.state, "ready");
	assert_eq!(f.request(next.version).await.state, "pending");
	let hits = f.hits("alice").await;
	assert_eq!(hits.len(), 3);
	assert!(
		hits.iter()
			.all(|hit| hit.path != path(1) && hit.path != path(2))
	);
	assert_eq!(f.records("drive_passages").await.len(), 3);
	let calls = log.lock().unwrap().clone();
	assert_eq!(calls.len(), 6);
	assert_eq!(calls[5], first[4]);
	crate::database::test_root(async |outside| tick(outside, &restarted).await)
		.await
		.unwrap();
	let hits = f.hits("alice").await;
	assert_eq!(hits.len(), 4);
	assert!(!hits.iter().any(|hit| hit.path == path(1)));
	let new = hits.iter().find(|hit| hit.path == path(2)).unwrap();
	assert_eq!(new.version, next.version);
	assert_eq!(new.text.as_deref(), Some("new edition"));
	assert_eq!(log.lock().unwrap().len(), 7);
}

#[rstest::rstest]
#[tokio::test]
async fn final_passage_loss_keeps_a_private_prefix_and_reuses_every_saved_input(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	let (provider, log) = provider_losing_reply(33).await;
	let f = Fixture::new(database.await, &provider.url).await;
	let mut access = f.access("alice").await;
	let (drive, grant) = db::drive(&mut access, &NodeName::derived(TENANT), true)
		.await
		.unwrap();
	// 32 full strides and 500 characters left. Include unique text in
	// every window so a duplicate cannot hide behind deduplication.
	let mut body = String::new();
	for n in 0..32 {
		body.push_str(&format!("{n:04}"));
		body.push_str(&"x".repeat(1796));
	}
	body.push_str(&"y".repeat(500));
	let change = f.put(&mut access, "book.txt".into(), body.clone()).await;
	let request = f.commit_files(access, drive, grant, vec![change]).await;
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	let first = log.lock().unwrap().clone();
	assert_eq!(first.len(), 33);
	assert_eq!(first[32], "y".repeat(500));
	assert_eq!(f.records("drive_index_parts").await.len(), 32);
	assert!(f.records("drive_index_inputs").await[0]["passage_count"].is_null());
	assert!(
		crate::database::test_root(async |outside| f.records(outside, "drive_index_files").await)
			.await
			.is_empty()
	);
	assert!(f.hits("alice").await.is_empty());
	let (prompts, progress) = f.status("alice").await;
	assert_eq!(progress[0].prepared, 0);
	assert_eq!(prompts[0].retry.ordinal, 32);
	let restarted = f.restart(&provider.url).await;
	f.answer(
		"alice",
		request.id,
		prompts[0].retry.attempt,
		paid::Decision::Approve,
	)
	.await
	.unwrap();
	crate::database::test_root(async |outside| tick(outside, &restarted).await)
		.await
		.unwrap();
	let calls = log.lock().unwrap().clone();
	assert_eq!(calls.len(), 34);
	assert_eq!(calls[33], first[32]);
	assert_eq!(f.request(request.version).await.state, "ready");
	let mut tx = f
		.store
		.pool
		.begin(&TenancyScope::tenant(TENANT).unwrap())
		.await
		.unwrap();
	let published = passages(
		tx.as_mut(),
		TENANT,
		&aidash_domain::semantic::indexing::content_digest(&body),
		TARGET,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(published.len(), 33);
	for (index, row) in published.iter().enumerate() {
		assert_eq!(row.body.as_deref(), Some(first[index].as_str()));
		assert_eq!(row.vector, vec![1.0, 0.0, 0.0]);
	}
	assert!(f.records("drive_index_builds").await.is_empty());
	assert!(f.records("drive_index_inputs").await.is_empty());
	assert!(f.records("drive_index_parts").await.is_empty());
}

async fn expire(f: &Fixture, claim: &staging::Claim) {
	let mut tx = f
		.store
		.pool
		.begin(&TenancyScope::tenant(TENANT).unwrap())
		.await
		.unwrap();
	db::update(
		tx.as_mut(),
		"drive_index_builds",
		TENANT,
		claim.id,
		[(
			"lease_until",
			Expr::value(chrono::Utc::now() - chrono::Duration::minutes(1)).into(),
		)],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn replacement_owner_fences_previous_dispatch_and_adopts_sealed_files_without_rereading(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	let (provider, log) = provider_losing_reply(usize::MAX).await;
	let f = Fixture::new(database.await, &provider.url).await;
	let request = f.publish("handoff", 2).await;
	let first = f.claim(&request).await;
	expire(&f, &first.claim).await;
	let second = f.claim(&request).await;
	assert_ne!(first.claim.owner.token, second.claim.owner.token);
	assert_eq!(first.claim.id, second.claim.id);
	let work = IndexWork::Personal(&request);
	let attempts = test_root(async |outside| {
		paid::run(
			outside,
			&f.store,
			TENANT,
			work.build(),
			part(&first.missing[0].entry, &first.claim.owner, 0),
			async move |_outside, paid::Attempt(dispatch)| {
				dispatch.begin(None).await?;
				panic!("old owner was admitted")
			},
		)
		.await
	})
	.await;
	assert!(attempts.is_err());
	assert!(f.records("embedding_attempts").await.is_empty());

	// Stop the second worker immediately after its last durable file.
	let mut tx = f
		.store
		.pool
		.begin(&TenancyScope::tenant(TENANT).unwrap())
		.await
		.unwrap();
	let (_, embedding) = config(tx.as_mut(), TENANT).await.unwrap();
	tx.commit().await.unwrap();
	let prepared = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			prepare_all(
				&f.store,
				outside,
				TENANT,
				&second.claim,
				second.missing,
				&embedding,
			)
			.await
		},
	))
	.await
	.unwrap();
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			populate(
				&f.store,
				outside,
				TENANT,
				&second.claim,
				&embedding,
				&prepared,
				work,
				&Arc::new(std::sync::atomic::AtomicBool::new(false)),
			)
			.await
		},
	))
	.await
	.unwrap();
	drop(prepared);
	assert_eq!(log.lock().unwrap().len(), 2);
	assert!(f.records("drive_passages").await.is_empty());
	assert!(publish_now(&f.store, &request, &first.claim).await.is_err());
	assert_eq!(f.request(request.version).await.state, "pending");
	expire(&f, &second.claim).await;
	let third = f.claim(&request).await;
	assert!(third.missing.is_empty());
	assert!(
		publish_now(&f.store, &request, &second.claim)
			.await
			.is_err()
	);
	assert!(f.hits("alice").await.is_empty());
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| run_plan(&f.store, outside, TENANT, work, &embedding, third).await,
	))
	.await
	.unwrap();
	assert_eq!(f.hits("alice").await.len(), 2);
	assert_eq!(log.lock().unwrap().len(), 2);
}

#[rstest::rstest]
#[tokio::test]
async fn switch_waits_for_new_ready_inputs_and_rolls_back_with_the_outer_transaction(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	use crate::apps::knowledge::repositories::reembedding;
	use aidash_domain::drive::BaseVersion;
	let (provider, log) = provider_losing_reply(usize::MAX).await;
	let f = Fixture::new(database.await, &provider.url).await;
	let original = f.publish("library", 2).await;
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	let target = reference("2.0.0");
	let selection = crate::database::test_root(async |outside| {
		test_root(outside, async |outside| {
			embedding_settings_command::set(outside, &f.store.pool, TENANT, target.clone()).await
		})
		.await
	})
	.await
	.unwrap();
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	assert_eq!(log.lock().unwrap().len(), 4);
	assert_eq!(f.hits("alice").await.len(), 2);
	assert_eq!(f.records("drive_index_parts").await.len(), 2);
	let ready = f.records("drive_index_builds").await;
	assert_eq!(ready.len(), 1);
	assert!(ready[0]["owner"].is_null());
	// Drive housekeeping continues while the Thread side is delayed.
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	assert_eq!(f.records("drive_index_builds").await, ready);
	assert_eq!(log.lock().unwrap().len(), 4);

	let mut access = f.access("alice").await;
	let (drive, grant) = db::drive(&mut access, &NodeName::derived(TENANT), true)
		.await
		.unwrap();
	let path = "library-1.txt".to_owned();
	let file = f
		.put(&mut access, path.clone(), "updated edition".into())
		.await;
	let next = f
		.commit_at(
			access,
			drive,
			grant,
			vec![file],
			PublishBase::Paths(BTreeMap::from([(
				path.clone(),
				BaseVersion::Version(original.version),
			)])),
		)
		.await;
	let hits = f.hits("alice").await;
	assert_eq!(hits.len(), 1);
	assert_eq!(hits[0].path, "library-2.txt");
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| process(&f.store, outside, &next).await,
	))
	.await
	.unwrap();
	assert_eq!(f.request(next.version).await.state, "ready");
	let scope = TenancyScope::tenant(TENANT).unwrap();
	let mut tx = f.store.pool.begin(&scope).await.unwrap();
	embedding_settings::lock_tenant(
		tx.as_mut(),
		TENANT,
		crate::database::lock_order::LockMode::Update,
	)
	.await
	.unwrap();
	assert!(
		!publish_reembedding(tx.as_mut(), TENANT, &target, selection.revision)
			.await
			.unwrap()
	);
	tx.rollback().await.unwrap();
	assert_eq!(f.records("drive_passages").await.len(), 3);
	assert_eq!(f.hits("alice").await.len(), 2);

	// The new ready input belongs to the next set. Prepare it and then
	// simulate Thread publication failing after Drive adoption.
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	assert_eq!(log.lock().unwrap().len(), 6);
	let mut tx = f.store.pool.begin(&scope).await.unwrap();
	embedding_settings::lock_tenant(
		tx.as_mut(),
		TENANT,
		crate::database::lock_order::LockMode::Update,
	)
	.await
	.unwrap();
	assert!(
		publish_reembedding(tx.as_mut(), TENANT, &target, selection.revision)
			.await
			.unwrap()
	);
	assert_eq!(
		db::rows::<Value>(tx.as_mut(), &db::select("drive_passages", TENANT))
			.await
			.unwrap()
			.len(),
		5
	);
	assert_eq!(f.records("drive_passages").await.len(), 3);
	tx.rollback().await.unwrap();
	assert_eq!(f.records("drive_passages").await.len(), 3);
	assert_eq!(
		f.records("tenant_embedding_settings").await[0]["active"]["version"],
		"1.0.0"
	);
	test_root(async |outside| reembedding::sweep(outside, &f.store).await)
		.await
		.unwrap();
	let active = f
		.records("drive_passages")
		.await
		.into_iter()
		.filter(|row| row["embedding_key"] == embedding_key(&target))
		.map(|row| row["body"].as_str().unwrap().to_owned())
		.collect::<BTreeSet<_>>();
	assert_eq!(
		active,
		BTreeSet::from(["library input 2".to_owned(), "updated edition".to_owned()])
	);
	assert_eq!(
		f.records("tenant_embedding_settings").await[0]["active"]["version"],
		"2.0.0"
	);
	assert_eq!(log.lock().unwrap().len(), 6);
	assert!(f.records("drive_index_parts").await.is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn publication_revalidates_the_requester_and_search_checks_current_private_access(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	let (provider, log) = provider_losing_reply(usize::MAX).await;
	let f = Fixture::new(database.await, &provider.url).await;
	let previous = f.publish("private/alice/secret", 1).await;
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	assert_eq!(f.hits("bob").await.len(), 1);
	let request = f.publish("other", 1).await;
	let plan = f.claim(&request).await;
	let tenant = TenancyScope::tenant(TENANT).unwrap();
	let mut tx = f.store.pool.begin(&tenant).await.unwrap();
	let (_, config) = config(tx.as_mut(), TENANT).await.unwrap();
	tx.commit().await.unwrap();
	let prepared = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			prepare_all(
				&f.store,
				outside,
				TENANT,
				&plan.claim,
				plan.missing,
				&config,
			)
			.await
		},
	))
	.await
	.unwrap();
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			populate(
				&f.store,
				outside,
				TENANT,
				&plan.claim,
				&config,
				&prepared,
				IndexWork::Personal(&request),
				&Arc::new(std::sync::atomic::AtomicBool::new(false)),
			)
			.await
		},
	))
	.await
	.unwrap();
	drop(prepared);
	assert_eq!(f.records("drive_index_parts").await.len(), 1);
	let mut rules = policy(false);
	rules["policies"][0]["actions"] = json!(["node.use", "node.read"]);
	Authorization {
		pool: f.store.pool.clone(),
	}
	.replace(TENANT, 1, serde_json::from_value(rules).unwrap(), "fixture")
	.await
	.unwrap();
	publish_now(&f.store, &request, &plan.claim).await.unwrap();
	assert_eq!(f.request(request.version).await.state, "access_lost");
	assert_eq!(f.request(previous.version).await.state, "ready");
	assert_eq!(f.records("drive_passages").await.len(), 1);
	assert!(f.hits("bob").await.is_empty());
	assert_eq!(log.lock().unwrap().len(), 2);
	// Terminal builds no longer need temporary text. Keep paid evidence
	// for the two retained files, including the unpublished result.
	f.store
		.pool
		.atomic(&tenant, async |tx| retain(tx, TENANT).await)
		.await
		.unwrap();
	assert!(f.records("drive_index_parts").await.is_empty());
	assert_eq!(
		f.records("embedding_attempts")
			.await
			.iter()
			.filter(|row| row["vector"].is_array())
			.count(),
		2
	);
}

#[rstest::rstest]
#[tokio::test]
async fn new_model_invalidates_the_personal_owner_even_before_the_first_send(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	use crate::apps::knowledge::repositories::reembedding;
	let (provider, log) = provider_losing_reply(usize::MAX).await;
	let f = Fixture::new(database.await, &provider.url).await;
	let request = f.publish("draft", 1).await;
	let first = f.claim(&request).await;
	let target = reference("2.0.0");
	let selection = test_root(async |outside| {
		embedding_settings_command::set(outside, &f.store.pool, TENANT, target.clone()).await
	})
	.await
	.unwrap();
	assert_eq!(selection.pending, Some(target.clone()));
	// Personal work that is not ready must not hold back activation.
	crate::database::test_root(async |outside| {
		test_root(outside, async |outside| {
			reembedding::sweep(outside, &f.store).await
		})
		.await
	})
	.await
	.unwrap();
	assert_eq!(
		f.records("tenant_embedding_settings").await[0]["active"]["version"],
		"2.0.0"
	);
	let input = part(&first.missing[0].entry, &first.claim.owner, 0);
	assert!(
		test_root(async |outside| paid::run(
			outside,
			&f.store,
			TENANT,
			paid::Build::Drive(request.id),
			input,
			async move |_outside, paid::Attempt(dispatch)| {
				dispatch.begin(None).await?;
				panic!("the old model was dispatched")
			}
		)
		.await)
		.await
		.is_err()
	);
	publish_now(&f.store, &request, &first.claim).await.unwrap();
	assert!(f.records("embedding_attempts").await.is_empty());
	assert_eq!(f.request(request.version).await.state, "pending");
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	assert_eq!(log.lock().unwrap().len(), 1);
	assert_eq!(f.request(request.version).await.state, "ready");
	assert_eq!(
		f.records("drive_passages").await[0]["embedding_key"],
		embedding_key(&target)
	);
}

#[rstest::rstest]
#[tokio::test]
async fn replacing_a_pinned_file_before_admission_prevents_the_old_send(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	use aidash_domain::drive::BaseVersion;
	let (provider, log) = provider_losing_reply(usize::MAX).await;
	let f = Fixture::new(database.await, &provider.url).await;
	let request = f.publish("source", 1).await;
	let plan = f.claim(&request).await;
	let mut access = f.access("alice").await;
	let (_, embedding) = config(access.tx.as_mut(), TENANT).await.unwrap();
	let (drive, grant) = db::drive(&mut access, &NodeName::derived(TENANT), true)
		.await
		.unwrap();
	let path = plan.missing[0].entry.file.path.clone();
	let replacement = crate::database::test_root(async |outside| {
		f.put(outside, &mut access, path.clone(), "corrected".into())
			.await
	})
	.await;
	let next = f
		.commit_at(
			access,
			drive,
			grant,
			vec![replacement],
			PublishBase::Paths(BTreeMap::from([(
				path,
				BaseVersion::Version(request.version),
			)])),
		)
		.await;

	// The old bytes remain readable in the blob store. Visibility and
	// admission must still follow the live entry, even at the same path.
	let stale = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			run_plan(
				&f.store,
				outside,
				TENANT,
				IndexWork::Personal(&request),
				&embedding,
				plan,
			)
			.await
		},
	))
	.await;
	assert!(stale.is_err());
	assert!(log.lock().unwrap().is_empty());
	assert!(f.records("embedding_attempts").await.is_empty());
	assert!(f.hits("alice").await.is_empty());
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	assert_eq!(log.lock().unwrap().as_slice(), &["corrected"]);
	let hits = f.hits("alice").await;
	assert_eq!(hits.len(), 1);
	assert_eq!(hits[0].version, next.version);
	assert_eq!(hits[0].text.as_deref(), Some("corrected"));
}
fn db_error(
	code: &str,
	kind: reinhardt::core::exception::DatabaseErrorKind,
	message: &str,
) -> Error {
	use reinhardt::core::exception::DatabaseError;
	Error::Framework(DatabaseError::new(kind, message).with_code(code).into())
}

fn fast_policy() -> SettlementPolicy {
	SettlementPolicy {
		retry: crate::database::retry::Bounded {
			max_attempts: 4,
			first: std::time::Duration::from_millis(5),
			cap: std::time::Duration::from_millis(15),
			budget: std::time::Duration::from_millis(120),
		},
		lock_reserve: std::time::Duration::from_millis(10),
		max_lock_timeout: std::time::Duration::from_millis(50),
	}
}

fn sample_claim(id: Uuid, owner: Uuid, revision: i64, target: &str) -> staging::Claim {
	staging::Claim {
		id,
		owner: paid::DriveOwner {
			token: owner,
			node: Some("home".into()),
		},
		revision,
		target: target.to_owned(),
	}
}

async fn publish_with_retry<Attempt, Fut>(
	policy: SettlementPolicy,
	mut attempt: Attempt,
) -> Result<()>
where
	Attempt: FnMut(SettlementClock) -> Fut,
	Fut: Future<Output = Result<()>>,
{
	leased_settlement::settle_prepared!("drive_index_publish", policy, |clock| attempt(clock))
		.map_err(SettlementError::into_error)
}

#[tokio::test]
async fn publication_nowait_contention_retries_within_deadline_and_recovers() {
	use reinhardt::core::exception::DatabaseErrorKind;
	use std::sync::atomic::{AtomicU32, Ordering};

	// Transient 55P03 (NOWAIT share-lock refusal) and 40P01 recover within the
	// bounded settlement policy.
	let attempts = AtomicU32::new(0);
	publish_with_retry(fast_policy(), |clock| {
		clock.start();
		let attempt = attempts.fetch_add(1, Ordering::SeqCst);
		async move {
			match attempt {
				0 => Err(db_error("55P03", DatabaseErrorKind::Timeout, "nowait busy")),
				1 => Err(db_error(
					"40P01",
					DatabaseErrorKind::Transaction,
					"deadlock",
				)),
				_ => Ok(()),
			}
		}
	})
	.await
	.unwrap();
	assert_eq!(attempts.load(Ordering::SeqCst), 3);

	// Persistent 55P03 stops once the policy budget or attempt cap expires and
	// preserves SQLSTATE 55P03.
	let attempts = AtomicU32::new(0);
	let err = publish_with_retry(fast_policy(), |clock| {
		clock.start();
		attempts.fetch_add(1, Ordering::SeqCst);
		async { Err(db_error("55P03", DatabaseErrorKind::Timeout, "nowait busy")) }
	})
	.await
	.unwrap_err();
	assert!(err.has_database_code("55P03"));
	assert!((2..=4).contains(&attempts.load(Ordering::SeqCst)));

	// Lost commit reply (08007) stops immediately without blind retry.
	let attempts = AtomicU32::new(0);
	let err = publish_with_retry(fast_policy(), |clock| {
		clock.start();
		attempts.fetch_add(1, Ordering::SeqCst);
		async {
			Err(db_error(
				"08007",
				DatabaseErrorKind::Connection,
				"transaction resolution unknown",
			))
		}
	})
	.await
	.unwrap_err();
	assert!(err.has_database_code("08007"));
	assert_eq!(attempts.load(Ordering::SeqCst), 1);

	// Non-retryable conflicts fail immediately without retrying.
	let attempts = AtomicU32::new(0);
	let err = publish_with_retry(fast_policy(), |clock| {
		clock.start();
		attempts.fetch_add(1, Ordering::SeqCst);
		async { Err(Error::Conflict("Drive moved before publication".into())) }
	})
	.await
	.unwrap_err();
	assert!(matches!(err, Error::Conflict(_)));
	assert_eq!(attempts.load(Ordering::SeqCst), 1);

	// Authority may take longer than the whole budget; it is checked again for
	// each attempt and only the database work after it is timed.
	let checks = AtomicU32::new(0);
	publish_with_retry(fast_policy(), |clock| {
		checks.fetch_add(1, Ordering::SeqCst);
		async move {
			assert!(leased_settlement::active().is_none());
			tokio::time::sleep(fast_policy().retry.budget * 2).await;
			let deadline = clock.start();
			assert!(!deadline.is_expired());
			assert_eq!(
				leased_settlement::active().map(|active| active.deadline()),
				Some(deadline.deadline())
			);
			Ok(())
		}
	})
	.await
	.unwrap();
	assert_eq!(checks.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn release_failure_preserves_generation_fence_and_defers_for_next_sweep() {
	use crate::database::leased_settlement::{
		ReleaseApplyOutcome, RetentionReason, RevocationDecision,
	};
	use reinhardt::core::exception::DatabaseErrorKind;
	use std::sync::atomic::{AtomicU32, Ordering};

	let build_id = Uuid::now_v7();
	let owner_a = Uuid::now_v7();
	let owner_b = Uuid::now_v7();
	let claim = sample_claim(build_id, owner_a, 1, TARGET);
	let fence = claim.attempt_fence(TENANT);
	let rev_key = claim.revocation_key();

	// Any change in owner token, revision, or target produces a distinct fence.
	assert_ne!(
		fence,
		sample_claim(build_id, owner_b, 1, TARGET).attempt_fence(TENANT)
	);
	assert_ne!(
		fence,
		sample_claim(build_id, owner_a, 2, TARGET).attempt_fence(TENANT)
	);
	assert_ne!(
		fence,
		sample_claim(build_id, owner_a, 1, "fixture-embedding@2.0.0").attempt_fence(TENANT)
	);

	// Proven-never-dispatched claim releases cleanly with a PreDispatchProof.
	let released = staging::reconcile_release_with(
		fence.clone(),
		rev_key.clone(),
		AttemptState::ReservedNeverDispatched,
		fast_policy(),
		|_deadline| async { Ok(RevocationDecision::RevokedNeverDispatched) },
		|proof, _deadline| {
			let fence = fence.clone();
			async move {
				assert!(proof.matches(&fence));
				Ok(ReleaseApplyOutcome::Released)
			}
		},
	)
	.await
	.unwrap();
	assert_eq!(
		released,
		ReconciliationOutcome::Released {
			fence: fence.clone()
		}
	);

	// Persistent 55P03 on apply_release defers to the next sweep without
	// clearing a newer generation.
	let deferred = staging::reconcile_release_with(
		fence.clone(),
		rev_key.clone(),
		AttemptState::ReservedNeverDispatched,
		fast_policy(),
		|_deadline| async { Ok(RevocationDecision::RevokedNeverDispatched) },
		|_proof, _deadline| async {
			Err(db_error("55P03", DatabaseErrorKind::Timeout, "row busy"))
		},
	)
	.await
	.unwrap();
	assert_eq!(
		deferred,
		ReconciliationOutcome::DeferredForNextSweep {
			fence: fence.clone(),
			revocation_key: rev_key.clone(),
			revoked: true,
		}
	);

	// Persistent 55P03 during atomic_revoke never forges a PreDispatchProof
	// and defers safely to the next sweep.
	let release_calls = AtomicU32::new(0);
	let deferred_revoke = staging::reconcile_release_with(
		fence.clone(),
		rev_key.clone(),
		AttemptState::ReservedNeverDispatched,
		fast_policy(),
		|_deadline| async { Err(db_error("55P03", DatabaseErrorKind::Timeout, "row busy")) },
		|_proof, _deadline| {
			release_calls.fetch_add(1, Ordering::SeqCst);
			async { Ok(ReleaseApplyOutcome::Released) }
		},
	)
	.await
	.unwrap();
	assert_eq!(release_calls.load(Ordering::SeqCst), 0);
	assert_eq!(
		deferred_revoke,
		ReconciliationOutcome::DeferredForNextSweep {
			fence: fence.clone(),
			revocation_key: rev_key.clone(),
			revoked: false,
		}
	);

	// A newer owner or revision triggers FenceMismatch and is never released.
	let retained = staging::reconcile_release_with(
		fence.clone(),
		rev_key,
		AttemptState::ReservedNeverDispatched,
		fast_policy(),
		|_deadline| async { Ok(RevocationDecision::RevokedNeverDispatched) },
		|_proof, _deadline| async {
			Ok(ReleaseApplyOutcome::Retained(
				RetentionReason::FenceMismatch,
			))
		},
	)
	.await
	.unwrap();
	assert_eq!(
		retained,
		ReconciliationOutcome::Retained {
			fence,
			reason: RetentionReason::FenceMismatch,
		}
	);
}

#[tokio::test]
async fn paid_partial_embedding_ledger_retains_lease_and_never_unsafely_releases_on_commit_failure()
{
	use crate::database::leased_settlement::{
		ReleaseApplyOutcome, RetentionReason, RevocationDecision,
	};
	use reinhardt::core::exception::DatabaseErrorKind;
	use std::sync::atomic::{AtomicU32, Ordering};

	let lock_err = Err(db_error("55P03", DatabaseErrorKind::Timeout, "nowait busy"));
	let deadlock_err = Err(db_error(
		"40P01",
		DatabaseErrorKind::Transaction,
		"deadlock",
	));
	let lost_reply_err = Err(db_error(
		"08007",
		DatabaseErrorKind::Connection,
		"transaction resolution unknown",
	));
	let rollback_err = Err(db_error(
		"event_rollback_unconfirmed",
		DatabaseErrorKind::Transaction,
		"rollback unconfirmed",
	));
	let provider_err = Err(Error::upstream(
		aidash_application::upstream::Service::ModelProvider,
		"embed",
		"reply lost",
	));

	// Clean completion releases the lease.
	assert_eq!(
		classify_post_plan_release(&Ok(()), true, true),
		PostPlanRelease::ReleaseClean
	);
	// Staging/publication DB commit failure with paid/partial work retains the lease.
	assert_eq!(
		classify_post_plan_release(&lock_err, true, false),
		PostPlanRelease::RetainPaidPartial {
			state: AttemptState::ResponseObtainedReceiptPending,
		}
	);
	assert_eq!(
		classify_post_plan_release(&deadlock_err, false, true),
		PostPlanRelease::RetainPaidPartial {
			state: AttemptState::ResponseObtainedReceiptPending,
		}
	);
	assert_eq!(
		classify_post_plan_release(&lost_reply_err, true, true),
		PostPlanRelease::RetainPaidPartial {
			state: AttemptState::DispatchedOutcomeUnknown,
		}
	);
	assert_eq!(
		classify_post_plan_release(&rollback_err, false, true),
		PostPlanRelease::RetainPaidPartial {
			state: AttemptState::DispatchedOutcomeUnknown,
		}
	);
	// Pre-dispatch failure with no paid/partial work enters fenced release reconciliation.
	assert_eq!(
		classify_post_plan_release(&lock_err, false, false),
		PostPlanRelease::ReconcileNeverDispatched
	);
	// Non-commit provider reply loss preserves the paid ledger while letting
	// explicit user approval resume immediately via the existing release path.
	assert_eq!(
		classify_post_plan_release(&provider_err, true, true),
		PostPlanRelease::ReleasePreservingPaidLedger
	);
	// So does a refused send after an earlier claim's paid work.
	assert_eq!(
		classify_post_plan_release(&provider_err, false, true),
		PostPlanRelease::ReleasePreservingPaidLedger
	);

	// Reconciling paid/partial states never invokes revoke or release.
	let claim = sample_claim(Uuid::now_v7(), Uuid::now_v7(), 1, TARGET);
	let fence = claim.attempt_fence(TENANT);
	let rev_key = claim.revocation_key();
	for state in [
		AttemptState::ResponseObtainedReceiptPending,
		AttemptState::DispatchedOutcomeUnknown,
	] {
		let revoke_calls = AtomicU32::new(0);
		let release_calls = AtomicU32::new(0);
		let outcome = staging::reconcile_release_with(
			fence.clone(),
			rev_key.clone(),
			state,
			fast_policy(),
			|_deadline| {
				revoke_calls.fetch_add(1, Ordering::SeqCst);
				async { Ok(RevocationDecision::RevokedNeverDispatched) }
			},
			|_proof, _deadline| {
				release_calls.fetch_add(1, Ordering::SeqCst);
				async { Ok(ReleaseApplyOutcome::Released) }
			},
		)
		.await
		.unwrap();
		assert_eq!(revoke_calls.load(Ordering::SeqCst), 0);
		assert_eq!(release_calls.load(Ordering::SeqCst), 0);
		assert_eq!(
			outcome,
			ReconciliationOutcome::EscalatedIntervention {
				fence: fence.clone(),
				reason: RetentionReason::OutcomeUnknownAfterCrash,
			}
		);
	}

	// Even when the caller initially thought nothing was dispatched, finding a
	// durable partial embedding ledger during atomic_revoke blocks release.
	let release_calls = AtomicU32::new(0);
	let retained = staging::reconcile_release_with(
		fence.clone(),
		rev_key,
		AttemptState::ReservedNeverDispatched,
		fast_policy(),
		|_deadline| async { Ok(RevocationDecision::Retain(RetentionReason::ReceiptPresent)) },
		|_proof, _deadline| {
			release_calls.fetch_add(1, Ordering::SeqCst);
			async { Ok(ReleaseApplyOutcome::Released) }
		},
	)
	.await
	.unwrap();
	assert_eq!(release_calls.load(Ordering::SeqCst), 0);
	assert_eq!(
		retained,
		ReconciliationOutcome::Retained {
			fence,
			reason: RetentionReason::ReceiptPresent,
		}
	);
}
