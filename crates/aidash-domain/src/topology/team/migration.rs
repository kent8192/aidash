//! Pure piece identity and Topology Migration remapping in [`Work`] (ADR 0213).

use super::{Notice, Piece, Work, merge_rounds};
use crate::agent_result::{NoticeText, TeamNotice};
use crate::topology::migration::{Destination, PieceRef, Plan};
use crate::topology::{ParticipantKind, Topology};
use std::collections::{BTreeMap, BTreeSet};

impl Work {
	/// Assign stable, unique deterministic IDs to new pieces and duplicates
	/// introduced by pass/fanout while preserving existing unique IDs.
	pub fn identify(&mut self, sequence: u64) {
		let mut counts: BTreeMap<String, usize> = BTreeMap::new();
		let mut used: BTreeSet<String> = BTreeSet::new();
		for piece in &self.pieces {
			if let Some(id) = piece.id.as_deref().filter(|id| !id.trim().is_empty()) {
				*counts.entry(id.to_owned()).or_default() += 1;
				used.insert(id.to_owned());
			}
		}
		let mut ordinal = 0u64;
		for piece in &mut self.pieces {
			let needs_id = piece
				.id
				.as_deref()
				.is_none_or(|id| id.trim().is_empty() || counts.get(id).copied().unwrap_or(0) > 1);
			if !needs_id {
				continue;
			}
			let assigned = loop {
				let candidate = format!("piece-{sequence}-{ordinal}");
				ordinal += 1;
				if used.insert(candidate.clone()) {
					break candidate;
				}
			};
			piece.id = Some(assigned);
		}
	}

	/// List active pieces held in [`Work`] without leaking private payloads.
	pub fn pieces(&self) -> Vec<PieceRef> {
		self.pieces
			.iter()
			.enumerate()
			.map(|(index, piece)| PieceRef {
				id: piece_id_at(index, piece),
				holder: piece.holder.clone(),
			})
			.collect()
	}

