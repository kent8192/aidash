use super::super::evidence::{MAX_COMMAND_CHARS, MAX_EVIDENCE_REQUIREMENTS};
use super::*;
use crate::topology::{EvidenceSource, HandoffOperation, QueueItemInputValue};
fn book() -> crate::media::MediaSourceRef {
	crate::media::MediaSourceRef::drive("able-oak-abcd1234", "books/book.pdf").unwrap()
}
use serde_json::json;

fn spec(id: &str, evidence_requirements: Vec<EvidenceRequirement>) -> QueueItemSpec {
	QueueItemSpec {
		item_id: id.into(),
		instruction: format!("Process {id}"),
		inputs: vec![QueueItemInputValue::Media(book())],
		completion_criteria: None,
		evidence_requirements,
	}
}

fn ocr_parallel_doc() -> Topology {
	let mut doc = flow(
		&["feeder", "reader_a", "reader_b", "merger", "collector"],
		&["feeder"],
		&["collector"],
		&[("merger", "reader_a")],
		&[
			("feeder", "reader_a"),
			("feeder", "reader_b"),
			("reader_a", "merger"),
			("reader_b", "merger"),
			("merger", "collector"),
		],
	);
	doc.threads[0].ask.clear();
	doc.load_balancing = vec![LoadBalancing {
		acceptance: None,
		queue: "ocr".into(),
		members: vec!["reader_a".into(), "reader_b".into(), "merger".into()],
		source: None,
		scaling: None,
		completion_criteria: "Verify independent readings.".into(),
		evidence_requirements: vec![],
		fold_verification: None,
		why: "Process each page with two isolated readers.".into(),
	}];
	doc
}

fn ocr_ask_doc() -> Topology {
	let mut doc = flow(
		&["feeder", "reader", "reviewer", "collector"],
		&["feeder"],
		&["collector"],
		&[("reader", "reviewer")],
		&[("feeder", "reader"), ("reader", "collector")],
	);
	doc.load_balancing = vec![LoadBalancing {
		acceptance: None,
		queue: "ocr".into(),
		members: vec!["reader".into(), "reviewer".into()],
		source: None,
		scaling: None,
		completion_criteria: "Verify reading.".into(),
		evidence_requirements: vec![],
		fold_verification: None,
		why: "Reader asks reviewer.".into(),
	}];
	doc
}

#[test]
fn effective_evidence_adds_and_deduplicates_without_removing_queue_checks() {
	let mut lb = ocr_parallel_doc().load_balancing.pop().unwrap();
	lb.evidence_requirements = vec![
		EvidenceRequirement::IndependentReading {
			source: EvidenceSource::Bound(book()),
			page: 1,
			participants: vec!["reader_a".into(), "reader_b".into()],
		},
		EvidenceRequirement::Command {
			command: "ocr-check page.txt".into(),
			participant: None,
		},
	];
	let item = spec(
		"p1",
		vec![
			// Reordered independent reading readers and whitespace-padded command deduplicate.
			EvidenceRequirement::IndependentReading {
				source: EvidenceSource::Bound(book()),
				page: 1,
				participants: vec!["reader_b".into(), "reader_a".into()],
			},
			EvidenceRequirement::Command {
				command: "  ocr-check page.txt  ".into(),
				participant: None,
			},
			// Distinct item additions survive in order.
			EvidenceRequirement::File {
				path: "page.txt".into(),
				participant: Some("merger".into()),
			},
			EvidenceRequirement::File {
				path: "page.txt".into(),
				participant: Some("merger".into()),
			},
		],
	);

	let effective = lb.effective_evidence(&item).unwrap();
	assert_eq!(
		effective,
		vec![
			EvidenceRequirement::IndependentReading {
				source: EvidenceSource::Bound(book()),
				page: 1,
				participants: vec!["reader_a".into(), "reader_b".into()],
			},
			EvidenceRequirement::Command {
				command: "ocr-check page.txt".into(),
				participant: None,
			},
			EvidenceRequirement::File {
				path: "page.txt".into(),
				participant: Some("merger".into()),
			},
		]
	);
}

