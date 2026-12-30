//! Route `not_yet` item corrections to targeted seats without reusing closed Asks (ADR 0211).

use super::super::ItemParticipant;
use super::*;
use aidash_domain::topology::{
	Participant, ParticipantKind,
	team::Notice,
	work_queue::execution::{OpenRequest, OpenRequestKind, PendingItemNotice},
};
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
struct AskRoute {
	prior: String,
	asker: String,
	thread: String,
}

enum PlannedRoute {
	Direct(String),
	Ask {
		prior: String,
		target: String,
		asker: String,
		thread: String,
	},
}

/// Route correction guidance for `not_yet` to `targets` (or fallback exit/entry when empty).
///
/// Clear the rejected outputs while preserving the original independent readings and
/// preserving unaffected participants' completed work. Reviewers who already returned an
/// answer to an Ask receive a new linked request on the original Ask route instead of
/// reopening the closed Ask.
/// Queue corrective Asks and mark non-lifecycle routing without directly
/// mutating lifecycle fields when called from Journal-backed code.
pub(super) fn prepare_route(
	exec: &ItemExecution,
	prog: &mut super::super::ItemExecutionProgress,
	doc: &Topology,
	targets: &BTreeSet<String>,
	feedback: &str,
) -> Option<Vec<(String, String)>> {
	prepare_route_inner(&exec.participants, prog, doc, targets, feedback)
}

#[cfg(test)]
pub(super) fn route(
	exec: &mut ItemExecution,
	doc: &Topology,
	targets: &BTreeSet<String>,
	feedback: &str,
) -> bool {
	let mut prog = super::super::ItemExecutionProgress::from_execution(exec);
	let Some(askers) = prepare_route_inner(&exec.participants, &mut prog, doc, targets, feedback)
	else {
		return false;
	};
	prog.apply_to(exec);
	for (asker, target) in askers {
		if let Some(part) = exec.participants.get_mut(&asker) {
			part.status = ItemParticipantStatus::Waiting;
			part.wait_reason = Some(format!("Waiting for answer from {target}"));
		}
	}
	exec.phase = ItemPhase::Running;
	true
}

fn prepare_route_inner(
	participants: &BTreeMap<String, ItemParticipant>,
	prog: &mut super::super::ItemExecutionProgress,
	doc: &Topology,
	targets: &BTreeSet<String>,
	feedback: &str,
) -> Option<Vec<(String, String)>> {
	let requested: Vec<String> = if targets.is_empty() {
		let fallback = prog
			.last_exit_participant
			.clone()
			.or_else(|| prog.entries.iter().next().cloned())?;
		vec![fallback]
	} else {
		targets.iter().cloned().collect()
	};

	let mut direct_targets = Vec::new();
	let mut ask_targets = Vec::new();
	for who in requested {
		if !deliverable_participant(doc, &who) {
			continue;
		}
		if let Some(route_info) = closed_ask_route_from(prog, doc, &who) {
			ask_targets.push((who, route_info));
		} else {
			direct_targets.push(who);
		}
	}

	if direct_targets.is_empty() && ask_targets.is_empty() {
		return None;
	}

	let mut planned: Vec<PlannedRoute> = direct_targets
		.into_iter()
		.map(PlannedRoute::Direct)
		.collect();
	for (target, route_info) in order_ask_routes(ask_targets) {
		planned.push(PlannedRoute::Ask {
			prior: route_info.prior,
			target,
			asker: route_info.asker,
			thread: route_info.thread,
		});
	}

	// Replace the rejected draft. Delivering both versions would duplicate the result.
	let mut rounds = prog.held_outside.item_rounds();
	for (key, count) in prog.work.item_rounds() {
		let entry = rounds.entry(key).or_default();
		if count > *entry {
			*entry = count;
		}
	}
	prog.held_outside = Default::default();
	if targets.is_empty() {
		prog.files.clear();
	}

	let mut queued_any = false;
	let mut waiting_askers = Vec::new();
	for step in planned {
		match step {
			PlannedRoute::Direct(who) => {
				prog.participant_outputs.remove(&who);
				prog.output_sources.remove(&who);
				prog.final_submissions.remove(&who);
				prog.files.remove(&who);
				let notices =
					prog.work
						.handoff_to_with(doc, &who, None, None, rounds.clone(), feedback);
				if queue_notices(prog, notices) {
					queued_any = true;
				}
			}
			PlannedRoute::Ask {
				prior,
				target,
				asker,
				thread,
			} => {
				prog.participant_outputs.remove(&target);
				prog.output_sources.remove(&target);
				prog.final_submissions.remove(&target);
				prog.files.remove(&target);

				let req_id = fresh_request_id(prog);

				if !prog.work.unfinished(&asker) {
					let _ = prog
						.work
						.handoff_to_with(doc, &asker, None, None, rounds.clone(), "");
				}
				match prog
					.work
					.correction_request(doc, &asker, &thread, &target, feedback, &req_id)
				{
					Ok(notices) => {
						let asker_task = participants.get(&asker).map(|p| p.task)?;
						prog.correction_links.insert(req_id.clone(), prior);
						prog.open_requests.push(OpenRequest {
							request_id: req_id.clone(),
							asker: asker.clone(),
							asker_task,
							target: target.clone(),
							thread: thread.clone(),
							kind: request_kind(doc, &asker, &target),
							child_task_id: None,
							files: None,
						});
						super::super::push_progress_event(
							prog,
							"ask",
							Some(asker.clone()),
							Some(target.clone()),
							Some(thread),
							None,
							Some(req_id),
							None,
						);
						if queue_notices(prog, notices) {
							queued_any = true;
							waiting_askers.push((asker, target));
						}
					}
					Err(_) => return None,
				}
			}
		}
	}

	queued_any.then_some(waiting_askers)
}

