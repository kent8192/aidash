//! Document lookup against the same worker and consumer authorities as Read Recheck.
use super::*;
use crate::apps::knowledge::repositories::memory_documents::phase2::fences::withdraw;
use crate::apps::knowledge::services::memory_lookup::local;
use aidash_domain::agent_result::Explain as _;
use aidash_domain::memory::{
	documents::{PersonalOwner, SourceRevocationKind},
	lookup::{Lookup, PAGE_OUTPUT_BYTES, READ_BYTES},
};
use serde_json::json;

impl Fixture {
	pub(super) async fn memory_remote_grant(&self, node: &aidash_domain::nodes::NodeName) -> Uuid {
		let grant = Uuid::new_v4();
		sqlx::query("INSERT INTO authorization_remote_grants (id,tenant,task_id,task_revision,thread_id,node,node_id,credential_id,root_subject,subject_chain,inspection,expires_at,revoked,semantic) VALUES ($1,'acme',$2,1,$3,$4,'aidash://peer',$5,'reader',ARRAY['reader'],'{}',clock_timestamp()+interval '1 day',false,'{\"mode\":\"disabled\"}')").bind(grant).bind(self.task).bind(self.thread).bind(node.as_str()).bind(self.identity.credential_id).execute(self.driver()).await.unwrap();
		grant
	}

	pub(super) async fn lookup(&self, name: &str, input: Value) -> Result<Value> {
		let mut run = crate::database::test_root(async |outside| {
			self.store
				.run(outside, &TenancyScope::tenant("acme")?, self.run)
				.await
		})
		.await?;
		run.home_node = format!("{DEPLOYMENT}/{}", run.node);
		let agent = aidash_domain::agent_subject(&run.home_node, &run.agent_id, &run.agent_version);
		let (revision, mut raw): (i64, Value) = sqlx::query_as(
			"SELECT revision, document FROM authorization_bundles WHERE tenant = 'acme'",
		)
		.fetch_one(self.driver())
		.await
		.unwrap();
		if raw["subjects"].get(&agent).is_none() {
			raw["subjects"][&agent] = json!({"kind": "agent", "node": run.node.as_str()});
			self.replace_policy(revision, raw).await;
		}
		let chain = vec!["reader".to_owned(), agent];
		{
			let mut tx = self
				.store
				.pool
				.begin(&aidash_application::tenancy::TEST_FIXTURE)
				.await
				.unwrap();
			crate::database::lock_order::execute_update_for_mode(
				tx.as_mut(),
				crate::database::lock_order::LockResource::TaskExecutions,
				vec![crate::database::lock_order::LockKey::Uuid(self.run)],
				crate::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value(
							reinhardt::query::Alias::new("home_node"),
							run.home_node.as_str(),
						)
						.and_where(
							reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
								.eq(reinhardt::query::Expr::value(self.run)),
						);
				},
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
		}
		sqlx::query("UPDATE authorization_execution SET subject_chain = $1 WHERE run_id = $2")
			.bind(&chain)
			.bind(self.run)
			.execute(self.driver())
			.await
			.unwrap();
		let (request, ere) = Lookup::parse(name, input)?;
		Ok(json!(
			crate::database::test_root(async |outside| local(
				outside,
				&self.store,
				&run,
				request,
				ere
			)
			.await)
			.await?
		))
	}
	pub(super) async fn document(&self, n: u128, path: &str, body: &str) -> Uuid {
		let id = Uuid::from_u128(n);
		sqlx::query("INSERT INTO memory_documents(id,tenant,scope_kind,virtual_path,doc_kind,title,body,categories,maturity,verification,revision,revoked,metadata,created_at,updated_at) VALUES ($1,'acme','tenant',$2,'topic',$2,$3,'[\"procedure\"]','pattern','unverified',1,false,'{}',now(),now())")
 .bind(id).bind(path).bind(body).execute(self.driver()).await.unwrap();
		id
	}
}

