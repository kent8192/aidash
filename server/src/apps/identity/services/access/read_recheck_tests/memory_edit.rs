//! What the Run behind an input had read limits where a Memory Edit may go.
use super::*;
use crate::apps::drives::repository as drives;
use crate::apps::knowledge::repositories::{
	memory_documents::phase2::fences::{hold_exclusively, withdraw},
	memory_edit::{Reader, inputs},
	memory_lookup as journal,
};
use aidash_domain::{
	memory::documents::{MemoryScope, PersonalOwner, ProvenanceRef, SourceRevocationKind},
	nodes::NodeName,
};
use serde_json::json;

fn own() -> MemoryScope {
	MemoryScope::Personal(PersonalOwner::Subject("reader".into()))
}

fn node() -> MemoryScope {
	MemoryScope::Node(NodeName::derived("acme"))
}

impl Fixture {
	async fn begin(&self) -> crate::database::native::Transaction {
		self.store
			.pool
			.begin(&TenancyScope::tenant("acme").unwrap())
			.await
			.unwrap()
	}

	/// Collect the inputs of an edit that the Run of this fixture makes.
	async fn edit(&self, target: &MemoryScope) -> Result<()> {
		let mut tx = self.begin().await;
		let reader = Reader {
			tenant: "acme",
			subject: "reader",
			thread: self.thread,
			run: self.run,
			grant: None,
		};
		let outcome = inputs(&mut tx, &reader, target, None).await.map(drop);
		tx.rollback().await.unwrap();
		outcome
	}

	async fn source(&self, kind: &str, scope: &str, metadata: Value) -> ProvenanceRef {
		let source_id = Uuid::new_v4();
		sqlx::query("INSERT INTO memory_sources(id,tenant,source_kind,source_key,source_revision,scope_kind,status,do_not_relearn,fence_epoch,metadata) VALUES ($1,'acme',$2,$3,1,$4,'complete',false,0,$5)")
			.bind(source_id)
			.bind(kind)
			.bind(source_id.to_string())
			.bind(scope)
			.bind(metadata)
			.execute(self.driver())
			.await
			.unwrap();
		ProvenanceRef {
			source_id,
			source_revision: 1,
			grant_id: None,
		}
	}