fn deliverable_participant(doc: &Topology, who: &str) -> bool {
	doc.participants
		.iter()
		.any(|p| p.id() == who && p.kind() != ParticipantKind::Person)
}

fn ask_route_valid(doc: &Topology, asker: &str, thread: &str, target: &str) -> bool {
	deliverable_participant(doc, asker)
		&& deliverable_participant(doc, target)
		&& doc.threads.iter().any(|link| {
			link.id == thread
				&& link.writers.iter().any(|w| w == asker)
				&& link.ask.iter().any(|[a, b]| a == asker && b == target)
		})
}

fn closed_ask_route_from(
	exec: &super::super::ItemExecutionProgress,
	doc: &Topology,
	who: &str,
) -> Option<AskRoute> {
	for ev in exec.history.iter().rev() {
		if ev.operation == "ask" && ev.to.as_deref() == Some(who) {
			let (Some(asker), Some(thread)) = (&ev.from, &ev.thread) else {
				return None;
			};
			let still_open = ev
				.request_id
				.as_deref()
				.is_some_and(|rid| exec.open_requests.iter().any(|r| r.request_id == rid));
			if still_open {
				return None;
			}
			let prior = ev.request_id.clone()?;
			let returned = exec.history.iter().any(|r| {
				r.seq > ev.seq
					&& matches!(r.operation.as_str(), "work_return" | "host_return")
					&& r.from.as_deref() == Some(who)
					&& r.to.as_ref() == Some(asker)
					&& r.request_id.as_ref() == Some(&prior)
			});
			if !returned || !ask_route_valid(doc, asker, thread, who) {
				return None;
			}
			return Some(AskRoute {
				prior,
				asker: asker.clone(),
				thread: thread.clone(),
			});
		}
		if matches!(
			ev.operation.as_str(),
			"pass" | "back_pass" | "enqueue" | "start"
		) && ev
			.to
			.as_deref()
			.is_some_and(|to| to.split(',').any(|id| id == who))
		{
			return None;
		}
		if ev.operation == "host_return" && ev.thread.is_some() && ev.to.as_deref() == Some(who) {
			return None;
		}
	}
	None
}

fn order_ask_routes(mut remaining: Vec<(String, AskRoute)>) -> Vec<(String, AskRoute)> {
	let mut ordered = Vec::with_capacity(remaining.len());
	while !remaining.is_empty() {
		let next_idx = remaining
			.iter()
			.position(|(_, route_info)| {
				!remaining
					.iter()
					.any(|(other_target, _)| other_target == &route_info.asker)
			})
			.unwrap_or(0);
		ordered.push(remaining.remove(next_idx));
	}
	ordered
}

