use super::*;
use std::collections::BTreeSet;

#[test]
fn tenant_memory_scope_widens_only_for_the_same_agent_and_tenant() {
	assert!(SharingScope::Thread.permits(true, true, false));
	assert!(!SharingScope::Thread.permits(true, false, true));
	assert!(SharingScope::TenantAgent.permits(true, false, true));
	assert!(!SharingScope::TenantAgent.permits(true, false, false));
	assert!(!SharingScope::TenantAgent.permits(false, true, true));
}

#[test]
fn foreign_facts_keep_their_admission_audience_and_duty() {
	let default = RecallAudience {
		scope: SharingScope::default(),
		same_thread: false,
		legacy_agent_sharing: false,
		duty: None,
	};
	assert_eq!(default.scope, SharingScope::TenantAgent);
	assert!(!default.permits(false, true, None));
	let opted_in = RecallAudience {
		legacy_agent_sharing: true,
		..default
	};
	assert!(opted_in.permits(false, true, None));
	assert!(!opted_in.permits(false, false, None));
	assert!(default.permits(true, true, None));
	assert!(!default.permits(true, false, None));
	let duty = Some(Uuid::new_v4());
	let peer = RecallAudience { duty, ..default };
	assert!(peer.permits(true, false, duty));
	assert!(!default.permits(true, true, duty));
	assert!(!peer.permits(true, true, Some(Uuid::new_v4())));
	// A Duty's facts cross its Threads even where the Tenant stays within one.
	assert!(
		RecallAudience {
			scope: SharingScope::Thread,
			..peer
		}
		.permits(true, true, duty)
	);
	let local = RecallAudience {
		same_thread: true,
		..default
	};
	assert!(local.permits(false, false, duty));
	assert!(local.permits(true, false, None));
	assert!(local.permits(true, true, duty));
	assert!(
		RecallAudience {
			scope: SharingScope::Thread,
			..local
		}
		.permits(true, false, None)
	);
}

#[test]
fn a_node_shared_fact_from_a_duty_stays_with_that_duty() {
	let duty = Some(Uuid::new_v4());
	let other = RecallAudience {
		scope: SharingScope::Thread,
		same_thread: false,
		legacy_agent_sharing: false,
		duty: None,
	};
	// Node sharing ignores the Tenant scope and the Agent...
	assert!(other.permits_node_shared(None));
	// ...but not the Duty that a source Run worked for.
	assert!(!other.permits_node_shared(duty));
	let peer = RecallAudience { duty, ..other };
	assert!(peer.permits_node_shared(duty));
	assert!(peer.permits_node_shared(None));
	assert!(!peer.permits_node_shared(Some(Uuid::new_v4())));
	assert!(
		RecallAudience {
			same_thread: true,
			..other
		}
		.permits_node_shared(duty)
	);
}

#[test]
fn only_a_drive_file_has_no_source_thread_and_run_sources_name_their_run() {
	let run = Uuid::new_v4();
	let journal = Evidence::JournalRange {
		run_id: run,
		from_seq: 1,
		through_seq: 1,
	};
	let result = Evidence::Run {
		id: run,
		revision: 1,
		digest: "d".into(),
	};
	let message = Evidence::Message {
		id: Uuid::new_v4(),
		revision: 1,
		digest: "d".into(),
	};
	let file = Evidence::DriveFile {
		file: crate::drive::FileEvidence {
			drive_id: Uuid::new_v4(),
			version: 1,
			entry_id: Uuid::new_v4(),
			digest: "d".into(),
		},
	};
	assert_eq!(journal.run_id(), Some(run));
	assert_eq!(result.run_id(), Some(run));
	assert_eq!(message.run_id(), None);
	assert_eq!(file.run_id(), None);
	assert!(file.threadless());
	for source in [&journal, &result, &message] {
		assert!(!source.threadless(), "{source:?}");
	}
}

#[test]
fn policy_accepts_agent_roles_without_embedding() {
	let mut value: serde_json::Value = serde_json::from_str(include_str!(
		"../../../../tests/fixtures/native_memory_policy_baseline.json"
	))
	.unwrap();
	for role in ["extraction", "derivation", "reflection"] {
		value[role] = serde_json::json!("agent_model");
	}
	value["embedding"] = serde_json::Value::Null;
	value["bounds"]["max_model_tokens"] = serde_json::json!(2048);
	value["bounds"]["max_cost_micros"] = serde_json::json!(100_000);
	let policy: Policy = serde_json::from_value(value).unwrap();
	assert!(policy.validate().is_ok());
	let stored = serde_json::to_value(&policy).unwrap();
	assert!(stored["bounds"].get("max_model_tokens").is_none());
	assert!(stored["bounds"].get("max_cost_micros").is_none());
}

#[test]
fn role_model_accepts_agent_model_or_a_pinned_entry() {
	let own: RoleModel = serde_json::from_str("\"agent_model\"").unwrap();
	assert!(own.validate().is_ok());
	assert_eq!(
		serde_json::to_value(&own).unwrap(),
		serde_json::json!("agent_model")
	);
	let entry: RoleModel =
		serde_json::from_value(serde_json::json!({"id":"model","version":"1.0.0"})).unwrap();
	assert!(entry.validate().is_ok());
	assert_eq!(
		serde_json::to_value(&entry).unwrap(),
		serde_json::json!({"id":"model","version":"1.0.0"})
	);
	let invalid: RoleModel =
		serde_json::from_value(serde_json::json!({"id":"model","version":""})).unwrap();
	assert!(invalid.validate().is_err());
	assert!(serde_json::from_str::<RoleModel>("\"other\"").is_err());
}

