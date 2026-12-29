//! Assemble bounded, attributed Item Judge evidence packets (ADR 0211).

use aidash_domain::{
	goal::evidence::{CommandResult, Evidence, OUTPUT_EDGE_BYTES, PublishAttempt},
	registry::rules::digest as domain_digest,
	topology::EvidenceRequirement,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::{
	cmp::Reverse,
	collections::{BTreeMap, BTreeSet, VecDeque},
};
use uuid::Uuid;

/// Host observation and operation ID per requirement in a single Run.
type CommandOrder = Vec<Option<(DateTime<Utc>, Uuid)>>;

const DELIVERABLE_LIST_LIMIT: usize = 100;
const DELIVERABLE_BLOCK_BYTES: usize = 16 * 1024;
const MAX_COMMAND_OUTPUTS: usize = 8;
const MAX_PUBLISH_FAILURE_MESSAGE_CHARS: usize = 300;
const DELIVERABLE_KEYS: [&str; 6] = [
	"drive_files",
	"failed_publishes",
	"completion_attachments",
	"outside_versions",
	"changed_paths",
	"drive_text_coverage",
];

/// Bounded evidence packet assembled from per-participant Item Task records.
#[derive(Debug, Clone)]
pub(super) struct Packet {
	pub(super) deliverable: Value,
	pub(super) commands: Value,
	pub(super) checks: Vec<Value>,
	pub(super) ambiguous: bool,
	pub(super) omitted: usize,
	pub(super) digest: String,
}

#[derive(Clone, Copy)]
struct CommandCandidate<'a> {
	rec_idx: usize,
	participant: &'a str,
	result: &'a CommandResult,
	order: Option<(DateTime<Utc>, Uuid)>,
}

struct WinningCommand<'a> {
	rec_idx: usize,
	first_cmd_idx: usize,
	participant: &'a str,
	expected: String,
	result: &'a CommandResult,
	order: Option<(DateTime<Utc>, Uuid)>,
}

/// Assemble an ADR 0211 judge evidence packet across all participant records.
///
/// `records` pairs each participant name with its `Evidence`. Within each record,
/// `Evidence.commands` and the corresponding `order` slice are aligned by index
/// across ONLY the `Command` variants in `requirements` (including duplicates).
pub(super) fn assemble(
	records: &[(String, Evidence)],
	requirements: &[EvidenceRequirement],
	order: &[CommandOrder],
) -> crate::Result<Packet> {
	let digest = compute_full_digest(records, requirements, order)?;

	let mut checks = Vec::new();

	evaluate_publishes(records, &mut checks);

	let (commands, omitted_commands, ambiguous) =
		evaluate_commands(records, requirements, order, &mut checks)?;

	let (deliverable, omitted_deliverables) = build_fair_deliverable(records)?;

	Ok(Packet {
		deliverable,
		commands,
		checks,
		ambiguous,
		omitted: omitted_deliverables + omitted_commands,
		digest,
	})
}

fn compute_full_digest(
	records: &[(String, Evidence)],
	requirements: &[EvidenceRequirement],
	order: &[CommandOrder],
) -> crate::Result<String> {
	let full_records: Vec<Value> = records
		.iter()
		.enumerate()
		.map(
			|(rec_idx, (participant, evidence))| -> crate::Result<Value> {
				let commands: Vec<Value> = evidence
					.commands
					.iter()
					.enumerate()
					.map(|(cmd_idx, (span, result))| {
						let ord = order
							.get(rec_idx)
							.and_then(|entries| entries.get(cmd_idx))
							.copied()
							.flatten();
						json!({
							"span": span,
							"result": result,
							"order": ord,
						})
					})
					.collect();
				let mut entry = serde_json::Map::new();
				entry.insert("participant".into(), json!(participant));
				entry.insert("files".into(), serde_json::to_value(&evidence.files)?);
				entry.insert(
					"publishes".into(),
					serde_json::to_value(&evidence.publishes)?,
				);
				entry.insert(
					"attachments".into(),
					serde_json::to_value(&evidence.attachments)?,
				);
				entry.insert(
					"outside_versions".into(),
					serde_json::to_value(&evidence.outside_versions)?,
				);
				entry.insert("commands".into(), serde_json::to_value(commands)?);
				// Preserve pre-upgrade packet digests when no Task Layer diff was observed.
				if !evidence.changed_paths.is_empty()
					|| evidence.omitted_changed_paths > 0
					|| !evidence.changed_path_digests.is_empty()
				{
					entry.insert(
						"changed_paths".into(),
						serde_json::to_value(&evidence.changed_paths)?,
					);
					entry.insert(
						"omitted_changed_paths".into(),
						json!(evidence.omitted_changed_paths),
					);
					if !evidence.changed_path_digests.is_empty() {
						entry.insert(
							"changed_path_digests".into(),
							serde_json::to_value(&evidence.changed_path_digests)?,
						);
					}
				}
				if !evidence.drive_text_coverage.is_empty() {
					entry.insert(
						"drive_text_coverage".into(),
						serde_json::to_value(&evidence.drive_text_coverage)?,
					);
				}
				Ok(serde_json::Value::Object(entry))
			},
		)
		.collect::<crate::Result<Vec<_>>>()?;

	Ok(domain_digest(&json!({
		"records": full_records,
		"requirements": requirements,
	})))
}

