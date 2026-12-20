//! First readings are committed privately before normal Work, files and tools are delivered.
use super::*;
use aidash_domain::topology::{EvidenceRequirement, work_queue::execution::FirstReading};

pub(super) fn pages(exec: &ItemExecution, who: &str) -> Vec<(String, u32)> {
	exec.evidence_requirements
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

fn committed(exec: &ItemExecution, id: &str, source: &str, page: u32) -> bool {
	exec.readings.iter().any(|r| {
		r.participant == id
			&& r.image.source_path == source
			&& r.image.page == page
			&& exec
				.participants
				.get(id)
				.and_then(ItemParticipant::source)
				.as_ref() == Some(&r.origin)
	})
}

pub(super) fn waiting(exec: &ItemExecution, who: &str) -> bool {
	!pages(exec, who).is_empty()
		&& exec.evidence_requirements.iter().any(|req| match req {
			EvidenceRequirement::IndependentReading {
				source,
				page,
				participants,
			} => participants
				.iter()
				.any(|id| !committed(exec, id, source, *page)),
			_ => false,
		})
}

/// Only admit readers proven reachable by a mandatory route at validation. This initial
/// delivery carries no work, answers, predecessor files or authority to Pass.
pub(super) fn stage(prog: &mut aidash_domain::topology::journal::ItemExecutionProgress) {
	let mut readers = BTreeSet::new();
	for req in &prog.evidence_requirements {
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
			});
		}
	}
}

pub(super) fn instruction(pages: &[(String, u32)]) -> String {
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
) -> Result<(Value, bool)> {
	let origin = exec
		.participants
		.get(who)
		.and_then(ItemParticipant::source)
		.filter(|s| s.run == run.id && s.task == run.task_id)
		.ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
	if op != "work_return"
		|| input.get("files").is_some()
		|| input["continue_work"] == true
		|| !input["request_id"].is_null()
		|| !input["question"].is_null()
	{
		return Err(Error::Refused(
			"Submit the private first reading before routing work.".into(),
		));
	}
	let selector = &input["independent_reading"];
	let source = selector["source"].as_str().ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	let page = selector["page"]
		.as_u64()
		.and_then(|n| u32::try_from(n).ok())
		.ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
	let text = input["content"].as_str().ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	let key = (source.to_owned(), page);
	if !pages(exec, who).contains(&key)
		|| !run.context.independent_pages.contains(&key)
		|| committed(exec, who, source, page)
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
		.find(|image| image.source_path == source && image.page == page)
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
	let complete = pages(exec, who).iter().all(|(path, num)| {
		prog.readings
			.iter()
			.any(|r| r.participant == who && r.image.source_path == *path && r.image.page == *num)
	});
	let released = complete;
	if released {
		prog.pending_notices.append(&mut prog.deferred_notices);
	}
	Ok((
		json!({"status":"reading_committed","released":released,"team_wait":complete,"wait_seconds":if complete {3600}else{0}}),
		complete,
	))
}

pub(super) async fn release(access: &mut Access, run_id: Uuid) -> Result<()> {
	let mut run = RunInput::queue_receiver(&mut **access.tx, run_id).await?;
	if run.context.independent_pages.is_empty() {
		return Ok(());
	}
	run.context.independent_pages.clear();
	native::query(
		&Query::update()
			.table(Alias::new("task_executions"))
			.value(Alias::new("context"), serde_json::to_value(&run.context)?)
			.and_where(Expr::col("id").eq(Expr::value(run_id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **access.tx)
	.await?;
	Ok(())
}