fn fresh_request_id(exec: &super::super::ItemExecutionProgress) -> String {
	loop {
		let candidate = format!("req-{}", Uuid::new_v4().simple());
		let in_open = exec.open_requests.iter().any(|r| r.request_id == candidate);
		let in_history = exec
			.history
			.iter()
			.any(|e| e.request_id.as_deref() == Some(candidate.as_str()));
		if !in_open && !in_history {
			return candidate;
		}
	}
}

fn request_kind(doc: &Topology, asker: &str, target: &str) -> OpenRequestKind {
	let in_same_queue = doc
		.load_balancing
		.iter()
		.any(|lb| lb.members.iter().any(|m| m == asker) && lb.members.iter().any(|m| m == target));
	if in_same_queue {
		return OpenRequestKind::Internal;
	}
	let is_node = doc
		.participants
		.iter()
		.any(|p| p.id() == target && matches!(p, Participant::Node { .. }));
	if is_node {
		OpenRequestKind::ExternalNode
	} else {
		OpenRequestKind::ExternalMember
	}
}

fn queue_notices(exec: &mut super::super::ItemExecutionProgress, notices: Vec<Notice>) -> bool {
	let mut queued_any = false;
	for notice in notices {
		if notice.recipient.is_some() {
			exec.pending_notices.push(PendingItemNotice {
				recipient: notice.recipient,
				messages: notice.messages,
				pieces: notice.pieces,
			});
			queued_any = true;
		}
	}
	queued_any
}

#[cfg(test)]
mod tests {
	use super::super::super::fixtures;
	use super::*;
	use aidash_domain::{
		media::PageImageSelection,
		topology::{
			self,
			team::Work,
			work_queue::execution::{
				FirstReading, ItemParticipant, ItemParticipantKind, ItemSource,
			},
		},
	};
	use serde_json::json;

	fn ocr_ask_doc() -> Topology {
		let raw = json!({
			"participants": [
				{"id": "feeder", "agent": "feeder@1.0.0", "why": "Submits pages"},
				{"id": "reader", "agent": "reader@1.0.0", "why": "Reads page and passes"},
				{"id": "reviewer", "agent": "reviewer@1.0.0", "why": "Reviews reader answer"},
				{"id": "collector", "agent": "collector@1.0.0", "why": "Collects output"}
			],
			"threads": [
				{
					"id": "feed",
					"why": "Feeder starts reader",
					"participants": ["feeder", "reader"],
					"writers": ["feeder"],
					"ask": [],
					"pass": [["feeder", "reader"]]
				},
				{
					"id": "review",
					"why": "Reader asks reviewer",
					"participants": ["reader", "reviewer"],
					"writers": ["reader", "reviewer"],
					"ask": [["reader", "reviewer"]],
					"pass": []
				},
				{
					"id": "collect",
					"why": "Reader delivers to collector",
					"participants": ["reader", "collector"],
					"writers": ["reader"],
					"ask": [],
					"pass": [["reader", "collector"]]
				}
			],
			"load_balancing": [
				{
					"queue": "pages",
					"why": "Process each page independently",
					"members": ["reader", "reviewer"],
					"completion_criteria": "Verified transcription"
				}
			],
			"entry_points": ["feeder"],
			"exit_points": ["collector"],
			"why_entry_exit": "Feeder enters and collector exits."
		});
		topology::parse(&raw.to_string(), &topology::ALL_PARTICIPANTS).expect("valid topology")
	}