fn evaluate_publishes(records: &[(String, Evidence)], checks: &mut Vec<Value>) {
	// Track the latest attempt per destination across all participant records.
	// On identical timestamps, treat a failure as newer than a simultaneous
	// success so a concurrent failure cannot be masked.
	struct LatestPublish<'a> {
		rec_idx: usize,
		attempt_idx: usize,
		participant: &'a str,
		attempt: &'a PublishAttempt,
	}

	let mut by_destination: BTreeMap<&str, LatestPublish<'_>> = BTreeMap::new();
	for (rec_idx, (participant, evidence)) in records.iter().enumerate() {
		for (attempt_idx, attempt) in evidence.publishes.iter().enumerate() {
			let candidate = LatestPublish {
				rec_idx,
				attempt_idx,
				participant,
				attempt,
			};
			let replace = match by_destination.get(attempt.destination.as_str()) {
				None => true,
				Some(current) => {
					(
						candidate.attempt.at,
						candidate.attempt.failure.is_some(),
						Reverse(candidate.rec_idx),
						Reverse(candidate.attempt_idx),
					) > (
						current.attempt.at,
						current.attempt.failure.is_some(),
						Reverse(current.rec_idx),
						Reverse(current.attempt_idx),
					)
				}
			};
			if replace {
				by_destination.insert(attempt.destination.as_str(), candidate);
			}
		}
	}

	for (destination, latest) in by_destination {
		if let Some(failure) = &latest.attempt.failure {
			checks.push(json!({
				"kind": "publish",
				"destination": destination,
				"participant": latest.participant,
				"status": "failed",
				"code": failure.code,
			}));
		} else {
			checks.push(json!({
				"kind": "publish",
				"destination": destination,
				"participant": latest.participant,
				"status": "passed",
			}));
		}
	}
}