#[test]
fn bounded_and_safe_fields_reject_unsafe_paths_commands_pages_and_limits() {
	let mut doc = ocr_parallel_doc();
	doc.entry_points.push("reader_a".into());
	doc.entry_points.push("reader_b".into());
	let lb = doc.load_balancing[0].clone();

	for unsafe_path in [
		"",
		"  ",
		" page.txt",
		"page.txt ",
		"/etc/passwd",
		"../secret.txt",
		"./page.txt",
		"out//page.txt",
		"out/",
		"out\\page.txt",
		"page\0.txt",
		"page\n.txt",
		&"a".repeat(1025),
	] {
		for req in [
			EvidenceRequirement::File {
				path: unsafe_path.into(),
				participant: None,
			},
			EvidenceRequirement::ReadBack {
				path: unsafe_path.into(),
				participant: Some("reader_a".into()),
			},
			EvidenceRequirement::PageImage {
				source: EvidenceSource::Bound(crate::media::MediaSourceRef::Drive {
					node: "able-oak-abcd1234".into(),
					path: unsafe_path.into(),
				}),
				page: 1,
				participant: "reader_a".into(),
			},
			EvidenceRequirement::IndependentReading {
				source: EvidenceSource::Bound(crate::media::MediaSourceRef::Drive {
					node: "able-oak-abcd1234".into(),
					path: unsafe_path.into(),
				}),
				page: 1,
				participants: vec!["reader_a".into(), "reader_b".into()],
			},
		] {
			let item = spec("p1", vec![req]);
			assert!(
				lb.validate_item_evidence(&doc, &item, ValidationMode::Replay)
					.is_err(),
				"{unsafe_path:?}"
			);
		}
	}

	for bad_cmd in [
		"",
		"   ",
		"echo\0hi",
		"echo\nhi",
		&"x".repeat(MAX_COMMAND_CHARS + 1),
	] {
		let item = spec(
			"p1",
			vec![EvidenceRequirement::Command {
				command: bad_cmd.into(),
				participant: None,
			}],
		);
		assert!(
			lb.validate_item_evidence(&doc, &item, ValidationMode::Replay)
				.is_err(),
			"{bad_cmd:?}"
		);
	}

	let zero_page = spec(
		"p1",
		vec![EvidenceRequirement::PageImage {
			source: EvidenceSource::Bound(book()),
			page: 0,
			participant: "reader_a".into(),
		}],
	);
	assert!(
		lb.validate_item_evidence(&doc, &zero_page, ValidationMode::Replay)
			.is_err()
	);

	let dup_readers = spec(
		"p1",
		vec![EvidenceRequirement::IndependentReading {
			source: EvidenceSource::Bound(book()),
			page: 1,
			participants: vec!["reader_a".into(), "reader_a".into()],
		}],
	);
	assert!(
		lb.validate_item_evidence(&doc, &dup_readers, ValidationMode::Replay)
			.is_err()
	);

	let one_reader = spec(
		"p1",
		vec![EvidenceRequirement::IndependentReading {
			source: EvidenceSource::Bound(book()),
			page: 1,
			participants: vec!["reader_a".into()],
		}],
	);
	assert!(
		lb.validate_item_evidence(&doc, &one_reader, ValidationMode::Replay)
			.is_err()
	);

	// Combined queue + item count beyond MAX_EVIDENCE_REQUIREMENTS is refused both dynamically and on authored sources.
	let too_many: Vec<_> = (0..=MAX_EVIDENCE_REQUIREMENTS)
		.map(|i| EvidenceRequirement::File {
			path: format!("out-{i}.txt"),
			participant: None,
		})
		.collect();
	let mut authored_doc = doc.clone();
	authored_doc.load_balancing[0].source = Some(QueueSource::Items {
		items: vec![QueueItemInput::Structured(spec("p1", too_many.clone()))],
	});
	let errs = validate_for_replay(&authored_doc, &ALL_PARTICIPANTS);
	has(
		&errs,
		Rule::WorkQueues,
		"too_many_evidence_requirements",
		"/load_balancing/0/source/items/0/evidence_requirements",
	);
	assert!(
		lb.validate_item_evidence(&doc, &spec("p1", too_many), ValidationMode::Replay)
			.is_err()
	);
}