#[test]
fn journal_evidence_accepts_only_a_nonempty_ordered_range() {
	let run = Uuid::from_u128(42);
	let mut fact = unit(1).content;
	for (from, through, valid) in [(1, 1, true), (1, 5, true), (0, 1, false), (5, 4, false)] {
		let source: Evidence = serde_json::from_value(serde_json::json!({
			"kind": "journal_range", "run_id": run, "from_seq": from, "through_seq": through
		}))
		.unwrap();
		fact.evidence = vec![source];
		assert_eq!(fact.validate(&bounds()).is_ok(), valid);
	}
}

fn bounds() -> Bounds {
	Bounds {
		max_unit_bytes: 1024,
		max_input_bytes: 4096,
		max_units: 32,
		max_candidates: 8,
		max_entities: 4,
		max_evidence: 8,
		max_links: 4,
		max_graph_hops: 2,
		max_graph_visits: 8,
		max_results: 4,
		max_context_tokens: 4096,
		max_model_calls: 4,
		max_retries: 2,
		max_call_seconds: 30,
	}
}
fn unit(id: u128) -> Unit {
	Unit {
		id: Uuid::from_u128(id),
		bank: Bank {
			home: "home".into(),
			tenant: "tenant".into(),
			thread: Uuid::from_u128(100),
			participant: Some(Uuid::from_u128(101)),
		},
		revision: 1,
		content: Content {
			mental_model: None,
			text: "日本語で回答する".into(),
			kind: Kind::World,
			learning: Learning::Preference,
			verification: Verification::Unverified,
			occurred: None,
			entities: vec![],
			evidence: vec![],
			links: vec![],
		},
		learned_at: Utc::now(),
		updated_at: Utc::now(),
		deleted: false,
		stale: false,
		deletion_marks: vec![],
	}
}
#[test]
fn recovery_fences_never_lower_revisions_or_revive_deleted_identities() {
	let mut ledger = recovery::Ledger::new("home".into());
	let first = unit(1);
	assert!(!ledger.current(&first).unwrap());
	ledger.observe(&first).unwrap();
	assert!(ledger.current(&first).unwrap());
	let mut corrected = first.clone();
	corrected.revision = 2;
	corrected.content.text = "Corrected".into();
	ledger.observe(&corrected).unwrap();
	assert!(!ledger.current(&first).unwrap());
	assert!(ledger.observe(&first).is_err());
	assert!(ledger.current(&corrected).unwrap());
	let mut deleted = corrected.clone();
	deleted.revision = 3;
	deleted.deleted = true;
	deleted.content.text.clear();
	ledger.observe(&deleted).unwrap();
	assert!(!ledger.current(&corrected).unwrap());
	corrected.revision = 4;
	assert!(ledger.observe(&corrected).is_err());
	let mut other = unit(1);
	other.bank.thread = Uuid::new_v4();
	other.revision = 4;
	other.deleted = true;
	assert!(ledger.observe(&other).is_err());
	assert!(ledger.validate("another-home").is_err());
}
#[test]
fn recovery_fences_learning_time_at_database_precision() {
	let first = unit(1);
	let mut ledger = recovery::Ledger::new("home".into());
	ledger.observe(&first).unwrap();
	let mut database = first.clone();
	database.learned_at =
		DateTime::from_timestamp_micros(first.learned_at.timestamp_micros()).unwrap();
	assert!(ledger.current(&database).unwrap());
	database.learned_at += chrono::Duration::days(1);
	assert!(
		!ledger.current(&database).unwrap(),
		"a rewind cannot reset the retention clock"
	);
}
#[test]
fn uncertain_positive_fences_reject_same_revision_identity_reuse() {
	let first = unit(1);
	let mut ledger = recovery::Ledger::new("home".into());
	ledger.observe(&first).unwrap();
	ledger.observe(&first).unwrap();
	let mut replacement = first.clone();
	replacement.content.text = "A different request cannot replace the uncertain revision".into();
	assert!(ledger.observe(&replacement).is_err());
	assert!(ledger.current(&first).unwrap());
	let mut withdrawn = first.clone();
	withdrawn.stale = true;
	withdrawn.content.text.clear();
	ledger.observe(&withdrawn).unwrap();
	assert!(!ledger.current(&first).unwrap());
	assert!(
		ledger.observe(&first).is_err(),
		"clearing a revision cannot reopen its old body"
	);
}
#[test]
fn logical_retention_expires_at_the_declared_boundary() {
	let retention = Retention {
		unit_max_age_days: Some(1),
		candidate_days: 7,
		history_days: 30,
		history_versions: 16,
		model_result_days: 7,
		backup_days: 7,
		purge_after_seconds: 60,
		purge_batch: 32,
		max_unit_records: 128,
		max_model_operations: 1024,
	};
	let learned = unit(1).learned_at;
	let expires = learned + chrono::Duration::days(1);
	assert!(!retention.unit_expired(learned, expires - chrono::Duration::microseconds(1)));
	assert!(retention.unit_expired(learned, expires));
	assert!(retention.unit_expired(learned, expires + chrono::Duration::seconds(1)));
	let unlimited = Retention {
		unit_max_age_days: None,
		..retention
	};
	assert!(!unlimited.unit_expired(learned, expires));
}
fn journal_proof() -> Evidence {
	Evidence::JournalRange {
		run_id: Uuid::from_u128(200),
		from_seq: 3,
		through_seq: 9,
	}
}

fn extracted(text: &str, evidence: Vec<usize>) -> extraction::ExtractedFact {
	extraction::ExtractedFact {
		text: text.into(),
		kind: extraction::ExtractedKind::World,
		learning: Learning::Fact,
		occurred: None,
		entities: vec![],
		evidence,
	}
}