fn evaluate_commands(
	records: &[(String, Evidence)],
	requirements: &[EvidenceRequirement],
	order: &[CommandOrder],
	checks: &mut Vec<Value>,
) -> crate::Result<(Value, usize, bool)> {
	let command_reqs: Vec<(&str, Option<&str>)> = requirements
		.iter()
		.filter_map(|req| match req {
			EvidenceRequirement::Command {
				command,
				participant,
			} => Some((command.as_str(), participant.as_deref())),
			_ => None,
		})
		.collect();

	if command_reqs.is_empty() {
		// Preserve bounded advisory shell observations independently of retired
		// mandatory Command requirements (ADR 0274), without emitting gating checks.
		let mut observed = Vec::new();
		for (rec_idx, (participant, evidence)) in records.iter().enumerate() {
			for (cmd_idx, (span, result)) in evidence.commands.iter().enumerate() {
				let Some(result) = result else {
					continue;
				};
				let ord = order
					.get(rec_idx)
					.and_then(|entries| entries.get(cmd_idx))
					.copied()
					.flatten();
				observed.push(WinningCommand {
					rec_idx,
					first_cmd_idx: cmd_idx,
					participant,
					expected: span.clone(),
					result,
					order: ord,
				});
			}
		}
		observed.sort_by(|a, b| match (a.order, b.order) {
			(Some((ts_a, _)), Some((ts_b, _))) => ts_b
				.cmp(&ts_a)
				.then_with(|| a.first_cmd_idx.cmp(&b.first_cmd_idx))
				.then_with(|| a.rec_idx.cmp(&b.rec_idx)),
			(Some(_), None) => std::cmp::Ordering::Less,
			(None, Some(_)) => std::cmp::Ordering::Greater,
			(None, None) => a
				.first_cmd_idx
				.cmp(&b.first_cmd_idx)
				.then_with(|| a.rec_idx.cmp(&b.rec_idx)),
		});
		let omitted_commands = observed.len().saturating_sub(MAX_COMMAND_OUTPUTS);
		let mut serialized_commands = Vec::with_capacity(observed.len().min(MAX_COMMAND_OUTPUTS));
		for entry in observed.into_iter().take(MAX_COMMAND_OUTPUTS) {
			serialized_commands.push(serialize_command_result(
				entry.participant,
				&entry.expected,
				entry.result,
			)?);
		}
		return Ok((Value::Array(serialized_commands), omitted_commands, false));
	}

	let mut ambiguous = false;
	let mut winners: Vec<WinningCommand<'_>> = Vec::new();
	let mut seen_winners = BTreeSet::new();

	for (cmd_idx, (req_cmd, req_participant)) in command_reqs.into_iter().enumerate() {
		let expected = req_cmd.trim();
		let mut candidates = Vec::new();

		for (rec_idx, (participant, evidence)) in records.iter().enumerate() {
			if req_participant.is_some_and(|target| participant != target) {
				continue;
			}
			let Some((_, Some(result))) = evidence.commands.get(cmd_idx) else {
				continue;
			};
			if result.command.trim() != expected {
				continue;
			}
			let ord = order
				.get(rec_idx)
				.and_then(|entries| entries.get(cmd_idx))
				.copied()
				.flatten();
			candidates.push(CommandCandidate {
				rec_idx,
				participant,
				result,
				order: ord,
			});
		}

		if candidates.is_empty() {
			let mut check = json!({
				"kind": "command",
				"command": expected,
				"status": "missing",
			});
			if let Some(target) = req_participant {
				check["participant"] = json!(target);
			}
			checks.push(check);
			continue;
		}

		let Some(winner) = select_newest_candidate(&candidates) else {
			ambiguous = true;
			let participants: Vec<&str> = candidates.iter().map(|c| c.participant).collect();
			let mut check = json!({
				"kind": "command",
				"command": expected,
				"participants": participants,
				"status": "ambiguous",
			});
			if let Some(target) = req_participant {
				check["required_participant"] = json!(target);
			}
			checks.push(check);
			continue;
		};

		match winner.result.exit_code {
			Some(0) => {
				let mut check = json!({
					"kind": "command",
					"command": expected,
					"participant": winner.participant,
					"status": "passed",
					"exit_code": 0,
				});
				if let Some(target) = req_participant {
					check["required_participant"] = json!(target);
				}
				checks.push(check);
			}
			Some(code) => {
				let mut check = json!({
					"kind": "command",
					"command": expected,
					"participant": winner.participant,
					"status": "failed",
					"exit_code": code,
				});
				if let Some(target) = req_participant {
					check["required_participant"] = json!(target);
				}
				checks.push(check);
			}
			None => {
				let mut check = json!({
					"kind": "command",
					"command": expected,
					"participant": winner.participant,
					"status": "unconfirmed",
				});
				if let Some(target) = req_participant {
					check["required_participant"] = json!(target);
				}
				checks.push(check);
			}
		}

		if seen_winners.insert((winner.rec_idx, expected.to_owned())) {
			winners.push(WinningCommand {
				rec_idx: winner.rec_idx,
				first_cmd_idx: cmd_idx,
				participant: winner.participant,
				expected: expected.to_owned(),
				result: winner.result,
				order: winner.order,
			});
		}
	}

	winners.sort_by(|a, b| match (a.order, b.order) {
		(Some((ts_a, _)), Some((ts_b, _))) => ts_b
			.cmp(&ts_a)
			.then_with(|| a.first_cmd_idx.cmp(&b.first_cmd_idx))
			.then_with(|| a.rec_idx.cmp(&b.rec_idx)),
		(Some(_), None) => std::cmp::Ordering::Less,
		(None, Some(_)) => std::cmp::Ordering::Greater,
		(None, None) => a
			.first_cmd_idx
			.cmp(&b.first_cmd_idx)
			.then_with(|| a.rec_idx.cmp(&b.rec_idx)),
	});

	let omitted_commands = winners.len().saturating_sub(MAX_COMMAND_OUTPUTS);
	let mut serialized_commands = Vec::with_capacity(winners.len().min(MAX_COMMAND_OUTPUTS));
	for winner in winners.into_iter().take(MAX_COMMAND_OUTPUTS) {
		serialized_commands.push(serialize_command_result(
			winner.participant,
			&winner.expected,
			winner.result,
		)?);
	}

	Ok((
		Value::Array(serialized_commands),
		omitted_commands,
		ambiguous,
	))
}