#[rstest]
#[tokio::test]
async fn reopened_worker_includes_another_subject_only_after_grant_binding(
	#[future] database: DatabaseFixture,
) {
	use crate::authorization::identity::OriginChecks;
	use crate::database::lock_order::{LockKey, LockMode, LockResource, execute_insert_for_mode};
	use reinhardt::query::{Alias, IntoValue};
	let f = fixture(database.await, 0).await;
	let grant = f
		.memory_remote_grant(&aidash_domain::nodes::NodeName::derived("acme"))
		.await;
	let scope = TenancyScope::tenant("acme").unwrap();
	let mut tx = f.store.pool.begin(&scope).await.unwrap();
	let before = OriginChecks::candidate_subjects(tx.as_mut(), "acme", "worker")
		.await
		.unwrap();
	assert!(!before.iter().any(|s| s == "reader"));
	execute_insert_for_mode(
		tx.as_mut(),
		LockResource::AuthorizationRemoteExecution,
		vec![LockKey::Uuid(grant)],
		LockMode::Update,
		true,
		|insert| {
			insert
				.columns(
					[
						"grant_id",
						"tenant",
						"admission_id",
						"task_id",
						"task_revision",
						"initial_task",
						"human_requests",
					]
					.map(Alias::new),
				)
				.values_panic([
					IntoValue::into_value(grant),
					"acme".into(),
					Uuid::new_v4().into(),
					f.task.into(),
					1_i64.into(),
					IntoValue::into_value(json!({})),
					IntoValue::into_value(json!([])),
				]);
		},
	)
	.await
	.unwrap();
	let after = OriginChecks::candidate_subjects(tx.as_mut(), "acme", "worker")
		.await
		.unwrap();
	assert!(after.iter().any(|s| s == "reader"));
	assert!(after.iter().any(|s| s == "worker"));
	tx.rollback().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn memory_lookup_filters_and_reauthorizes_every_page(#[future] database: DatabaseFixture) {
	let f = fixture(database.await, 0).await;
	f.document(1, "ops/a", "intro\n東京ＡＢＣ").await;
	let b = f.document(2, "ops/b", "東京秘密").await;
	f.document(3, "ops/c", "東京").await;
	let other = f.document(4, "ops/private", "東京秘密").await;
	sqlx::query("UPDATE memory_documents SET scope_kind='personal', owner_kind='subject',owner_id='viewer' WHERE id=$1").bind(other).execute(f.driver()).await.unwrap();
	let list = f
		.lookup("memory_list", json!({"scope":"personal"}))
		.await
		.unwrap();
	assert_eq!(list["entries"], json!([]));
	let mut input = json!({"scope":"tenant","query":"東京","category":"procedure","limit":1,"path_prefix":"ops/"});
	let page = f.lookup("memory_grep", input.clone()).await.unwrap();
	assert_eq!(page["entries"][0]["from_line"], 2);
	assert_eq!(page["entries"][0]["path"], "ops/a");
	assert!(page["cursor"].is_string());
	input["cursor"] = page["cursor"].clone();
	let mut changed = input.clone();
	changed["regex"] = json!(true);
	assert!(f.lookup("memory_grep", changed).await.is_err());
	sqlx::query("UPDATE memory_documents SET revoked=true WHERE id=$1")
		.bind(b)
		.execute(f.driver())
		.await
		.unwrap();
	let next = f.lookup("memory_grep", input).await.unwrap();
	assert_eq!(next["entries"][0]["path"], "ops/c");
	assert_eq!(next["cursor"], Value::Null);
	let found = f
		.lookup(
			"memory_grep",
			json!({"scope":"tenant","regex":true,"query":"^東京Ａ"}),
		)
		.await
		.unwrap();
	let hit = &found["entries"][0];
	let text=f.lookup("memory_read",json!({"scope":"tenant","path":hit["path"],"from_line":hit["from_line"],"through_line":hit["through_line"]})).await.unwrap();
	assert_eq!(text["text"], "東京ＡＢＣ");
	assert_eq!(text["text"], hit["snippet"]);
	let key = aidash_domain::registry::rules::digest(&json!(["acme", "capital"]));
	sqlx::query(
		"INSERT INTO memory_synonyms(tenant,term,synonyms) VALUES('acme',$1,ARRAY['東京'])",
	)
	.bind(&key[7..])
	.execute(f.driver())
	.await
	.unwrap();
	for (regex, count) in [(false, 2), (true, 0)] {
		let result = f
			.lookup(
				"memory_grep",
				json!({"scope":"tenant","query":"capital","regex":regex}),
			)
			.await
			.unwrap();
		assert_eq!(result["entries"].as_array().unwrap().len(), count);
		assert_eq!(result["truncated"], false);
	}
	f.document(5, "big", &"a".repeat(4 * 1024 * 1024 + 1)).await;
	let clipped = f
		.lookup(
			"memory_grep",
			json!({"scope":"tenant","query":"z","regex":true,"path_prefix":"big"}),
		)
		.await
		.unwrap();
	assert_eq!(clipped["entries"], json!([]));
	assert_eq!(clipped["truncated"], true);
}

#[rstest]
#[tokio::test]
async fn memory_lookup_names_what_the_agent_can_correct_and_nothing_hidden(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	f.document(1, "ops/a", "one line").await;
	let other = f.document(2, "ops/private", "one line").await;
	sqlx::query("UPDATE memory_documents SET scope_kind='personal', owner_kind='subject',owner_id='viewer' WHERE id=$1").bind(other).execute(f.driver()).await.unwrap();
	let code = |result: Result<Value>| match result {
		Err(Error::ToolRefused(refusal)) => refusal.explain().code().as_str().to_owned(),
		Err(Error::ForbiddenBecause(reason)) => format!("{reason:?}"),
		other => panic!("{other:?}"),
	};
	for cursor in [
		"not a cursor",
		r#"["2000-01-01T00:00:00Z","00000000-0000-0000-0000-000000000001","x"]"#,
	] {
		let result = f
			.lookup("memory_list", json!({"scope":"tenant","cursor":cursor}))
			.await;
		assert_eq!(code(result), "memory_cursor_invalid");
	}
	let read = |scope: &str, path: &str| json!({"scope":scope,"path":path,"from_line":9});
	assert_eq!(
		code(f.lookup("memory_read", read("tenant", "ops/a")).await),
		"memory_read_range_invalid"
	);
	// A hidden document answers as an absent one, whatever range was asked.
	assert_eq!(
		code(
			f.lookup("memory_read", read("personal", "ops/private"))
				.await
		),
		"NotVisible"
	);
	assert_eq!(
		code(f.lookup("memory_read", read("personal", "ops/none")).await),
		"NotVisible"
	);
}

#[rstest]
#[tokio::test]
async fn memory_lookup_pages_stay_within_the_output_limit(#[future] database: DatabaseFixture) {
	let f = fixture(database.await, 0).await;
	let line = "東京".repeat(200);
	for n in 1..=20 {
		f.document(n, &format!("wide/{n:02}"), &line).await;
	}
	let mut input = json!({"scope":"tenant","query":"東京","path_prefix":"wide/"});
	let mut paths = vec![];
	loop {
		let page = f.lookup("memory_grep", input.clone()).await.unwrap();
		assert!(serde_json::to_vec(&page).unwrap().len() <= PAGE_OUTPUT_BYTES);
		let entries = page["entries"].as_array().unwrap();
		assert!(!entries.is_empty());
		paths.extend(entries.iter().map(|hit| hit["path"].clone()));
		// Only what the page carries counts as read.
		let read: i64 =
			sqlx::query_scalar("SELECT count(*) FROM memory_document_reads WHERE run_id=$1")
				.bind(f.run)
				.fetch_one(f.driver())
				.await
				.unwrap();
		assert_eq!(read as usize, paths.len());
		assert_eq!(page["truncated"], page["cursor"].is_string());
		if page["cursor"].is_null() {
			break;
		}
		input["cursor"] = page["cursor"].clone();
	}
	let wanted: Vec<Value> = (1..=20).map(|n| json!(format!("wide/{n:02}"))).collect();
	assert_eq!(paths, wanted);
}

#[rstest]
#[tokio::test]
async fn memory_lookup_grant_recheck_survives_snapshot_purge(#[future] database: DatabaseFixture) {
	let f = fixture(database.await, 0).await;
	let id = f.document(1, "topic", "updated").await;
	let source = Uuid::new_v4();
	let grant = Uuid::new_v4();
	sqlx::query("UPDATE memory_documents SET revision=2 WHERE id=$1")
		.bind(id)
		.execute(f.driver())
		.await
		.unwrap();
	sqlx::query("INSERT INTO memory_document_versions(id,tenant,document_id,revision,body,metadata,editor_kind,reason,idempotency_key,created_at) VALUES ($1,'acme',$2,1,$3,'{}','host','initial','key',now())").bind(Uuid::new_v4()).bind(id).bind(format!("{}終","日".repeat(READ_BYTES / 3))).execute(f.driver()).await.unwrap();
	sqlx::query("INSERT INTO memory_sources(id,tenant,source_kind,source_key,source_revision,scope_kind,status,do_not_relearn,fence_epoch,metadata) VALUES ($1,'acme','run','case',1,'personal','complete',false,0,'{}')").bind(source).execute(f.driver()).await.unwrap();
	sqlx::query("INSERT INTO memory_sharing_grants(id,tenant,source_id,source_revision,scope_kind,granted_by,granted_at) VALUES ($1,'acme',$2,1,'tenant','reader',now())").bind(grant).bind(source).execute(f.driver()).await.unwrap();
	sqlx::query("INSERT INTO memory_document_sources(id,tenant,document_id,document_revision,source_id,source_revision,grant_id) VALUES ($1,'acme',$2,1,$3,1,$4)").bind(Uuid::new_v4()).bind(id).bind(source).bind(grant).execute(f.driver()).await.unwrap();
	// A snapshot can appear between two statements of a lookup that names its
	// revision. The sources of that revision were not there to be checked.
	sqlx::query("INSERT INTO memory_document_versions(id,tenant,document_id,revision,body,metadata,editor_kind,reason,idempotency_key,created_at) VALUES ($1,'acme',$2,3,'not published yet','{}','host','next','next',now())").bind(Uuid::new_v4()).bind(id).execute(f.driver()).await.unwrap();
	assert!(
		f.lookup(
			"memory_read",
			json!({"scope":"tenant","path":"topic","revision":3})
		)
		.await
		.is_err()
	);
	let mut input = json!({"scope":"tenant","path":"topic","revision":1});
	let first = f.lookup("memory_read", input.clone()).await.unwrap();
	assert_eq!(first["char_offset"], READ_BYTES / 3);
	input["char_offset"] = first["char_offset"].clone();
	assert_eq!(
		f.lookup("memory_read", input.clone()).await.unwrap()["text"],
		"終"
	);
	let consumer = finished_run(&f).await;
	sqlx::query("DELETE FROM memory_document_versions WHERE document_id=$1")
		.bind(id)
		.execute(f.driver())
		.await
		.unwrap();
	f.recheck().await.unwrap();
	assert!(walk_as(&f, consumer, f.run).await.0);
	sqlx::query("UPDATE memory_sharing_grants SET revoked_at=now() WHERE id=$1")
		.bind(grant)
		.execute(f.driver())
		.await
		.unwrap();
	assert!(f.recheck().await.is_err());
	assert!(!walk_as(&f, consumer, f.run).await.0);
}

#[rstest]
#[tokio::test]
async fn memory_lookup_refuses_revoked_explicit_revision_and_live_disable(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	let id = f.document(1, "guide", "private").await;
	let input = json!({"scope":"tenant","path":"guide","revision":1});
	sqlx::query("INSERT INTO tenant_execution_settings(tenant,lease_recovery_limit,revision,updated_at,updated_by,disabled_preinstalled_tools) VALUES('acme',5,1,now(),'reader','[\"aidash.memory_lookup\"]')").execute(f.driver()).await.unwrap();
	assert!(f.lookup("memory_read", input.clone()).await.is_err());
	sqlx::query(
		"UPDATE tenant_execution_settings SET disabled_preinstalled_tools='[]' WHERE tenant='acme'",
	)
	.execute(f.driver())
	.await
	.unwrap();
	assert_eq!(
		f.lookup("memory_read", input.clone()).await.unwrap()["text"],
		"private"
	);
	sqlx::query("UPDATE memory_documents SET revoked=true WHERE id=$1")
		.bind(id)
		.execute(f.driver())
		.await
		.unwrap();
	// Independent reader has no earlier read that could preempt the lookup.
	let mut reader = f.access().await;
	let (query, ere) = Lookup::parse("memory_read", input).unwrap();
	let data = crate::apps::knowledge::services::memory_lookup::execute(
		&mut reader,
		crate::apps::knowledge::repositories::memory_lookup::Reader::Run(f.run),
		&aidash_domain::nodes::NodeName::derived("acme"),
		None,
		true,
		query,
		ere,
	)
	.await;
	assert!(data.is_err_and(|error| error.is_forbidden()));
}

impl Fixture {
	/// A source of one revision of a document, shared with the Tenant by a grant.
	async fn shared_source(&self, document: Uuid, revision: i64) -> (Uuid, Uuid) {
		let (source, grant) = (Uuid::new_v4(), Uuid::new_v4());
		sqlx::query("INSERT INTO memory_sources(id,tenant,source_kind,source_key,source_revision,scope_kind,status,do_not_relearn,fence_epoch,metadata) VALUES ($1,'acme','run',$2,1,'personal','complete',false,0,'{}')").bind(source).bind(source.to_string()).execute(self.driver()).await.unwrap();
		sqlx::query("INSERT INTO memory_sharing_grants(id,tenant,source_id,source_revision,scope_kind,granted_by,granted_at) VALUES ($1,'acme',$2,1,'tenant','reader',now())").bind(grant).bind(source).execute(self.driver()).await.unwrap();
		sqlx::query("INSERT INTO memory_document_sources(id,tenant,document_id,document_revision,source_id,source_revision,grant_id) VALUES ($1,'acme',$2,$3,$4,1,$5)").bind(Uuid::new_v4()).bind(document).bind(revision).bind(source).bind(grant).execute(self.driver()).await.unwrap();
		(source, grant)
	}

	/// Withdraw a source. The withdrawal ledger keeps it even when the database
	/// goes back to the state before, as it does when a backup is restored.
	async fn withdraw(&self, source: Uuid, kind: SourceRevocationKind, restore: bool) {
		let mut tx = self
			.store
			.pool
			.begin(&TenancyScope::tenant("acme").unwrap())
			.await
			.unwrap();
		withdraw(&mut tx, "acme", source, kind).await.unwrap();
		if restore {
			tx.rollback().await.unwrap();
		} else {
			tx.commit().await.unwrap();
		}
	}
}

/// ADR 0242: a Remote Grant whose binding declares only its own bank reads nothing
/// that its Home shares.
#[rstest]
#[tokio::test]
async fn memory_lookup_of_a_grant_without_a_shared_bank_stays_personal(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	use crate::apps::knowledge::{
		repositories::memory_lookup::{Reader, reads},
		services::memory_lookup::{execute, visible},
	};
	use aidash_domain::memory::{
		Bank,
		documents::{MemoryScope, ProvenanceRef},
	};

	let guide = f.document(1, "guide", "shared rule").await;
	let (source_id, grant_id) = f.shared_source(guide, 1).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let grant = f.memory_remote_grant(&node).await;
	let participant = Uuid::new_v4();
	let bank = Bank {
		home: format!("{DEPLOYMENT}/{node}"),
		tenant: "acme".into(),
		thread: f.thread,
		participant: Some(participant),
	};
	let lookup = async |scope: &str, shared: bool, commit: bool| {
		let mut reader = f.access().await;
		let (query, ere) =
			Lookup::parse("memory_grep", json!({"scope":scope,"query":"shared"})).unwrap();
		let data = execute(
			&mut reader,
			Reader::Grant(grant),
			&node,
			Some(PersonalOwner::RemoteParticipant {
				home_node: bank.home.clone(),
				participant: participant.to_string(),
			}),
			shared,
			query,
			ere,
		)
		.await;
		if !commit {
			assert_eq!(json!(data.unwrap())["entries"][0]["path"], "guide");
			return reader
				.finish(Err(Error::Conflict("receipt failed".into())))
				.await;
		}
		reader
			.finish(data)
			.await
			.map(|data| json!(data)["entries"].clone())
	};
	for scope in ["tenant", "node"] {
		assert!(matches!(
			lookup(scope, false, true).await,
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied
			))
		));
	}
	assert_eq!(lookup("personal", false, true).await.unwrap(), json!([]));
	let recorded = async |reader| {
		let mut access = f.access().await;
		let rows = reads(&mut **access.tx, "acme", reader).await;
		access.finish(rows).await.unwrap()
	};
	assert!(matches!(
		lookup("tenant", true, false).await,
		Err(Error::Conflict(_))
	));
	assert!(recorded(Reader::Grant(grant)).await.is_empty());
	for _ in 0..2 {
		assert_eq!(
			lookup("tenant", true, true).await.unwrap()[0]["path"],
			"guide"
		);
	}
	assert_eq!(
		recorded(Reader::Grant(grant)).await,
		vec![(
			MemoryScope::Tenant,
			guide,
			1,
			vec![ProvenanceRef {
				source_id,
				source_revision: 1,
				grant_id: Some(grant_id),
			}]
		)]
	);
	assert!(recorded(Reader::Run(f.run)).await.is_empty());
	let recheck = async || {
		let mut access = f.access().await;
		let result = visible(&mut access, Reader::Grant(grant), Some(&bank)).await;
		access.finish(result).await.unwrap()
	};
	assert!(recheck().await);
	f.withdraw(source_id, SourceRevocationKind::Unshare { grant_id }, false)
		.await;
	assert!(!recheck().await);
}