#[test]
fn causal_extraction_binds_only_admitted_batch_ids_and_keeps_claims_unverified() {
	use extraction::{CausalRelation, Extraction};
	let (first, second) = (Uuid::from_u128(1), Uuid::from_u128(2));
	let proof = journal_proof();
	let batch = || Extraction {
		facts: vec![
			extracted("日本語で回答する", vec![0]),
			extracted("雨で列車が遅れた。 The train was delayed by rain.", vec![0]),
		],
		causal: vec![CausalRelation {
			cause: 0,
			effect: 1,
			weight: 0.8,
		}],
		topic_slug: None,
		title: None,
		summary: None,
	};
	let admit = |batch: Extraction| batch.admit(std::slice::from_ref(&proof), &bounds());
	let result = admit(batch())
		.unwrap()
		.resolve(&[first, second], &bounds())
		.unwrap();
	assert_eq!(
		result[0].links[0],
		Link {
			target: second,
			revision: 1,
			kind: LinkKind::Causes,
			weight: 0.8
		}
	);
	assert_eq!(
		result[1].links[0],
		Link {
			target: first,
			revision: 1,
			kind: LinkKind::CausedBy,
			weight: 0.8
		}
	);
	assert_eq!(result[1].verification, Verification::Unverified);
	assert_eq!(result[1].evidence, vec![proof.clone()]);
	assert_eq!(
		result[1].text,
		"雨で列車が遅れた。 The train was delayed by rain."
	);
	// An invented causal target or a repeated edge refuses the whole answer.
	for (cause, effect, weight) in [
		(0, 2, 1.),
		(0, 0, 1.),
		(0, 1, f64::NAN),
		(0, 1, 0.),
		(0, 1, 1.1),
	] {
		let mut malformed = batch();
		malformed.causal = vec![CausalRelation {
			cause,
			effect,
			weight,
		}];
		assert!(admit(malformed).is_err());
	}
	let mut repeated = batch();
	repeated.causal.push(repeated.causal[0].clone());
	assert!(admit(repeated).is_err());
	let resolve = |ids: &[Uuid], bounds: &Bounds| admit(batch()).unwrap().resolve(ids, bounds);
	assert!(resolve(&[first, first], &bounds()).is_err());
	assert!(resolve(&[Uuid::nil(), second], &bounds()).is_err());
	assert!(resolve(&[first], &bounds()).is_err());
	let mut small = bounds();
	small.max_links = 0;
	assert!(resolve(&[first, second], &small).is_err());
}

/// #1163: one fact the host cannot admit is dropped on its own; the rest of
/// the range is still learned, and causal relations follow the kept facts.
#[rstest::rstest]
#[case::no_evidence(extracted("dropped", vec![]), extraction::DropReason::MissingEvidence)]
#[case::unsupplied_evidence(
	extracted("dropped", vec![0, 7]),
	extraction::DropReason::InvalidEvidenceIndex(7)
)]
#[case::blank_text(
	extracted("  ", vec![0]),
	extraction::DropReason::Content(ContentValidationError::EmptyText)
)]
#[case::oversized_text(
	extracted(&"x".repeat(1024), vec![0]),
	extraction::DropReason::Content(ContentValidationError::UnitBytesExceeded)
)]
#[case::inverted_time(
	extraction::ExtractedFact {
		occurred: Some(inverted_time()),
		..extracted("dropped", vec![0])
	},
	extraction::DropReason::Content(ContentValidationError::InvertedTimeRange)
)]
#[case::invalid_supplied_evidence(
	extracted("dropped", vec![1]),
	extraction::DropReason::Content(ContentValidationError::InvalidEvidence)
)]
fn an_unadmittable_fact_is_dropped_without_losing_the_batch(
	#[case] bad: extraction::ExtractedFact,
	#[case] reason: extraction::DropReason,
) {
	use extraction::{CausalRelation, Extraction};
	// Arrange
	let proof = journal_proof();
	let invalid = Evidence::JournalRange {
		run_id: Uuid::nil(),
		from_seq: 1,
		through_seq: 1,
	};
	let mut kept = extracted("kept before", vec![0, 0]);
	kept.entities = vec![raw_entity("Kestrel", "device", &["KESTREL"])];
	let batch = Extraction {
		facts: vec![kept, bad, extracted("kept after", vec![0])],
		causal: vec![
			CausalRelation {
				cause: 0,
				effect: 1,
				weight: 0.5,
			},
			CausalRelation {
				cause: 0,
				effect: 2,
				weight: 0.7,
			},
		],
		topic_slug: None,
		title: None,
		summary: None,
	};

	// Act
	let admitted = batch.admit(&[proof.clone(), invalid], &bounds()).unwrap();

	// Assert
	let texts: Vec<_> = admitted
		.facts
		.iter()
		.map(|fact| fact.text.as_str())
		.collect();
	assert_eq!(texts, ["kept before", "kept after"]);
	assert_eq!(
		admitted.dropped(),
		[extraction::Dropped { index: 1, reason }]
	);
	assert_eq!(admitted.canonicalization.deduped_aliases, 1);
	// A repeated position cites the evidence once.
	assert_eq!(admitted.facts[0].evidence, vec![proof]);
	assert_eq!(admitted.causal.len(), 1);
	assert_eq!(
		(admitted.causal[0].cause, admitted.causal[0].effect),
		(0, 1)
	);
}

/// Every object of a strict schema names all of its properties as required and
/// allows no others.
fn assert_strict(schema: &serde_json::Value) {
	if let Some(properties) = schema["properties"].as_object() {
		assert_eq!(schema["additionalProperties"], false, "{schema}");
		let required: BTreeSet<_> = schema["required"]
			.as_array()
			.unwrap()
			.iter()
			.map(|key| key.as_str().unwrap())
			.collect();
		assert_eq!(
			required,
			properties.keys().map(String::as_str).collect(),
			"{schema}"
		);
		properties.values().for_each(assert_strict);
	}
	if schema["items"].is_object() {
		assert_strict(&schema["items"]);
	}
	for option in schema["anyOf"].as_array().into_iter().flatten() {
		assert_strict(option);
	}
}

fn roundtrip<T: Serialize + serde::de::DeserializeOwned>(
	answer: serde_json::Value,
) -> serde_json::Result<serde_json::Value> {
	serde_json::to_value(serde_json::from_value::<T>(answer)?)
}