	/// Apply an already-resolved Topology Migration plan atomically to [`Work`].
	///
	/// Preserves piece IDs on 1-to-1 transfer, derives fresh deterministic IDs on
	/// split/combination/redistribution, keeps Ask request IDs, return
	/// obligations, waiting holders, answers, rounds, and delivery evidence,
	/// refuses unsafe pinned task edits, stranding, or cycles without partial
	/// mutation, and emits handoff/retirement notices.
	pub fn migrate(&mut self, doc: &Topology, plan: &Plan) -> Result<Vec<Notice>, String> {
		if plan.id.trim().is_empty() {
			return Err("Migration plan id must not be blank.".into());
		}

		let mut next = self.clone();
		let mut index_by_id: BTreeMap<String, usize> = BTreeMap::new();
		let mut existing_ids: BTreeSet<String> = BTreeSet::new();
		for (index, piece) in next.pieces.iter().enumerate() {
			let id = piece_id_at(index, piece);
			existing_ids.insert(id.clone());
			if index_by_id.insert(id.clone(), index).is_some() {
				return Err(format!(
					"Duplicate piece ID {id:?} cannot be migrated safely."
				));
			}
		}

		let mut claimed: BTreeSet<usize> = BTreeSet::new();
		let mut produced: Vec<Piece> = Vec::new();
		let mut retired = Vec::new();
		let mut used_ids = existing_ids;

		for (mapping_idx, mapping) in plan.mappings.iter().enumerate() {
			if mapping.select_holder.is_some() || mapping.sources.is_empty() {
				return Err("Resolve selectors to work IDs before applying a migration.".into());
			}
			let resolved_sources = &mapping.sources;
			let mut source_indices = Vec::with_capacity(resolved_sources.len());
			for src_id in resolved_sources {
				let Some(&index) = index_by_id.get(src_id) else {
					return Err(format!("Unknown work piece {src_id:?}."));
				};
				if !claimed.insert(index) {
					return Err(format!("Work piece {src_id:?} is mapped more than once."));
				}
				source_indices.push(index);
			}

			if !mapping.destinations.is_empty() && mapping.retire_reason.is_some() {
				return Err("A mapping cannot both retire work and assign destinations.".into());
			}
			if mapping.destinations.is_empty() {
				let Some(reason) = mapping.retire_reason.as_deref() else {
					return Err("Mapping must specify destinations or a retire_reason.".into());
				};
				if reason.trim().is_empty() {
					return Err("Retirement requires a non-empty retire_reason.".into());
				}
				for (src_id, &index) in resolved_sources.iter().zip(&source_indices) {
					let piece = &next.pieces[index];
					if is_pinned(piece) {
						return Err(format!(
							"Cannot retire piece {src_id:?} pinned to a Work Queue item or Node task."
						));
					}
					retired.push((src_id, piece.clone(), reason));
				}
				continue;
			}

			for dest in &mapping.destinations {
				validate_destination(doc, dest)?;
			}

			let source_pieces: Vec<&Piece> = source_indices
				.iter()
				.map(|&idx| &next.pieces[idx])
				.collect();
			let is_transfer = source_pieces.len() == 1 && mapping.destinations.len() == 1;

			for (src_id, &piece) in resolved_sources.iter().zip(&source_pieces) {
				if piece.message.iter().any(|text| text.exchange().is_some())
					&& (!is_transfer || mapping.destinations[0].holder != piece.holder)
				{
					return Err(format!(
						"Cannot redirect or combine piece {src_id:?} carrying an addressed file exchange."
					));
				}
				if is_pinned(piece) {
					if !is_transfer {
						return Err(format!(
							"Cannot split or combine piece {src_id:?} pinned to a Work Queue item or Node task."
						));
					}
					if mapping.destinations[0].holder != piece.holder {
						return Err(format!(
							"Cannot move piece {src_id:?} pinned to a Work Queue item or Node task to another holder."
						));
					}
				}
			}
			// A Node seat has no local Run to receive a handoff; apply would
			// refuse it after the check passed. Refuse it here instead.
			for dest in &mapping.destinations {
				let to_node = doc
					.participants
					.iter()
					.any(|p| p.id() == dest.holder && p.kind() == ParticipantKind::Node);
				if to_node {
					return Err(format!(
						"Destination holder {:?} is a Node; omit unchanged Node work from the mapping or give it to a local Participant that can delegate it.",
						dest.holder
					));
				}
			}

			let template = source_pieces[0];
			if source_pieces[1..].iter().any(|piece| {
				piece.asker != template.asker
					|| piece.ask_thread != template.ask_thread
					|| piece.request_id != template.request_id
			}) {
				return Err(
					"Cannot combine work pieces with different Ask origins or request IDs.".into(),
				);
			}

			let mut deliveries = source_pieces.iter().filter_map(|piece| piece.delivery);
			let delivery = if let Some(first_delivery) = deliveries.next() {
				if deliveries.any(|other| other != first_delivery) {
					return Err(
						"Cannot combine work pieces with different delivery references.".into(),
					);
				}
				Some(first_delivery)
			} else {
				None
			};

			let mut rounds = BTreeMap::new();
			for piece in &source_pieces {
				merge_rounds(&mut rounds, &piece.rounds);
			}

			let answered = if source_pieces.iter().all(|piece| piece.answered.is_some()) {
				let mut merged = BTreeSet::new();
				for piece in &source_pieces {
					if let Some(evidence) = &piece.answered {
						merged.extend(evidence.iter().cloned());
					}
				}
				Some(merged)
			} else {
				None
			};

			let prior_messages: Vec<NoticeText> = source_pieces
				.iter()
				.flat_map(|piece| piece.message.iter().cloned())
				.collect();

			for (dest_idx, dest) in mapping.destinations.iter().enumerate() {
				let id = if is_transfer {
					template.id.clone()
				} else {
					let derived = derive_piece_id(
						&plan.id,
						mapping_idx,
						dest_idx,
						resolved_sources,
						dest,
						&used_ids,
					);
					used_ids.insert(derived.clone());
					Some(derived)
				};

				let (queue_item, node_task) = if is_transfer && dest.holder == template.holder {
					(template.queue_item.clone(), template.node_task)
				} else {
					(None, None)
				};

				produced.push(Piece {
					id,
					answered: answered.clone(),
					delivery,
					node_task,
					queue_item,
					request_id: template.request_id.clone(),
					host_message: None,
					holder: dest.holder.clone(),
					asker: template.asker.clone(),
					ask_thread: template.ask_thread.clone(),
					rounds: rounds.clone(),
					message: format_handoff_message(plan, dest, &prior_messages),
					given: None,
					// The host wrote this text from the plan.
					posted_by: None,
					release: None,
				});
			}
		}

		let mut retained = Vec::with_capacity(next.pieces.len() - claimed.len() + produced.len());
		for (index, piece) in std::mem::take(&mut next.pieces).into_iter().enumerate() {
			if !claimed.contains(&index) {
				retained.push(piece);
			}
		}
		retained.extend(produced);
		next.pieces = retained;

		let mut extra_notices = Vec::new();
		if !retired.is_empty() {
			let mut retired_askers: BTreeSet<Option<String>> = BTreeSet::new();
			for (piece_id, piece, reason) in retired {
				let note = [
					NoticeText::from(TeamNotice::WorkRetired {
						piece: piece_id.to_string(),
					}),
					NoticeText::unrecorded(reason.to_string()),
				];
				retired_askers.insert(piece.asker.clone());
				match &piece.asker {
					Some(asker) => {
						next.answers.entry(asker.clone()).or_default().extend(note);
					}
					None => {
						if next
							.pieces
							.iter()
							.any(|remaining| remaining.asker.is_none())
						{
							extra_notices.push(Notice {
								recipient: None,
								messages: note.to_vec(),
								pieces: Vec::new(),
							});
						} else {
							next.answers.entry(String::new()).or_default().extend(note);
						}
					}
				}
			}
			for asker in retired_askers {
				if !next.pieces.iter().any(|piece| piece.asker == asker) {
					let key = asker.clone().unwrap_or_default();
					if let Some(waiter) = &asker {
						next.waiting.remove(waiter);
					}
					let messages = next.answers.remove(&key).unwrap_or_default();
					if !messages.is_empty() {
						extra_notices.push(Notice {
							recipient: asker,
							messages,
							pieces: Vec::new(),
						});
					}
				}
			}
		}

		validate_post_migration(&next, doc)?;
		let mut notices = extra_notices;
		if !plan.mappings.is_empty() {
			notices.extend(next.wake(doc));
		}

		if let Some(cycle) = next.wait_cycle_with(doc) {
			return Err(format!(
				"Migration creates a circular wait: {}",
				cycle.join(" -> ")
			));
		}

		*self = next;
		Ok(notices)
	}
}