/// ADR 0242: the withdrawal of an old revision does not hide the current one.
#[rstest]
#[tokio::test]
async fn memory_lookup_refuses_a_withdrawn_revision_and_reads_the_current_one(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	let id = f.document(1, "guide", "current").await;
	sqlx::query("UPDATE memory_documents SET revision=2 WHERE id=$1")
		.bind(id)
		.execute(f.driver())
		.await
		.unwrap();
	sqlx::query("INSERT INTO memory_document_versions(id,tenant,document_id,revision,body,metadata,editor_kind,reason,idempotency_key,created_at) VALUES ($1,'acme',$2,1,'withdrawn','{}','host','initial','key',now())").bind(Uuid::new_v4()).bind(id).execute(f.driver()).await.unwrap();
	let (old, _) = f.shared_source(id, 1).await;
	f.shared_source(id, 2).await;
	f.withdraw(old, SourceRevocationKind::Deletion, false).await;

	let read = async |revision: i64| {
		f.lookup(
			"memory_read",
			json!({"scope":"tenant","path":"guide","revision":revision}),
		)
		.await
	};
	assert!(matches!(read(1).await, Err(Error::ForbiddenBecause(_))));
	assert_eq!(read(2).await.unwrap()["text"], "current");
}

/// ADR 0242: a restored backup still has the rows of memory that was erased or
/// unshared after it was taken. The ledger outlives the database.
#[rstest]
#[tokio::test]
async fn memory_lookup_and_recheck_follow_the_ledger_after_a_restored_backup(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	f.document(1, "clean", "secret rule").await;
	let erased = f.document(2, "erased", "secret one").await;
	let unshared = f.document(3, "unshared", "secret two").await;
	let delivered = f.document(4, "delivered", "secret three").await;
	let (erased, _) = f.shared_source(erased, 1).await;
	let (unshared, grant_id) = f.shared_source(unshared, 1).await;
	let (delivered, _) = f.shared_source(delivered, 1).await;
	let read = async |path: &str| {
		f.lookup("memory_read", json!({"scope":"tenant","path":path}))
			.await
	};
	f.withdraw(erased, SourceRevocationKind::Erasure, true)
		.await;
	f.withdraw(unshared, SourceRevocationKind::Unshare { grant_id }, true)
		.await;
	for path in ["erased", "unshared"] {
		assert!(
			matches!(read(path).await, Err(Error::ForbiddenBecause(_))),
			"{path}"
		);
	}
	let found = f
		.lookup("memory_grep", json!({"scope":"tenant","query":"secret"}))
		.await
		.unwrap();
	let paths: Vec<_> = found["entries"]
		.as_array()
		.unwrap()
		.iter()
		.map(|entry| entry["path"].as_str().unwrap())
		.collect();
	assert_eq!(paths, ["clean", "delivered"]);
	f.recheck().await.unwrap();

	// A Run that already read the memory stops as well.
	f.withdraw(delivered, SourceRevocationKind::Erasure, true)
		.await;
	assert!(f.recheck().await.is_err());
}