fn select_newest_candidate<'a>(
	candidates: &[CommandCandidate<'a>],
) -> Option<CommandCandidate<'a>> {
	if candidates.len() == 1 {
		return Some(candidates[0]);
	}
	// Multiple runs ran this command: every candidate needs a host timestamp and
	// the maximum timestamp must belong to a single run.
	let mut max_ts: Option<DateTime<Utc>> = None;
	let mut max_count = 0usize;
	let mut best = None;

	for &candidate in candidates {
		let (ts, _) = candidate.order?;
		if max_ts.is_none_or(|cur| ts > cur) {
			max_ts = Some(ts);
			max_count = 1;
			best = Some(candidate);
		} else if max_ts == Some(ts) {
			max_count += 1;
		}
	}

	if max_count == 1 { best } else { None }
}

fn serialize_command_result(
	participant: &str,
	expected_command: &str,
	result: &CommandResult,
) -> crate::Result<Value> {
	let command = if result.command.trim().is_empty() {
		expected_command.to_owned()
	} else {
		result.command.clone()
	};
	let mut value = if result.output.len() > 2 * OUTPUT_EDGE_BYTES {
		let mut capped = CommandResult::new(command, result.exit_code, &result.output);
		capped.runner_output_incomplete = result.runner_output_incomplete;
		serde_json::to_value(capped)?
	} else {
		let capped = CommandResult {
			command,
			exit_code: result.exit_code,
			output: result.output.clone(),
			cut_after_bytes: result.cut_after_bytes,
			runner_output_incomplete: result.runner_output_incomplete,
		};
		serde_json::to_value(capped)?
	};
	if let Some(map) = value.as_object_mut() {
		map.insert("participant".to_owned(), json!(participant));
	}
	Ok(value)
}