fn piece_id_at(index: usize, piece: &Piece) -> String {
	piece
		.id
		.clone()
		.unwrap_or_else(|| format!("unidentified-{index}"))
}

fn is_pinned(piece: &Piece) -> bool {
	piece.queue_item.is_some() || piece.node_task.is_some()
}

fn validate_destination(doc: &Topology, dest: &Destination) -> Result<(), String> {
	let Some(participant) = doc.participants.iter().find(|p| p.id() == dest.holder) else {
		return Err(format!(
			"Destination holder {:?} is not in the target Topology.",
			dest.holder
		));
	};
	if participant.kind() == ParticipantKind::Person {
		return Err(format!(
			"Destination holder {:?} is a Person and cannot hold work.",
			dest.holder
		));
	}
	Ok(())
}

fn validate_post_migration(work: &Work, doc: &Topology) -> Result<(), String> {
	for piece in &work.pieces {
		if !doc.participants.iter().any(|p| p.id() == piece.holder) {
			return Err(format!(
				"The new Topology omits holder {:?} of unfinished work.",
				piece.holder
			));
		}
		if let Some(asker) = &piece.asker
			&& !doc.participants.iter().any(|p| p.id() == asker)
		{
			return Err(format!(
				"The new Topology omits asker {asker:?} of an outstanding Ask."
			));
		}
	}
	for waiter in &work.waiting {
		if !doc.participants.iter().any(|p| p.id() == waiter) {
			return Err(format!(
				"The new Topology omits waiting Participant {waiter:?}."
			));
		}
	}
	work.check_replacement(doc).map_err(str::to_owned)
}

fn format_handoff_message(
	plan: &Plan,
	dest: &Destination,
	prior_messages: &[NoticeText],
) -> Vec<NoticeText> {
	let mut parts = vec![
		TeamNotice::MigrationHandoff {
			migration: plan.id.to_string(),
			units: dest.units.clone(),
		}
		.into(),
	];
	// The instruction, or else the reason, in the words of whoever wrote the plan.
	let words = [dest.instruction.trim(), plan.reason.trim()]
		.into_iter()
		.find(|words| !words.is_empty());
	parts.extend(words.map(NoticeText::unrecorded));
	parts.extend(prior_messages.iter().cloned());
	parts
}

