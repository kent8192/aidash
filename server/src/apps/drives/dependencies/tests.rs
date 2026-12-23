//! Deterministic publication interleavings on the real temporal manifest.
use super::*;
use crate::{
	apps::{drives::tools, execution::test_database},
	authorization::{Authorization, identity::SubjectIdentity},
	store::Store,
};
use aidash_application::drive::Change;
use aidash_domain::drive::{BaseVersion, NewFile, PublishBase};
use serde_json::{Value as Json, json};

// The execution store tests load the same fixtures privately.
#[allow(clippy::duplicate_mod)]
#[path = "../../execution/tests/run_fixtures.rs"]
mod run_fixtures;

struct Fixture {
	store: Store,
	identity: SubjectIdentity,
	node: NodeName,
	database: test_database::DatabaseFixture,
}

impl Fixture {
	async fn new(database: test_database::DatabaseFixture) -> Self {
		database.tenant("acme").await;
		let pool = database.pool().await;
		let store = Store::from_pool(
			pool.fixture_driver().clone(),
			"aidash://drive-test".parse().unwrap(),
		)
		.await
		.unwrap();
		let auth = Authorization { pool };
		let policy = json!({
			"tenant":"acme",
			"subjects":{"alice":{"kind":"user"}},
			"policies":[{"id":"work","effect":"allow","subjects":{"any":true},
						"actions":["*"],"resources":{"kinds":["*"]}}]
		});
		auth.replace(
			"acme",
			0,
			serde_json::from_value(policy).unwrap(),
			"fixture",
		)
		.await
		.unwrap();
		let credential = auth
			.issue_credential("acme", "alice", 3600, "fixture")
			.await
			.unwrap();
		let identity = SubjectIdentity {
			http_session: None,
			tenant: "acme".into(),
			subject: "alice".into(),
			credential_id: credential.credential.id,
		};
		let mut tx = database.begin_fixture().await;
		for nibble in ["a", "b"] {
			db::insert(
				tx.as_mut(),
				"core_blobs",
				["tenant", "digest", "size", "storage_generation"],
				[
					"acme".into(),
					nibble.repeat(64).into(),
					1_i64.into(),
					1_i64.into(),
				],
			)
			.await
			.unwrap();
		}
		tx.commit().await.unwrap();
		Self {
			store,
			identity,
			node: NodeName::derived("acme"),
			database,
		}
	}

	async fn run(&self) -> Run {
		let mut row = run_fixtures::run();
		row.home_node = format!("{}/{}", self.store.deployment, self.node);
		run_fixtures::insert_run(&self.store.pool, &row).await;
		self.store
			.run(&aidash_application::tenancy::TEST_FIXTURE, row.id)
			.await
			.unwrap()
	}

	async fn read(&self, run: &Run, path: &str, pin: bool, prefix: bool) -> Json {
		let access = Access::begin(&self.store, &self.identity).await.unwrap();
		let input = json!({
			"drive":{"node":self.node,"path":path},
			"representation":"metadata",
			"pin_snapshot":pin,
			"snapshot_prefix":prefix
		});
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				tools::invoke(
					outside,
					&self.store,
					access,
					run,
					"file_read",
					input,
					"read",
				)
				.await
			},
		))
		.await
		.unwrap()
	}

	async fn publish(
		&self,
		run: &Run,
		base: BaseVersion,
		path: &str,
		nibble: Option<&str>,
		operation: Uuid,
	) -> db::Publication {
		let change = match nibble {
			None => Change::Trash { path: path.into() },
			Some(n) => Change::Put {
				path: path.into(),
				digest: n.repeat(64),
				size: 1,
				media_type: "text/plain".into(),
				index: false,
			},
		};
		self.publish_change(run, base, path, change, operation)
			.await
	}

	async fn publish_change(
		&self,
		run: &Run,
		base: BaseVersion,
		path: &str,
		change: Change,
		operation: Uuid,
	) -> db::Publication {
		let mut access = Access::begin(&self.store, &self.identity).await.unwrap();
		let deps = observations(access.tx.as_mut(), "acme", run.id)
			.await
			.unwrap();
		let (drive, grant, evidence) = lock_and_validate(&mut access, &self.node, &deps)
			.await
			.unwrap();
		let result = db::publish_checked(
			access.tx.native_mut(),
			&drive,
			&grant,
			&PublishBase::Paths(BTreeMap::from([(path.into(), base)])),
			vec![change],
			db::Provenance {
				author: "alice",
				requester: "alice",
				task_id: Some(run.task_id),
				run_id: Some(run.id),
				operation_id: Some(operation),
				sources: None,
			},
			evidence,
		)
		.await;
		access.finish(result).await.unwrap()
	}
}
fn published(result: db::Publication) -> i64 {
	let db::Publication::Published { version } = result else {
		panic!("{result:?}")
	};
	version.version
}
fn conflicts(result: db::Publication) -> Vec<Evidence> {
	let db::Publication::Conflict { evidence, .. } = result else {
		panic!("{result:?}")
	};
	evidence
}

