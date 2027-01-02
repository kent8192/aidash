use super::*;
use crate::test_support::{open_workspace, participants, shared_tenant};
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

fn insert(id: Option<Uuid>, data: Value) -> RecordWriteInput {
	RecordWriteInput::Insert {
		collection: "tickets".into(),
		id,
		data,
		evidence: vec![],
	}
}
fn rule(collection_id: Uuid, kind: CollectionRuleKind) -> CollectionRule {
	CollectionRule {
		id: Uuid::new_v4(),
		collection_id,
		field_path: collections::FieldPath::parse("value").unwrap(),
		kind,
		created_by: "a".into(),
		created_at: Utc::now(),
	}
}

#[test]
fn a_collection_keeps_its_history_for_a_day_at_least() {
	let (collection, _) = setup();
	let of_days = |days| {
		CollectionCreateInput {
			name: "tickets".into(),
			retention_days: Some(days),
		}
		.prepare(collection.workspace_id)
	};
	assert!(matches!(of_days(0), Err(Error::Invalid(_))));
	assert_eq!(of_days(1).unwrap().retention_days, Some(1));
}

#[test]
fn a_write_names_its_collection_its_records_and_its_key() {
	let (collection, by) = setup();
	let elsewhere = RecordWriteInput::Insert {
		collection: "people".into(),
		id: None,
		data: json!({}),
		evidence: vec![],
	};
	let nothing = RecordWriteInput::Batch {
		collection: "tickets".into(),
		operations: vec![],
		evidence: vec![],
	};
	for (key, request) in [
		("key", elsewhere),
		("key", nothing),
		(" ", insert(None, json!({}))),
		("key", insert(None, json!(["no", "object"]))),
	] {
		assert!(matches!(
			WriteView::default().apply(&collection, by, None, key, request, Utc::now()),
			Err(Error::Invalid(_))
		));
	}
}

#[test]
fn rows_of_another_collection_are_never_used() {
	let (collection, by) = setup();
	let now = Utc::now();
	let written = WriteView::default()
		.apply(&collection, by, None, "key", insert(None, json!({})), now)
		.unwrap();
	let mut foreign = written[0].record.clone();
	foreign.collection_id = Uuid::new_v4();
	for view in [
		WriteView {
			rules: vec![rule(Uuid::new_v4(), CollectionRuleKind::Unique)],
			..Default::default()
		},
		WriteView {
			current: BTreeMap::from([(foreign.id, foreign)]),
			..Default::default()
		},
	] {
		assert!(matches!(
			view.apply(&collection, by, None, "new", insert(None, json!({})), now),
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope
			))
		));
	}
}

#[test]
fn a_record_obeys_the_rules_of_its_collection() {
	let (collection, by) = setup();
	let (people, person) = (Uuid::new_v4(), Uuid::new_v4());
	let refers = CollectionRuleKind::Reference {
		target_collection_id: people,
		target_collection_name: None,
	};
	let write = |kind, data| {
		WriteView {
			rules: vec![rule(collection.id, kind)],
			live: BTreeSet::from([(people, person)]),
			..Default::default()
		}
		.apply(&collection, by, None, "key", insert(None, data), Utc::now())
	};
	assert!(matches!(
		write(CollectionRuleKind::Required, json!({"other": 1})),
		Err(Error::Invalid(_))
	));
	assert!(write(CollectionRuleKind::Required, json!({"value": 1})).is_ok());
	assert!(matches!(
		write(refers.clone(), json!({"value": Uuid::new_v4()})),
		Err(Error::Invalid(_))
	));
	assert!(write(refers, json!({"value": person})).is_ok());
}

/// The rows of one request are written together. A history that holds some of
/// them cannot be told from a request that never finished.
#[test]
fn a_replay_with_a_part_of_its_history_is_refused() {
	let (collection, by) = setup();
	let now = Utc::now();
	let request = RecordWriteInput::Batch {
		collection: "tickets".into(),
		operations: ["first", "second"]
			.map(|name| RecordWriteOp::Insert {
				id: None,
				data: json!({ "name": name }),
				evidence: vec![],
			})
			.into(),
		evidence: vec![],
	};
	let written = WriteView::default()
		.apply(&collection, by, None, "key", request.clone(), now)
		.unwrap();
	let replay = |history: &[RecordChange]| {
		WriteView {
			prior: history
				.iter()
				.map(|change| (change.request_key.clone(), change.clone()))
				.collect(),
			..Default::default()
		}
		.apply(&collection, by, None, "key", request.clone(), now)
	};
	assert_eq!(replay(&written).unwrap(), written);
	assert!(matches!(replay(&written[..1]), Err(Error::Conflict(_))));
}

#[test]
fn a_deleted_record_comes_back_only_in_time_and_keeps_its_id() {
	let (collection, by) = setup();
	let now = Utc::now();
	let id = Uuid::new_v4();
	let write = |current: Option<&Record>, request, at| {
		WriteView {
			current: current.map(|r| (r.id, r.clone())).into_iter().collect(),
			..Default::default()
		}
		.apply(&collection, by, None, "key", request, at)
		.map(|mut changes| changes.remove(0).record)
	};
	let first = write(None, insert(Some(id), json!({"name": "first"})), now).unwrap();
	assert_eq!(first.id, id);
	assert!(matches!(
		write(Some(&first), insert(Some(id), json!({})), now),
		Err(Error::Conflict(_))
	));
	let delete = RecordWriteInput::Delete {
		collection: "tickets".into(),
		id,
		expected_version: 1,
		evidence: vec![],
	};
	let gone = write(Some(&first), delete, now).unwrap();
	assert_eq!(gone.deleted_at, Some(now));
	let restore = RecordWriteInput::Restore {
		collection: "tickets".into(),
		id,
		expected_version: 2,
		evidence: vec![],
	};
	let end = now + Duration::days(collections::RECORD_RESTORE_DAYS);
	assert!(matches!(
		write(Some(&gone), restore.clone(), end),
		Err(Error::Conflict(_))
	));
	let back = write(Some(&gone), restore, end - Duration::seconds(1)).unwrap();
	assert_eq!((back.version, back.deleted_at), (3, None));
	assert_eq!(back.data, first.data);
}

#[test]
fn a_record_names_the_agent_and_the_run_that_wrote_it() {
	let now = Utc::now();
	let (ws, leases) = participants(1, now);
	let lease = leases[0];
	let run = &ws.tasks[&lease.task_id].runs[&lease.run_id];
	let (elsewhere, _) = setup();
	let collection = WorkspaceCollection {
		workspace_id: ws.workspace.id,
		..elsewhere.clone()
	};
	let write = |collection: &WorkspaceCollection, at| {
		WriteView::default().apply(
			collection,
			Actor::Run(run, &lease),
			None,
			"key",
			insert(None, json!({})),
			at,
		)
	};
	let written = write(&collection, now).unwrap();
	assert_eq!(written[0].run_id, Some(lease.run_id));
	assert_eq!(written[0].record.created_by, "reader");
	assert!(write(&elsewhere, now).is_err());
	assert!(write(&collection, now + Duration::hours(1)).is_err());
}