/// The provider enforces the hand-written schema while the host reads the
/// typed answer, and saved attempts are read back as that type. Both must
/// accept the same answer, including names that are only repaired later.
#[rstest::rstest]
#[case::extraction(
	extraction::Extraction::response_format(),
	serde_json::json!([0]),
	serde_json::json!({
		"causal":[{"cause":0,"effect":1,"weight":0.5}],
		"topic_slug":null,"title":null,"summary":null
	}),
	roundtrip::<extraction::Extraction>
)]
#[case::closing(
	closing::Answer::response_format(),
	serde_json::json!([{"from_seq":1,"through_seq":2}]),
	serde_json::json!({"more":false,"topic_slug":null,"title":null,"summary":null}),
	roundtrip::<closing::Answer>
)]
fn response_schemas_match_the_typed_answers(
	#[case] format: serde_json::Value,
	#[case] evidence: serde_json::Value,
	#[case] mut answer: serde_json::Value,
	#[case] roundtrip: fn(serde_json::Value) -> serde_json::Result<serde_json::Value>,
) {
	let schema = &format["json_schema"]["schema"];
	assert_eq!(format["json_schema"]["strict"], true);
	assert_strict(schema);
	// Both contracts share this shape. It is part of the request digest, so a
	// change here stops the replay of extraction jobs already in flight.
	assert_eq!(
		schema["properties"]["facts"]["items"]["properties"]["entities"],
		serde_json::json!({"type":"array","items":{
			"type":"object","additionalProperties":false,
			"required":["name","category","aliases"],
			"properties":{
				"name":{"type":"string"},
				"category":{"type":"string"},
				"aliases":{"type":"array","items":{"type":"string"}}
			}
		}})
	);
	let fact = serde_json::json!({
		"text":"t","kind":"world","learning":"fact",
		"occurred":{"start":"2026-01-01T00:00:00Z","end":"2026-01-02T00:00:00Z"},
		"entities":[{"name":"Kestrel","category":"device","aliases":["Kestrel"," KESTREL ","","K-1"]}],
		"evidence":evidence
	});
	answer["facts"] = serde_json::json!([fact, fact]);
	let validator = jsonschema::validator_for(schema).unwrap();

	assert!(validator.is_valid(&answer));
	let written = roundtrip(answer.clone()).unwrap();
	assert_eq!(
		written, answer,
		"a saved attempt keeps the model's own names"
	);
	assert!(validator.is_valid(&written));

	let mut unknown = answer.clone();
	unknown["facts"][0]["entities"][0]["kind"] = serde_json::json!("x");
	assert!(!validator.is_valid(&unknown) && roundtrip(unknown).is_err());
	let mut unnamed = answer;
	let entity = unnamed["facts"][0]["entities"][0].as_object_mut().unwrap();
	entity.remove("name");
	assert!(!validator.is_valid(&unnamed) && roundtrip(unnamed).is_err());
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
	let parsed: extraction::Extraction = serde_json::from_value(serde_json::json!({
		"facts":[{"text":"t","kind":"experience","learning":"failure","occurred":null,
			"entities":[{"name":"n","category":"c","aliases":[]}],"evidence":[0]}],
		"causal":[]
	}))
	.unwrap();
	assert_eq!(parsed.facts[0].kind, extraction::ExtractedKind::Experience);
	assert!(
		serde_json::from_value::<extraction::Extraction>(serde_json::json!({
			"facts":[{"text":"t","kind":"observation","learning":"fact","occurred":null,
				"entities":[],"evidence":[0]}],
			"causal":[]
		}))
		.is_err(),
		"a derived kind is not part of the contract"
	);
}

#[test]
fn semantic_consolidation_cannot_drop_conflicts_or_add_foreign_changed_support() {
	let first = unit(1);
	let mut conflict = unit(2);
	conflict.content.text = "日本語では回答しない".into();
	let candidate = unit(3);
	let mandatory = vec![first.clone(), conflict.clone()];
	let selected = vec![first.evidence(), conflict.evidence(), candidate.evidence()];
	assert_eq!(
		consolidation::select(
			&mandatory,
			std::slice::from_ref(&candidate),
			&selected,
			&bounds()
		)
		.unwrap(),
		vec![first.clone(), conflict.clone(), candidate.clone()]
	);
	assert!(
		consolidation::select(
			&mandatory,
			std::slice::from_ref(&candidate),
			&selected[..1],
			&bounds()
		)
		.is_err()
	);
	let mut changed = selected.clone();
	changed[2] = Evidence::Unit {
		bank: candidate.bank.clone(),
		id: candidate.id,
		revision: 2,
	};
	assert!(
		consolidation::select(
			&mandatory,
			std::slice::from_ref(&candidate),
			&changed,
			&bounds()
		)
		.is_err()
	);
	let mut repeated = selected.clone();
	repeated.push(selected[0].clone());
	assert!(
		consolidation::select(
			&mandatory,
			std::slice::from_ref(&candidate),
			&repeated,
			&bounds()
		)
		.is_err()
	);
	for foreign in [
		{
			let mut unit = candidate.clone();
			unit.bank.participant = None;
			unit
		},
		{
			let mut unit = candidate.clone();
			unit.content.kind = Kind::Experience;
			unit
		},
		{
			let mut unit = candidate.clone();
			unit.content.learning = Learning::Procedure;
			unit
		},
		{
			let mut unit = candidate.clone();
			unit.stale = true;
			unit
		},
	] {
		assert!(consolidation::select(&mandatory, &[foreign], &selected, &bounds()).is_err());
	}
	let mut small = bounds();
	small.max_evidence = 2;
	assert!(consolidation::select(&mandatory, &[candidate], &selected, &small).is_err());
}

