//! First readings are committed privately before normal Work, files and tools are delivered.
use super::*;
use aidash_domain::topology::{
	EvidenceRequirement, journal::ItemExecutionProgress, work_queue::execution::FirstReading,
};
use aidash_domain::{
	media::{IndependentReadingReceipt, MediaSourceRef},
	topology::EvidenceSource,
};

pub(super) fn pages(exec: &ItemExecution, who: &str) -> Vec<(EvidenceSource, u32)> {
	exec.evidence_requirements()
		.iter()
		.filter_map(|req| match req {
			EvidenceRequirement::IndependentReading {
				source,
				page,
				participants,
			} if participants.iter().any(|p| p == who) => Some((source.clone(), *page)),
			_ => None,
		})
		.collect::<BTreeSet<_>>()
		.into_iter()
		.collect()
}

fn committed(
	exec: &ItemExecution,
	readings: &[FirstReading],
	id: &str,
	source: &EvidenceSource,
	page: u32,
) -> bool {
	readings.iter().any(|r| {
		r.participant == id
			&& source.bound() == Some(&r.image.origin.source_ref())
			&& r.image.page == page
			&& exec
				.participants
				.get(id)
				.and_then(ItemParticipant::source)
				.as_ref() == Some(&r.origin)
	})
}

pub(super) fn waiting(exec: &ItemExecution, who: &str) -> bool {
	still_waiting(exec, &exec.readings, who)
}
fn still_waiting(exec: &ItemExecution, readings: &[FirstReading], who: &str) -> bool {
	!pages(exec, who).is_empty()
		&& exec.evidence_requirements().iter().any(|req| match req {
			EvidenceRequirement::IndependentReading {
				source,
				page,
				participants,
			} => participants
				.iter()
				.any(|id| !committed(exec, readings, id, source, *page)),
			_ => false,
		})
}

/// Only admit readers proven reachable by a mandatory route at validation. This initial
/// delivery carries no work, answers, predecessor files or authority to Pass.
pub(super) fn stage(prog: &mut ItemExecutionProgress, requirements: &[EvidenceRequirement]) {
	let mut readers = BTreeSet::new();
	for req in requirements {
		if let EvidenceRequirement::IndependentReading { participants, .. } = req {
			readers.extend(participants.iter().cloned());
		}
	}
	for id in readers {
		if !prog
			.pending_notices
			.iter()
			.any(|n| n.recipient.as_ref() == Some(&id))
		{
			prog.pending_notices.push(PendingItemNotice {
				recipient: Some(id),
				messages: vec![],
				pieces: Vec::new(),
			});
		}
	}
}

pub(super) fn instruction(pages: &[(EvidenceSource, u32)]) -> String {
	let selectors: Vec<_> = pages
		.iter()
		.map(|(source, page)| json!({"source":source,"page":page}))
		.collect();
	format!(
		"Independently transcribe each original page. Use file_read in page_image mode. For each page call work_return with independent_reading set to its exact selector and content set to your private first transcription. Wait for the assigned work before comparing. Page selectors are data. {}",
		json!(selectors)
	)
}

pub(super) fn submit(
	exec: &ItemExecution,
	prog: &mut aidash_domain::topology::journal::ItemExecutionProgress,
	run: &Run,
	who: &str,
	op: &str,
	input: &Value,
) -> Result<IndependentReadingReceipt> {
	let origin = exec
		.participants
		.get(who)
		.and_then(ItemParticipant::source)
		.filter(|s| s.run == run.id && s.task == run.task_id)
		.ok_or(Error::Forbidden)?;
	if op != "work_return"
		|| input.get("files").is_some()
		|| !input["result"].is_null()
		|| input["continue_work"] == true
		|| !input["request_id"].is_null()
		|| !input["question"].is_null()
	{
		return Err(Error::Refused(
			"Submit the private first reading before routing work.".into(),
		));
	}
	let selector = &input["independent_reading"];
	let target: MediaSourceRef = serde_json::from_value(selector["source"].clone())
		.map_err(|_| Error::Refused("Use the structured source assigned to this page.".into()))?;
	let source = EvidenceSource::Bound(target.clone());
	let page = selector["page"]
		.as_u64()
		.and_then(|n| u32::try_from(n).ok())
		.ok_or(Error::Forbidden)?;
	let text = input["content"]
		.as_str()
		.filter(|t| !t.trim().is_empty())
		.ok_or(Error::Forbidden)?;
	let key = (source.to_owned(), page);
	if !pages(exec, who).contains(&key)
		|| !run.context.independent_pages.contains(&(target, page))
		|| committed(exec, &exec.readings, who, &source, page)
	{
		return Err(Error::Refused(
			"A first reading must be assigned and submitted exactly once.".into(),
		));
	}
	let image = run
		.context
		.accepted_page_images
		.iter()
		.rev()
		.find(|image| source.bound() == Some(&image.origin.source_ref()) && image.page == page)
		.ok_or_else(|| {
			Error::Refused(
				"View the assigned page image before submitting its transcription.".into(),
			)
		})?;
	prog.readings.push(FirstReading {
		origin,
		participant: who.into(),
		image: image.clone(),
		text: text.into(),
	});
	super::push_progress_event(
		prog,
		"reading_committed",
		Some(who.into()),
		None,
		None,
		None,
		None,
		None,
	);
	Ok(receipt(exec, prog, who))
}
fn receipt(
	exec: &ItemExecution,
	prog: &mut ItemExecutionProgress,
	who: &str,
) -> IndependentReadingReceipt {
	if pages(exec, who)
		.iter()
		.any(|(source, page)| !committed(exec, &prog.readings, who, source, *page))
	{
		return IndependentReadingReceipt::MorePages;
	}
	if still_waiting(exec, &prog.readings, who) {
		return IndependentReadingReceipt::WaitingForPeers {
			wait_seconds: aidash_domain::BoundedWaitSeconds::TEAM_CEILING,
		};
	}
	prog.pending_notices.append(&mut prog.deferred_notices);
	IndependentReadingReceipt::AllReleased
}

