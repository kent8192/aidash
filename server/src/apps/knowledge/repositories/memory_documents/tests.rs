use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::database::fixture::PoolFixture as _;
use aidash_domain::nodes::NodeName;
use rstest::rstest;

const AUDIT: Audit<'static> = Audit {
	editor_kind: "host",
	reason: "Initial episode",
	idempotency_key: "initial",
};

#[rstest]
#[tokio::test]
async fn scoped_paths_revision_retention_and_revocation(#[future] database: DatabaseFixture) {
	let db = database.await;
	let pool = db.pool().await;
	let tenant = db.tenant("acme").await;
	let other = db.tenant("other").await;
	let duty_id = Uuid::new_v4();
	let path = DocumentPath::parse("知識/手順.md").unwrap();
	let address = Address {
		tenant: "acme",
		scope: &MemoryScope::Tenant,
		path: &path,
	};
	let scopes = [
		MemoryScope::Tenant,
		MemoryScope::Node(NodeName::derived("acme")),
		MemoryScope::Personal(PersonalOwner::Subject("alice".into())),
		MemoryScope::Personal(PersonalOwner::Subject("bob".into())),
		MemoryScope::Personal(PersonalOwner::Duty {
			duty_id,
			thread_generation: 1,
		}),
		MemoryScope::Personal(PersonalOwner::Duty {
			duty_id,
			thread_generation: 2,
		}),
		MemoryScope::Personal(PersonalOwner::RemoteParticipant {
			home_node: "east".into(),
			participant: "alice".into(),
		}),
		MemoryScope::Personal(PersonalOwner::RemoteParticipant {
			home_node: "west".into(),
			participant: "alice".into(),
		}),
	];
	pool.atomic(&tenant, async |tx| {
		for (i, scope) in scopes.iter().enumerate() {
			Address { scope, ..address }
				.create(
					tx,
					DocumentKind::Episode,
					"手順",
					&format!("手順{i}"),
					AUDIT,
				)
				.await?;
		}
		Ok(())
	})
	.await
	.unwrap();

	pool.atomic(&other, async |tx| {
		// Ask for the actual Tenant key. Only RLS can hide the row.
		assert!(address.load(tx).await?.is_none());
		assert_eq!(Version::objects().all().count_with_db(tx).await?, 0);
		Ok(())
	})
	.await
	.unwrap();
	let duplicate = pool
		.atomic(&tenant, async |tx| {
			address
				.create(tx, DocumentKind::Topic, "duplicate", "duplicate", AUDIT)
				.await?;
			Ok(())
		})
		.await;
	assert!(duplicate.is_err());

	pool.atomic(&tenant, async |tx| {
		for (i, scope) in scopes.iter().enumerate() {
			let stored = Address { scope, ..address }.load(tx).await?.unwrap();
			assert_eq!(stored.body, format!("手順{i}"));
			assert_eq!(stored.verification, "unverified");
		}
		let original = address.load(tx).await?.unwrap();
		let mut row = address.load(tx).await?.unwrap();
		let id = row.id;
		let versions = Version::objects().filter(Version::field_document_id().eq(id));
		assert_eq!(versions.all_with_db(tx).await?[0].body, "手順0");
		for revision in 2..=33 {
			row.revision = revision;
			row.body = format!("revision {revision}");
			Document::objects()
				.filter(Document::field_id().eq(id))
				.update_fields_with_conn::<_, _, FieldAssignment>(
					tx,
					vec![
						(Document::field_body(), row.body.clone()).into(),
						(Document::field_revision(), revision).into(),
					],
				)
				.await?;
			snapshot(
				tx,
				&row,
				Audit {
					idempotency_key: &revision.to_string(),
					..AUDIT
				},
			)
			.await?;
		}
		let history = versions.order_by(&["revision"]).all_with_db(tx).await?;
		assert_eq!(history.len(), 32);
		assert_eq!(history[0].revision, 2);
		assert_eq!(history[31].body, "revision 33");
		assert!(matches!(
			revoke(tx, &original).await,
			Err(Error::Conflict(_))
		));
		let current = address.load(tx).await?.unwrap();
		revoke(tx, &current).await?;
		assert!(address.load(tx).await?.is_none());
		let replacement = address
			.create(tx, DocumentKind::Topic, "new", "new", AUDIT)
			.await?;
		assert_ne!(replacement.id, id);
		assert_eq!(address.load(tx).await?.unwrap().body, "new");
		Ok(())
	})
	.await
	.unwrap();
}