#[test]
fn extending_a_semantic_observation_preserves_previous_conflicts_transitively() {
	let a = unit(1);
	let mut b = unit(2);
	b.content.text = "Do not answer in Japanese.".into();
	let c = unit(3);
	let mut previous = unit(4);
	previous.content.kind = Kind::Observation;
	previous.content.evidence = vec![a.evidence(), b.evidence()];
	let snapshot = vec![a.clone(), b.clone(), c.clone(), previous];
	let result = consolidation::preserve_observations(&[a, c], &snapshot, &bounds()).unwrap();
	assert_eq!(result, snapshot[..3]);
	let mut changed = snapshot.clone();
	changed[1].revision += 1;
	assert!(consolidation::preserve_observations(&result[..1], &changed, &bounds()).is_err());
	let mut small = bounds();
	small.max_evidence = 1;
	assert!(consolidation::preserve_observations(&result[..1], &snapshot, &small).is_err());
}
#[test]
fn manual_observations_do_not_merge_other_source_categories_into_automatic_groups() {
	let world = unit(1);
	let mut experience = unit(2);
	experience.content.kind = Kind::Experience;
	let mut manual = unit(3);
	manual.content.kind = Kind::Observation;
	manual.content.evidence = vec![world.evidence(), experience.evidence()];
	let mut primary = unit(4);
	primary.content.kind = Kind::Observation;
	primary.content.evidence = vec![
		world.evidence(),
		Evidence::Message {
			id: Uuid::from_u128(55),
			revision: 1,
			digest: "primary".into(),
		},
	];
	let snapshot = vec![world.clone(), experience, manual, primary];
	assert_eq!(
		consolidation::preserve_observations(std::slice::from_ref(&world), &snapshot, &bounds())
			.unwrap(),
		vec![world]
	);
}
#[test]
fn derived_memory_cannot_become_verified_or_claim_raw_run_support() {
	let mut content = unit(1).content;
	content.kind = Kind::Observation;
	assert!(content.validate(&bounds()).is_err());
	content.evidence = vec![unit(2).evidence()];
	assert!(content.validate(&bounds()).is_ok());
	content.verification = Verification::Supported;
	assert!(content.validate(&bounds()).is_err());
}
#[test]
fn mutation_requires_client_observed_revision_and_unique_ids() {
	let id = Uuid::from_u128(1);
	assert!(
		Change::Delete {
			id,
			expected_revision: 0
		}
		.validate(&bounds())
		.is_err()
	);
	assert!(
		Change::Delete {
			id,
			expected_revision: 1
		}
		.validate(&bounds())
		.is_ok()
	);
	let entity = Entity {
		name: "  ケント  ".into(),
		category: " Person ".into(),
		aliases: vec![],
	};
	assert_eq!(entity.key(), "person:ケント");
}

#[test]
fn observations_group_conflicts_transitively_and_keep_a_stable_admitted_seed() {
	let mut a = unit(1);
	a.content.text = "Alice lives in Tokyo.".into();
	a.content.entities = vec![Entity {
		name: "Alice".into(),
		category: "person".into(),
		aliases: vec![],
	}];
	let mut b = unit(2);
	b.content.text = "Alice does not live in Tokyo. アリスは東京に住んでいない。".into();
	b.content.entities = vec![
		Entity {
			name: "alice".into(),
			category: "person".into(),
			aliases: vec![],
		},
		Entity {
			name: "東京".into(),
			category: "city".into(),
			aliases: vec![],
		},
	];
	let mut c = unit(3);
	c.content.text = "東京は移動先の候補。".into();
	c.content.entities = vec![Entity {
		name: "東京".into(),
		category: "city".into(),
		aliases: vec![],
	}];
	let snapshot = vec![c.clone(), a.clone(), b.clone()];
	for trigger in [&a, &b, &c] {
		let group = consolidation::sources(trigger, &snapshot, &bounds()).unwrap();
		assert_eq!(
			group.iter().map(|unit| unit.id).collect::<Vec<_>>(),
			vec![a.id, b.id, c.id]
		);
		assert_eq!(
			group[1].content.text, b.content.text,
			"contradictions retain complete original evidence"
		);
	}
	let mut smaller = bounds();
	smaller.max_evidence = 2;
	assert!(
		consolidation::sources(&a, &snapshot, &smaller).is_err(),
		"an oversized connected group cannot silently omit a conflict"
	);
}
#[test]
fn observations_deduplicate_whitespace_without_case_folding_or_crossing_categories() {
	let mut a = unit(1);
	a.content.text = "Use TLS".into();
	let mut b = unit(2);
	b.content.text = "Use   TLS\n".into();
	let mut c = unit(3);
	c.content.text = "Use tls".into();
	let mut experience = unit(4);
	experience.content.kind = Kind::Experience;
	experience.content.text = a.content.text.clone();
	let mut failure = unit(5);
	failure.content.learning = Learning::Failure;
	failure.content.text = a.content.text.clone();
	let mut stale = unit(6);
	stale.stale = true;
	stale.content.text = a.content.text.clone();
	let snapshot = vec![a.clone(), b.clone(), c, experience, failure, stale];
	assert_eq!(
		consolidation::sources(&a, &snapshot, &bounds())
			.unwrap()
			.iter()
			.map(|unit| unit.id)
			.collect::<Vec<_>>(),
		vec![a.id, b.id]
	);
	let mut foreign = unit(7);
	foreign.bank.participant = Some(Uuid::from_u128(999));
	let mut invalid = snapshot;
	invalid.push(foreign);
	assert!(consolidation::sources(&a, &invalid, &bounds()).is_err());
	let mut changed = a.clone();
	changed.revision += 1;
	assert!(consolidation::sources(&changed, &[a], &bounds()).is_err());
}

fn inverted_time() -> TimeRange {
	TimeRange {
		start: "2026-01-02T00:00:00Z".parse().unwrap(),
		end: "2026-01-01T00:00:00Z".parse().unwrap(),
	}
}