/// ADR 0242: without the ledger nobody can prove that a source still stands.
#[rstest]
#[tokio::test]
async fn memory_lookup_and_recheck_refuse_sourced_memory_without_the_ledger(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	let id = f.document(1, "guide", "rule").await;
	f.shared_source(id, 1).await;
	let read = async || {
		f.lookup("memory_read", json!({"scope":"tenant","path":"guide"}))
			.await
	};
	assert_eq!(read().await.unwrap()["text"], "rule");
	f.recheck().await.unwrap();

	let ledger = f._database.recovery_directory.path().join("read-recheck");
	let (epoch, away) = (ledger.join("epoch.cbor"), ledger.join("epoch.away"));
	std::fs::rename(&epoch, &away).unwrap();
	assert!(read().await.is_err());
	assert!(f.recheck().await.is_err());

	std::fs::rename(&away, &epoch).unwrap();
	assert_eq!(read().await.unwrap()["text"], "rule");
	f.recheck().await.unwrap();
}

/// Losing a Thread by an ordinary policy change writes no withdrawal. What was
/// learned from the Thread is hidden all the same, and comes back with access.
#[rstest]
#[tokio::test]
async fn personal_memory_of_a_restricted_thread_follows_the_right_to_read_it(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	let restricted = private_fixture_thread(&f).await;
	for (n, path, metadata) in [
		(
			1,
			"topics/restricted.md",
			json!({"restricted_threads":[f.thread, restricted]}),
		),
		(
			2,
			"topics/open.md",
			json!({"restricted_threads":null,"thread_id":restricted}),
		),
		(
			3,
			"topics/other.md",
			json!({"restricted_threads":[f.thread]}),
		),
	] {
		let document = f.document(n, path, "text").await;
		sqlx::query("UPDATE memory_documents SET scope_kind='personal', owner_kind='subject', owner_id='reader' WHERE id=$1").bind(document).execute(f.driver()).await.unwrap();
		let source = Uuid::new_v4();
		sqlx::query("INSERT INTO memory_sources(id,tenant,source_kind,source_key,source_revision,scope_kind,status,do_not_relearn,fence_epoch,metadata) VALUES ($1,'acme','run',$2,1,'personal','complete',false,0,$3)")
			.bind(source)
			.bind(source.to_string())
			.bind(metadata)
			.execute(f.driver())
			.await
			.unwrap();
		sqlx::query("INSERT INTO memory_document_sources(id,tenant,document_id,document_revision,source_id,source_revision) VALUES ($1,'acme',$2,1,$3,1)")
			.bind(Uuid::new_v4())
			.bind(document)
			.bind(source)
			.execute(f.driver())
			.await
			.unwrap();
	}
	let read = json!({"scope":"personal","path":"topics/restricted.md"});
	let other = json!({"scope":"personal","path":"topics/other.md"});
	f.lookup("memory_read", other.clone()).await.unwrap();

	let policy = async || -> (i64, Value) {
		sqlx::query_as("SELECT revision, document FROM authorization_bundles WHERE tenant = 'acme'")
			.fetch_one(f.driver())
			.await
			.unwrap()
	};
	let (revision, allowed) = policy().await;
	let mut denied = allowed.clone();
	denied["policies"].as_array_mut().unwrap().push(json!({
		"id": "left-the-thread",
		"effect": "deny",
		"subjects": {"ids": ["reader"]},
		"actions": ["thread.read"],
		"resources": {"kinds": ["thread"], "ids": [restricted]},
	}));
	f.replace_policy(revision, denied.clone()).await;
	// The Run holds nothing from the lost Thread yet, so only that is hidden.
	assert!(matches!(
		f.lookup("memory_read", read.clone()).await,
		Err(Error::ForbiddenBecause(_))
	));
	let list = f
		.lookup("memory_list", json!({"scope":"personal"}))
		.await
		.unwrap();
	let paths: Vec<_> = list["entries"]
		.as_array()
		.unwrap()
		.iter()
		.map(|entry| entry["path"].as_str().unwrap())
		.collect();
	assert_eq!(paths, ["topics/open.md", "topics/other.md"]);
	f.recheck().await.unwrap();

	let (revision, _) = policy().await;
	f.replace_policy(revision, allowed.clone()).await;
	assert_eq!(
		f.lookup("memory_read", read.clone()).await.unwrap()["text"],
		"text"
	);
	f.recheck().await.unwrap();

	let (revision, _) = policy().await;
	f.replace_policy(revision, denied).await;
	assert!(matches!(
		f.lookup("memory_read", read.clone()).await,
		Err(Error::ForbiddenBecause(_))
	));
	// The Run already holds the text, so its Read Recheck stops it, and it may
	// look up nothing else.
	assert!(f.recheck().await.is_err());
	assert!(matches!(
		f.lookup("memory_read", other).await,
		Err(Error::ForbiddenBecause(_))
	));

	let (revision, _) = policy().await;
	f.replace_policy(revision, allowed).await;
	f.lookup("memory_read", read).await.unwrap();
	f.recheck().await.unwrap();
}