#[rstest]
#[tokio::test]
async fn index_provenance_distinguishes_grants_and_survives_snapshot_purge(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::knowledge::models::memory_documents::{
		MemoryAmendment, MemoryDocumentSource, MemorySharingGrant, MemorySource,
	};
	use aidash_domain::memory::documents::ProvenanceRef;

	let db = database.await;
	let pool = db.pool().await;
	let tenant = db.tenant("acme").await;
	let source_id = Uuid::new_v4();
	let grant_id = Uuid::new_v4();
	let path = DocumentPath::parse("INDEX.md").unwrap();
	let address = Address {
		tenant: "acme",
		scope: &MemoryScope::Tenant,
		path: &path,
	};
	let provenance = ProvenanceRef {
		source_id,
		source_revision: 7,
		grant_id: Some(grant_id),
	};
	pool.atomic(&tenant, async |tx| {
		let document = address
			.create(tx, DocumentKind::Index, "Index", "A\nB", AUDIT)
			.await?;
		MemorySource::objects()
			.create_with_conn(
				tx,
				&MemorySource {
					id: source_id,
					tenant: "acme".into(),
					source_kind: "run".into(),
					source_key: "case".into(),
					source_revision: 7,
					scope_kind: "personal".into(),
					status: "complete".into(),
					revocation_kind: None,
					grant_id: None,
					do_not_relearn: false,
					fence_epoch: 0,
					canonical_source_key: None,
					effective_at: None,
					metadata: serde_json::json!({}).into(),
				},
			)
			.await?;
		for (key, grant) in [("A", grant_id), ("B", Uuid::new_v4())] {
			MemorySharingGrant::objects()
				.create_with_conn(
					tx,
					&MemorySharingGrant {
						id: grant,
						tenant: "acme".into(),
						source: ForeignKeyField::new(),
						source_id,
						source_revision: 7,
						scope_kind: "tenant".into(),
						node: None,
						granted_by: "alice".into(),
						granted_at: Utc::now(),
						revoked_at: None,
					},
				)
				.await?;
			MemoryDocumentSource::objects()
				.create_with_conn(
					tx,
					&MemoryDocumentSource {
						id: Uuid::new_v4(),
						tenant: "acme".into(),
						document: ForeignKeyField::new(),
						document_id: document.id,
						document_revision: 1,
						index_entry_key: Some(key.into()),
						source: ForeignKeyField::new(),
						source_id,
						source_revision: 7,
						grant_id: Some(grant),
					},
				)
				.await?;
		}
		MemoryAmendment::objects()
			.create_with_conn(
				tx,
				&MemoryAmendment {
					id: Uuid::new_v4(),
					tenant: "acme".into(),
					document: ForeignKeyField::new(),
					document_id: document.id,
					stable_section_id: "A".into(),
					exact_wording: "確認を求める".into(),
					applicability: "release".into(),
					author_subject: "alice".into(),
					confirmed_by: "alice".into(),
					confirmed_at: Utc::now(),
					superseded_by: None,
					cleared_at: None,
					cleared_by: None,
					inherited_provenance: vec![provenance].into(),
					erased_at: None,
				},
			)
			.await?;
		Version::objects()
			.filter(Version::field_document_id().eq(document.id))
			.delete_with_conn(tx)
			.await?;
		Ok(())
	})
	.await
	.unwrap();

	pool.atomic(&tenant, async |tx| {
		let id = address.load(tx).await?.unwrap().id;
		let matches = MemoryDocumentSource::objects()
			.filter(MemoryDocumentSource::field_grant_id().eq(Some(grant_id)))
			.all_with_db(tx)
			.await?;
		assert_eq!(matches.len(), 1);
		assert_eq!(matches[0].document_id, id);
		assert_eq!(matches[0].index_entry_key.as_deref(), Some("A"));
		let amendment = MemoryAmendment::objects()
			.filter(MemoryAmendment::field_document_id().eq(id))
			.get_with_db(tx)
			.await?;
		assert_eq!(amendment.exact_wording, "確認を求める");
		assert_eq!(amendment.inherited_provenance.0, [provenance]);
		Ok(())
	})
	.await
	.unwrap();
}