	fn multi_doc() -> Topology {
		let raw = json!({
			"participants": [
				{"id": "feeder", "agent": "feeder@1.0.0", "why": "Submits pages"},
				{"id": "reader", "agent": "reader@1.0.0", "why": "Reads page"},
				{"id": "reviewer", "agent": "reviewer@1.0.0", "why": "Reviews page"},
				{"id": "specialist", "agent": "specialist@1.0.0", "why": "Verifies edge cases"},
				{"id": "helper", "agent": "helper@1.0.0", "why": "Parallel helper"},
				{"id": "collector", "agent": "collector@1.0.0", "why": "Collects output"}
			],
			"threads": [
				{
					"id": "feed",
					"why": "Feeder starts reader",
					"participants": ["feeder", "reader"],
					"writers": ["feeder"],
					"ask": [],
					"pass": [["feeder", "reader"]]
				},
				{
					"id": "assist",
					"why": "Feeder starts helper",
					"participants": ["feeder", "helper"],
					"writers": ["feeder"],
					"ask": [],
					"pass": [["feeder", "helper"]]
				},
				{
					"id": "review",
					"why": "Reader asks reviewer",
					"participants": ["reader", "reviewer"],
					"writers": ["reader", "reviewer"],
					"ask": [["reader", "reviewer"]],
					"pass": []
				},
				{
					"id": "consult",
					"why": "Reviewer asks specialist",
					"participants": ["reviewer", "specialist"],
					"writers": ["reviewer", "specialist"],
					"ask": [["reviewer", "specialist"]],
					"pass": []
				},
				{
					"id": "collect",
					"why": "Reader passes to collector",
					"participants": ["reader", "collector"],
					"writers": ["reader"],
					"ask": [],
					"pass": [["reader", "collector"]]
				},
				{
					"id": "collect-helper",
					"why": "Helper passes to collector",
					"participants": ["helper", "collector"],
					"writers": ["helper"],
					"ask": [],
					"pass": [["helper", "collector"]]
				}
			],
			"load_balancing": [
				{
					"queue": "pages",
					"why": "Process each page independently",
					"members": ["reader", "reviewer", "specialist", "helper"],
					"completion_criteria": "Verified transcription"
				}
			],
			"entry_points": ["feeder"],
			"exit_points": ["collector"],
			"why_entry_exit": "Feeder enters and collector exits."
		});
		topology::parse(&raw.to_string(), &topology::ALL_PARTICIPANTS).expect("valid topology")
	}

	fn add_participant(exec: &mut ItemExecution, name: &str, status: ItemParticipantStatus) {
		exec.participants.insert(
			name.to_owned(),
			ItemParticipant {
				name: name.to_owned(),
				kind: ItemParticipantKind::Agent,
				task: Uuid::new_v4(),
				run: Some(Uuid::new_v4()),
				status,
				attempts: 1,
				wait_reason: None,
				role_prompt: None,
				external_agent: None,
			},
		);
	}

	fn sample_reading(participant: &str, source: ItemSource, text: &str) -> FirstReading {
		FirstReading {
			participant: participant.to_owned(),
			origin: source,
			image: PageImageSelection {
				visual: None,
				origin: aidash_domain::media::PageImageOrigin::Reference {
					path: "doc.pdf".into(),
				},
				source_digest: "sha256:source".into(),
				page: 1,
				page_image: "sha256:page1".into(),
			},
			text: text.to_owned(),
		}
	}