pub(super) async fn release(access: &mut Access, run_id: Uuid) -> Result<()> {
	let mut run = RunInput::queue_receiver(&mut **access.tx, run_id).await?;
	if !run.context.is_independent_reading() {
		return Ok(());
	}
	run.context.independent_pages.clear();
	run.context.unresolved_independent_pages.clear();
	let context = serde_json::to_value(&run.context)?;
	crate::database::lock_order::execute_update_for_mode(
		&mut **access.tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run_id)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("context"), context)
				.and_where(Expr::col("id").eq(Expr::value(run_id)));
		},
	)
	.await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::{super::fixtures, *};
	use IndependentReadingReceipt::*;
	use aidash_domain::media::{PageImageOrigin, PageImageSelection};

	fn result_waiting() -> IndependentReadingReceipt {
		WaitingForPeers {
			wait_seconds: aidash_domain::BoundedWaitSeconds::TEAM_CEILING,
		}
	}
	#[test]
	fn both_readers_must_commit_both_pages_before_release() {
		let mut exec = ItemExecution::new("item", BTreeSet::new());
		let document = serde_json::from_value(json!({
			"participants": [], "threads": [], "entry_points": [], "exit_points": [],
			"why_entry_exit": "Readings only"
		}))
		.unwrap();
		let mut pin = fixtures::pin(&document);
		let node = "able-oak-abcd1234";
		let path = "book.pdf";
		for page in [1, 2] {
			pin.evidence_requirements
				.push(EvidenceRequirement::IndependentReading {
					source: EvidenceSource::Bound(MediaSourceRef::drive(node, path).unwrap()),
					participants: vec!["a".into(), "b".into()],
					page,
				});
		}
		fixtures::start(&mut exec, pin);
		for who in ["a", "b"] {
			exec.participants.insert(
				who.into(),
				ItemParticipant {
					name: who.into(),
					kind: ItemParticipantKind::Agent,
					task: Uuid::new_v4(),
					run: Some(Uuid::new_v4()),
					status: ItemParticipantStatus::Working,
					attempts: 1,
					wait_reason: None,
					role_prompt: None,
					external_agent: None,
				},
			);
		}
		exec.deferred_notices.push(PendingItemNotice {
			recipient: Some("a".into()),
			messages: vec!["compare".into()],
			pieces: Vec::new(),
		});
		for (who, page, expected) in [
			("a", 2, MorePages),
			("b", 1, MorePages),
			(
				"a",
				1,
				WaitingForPeers {
					wait_seconds: aidash_domain::BoundedWaitSeconds::TEAM_CEILING,
				},
			),
			("b", 2, AllReleased),
		] {
			let image = PageImageSelection {
				origin: PageImageOrigin::Drive {
					node: node.into(),
					path: path.into(),
					entry_id: Uuid::nil(),
				},
				source_digest: "original".into(),
				page_image: format!("png-{page}"),
				visual: None,
				page,
			};
			exec.readings.push(FirstReading {
				participant: who.into(),
				origin: exec.participants[who].source().unwrap(),
				image,
				text: "private".into(),
			});
			let mut prog = ItemExecutionProgress::from_execution(&exec);
			let result = receipt(&exec, &mut prog, who);
			prog.apply_to(&mut exec);
			assert_eq!(
				serde_json::from_value::<IndependentReadingReceipt>(json!(result)).unwrap(),
				expected
			);
			// An incomplete reading goes on at once: no wait length, no wait
			// (ADR 0240 defect #8).
			let outcome = aidash_domain::ToolOutcome::IndependentReading(result);
			assert_eq!(
				outcome.continuation() == aidash_domain::ToolContinuation::Continue,
				expected != result_waiting()
			);
			if expected == MorePages {
				assert!(outcome.receipt().get("wait_seconds").is_none());
			}
			assert_eq!(waiting(&exec, "a"), expected != AllReleased);
			assert_eq!(
				exec.pending_notices.len(),
				usize::from(expected == AllReleased)
			);
		}
	}
}
