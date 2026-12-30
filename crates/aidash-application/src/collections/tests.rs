use super::*;
use crate::test_support::{open_workspace, shared_tenant};
use aidash_domain::{TenantAccess, workspace::Access};

fn setup() -> (WorkspaceCollection, Actor<'static>) {
	let tenant = shared_tenant(Uuid::new_v4().into(), Uuid::new_v4().into());
	let workspace = open_workspace(&tenant, "one", Utc::now());
	let owner = TenantAccess::read(&tenant, Some(&tenant.owner_membership())).unwrap();
	let person = Access::read(&workspace, owner, None).unwrap();
	let collection = CollectionCreateInput {
		name: "tickets".into(),
		retention_days: Some(10),
	}
	.prepare(person.workspace_id())
	.unwrap();
	(collection, Actor::Person(person))
}

#[test]
fn replay_returns_first_version_and_rejects_reuse_with_changed_payload() {
	let (collection, by) = setup();
	let now = Utc::now();
	let request = RecordWriteInput::Insert {
		collection: "tickets".into(),
		id: None,
		data: json!({"name":"first"}),
		evidence: vec![],
	};
	let first = WriteView::default()
		.apply(&collection, by, None, "key", request.clone(), now)
		.unwrap();
	let record = first[0].record.clone();
	let update = RecordWriteInput::Update {
		collection: "tickets".into(),
		id: record.id,
		expected_version: 1,
		patch: json!({"name":"later"}),
		evidence: vec![],
	};
	let initial = WriteView {
		current: BTreeMap::from([(record.id, record)]),
		..Default::default()
	};
	let second = initial
		.apply(&collection, by, None, "edit", update.clone(), now)
		.unwrap();
	let later = &second[0].record;
	assert_eq!(later.version, 2);
	assert_eq!(later.data, json!({"name":"later"}));
	let view = || WriteView {
		current: BTreeMap::from([(later.id, later.clone())]),
		prior: BTreeMap::from([(first[0].request_key.clone(), first[0].clone())]),
		..Default::default()
	};
	assert_eq!(
		view()
			.apply(&collection, by, None, "key", request, now)
			.unwrap(),
		first
	);
	for key in ["key", "new"] {
		assert!(matches!(
			view().apply(&collection, by, None, key, update.clone(), now),
			Err(Error::Conflict(_))
		));
	}
	let (_, other) = setup();
	assert!(
		view()
			.apply(&collection, other, None, "key", update, now)
			.is_err()
	);
}

#[test]
fn conflict_between_two_rows_refuses_the_whole_batch() {
	let (collection, by) = setup();
	let now = Utc::now();
	let rule = CollectionRule {
		id: Uuid::new_v4(),
		collection_id: collection.id,
		field_path: collections::FieldPath::parse("value").unwrap(),
		kind: CollectionRuleKind::Unique,
		created_by: "a".into(),
		created_at: now,
	};
	let request = RecordWriteInput::Batch {
		collection: "tickets".into(),
		operations: [json!(1), json!(1.0)]
			.into_iter()
			.map(|value| RecordWriteOp::Insert {
				id: None,
				data: json!({"value":value}),
				evidence: vec![],
			})
			.collect(),
		evidence: vec![],
	};
	let view = WriteView {
		rules: vec![rule],
		..Default::default()
	};
	assert!(matches!(
		view.apply(&collection, by, None, "batch", request, now),
		Err(Error::Conflict(_))
	));
}