	#[test]
	fn closed_ask_correction_issues_new_linked_request_and_preserves_unaffected_work() {
		let doc = ocr_ask_doc();
		let mut exec = ItemExecution::new("page-1", BTreeSet::from(["reader".to_owned()]));
		fixtures::start(&mut exec, fixtures::pin(&doc));
		add_participant(&mut exec, "reader", ItemParticipantStatus::Returned);
		add_participant(&mut exec, "reviewer", ItemParticipantStatus::Returned);

		let _ = exec
			.work
			.start_item(&doc, &exec.entries, "Read page 1")
			.unwrap();
		exec.push_event(
			"start",
			None,
			Some("reader".into()),
			None,
			None,
			None,
			Some("attempt 1".into()),
		);

		let _ = exec
			.work
			.ask_request(
				&doc,
				"reader",
				"review",
				"reviewer",
				"Verify page 1",
				"req-closed",
			)
			.unwrap();
		exec.push_event(
			"ask",
			Some("reader".into()),
			Some("reviewer".into()),
			Some("review".into()),
			None,
			Some("req-closed".into()),
			None,
		);

		let _ = exec
			.work
			.answer_request(&doc, "reviewer", "req-closed", "Stale rejected review")
			.unwrap();
		exec.record_output("reviewer", "Stale rejected review".into());
		exec.readings.push(sample_reading(
			"reviewer",
			exec.output_sources["reviewer"].clone(),
			"old reviewer reading",
		));
		exec.push_event(
			"work_return",
			Some("reviewer".into()),
			Some("reader".into()),
			None,
			None,
			Some("req-closed".into()),
			None,
		);

		let pass_res = exec
			.work
			.pass(&doc, "reader", "Reader verified draft", None, 4)
			.unwrap();
		let outside = exec.work.stage_exit(
			&BTreeSet::from(["reader".to_owned(), "reviewer".to_owned()]),
			&pass_res,
			"Reader verified draft",
		);
		exec.held_outside.stage_outputs(outside);
		exec.record_output("reader", "Reader verified draft".into());
		exec.readings.push(sample_reading(
			"reader",
			exec.output_sources["reader"].clone(),
			"reader reading",
		));
		exec.last_exit_participant = Some("reader".into());
		exec.push_event(
			"pass",
			Some("reader".into()),
			Some("collector".into()),
			Some("collect".into()),
			None,
			None,
			None,
		);
		exec.push_event(
			"judge",
			None,
			None,
			None,
			None,
			None,
			Some("not_yet: Missing read-back".into()),
		);
		exec.phase = ItemPhase::ReadyToJudge;

		let feedback = "Goal check returned not_yet: Missing read-back on page.txt";
		let routed = route(
			&mut exec,
			&doc,
			&BTreeSet::from(["reviewer".to_owned()]),
			feedback,
		);
		assert!(routed);
		assert_eq!(exec.phase, ItemPhase::Running);
		assert!(exec.held_outside.is_empty());

		// Unaffected reader output, source, reading, and eligibility floor remain intact.
		assert_eq!(
			exec.participant_outputs.get("reader").map(String::as_str),
			Some("Reader verified draft")
		);
		assert!(exec.output_sources.contains_key("reader"));
		assert!(!exec.participant_start.contains_key("reader"));
		assert!(exec.readings.iter().any(|r| r.participant == "reader"));

		// A correction replaces the answer on the existing Run. Its first reading stays immutable.
		assert!(!exec.participant_outputs.contains_key("reviewer"));
		assert!(!exec.output_sources.contains_key("reviewer"));
		assert!(exec.readings.iter().any(|r| r.participant == "reviewer"));
		assert!(!exec.participant_start.contains_key("reviewer"));

		// A new request was issued on the original route without reusing the closed request ID.
		assert_eq!(exec.open_requests.len(), 1);
		let open = &exec.open_requests[0];
		assert_ne!(open.request_id, "req-closed");
		assert_eq!(open.asker, "reader");
		assert_eq!(open.target, "reviewer");
		assert_eq!(open.thread, "review");
		assert_eq!(open.kind, OpenRequestKind::Internal);
		assert_eq!(
			exec.participants["reader"].status,
			ItemParticipantStatus::Waiting
		);

		assert_eq!(exec.pending_notices.len(), 1);
		assert_eq!(
			exec.pending_notices[0].recipient.as_deref(),
			Some("reviewer")
		);
		let notice_text = exec.pending_notices[0].messages[0].render();
		assert!(notice_text.contains(&open.request_id));
		assert!(notice_text.contains(feedback));
		assert!(!notice_text.contains("req-closed"));
		assert!(!notice_text.contains("Stale rejected review"));

		// History preserves the closed Ask/return and adds only routing metadata for the new Ask.
		assert!(
			exec.history
				.iter()
				.any(|e| { e.operation == "ask" && e.request_id.as_deref() == Some("req-closed") })
		);
		let new_ask = exec
			.history
			.iter()
			.find(|e| e.operation == "ask" && e.request_id.as_deref() == Some(&open.request_id))
			.expect("new ask event");
		assert_eq!(exec.correction_links[&open.request_id], "req-closed");
		assert_eq!(new_ask.from.as_deref(), Some("reader"));
		assert_eq!(new_ask.to.as_deref(), Some("reviewer"));
		assert_eq!(new_ask.thread.as_deref(), Some("review"));
		assert_eq!(new_ask.reason, None);
		for ev in &exec.history {
			if let Some(reason) = &ev.reason {
				assert!(!reason.contains("Stale rejected review"));
			}
		}

		// Closed Ask cannot be answered; only the new request ID resolves and wakes reader cleanly.
		assert!(
			exec.work
				.answer_request(&doc, "reviewer", "req-closed", "Should fail")
				.is_err()
		);
		let wake_reader = exec
			.work
			.answer_request(&doc, "reviewer", &open.request_id, "Corrected review")
			.unwrap();
		assert_eq!(wake_reader.len(), 1);
		assert_eq!(wake_reader[0].recipient.as_deref(), Some("reader"));
		assert_eq!(
			wake_reader[0].messages,
			vec![aidash_domain::agent_result::NoticeText::agent(
				"Corrected review"
			)]
		);
		let final_pass = exec
			.work
			.pass(&doc, "reader", "Updated reader draft", None, 4)
			.unwrap();
		assert_eq!(
			final_pass
				.destinations
				.get("collect")
				.map(|s| s.iter().cloned().collect::<Vec<_>>()),
			Some(vec!["collector".to_owned()])
		);
	}

