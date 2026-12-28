//! Deterministic publication interleavings on the real temporal manifest.
use super::*;
use crate::database::fixture::AccessFixture as _;
use crate::database::test_root;
use crate::{
	apps::{drives::tools, execution::test_database},
	authorization::{Authorization, identity::SubjectIdentity},
	store::Store,
};
use aidash_application::drive::Change;
use aidash_domain::drive::{BaseVersion, NewFile, PublishBase, refusal::DriveRefusal};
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
		let credential = test_root(async |outside| {
			auth.issue_credential(outside, "acme", "alice", 3600, "fixture")
				.await
		})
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
		test_root(async |outside| {
			self.store
				.run(outside, &aidash_application::tenancy::TEST_FIXTURE, row.id)
				.await
		})
		.await
		.unwrap()
	}

	async fn read(&self, run: &Run, path: &str, pin: bool, prefix: bool) -> Json {
		let input = json!({
			"drive":{"node":self.node,"path":path},
			"representation":"metadata",
			"pin_snapshot":pin,
			"snapshot_prefix":prefix
		});
		self.file_tool(run, "file_read", input).await.unwrap()
	}

	/// One step of a Drive file tool under its own authority.
	async fn step(
		&self,
		run: &Run,
		name: &str,
		input: &Json,
		fetched: Option<tools::Fetched>,
	) -> Result<tools::Step> {
		let access = Access::begin(&self.store, &self.identity).await.unwrap();
		tools::step(&self.store, access, run, name, input.clone(), fetched).await
	}

	async fn fetch(&self, fetch: tools::Fetch) -> Result<tools::Fetched> {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| fetch.execute(&self.store, outside).await,
		))
		.await
	}

	/// A Drive file tool as a worker runs it when nothing changes meanwhile.
	async fn file_tool(&self, run: &Run, name: &str, input: Json) -> Result<Json> {
		let fetch = match self.step(run, name, &input, None).await? {
			tools::Step::Ready(value) => return Ok(value),
			tools::Step::Outside(fetch) => fetch,
		};
		let fetched = self.fetch(fetch).await?;
		match self.step(run, name, &input, Some(fetched)).await? {
			tools::Step::Ready(value) => Ok(value),
			tools::Step::Outside(_) => panic!("nothing changed since the bytes were read"),
		}
	}

	/// Keep blobs in `directory`.
	fn store_blobs(&mut self, directory: &std::path::Path) {
		let blobs = aidash_integrations::blob_store::LocalBlobStore::new(directory).unwrap();
		self.store.capabilities = self
			.store
			.capabilities
			.clone()
			.with_blob_store(std::sync::Arc::new(blobs));
	}

	/// Publish a file whose bytes are in the store.
	async fn publish_text(&self, run: &Run, path: &str, text: &str) -> i64 {
		use sha2::Digest as _;
		let bytes = text.as_bytes();
		let digest =
			aidash_domain::capabilities::Digest::from_bytes(sha2::Sha256::digest(bytes).into());
		let size = bytes.len();
		self.store
			.capabilities
			.blob_store()
			.await
			.unwrap()
			.put_if_absent(
				"acme",
				digest,
				size as u64,
				Box::pin(std::io::Cursor::new(bytes.to_vec())),
			)
			.await
			.unwrap();
		let mut tx = self.database.begin_fixture().await;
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
		let change = Change::Put {
			path: path.into(),
			digest: digest.to_string(),
			size: size as i64,
			media_type: "text/plain".into(),
			index: false,
		};
		let base = BaseVersion::New(NewFile::New);
		published(
			self.publish_change(run, base, path, change, Uuid::new_v4())
				.await,
		)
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
	let mut f = Fixture::new(database.await).await;
	let directory = tempfile::tempdir().unwrap();
	f.store_blobs(directory.path());
	let seed = f.run().await;
	let path = "multibyte.txt";
	let version = f.publish_text(&seed, path, "a日本語z").await;
	let reader = f.run().await;
	let node = if use_address {
		f.store.deployment.node(f.node.clone()).to_string()
	} else {
		f.node.to_string()
	};
	let mut offset = 2;
	for (effective, next, content) in [(1, Some(4), "日"), (4, Some(7), "本"), (7, None, "語z")]
	{
		let page = f
			.file_tool(
				&reader,
				"file_read",
				json!({
					"drive":{"node":node,"path":path,"version":version},
					"representation":"text",
					"offset":offset,
					"max_bytes":4
				}),
			)
			.await
			.unwrap();
		assert_eq!(page["encoding"], "utf8");
		assert_eq!(page["content"], content);
		assert_eq!(page["version"], version);
		assert_eq!(page["bytes"], content.len());
		assert_eq!(page["offset"], effective);
		assert_eq!(page["next_offset"], json!(next));
		if let Some(next) = page["next_offset"].as_u64() {
			offset = next;
		}
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_text_read_never_answers_with_the_bytes_of_a_replaced_file(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	let mut f = Fixture::new(database.await).await;
	let directory = tempfile::tempdir().unwrap();
	f.store_blobs(directory.path());
	let seed = f.run().await;
	let first = f.publish_text(&seed, "note.txt", "first").await;
	let reader = f.run().await;
	let input = json!({"drive":{"node":f.node,"path":"note.txt"}});
	let Ok(tools::Step::Outside(fetch)) = f.step(&reader, "file_read", &input, None).await else {
		panic!("a text read needs bytes")
	};
	let fetched = f.fetch(fetch).await.unwrap();
	// Another file takes the path while the bytes are read.
	let trash = Change::Trash {
		path: "note.txt".into(),
	};
	published(
		f.publish_change(
			&seed,
			BaseVersion::Version(first),
			"note.txt",
			trash,
			Uuid::new_v4(),
		)
		.await,
	);
	f.publish_text(&seed, "note.txt", "other").await;

	let Ok(tools::Step::Outside(fetch)) = f.step(&reader, "file_read", &input, Some(fetched)).await
	else {
		panic!("the bytes belong to the file that was replaced")
	};
	let fetched = f.fetch(fetch).await.unwrap();
	let Ok(tools::Step::Ready(answer)) = f.step(&reader, "file_read", &input, Some(fetched)).await
	else {
		panic!("nothing changed since")
	};
	assert_eq!(answer["content"], "other");
}

#[rstest::rstest]
#[tokio::test]
async fn a_drive_search_answers_in_parts_and_records_what_it_shows(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	let mut f = Fixture::new(database.await).await;
	let directory = tempfile::tempdir().unwrap();
	f.store_blobs(directory.path());
	let seed = f.run().await;
	f.publish_text(&seed, "a.txt", "needle one\nhay\nneedle two")
		.await;
	f.publish_text(&seed, "b.txt", "nothing").await;
	f.publish_text(&seed, "c.txt", "needle three\n").await;
	let reader = f.run().await;
	let mut input = json!({"scope":"drive","mode":"literal","query":"needle","limit":1});
	let mut lines = Vec::new();
	loop {
		let page = f
			.file_tool(&reader, "file_search", input.clone())
			.await
			.unwrap();
		for found in page["matches"].as_array().unwrap() {
			lines.push(json!([
				found["drive"]["path"],
				found["line"],
				found["text"]
			]));
		}
		assert!(lines.len() <= 3, "{lines:?}");
		if page["truncated"] == false {
			break;
		}
		input["cursor"] = page["next_cursor"].clone();
	}
	assert_eq!(
		lines,
		[
			json!(["a.txt", 1, "needle one"]),
			json!(["a.txt", 3, "needle two"]),
			json!(["c.txt", 1, "needle three"]),
		]
	);
	let mut tx = f.database.begin_fixture().await;
	let reads: Vec<Json> = db::rows(
		tx.as_mut(),
		&db::select("drive_run_reads", "acme")
			.and_where(db::col("run_id").eq(Expr::value(reader.id)))
			.to_owned(),
	)
	.await
	.unwrap();
	assert_eq!(reads.len(), 2, "{reads:?}");
	tx.rollback().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn a_drive_search_drops_what_the_run_may_no_longer_read(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	let mut f = Fixture::new(database.await).await;
	let directory = tempfile::tempdir().unwrap();
	f.store_blobs(directory.path());
	let seed = f.run().await;
	f.publish_text(&seed, "a.txt", "needle").await;
	let reader = f.run().await;
	let input = json!({"scope":"drive","mode":"literal","query":"needle"});
	let Ok(tools::Step::Outside(fetch)) = f.step(&reader, "file_search", &input, None).await else {
		panic!("a text search needs bytes")
	};
	let fetched = f.fetch(fetch).await.unwrap();
	// The Drive is closed and withdrawn from this person while its text is read.
	// An open Drive would stay readable to the whole Tenant.
	let mut tx = f.database.begin_fixture().await;
	let drive = db::by_node(tx.as_mut(), "acme", &f.node, true)
		.await
		.unwrap();
	db::update(
		tx.as_mut(),
		"drives",
		"acme",
		drive.id,
		[("closed", Expr::value(true).into())],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let policy = json!({
		"tenant":"acme",
		"subjects":{"alice":{"kind":"user"}},
		"policies":[
			{"id":"work","effect":"allow","subjects":{"any":true},
				"actions":["*"],"resources":{"kinds":["*"]}},
			{"id":"withdrawn","effect":"deny","subjects":{"any":true},
				"actions":["*"],"resources":{"kinds":["node"]}}
		]
	});
	Authorization {
		pool: f.database.pool().await,
	}
	.replace(
		"acme",
		1,
		serde_json::from_value(policy).unwrap(),
		"fixture",
	)
	.await
	.unwrap();

	let answer = f.step(&reader, "file_search", &input, Some(fetched)).await;
	let Ok(tools::Step::Ready(answer)) = answer else {
		panic!("no file is left to read")
	};
	assert_eq!(answer["matches"], json!([]), "{answer}");
	assert_eq!(answer["next_cursor"], Json::Null);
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
	let error = f
		.file_tool(
			&reader,
			"file_read",
			json!({
				"drive":{"node":format!("aidash://other/{}", f.node),"path":"a","version":version},
				"representation":"metadata"
			}),
		)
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
			let input = json!({"drive":{"node":f.node,"path":path,"version":first},
                "representation":"metadata","pin_snapshot":pin});
			let result = f.file_tool(&reader, "file_read", input).await;
			if path == "book" {
				assert_eq!(result.unwrap()["added_in_version"], first);
			} else {
				assert_eq!(
					tools::refusal_of(&result.unwrap_err()),
					Some(DriveRefusal::Reason(DriveReason::VersionPinned))
				);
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
	use crate::apps::identity::services::execution::{ToolBatchLease, WorkerAuthority};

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
	// Use an unrelated row as a transaction marker. Reacquiring the same
	// policy after an early commit would not recover this lock.
	let marker = Query::select()
		.column(Alias::new("size"))
		.from(Alias::new("core_blobs"))
		.and_where(Expr::col("tenant").eq("acme"))
		.and_where(Expr::col("digest").eq("b".repeat(64)))
		.to_owned();
	// A worker opens its step lease inside its root, never around it.
	let (worker, result) = crate::database::provider_io::run_owner(
		crate::database::provider_io::run_root(async |outside| {
			let mut lease = Access::begin(&f.store, &f.identity).await.unwrap();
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
			let worker = WorkerAuthority::new(
				f.store.clone(),
				reader.metadata(),
				None,
				ToolBatchLease::of_calls(lease),
			);
			let result = worker
				.drive_tool(
					outside,
					&f.store,
					&reader,
					"file_read",
					json!({"drive":{"node": f.node, "path":"missing.pdf"}, "representation":"page_image", "page":1}),
					"absent-page",
				)
				.await;
			(worker, result)
		}),
	)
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
	assert!(worker.release().await.unwrap());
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

/// A copy whose answer was lost is sent again under its key. While the caller reads the
/// Drive file it gets the recorded result; once it cannot, it gets neither that result nor a
/// claim that nothing ran (#2199).
#[rstest::rstest]
#[tokio::test]
async fn a_recorded_drive_copy_is_withheld_once_its_file_cannot_be_read(
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	use crate::apps::{drives::copy, execution::capabilities::sessions};
	let mut fixture = Fixture::new(database.await).await;
	let blobs = tempfile::tempdir().unwrap();
	fixture.store_blobs(blobs.path());
	let run = fixture.run().await;
	let version = fixture.publish_text(&run, "books/a.txt", "words").await;
	let key = Uuid::new_v4();
	let arguments =
		json!({"idempotency_key":key,"drive":{"node":fixture.node,"path":"books/a.txt"}});
	let recorded = json!({"status":"completed","path":"shared/drive/books/a.txt",
		"source":{"drive":{"node":fixture.node,"path":"books/a.txt","version":version}}});
	let call = copy::copy_call(&run, &serde_json::from_value(arguments.clone()).unwrap());
	let mut access = Access::begin(&fixture.store, &fixture.identity)
		.await
		.unwrap();
	let kept = sessions::cache_copy(&mut access, key, "digest", &call, &recorded).await;
	access.finish(kept).await.unwrap();
	// A worker opens its step lease inside its root, never around it.
	let retry = async || {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				let access = crate::database::native::Open::with(outside, async |_opening| {
					Access::begin(&fixture.store, &fixture.identity).await
				})
				.await?;
				tools::copy(&fixture.store, access, &run, arguments.clone(), None).await
			},
		))
		.await
		.unwrap()
	};

	let readable = retry().await;
	// The Drive is closed, and the caller may no longer use or administer the Node.
	let auth = Authorization {
		pool: fixture.database.pool().await,
	};
	auth.replace(
		"acme",
		1,
		serde_json::from_value(json!({
			"tenant":"acme",
			"subjects":{"alice":{"kind":"user"}},
			"policies":[
				{"id":"work","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},
				{"id":"no-node","effect":"deny","subjects":{"any":true},"actions":["node.use","node.administer"],"resources":{"kinds":["node"]}}
			]
		}))
		.unwrap(),
		"fixture",
	)
	.await
	.unwrap();
	sqlx::query("UPDATE drives SET closed = true WHERE tenant = 'acme'")
		.execute(fixture.store.pool.fixture_driver())
		.await
		.unwrap();
	let refused = retry().await;

	assert_eq!(readable, recorded);
	assert_eq!(refused["status"], "uncertain", "{refused}");
	assert_eq!(
		refused["error"]["code"], "drive_copy_result_withheld",
		"{refused}"
	);
	assert_eq!(refused.get("path"), None, "{refused}");
}
