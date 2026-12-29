use super::*;
use crate::database::fixture::PoolFixture as _;
use crate::{
	apps::{
		execution::test_database::{DatabaseFixture, database},
		knowledge::{
			models::memory_documents::MemorySharingGrant as Grant,
			repositories::recovery::FileRecovery,
		},
	},
	database::native::Pool,
};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::memory::{
	documents::{DocumentKind, DocumentPath},
	edit::block,
};
use rstest::rstest;
use serde_json::Value;
use std::sync::Arc;

/// Provenance is readable only on a server that holds the withdrawal ledger.
async fn setup(db: &DatabaseFixture) -> (Pool, TenancyScope) {
	let tenant = db.tenant("acme").await;
	let directory = db.recovery_directory.path().join("memory-edit");
	let external = FileRecovery::new(directory, "aidash://home".into()).unwrap();
	external.initialize().await.unwrap();
	let pool = db.pool().await;
	(pool.with_memory_recovery(Some(Arc::new(external))), tenant)
}

async fn source(
	tx: &mut native::Transaction,
	kind: &str,
	scope_kind: &str,
	metadata: Value,
) -> ProvenanceRef {
	let id = Uuid::new_v4();
	Source::objects()
		.insert_with_executor(
			&mut **tx,
			&Source {
				id,
				tenant: "acme".into(),
				source_kind: kind.into(),
				source_key: Uuid::new_v4().to_string(),
				source_revision: 7,
				scope_kind: scope_kind.into(),
				status: "complete".into(),
				revocation_kind: None,
				grant_id: None,
				do_not_relearn: false,
				fence_epoch: 0,
				canonical_source_key: None,
				effective_at: None,
				metadata: metadata.into(),
			},
		)
		.await
		.unwrap();
	ProvenanceRef {
		source_id: id,
		source_revision: 7,
		grant_id: None,
	}
}

fn own() -> MemoryScope {
	MemoryScope::Personal(PersonalOwner::Subject("alice".into()))
}

fn node() -> MemoryScope {
	MemoryScope::Node(NodeName::derived("acme"))
}

#[rstest]
#[tokio::test]
async fn memory_amend_inherits_restricted_l0_provenance_even_in_own_personal_index(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let mut tx = pool.begin(&tenant).await.unwrap();
	let reference = source(
		&mut tx,
		"run",
		"personal",
		json!({"owner_subject":"bob","publishable":true}),
	)
	.await;
	let mut inputs = Inputs::default();
	inputs.record_delivery("alice", own(), vec![reference]);
	assert!(inputs.refs.contains(&reference));
	inputs.sources(&mut tx, "acme", "alice").await.unwrap();
	inputs.admit(&own()).unwrap();
	assert!(inputs.admit(&node()).is_err());
	assert!(inputs.admit(&MemoryScope::Tenant).is_err());

	let grant_id = Uuid::new_v4();
	Grant::objects()
		.insert_with_executor(
			&mut *tx,
			&Grant {
				id: grant_id,
				tenant: "acme".into(),
				source: ForeignKeyField::new(),
				source_id: reference.source_id,
				source_revision: 7,
				scope_kind: "node".into(),
				node: Some(NodeName::derived("acme").as_str().into()),
				granted_by: "bob".into(),
				granted_at: Utc::now(),
				revoked_at: None,
			},
		)
		.await
		.unwrap();
	let shared = ProvenanceRef {
		grant_id: Some(grant_id),
		..reference
	};
	let mut published = Inputs::default();
	published.record_delivery("alice", node(), vec![shared]);
	published.sources(&mut tx, "acme", "alice").await.unwrap();
	published.admit(&node()).unwrap();
	assert!(published.admit(&MemoryScope::Tenant).is_err());
	let mut outdated = Inputs::default();
	outdated.refs.insert(ProvenanceRef {
		source_revision: 6,
		..shared
	});
	assert!(outdated.sources(&mut tx, "acme", "alice").await.is_err());
}

#[rstest]
// Dreaming records where it learned a fact in `origin`, without a top-level Node.
#[case::learned_on_the_node(json!({"origin":{"scope":node()}}), true, false)]
#[case::learned_for_the_tenant(json!({"origin":{"scope":MemoryScope::Tenant}}), true, true)]
#[case::third_party(
	json!({"origin":{"scope":MemoryScope::Tenant}, "third_party_restricted":true}),
	false,
	false
)]
#[tokio::test]
async fn a_learned_source_can_be_published_where_it_was_learned(
	#[future] database: DatabaseFixture,
	#[case] metadata: Value,
	#[case] on_node: bool,
	#[case] on_tenant: bool,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let mut tx = pool.begin(&tenant).await.unwrap();
	let mut inputs = Inputs::default();
	let reference = source(&mut tx, "run", "node", metadata).await;
	inputs.refs.insert(reference);
	inputs.sources(&mut tx, "acme", "alice").await.unwrap();
	assert_eq!(inputs.admit(&node()).is_ok(), on_node);
	assert_eq!(inputs.admit(&MemoryScope::Tenant).is_ok(), on_tenant);
	inputs.admit(&own()).unwrap();
}