/// #2143: a caller learns which rule was broken, not only that one was.
/// `Serialization` is absent because no `Content` value fails to serialize.
#[rstest::rstest]
#[case::question(|c: &mut Content| c.kind = Kind::MentalModel, ContentValidationError::MentalModelQuestionInvalid)]
#[case::text(|c: &mut Content| c.text = " ".into(), ContentValidationError::EmptyText)]
#[case::bytes(|c: &mut Content| c.text = "x".repeat(1024), ContentValidationError::UnitBytesExceeded)]
#[case::entities(
	|c: &mut Content| c.entities = (0..5).map(|n| entity(&n.to_string(), "c", &[])).collect(),
	ContentValidationError::TooManyEntities
)]
#[case::aliases(
	|c: &mut Content| c.entities = vec![entity("n", "c", &["1", "2", "3", "4", "5"])],
	ContentValidationError::TooManyEntityAliases
)]
#[case::evidence(
	|c: &mut Content| c.evidence = vec![Evidence::Publication { id: Uuid::from_u128(1), revision: 1 }; 9],
	ContentValidationError::TooManyEvidence
)]
#[case::links(|c: &mut Content| c.links = vec![link(1, 0.5); 5], ContentValidationError::TooManyLinks)]
#[case::time(|c: &mut Content| c.occurred = Some(inverted_time()), ContentValidationError::InvertedTimeRange)]
#[case::name(|c: &mut Content| c.entities = vec![entity(" ", "c", &[])], ContentValidationError::EmptyEntityName)]
#[case::category(|c: &mut Content| c.entities = vec![entity("n", " ", &[])], ContentValidationError::EmptyEntityCategory)]
#[case::alias(|c: &mut Content| c.entities = vec![entity("n", "c", &[" "])], ContentValidationError::EmptyEntityAlias)]
#[case::repeated_alias(
	|c: &mut Content| c.entities = vec![entity("n", "c", &[" N "])],
	ContentValidationError::DuplicateEntityAlias
)]
#[case::link(|c: &mut Content| c.links = vec![link(1, 1.5)], ContentValidationError::InvalidLink)]
#[case::proof(
	|c: &mut Content| c.evidence = vec![Evidence::Publication { id: Uuid::nil(), revision: 1 }],
	ContentValidationError::InvalidEvidence
)]
#[case::derived(|c: &mut Content| c.kind = Kind::Observation, ContentValidationError::DerivedSupportInvalid)]
fn each_broken_content_rule_has_its_own_error(
	#[case] break_rule: fn(&mut Content),
	#[case] expected: ContentValidationError,
) {
	let mut content = unit(1).content;
	assert_eq!(content.validate_detailed(&bounds()), Ok(()));
	break_rule(&mut content);

	assert_eq!(content.validate_detailed(&bounds()), Err(expected.clone()));
	let Err(Error::Invalid(message)) = content.validate(&bounds()) else {
		panic!("validate must refuse what validate_detailed refuses");
	};
	assert_eq!(message, expected.to_string());
}

fn link(target: u128, weight: f64) -> Link {
	Link {
		target: Uuid::from_u128(target),
		revision: 1,
		kind: LinkKind::Entity,
		weight,
	}
}

#[test]
fn aliases_require_distinct_nonempty_bounded_source_names() {
	let mut content = unit(1).content;
	content.entities = vec![Entity {
		name: "Tokyo".into(),
		category: "city".into(),
		aliases: vec!["東京".into()],
	}];
	assert!(content.validate(&bounds()).is_ok());
	content.entities[0].aliases.push(" tokyo ".into());
	assert!(content.validate(&bounds()).is_err());
	content.entities[0].aliases = vec![" ".into()];
	assert!(content.validate(&bounds()).is_err());
}

fn raw_entity(name: &str, category: &str, aliases: &[&str]) -> RawEntity {
	RawEntity {
		name: name.into(),
		category: category.into(),
		aliases: aliases.iter().map(|alias| (*alias).into()).collect(),
	}
}

fn entity(name: &str, category: &str, aliases: &[&str]) -> Entity {
	Entity {
		name: name.into(),
		category: category.into(),
		aliases: aliases.iter().map(|alias| (*alias).into()).collect(),
	}
}

