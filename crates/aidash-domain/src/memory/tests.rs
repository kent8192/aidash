use super::*;
use crate::ids::NoteId;

fn note(id: u128) -> Note {
	Note {
		id: NoteId::new(Uuid::from_u128(id)),
		workspace_id: WorkspaceId::new(Uuid::from_u128(100)),
		content: NoteContent {
			title: "Language".into(),
			body: "日本語で回答する".into(),
			tags: BTreeSet::new(),
		},
		revision: 1,
		deleted_at: None,
		source: None,
		updated_by_kind: NoteWriter::Dreaming,
		updated_at: DateTime::UNIX_EPOCH,
	}
}

#[test]
fn recovery_fences_never_lower_revisions_or_revive_deleted_identities() {
	let mut ledger = recovery::Ledger::new("home".into());
	let first = note(1);
	assert!(!ledger.current(&first).unwrap());
	ledger.observe(&first).unwrap();
	assert!(ledger.current(&first).unwrap());
	let mut corrected = first.clone();
	corrected.revision = 2;
	corrected.content.body = "Corrected".into();
	ledger.observe(&corrected).unwrap();
	assert!(!ledger.current(&first).unwrap());
	assert!(ledger.observe(&first).is_err());
	assert!(ledger.current(&corrected).unwrap());
	let mut deleted = corrected.clone();
	deleted.revision = 3;
	deleted.deleted_at = Some(Utc::now());
	deleted.content.body.clear();
	ledger.observe(&deleted).unwrap();
	assert!(!ledger.current(&corrected).unwrap());
	corrected.revision = 4;
	assert!(ledger.observe(&corrected).is_err());
	let mut other = note(1);
	other.workspace_id = WorkspaceId::new(Uuid::new_v4());
	other.revision = 4;
	other.deleted_at = Some(Utc::now());
	assert!(ledger.observe(&other).is_err());
	assert!(ledger.validate("another-home").is_err());
}

#[test]
fn a_revision_already_recorded_cannot_get_another_text() {
	let first = note(1);
	let mut ledger = recovery::Ledger::new("home".into());
	ledger.observe(&first).unwrap();
	ledger.observe(&first).unwrap();
	let mut replacement = first.clone();
	replacement.content.body = "A different write cannot take the uncertain revision".into();
	assert!(ledger.observe(&replacement).is_err());
	assert!(ledger.current(&first).unwrap());
}

#[test]
fn a_restored_note_stays_hidden_once_its_source_was_withdrawn() {
	let source = SourceItem {
		kind: SourceKind::Artifact,
		id: Uuid::from_u128(7),
		version: 4,
	};
	let mut derived = note(1);
	derived.source = Some(source);
	let mut newer = note(2);
	newer.source = Some(SourceItem {
		version: 5,
		..source
	});
	let mut ledger = recovery::Ledger::new("home".into());
	for note in [&derived, &newer] {
		ledger.observe(note).unwrap();
	}
	ledger.withdraw(source);
	assert!(!ledger.current(&derived).unwrap());
	assert!(ledger.current(&newer).unwrap());

	// The record outlives a restart in its stored form.
	let stored = serde_json::to_value(&ledger).unwrap();
	assert_eq!(
		serde_json::from_value::<recovery::Ledger>(stored).unwrap(),
		ledger
	);
}

#[test]
fn the_extraction_contract_offers_no_derived_kind_or_verification() {
	let format = extraction::Extraction::response_format();
	let fact = &format["json_schema"]["schema"]["properties"]["facts"]["items"];
	assert_eq!(format["json_schema"]["strict"], true);
	assert_eq!(
		fact["properties"]["kind"]["enum"],
		serde_json::json!(["world", "experience"])
	);
	assert!(fact["properties"].get("verification").is_none());
	assert!(fact["properties"].get("mental_model").is_none());
	// Strict schemas require every property the contract declares.
	let declared: BTreeSet<_> = fact["properties"]
		.as_object()
		.unwrap()
		.keys()
		.cloned()
		.collect();
	let required: BTreeSet<_> = fact["required"]
		.as_array()
		.unwrap()
		.iter()
		.map(|key| key.as_str().unwrap().to_owned())
		.collect();
	assert_eq!(declared, required);
	// The schema accepts what the contract type serializes.
	let answer = serde_json::json!({
		"facts": [{"title": "t", "text": "t", "kind": "experience", "learning": "failure", "source": 0}]
	});
	let parsed: extraction::Extraction = serde_json::from_value(answer.clone()).unwrap();
	assert_eq!(parsed.facts[0].kind, extraction::ExtractedKind::Experience);
	let validator = jsonschema::validator_for(&format["json_schema"]["schema"]).unwrap();
	assert!(validator.is_valid(&serde_json::to_value(&parsed).unwrap()));
	for (field, value) in [("kind", "observation"), ("verification", "verified")] {
		let mut claims_more = answer.clone();
		claims_more["facts"][0][field] = value.into();
		assert!(!validator.is_valid(&claims_more));
		assert!(
			serde_json::from_value::<extraction::Extraction>(claims_more).is_err(),
			"a derived kind or a status is not part of the contract"
		);
	}
}