#[rstest::rstest]
#[case::node_name(false)]
#[case::local_node_address(true)]
#[tokio::test]
async fn drive_file_read_paginates_from_inside_a_utf8_character(
	#[case] use_address: bool,
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	use aidash_application::ports::blob_store::BlobStore;
	use aidash_domain::capabilities::Digest;
	use aidash_integrations::blob_store::LocalBlobStore;
	use sha2::Digest as _;

	let mut f = Fixture::new(database.await).await;
	let directory = tempfile::tempdir().unwrap();
	let blobs = std::sync::Arc::new(LocalBlobStore::new(directory.path()).unwrap());
	f.store.capabilities = f.store.capabilities.clone().with_blob_store(blobs.clone());
	let bytes = "a日本語z".as_bytes();
	let digest = Digest::from_bytes(sha2::Sha256::digest(bytes).into());
	let size = bytes.len();
	blobs
		.put_if_absent(
			"acme",
			digest,
			size as u64,
			Box::pin(std::io::Cursor::new(bytes)),
		)
		.await
		.unwrap();
	let mut tx = f.database.begin_fixture().await;
	db::insert(
		tx.as_mut(),
		"core_blobs",
		["tenant", "digest", "size", "storage_generation"],
		[
			"acme".into(),
			digest.to_string().into(),
			(size as i64).into(),
			1_i64.into(),
		],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let seed = f.run().await;
	let path = "multibyte.txt";
	let version = published(
		f.publish_change(
			&seed,
			BaseVersion::New(NewFile::New),
			path,
			Change::Put {
				path: path.into(),
				digest: digest.to_string(),
				size: size as i64,
				media_type: "text/plain".into(),
				index: false,
			},
			Uuid::new_v4(),
		)
		.await,
	);
	let reader = f.run().await;
	let node = if use_address {
		f.store.deployment.node(f.node.clone()).to_string()
	} else {
		f.node.to_string()
	};
	let mut offset = 2;
	for (effective, next, content) in [(1, Some(4), "日"), (4, Some(7), "本"), (7, None, "語z")]
	{
		let access = Access::begin(&f.store, &f.identity).await.unwrap();
		let page = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				tools::invoke(
					outside,
					&f.store,
					access,
					&reader,
					"file_read",
					json!({
						"drive":{"node":node,"path":path,"version":version},
						"representation":"text",
						"offset":offset,
						"max_bytes":4
					}),
					"read",
				)
				.await
			},
		))
		.await
		.unwrap();
		assert_eq!(page["encoding"], "utf8");
		assert_eq!(page["content"], content);
		assert_eq!(page["offset"], effective);
		assert_eq!(page["next_offset"], json!(next));
		if let Some(next) = page["next_offset"].as_u64() {
			offset = next;
		}
	}
}

#[rstest::rstest]
#[tokio::test]
async fn drive_file_read_refuses_a_foreign_address_even_when_the_name_exists_locally(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	let f = Fixture::new(database.await).await;
	let seed = f.run().await;
	let version = published(
		f.publish(
			&seed,
			BaseVersion::New(NewFile::New),
			"a",
			Some("a"),
			Uuid::new_v4(),
		)
		.await,
	);
	let reader = f.run().await;
	let access = Access::begin(&f.store, &f.identity).await.unwrap();
	let error = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			tools::invoke(
				outside,
				&f.store,
				access,
				&reader,
				"file_read",
				json!({
					"drive":{"node":format!("aidash://other/{}", f.node),"path":"a","version":version},
					"representation":"metadata"
				}),
				"read",
			)
			.await
		},
	))
	.await
	.unwrap_err();
	assert!(matches!(error, Error::Invalid(message)
		if message.contains("only use Nodes of this Deployment") && message.contains("another way")));
}