fn derive_piece_id(
	plan_id: &str,
	mapping_idx: usize,
	dest_idx: usize,
	source_ids: &[String],
	dest: &Destination,
	used: &BTreeSet<String>,
) -> String {
	for attempt in 0u64.. {
		let hash = crate::registry::rules::digest(&serde_json::json!([
			"aidash-piece-v1",
			plan_id,
			mapping_idx,
			dest_idx,
			source_ids,
			dest.holder,
			dest.units,
			attempt
		]));
		let candidate = format!("piece-{}", hash.trim_start_matches("sha256:"));
		if !used.contains(&candidate) {
			return candidate;
		}
	}
	unreachable!()
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::agent_result::render_texts;
	use crate::topology::migration::{Destination, Mapping, PieceRef, Plan};
	use crate::topology::{ALL_PARTICIPANTS, parse, team::LoopChoice};
	use serde_json::{Value, json};
	use uuid::Uuid;

	fn agent(id: &str) -> Value {
		json!({"id": id, "agent": "worker@1", "why": "standard"})
	}

	fn person(id: &str) -> Value {
		json!({"id": id, "person": "alice", "why": "reviewer"})
	}

	fn make_doc(
		participants: Vec<Value>,
		entries: &[&str],
		exits: &[&str],
		threads: Vec<Value>,
	) -> Topology {
		let doc = json!({
			"participants": participants,
			"threads": threads,
			"entry_points": entries,
			"exit_points": exits,
			"why_entry_exit": "standard"
		});
		parse(&doc.to_string(), &ALL_PARTICIPANTS).unwrap()
	}

	fn thread(
		id: &str,
		participants: &[&str],
		ask: &[(&str, &str)],
		pass: &[(&str, &str)],
	) -> Value {
		json!({
			"id": id,
			"participants": participants,
			"writers": participants,
			"ask": ask,
			"pass": pass,
			"why": "standard"
		})
	}

	fn plan(id: &str, mappings: Vec<Mapping>) -> Plan {
		Plan {
			id: id.into(),
			reason: "reorganize".into(),
			evidence: "workload".into(),
			mappings,
		}
	}

	fn mapping(sources: Vec<&str>, destinations: Vec<Destination>) -> Mapping {
		Mapping {
			sources: sources.into_iter().map(String::from).collect(),
			destinations,
			units: vec![],
			overlap_reason: None,
			retire_reason: None,
			select_holder: None,
		}
	}

	fn dest(holder: &str, instruction: &str, units: Vec<&str>) -> Destination {
		Destination {
			holder: holder.into(),
			instruction: instruction.into(),
			units: units.into_iter().map(String::from).collect(),
		}
	}

	#[test]
	fn identify_is_stable_across_single_pass_and_assigns_fresh_ids_on_fanout() {
		let doc = make_doc(
			vec![agent("a"), agent("b"), agent("c"), agent("d")],
			&["a"],
			&["c", "d"],
			vec![
				thread("ab", &["a", "b"], &[], &[("a", "b")]),
				thread("bc", &["b", "c"], &[], &[("b", "c")]),
				thread("bd", &["b", "d"], &[], &[("b", "d")]),
			],
		);
		let mut work = Work::default();
		work.handoff(&doc, "start").unwrap();
		work.identify(1);
		let initial = work.pieces();
		assert_eq!(initial.len(), 1);
		assert_eq!(initial[0].holder, "a");
		let original_id = initial[0].id.clone();

		// Repeated calls do not alter stable IDs.
		work.identify(2);
		assert_eq!(work.pieces(), initial);

		// Single-target pass preserves the piece ID across holders.
		work.pass(&doc, "a", "to b", None, 32).unwrap();
		work.identify(3);
		assert_eq!(
			work.pieces(),
			vec![PieceRef {
				id: original_id.clone(),
				holder: "b".into(),
			}]
		);

		// Fanout pass produces duplicates that receive distinct fresh IDs.
		work.pass(&doc, "b", "fanout", None, 32).unwrap();
		work.identify(4);
		let after_fanout = work.pieces();
		assert_eq!(after_fanout.len(), 2);
		assert_ne!(after_fanout[0].id, after_fanout[1].id);
		assert_ne!(after_fanout[0].id, original_id);
		assert_ne!(after_fanout[1].id, original_id);
		assert_eq!(
			after_fanout
				.iter()
				.map(|p| p.holder.as_str())
				.collect::<BTreeSet<_>>(),
			BTreeSet::from(["c", "d"])
		);
	}

	#[test]
	fn legacy_work_without_piece_ids_deserializes_and_identifies_cleanly() {
		let legacy_json = json!({
			"pieces": [{
				"holder": "a",
				"asker": null,
				"rounds": {},
				"message": []
			}],
			"waiting": [],
			"answers": {}
		});
		let mut work: Work = serde_json::from_value(legacy_json).unwrap();
		assert_eq!(work.pieces().len(), 1);
		work.identify(7);
		let identified = work.pieces();
		assert_eq!(identified.len(), 1);
		assert_eq!(identified[0].holder, "a");
		assert!(!identified[0].id.is_empty());
		work.identify(8);
		assert_eq!(work.pieces(), identified);
	}

	#[test]
	fn transfer_preserves_id_and_delivers_handoff_notice() {
		let old_doc = make_doc(
			vec![agent("a"), agent("c")],
			&["a"],
			&["c"],
			vec![thread("ac", &["a", "c"], &[], &[("a", "c")])],
		);
		let new_doc = make_doc(
			vec![agent("b"), agent("c")],
			&["b"],
			&["c"],
			vec![thread("bc", &["b", "c"], &[], &[("b", "c")])],
		);
		let mut work = Work::default();
		work.handoff(&old_doc, "draft report").unwrap();
		work.identify(1);
		let piece_id = work.pieces()[0].id.clone();

		let notices = work
			.migrate(
				&new_doc,
				&plan(
					"mig-move",
					vec![mapping(
						vec![piece_id.as_str()],
						vec![dest("b", "Take over drafting and pass to c", vec![])],
					)],
				),
			)
			.unwrap();

		assert_eq!(
			work.pieces(),
			vec![PieceRef {
				id: piece_id,
				holder: "b".into(),
			}]
		);
		assert_eq!(
			notices,
			vec![Notice {
				recipient: Some("b".into()),
				messages: vec![NoticeText::handed_over(
					"mig-move",
					&[],
					"Take over drafting and pass to c"
				)],
				pieces: Vec::new(),
			}]
		);
		assert!(work.held_by("b"));
		let pass = work
			.pass(&new_doc, "b", "ready for review", None, 32)
			.unwrap();
		assert!(pass.destinations.values().flatten().any(|h| h == "c"));
	}

	#[test]
	fn split_and_combination_derive_fresh_ids_and_preserve_rounds_and_evidence() {
		let loop_doc_json = json!({
			"participants": [agent("a"), agent("b")],
			"threads": [{
				"id": "ab",
				"participants": ["a", "b"],
				"writers": ["a", "b"],
				"ask": [],
				"pass": [["a", "b"], ["b", "a"]],
				"back": [{"pair": ["b", "a"], "rounds": 5}],
				"why": "loop"
			}],
			"entry_points": ["a"],
			"exit_points": ["b"],
			"why_entry_exit": "standard"
		});
		let loop_doc: Topology = parse(&loop_doc_json.to_string(), &ALL_PARTICIPANTS).unwrap();

		let mut work = Work::default();
		work.handoff(&loop_doc, "chapters").unwrap();
		work.pass(&loop_doc, "a", "to b", None, 32).unwrap();
		work.pass(&loop_doc, "b", "round 1", None, 32).unwrap();
		work.identify(1);
		let source_id = work.pieces()[0].id.clone();
		let first_key = work.held_rounds("a").keys().next().unwrap().clone();
		assert_eq!(work.held_rounds("a").get(&first_key), Some(&1));

		let split_doc_json = json!({
			"participants": [agent("a"), agent("b"), agent("c"), agent("d"), agent("e")],
			"threads": [
				thread("ab", &["a", "b"], &[], &[("a", "b")]),
				thread("ac", &["a", "c"], &[], &[("a", "c")]),
				{
					"id": "be",
					"participants": ["b", "e"],
					"writers": ["b", "e"],
					"ask": [],
					"pass": [["b", "e"], ["e", "b"]],
					"back": [{"pair": ["e", "b"], "rounds": 5, "control": "break_continue"}],
					"why": "loop"
				},
				thread("ed", &["e", "d"], &[], &[("e", "d")]),
				thread("cd", &["c", "d"], &[], &[("c", "d")])
			],
			"entry_points": ["a"],
			"exit_points": ["d"],
			"why_entry_exit": "standard"
		});
		let split_doc: Topology = parse(&split_doc_json.to_string(), &ALL_PARTICIPANTS).unwrap();
		let split_notices = work
			.migrate(
				&split_doc,
				&plan(
					"mig-split",
					vec![mapping(
						vec![source_id.as_str()],
						vec![
							dest("b", "Finish ch 1-4", vec!["ch1-4"]),
							dest("c", "Finish ch 5-9", vec!["ch5-9"]),
						],
					)],
				),
			)
			.unwrap();
		assert_eq!(split_notices.len(), 2);

		let split_pieces = work.pieces();
		assert_eq!(split_pieces.len(), 2);
		assert_ne!(split_pieces[0].id, source_id);
		assert_ne!(split_pieces[1].id, source_id);
		assert_ne!(split_pieces[0].id, split_pieces[1].id);
		assert_eq!(work.held_rounds("b").get(&first_key), Some(&1));
		assert_eq!(work.held_rounds("c").get(&first_key), Some(&1));

		// Advance one branch through two controlled review rounds before combining.
		for _ in 0..2 {
			work.pass(&split_doc, "b", "to e", None, 32).unwrap();
			work.pass(&split_doc, "e", "revise", Some(LoopChoice::Continue), 32)
				.unwrap();
		}
		let second_key = work
			.held_rounds("b")
			.keys()
			.find(|k| *k != &first_key)
			.unwrap()
			.clone();
		assert_eq!(work.held_rounds("b").get(&second_key), Some(&2));

		let combine_doc = make_doc(vec![agent("d")], &["d"], &["d"], vec![]);
		let b_id = split_pieces[0].id.clone();
		let c_id = split_pieces[1].id.clone();
		let combine_notices = work
			.migrate(
				&combine_doc,
				&plan(
					"mig-combine",
					vec![mapping(
						vec![b_id.as_str(), c_id.as_str()],
						vec![dest("d", "Integrate chapters 1-9", vec![])],
					)],
				),
			)
			.unwrap();
		assert_eq!(
			combine_notices,
			vec![Notice {
				recipient: Some("d".into()),
				messages: vec![NoticeText::handed_over(
					"mig-combine",
					&[],
					"Integrate chapters 1-9"
				)],
				pieces: Vec::new(),
			}]
		);
		let combined = work.pieces();
		assert_eq!(combined.len(), 1);
		assert_ne!(combined[0].id, b_id);
		assert_ne!(combined[0].id, c_id);
		assert_eq!(work.held_rounds("d").get(&first_key), Some(&1));
		assert_eq!(work.held_rounds("d").get(&second_key), Some(&2));
	}

	#[test]
	fn keyed_pass_rejoins_and_only_one_logical_target_can_be_implicit() {
		let doc = make_doc(
			vec![agent("a"), agent("b"), agent("c"), agent("d"), agent("e")],
			&["a"],
			&["a", "e"],
			vec![
				thread("t", &["a", "b"], &[("a", "b")], &[]),
				thread("bc", &["b", "c"], &[], &[("b", "c")]),
				thread("bd", &["b", "d"], &[], &[("b", "d")]),
				thread("ce", &["c", "e"], &[], &[("c", "e")]),
				thread("de", &["d", "e"], &[], &[("d", "e")]),
			],
		);
		let mut work = Work::default();
		work.handoff(&doc, "root").unwrap();
		work.ask_request(&doc, "a", "t", "b", "read", "host")
			.unwrap();
		let pass = work.pass(&doc, "b", "forward", None, 10).unwrap();
		assert_eq!(pass.notices.len(), 2);
		for n in pass.notices {
			assert_eq!(
				n.messages,
				[NoticeText::asked("host", "forward").by_agent()]
			);
		}
		work.pass(&doc, "c", "left", None, 10).unwrap();
		let joined = work.pass(&doc, "d", "right", None, 10).unwrap();
		assert_eq!(
			joined.notices[0].messages,
			[
				NoticeText::asked("host", "left").by_agent(),
				NoticeText::asked("host", "right").by_agent()
			]
		);
		let mut mixed = work.clone();
		mixed.receive("e", None, None, "");
		let mut queued = mixed.clone();
		queued.bind_queue("e", "item").unwrap();
		let notices = queued.settle_bound_to(
			&doc,
			"item",
			&BTreeSet::from(["e".to_owned()]),
			BTreeMap::new(),
			"result",
		);
		assert_eq!(
			notices[0].messages,
			["result".into(), NoticeText::asked("host", "result")]
		);
		assert!(mixed.answer(&doc, "e", "ambiguous").is_err());
		mixed.answer_request(&doc, "e", "host", "ok").unwrap();
		assert!(mixed.held_by("e"));
		mixed.answer(&doc, "e", "done").unwrap();
		work.receive("e", Some("a".into()), Some("t".into()), "");
		assert!(work.answer(&doc, "e", "ambiguous").is_err());
		work.answer_request(&doc, "e", "host", "ok").unwrap();
		assert_eq!(work.held_requests("e")[0].request_id, None);
		work.answer(&doc, "e", "legacy").unwrap();
	}
	#[test]
	fn ask_split_preserves_request_id_waiting_holder_and_collects_all_answers() {
		let old_doc = make_doc(
			vec![agent("a"), agent("b")],
			&["a"],
			&["a"],
			vec![thread("ask-ab", &["a", "b"], &[("a", "b")], &[])],
		);
		let new_doc = make_doc(
			vec![agent("a"), agent("b"), agent("c"), agent("d")],
			&["a"],
			&["a"],
			vec![
				thread("ask-ab", &["a", "b"], &[("a", "b")], &[]),
				thread("ask-ac", &["a", "c"], &[("a", "c")], &[]),
				thread("ask-ad", &["a", "d"], &[("a", "d")], &[]),
			],
		);
		let mut work = Work::default();
		work.handoff(&old_doc, "root").unwrap();
		work.ask_request(&old_doc, "a", "ask-ab", "b", "review ch 3", "req-ch3")
			.unwrap();
		work.identify(1);
		let ask_piece_id = work
			.pieces()
			.into_iter()
			.find(|p| p.holder == "b")
			.unwrap()
			.id;

		let notices = work
			.migrate(
				&new_doc,
				&plan(
					"mig-ask-split",
					vec![mapping(
						vec![ask_piece_id.as_str()],
						vec![
							dest("c", "Check style", vec!["style"]),
							dest("d", "Check facts", vec!["facts"]),
						],
					)],
				),
			)
			.unwrap();
		assert_eq!(notices.len(), 2);
		assert!(
			notices
				.iter()
				.all(|n| n.messages[0].render().contains("\"req-ch3\""))
		);
		assert_eq!(work.waiting_for("a"), vec!["c", "d"]);

		// First answer buffers while `a` keeps waiting on `d`.
		let first_reply = work
			.answer_request(&new_doc, "c", "req-ch3", "style ok")
			.unwrap();
		assert!(first_reply.is_empty());
		assert_eq!(work.waiting_for("a"), vec!["d"]);

		// Second answer completes the Ask and delivers both answers to `a`.
		let second_reply = work
			.answer_request(&new_doc, "d", "req-ch3", "facts ok")
			.unwrap();
		assert_eq!(
			second_reply,
			vec![Notice {
				recipient: Some("a".into()),
				messages: vec![NoticeText::agent("style ok"), NoticeText::agent("facts ok")],
				pieces: Vec::new(),
			}]
		);
		assert!(work.waiting_for("a").is_empty());
	}

	#[test]
	fn retirement_unblocks_waiter_without_fabricating_completion() {
		let doc = make_doc(
			vec![agent("a"), agent("b")],
			&["a"],
			&["a"],
			vec![thread("ask-t", &["a", "b"], &[("a", "b")], &[])],
		);
		let mut work = Work::default();
		work.handoff(&doc, "root").unwrap();
		work.ask_request(&doc, "a", "ask-t", "b", "optional check", "req-opt")
			.unwrap();
		work.identify(1);
		let ask_id = work
			.pieces()
			.into_iter()
			.find(|p| p.holder == "b")
			.unwrap()
			.id;

		let mut retire_mapping = mapping(vec![ask_id.as_str()], vec![]);
		retire_mapping.retire_reason = Some("obsolete check".into());

		let notices = work
			.migrate(&doc, &plan("mig-retire", vec![retire_mapping]))
			.unwrap();
		assert!(work.waiting_for("a").is_empty());
		assert_eq!(work.pieces().len(), 1);
		assert_eq!(work.pieces()[0].holder, "a");
		assert_eq!(notices.len(), 1);
		assert_eq!(notices[0].recipient, Some("a".into()));
		assert!(render_texts(&notices[0].messages).contains("obsolete check"));

		// Retiring the ask must not record `req-opt` as answered evidence.
		assert!(
			work.pieces[0]
				.answered
				.as_ref()
				.is_some_and(BTreeSet::is_empty)
		);
	}

	#[test]
	fn refuses_stranding_cycles_bad_destinations_and_pinned_tasks_atomically() {
		// 1. Omitted piece stranded when holder leaves doc.
		let old_doc = make_doc(
			vec![agent("a"), agent("b")],
			&["a"],
			&["b"],
			vec![thread("ab", &["a", "b"], &[], &[("a", "b")])],
		);
		let missing_holder_doc = make_doc(vec![agent("b")], &["b"], &["b"], vec![]);
		let mut work = Work::default();
		work.handoff(&old_doc, "work").unwrap();
		work.identify(1);
		let snapshot = serde_json::to_value(&work).unwrap();
		let err = work
			.migrate(&missing_holder_doc, &plan("mig-strand", vec![]))
			.unwrap_err();
		assert!(err.contains("omits holder"));
		assert_eq!(serde_json::to_value(&work).unwrap(), snapshot);

		// 2. Destination Person is refused without mutation.
		let person_doc = make_doc(
			vec![agent("a"), person("p"), agent("b")],
			&["a"],
			&["b"],
			vec![
				thread("ab", &["a", "b"], &[], &[("a", "b")]),
				thread("ap", &["a", "p"], &[], &[]),
			],
		);
		let piece_id = work.pieces()[0].id.clone();
		let err = work
			.migrate(
				&person_doc,
				&plan(
					"mig-person",
					vec![mapping(
						vec![piece_id.as_str()],
						vec![dest("p", "handle", vec![])],
					)],
				),
			)
			.unwrap_err();
		assert!(err.contains("Person"));
		assert_eq!(serde_json::to_value(&work).unwrap(), snapshot);

		// 2b. Destination Node is refused at check time without mutation:
		//     a Node seat has no local Run to receive the handoff.
		let node_doc = make_doc(
			vec![
				agent("a"),
				json!({"id": "n", "node": "aidash://peer/brave-otter-k3m9q2xa", "why": "standard"}),
				agent("b"),
			],
			&["a"],
			&["b"],
			vec![
				thread("ab", &["a", "b"], &[], &[("a", "b")]),
				thread("an", &["a", "n"], &[("a", "n")], &[]),
			],
		);
		let err = work
			.migrate(
				&node_doc,
				&plan(
					"mig-node-destination",
					vec![mapping(
						vec![piece_id.as_str()],
						vec![dest("n", "handle remotely", vec![])],
					)],
				),
			)
			.unwrap_err();
		assert!(err.contains("is a Node"));
		assert_eq!(serde_json::to_value(&work).unwrap(), snapshot);

		let mut delegated = Work::default();
		delegated.handoff(&node_doc, "root").unwrap();
		delegated.ask(&node_doc, "a", "an", "n", "review").unwrap();
		delegated.identify(2);
		let piece = delegated
			.pieces()
			.into_iter()
			.find(|p| p.holder == "n")
			.unwrap()
			.id;
		let before = serde_json::to_value(&delegated).unwrap();
		let err = delegated
			.migrate(
				&node_doc,
				&plan(
					"keep-node",
					vec![mapping(
						vec![piece.as_str()],
						vec![dest("n", "continue review", vec![])],
					)],
				),
			)
			.unwrap_err();
		assert!(err.contains("is a Node"), "{err}");
		assert_eq!(serde_json::to_value(&delegated).unwrap(), before);

		// 3. Circular wait created by moving an Ask onto a waiting ancestor.
		let ask_doc = make_doc(
			vec![agent("a"), agent("b"), agent("c")],
			&["a"],
			&["a"],
			vec![
				thread("ab", &["a", "b"], &[("a", "b")], &[]),
				thread("bc", &["b", "c"], &[("b", "c")], &[]),
			],
		);
		let mut cycle_work = Work::default();
		cycle_work.handoff(&ask_doc, "root").unwrap();
		cycle_work.ask(&ask_doc, "a", "ab", "b", "q1").unwrap();
		cycle_work.ask(&ask_doc, "b", "bc", "c", "q2").unwrap();
		cycle_work.identify(2);
		let c_piece = cycle_work
			.pieces()
			.into_iter()
			.find(|p| p.holder == "c")
			.unwrap()
			.id;
		let cycle_snapshot = serde_json::to_value(&cycle_work).unwrap();
		let err = cycle_work
			.migrate(
				&ask_doc,
				&plan(
					"mig-cycle",
					vec![mapping(
						vec![c_piece.as_str()],
						vec![dest("a", "take q2", vec![])],
					)],
				),
			)
			.unwrap_err();
		assert!(err.contains("circular wait"));
		assert_eq!(serde_json::to_value(&cycle_work).unwrap(), cycle_snapshot);

		// 4. Pinned queue_item and node_task refuse unsafe move/split/retire,
		//    but allow continuing on the same holder.
		let mut pinned_work = Work::default();
		pinned_work.handoff(&old_doc, "queued").unwrap();
		pinned_work.bind_queue("a", "item-1").unwrap();
		pinned_work.identify(3);
		let pinned_id = pinned_work.pieces()[0].id.clone();
		let pinned_snapshot = serde_json::to_value(&pinned_work).unwrap();

		assert!(
			pinned_work
				.migrate(
					&old_doc,
					&plan(
						"mig-q-move",
						vec![mapping(
							vec![pinned_id.as_str()],
							vec![dest("b", "steal queue item", vec![])],
						)],
					),
				)
				.is_err()
		);
		assert_eq!(serde_json::to_value(&pinned_work).unwrap(), pinned_snapshot);

		let mut retire_q = mapping(vec![pinned_id.as_str()], vec![]);
		retire_q.retire_reason = Some("drop".into());
		assert!(
			pinned_work
				.migrate(&old_doc, &plan("mig-q-retire", vec![retire_q]))
				.is_err()
		);
		assert_eq!(serde_json::to_value(&pinned_work).unwrap(), pinned_snapshot);

		// Continuing pinned queue item on the same holder succeeds and keeps queue binding.
		assert!(
			pinned_work
				.migrate(
					&old_doc,
					&plan(
						"mig-q-keep",
						vec![mapping(
							vec![pinned_id.as_str()],
							vec![dest("a", "continue item-1", vec![])],
						)],
					),
				)
				.is_ok()
		);
		assert!(pinned_work.holds_item("a", "item-1"));

		let mut node_work = Work::default();
		node_work.handoff(&old_doc, "node").unwrap();
		node_work.bind_node("a", Uuid::new_v4(), None).unwrap();
		node_work.identify(4);
		let node_id = node_work.pieces()[0].id.clone();
		let node_snapshot = serde_json::to_value(&node_work).unwrap();
		assert!(
			node_work
				.migrate(
					&old_doc,
					&plan(
						"mig-node-move",
						vec![mapping(
							vec![node_id.as_str()],
							vec![dest("b", "move node task", vec![])],
						)],
					),
				)
				.is_err()
		);
		assert_eq!(serde_json::to_value(&node_work).unwrap(), node_snapshot);
	}

	#[test]
	fn buffered_answers_and_omitted_valid_work_survive_and_stranded_asker_refuses() {
		let doc = make_doc(
			vec![agent("a"), agent("b"), agent("c"), agent("d")],
			&["a"],
			&["a"],
			vec![
				thread("ask-ab", &["a", "b"], &[("a", "b")], &[]),
				thread("ask-ac", &["a", "c"], &[("a", "c")], &[]),
				thread("ask-ad", &["a", "d"], &[("a", "d")], &[]),
			],
		);
		let mut work = Work::default();
		work.handoff(&doc, "root").unwrap();
		work.ask_request(&doc, "a", "ask-ab", "b", "part 1", "req-1")
			.unwrap();
		work.identify(1);
		// A holder can have one outstanding Ask. Split its reply obligation
		// so one part can arrive while the asker still waits on the other.
		let source = work.pieces().into_iter().find(|p| p.holder == "b").unwrap();
		work.migrate(
			&doc,
			&plan(
				"split",
				vec![mapping(
					vec![&source.id],
					vec![dest("b", "part 1", vec![]), dest("c", "part 2", vec![])],
				)],
			),
		)
		.unwrap();

		// `b` answers first; answer is buffered while `a` waits on `c`.
		assert!(
			work.answer_request(&doc, "b", "req-1", "ans-1")
				.unwrap()
				.is_empty()
		);

		// Empty mappings succeed when all omitted work remains valid in `doc`.
		assert!(
			work.migrate(&doc, &plan("mig-noop", vec![]))
				.unwrap()
				.is_empty()
		);

		let c_id = work
			.pieces()
			.into_iter()
			.find(|p| p.holder == "c")
			.unwrap()
			.id;

		// Removing asker `a` strands the outstanding Ask and is refused atomically.
		let no_asker_doc = make_doc(
			vec![agent("c"), agent("d")],
			&["c"],
			&["d"],
			vec![thread("cd", &["c", "d"], &[], &[("c", "d")])],
		);
		let snap = serde_json::to_value(&work).unwrap();
		assert!(
			work.migrate(&no_asker_doc, &plan("mig-no-asker", vec![]))
				.is_err()
		);
		assert_eq!(serde_json::to_value(&work).unwrap(), snap);

		// Move `c`'s part of the pending Ask (`req-1`) to `d`; `d`'s answer delivers both `ans-1` and `ans-2`.
		let handoff_notices = work
			.migrate(
				&doc,
				&plan(
					"mig-move-ask",
					vec![mapping(
						vec![c_id.as_str()],
						vec![dest("d", "Finish part 2", vec![])],
					)],
				),
			)
			.unwrap();
		assert_eq!(
			handoff_notices,
			vec![Notice {
				recipient: Some("d".into()),
				messages: vec![NoticeText::Work {
					aidash: vec![
						crate::agent_result::HostNotice::Team(TeamNotice::AskRequest {
							request_id: "req-1".into(),
						}),
						crate::agent_result::HostNotice::Team(TeamNotice::MigrationHandoff {
							migration: "mig-move-ask".into(),
							units: Vec::new(),
						}),
					],
					words: vec![crate::agent_result::Said {
						exchange: None,
						producers: Vec::new(),
						by: crate::agent_result::Writer::Unrecorded,
						text: "Finish part 2".into(),
					}],
				}],
				pieces: Vec::new(),
			}]
		);
		let final_notices = work.answer_request(&doc, "d", "req-1", "ans-2").unwrap();
		assert_eq!(
			final_notices,
			vec![Notice {
				recipient: Some("a".into()),
				messages: vec![NoticeText::agent("ans-1"), NoticeText::agent("ans-2")],
				pieces: Vec::new(),
			}]
		);
		assert!(work.waiting_for("a").is_empty());
	}
}