#[test]
fn a_fact_that_cannot_be_kept_costs_only_itself() {
	let supplied = [SourceItem::of_task(TaskId::new(Uuid::from_u128(3)))];
	let fact = |title: &str, source| extraction::ExtractedFact {
		title: title.into(),
		text: "The build needs Rust 1.91.".into(),
		kind: extraction::ExtractedKind::World,
		learning: extraction::Learning::Procedure,
		source,
	};
	let admitted = extraction::Extraction {
		facts: vec![
			fact("  Tool\nchain ", 0),
			fact("Elsewhere", 1),
			fact(" ", 0),
		],
	}
	.admit(&supplied);
	let [(content, source)] = &admitted.notes[..] else {
		panic!("{admitted:?}");
	};
	assert_eq!(
		(content.title.as_str(), *source),
		("Tool chain", supplied[0])
	);
	assert_eq!(content.tags, ["procedure".into(), "world".into()].into());
	assert_eq!(
		admitted.dropped,
		[
			(1, extraction::DropReason::UnknownSource),
			(2, extraction::DropReason::Content)
		]
	);
}

#[test]
fn a_lookup_returns_whole_notes_up_to_its_limits() {
	let hits = |sizes: &[usize]| -> Vec<lookup::Hit> {
		sizes
			.iter()
			.zip(1..)
			.map(|(&size, id)| {
				let mut note = note(id);
				note.content.body = "x".repeat(size);
				lookup::Hit {
					note,
					score: 1.0 / id as f32,
				}
			})
			.collect()
	};
	let workspace = Workspace::new(
		WorkspaceId::new(Uuid::from_u128(100)),
		crate::workspace::WorkspaceKind::Personal,
		crate::ids::IdentityId::new(Uuid::from_u128(1)),
		"mine".to_owned().try_into().unwrap(),
		"Mine",
		DateTime::UNIX_EPOCH,
	)
	.unwrap();
	let reader = Access::read(&workspace, Some(&workspace.owner_membership())).unwrap();
	let find = |sizes: &[usize], limit| {
		let query = lookup::Lookup {
			limit,
			..Default::default()
		};
		let found = lookup::find(
			Actor::Person(reader),
			workspace.id,
			&query,
			hits(sizes),
			&LiveSources::default(),
			DateTime::UNIX_EPOCH,
		)
		.unwrap();
		(found.notes.len(), found.has_more)
	};
	assert_eq!(find(&[MAX_BODY_BYTES], None), (1, false));
	assert_eq!(find(&[MAX_BODY_BYTES, MAX_BODY_BYTES], None), (1, true));
	assert_eq!(find(&[10, 10, 10], Some(2)), (2, true));
	assert_eq!(find(&[10; 21], None), (20, true));
}

#[test]
fn a_note_has_a_title_and_a_body_within_bounds() {
	let valid = note(1).content;
	valid.validate().unwrap();
	for broken in [
		NoteContent {
			title: " ".into(),
			..valid.clone()
		},
		NoteContent {
			title: "two\nlines".into(),
			..valid.clone()
		},
		NoteContent {
			body: String::new(),
			..valid.clone()
		},
		NoteContent {
			body: "x".repeat(MAX_BODY_BYTES + 1),
			..valid.clone()
		},
		NoteContent {
			tags: [String::new()].into(),
			..valid.clone()
		},
	] {
		assert!(broken.validate().is_err(), "{:?}", broken.title);
	}
}