#[test]
fn participants_and_declared_routes_are_validated_for_queue_items() {
	let mut doc = ocr_ask_doc();
	doc.participants.push(Participant::Person {
		person: "alice".into(),
		id: "human".into(),
		why: "Approves final output.".into(),
		model: None,
	});
	doc.participants.push(Participant::Agent {
		agent: "worker@1".into(),
		id: "specialist".into(),
		why: "Reviews forwarded ask.".into(),
		model: None,
	});
	doc.threads.push(Thread {
		id: "rev-spec".into(),
		participants: vec!["reviewer".into(), "specialist".into()],
		writers: vec!["reviewer".into(), "specialist".into()],
		ask: vec![],
		pass: vec![["reviewer".into(), "specialist".into()]],
		back: vec![],
		wake: None,
		why: "Reviewer may forward to specialist.".into(),
	});
	doc.threads.push(Thread {
		id: "human-note".into(),
		participants: vec!["collector".into(), "human".into()],
		writers: vec!["collector".into()],
		ask: vec![],
		pass: vec![],
		back: vec![],
		wake: None,
		why: "Notify human.".into(),
	});
	doc.load_balancing[0].members.push("specialist".into());
	assert!(validate_for_replay(&doc, &ALL_PARTICIPANTS).is_empty());
	let lb = &doc.load_balancing[0];

	// Valid ask, direct work_return, forwarded work_return, incoming pass, and outgoing pass.
	for handoff in [
		EvidenceRequirement::Handoff {
			from: "reader".into(),
			to: "reviewer".into(),
			operation: HandoffOperation::Ask,
		},
		EvidenceRequirement::Handoff {
			from: "reviewer".into(),
			to: "reader".into(),
			operation: HandoffOperation::WorkReturn,
		},
		EvidenceRequirement::Handoff {
			from: "specialist".into(),
			to: "reader".into(),
			operation: HandoffOperation::WorkReturn,
		},
		EvidenceRequirement::Handoff {
			from: "feeder".into(),
			to: "reader".into(),
			operation: HandoffOperation::Pass,
		},
		EvidenceRequirement::Handoff {
			from: "reader".into(),
			to: "collector".into(),
			operation: HandoffOperation::Pass,
		},
	] {
		assert!(
			lb.validate_item_evidence(
				&doc,
				&spec("p1", vec![handoff.clone()]),
				ValidationMode::Replay
			)
			.is_ok(),
			"expected valid handoff: {handoff:?}"
		);
	}

	// Non-member, unknown, Person, and undeclared Handoff routes are rejected.
	for bad in [
		EvidenceRequirement::File {
			path: "page.txt".into(),
			participant: Some("ghost".into()),
		},
		EvidenceRequirement::ReadBack {
			path: "page.txt".into(),
			participant: Some("feeder".into()),
		},
		EvidenceRequirement::Command {
			command: "check".into(),
			participant: Some("human".into()),
		},
		EvidenceRequirement::PageImage {
			source: EvidenceSource::Bound(book()),
			page: 1,
			participant: "collector".into(),
		},
		EvidenceRequirement::Handoff {
			from: "reader".into(),
			to: "collector".into(),
			operation: HandoffOperation::Ask,
		},
		EvidenceRequirement::Handoff {
			from: "reader".into(),
			to: "collector".into(),
			operation: HandoffOperation::WorkReturn,
		},
		EvidenceRequirement::Handoff {
			from: "reader".into(),
			to: "collector".into(),
			operation: HandoffOperation::BackPass,
		},
		EvidenceRequirement::Handoff {
			from: "collector".into(),
			to: "human".into(),
			operation: HandoffOperation::Pass,
		},
	] {
		assert!(
			lb.validate_item_evidence(&doc, &spec("p1", vec![bad.clone()]), ValidationMode::Replay)
				.is_err(),
			"expected rejection for {bad:?}"
		);
	}

	// Cross-queue back_pass validates cleanly for "back_pass".
	let mut loop_doc = flow(
		&["feeder", "ocr", "rev", "done"],
		&["feeder"],
		&["done"],
		&[],
		&[
			("feeder", "ocr"),
			("ocr", "rev"),
			("rev", "ocr"),
			("rev", "done"),
		],
	);
	loop_doc.threads[2].back.push(BackPass {
		pair: ["rev".into(), "ocr".into()],
		rounds: Some(1),
		control: Some(LoopControl::BreakContinue),
	});
	loop_doc.load_balancing = vec![
		LoadBalancing {
			acceptance: None,
			queue: "ocr_q".into(),
			members: vec!["ocr".into()],
			source: None,
			scaling: None,
			completion_criteria: "Read.".into(),
			evidence_requirements: vec![],
			fold_verification: None,
			why: "OCR.".into(),
		},
		LoadBalancing {
			acceptance: None,
			queue: "rev_q".into(),
			members: vec!["rev".into()],
			source: None,
			scaling: None,
			completion_criteria: "Review.".into(),
			evidence_requirements: vec![],
			fold_verification: None,
			why: "Review.".into(),
		},
	];
	assert!(validate_for_replay(&loop_doc, &ALL_PARTICIPANTS).is_empty());
	assert!(
		loop_doc.load_balancing[1]
			.validate_item_evidence(
				&loop_doc,
				&spec(
					"p1",
					vec![EvidenceRequirement::Handoff {
						from: "rev".into(),
						to: "ocr".into(),
						operation: HandoffOperation::BackPass,
					}],
				),
				ValidationMode::Replay
			)
			.is_ok()
	);
}

