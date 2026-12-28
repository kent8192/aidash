//! Remove an item's evidence from the replay source of its stream. Only texts
//! change. Every identity and transition stays, so the stream still replays.
use super::{Change, ItemExecutionProgress, Outcome, PendingNode, Route};
use crate::agent_result::NoticeText;
use serde_json::Value;
use std::collections::BTreeSet;

const REDACTED: &str = "[erased]";

/// A shorter result is too common to be recognized inside another text. It has at
/// least as many characters as its replacement, so that no text outgrows its limit.
const QUOTABLE: usize = REDACTED.len();

/// One item whose evidence is erased, and the results that it handed to others.
#[derive(Debug)]
pub struct ErasedItem {
	queue: String,
	item: String,
	/// Longest first, so that a result which contains another goes as a whole.
	results: Vec<String>,
}

impl ErasedItem {
	/// `results` and `reasons` are texts of the item that are known outside its
	/// journal: what it produced, and why it did not.
	pub fn new(
		queue: String,
		item: String,
		results: impl IntoIterator<Item = String>,
		reasons: impl IntoIterator<Item = String>,
	) -> Self {
		let mut erased = Self {
			queue,
			item,
			results: results.into_iter().collect(),
		};
		for reason in reasons {
			erased.learn_reason(&reason);
		}
		erased.order();
		erased
	}

	/// Collect the results that this event of the item states. Call it for the
	/// whole stream before the first [`Change::erase`].
	pub fn learn(&mut self, change: &Change) {
		match change {
			Change::Settled {
				queue,
				item,
				outcome: Outcome::Completed {
					summary: Some(text),
					..
				},
				..
			} if self.is(queue, item) => self.results.push(text.clone()),
			Change::QueueDelivered {
				queue,
				item,
				content,
				..
			} if self.is(queue, item) => self.results.extend(written(content)),
			Change::Settled {
				queue,
				item,
				outcome:
					Outcome::Conflict(text)
					| Outcome::Failed(text)
					| Outcome::Refused(text)
					| Outcome::Retry(text)
					| Outcome::Reconcile(text),
				..
			} if self.is(queue, item) => self.learn_reason(text),
			Change::InterventionParked {
				queue,
				item,
				reason: text,
				..
			} if self.is(queue, item) => self.learn_reason(text),
			Change::QueuePassRecorded {
				queue, item, pass, ..
			} if self.is(queue, item) => self.results.push(pass.content.clone()),
			Change::ItemsAdvanced(progress) => {
				let Some(exec) = progress
					.queues
					.get(&self.queue)
					.and_then(|queue| queue.executions.get(&self.item))
				else {
					return;
				};
				self.results
					.extend(exec.participant_outputs.values().cloned());
			}
			_ => return,
		}
		self.order();
	}

	fn learn_reason(&mut self, reason: &str) {
		// A phrase such as "cancelled" or "timed out" says nothing about the item.
		if reason.split_whitespace().count() > 2
			|| reason.chars().any(|c| c.is_numeric() || !c.is_ascii())
		{
			self.results.push(reason.to_owned());
		}
	}

	fn order(&mut self) {
		let distinct: BTreeSet<_> = std::mem::take(&mut self.results)
			.into_iter()
			.filter(|text| text != REDACTED && text.trim().chars().count() >= QUOTABLE)
			.collect();
		self.results = distinct.into_iter().collect();
		self.results
			.sort_by_key(|text| std::cmp::Reverse(text.len()));
	}

	fn is(&self, queue: &str, item: &str) -> bool {
		self.queue == queue && self.item == item
	}

	/// Remove the item's results from a text that belongs to other work.
	fn quoted(&self, text: &mut impl Erasable) -> bool {
		text.remove_quotes(&self.results)
	}

	fn quoted_in<'a, T: Erasable + 'a>(&self, texts: impl IntoIterator<Item = &'a mut T>) -> bool {
		texts
			.into_iter()
			.fold(false, |changed, text| self.quoted(text) | changed)
	}
}

/// A text that a journal holds: plain words, or a part of a delivery.
trait Erasable {
	/// Remove the whole text.
	fn redact(&mut self) -> bool;
	/// Remove the results that the text quotes.
	fn remove_quotes(&mut self, results: &[String]) -> bool;
}