/// #2143: a redundant name is repaired instead of costing the fact. The first
/// spelling is kept, and distinct entities stay apart even with equal keys.
#[rstest::rstest]
#[case::alias_equal_to_name(
	vec![raw_entity("Kestrel", "device", &["Kestrel"])],
	vec![entity("Kestrel", "device", &[])],
	EntityCanonicalizationCounts { deduped_aliases: 1, ..Default::default() }
)]
#[case::case_and_whitespace_variants(
	vec![raw_entity(" Acme  Corp ", " data\tcenter ", &["ACME corp", "Acme\n Inc", "acme inc", "アクメ"])],
	vec![entity("Acme Corp", "data center", &["Acme Inc", "アクメ"])],
	EntityCanonicalizationCounts { deduped_aliases: 2, ..Default::default() }
)]
#[case::blank_aliases(
	vec![raw_entity("Kestrel", "device", &["", " \t\u{3000}", "K-1"])],
	vec![entity("Kestrel", "device", &["K-1"])],
	EntityCanonicalizationCounts { dropped_empty_aliases: 2, ..Default::default() }
)]
#[case::blank_name_or_category(
	vec![raw_entity(" ", "device", &["K-1"]), raw_entity("Kestrel", "", &[]), raw_entity("Rook", "device", &[])],
	vec![entity("Rook", "device", &[])],
	EntityCanonicalizationCounts { dropped_empty_entities: 2, ..Default::default() }
)]
#[case::aliases_are_deduplicated_before_the_bound(
	vec![raw_entity("n", "c", &["N", "a", "A", "b", "", "d"])],
	vec![entity("n", "c", &["a", "b"])],
	EntityCanonicalizationCounts { deduped_aliases: 2, dropped_empty_aliases: 1, truncated_aliases: 1, ..Default::default() }
)]
#[case::blank_entities_do_not_use_up_the_bound(
	vec![raw_entity("", "c", &[]), raw_entity("1", "c", &[]), raw_entity("2", "c", &[]), raw_entity("3", "c", &[])],
	vec![entity("1", "c", &[]), entity("2", "c", &[])],
	EntityCanonicalizationCounts { dropped_empty_entities: 1, truncated_entities: 1, ..Default::default() }
)]
#[case::equal_entities_are_not_merged(
	vec![raw_entity("Kestrel", "device", &["K-1"]), raw_entity("kestrel", "device", &["K-2"])],
	vec![entity("Kestrel", "device", &["K-1"]), entity("kestrel", "device", &["K-2"])],
	EntityCanonicalizationCounts::default()
)]
fn extracted_entities_are_canonicalized_within_each_entity(
	#[case] raw: Vec<RawEntity>,
	#[case] expected: Vec<Entity>,
	#[case] expected_counts: EntityCanonicalizationCounts,
) {
	let mut limits = bounds();
	limits.max_entities = 2;

	let (entities, counts) = Entity::canonicalize_batch(raw, limits.max_entities);

	assert_eq!(entities, expected);
	assert_eq!(counts, expected_counts);
	assert_eq!(
		counts.is_empty(),
		expected_counts == EntityCanonicalizationCounts::default()
	);
	assert_eq!(
		counts.has_truncation(),
		counts.truncated_entities + counts.truncated_aliases > 0
	);
	// Canonical entities always satisfy the stored-content rules.
	let mut content = unit(1).content;
	content.entities = entities;
	content.validate(&limits).unwrap();
}

#[test]
fn an_extracted_fact_survives_repairable_entities() {
	let mut fact = extracted("Kestrel is a device", vec![0]);
	fact.entities = vec![
		raw_entity("Kestrel", "device", &[" kestrel ", ""]),
		raw_entity("", "device", &[]),
	];
	let mut second = extracted("Rook is a device", vec![0]);
	second.entities = vec![raw_entity("Rook", "device", &["ROOK"])];
	let admitted = extraction::Extraction {
		facts: vec![fact, second],
		causal: vec![],
		topic_slug: None,
		title: None,
		summary: None,
	}
	.admit(&[journal_proof()], &bounds())
	.unwrap();

	assert!(admitted.dropped().is_empty());
	assert_eq!(
		admitted
			.facts
			.iter()
			.map(|fact| fact.entities.clone())
			.collect::<Vec<_>>(),
		[
			vec![entity("Kestrel", "device", &[])],
			vec![entity("Rook", "device", &[])]
		]
	);
	assert_eq!(
		admitted.canonicalization,
		EntityCanonicalizationCounts {
			dropped_empty_entities: 1,
			dropped_empty_aliases: 1,
			deduped_aliases: 2,
			..Default::default()
		}
	);
}

/// Saved model attempts hold entities in this format, so it must not change.
#[test]
fn raw_entities_keep_the_stored_entity_wire_format() {
	let omitted = serde_json::json!({"name":"Kestrel","category":"device"});
	let raw: RawEntity = serde_json::from_value(omitted.clone()).unwrap();
	assert_eq!(raw, raw_entity("Kestrel", "device", &[]));
	let written = serde_json::to_value(&raw).unwrap();
	assert_eq!(
		written,
		serde_json::json!({"name":"Kestrel","category":"device","aliases":[]})
	);
	assert_eq!(
		written,
		serde_json::to_value(serde_json::from_value::<Entity>(omitted).unwrap()).unwrap()
	);
	let unnormalized = serde_json::json!({"name":" K ","category":"","aliases":["k",""," K "]});
	assert_eq!(
		serde_json::to_value(serde_json::from_value::<RawEntity>(unnormalized.clone()).unwrap())
			.unwrap(),
		unnormalized
	);
	assert!(
		serde_json::from_value::<RawEntity>(
			serde_json::json!({"name":"K","category":"device","kind":"x"})
		)
		.is_err()
	);
}
fn decay_policy() -> Decay {
	Decay {
		half_life_days: 30,
		prior_floor_millionths: 100_000,
		dormancy: Some(Dormancy {
			threshold_millionths: 100_000,
			interval_hours: 24,
			batch: 16,
			include_preferences: false,
			include_procedures: false,
		}),
	}
}

#[test]
fn decay_policy_validation_and_legacy_serde_byte_identity() {
	let baseline =
		include_str!("../../../../tests/fixtures/native_memory_policy_baseline.json").trim();
	let mut policy: Policy = serde_json::from_str(baseline).unwrap();
	assert!(policy.decay.is_none());
	policy.validate().unwrap();
	assert_eq!(serde_json::to_string(&policy).unwrap(), baseline);
	let valid = decay_policy();
	policy.decay = Some(valid.clone());
	policy.validate().unwrap();
	for invalid in [
		Decay {
			half_life_days: 0,
			..valid.clone()
		},
		Decay {
			half_life_days: 3651,
			..valid.clone()
		},
		Decay {
			prior_floor_millionths: 1_000_001,
			..valid.clone()
		},
	] {
		policy.decay = Some(invalid);
		assert!(policy.validate().is_err());
	}
	for (threshold, interval, batch) in [
		(0, 24, 16),
		(1_000_000, 24, 16),
		(1, 0, 16),
		(1, 8761, 16),
		(1, 1, 0),
		(1, 1, 1025),
	] {
		let mut d = valid.clone();
		let dormancy = d.dormancy.as_mut().unwrap();
		dormancy.threshold_millionths = threshold;
		dormancy.interval_hours = interval;
		dormancy.batch = batch;
		policy.decay = Some(d);
		assert!(policy.validate().is_err());
	}
	for (half_life, floor, threshold, interval, batch) in
		[(1, 0, 1, 1, 1), (3650, 1_000_000, 999_999, 8760, 1024)]
	{
		let mut d = valid.clone();
		d.half_life_days = half_life;
		d.prior_floor_millionths = floor;
		let dormancy = d.dormancy.as_mut().unwrap();
		dormancy.threshold_millionths = threshold;
		dormancy.interval_hours = interval;
		dormancy.batch = batch;
		policy.decay = Some(d);
		policy.validate().unwrap();
	}
	assert!(serde_json::from_value::<Policy>(serde_json::json!({"dormancy": {}})).is_err());
	policy.decay = None;
	assert_eq!(serde_json::to_string(&policy).unwrap(), baseline);
}