#[test]
fn independent_reading_requires_guaranteed_entry_and_pass_reachability_from_all_origins() {
	let independent = EvidenceRequirement::IndependentReading {
		source: EvidenceSource::Bound(book()),
		page: 1,
		participants: vec!["reader_a".into(), "reader_b".into()],
	};

	// 1. Parallel entry reaches both readers.
	let parallel = ocr_parallel_doc();
	assert!(validate_for_replay(&parallel, &ALL_PARTICIPANTS).is_empty());
	assert!(
		parallel.load_balancing[0]
			.validate_item_evidence(
				&parallel,
				&spec("p1", vec![independent.clone()]),
				ValidationMode::Replay
			)
			.is_ok()
	);

	// 2. Chained Pass (feeder -> reader_a -> reader_b -> collector) reaches both readers.
	let mut chained = flow(
		&["feeder", "reader_a", "reader_b", "collector"],
		&["feeder"],
		&["collector"],
		&[],
		&[
			("feeder", "reader_a"),
			("reader_a", "reader_b"),
			("reader_b", "collector"),
		],
	);
	chained.load_balancing = vec![LoadBalancing {
		acceptance: None,
		queue: "ocr".into(),
		members: vec!["reader_a".into(), "reader_b".into()],
		source: Some(QueueSource::Items {
			items: vec![QueueItemInput::Structured(spec(
				"p1",
				vec![independent.clone()],
			))],
		}),
		scaling: None,
		completion_criteria: "Read page independently.".into(),
		evidence_requirements: vec![],
		fold_verification: None,
		why: "Chained pass.".into(),
	}];
	chained.entry_points.push("reader_a".into());
	assert!(
		validate_for_replay(&chained, &ALL_PARTICIPANTS).is_empty(),
		"{:?}",
		validate_for_replay(&chained, &ALL_PARTICIPANTS)
	);

	// 3. Optional Ask-only route to reviewer is rejected in both Topology validation and dynamic item validation.
	let mut ask_only = ocr_ask_doc();
	let ask_req = EvidenceRequirement::IndependentReading {
		source: EvidenceSource::Bound(book()),
		page: 1,
		participants: vec!["reader".into(), "reviewer".into()],
	};
	ask_only.load_balancing[0].evidence_requirements = vec![ask_req.clone()];
	let errs = validate_for_replay(&ask_only, &ALL_PARTICIPANTS);
	has(
		&errs,
		Rule::WorkQueues,
		"unreachable_independent_reader",
		"/load_balancing/0/evidence_requirements/0/participants/1",
	);
	assert!(
		ask_only.load_balancing[0]
			.validate_item_evidence(
				&ocr_ask_doc(),
				&spec("p1", vec![ask_req]),
				ValidationMode::Replay
			)
			.is_err()
	);

	// 4. Multi-origin where a second feeder enters only reader_b and cannot reach reader_a is rejected.
	let mut split_origin = flow(
		&["feeder_1", "feeder_2", "reader_a", "reader_b", "collector"],
		&["feeder_1", "feeder_2"],
		&["collector"],
		&[],
		&[
			("feeder_1", "reader_a"),
			("reader_a", "reader_b"),
			("feeder_2", "reader_b"),
			("reader_b", "collector"),
		],
	);
	split_origin.load_balancing = vec![LoadBalancing {
		acceptance: None,
		queue: "ocr".into(),
		members: vec!["reader_a".into(), "reader_b".into()],
		source: None,
		scaling: None,
		completion_criteria: "Read independently.".into(),
		evidence_requirements: vec![independent.clone()],
		fold_verification: None,
		why: "Split origins.".into(),
	}];
	let errs = validate_for_replay(&split_origin, &ALL_PARTICIPANTS);
	has(
		&errs,
		Rule::WorkQueues,
		"unreachable_independent_reader",
		"/load_balancing/0/evidence_requirements/0/participants/0",
	);
	assert!(
		split_origin.load_balancing[0]
			.validate_item_evidence(
				&split_origin,
				&spec("p1", vec![independent.clone()]),
				ValidationMode::Replay
			)
			.is_err()
	);

	// 5. BackPass-only route to reader_b is not guaranteed (Continue may be skipped) and is rejected.
	let mut back_only = flow(
		&["feeder", "reader_a", "reader_b", "collector"],
		&["feeder"],
		&["collector"],
		&[],
		&[
			("feeder", "reader_a"),
			("reader_a", "reader_b"),
			("reader_b", "reader_a"),
			("reader_a", "collector"),
		],
	);
	back_only.threads[1].back.push(BackPass {
		pair: ["reader_a".into(), "reader_b".into()],
		rounds: Some(1),
		control: Some(LoopControl::BreakContinue),
	});
	back_only.load_balancing = vec![LoadBalancing {
		acceptance: None,
		queue: "ocr".into(),
		members: vec!["reader_a".into(), "reader_b".into()],
		source: None,
		scaling: None,
		completion_criteria: "Read.".into(),
		evidence_requirements: vec![independent],
		fold_verification: None,
		why: "Back pass only.".into(),
	}];
	let errs = validate_for_replay(&back_only, &ALL_PARTICIPANTS);
	has(
		&errs,
		Rule::WorkQueues,
		"unreachable_independent_reader",
		"/load_balancing/0/evidence_requirements/0/participants/1",
	);
}