	/// Record that a Run got a document that rests on this source.
	async fn delivered(&self, n: u128, run: Uuid, scope: &MemoryScope, source: ProvenanceRef) {
		let document = self.document(n, &format!("topics/{n}.md"), "text").await;
		let mut tx = self.begin().await;
		journal::record(
			&mut *tx,
			"acme",
			journal::Reader::Run(run),
			document,
			1,
			scope,
			&[source],
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	async fn read_app_data(&self, run: Uuid) {
		sqlx::query("INSERT INTO app_run_reads(id,tenant,run_id,node,kind,source,created_at) VALUES ($1,'acme',$2,$3,'tasks','\"node\"',now())")
			.bind(Uuid::new_v4())
			.bind(run)
			.bind(NodeName::derived("acme").as_str())
			.execute(self.driver())
			.await
			.unwrap();
	}
}

#[rstest]
#[tokio::test]
async fn a_file_carries_what_the_run_that_wrote_it_had_read(#[future] database: DatabaseFixture) {
	let f = fixture(database.await, 0).await;
	let file = drive_history(&f, 1).await[0];
	// The file itself may be published on the Node.
	f.source(
		"drive",
		"node",
		json!({"origin":{"scope":node()},"source":{"file":{"entry_id":file}}}),
	)
	.await;
	f.edit(&node()).await.unwrap();

	let producer = finished_run(&f).await;
	sqlx::query("UPDATE drive_versions SET run_id=$1 WHERE tenant='acme'")
		.bind(producer)
		.execute(f.driver())
		.await
		.unwrap();
	f.edit(&node()).await.unwrap();

	// The producer had read a document whose source is withdrawn afterwards.
	let inherited = f
		.source(
			"run",
			"tenant",
			json!({"origin":{"scope":MemoryScope::Tenant}}),
		)
		.await;
	f.delivered(1, producer, &MemoryScope::Tenant, inherited)
		.await;
	f.edit(&node()).await.unwrap();
	let mut tx = f.begin().await;
	withdraw(
		&mut tx,
		"acme",
		inherited.source_id,
		SourceRevocationKind::AccessLoss {
			subject: "reader".into(),
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert!(
		f.edit(&own())
			.await
			.is_err_and(|error| error.is_forbidden())
	);
	sqlx::query("DELETE FROM memory_document_reads WHERE run_id=$1")
		.bind(producer)
		.execute(f.driver())
		.await
		.unwrap();
	f.edit(&own()).await.unwrap();

	// What the producer got from outside never leaves the reader's own memory.
	f.read_app_data(producer).await;
	assert!(f.edit(&node()).await.is_err());
	f.edit(&own()).await.unwrap();
}

/// The Read Recheck before an edit already holds sources. So the edit gives up
/// instead of waiting while a deletion or withdrawal is under way.
#[rstest]
#[tokio::test]
async fn an_edit_never_waits_for_a_deletion_that_is_under_way(#[future] database: DatabaseFixture) {
	let f = fixture(database.await, 0).await;
	let file = drive_history(&f, 1).await[0];
	let source = f
		.source(
			"run",
			"tenant",
			json!({"origin":{"scope":MemoryScope::Tenant}}),
		)
		.await;
	f.delivered(1, f.run, &MemoryScope::Tenant, source).await;
	f.edit(&own()).await.unwrap();
	let drive: Uuid = sqlx::query_scalar("SELECT drive_id FROM drive_entries WHERE id=$1")
		.bind(file)
		.fetch_one(f.driver())
		.await
		.unwrap();
	for of_the_file in [true, false] {
		let mut other = f.begin().await;
		if of_the_file {
			drives::close_to_edits(&mut *other, drive).await.unwrap();
		} else {
			hold_exclusively(&mut other, "acme", "memory_sources", source.source_id)
				.await
				.unwrap();
		}
		let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), f.edit(&own()))
			.await
			.expect("the edit must not wait");
		assert!(matches!(outcome, Err(Error::Conflict(_))), "{outcome:?}");
		other.rollback().await.unwrap();
		f.edit(&own()).await.unwrap();
	}
}

#[rstest]
#[tokio::test]
async fn an_edit_stops_once_a_file_it_read_is_deleted(#[future] database: DatabaseFixture) {
	let f = fixture(database.await, 0).await;
	// No source was ever learned from this file, so only the entry can tell.
	let file = drive_history(&f, 1).await[0];
	f.edit(&own()).await.unwrap();
	sqlx::query("UPDATE drive_entries SET removed_in_version=2 WHERE id=$1")
		.bind(file)
		.execute(f.driver())
		.await
		.unwrap();
	assert!(
		f.edit(&own())
			.await
			.is_err_and(|error| error.is_forbidden())
	);

	// A new version of the same file is not a deletion.
	sqlx::query("INSERT INTO drive_entries (id,tenant,drive_id,path,digest,size,media_type,added_in_version,indexed) SELECT $2,tenant,drive_id,path,digest,size,media_type,2,false FROM drive_entries WHERE id=$1")
		.bind(file)
		.bind(Uuid::new_v4())
		.execute(f.driver())
		.await
		.unwrap();
	f.edit(&own()).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn personal_memory_leaves_only_when_its_origin_run_allows_it(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	let learned = |run: Option<Uuid>| {
		json!({
			"origin":{"scope":own(),"origin_run_id":run},
			"thread_id":f.thread
		})
	};
	let origin = finished_run(&f).await;
	let source = f.source("run", "personal", learned(Some(origin))).await;
	f.delivered(1, f.run, &own(), source).await;
	f.edit(&node()).await.unwrap();

	// Nobody can tell what a Run had read if it is not named or is gone.
	for run in [None, Some(Uuid::new_v4())] {
		sqlx::query("UPDATE memory_sources SET metadata=$2 WHERE id=$1")
			.bind(source.source_id)
			.bind(learned(run))
			.execute(f.driver())
			.await
			.unwrap();
		assert!(f.edit(&node()).await.is_err(), "{run:?}");
		f.edit(&own()).await.unwrap();
	}
	sqlx::query("UPDATE memory_sources SET metadata=$2 WHERE id=$1")
		.bind(source.source_id)
		.bind(learned(Some(origin)))
		.execute(f.driver())
		.await
		.unwrap();
	f.edit(&node()).await.unwrap();

	// The origin read the result of a Run that had read app data.
	let behind = finished_run(&f).await;
	let mut tx = f.begin().await;
	crate::apps::identity::models::AuthorizationRunRead::record_sources(
		&mut *tx,
		origin,
		f.thread,
		&[("run".into(), behind)],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	f.edit(&node()).await.unwrap();
	f.read_app_data(behind).await;
	assert!(f.edit(&node()).await.is_err());
	f.edit(&own()).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn drive_read_dependencies_keep_an_edit_in_personal_memory(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	let file = drive_history(&f, 1).await[0];
	f.source(
		"drive",
		"node",
		json!({"origin":{"scope":node()},"source":{"file":{"entry_id":file}}}),
	)
	.await;
	f.edit(&node()).await.unwrap();
	let drive: Uuid = sqlx::query_scalar("SELECT drive_id FROM drive_entries WHERE id=$1")
		.bind(file)
		.fetch_one(f.driver())
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO drive_read_dependencies(id,tenant,run_id,drive_id,version,path,prefix,observation_hash,members) VALUES ($1,'acme',$2,$3,1,'docs/',true,'hash','[]'::jsonb)",
	)
	.bind(Uuid::new_v4())
	.bind(f.run)
	.bind(drive)
	.execute(f.driver())
	.await
	.unwrap();
	assert!(f.edit(&node()).await.is_err());
	f.edit(&own()).await.unwrap();
}

/// Pre-cutover `memory_edit` rows persisted `publishable: true` and
/// `restricted_threads: null` before `drive_read_dependencies` were enforced.
/// Inheriting such a source in a later Run must still refuse Node/Tenant
/// publication and honor live `thread.read` restriction on lookup (ADR 0242).
#[rstest]
#[tokio::test]
async fn pre_cutover_publishable_edit_with_drive_prefix_dependency_stays_restricted(
	#[future] database: DatabaseFixture,
) {
	let f = fixture(database.await, 0).await;
	let file = drive_history(&f, 1).await[0];
	let drive: Uuid = sqlx::query_scalar("SELECT drive_id FROM drive_entries WHERE id=$1")
		.bind(file)
		.fetch_one(f.driver())
		.await
		.unwrap();
	let prior_run = finished_run(&f).await;
	let restricted = private_fixture_thread(&f).await;
	sqlx::query(
		"INSERT INTO drive_read_dependencies(id,tenant,run_id,drive_id,version,path,prefix,observation_hash,members) VALUES ($1,'acme',$2,$3,1,'docs/',true,'hash','[]'::jsonb)",
	)
	.bind(Uuid::new_v4())
	.bind(prior_run)
	.bind(drive)
	.execute(f.driver())
	.await
	.unwrap();
	let legacy_edit = f
		.source(
			"memory_edit",
			"personal",
			json!({
				"run_id": prior_run,
				"thread_id": restricted,
				"owner_subject": "reader",
				"publishable": true,
				"read_threads": [],
				"restricted_threads": null
			}),
		)
		.await;
	let doc = f
		.document(99, "topics/legacy-prefix-edit.md", "secret")
		.await;
	sqlx::query("UPDATE memory_documents SET scope_kind='personal', owner_kind='subject', owner_id='reader' WHERE id=$1")
		.bind(doc)
		.execute(f.driver())
		.await
		.unwrap();
	sqlx::query("INSERT INTO memory_document_sources(id,tenant,document_id,document_revision,source_id,source_revision) VALUES ($1,'acme',$2,1,$3,1)")
		.bind(Uuid::new_v4())
		.bind(doc)
		.bind(legacy_edit.source_id)
		.execute(f.driver())
		.await
		.unwrap();

	// Delivering the legacy `publishable: true` edit into a new Run must not
	// allow republishing to Node or Tenant scopes.
	f.delivered(98, f.run, &own(), legacy_edit).await;
	assert!(f.edit(&node()).await.is_err());
	assert!(f.edit(&MemoryScope::Tenant).await.is_err());
	f.edit(&own()).await.unwrap();

	// Fresh lookup must also enforce `thread.read` on the tainted edit even
	// though it carried `restricted_threads: null`.
	let (revision, allowed): (i64, Value) = sqlx::query_as(
		"SELECT revision, document FROM authorization_bundles WHERE tenant = 'acme'",
	)
	.fetch_one(f.driver())
	.await
	.unwrap();
	let mut denied = allowed.clone();
	denied["policies"].as_array_mut().unwrap().push(json!({
		"id": "deny-legacy-prefix-thread",
		"effect": "deny",
		"subjects": {"ids": ["reader"]},
		"actions": ["thread.read"],
		"resources": {"kinds": ["thread"], "ids": [restricted]},
	}));
	f.replace_policy(revision, denied).await;
	assert!(matches!(
		f.lookup(
			"memory_read",
			json!({"scope":"personal","path":"topics/legacy-prefix-edit.md"})
		)
		.await,
		Err(Error::ForbiddenBecause(_))
	));
}