impl Erasable for String {
	fn redact(&mut self) -> bool {
		if self.is_empty() || self == REDACTED {
			return false;
		}
		*self = REDACTED.into();
		true
	}

	fn remove_quotes(&mut self, results: &[String]) -> bool {
		let mut changed = false;
		for result in results {
			if self.contains(result.as_str()) {
				*self = self.replace(result.as_str(), REDACTED);
				changed = true;
			}
		}
		changed
	}
}

impl Erasable for NoticeText {
	fn redact(&mut self) -> bool {
		let erased = NoticeText::unrecorded(REDACTED);
		if *self == erased || self.render().is_empty() {
			return false;
		}
		*self = erased;
		true
	}

	fn remove_quotes(&mut self, results: &[String]) -> bool {
		let changed = match self {
			Self::Words(said) => said.text.remove_quotes(results),
			Self::Aidash(_) => false,
			Self::Work { words, .. } => {
				let mut changed = false;
				// Every text is cleaned, also after the first one that changed.
				for said in words {
					changed |= said.text.remove_quotes(results);
				}
				changed
			}
		};
		// A notice of Aidash that holds a result in a field of its own goes as a whole.
		let held = serde_json::to_value(&*self).map_or(true, |value| holds(&value, results));
		(held && self.redact()) || changed
	}
}

fn holds(value: &Value, results: &[String]) -> bool {
	match value {
		Value::String(text) => results.iter().any(|result| text.contains(result.as_str())),
		Value::Array(values) => values.iter().any(|value| holds(value, results)),
		Value::Object(fields) => fields.values().any(|value| holds(value, results)),
		Value::Null | Value::Bool(_) | Value::Number(_) => false,
	}
}

/// The words of a delivery that somebody wrote, without what Aidash says.
fn written(parts: &[NoticeText]) -> impl Iterator<Item = String> {
	parts
		.iter()
		.flat_map(|part| match part {
			NoticeText::Words(said) => std::slice::from_ref(said),
			NoticeText::Aidash(_) => &[],
			NoticeText::Work { words, .. } => words.as_slice(),
		})
		.map(|said| said.text.clone())
}

fn redact(text: &mut impl Erasable) -> bool {
	text.redact()
}

fn redact_all<'a, T: Erasable + 'a>(texts: impl IntoIterator<Item = &'a mut T>) -> bool {
	texts
		.into_iter()
		.fold(false, |changed, text| redact(text) | changed)
}

/// Every text of an execution, plain words and delivery parts. The pattern names
/// each field, so that a new one has to be classified here.
fn texts(exec: &mut ItemExecutionProgress) -> (Vec<&mut String>, Vec<&mut NoticeText>) {
	let ItemExecutionProgress {
		deliveries,
		carried_texts,
		outcome_warnings,
		work,
		held_outside,
		initial_work,
		participant_outputs,
		routed_replies,
		readings,
		deferred_notices,
		pending_notices,
		pending_cross_queue,
		history,
		// Identities, counters and references only.
		submitter_task: _,
		item_id: _,
		entries: _,
		links: _,
		files: _,
		delivered_files: _,
		output_sources: _,
		final_submissions: _,
		participant_start: _,
		correction_links: _,
		open_requests: _,
		last_exit_participant: _,
		source_link: _,
		next_seq: _,
		held_pieces: _,
		// Structured evidence, which `erase` drops as a whole.
		evidence_history: _,
	} = exec;
	let mut texts = Vec::new();
	let mut notices = Vec::new();
	texts.extend(
		deliveries
			.values_mut()
			.flat_map(|delivery| &mut delivery.decisions)
			.filter_map(|decision| decision.explanation.as_mut()),
	);
	notices.extend(
		carried_texts
			.values_mut()
			.flatten()
			.chain(outcome_warnings)
			.map(|carried| &mut carried.text),
	);
	notices.extend(work.texts_mut());
	notices.extend(held_outside.texts_mut());
	notices.extend(initial_work.iter_mut().flat_map(|work| work.texts_mut()));
	texts.extend(participant_outputs.values_mut());
	texts.extend(routed_replies.values_mut().map(|reply| &mut reply.text));
	texts.extend(readings.iter_mut().map(|reading| &mut reading.text));
	notices.extend(
		deferred_notices
			.iter_mut()
			.chain(pending_notices)
			.flat_map(|notice| &mut notice.messages),
	);
	if let Some(pass) = pending_cross_queue {
		texts.push(&mut pass.summary);
		notices.extend(pass.report.as_mut());
		notices.extend(pass.work.texts_mut());
	}
	texts.extend(history.iter_mut().filter_map(|event| event.reason.as_mut()));
	(texts, notices)
}