fn build_fair_deliverable(records: &[(String, Evidence)]) -> crate::Result<(Value, usize)> {
	// Group queues by distinct participant name in first-seen order so a
	// participant cannot multiply its share by appearing in multiple records.
	let mut participant_index: BTreeMap<&str, usize> = BTreeMap::new();
	let mut queues: Vec<[VecDeque<Value>; 6]> = Vec::new();
	let mut total_per_list = [0usize; 6];

	for (participant, evidence) in records {
		let p_idx = match participant_index.get(participant.as_str()) {
			Some(&idx) => idx,
			None => {
				let idx = queues.len();
				participant_index.insert(participant.as_str(), idx);
				queues.push([
					VecDeque::new(),
					VecDeque::new(),
					VecDeque::new(),
					VecDeque::new(),
					VecDeque::new(),
					VecDeque::new(),
				]);
				idx
			}
		};

		for file in &evidence.files {
			let mut entry = serde_json::to_value(file)?;
			attach_participant(&mut entry, participant);
			queues[p_idx][0].push_back(entry);
			total_per_list[0] += 1;
		}

		let mut failed_publishes: Vec<&PublishAttempt> = evidence
			.publishes
			.iter()
			.filter(|attempt| attempt.failure.is_some())
			.collect();
		failed_publishes.sort_by_key(|attempt| Reverse(attempt.at));
		for attempt in failed_publishes {
			let Some(failure) = attempt.failure.as_ref() else {
				continue;
			};
			let message: String = failure
				.message
				.chars()
				.take(MAX_PUBLISH_FAILURE_MESSAGE_CHARS)
				.collect();
			queues[p_idx][1].push_back(json!({
				"participant": participant,
				"destination": attempt.destination,
				"code": failure.code,
				"message": message,
			}));
			total_per_list[1] += 1;
		}

		for attachment in &evidence.attachments {
			let mut entry = serde_json::to_value(attachment)?;
			attach_participant(&mut entry, participant);
			queues[p_idx][2].push_back(entry);
			total_per_list[2] += 1;
		}

		for outside in &evidence.outside_versions {
			let mut entry = serde_json::to_value(outside)?;
			attach_participant(&mut entry, participant);
			queues[p_idx][3].push_back(entry);
			total_per_list[3] += 1;
		}

		for changed in &evidence.changed_paths {
			let mut entry = serde_json::to_value(changed)?;
			attach_participant(&mut entry, participant);
			queues[p_idx][4].push_back(entry);
			total_per_list[4] += 1;
		}
		total_per_list[4] += evidence.omitted_changed_paths;

		for coverage in &evidence.drive_text_coverage {
			let mut entry = serde_json::to_value(coverage)?;
			attach_participant(&mut entry, participant);
			queues[p_idx][5].push_back(entry);
			total_per_list[5] += 1;
		}
	}

	let total_entries: usize = total_per_list.iter().sum();
	let mut block = json!({
		"drive_files": [],
		"failed_publishes": [],
		"completion_attachments": [],
		"outside_versions": [],
		"changed_paths": [],
		"drive_text_coverage": [],
		"shortened": true,
		"and_more": format!("and {total_entries} more"),
		"omitted_counts": {
			"total": total_entries,
			"drive_files": total_per_list[0],
			"failed_publishes": total_per_list[1],
			"completion_attachments": total_per_list[2],
			"outside_versions": total_per_list[3],
			"changed_paths": total_per_list[4],
			"drive_text_coverage": total_per_list[5],
		},
	});

	let mut blocked = vec![[false; 6]; queues.len()];
	let mut included_per_list = [0usize; 6];

	loop {
		let mut progressed = false;
		for p_idx in 0..queues.len() {
			for list_idx in 0..6 {
				if blocked[p_idx][list_idx] || included_per_list[list_idx] >= DELIVERABLE_LIST_LIMIT
				{
					continue;
				}
				let Some(entry) = queues[p_idx][list_idx].pop_front() else {
					continue;
				};
				let key = DELIVERABLE_KEYS[list_idx];
				if let Some(list) = block[key].as_array_mut() {
					list.push(entry);
				}
				if serde_json::to_vec(&block)?.len() > DELIVERABLE_BLOCK_BYTES {
					if let Some(list) = block[key].as_array_mut() {
						list.pop();
					}
					blocked[p_idx][list_idx] = true;
					continue;
				}
				included_per_list[list_idx] += 1;
				progressed = true;
			}
		}
		if !progressed {
			break;
		}
	}

	let included_total: usize = included_per_list.iter().sum();
	let omitted_total = total_entries.saturating_sub(included_total);
	if omitted_total == 0 {
		if let Some(map) = block.as_object_mut() {
			map.remove("shortened");
			map.remove("and_more");
			map.remove("omitted_counts");
		}
	} else {
		block["and_more"] = json!(format!("and {omitted_total} more"));
		block["omitted_counts"] = json!({
			"total": omitted_total,
			"drive_files": total_per_list[0].saturating_sub(included_per_list[0]),
			"failed_publishes": total_per_list[1].saturating_sub(included_per_list[1]),
			"completion_attachments": total_per_list[2].saturating_sub(included_per_list[2]),
			"outside_versions": total_per_list[3].saturating_sub(included_per_list[3]),
			"changed_paths": total_per_list[4].saturating_sub(included_per_list[4]),
			"drive_text_coverage": total_per_list[5].saturating_sub(included_per_list[5]),
		});
	}

	Ok((block, omitted_total))
}