	#[test]
	fn multi_target_correction_handles_direct_and_chained_asks_without_duplication() {
		let doc = multi_doc();
		let mut exec = ItemExecution::new(
			"page-2",
			BTreeSet::from(["reader".to_owned(), "helper".to_owned()]),
		);
		fixtures::start(&mut exec, fixtures::pin(&doc));
		for seat in ["reader", "reviewer", "specialist", "helper"] {
			add_participant(&mut exec, seat, ItemParticipantStatus::Returned);
		}

		exec.push_event(
			"ask",
			Some("reader".into()),
			Some("reviewer".into()),
			Some("review".into()),
			None,
			Some("req-rev-1".into()),
			None,
		);
		exec.push_event(
			"ask",
			Some("reviewer".into()),
			Some("specialist".into()),
			Some("consult".into()),
			None,
			Some("req-spec-1".into()),
			None,
		);
		exec.push_event(
			"work_return",
			Some("specialist".into()),
			Some("reviewer".into()),
			None,
			None,
			Some("req-spec-1".into()),
			None,
		);
		exec.push_event(
			"work_return",
			Some("reviewer".into()),
			Some("reader".into()),
			None,
			None,
			Some("req-rev-1".into()),
			None,
		);

		exec.record_output("reader", "Old reader".into());
		exec.record_output("reviewer", "Old reviewer".into());
		exec.record_output("specialist", "Old specialist".into());
		exec.record_output("helper", "Unaffected helper".into());
		exec.last_exit_participant = Some("reader".into());
		exec.phase = ItemPhase::ReadyToJudge;

		// Target reader (direct) + reviewer & specialist (closed Asks), leaving helper untouched.
		let targets = BTreeSet::from([
			"reader".to_owned(),
			"reviewer".to_owned(),
			"specialist".to_owned(),
		]);
		let feedback = "Redo reading, review, and specialist verification.";
		assert!(route(&mut exec, &doc, &targets, feedback));
		assert_eq!(exec.phase, ItemPhase::Running);

		// Helper's unaffected output and source remain intact.
		assert_eq!(
			exec.participant_outputs.get("helper").map(String::as_str),
			Some("Unaffected helper")
		);
		assert!(exec.output_sources.contains_key("helper"));
		assert!(!exec.participant_start.contains_key("helper"));

		// All three rejected answers are removed without replacing any Run.
		for seat in ["reader", "reviewer", "specialist"] {
			assert!(!exec.participant_outputs.contains_key(seat));
			assert!(!exec.output_sources.contains_key(seat));
			assert!(!exec.participant_start.contains_key(seat));
		}

		// Two distinct new OpenRequests are created for reviewer and specialist.
		assert_eq!(exec.open_requests.len(), 2);
		let rev_req = exec
			.open_requests
			.iter()
			.find(|r| r.target == "reviewer")
			.expect("reviewer open request");
		let spec_req = exec
			.open_requests
			.iter()
			.find(|r| r.target == "specialist")
			.expect("specialist open request");
		assert_ne!(rev_req.request_id, "req-rev-1");
		assert_ne!(spec_req.request_id, "req-spec-1");
		assert_ne!(rev_req.request_id, spec_req.request_id);
		assert_eq!(rev_req.asker, "reader");
		assert_eq!(spec_req.asker, "reviewer");

		// All three targeted seats received notices; new ask metadata has no feedback text.
		let recipients: BTreeSet<_> = exec
			.pending_notices
			.iter()
			.filter_map(|n| n.recipient.as_deref())
			.collect();
		assert_eq!(
			recipients,
			BTreeSet::from(["reader", "reviewer", "specialist"])
		);
		for ev in exec.history.iter().filter(|e| e.operation == "ask") {
			assert_eq!(ev.reason, None);
		}

		// Specialist answers -> wakes reviewer -> reviewer answers -> wakes reader -> reader passes once.
		let wake_rev = exec
			.work
			.answer_request(&doc, "specialist", &spec_req.request_id, "New specialist")
			.unwrap();
		assert_eq!(wake_rev[0].recipient.as_deref(), Some("reviewer"));

		let wake_reader = exec
			.work
			.answer_request(&doc, "reviewer", &rev_req.request_id, "New reviewer")
			.unwrap();
		assert_eq!(wake_reader[0].recipient.as_deref(), Some("reader"));

		let pass_res = exec
			.work
			.pass(&doc, "reader", "New reader", None, 4)
			.unwrap();
		let outside = exec.work.stage_exit(
			&BTreeSet::from([
				"reader".to_owned(),
				"reviewer".to_owned(),
				"specialist".to_owned(),
				"helper".to_owned(),
			]),
			&pass_res,
			"New reader",
		);
		// Only one piece reaches collector (reader was not duplicated).
		let mut probe = Work::default();
		let wake_collector = probe.absorb(&doc, outside);
		assert_eq!(wake_collector.len(), 1);
		assert_eq!(wake_collector[0].recipient.as_deref(), Some("collector"));
		assert_eq!(
			wake_collector[0].messages,
			vec![aidash_domain::agent_result::NoticeText::agent("New reader")]
		);
	}