impl Change {
	/// Remove the evidence of an item, and what other work quotes from it.
	/// Returns whether anything changed.
	pub fn erase(&mut self, erased: &ErasedItem) -> bool {
		match self {
			Self::EvidenceGatesRetired
			| Self::AcceptanceWaitStarted { .. }
			| Self::AcceptanceWaitSpent { .. } => false,
			Self::DeliveryFollowUp(event) => match event {
				super::follow_up::Event::Admitted(r) => {
					if erased.is(&r.queue, &r.item) {
						redact(&mut r.question.question)
					} else {
						erased.quoted(&mut r.question.question)
					}
				}
				super::follow_up::Event::Completed {
					queue, item, reply, ..
				} => {
					if erased.is(queue, item) {
						redact(&mut reply.answer)
					} else {
						erased.quoted(&mut reply.answer)
					}
				}
				_ => false,
			},
			Self::ItemsAdvanced(progress) => {
				let mut changed = false;
				for (queue, delta) in &mut progress.queues {
					for (item, exec) in &mut delta.executions {
						if erased.is(queue, item) {
							changed |= !exec.evidence_history.is_empty();
							exec.evidence_history.clear();
							let (words, notices) = texts(exec);
							changed |= redact_all(words);
							changed |= redact_all(notices);
						} else {
							let (words, notices) = texts(exec);
							changed |= erased.quoted_in(words);
							changed |= erased.quoted_in(notices);
						}
					}
				}
				if let Some(work) = &mut progress.work {
					changed |= erased.quoted_in(work.texts_mut());
				}
				if let Some(draining) = &mut progress.draining {
					changed |= erased.quoted_in(
						draining
							.values_mut()
							.flat_map(|(member, _)| &mut member.pending)
							.map(|(_, text)| text),
					);
				}
				changed
			}
			Self::Settled {
				queue,
				item,
				outcome,
				..
			} => {
				let own = erased.is(queue, item);
				let text = |text: &mut String| {
					if own {
						redact(text)
					} else {
						erased.quoted(text)
					}
				};
				match outcome {
					Outcome::Completed { summary, acp } => {
						let had = own && acp.take().is_some();
						summary.as_mut().is_some_and(text) || had
					}
					Outcome::Conflict(reason)
					| Outcome::Failed(reason)
					| Outcome::Refused(reason)
					| Outcome::Retry(reason)
					| Outcome::Reconcile(reason)
					| Outcome::Outage { reason, .. } => text(reason),
					Outcome::CapacityReturned | Outcome::SignIn { .. } => false,
				}
			}
			Self::QueueDelivered {
				queue,
				item,
				content,
				..
			} => {
				if erased.is(queue, item) {
					redact_all(content)
				} else {
					erased.quoted_in(content)
				}
			}
			Self::JudgeFailed {
				queue,
				item,
				error: text,
				..
			}
			| Self::ItemReconciliationOpened {
				queue,
				item,
				reason: text,
				..
			}
			| Self::InterventionParked {
				queue,
				item,
				reason: text,
				..
			}
			| Self::ItemParticipantUpdated {
				queue,
				item,
				wait_reason: Some(text),
				..
			} => {
				if erased.is(queue, item) {
					redact(text)
				} else {
					erased.quoted(text)
				}
			}
			Self::QueuePassRecorded {
				queue, item, pass, ..
			} => {
				if erased.is(queue, item) {
					redact(&mut pass.content)
				} else {
					erased.quoted(&mut pass.content)
				}
			}
			Self::ProfileHoldOpened {
				queue, hold, item, ..
			} => {
				if item.as_deref().is_some_and(|item| erased.is(queue, item)) {
					redact(&mut hold.reason)
				} else {
					erased.quoted(&mut hold.reason)
				}
			}
			// The instruction of an item is its input. A later stage gets the
			// result of an earlier one there.
			Self::Reenqueued { items, .. } | Self::Enqueued { items, .. } => {
				erased.quoted_in(items.iter_mut().flat_map(|item| item.texts_mut()))
			}
			Self::QueuePassEnqueued { item, .. } => erased.quoted_in(item.texts_mut()),
			Self::QueuePassAdmitted {
				queue,
				item,
				initial_work,
				..
			} => {
				let mut changed = erased.quoted_in(item.texts_mut());
				if let Some(work) = initial_work {
					changed |= if erased.is(queue, &item.item_id) {
						redact_all(work.texts_mut())
					} else {
						erased.quoted_in(work.texts_mut())
					};
				}
				changed
			}
			Self::Routed(route) => match route {
				Route::TopologyRequested {
					reason: text, item, ..
				}
				| Route::ConductorAsked { text, item, .. } => {
					if item
						.as_ref()
						.is_some_and(|scope| erased.is(&scope.queue, &scope.item))
					{
						redact(text)
					} else {
						erased.quoted(text)
					}
				}
				Route::PersonNote { text, .. }
				| Route::PlanProposed { reason: text, .. }
				| Route::Progress { text, .. }
				| Route::HandedOff { text }
				| Route::Asked { text, .. }
				| Route::Passed { text, .. }
				| Route::Answered { text, .. }
				| Route::Note { text, .. } => erased.quoted(text),
				// A returned Completion Message is named, not copied.
				Route::NoteRead { .. } | Route::NodeBound { .. } | Route::HostReturned { .. } => {
					false
				}
			},
			Self::NodeQuestionAnswered { text, .. }
			| Self::Woken {
				pending: Some((_, text)),
				..
			}
			| Self::QueuesClosed { reason: text }
			| Self::QueueClosed { reason: text, .. }
			| Self::InterventionHoldCleared { reason: text, .. }
			| Self::GuardedStop { reason: text, .. }
			| Self::Stopped { reason: text, .. } => erased.quoted(text),
			Self::NodeDelivery {
				delivery: Some(delivery),
				..
			} => match delivery.as_mut() {
				PendingNode::Notice { content, .. } => erased.quoted_in(content),
				PendingNode::Dispatch { .. } => false,
			},
			// The Conductor may quote a result in a document or a handover.
			Self::TopologyApplied(applied) => erased.quoted_in(applied.document.texts_mut()),
			Self::WorkMigrated { record, document } => {
				erased.quoted_in(record.plan.texts_mut().chain(document.texts_mut()))
			}
			Self::PlaybookInstructions { instructions } => {
				erased.quoted_in(instructions.values_mut())
			}
			Self::NodeMigration(event) => erased.quoted_in(event.texts_mut()),
			// These name identities and host decisions. Name a new variant here or
			// above.
			Self::ItemParticipantUpdated {
				wait_reason: None, ..
			}
			| Self::Woken { pending: None, .. }
			| Self::NodeDelivery { delivery: None, .. }
			| Self::MemberRestarted { .. }
			| Self::MemberTaskEnded { .. }
			| Self::PlaybookInstructionDelivered { .. }
			| Self::ParticipantJoined { .. }
			| Self::ParticipantLeft { .. }
			| Self::RunBound { .. }
			| Self::CostRecorded { .. }
			| Self::SendHoldLifted { .. }
			| Self::JudgmentHold { .. }
			| Self::ItemDispatched { .. }
			| Self::LimitChanged { .. }
			| Self::Evaluated { .. }
			| Self::HoldReleased { .. }
			| Self::ProfileHoldResolved { .. }
			| Self::ItemReconciliationClosed { .. }
			| Self::PilotGateRecorded { .. }
			| Self::TaintHoldsRecorded { .. }
			| Self::BreakerResumed { .. }
			| Self::NodeStopRequested { .. }
			| Self::NodeStopConfirmed { .. }
			| Self::RunEnded { .. }
			| Self::Readmitted { .. }
			| Self::InterventionResumeAuthorized { .. }
			| Self::ItemMigrated { .. }
			| Self::JudgeLease { .. }
			| Self::ItemParticipantBound { .. }
			| Self::ItemRunBound { .. }
			| Self::ItemTaskEnded { .. }
			| Self::ItemPhaseChanged { .. }
			| Self::EndWarningRecorded { .. }
			| Self::ConductorRequestStaged { .. }
			| Self::Refused(_) => false,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::topology::{
		journal::{ItemProgress, QueueProgress},
		work_queue::execution::{CarriedText, PendingItemNotice},
	};
	use std::collections::BTreeMap;
	use uuid::Uuid;

	const RESULT: &str = "the private result of the page";

	fn page() -> ErasedItem {
		ErasedItem::new("batch".into(), "page".into(), [], [])
	}

	fn settled(item: &str, outcome: Outcome) -> Change {
		Change::Settled {
			queue: "batch".into(),
			item: item.into(),
			task: Uuid::from_u128(1),
			outcome,
		}
	}

	fn text(change: &Change) -> String {
		serde_json::to_string(change).unwrap()
	}

	/// An execution with `text` in fields that carry it between seats.
	fn progress(item: &str, text: &str) -> ItemExecutionProgress {
		let carried = CarriedText {
			id: "carried".into(),
			producer: Some(Uuid::from_u128(2)),
			text: text.into(),
		};
		let notice = PendingItemNotice {
			recipient: None,
			messages: vec![text.into()],
			pieces: vec![],
		};
		let mut exec: ItemExecutionProgress =
			serde_json::from_value(serde_json::json!({ "item_id": item })).unwrap();
		exec.carried_texts = BTreeMap::from([("seat".into(), vec![carried.clone()])]);
		exec.outcome_warnings = vec![carried];
		exec.participant_outputs = BTreeMap::from([("seat".into(), text.into())]);
		exec.pending_notices = vec![notice.clone()];
		exec.deferred_notices = vec![notice];
		exec.evidence_history = vec![serde_json::json!({ "output": text })];
		exec
	}

	#[test]
	fn journal_lifecycle_erasure_preserves_sibling_and_settlement_identity() {
		let completed = Outcome::Completed {
			summary: Some(RESULT.into()),
			acp: None,
		};
		let mut own = settled("page", completed);
		let mut sibling = settled("sibling", Outcome::Failed("another reason".into()));
		assert!(own.erase(&page()));
		assert!(!sibling.erase(&page()));
		assert!(text(&sibling).contains("another reason"));
		assert!(!text(&own).contains(RESULT));
		assert!(matches!(own, Change::Settled { task, .. } if task == Uuid::from_u128(1)));
		// Erasing again finds nothing left to do.
		assert!(!own.erase(&page()));
	}

	#[test]
	fn every_text_of_the_item_goes_from_each_kind_of_event() {
		let queue = || "batch".to_owned();
		let item = || "page".to_owned();
		let mut changes = vec![
			settled("page", Outcome::Refused(RESULT.into())),
			settled("page", Outcome::Reconcile(RESULT.into())),
			Change::JudgeFailed {
				queue: queue(),
				item: item(),
				attempt: 1,
				error: RESULT.into(),
			},
			Change::ItemReconciliationOpened {
				queue: queue(),
				item: item(),
				attempt: 1,
				participant: "seat".into(),
				request: Uuid::from_u128(3),
				reason: RESULT.into(),
			},
			Change::ItemParticipantUpdated {
				queue: queue(),
				item: item(),
				attempt: 1,
				participant: "seat".into(),
				status: crate::topology::work_queue::execution::ItemParticipantStatus::Working,
				wait_reason: Some(RESULT.into()),
			},
			Change::ItemsAdvanced(Box::new(ItemProgress {
				revision: 1,
				queues: BTreeMap::from([(
					queue(),
					QueueProgress {
						executions: BTreeMap::from([(item(), progress("page", RESULT))]),
						..Default::default()
					},
				)]),
				work: None,
				draining: None,
			})),
		];
		for change in &mut changes {
			assert!(change.erase(&page()), "{change:?}");
			assert!(!text(change).contains(RESULT), "{change:?}");
		}
	}

	#[test]
	fn a_replacement_is_never_longer_than_the_quote() {
		let learn = |texts: &[&str], reasons: &[&str]| {
			ErasedItem::new(
				"batch".into(),
				"page".into(),
				texts.iter().map(|text| text.to_string()),
				reasons.iter().map(|text| text.to_string()),
			)
			.results
		};
		assert!(learn(&["承認済み", "approved"], &["cancelled", "timed out"]).len() == 1);
		let kept = learn(
			&["請求番号は未承認"],
			&["number 4111 refused", "Invoice of Example refused"],
		);
		assert_eq!(kept.len(), 3);
		for text in kept {
			assert!(text.chars().count() >= REDACTED.len());
		}
	}

	#[test]
	fn a_result_that_other_work_quotes_goes_and_the_rest_of_that_text_stays() {
		let mut erased = page();
		erased.learn(&settled(
			"page",
			Outcome::Completed {
				summary: Some(RESULT.into()),
				acp: None,
			},
		));
		erased.learn(&settled(
			"sibling",
			Outcome::Failed("another reason".into()),
		));
		erased.learn(&settled("page", Outcome::Failed("cancelled".into())));
		let mut unrelated = Change::QueuesClosed {
			reason: "The batch was cancelled.".into(),
		};
		assert!(!unrelated.erase(&erased));
		let mut note = Change::Routed(Route::HandedOff {
			text: format!("page: {RESULT}\nsibling: another reason"),
		});
		assert!(note.erase(&erased));
		assert!(text(&note).contains("page: [erased]\\nsibling: another reason"));

		let mut handover = Change::PlaybookInstructions {
			instructions: BTreeMap::from([("seat".into(), format!("Check this: {RESULT}"))]),
		};
		let mut migrated = Change::WorkMigrated {
			record: Box::new(crate::topology::migration::Record {
				plan: serde_json::from_value(serde_json::json!({
					"id": "retry",
					"reason": format!("The page gave {RESULT}"),
					"evidence": RESULT,
					"mappings": [
						{
							"sources": ["w1"],
							"destinations": [{ "holder": "seat", "instruction": RESULT }],
							"overlap_reason": RESULT,
						},
						{ "sources": ["w2"], "destinations": [], "retire_reason": RESULT },
					],
				}))
				.unwrap(),
				signature: "original".into(),
				reorganization: "retry-seat".into(),
				from_revision: 1,
				sources: vec![],
			}),
			document: Box::new(
				serde_json::from_value(serde_json::json!({
					"participants": [{ "agent": "writer", "id": "seat", "why": RESULT }],
					"threads": [{
						"id": "main",
						"participants": ["seat"],
						"writers": ["seat"],
						"ask": [],
						"pass": [],
						"why": RESULT,
					}],
					"entry_points": ["seat"],
					"exit_points": ["seat"],
					"why_entry_exit": RESULT,
					"load_balancing": [{
						"queue": "batch",
						"members": ["seat"],
						"source": { "items": [{
							"item_id": "page",
							"instruction": RESULT,
							"inputs": [RESULT],
							"completion_criteria": RESULT,
						}] },
						"completion_criteria": RESULT,
						"why": RESULT,
					}],
				}))
				.unwrap(),
			),
		};
		let mut aborted = Change::NodeMigration(Box::new(
			crate::topology::migration::nodes::Event::DecisionRecorded {
				migration_id: "retry".into(),
				decision: crate::topology::migration::nodes::CoordinatorDecision::Aborted {
					reason: RESULT.into(),
					decided_at: chrono::Utc::now(),
				},
				final_checks_passed: false,
			},
		));
		for change in [&mut handover, &mut migrated, &mut aborted] {
			assert!(change.erase(&erased), "{change:?}");
			assert!(!text(change).contains(RESULT), "{change:?}");
		}

		let mut downstream = Change::ItemsAdvanced(Box::new(ItemProgress {
			revision: 1,
			queues: BTreeMap::from([(
				"next".into(),
				QueueProgress {
					executions: BTreeMap::from([(
						"page".into(),
						progress("page", &format!("Continue. {RESULT}")),
					)]),
					..Default::default()
				},
			)]),
			work: None,
			draining: None,
		}));
		assert!(downstream.erase(&erased));
		let Change::ItemsAdvanced(progress) = &downstream else {
			unreachable!()
		};
		let exec = &progress.queues["next"].executions["page"];
		assert_eq!(exec.participant_outputs["seat"], "Continue. [erased]");
		assert_eq!(exec.pending_notices[0].messages, ["Continue. [erased]"]);
	}
}