/// Issue #127: a caller cannot attach a label that classifies a change as
/// metadata-only, index-only or otherwise exempt from revision checks. Content,
/// change and mutation shapes reject unknown fields instead of ignoring them.
#[rstest::rstest]
#[case::change_class("change_class", serde_json::json!("metadata_only"))]
#[case::exemption("exempt", serde_json::json!(true))]
#[case::index_only("index_only", serde_json::json!(true))]
#[case::verification("verification", serde_json::json!("verified"))]
#[case::verified_flag("verified", serde_json::json!(true))]
fn a_caller_label_cannot_exempt_a_memory_change(
	#[case] key: &str,
	#[case] label: serde_json::Value,
) {
	// Arrange
	let content = serde_json::json!({
		"text": "Deploy from the release branch only.",
		"kind": "world",
		"learning": "fact",
		"verification": "unverified",
		"occurred": null,
		"entities": [],
		"evidence": [],
		"links": [],
	});
	let change = serde_json::json!({
		"operation": "correct",
		"id": Uuid::from_u128(7),
		"expected_revision": 1,
		"content": content,
	});
	let mutation = serde_json::json!({
		"operation_id": Uuid::from_u128(8),
		"provider": {"id": "p", "version": "1.0.0"},
		"bank": {"home": "home", "tenant": "tenant", "workspace": Uuid::from_u128(9), "participant": null},
		"changes": [change],
	});
	serde_json::from_value::<Mutation>(mutation.clone()).expect("the unlabelled request is valid");
	let labelled = |mut value: serde_json::Value| {
		value[key] = label.clone();
		value
	};

	// Act
	let content = serde_json::from_value::<Content>(labelled(content));
	let change = serde_json::from_value::<Change>(labelled(change));
	let mutation = serde_json::from_value::<Mutation>(labelled(mutation));

	// Assert
	assert!(content.is_err(), "a labelled Content must be rejected");
	assert!(change.is_err(), "a labelled Change must be rejected");
	assert!(mutation.is_err(), "a labelled Mutation must be rejected");
}

#[test]
fn diversity_lambda_is_optional_validated_and_omitted_when_unset() {
	let baseline =
		include_str!("../../../../tests/fixtures/native_memory_policy_baseline.json").trim();
	let mut policy: Policy = serde_json::from_str(baseline).unwrap();
	assert_eq!(policy.diversity_lambda_millionths, None);
	assert_eq!(serde_json::to_string(&policy).unwrap(), baseline);
	for lambda in [1, 700_000, 1_000_000] {
		policy.diversity_lambda_millionths = Some(lambda);
		policy.validate().unwrap();
		let encoded = serde_json::to_string(&policy).unwrap();
		assert!(encoded.contains(&format!("\"diversity_lambda_millionths\":{lambda}")));
		assert_eq!(serde_json::from_str::<Policy>(&encoded).unwrap(), policy);
	}
	for lambda in [0, 1_000_001] {
		policy.diversity_lambda_millionths = Some(lambda);
		assert!(policy.validate().is_err());
	}
	policy.diversity_lambda_millionths = None;
	assert_eq!(serde_json::to_string(&policy).unwrap(), baseline);
}

#[test]
fn mutated_flags_only_a_correct_that_kept_its_expected_revision() {
	// Arrange: a repeated Unit kept revision 1; a corrected one moved to 2; an
	// added one starts at 1; a deleted one moved to 3.
	let (kept, edited, added, deleted) = (unit(1), unit(2), unit(3), unit(4));
	let mut edited = edited;
	edited.revision = 2;
	let mut deleted = deleted;
	deleted.revision = 3;
	deleted.deleted = true;
	let changes = [
		Change::Correct {
			id: kept.id,
			expected_revision: 1,
			content: kept.content.clone(),
		},
		Change::Correct {
			id: edited.id,
			expected_revision: 1,
			content: edited.content.clone(),
		},
		Change::Add {
			id: added.id,
			content: added.content.clone(),
		},
		Change::Delete {
			id: deleted.id,
			expected_revision: 2,
		},
	];

	// Act
	let flags: Vec<_> = Mutated::of(&changes, vec![kept, edited, added, deleted])
		.into_iter()
		.map(|mutated| mutated.unchanged)
		.collect();

	// Assert
	assert_eq!(flags, vec![true, false, false, false]);
}

#[test]
fn mutated_serializes_every_unit_field_beside_its_flag() {
	// Arrange
	let mutated = Mutated {
		unit: unit(1),
		unchanged: true,
	};

	// Act
	let value = serde_json::to_value(&mutated).unwrap();
	let schema = serde_json::to_value(schemars::schema_for!(Mutated)).unwrap();

	// Assert: a Unit reader sees the same fields, and the flag is declared.
	assert_eq!(value["unchanged"], serde_json::json!(true));
	assert_eq!(value["revision"], serde_json::json!(1));
	assert_eq!(
		serde_json::from_value::<Mutated>(value).unwrap(),
		mutated,
		"the flattened Unit round-trips despite its closed field set"
	);
	assert!(schema["properties"]["unchanged"].is_object(), "{schema}");
	assert!(schema["properties"]["revision"].is_object(), "{schema}");
}
