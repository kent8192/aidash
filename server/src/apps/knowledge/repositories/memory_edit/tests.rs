use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use rstest::rstest;

#[rstest]
#[tokio::test]
async fn memory_amend_inherits_restricted_l0_provenance_even_in_own_personal_index(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let pool = db.pool().await;
	let tenant = db.tenant("acme").await;
	let own = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
	let node = MemoryScope::Node(NodeName::derived("acme"));
	let source = Source {
		id: Uuid::new_v4(),
		tenant: "acme".into(),
		source_kind: "drive_file".into(),
		source_key: Uuid::new_v4().to_string(),
		source_revision: 7,
		scope_kind: "personal".into(),
		status: "complete".into(),
		revocation_kind: None,
		grant_id: None,
		do_not_relearn: false,
		fence_epoch: 0,
		metadata: json!({"owner_subject":"bob","publishable":true}).into(),
	};
	let reference = ProvenanceRef {
		source_id: source.id,
		source_revision: 7,
		grant_id: None,
	};
	pool.atomic(&tenant, async |tx| {
		Source::objects().create_with_conn(tx, &source).await?;
		let mut inputs = Inputs::default();
		inputs.record_delivery("alice", own.clone(), vec![reference]);
		assert!(inputs.refs.contains(&reference));
		inputs.source(tx, "acme", "alice", reference, None).await?;
		inputs.admit(&own)?;
		assert!(inputs.admit(&node).is_err());
		assert!(inputs.admit(&MemoryScope::Tenant).is_err());

		let grant_id = Uuid::new_v4();
		Grant::objects()
			.create_with_conn(
				tx,
				&Grant {
					id: grant_id,
					tenant: "acme".into(),
					source: ForeignKeyField::new(),
					source_id: source.id,
					source_revision: 7,
					scope_kind: "node".into(),
					node: Some(NodeName::derived("acme").as_str().into()),
					granted_by: "bob".into(),
					granted_at: Utc::now(),
					revoked_at: None,
				},
			)
			.await?;
		let shared = ProvenanceRef {
			grant_id: Some(grant_id),
			..reference
		};
		let mut published = Inputs::default();
		published.record_delivery("alice", node.clone(), vec![shared]);
		published.source(tx, "acme", "alice", shared, None).await?;
		published.admit(&node)?;
		assert!(published.admit(&MemoryScope::Tenant).is_err());
		assert!(
			published
				.source(
					tx,
					"acme",
					"alice",
					ProvenanceRef {
						source_revision: 6,
						..shared
					},
					None,
				)
				.await
				.is_err()
		);
		Ok(())
	})
	.await
	.unwrap();
}