#[test]
fn playbook_page_selector_binds_to_exactly_one_item_input() {
	let mut doc = ocr_parallel_doc();
	doc.load_balancing[0]
		.evidence_requirements
		.push(EvidenceRequirement::IndependentReading {
			source: EvidenceSource::Input,
			page: 3,
			participants: vec!["reader_a".into(), "reader_b".into()],
		});
	let lb = &doc.load_balancing[0];
	let mut item = spec("p3", vec![]);
	item.inputs = vec![QueueItemInputValue::Text("books/book.pdf".into())];
	assert!(
		lb.validate_item_evidence(&doc, &item, ValidationMode::Replay)
			.is_err()
	);
	item.inputs = vec![QueueItemInputValue::Media(book())];
	lb.validate_item_evidence(&doc, &item, ValidationMode::Replay)
		.unwrap();
	let mut duplicate = lb.evidence_requirements.last().unwrap().clone();
	if let EvidenceRequirement::IndependentReading { source, .. } = &mut duplicate {
		*source = EvidenceSource::Bound(book())
	}
	item.evidence_requirements.push(duplicate);
	assert_eq!(lb.effective_evidence(&item).unwrap().len(), 1);
	assert!(
		matches!(&lb.effective_evidence(&item).unwrap()[0],EvidenceRequirement::IndependentReading{source,page:3,..} if source==&EvidenceSource::Bound(book()))
	);
	item.evidence_requirements
		.extend(
			(1..MAX_EVIDENCE_REQUIREMENTS).map(|i| EvidenceRequirement::File {
				path: format!("out-{i}"),
				participant: None,
			}),
		);
	lb.validate_item_evidence(&doc, &item, ValidationMode::Replay)
		.unwrap();
	assert_eq!(
		lb.effective_evidence(&item).unwrap().len(),
		MAX_EVIDENCE_REQUIREMENTS
	);
	item.inputs.push(QueueItemInputValue::Media(book()));
	assert!(
		lb.validate_item_evidence(&doc, &item, ValidationMode::Replay)
			.is_err()
	);
	item.inputs.clear();
	assert!(
		lb.validate_item_evidence(&doc, &item, ValidationMode::Replay)
			.is_err()
	);
}