fn attach_participant(value: &mut Value, participant: &str) {
	if let Some(map) = value.as_object_mut() {
		map.insert("participant".to_owned(), json!(participant));
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::{
		deliverable::OutsideVersion,
		goal::evidence::{Attachment, PublishFailure, PublishedFile},
	};
	use chrono::TimeZone;

	fn ts(secs: i64) -> DateTime<Utc> {
		Utc.timestamp_opt(1_700_000_000 + secs, 0)
			.single()
			.expect("valid timestamp")
	}

	fn cmd_req(command: &str, participant: Option<&str>) -> EvidenceRequirement {
		EvidenceRequirement::Command {
			command: command.to_owned(),
			participant: participant.map(str::to_owned),
		}
	}

	#[test]
	fn command_alignment_ignores_non_command_requirements_and_checks_newest_host_order() {
		// Arrange: non-Command requirements are interspersed with Command requirements,
		// and reader succeeds early while reviewer fails later for an unqualified command.
		let requirements = vec![
			EvidenceRequirement::File {
				path: "out.txt".into(),
				participant: Some("reader".into()),
			},
			cmd_req("  cargo test  ", None),
			EvidenceRequirement::Handoff {
				from: "reader".into(),
				to: "reviewer".into(),
				operation: aidash_domain::topology::HandoffOperation::Pass,
			},
			cmd_req("cargo test", Some("reader")),
		];
		let reader_ev = Evidence {
			commands: vec![
				(
					"cargo test".into(),
					Some(CommandResult::new("cargo test".into(), Some(0), "ok")),
				),
				(
					"cargo test".into(),
					Some(CommandResult::new("cargo test".into(), Some(0), "ok")),
				),
			],
			..Default::default()
		};
		let reviewer_ev = Evidence {
			commands: vec![
				(
					"cargo test".into(),
					Some(CommandResult::new(
						"cargo test".into(),
						Some(1),
						"CONFIDENTIAL_RAW_FAIL_LINE",
					)),
				),
				("cargo test".into(), None),
			],
			..Default::default()
		};
		let records = vec![
			("reader".to_owned(), reader_ev),
			("reviewer".to_owned(), reviewer_ev),
		];
		let order = vec![
			vec![
				Some((ts(10), Uuid::new_v4())),
				Some((ts(10), Uuid::new_v4())),
			],
			vec![Some((ts(20), Uuid::new_v4())), None],
		];

		// Act
		let packet = assemble(&records, &requirements, &order).expect("assemble packet");

		// Assert: unqualified command failed due to reviewer's newer call;
		// reader-specific command still passed; raw output never leaks into checks (ADR 0274: advisory only).
		assert!(!packet.ambiguous);
		assert_eq!(packet.checks.len(), 2);
		assert_eq!(packet.checks[0]["status"], "failed");
		assert_eq!(packet.checks[0]["participant"], "reviewer");
		assert_eq!(packet.checks[1]["status"], "passed");
		assert_eq!(packet.checks[1]["participant"], "reader");
		assert!(
			!json!(&packet.checks)
				.to_string()
				.contains("CONFIDENTIAL_RAW_FAIL_LINE")
		);
	}

	#[test]
	fn tied_or_missing_host_order_across_runs_marks_ambiguous_without_failure() {
		// Arrange: two eligible runs executed the same command at the exact same server time.
		let requirements = vec![cmd_req("cargo check", None)];
		let ev_a = Evidence {
			commands: vec![(
				"cargo check".into(),
				Some(CommandResult::new("cargo check".into(), Some(0), "a")),
			)],
			..Default::default()
		};
		let ev_b = Evidence {
			commands: vec![(
				"cargo check".into(),
				Some(CommandResult::new("cargo check".into(), Some(0), "b")),
			)],
			..Default::default()
		};
		let records = vec![("reader".to_owned(), ev_a), ("reviewer".to_owned(), ev_b)];
		let order = vec![
			vec![Some((ts(50), Uuid::new_v4()))],
			vec![Some((ts(50), Uuid::new_v4()))],
		];

		// Act
		let packet = assemble(&records, &requirements, &order).expect("assemble packet");

		// Assert: ambiguous observation, not a mechanical failure.
		assert!(packet.ambiguous);
		assert_eq!(packet.checks.len(), 1);
		assert_eq!(packet.checks[0]["status"], "ambiguous");
		assert_eq!(packet.commands.as_array().expect("commands array").len(), 0);

		// Also ambiguous when one run lacks host order (`None`).
		let missing_order = vec![vec![Some((ts(50), Uuid::new_v4()))], vec![None]];
		let packet_missing =
			assemble(&records, &requirements, &missing_order).expect("assemble packet");
		assert!(packet_missing.ambiguous);
	}

	#[test]
	fn checks_all_commands_including_ninth_while_capping_and_deduplicating_outputs() {
		// The ninth newest command fails outside the eight visible output slots.
		let mut requirements = Vec::new();
		let mut commands = Vec::new();
		let mut ord = Vec::new();
		for idx in 0..10 {
			let cmd = format!("cmd-{idx}");
			requirements.push(cmd_req(&cmd, None));
			let exit_code = if idx == 1 { Some(2) } else { Some(0) };
			commands.push((
				cmd.clone(),
				Some(CommandResult::new(cmd, exit_code, &format!("out-{idx}"))),
			));
			ord.push(Some((ts(idx as i64 * 10), Uuid::new_v4())));
		}
		// The same command also has a participant-specific requirement.
		requirements.push(cmd_req("cmd-9", Some("reader")));
		commands.push((
			"cmd-9".into(),
			Some(CommandResult::new("cmd-9".into(), Some(0), "out-9")),
		));
		ord.push(Some((ts(90), Uuid::new_v4())));

		let records = vec![(
			"reader".to_owned(),
			Evidence {
				commands,
				..Default::default()
			},
		)];

		// Act
		let packet = assemble(&records, &requirements, &[ord]).expect("assemble packet");

		// Assert: all 11 command checks recorded advisably; failing cmd-1 visible in checks
		// even though omitted from the 8 newest outputs; duplicate cmd-9 appears only once.
		assert_eq!(packet.checks.len(), 11);
		assert_eq!(packet.checks[1]["status"], "failed");
		assert_eq!(packet.checks[1]["command"], "cmd-1");
		let included = packet.commands.as_array().expect("commands array");
		assert_eq!(included.len(), 8);
		assert_eq!(included[0]["command"], "cmd-9");
		assert_eq!(included[7]["command"], "cmd-2");
		assert_eq!(
			included
				.iter()
				.filter(|entry| entry["command"] == "cmd-9")
				.count(),
			1
		);
		assert_eq!(packet.omitted, 2);
	}

	#[test]
	fn unresolved_publishes_check_all_destinations_and_records_without_confidential_text() {
		// Arrange: reader fails destination A and destination B; reviewer later succeeds only A.
		let records = vec![
			(
				"reader".to_owned(),
				Evidence {
					publishes: vec![
						PublishAttempt {
							destination: "reports/a.md".into(),
							at: ts(10),
							failure: Some(PublishFailure {
								code: "conflict".into(),
								message: "SECRET_BODY_A".into(),
							}),
						},
						PublishAttempt {
							destination: "reports/b.md".into(),
							at: ts(15),
							failure: Some(PublishFailure {
								code: "denied".into(),
								message: "SECRET_BODY_B".into(),
							}),
						},
					],
					..Default::default()
				},
			),
			(
				"reviewer".to_owned(),
				Evidence {
					publishes: vec![PublishAttempt {
						destination: "reports/a.md".into(),
						at: ts(30),
						failure: None,
					}],
					..Default::default()
				},
			),
		];

		// Act
		let packet = assemble(&records, &[], &[]).expect("assemble packet");

		// Assert: destination A resolved by reviewer's later success; destination B remains failed
		// attributed to reader, with no confidential failure message in checks (ADR 0274: advisory).
		assert_eq!(packet.checks.len(), 2);
		assert_eq!(packet.checks[0]["status"], "passed");
		assert_eq!(packet.checks[1]["status"], "failed");
		assert_eq!(packet.checks[1]["destination"], "reports/b.md");
		assert_eq!(packet.checks[1]["code"], "denied");
		assert!(!json!(&packet.checks).to_string().contains("SECRET_BODY"));
	}

	#[test]
	fn deliverable_distributes_space_fairly_bounds_size_and_digests_omitted_records() {
		// Arrange: reader has 120 large drive files; reviewer has 2 small files and 1 outside version.
		let reader_files: Vec<PublishedFile> = (0..120)
			.map(|i| PublishedFile {
				path: format!("reader/{i:03}/{}", "x".repeat(256)),
				bytes: 256,
				version: i,
				digest: format!("{i:012}"),
			})
			.collect();
		let reviewer_files = vec![
			PublishedFile {
				path: "reviewer/summary.md".into(),
				bytes: 42,
				version: 1,
				digest: "abcdef012345".into(),
			},
			PublishedFile {
				path: "reviewer/notes.md".into(),
				bytes: 24,
				version: 2,
				digest: "123456abcdef".into(),
			},
		];
		let mut records = vec![
			(
				"reader".to_owned(),
				Evidence {
					files: reader_files,
					..Default::default()
				},
			),
			(
				"reviewer".to_owned(),
				Evidence {
					files: reviewer_files,
					attachments: vec![Attachment {
						name: "diff.txt".into(),
						bytes: 100,
					}],
					outside_versions: vec![OutsideVersion {
						system: "git".into(),
						item: "repo".into(),
						version: "v1".into(),
						url: None,
					}],
					..Default::default()
				},
			),
		];

		// Act
		let packet_a = assemble(&records, &[], &[]).expect("assemble packet");

		// Assert: total serialized deliverable fits 16 KiB, reviewer is not starved by reader,
		// and omitted count reflects total minus included.
		let serialized = serde_json::to_vec(&packet_a.deliverable).expect("serialize deliverable");
		assert!(serialized.len() <= DELIVERABLE_BLOCK_BYTES);
		let files = packet_a.deliverable["drive_files"]
			.as_array()
			.expect("drive_files array");
		assert!(files.len() < 100);
		assert_eq!(
			files
				.iter()
				.filter(|entry| entry["participant"] == "reviewer")
				.count(),
			2
		);
		assert_eq!(
			packet_a.deliverable["completion_attachments"]
				.as_array()
				.expect("attachments")
				.len(),
			1
		);
		assert_eq!(
			packet_a.deliverable["outside_versions"]
				.as_array()
				.expect("outside_versions")
				.len(),
			1
		);
		assert_eq!(packet_a.deliverable["shortened"], true);
		assert_eq!(packet_a.omitted, 124 - (files.len() + 2));
		assert_eq!(
			packet_a.deliverable["omitted_counts"]["total"],
			packet_a.omitted
		);
		assert!(packet_a.digest.starts_with("sha256:"));

		// Mutating an omitted record (reader's 119th file) must change the full-evidence digest.
		records[0].1.files[119].bytes = 999;
		let packet_b = assemble(&records, &[], &[]).expect("assemble packet after omitted edit");
		assert_ne!(packet_a.digest, packet_b.digest);
	}

	#[test]
	fn command_output_truncates_edges_while_digest_hashes_untruncated_evidence() {
		// Arrange: two runs tie at t=10, third run breaks the tie at t=20 with >16 KiB output.
		let requirements = vec![cmd_req("cargo test --all", None)];
		let head = "H".repeat(OUTPUT_EDGE_BYTES);
		let tail = "T".repeat(OUTPUT_EDGE_BYTES);
		let long_output_a = format!("{head}MIDDLE_SECRET_A{tail}");
		let long_output_b = format!("{head}MIDDLE_SECRET_B{tail}");

		let make_ev = |output: &str| Evidence {
			commands: vec![(
				"cargo test --all".into(),
				Some(CommandResult {
					command: "cargo test --all".into(),
					exit_code: Some(0),
					output: output.to_owned(),
					cut_after_bytes: None,
					runner_output_incomplete: false,
				}),
			)],
			..Default::default()
		};

		let records_a = vec![
			("reader".to_owned(), make_ev("early-1")),
			("reviewer".to_owned(), make_ev("early-2")),
			("verifier".to_owned(), make_ev(&long_output_a)),
		];
		let records_b = vec![
			("reader".to_owned(), make_ev("early-1")),
			("reviewer".to_owned(), make_ev("early-2")),
			("verifier".to_owned(), make_ev(&long_output_b)),
		];
		let order = vec![
			vec![Some((ts(10), Uuid::new_v4()))],
			vec![Some((ts(10), Uuid::new_v4()))],
			vec![Some((ts(20), Uuid::new_v4()))],
		];

		// Act
		let packet_a = assemble(&records_a, &requirements, &order).expect("assemble packet a");
		let packet_b = assemble(&records_b, &requirements, &order).expect("assemble packet b");

		// Assert: strictly newer verifier resolves earlier tie; output is bounded to 16 KiB with
		// cut_after_bytes set; full untruncated output still changes the digest.
		assert!(!packet_a.ambiguous);
		let cmds = packet_a.commands.as_array().expect("commands array");
		assert_eq!(cmds.len(), 1);
		assert_eq!(cmds[0]["participant"], "verifier");
		assert_eq!(cmds[0]["cut_after_bytes"], OUTPUT_EDGE_BYTES);
		assert_eq!(
			cmds[0]["output"].as_str().expect("output string"),
			format!("{head}{tail}")
		);
		assert_ne!(packet_a.digest, packet_b.digest);
	}

	#[test]
	fn changed_paths_bound_to_16kib_and_mutate_full_digest() {
		let make_changed = |delta: i64| Evidence {
			changed_paths: (0..110)
				.map(|i| aidash_domain::goal::evidence::ChangedPath {
					path: format!("src/long/path/segment_{i}/mod.rs"),
					change: aidash_domain::goal::evidence::PathChangeKind::Modified,
					added_lines: None,
					deleted_lines: None,
					byte_delta: Some(delta),
				})
				.collect(),
			omitted_changed_paths: 3,
			..Default::default()
		};
		let records_a = vec![("worker".to_owned(), make_changed(10))];
		let records_b = vec![("worker".to_owned(), make_changed(20))];

		let packet_a = assemble(&records_a, &[], &[]).expect("assemble packet a");
		let packet_b = assemble(&records_b, &[], &[]).expect("assemble packet b");
		assert!(
			serde_json::to_vec(&packet_a.deliverable).unwrap().len() <= DELIVERABLE_BLOCK_BYTES
		);
		let paths = packet_a.deliverable["changed_paths"].as_array().unwrap();
		assert!(!paths.is_empty() && paths.len() < 110);
		assert_eq!(
			packet_a.deliverable["omitted_counts"]["changed_paths"],
			113 - paths.len()
		);
		assert_ne!(packet_a.digest, packet_b.digest);
	}
}