	#[test]
	fn parallel_targets_preserve_unaffected_seat_and_route_all_selected() {
		let doc = multi_doc();
		let mut exec = ItemExecution::new(
			"page-5",
			BTreeSet::from(["reader".to_owned(), "helper".to_owned()]),
		);
		for seat in ["reader", "reviewer", "helper"] {
			add_participant(&mut exec, seat, ItemParticipantStatus::Returned);
		}
		exec.record_output("reader", "Old reader".into());
		exec.record_output("helper", "Old helper".into());
		exec.record_output("reviewer", "Unaffected reviewer".into());
		exec.phase = ItemPhase::ReadyToJudge;

		let targets = BTreeSet::from(["reader".to_owned(), "helper".to_owned()]);
		assert!(route(
			&mut exec,
			&doc,
			&targets,
			"Redo both parallel readings"
		));
		assert_eq!(exec.phase, ItemPhase::Running);
		let recipients: BTreeSet<_> = exec
			.pending_notices
			.iter()
			.filter_map(|n| n.recipient.as_deref())
			.collect();
		assert_eq!(recipients, BTreeSet::from(["reader", "helper"]));
		assert!(!exec.participant_outputs.contains_key("reader"));
		assert!(!exec.participant_outputs.contains_key("helper"));
		assert_eq!(
			exec.participant_outputs.get("reviewer").map(String::as_str),
			Some("Unaffected reviewer")
		);
		assert!(exec.output_sources.contains_key("reviewer"));
		assert!(!exec.participant_start.contains_key("reviewer"));
	}

	#[test]
	fn empty_targets_falls_back_to_last_exit_or_entry_and_rejects_unknown_seats() {
		let doc = ocr_ask_doc();
		let mut exec = ItemExecution::new("page-3", BTreeSet::from(["reader".to_owned()]));
		exec.record_output("reader", "Old draft".into());
		exec.record_output("reviewer", "Preserved review".into());
		exec.phase = ItemPhase::ReadyToJudge;

		// No last_exit_participant -> falls back to entry ("reader").
		assert!(route(&mut exec, &doc, &BTreeSet::new(), "Fix output"));
		assert_eq!(exec.phase, ItemPhase::Running);
		assert_eq!(exec.pending_notices.len(), 1);
		assert_eq!(exec.pending_notices[0].recipient.as_deref(), Some("reader"));
		assert!(!exec.participant_outputs.contains_key("reader"));
		assert_eq!(
			exec.participant_outputs.get("reviewer").map(String::as_str),
			Some("Preserved review")
		);

		// Unknown target returns false without leaving exec in Running.
		let mut missing = ItemExecution::new("page-4", BTreeSet::new());
		missing.phase = ItemPhase::ReadyToJudge;
		assert!(!route(
			&mut missing,
			&doc,
			&BTreeSet::from(["ghost".to_owned()]),
			"Fix output"
		));
		assert_eq!(missing.phase, ItemPhase::ReadyToJudge);
		assert!(missing.pending_notices.is_empty());
	}
}
