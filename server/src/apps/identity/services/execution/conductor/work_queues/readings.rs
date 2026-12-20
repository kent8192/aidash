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
			&& r.image.matches_source(source)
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
pub(super) fn stage(exec: &mut ItemExecution) {
	let mut readers = BTreeSet::new();
	for req in &exec.evidence_requirements {
		if let EvidenceRequirement::IndependentReading { participants, .. } = req {
			readers.extend(participants.iter().cloned());
		}
	}
	for id in readers {
		if !exec
			.pending_notices
			.iter()
			.any(|n| n.recipient.as_ref() == Some(&id))
		{
			exec.pending_notices.push(PendingItemNotice {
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
	exec: &mut ItemExecution,
	run: &Run,
	who: &str,
	op: &str,
	input: &Value,
) -> Result<Value> {
	let origin = exec
		.participants
		.get(who)
		.and_then(ItemParticipant::source)
		.filter(|s| s.run == run.id && s.task == run.task_id)
		.ok_or(Error::Forbidden)?;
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
	let source = selector["source"].as_str().ok_or(Error::Forbidden)?;
	let page = selector["page"]
		.as_u64()
		.and_then(|n| u32::try_from(n).ok())
		.ok_or(Error::Forbidden)?;
	let text = input["content"].as_str().ok_or(Error::Forbidden)?;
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
		.find(|image| image.matches_source(source) && image.page == page)
		.ok_or_else(|| {
			Error::Refused(
				"View the assigned page image before submitting its transcription.".into(),
			)
		})?;
	exec.readings.push(FirstReading {
		origin,
		participant: who.into(),
		image: image.clone(),
		text: text.into(),
	});
	exec.push_event(
		"reading_committed",
		Some(who.into()),
		None,
		None,
		None,
		None,
		None,
	);
	let complete = pages(exec, who)
		.iter()
		.all(|(path, num)| committed(exec, who, path, *num));
	let released = !waiting(exec, who);
	if complete && let Some(p) = exec.participants.get_mut(who) {
		p.status = ItemParticipantStatus::Waiting;
	}
	if released {
		exec.pending_notices.append(&mut exec.deferred_notices);
	}
	Ok(
		json!({"status":"reading_committed","released":released,"team_wait":complete,"wait_seconds":if complete {3600}else{0}}),
	)
}

pub(super) async fn release(access: &mut Access, run_id: Uuid) -> Result<()> {
	let mut run = RunInput::locked_run(&mut **access.tx, run_id).await?;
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

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::{
		RecoveryState, RunControl, RunState, StateVersion, context::Context,
		media::PageImageSelection, run_state::ReadyState,
	};

	fn drive_page(source_path: &str, page: u32, drive_entry: Uuid) -> PageImageSelection {
		PageImageSelection {
			visual: None,
			thread_attachment: None,
			page_image: format!("img-{page}"),
			page,
			source_path: source_path.into(),
			source_digest: "src-digest".into(),
			drive_entry: Some(drive_entry),
			reference_document: None,
		}
	}

	fn make_run(
		task_id: Uuid,
		independent_pages: Vec<(String, u32)>,
		accepted_page_images: Vec<PageImageSelection>,
	) -> Run {
		let now = "2026-10-02T00:00:00Z".parse().unwrap();
		Run {
			id: Uuid::new_v4(),
			task_id,
			thread_id: Uuid::new_v4(),
			node: "brave-otter-k3m9q2xa".parse().unwrap(),
			home_node: "aidash://fixture".into(),
			agent_id: "reader".into(),
			agent_version: "1.0.0".into(),
			state_version: StateVersion::default(),
			state: RunState::Ready(ReadyState {}),
			recovery: RecoveryState::default(),
			control: RunControl::Active,
			context: Context {
				independent_pages,
				accepted_page_images,
				..Default::default()
			},
			step: 1,
			revision: 0,
			observed_input_seq: 0,
			ledger_worker_ready: true,
			control_revision: 0,
			control_source: Default::default(),
			error: None,
			lease_owner: Some(Uuid::new_v4()),
			lease_until: Some(now),
			updated_at: now,
		}
	}

	#[test]
	fn submit_and_committed_match_drive_prefixed_page_images_for_plain_and_qualified_sources() {
		let entry = Uuid::from_u128(1);
		let plain_source = "bench1818/books/2oku-to-10oku.pdf";
		let recorded_source = "Drive lucid-summit-is03dnoy:bench1818/books/2oku-to-10oku.pdf";
		let mut exec = ItemExecution::new("item-1", 1, BTreeSet::from(["left".to_owned()]));
		exec.evidence_requirements = vec![EvidenceRequirement::IndependentReading {
			source: plain_source.into(),
			page: 1,
			participants: vec!["left".into(), "right".into()],
		}];
		let left_run = make_run(
			Uuid::new_v4(),
			vec![(plain_source.into(), 1)],
			vec![drive_page(recorded_source, 1, entry)],
		);
		let right_run = make_run(
			Uuid::new_v4(),
			vec![(plain_source.into(), 1)],
			vec![drive_page(recorded_source, 1, entry)],
		);
		for (name, run) in [("left", &left_run), ("right", &right_run)] {
			exec.participants.insert(
				name.into(),
				ItemParticipant {
					name: name.into(),
					kind: ItemParticipantKind::Agent,
					task: run.task_id,
					run: Some(run.id),
					status: ItemParticipantStatus::Working,
					attempts: 1,
					wait_reason: None,
					role_prompt: None,
				},
			);
		}

		let out = submit(
			&mut exec,
			&left_run,
			"left",
			"work_return",
			&json!({
				"content": "first transcription",
				"independent_reading": {"source": plain_source, "page": 1}
			}),
		)
		.expect("plain Drive source must match Drive-prefixed accepted page image");
		assert_eq!(out["status"], "reading_committed");
		assert_eq!(out["released"], false);
		assert!(committed(&exec, "left", plain_source, 1));
		assert!(committed(&exec, "left", recorded_source, 1));
		assert!(!committed(&exec, "left", "bench1818/books/other.pdf", 1));
		assert!(waiting(&exec, "right"));

		let released = submit(
			&mut exec,
			&right_run,
			"right",
			"work_return",
			&json!({
				"content": "second transcription",
				"independent_reading": {"source": plain_source, "page": 1}
			}),
		)
		.expect("second reader must match too");
		assert_eq!(released["released"], true);
		assert!(!waiting(&exec, "left"));

		// Node-qualified requirement rejects a different node prefix.
		let qualified = "Drive node-a:folder/doc.pdf";
		let mut q_exec = ItemExecution::new("item-2", 1, BTreeSet::from(["left".to_owned()]));
		q_exec.evidence_requirements = vec![EvidenceRequirement::IndependentReading {
			source: qualified.into(),
			page: 3,
			participants: vec!["left".into(), "right".into()],
		}];
		let wrong_node_run = make_run(
			Uuid::new_v4(),
			vec![(qualified.into(), 3)],
			vec![drive_page("Drive node-b:folder/doc.pdf", 3, entry)],
		);
		q_exec.participants.insert(
			"left".into(),
			ItemParticipant {
				name: "left".into(),
				kind: ItemParticipantKind::Agent,
				task: wrong_node_run.task_id,
				run: Some(wrong_node_run.id),
				status: ItemParticipantStatus::Working,
				attempts: 1,
				wait_reason: None,
				role_prompt: None,
			},
		);
		assert!(
			submit(
				&mut q_exec,
				&wrong_node_run,
				"left",
				"work_return",
				&json!({
					"content": "wrong node",
					"independent_reading": {"source": qualified, "page": 3}
				}),
			)
			.is_err()
		);
	}
}