/// Pre-retirement document-engine Personal sources had no `restricted_threads`
/// field (only `origin.third_party_restricted` / `thread_id`, or `memory_edit`
/// `publishable: false` + `read_threads`). Reading must derive those Threads
/// live, fail closed when provenance cannot be recovered, and honor revocation
/// and restoration of `thread.read` without any recorded withdrawal (#1981).
#[rstest]
#[tokio::test]
async fn legacy_personal_sources_without_restricted_threads_follow_thread_read_and_fail_closed(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	let restricted = private_fixture_thread(&f).await;
	let missing_run = Uuid::new_v4();
	for (n, path, kind, metadata) in [
		(
			1,
			"topics/legacy-episode.md",
			"run",
			json!({
				"origin": {
					"origin_case_id": Uuid::new_v4(),
					"origin_run_id": null,
					"third_party_restricted": true,
					"scope": {"personal": {"subject": "reader"}}
				},
				"third_party_restricted": true,
				"thread_id": restricted
			}),
		),
		(
			2,
			"topics/legacy-edit.md",
			"memory_edit",
			json!({
				"run_id": Uuid::new_v4(),
				"thread_id": f.thread,
				"owner_subject": "reader",
				"publishable": false,
				"read_threads": [restricted]
			}),
		),
		(
			3,
			"topics/legacy-unrecoverable.md",
			"run",
			json!({
				"origin": {
					"origin_case_id": Uuid::new_v4(),
					"origin_run_id": missing_run,
					"third_party_restricted": true,
					"scope": {"personal": {"subject": "reader"}}
				},
				"third_party_restricted": true,
				"thread_id": restricted
			}),
		),
		(
			4,
			"topics/legacy-open.md",
			"run",
			json!({
				"origin": {
					"origin_case_id": Uuid::new_v4(),
					"origin_run_id": null,
					"third_party_restricted": false,
					"scope": {"personal": {"subject": "reader"}}
				},
				"third_party_restricted": false,
				"thread_id": restricted
			}),
		),
		(
			5,
			"topics/legacy-partial-edit.md",
			"memory_edit",
			json!({
				"run_id": Uuid::new_v4(),
				"thread_id": f.thread,
				"owner_subject": "reader",
				"publishable": false,
				"read_threads": ["unrecoverable-private-thread"]
			}),
		),
		(
			6,
			"topics/legacy-malformed-scope.md",
			"run",
			json!({
				"origin": {
					"origin_case_id": Uuid::new_v4(),
					"origin_run_id": null,
					"third_party_restricted": true,
					"scope": {"personal": {}}
				},
				"third_party_restricted": true,
				"thread_id": f.thread
			}),
		),
		(
			7,
			"topics/migrated-unrecoverable.md",
			"memory_edit",
			json!({
				"run_id": Uuid::new_v4(),
				"thread_id": f.thread,
				"owner_subject": "reader",
				"publishable": false,
				"restricted_threads": []
			}),
		),
	] {
		let document = f.document(n, path, "text").await;
		sqlx::query("UPDATE memory_documents SET scope_kind='personal', owner_kind='subject', owner_id='reader' WHERE id=$1")
			.bind(document)
			.execute(f.driver())
			.await
			.unwrap();
		let source = Uuid::new_v4();
		sqlx::query("INSERT INTO memory_sources(id,tenant,source_kind,source_key,source_revision,scope_kind,status,do_not_relearn,fence_epoch,metadata) VALUES ($1,'acme',$2,$3,1,'personal','complete',false,0,$4)")
			.bind(source)
			.bind(kind)
			.bind(source.to_string())
			.bind(metadata)
			.execute(f.driver())
			.await
			.unwrap();
		sqlx::query("INSERT INTO memory_document_sources(id,tenant,document_id,document_revision,source_id,source_revision) VALUES ($1,'acme',$2,1,$3,1)")
			.bind(Uuid::new_v4())
			.bind(document)
			.bind(source)
			.execute(f.driver())
			.await
			.unwrap();
	}

	// Unrecoverable, partially malformed, and migrated-empty provenance fail
	// closed even while the home Thread is readable.
	let always_closed = [
		"topics/legacy-unrecoverable.md",
		"topics/legacy-partial-edit.md",
		"topics/legacy-malformed-scope.md",
		"topics/migrated-unrecoverable.md",
	];
	for path in always_closed {
		assert!(
			matches!(
				f.lookup("memory_read", json!({"scope":"personal","path":path}))
					.await,
				Err(Error::ForbiddenBecause(_))
			),
			"{path} must fail closed"
		);
	}
	// Revoke thread.read without recording any withdrawal fence. The Run holds
	// nothing from that Thread yet, so only what came from it is hidden.
	let policy = async || -> (i64, Value) {
		sqlx::query_as("SELECT revision, document FROM authorization_bundles WHERE tenant = 'acme'")
			.fetch_one(f.driver())
			.await
			.unwrap()
	};
	let (revision, allowed) = policy().await;
	let mut denied = allowed.clone();
	denied["policies"].as_array_mut().unwrap().push(json!({
		"id": "left-legacy-thread",
		"effect": "deny",
		"subjects": {"ids": ["reader"]},
		"actions": ["thread.read"],
		"resources": {"kinds": ["thread"], "ids": [restricted]},
	}));
	f.replace_policy(revision, denied.clone()).await;
	for path in ["topics/legacy-episode.md", "topics/legacy-edit.md"] {
		assert!(
			matches!(
				f.lookup("memory_read", json!({"scope":"personal","path":path}))
					.await,
				Err(Error::ForbiddenBecause(_))
			),
			"{path} must fail closed after thread.read revocation"
		);
	}
	let list = f
		.lookup("memory_list", json!({"scope":"personal"}))
		.await
		.unwrap();
	let paths: Vec<_> = list["entries"]
		.as_array()
		.unwrap()
		.iter()
		.map(|entry| entry["path"].as_str().unwrap())
		.collect();
	assert_eq!(paths, ["topics/legacy-open.md"]);
	f.recheck().await.unwrap();
	let (revision, _) = policy().await;
	f.replace_policy(revision, allowed.clone()).await;

	let initial_list = f
		.lookup("memory_list", json!({"scope":"personal"}))
		.await
		.unwrap();
	let initial_paths: Vec<_> = initial_list["entries"]
		.as_array()
		.unwrap()
		.iter()
		.map(|entry| entry["path"].as_str().unwrap())
		.collect();
	for path in always_closed {
		assert!(
			!initial_paths.contains(&path),
			"{path} must not appear in memory_list: {initial_paths:?}"
		);
	}
	// Recoverable legacy episode and edit are readable while thread.read holds.
	for path in [
		"topics/legacy-episode.md",
		"topics/legacy-edit.md",
		"topics/legacy-open.md",
	] {
		assert_eq!(
			f.lookup("memory_read", json!({"scope":"personal","path":path}))
				.await
				.unwrap()["text"],
			"text",
			"{path}"
		);
	}
	f.recheck().await.unwrap();

	// The Run holds what it read, so losing the Thread now stops the Run too.
	let (revision, _) = policy().await;
	f.replace_policy(revision, denied).await;
	for path in ["topics/legacy-episode.md", "topics/legacy-edit.md"] {
		assert!(
			matches!(
				f.lookup("memory_read", json!({"scope":"personal","path":path}))
					.await,
				Err(Error::ForbiddenBecause(_))
			),
			"{path} must fail closed after thread.read revocation"
		);
	}
	assert!(f.recheck().await.is_err());

	// Restoring thread.read restores recoverable sources while keeping unrecoverable closed.
	let (revision, _) = policy().await;
	f.replace_policy(revision, allowed).await;
	for path in ["topics/legacy-episode.md", "topics/legacy-edit.md"] {
		f.lookup("memory_read", json!({"scope":"personal","path":path}))
			.await
			.unwrap();
	}
	for path in always_closed {
		assert!(
			matches!(
				f.lookup("memory_read", json!({"scope":"personal","path":path}))
					.await,
				Err(Error::ForbiddenBecause(_))
			),
			"{path} must stay closed after restoration"
		);
	}
	f.recheck().await.unwrap();

	// Deleting the migrated read Thread withdraws the derived document and
	// marks it for rebuild via stored `restricted_threads`.
	let migrated_doc = f
		.document(8, "topics/migrated-read-thread.md", "derived")
		.await;
	sqlx::query("UPDATE memory_documents SET scope_kind='personal', owner_kind='subject', owner_id='reader' WHERE id=$1")
		.bind(migrated_doc)
		.execute(f.driver())
		.await
		.unwrap();
	let migrated_source = Uuid::new_v4();
	sqlx::query("INSERT INTO memory_sources(id,tenant,source_kind,source_key,source_revision,scope_kind,status,do_not_relearn,fence_epoch,metadata) VALUES ($1,'acme','run',$2,1,'personal','complete',false,0,$3)")
		.bind(migrated_source)
		.bind(migrated_source.to_string())
		.bind(json!({"thread_id": f.thread, "restricted_threads": [f.thread, restricted]}))
		.execute(f.driver())
		.await
		.unwrap();
	sqlx::query("INSERT INTO memory_document_sources(id,tenant,document_id,document_revision,source_id,source_revision) VALUES ($1,'acme',$2,1,$3,1)")
		.bind(Uuid::new_v4())
		.bind(migrated_doc)
		.bind(migrated_source)
		.execute(f.driver())
		.await
		.unwrap();
	let mut tx = f
		.store
		.pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	crate::apps::knowledge::repositories::memory_documents::phase2::fences::delete_inputs(
		&mut tx,
		"acme",
		&[restricted],
		false,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let (revoked, rebuild): (bool, Option<bool>) = sqlx::query_as(
		"SELECT revoked, (metadata->>'rebuild')::boolean FROM memory_documents WHERE id = $1",
	)
	.bind(migrated_doc)
	.fetch_one(f.driver())
	.await
	.unwrap();
	assert_eq!((revoked, rebuild), (true, Some(true)));
}

/// Remote-participant `memory_edit` rows store the remote admission ID in
/// `run_id` with `restricted_threads: null` because the document owner is not a
/// local subject. `LiveSources` must keep those remote-participant edits
/// readable while still failing closed on subject-owned edits whose local Run
/// record is missing.
#[rstest]
#[tokio::test]
async fn remote_participant_memory_edit_with_admission_run_stays_readable(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	let remote_admission = Uuid::new_v4();
	let missing_local_run = Uuid::new_v4();

	// Remote-participant Personal document edited under a remote admission ID
	// (no local `task_executions` row) with `restricted_threads: null`.
	let remote_doc = f
		.document(9, "topics/remote-participant-edit.md", "remote text")
		.await;
	sqlx::query(
		"UPDATE memory_documents
		 SET scope_kind='personal', owner_kind='remote_participant', owner_id='participant-1', home_node='aidash://home/node-a'
		 WHERE id=$1",
	)
	.bind(remote_doc)
	.execute(f.driver())
	.await
	.unwrap();
	let remote_source = Uuid::new_v4();
	sqlx::query(
		"INSERT INTO memory_sources(id,tenant,source_kind,source_key,source_revision,scope_kind,status,do_not_relearn,fence_epoch,metadata)
		 VALUES ($1,'acme','memory_edit',$2,1,'personal','complete',false,0,$3)",
	)
	.bind(remote_source)
	.bind(format!("{remote_admission}:{remote_doc}:1"))
	.bind(json!({
		"run_id": remote_admission,
		"thread_id": f.thread,
		"owner_subject": "reader",
		"node": null,
		"publishable": false,
		"drive_entries": [],
		"read_threads": [],
		"restricted_threads": null
	}))
	.execute(f.driver())
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO memory_document_sources(id,tenant,document_id,document_revision,source_id,source_revision)
		 VALUES ($1,'acme',$2,1,$3,1)",
	)
	.bind(Uuid::new_v4())
	.bind(remote_doc)
	.bind(remote_source)
	.execute(f.driver())
	.await
	.unwrap();

	// Subject-owned Personal document with `restricted_threads: null` and a
	// missing local Run must still fail closed as `Unrecoverable`.
	let subject_doc = f
		.document(10, "topics/subject-missing-run-edit.md", "subject text")
		.await;
	sqlx::query(
		"UPDATE memory_documents
		 SET scope_kind='personal', owner_kind='subject', owner_id='reader'
		 WHERE id=$1",
	)
	.bind(subject_doc)
	.execute(f.driver())
	.await
	.unwrap();
	let subject_source = Uuid::new_v4();
	sqlx::query(
		"INSERT INTO memory_sources(id,tenant,source_kind,source_key,source_revision,scope_kind,status,do_not_relearn,fence_epoch,metadata)
		 VALUES ($1,'acme','memory_edit',$2,1,'personal','complete',false,0,$3)",
	)
	.bind(subject_source)
	.bind(format!("{missing_local_run}:{subject_doc}:1"))
	.bind(json!({
		"run_id": missing_local_run,
		"thread_id": f.thread,
		"owner_subject": "reader",
		"node": null,
		"publishable": false,
		"drive_entries": [],
		"read_threads": [],
		"restricted_threads": null
	}))
	.execute(f.driver())
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO memory_document_sources(id,tenant,document_id,document_revision,source_id,source_revision)
		 VALUES ($1,'acme',$2,1,$3,1)",
	)
	.bind(Uuid::new_v4())
	.bind(subject_doc)
	.bind(subject_source)
	.execute(f.driver())
	.await
	.unwrap();

	let mut tx = f
		.store
		.pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	let restrictions = crate::apps::knowledge::repositories::memory_lookup::restricted_threads(
		&mut tx,
		"acme",
		std::collections::BTreeSet::from([remote_source, subject_source]),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(
		restrictions,
		vec![(
			subject_source,
			crate::apps::knowledge::repositories::memory_lookup::Restriction::Unrecoverable
		)]
	);
	assert!(matches!(
		f.lookup(
			"memory_read",
			json!({"scope":"personal","path":"topics/subject-missing-run-edit.md"})
		)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
}