#[rstest::rstest]
#[tokio::test]
async fn two_tasks_read_each_others_files_before_writing_disjoint_paths(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	let f = Fixture::new(database.await).await;
	let seed = f.run().await;
	let new = BaseVersion::New(NewFile::New);
	let one = published(f.publish(&seed, new, "a", Some("a"), Uuid::new_v4()).await);
	let two = published(f.publish(&seed, new, "b", Some("a"), Uuid::new_v4()).await);
	let (left, right) = (f.run().await, f.run().await);
	assert_eq!(
		f.read(&left, "b", false, false).await["added_in_version"],
		two
	);
	assert_eq!(
		f.read(&right, "a", false, false).await["added_in_version"],
		one
	);
	let op = Uuid::new_v4();
	let three = published(
		f.publish(&left, BaseVersion::Version(two), "a", Some("b"), op)
			.await,
	);
	let evidence = conflicts(
		f.publish(
			&right,
			BaseVersion::Version(two),
			"b",
			Some("b"),
			Uuid::new_v4(),
		)
		.await,
	);
	assert_eq!(evidence.len(), 1);
	assert_eq!(evidence[0].path, "a");
	assert_eq!(evidence[0].kind, Reason::ReadChanged);
	assert_eq!(evidence[0].expected_version, Some(one));
	assert_eq!(evidence[0].current_version, three);
	// Replaying the committed operation also succeeds after its input is stale.
	let four = published(
		f.publish(
			&seed,
			BaseVersion::Version(two),
			"b",
			Some("b"),
			Uuid::new_v4(),
		)
		.await,
	);
	let replay = f
		.publish(&left, BaseVersion::Version(two), "a", Some("b"), op)
		.await;
	let db::Publication::Published { version } = replay else {
		panic!("{replay:?}")
	};
	assert_eq!(version.version, three);
	assert_eq!(version.paths, ["a"]);
	let mut access = Access::begin(&f.store, &f.identity).await.unwrap();
	let (drive, _) = db::drive(&mut access, &f.node, false).await.unwrap();
	assert_eq!(drive.head, four);
	access.finish(Ok(())).await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn pinned_reads_reject_recreation_absence_and_prefix_phantoms(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	let f = Fixture::new(database.await).await;
	let (seed, reader) = (f.run().await, f.run().await);
	let new = BaseVersion::New(NewFile::New);
	let base = published(
		f.publish(&seed, new, "file", Some("a"), Uuid::new_v4())
			.await,
	);
	assert_eq!(
		f.read(&reader, "file", true, false).await["added_in_version"],
		base
	);
	assert_eq!(
		f.read(&reader, "missing", false, false).await["status"],
		"absent"
	);
	assert_eq!(
		f.read(&reader, "folder", false, true).await["members"],
		json!({})
	);
	published(
		f.publish(
			&seed,
			BaseVersion::Version(base),
			"file",
			None,
			Uuid::new_v4(),
		)
		.await,
	);
	let recreated = published(
		f.publish(&seed, new, "file", Some("a"), Uuid::new_v4())
			.await,
	);
	for path in ["missing", "folder/new", "folder-other/ignored"] {
		published(f.publish(&seed, new, path, Some("a"), Uuid::new_v4()).await);
	}
	assert_eq!(
		f.read(&reader, "file", false, false).await["added_in_version"],
		base
	);
	assert_eq!(
		f.read(&reader, "missing", false, false).await["status"],
		"absent"
	);
	let rows = conflicts(
		f.publish(&reader, new, "result", Some("b"), Uuid::new_v4())
			.await,
	);
	let by_path: BTreeMap<_, _> = rows.iter().map(|r| (r.path.as_str(), r)).collect();
	assert_eq!(
		by_path.keys().copied().collect::<Vec<_>>(),
		["file", "folder/new", "missing"]
	);
	let file = by_path["file"];
	assert_eq!(file.expected_digest, file.current_digest);
	assert_eq!(file.current_version, recreated);
	assert_eq!(by_path["folder/new"].kind, Reason::PrefixMembershipChanged);
	assert_eq!(by_path["missing"].expected_digest, None);
	assert_eq!(
		f.read(&seed, "result", false, false).await["status"],
		"absent"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn a_search_revision_must_identify_the_same_file_in_the_pinned_snapshot(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	let f = Fixture::new(database.await).await;
	let (seed, reader) = (f.run().await, f.run().await);
	let new = BaseVersion::New(NewFile::New);
	let first = published(
		f.publish(&seed, new, "book", Some("a"), Uuid::new_v4())
			.await,
	);
	published(
		f.publish(&seed, new, "other", Some("b"), Uuid::new_v4())
			.await,
	);
	f.read(&reader, "other", true, false).await;
	for pin in [false, true] {
		for path in ["book", "other"] {
			let access = Access::begin(&f.store, &f.identity).await.unwrap();
			let input = json!({"drive":{"node":f.node,"path":path,"version":first},
                "representation":"metadata","pin_snapshot":pin});
			let result = crate::database::provider_io::run_owner(
				crate::database::provider_io::run_root(async |outside| {
					tools::invoke(
						outside,
						&f.store,
						access,
						&reader,
						"file_read",
						input,
						"read",
					)
					.await
				}),
			)
			.await;
			if path == "book" {
				assert_eq!(result.unwrap()["added_in_version"], first);
			} else {
				assert!(matches!(result, Err(Error::Conflict(_))));
			}
		}
	}
}

/// An absent file has no private work to dispatch. A page selector alone
/// must not commit the step's transaction or require another Run grant.
#[rstest::rstest]
#[tokio::test]
async fn absent_drive_page_keeps_the_original_step_lease(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	use crate::apps::identity::services::execution::{AuthoritySlot, WorkerAuthority};
	use std::sync::Arc;
	use tokio::sync::RwLock;

	let f = Fixture::new(database.await).await;
	let seed = f.run().await;
	let version = published(
		f.publish(
			&seed,
			BaseVersion::New(NewFile::New),
			"existing",
			Some("a"),
			Uuid::new_v4(),
		)
		.await,
	);
	let reader = f.run().await;
	let mut lease = Access::begin(&f.store, &f.identity).await.unwrap();
	// Use an unrelated row as a transaction marker. Reacquiring the same
	// policy after an early commit would not recover this lock.
	let marker = Query::select()
		.column(Alias::new("size"))
		.from(Alias::new("core_blobs"))
		.and_where(Expr::col("tenant").eq("acme"))
		.and_where(Expr::col("digest").eq("b".repeat(64)))
		.to_owned();
	let size: i64 = crate::database::lock_order::scalar_one(
		lease.tx.as_mut(),
		crate::database::lock_order::LockResource::CoreBlobs,
		vec![crate::database::lock_order::LockKey::Text(format!(
			"acme:{}",
			"b".repeat(64)
		))],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		marker.clone(),
	)
	.await
	.unwrap();
	assert_eq!(size, 1);
	let lease = Arc::new(RwLock::new(AuthoritySlot::active(lease)));
	let worker = WorkerAuthority::with_local_lease(lease.clone());
	let result = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			worker
				.drive_tool(
					outside,
					&f.store,
					&reader,
					"file_read",
					json!({"drive":{"node": f.node, "path":"missing.pdf"}, "representation":"page_image", "page":1}),
					"absent-page",
				)
				.await
		},
	))
	.await;
	let mut observer = f.database.begin_fixture().await;
	let held: Result<i64> = crate::database::lock_order::scalar_one(
		observer.as_mut(),
		crate::database::lock_order::LockResource::CoreBlobs,
		vec![crate::database::lock_order::LockKey::Text(format!(
			"acme:{}",
			"b".repeat(64)
		))],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		marker.clone(),
	)
	.await;
	observer.rollback().await.unwrap();
	let error = held.unwrap_err();
	assert!(error.has_database_code("55P03"), "{error:?}");
	assert_eq!(
		result.unwrap(),
		json!({"status":"absent", "path":"missing.pdf", "version":version})
	);
	lease.write().await.release().await.unwrap();
	let mut observer = f.database.begin_fixture().await;
	let size: i64 = crate::database::lock_order::scalar_one(
		observer.as_mut(),
		crate::database::lock_order::LockResource::CoreBlobs,
		vec![crate::database::lock_order::LockKey::Text(format!(
			"acme:{}",
			"b".repeat(64)
		))],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		marker,
	)
	.await
	.unwrap();
	assert_eq!(size, 1);
	observer.rollback().await.unwrap();
}
