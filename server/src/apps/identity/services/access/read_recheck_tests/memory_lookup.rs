//! Document lookup against the same worker and consumer authorities as Read Recheck.
use super::*;
use crate::apps::knowledge::services::memory_lookup::local;
use aidash_domain::memory::lookup::{Lookup, PAGE_OUTPUT_BYTES, READ_BYTES};
use serde_json::json;

impl Fixture {
	async fn lookup(&self, name: &str, input: Value) -> Result<Value> {
		let mut run = self
			.store
			.run(&TenancyScope::tenant("acme")?, self.run)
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
		Ok(json!(local(&self.store, &run, request, ere).await?))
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
		query,
		ere,
	)
	.await;
	assert!(data.is_err_and(|error| error.is_forbidden()));
}