#[rstest]
#[tokio::test]
async fn a_drive_read_uses_the_source_that_was_learned_from_the_file(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let mut tx = pool.begin(&tenant).await.unwrap();
	let (entry, unknown) = (Uuid::new_v4(), Uuid::new_v4());
	let learned = source(
		&mut tx,
		"drive",
		"node",
		json!({
			"origin":{"scope":node()},
			"source":{"file":{"entry_id":entry}}
		}),
	)
	.await;

	let mut inputs = Inputs::default();
	inputs
		.direct(&mut *tx, "acme", "alice", "drive_file", entry)
		.await
		.unwrap();
	assert_eq!(inputs.refs, HashSet::from([learned]));
	assert_eq!(inputs.drive_entries, BTreeSet::from([entry]));
	inputs.sources(&mut tx, "acme", "alice").await.unwrap();
	inputs.admit(&node()).unwrap();
	assert!(inputs.admit(&MemoryScope::Tenant).is_err());

	// Nobody recorded that this file may be published.
	inputs
		.direct(&mut *tx, "acme", "alice", "drive_file", unknown)
		.await
		.unwrap();
	assert_eq!(inputs.refs, HashSet::from([learned]));
	assert_eq!(inputs.drive_entries, BTreeSet::from([entry, unknown]));
	assert!(inputs.admit(&node()).is_err());
	inputs.admit(&own()).unwrap();
}

#[rstest]
#[tokio::test]
async fn a_confirmed_section_stays_protected_in_another_part_of_its_topic(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (pool, tenant) = setup(&db).await;
	let mut tx = pool.begin(&tenant).await.unwrap();
	let scope = own();
	let amendment = Uuid::new_v4();
	let mut parts = vec![];
	for (path, body, confirmed) in [
		(
			"topics/release.md",
			block("tags", "Tag the build"),
			json!({}),
		),
		(
			"topics/release-part2.md",
			format!(
				"{}\n{}",
				block("twin", "Run checks"),
				block("checks-moved", "Run checks")
			),
			json!({amendment.to_string():"checks-moved"}),
		),
	] {
		let mut doc = Address {
			tenant: "acme",
			scope: &scope,
			path: &DocumentPath::parse(path).unwrap(),
		}
		.row(DocumentKind::Topic, "Release", &body);
		doc.metadata = json!({"topic":"topics/release.md", "confirmed":confirmed}).into();
		// The first part shows what is confirmed on any part.
		doc.verification = "verified".into();
		Document::objects()
			.insert_with_executor(&mut *tx, &doc)
			.await
			.unwrap();
		parts.push(doc);
	}
	let other = Uuid::new_v4();
	for (id, section, wording) in [
		(amendment, "checks", "Run checks"),
		(other, "tags", "Tag the build"),
	] {
		Amendment::objects()
			.insert_with_executor(
				&mut *tx,
				&Amendment {
					id,
					tenant: "acme".into(),
					document: ForeignKeyField::new(),
					document_id: parts[0].id,
					stable_section_id: section.into(),
					exact_wording: wording.into(),
					applicability: "production".into(),
					author_subject: "alice".into(),
					confirmed_by: "alice".into(),
					confirmed_at: Utc::now(),
					superseded_by: None,
					cleared_at: None,
					cleared_by: None,
					inherited_provenance: Vec::new().into(),
					erased_at: None,
				},
			)
			.await
			.unwrap();
	}
	tx.commit().await.unwrap();

	// An erasure holds a direction of another part. The edit does not wait for it.
	let mut erasure = pool.begin(&tenant).await.unwrap();
	let erased: Vec<Uuid> = crate::database::lock_order::locked_ids(
		erasure.as_mut(),
		crate::database::lock_order::LockResource::MemoryAmendments,
		vec![crate::database::lock_order::LockKey::Uuid(other)],
		crate::database::lock_order::LockMode::Update,
		None,
		reinhardt::query::Query::select()
			.column(reinhardt::query::Alias::new("id"))
			.from(reinhardt::query::Alias::new("memory_amendments"))
			.and_where(
				reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
					.eq(reinhardt::query::Expr::value(other)),
			)
			.to_owned(),
		"id",
	)
	.await
	.unwrap();
	assert_eq!(erased, vec![other]);
	let mut tx = pool.begin(&tenant).await.unwrap();
	// Only the mapped section is protected, not the other one with its wording.
	let moved = tokio::time::timeout(
		std::time::Duration::from_secs(10),
		active(&mut tx, &parts[1], true),
	)
	.await
	.expect("no lock on a direction of another part")
	.unwrap();
	erasure.rollback().await.unwrap();
	assert_eq!(moved.len(), 1);
	assert_eq!(moved[0].section, "checks-moved");
	assert_eq!(moved[0].row.document_id, parts[0].id);
	assert!(active(&mut tx, &parts[0], true).await.unwrap().is_empty());

	// A mapping to a direction that no longer holds stops the edit.
	let mut cleared = moved.into_iter().next().unwrap().row;
	cleared.cleared_at = Some(Utc::now());
	Amendment::objects()
		.save_with_executor(&mut *tx, &cleared)
		.await
		.unwrap();
	assert!(matches!(
		active(&mut tx, &parts[1], false).await,
		Err(Error::Conflict(_))
	));
}
