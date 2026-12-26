//! First readings are committed privately before normal Work, files and tools are delivered.
use super::*;
use aidash_domain::agent_result::{Notify, QueueNotice};
use aidash_domain::coordination::queue::QueueRefusal;
use aidash_domain::topology::{
	EvidenceRequirement,
	journal::ItemExecutionProgress,
	work_queue::execution::{FirstReading, ItemSource},
};
use aidash_domain::{
	media::{IndependentReadingReceipt, MediaSourceRef, PageImageOrigin, PageImageSelection},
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

// A historical pin is immutable. Only compare it to a target already bound
// by the host in the isolated Run, or the resulting committed reading.
pub(super) fn matches_source(source: &EvidenceSource, target: &MediaSourceRef) -> bool {
	match source {
		EvidenceSource::Bound(bound) => bound == target,
		EvidenceSource::LegacyUnqualified(raw) => MediaSourceRef::legacy_drive(raw).map_or_else(
			|| {
				matches!(target, MediaSourceRef::Drive { .. })
					&& target.location() == raw.trim_matches('/')
			},
			|drive| drive == *target,
		),
		EvidenceSource::Input => false,
	}
}

fn committed_reading<'a>(
	exec: &ItemExecution,
	readings: &'a [FirstReading],
	id: &str,
	source: &EvidenceSource,
	page: u32,
) -> Option<&'a FirstReading> {
	readings.iter().rev().find(|r| {
		r.participant == id
			&& matches_source(source, &r.image.origin.source_ref())
			&& r.image.page == page
			&& exec.reading_source(id, &r.origin)
	})
}

fn committed(
	exec: &ItemExecution,
	readings: &[FirstReading],
	id: &str,
	source: &EvidenceSource,
	page: u32,
) -> bool {
	committed_reading(exec, readings, id, source, page).is_some()
}

/// Only migrated, source-bound receipts may satisfy a new seat's pages.
/// An ordinary retry still has to establish its own independent reading.
pub(super) fn remaining(exec: &ItemExecution, who: &str) -> Vec<(EvidenceSource, u32)> {
	let mut assigned = pages(exec, who);
	if exec
		.preserved_readers
		.get(who)
		.is_some_and(|origins| !origins.is_empty())
		&& !exec.participants.contains_key(who)
	{
		assigned.retain(|(source, page)| !committed(exec, &exec.readings, who, source, *page));
	}
	assigned
}

/// Whether `who` still owes any required `IndependentReading` receipt under
/// the current pin. Used by migration progress reset to stay aligned with
/// `ItemExecution::prepare_image_recovery` (ADR 0238 §6).
pub(super) fn has_unsatisfied_independent_reading(exec: &ItemExecution, who: &str) -> bool {
	exec.evidence_requirements().iter().any(|req| match req {
		EvidenceRequirement::IndependentReading {
			source,
			page,
			participants,
		} if participants.iter().any(|p| p == who) => {
			!committed(exec, &exec.readings, who, source, *page)
		}
		_ => false,
	})
}

/// Authorized accepted `PageImageSelection` views per verified `ItemSource`
/// for one seat, unioning live and preserved historical Runs after enforcing
/// the same original Task/Run, locality, visibility, revocation, and Drive
/// visibility checks as `judge::evidence::assemble` (ADR 0238 §6).
#[derive(Default)]
pub(super) struct AuthorizedImageEvidence {
	entries: Vec<(ItemSource, Vec<PageImageSelection>)>,
}

impl AuthorizedImageEvidence {
	fn has_authorized_reading(&self, origin: &ItemSource, image: &PageImageSelection) -> bool {
		self.entries
			.iter()
			.any(|(seen, images)| seen == origin && images.contains(image))
	}

	fn has_authorized_page_image(&self, source: &EvidenceSource, page: u32) -> bool {
		self.entries.iter().any(|(_, images)| {
			images
				.iter()
				.any(|img| img.page == page && matches_source(source, &img.origin.source_ref()))
		})
	}
}

/// Load the union of authorized accepted page-image views for `who` across its
/// live Run and every preserved historical origin using the same Task/Run,
/// deployment locality, visibility, revocation, and Drive visibility checks as
/// `judge::evidence::assemble`.
pub(super) async fn authorized_image_evidence(
	access: &mut Access,
	f: &Federation,
	exec: &ItemExecution,
	who: &str,
) -> Result<AuthorizedImageEvidence> {
	let mut candidates: Vec<(Uuid, ItemSource)> = Vec::new();
	if let Some(pin) = exec.pinned()
		&& let Some(source) = exec.participants.get(who).and_then(ItemParticipant::source)
	{
		candidates.push((pin.item_task_id, source));
	}
	if let Some(origins) = exec.preserved_readers.get(who) {
		for (parent, source) in origins.iter() {
			if !candidates
				.iter()
				.any(|(seen_parent, seen_source)| seen_parent == parent && seen_source == source)
			{
				candidates.push((*parent, source.clone()));
			}
		}
	}
	let mut entries = Vec::new();
	for (parent, origin) in candidates {
		let task = match goals::task(&mut **access.tx, origin.task, false).await {
			Ok(task) => task,
			Err(Error::NotFound(_)) => continue,
			Err(err) => return Err(err),
		};
		let run = match RunInput::read_run(&mut **access.tx, origin.run).await {
			Ok(run) => run,
			Err(Error::NotFound(_)) => continue,
			Err(err) => return Err(err),
		};
		if task.parent_id != Some(parent)
			|| run.id != origin.run
			|| run.task_id != origin.task
			|| !run.is_local(f.store.deployment.as_str())
			|| !access.run_visible(run.metadata()).await?
			|| super::judge::run_revoked(&mut **access.tx, &access.identity.tenant, run.id).await?
		{
			continue;
		}
		let mut visible_images = Vec::new();
		for image in run.context.accepted_page_images {
			if let PageImageOrigin::Drive { entry_id, .. } = image.origin
				&& !crate::apps::drives::repository::source_visible(access, entry_id).await?
			{
				continue;
			}
			if !visible_images.contains(&image) {
				visible_images.push(image);
			}
		}
		entries.push((origin, visible_images));
	}
	Ok(AuthorizedImageEvidence { entries })
}

/// Whether `who` still owes any original page-image delivery under
/// `requirements`, considering only verified live and preserved historical
/// views in `authorized` (#1593, ADR 0238 §6).
pub(super) fn has_unsatisfied_image_evidence_for(
	exec: &ItemExecution,
	requirements: &[EvidenceRequirement],
	authorized: &AuthorizedImageEvidence,
	who: &str,
) -> bool {
	requirements.iter().any(|req| match req {
		EvidenceRequirement::IndependentReading {
			source,
			page,
			participants,
		} if participants.iter().any(|p| p == who) => !exec.readings.iter().rev().any(|r| {
			r.participant == who
				&& matches_source(source, &r.image.origin.source_ref())
				&& r.image.page == *page
				&& exec.reading_source(who, &r.origin)
				&& authorized.has_authorized_reading(&r.origin, &r.image)
		}),
		EvidenceRequirement::PageImage {
			source,
			page,
			participant,
		} if participant == who => !authorized.has_authorized_page_image(source, *page),
		_ => false,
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
			} => {
				let mut runs = BTreeSet::new();
				let mut shared = None;
				for id in participants {
					let Some(r) = committed_reading(exec, readings, id, source, *page) else {
						return true;
					};
					if !runs.insert(r.origin.run) {
						return true;
					}
					let read = version(&r.image);
					if *shared.get_or_insert(read) != read {
						return true;
					}
				}
				false
			}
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
	QueueNotice::IndependentReading {
		pages: json!(selectors),
	}
	.notice()
	.render()
}

pub(super) struct Submitted {
	pub receipt: IndependentReadingReceipt,
	/// The readers, with their Runs, that must read the page again.
	pub outdated: Vec<(String, Uuid)>,
	/// The `(source, page)` whose submission withdrew `outdated` readings.
	pub page: (MediaSourceRef, u32),
}

/// What tells two versions of a page image apart.
fn version(image: &PageImageSelection) -> (&PageImageOrigin, &str, &str) {
	(&image.origin, &image.source_digest, &image.page_image)
}

/// The page image the Run saw last.
fn viewed<'a>(run: &'a Run, source: &MediaSourceRef, page: u32) -> Option<&'a PageImageSelection> {
	run.context
		.accepted_page_images
		.iter()
		.rev()
		.find(|image| image.origin.source_ref() == *source && image.page == page)
}

/// Whether the page image a submission transcribes still shows the file as it
/// is now. Only a Drive file changes under its name.
pub(super) async fn is_current(access: &mut Access, run: &Run, input: &Value) -> Result<bool> {
	let selector = &input["independent_reading"];
	let (Ok(source), Some(page)) = (
		serde_json::from_value::<MediaSourceRef>(selector["source"].clone()),
		selector["page"]
			.as_u64()
			.and_then(|n| u32::try_from(n).ok()),
	) else {
		return Ok(true); // `submit` refuses it.
	};
	let Some(PageImageOrigin::Drive { entry_id, .. }) =
		viewed(run, &source, page).map(|image| &image.origin)
	else {
		return Ok(true);
	};
	crate::apps::drives::repository::is_live_entry(access, *entry_id).await
}

pub(super) fn submit(
	exec: &ItemExecution,
	prog: &mut aidash_domain::topology::journal::ItemExecutionProgress,
	run: &Run,
	who: &str,
	op: &str,
	input: &Value,
	current: bool,
) -> Result<Submitted> {
	let origin = exec
		.participants
		.get(who)
		.and_then(ItemParticipant::source)
		.filter(|s| s.run == run.id && s.task == run.task_id)
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		))?;
	if op != "work_return"
		|| input.get("files").is_some()
		|| !input["result"].is_null()
		|| input["continue_work"] == true
		|| !input["request_id"].is_null()
		|| !input["question"].is_null()
	{
		return Err(Error::ToolRefused(
			QueueRefusal::ReadingBeforeRouting.refused(),
		));
	}
	let selector = &input["independent_reading"];
	let target: MediaSourceRef = serde_json::from_value(selector["source"].clone())
		.map_err(|_| Error::ToolRefused(QueueRefusal::ReadingSourceUnstructured.refused()))?;
	let source = EvidenceSource::Bound(target.clone());
	let page = selector["page"]
		.as_u64()
		.and_then(|n| u32::try_from(n).ok())
		.ok_or_else(|| Error::Invalid("the page selector needs a page number".into()))?;
	let text = input["content"]
		.as_str()
		.filter(|t| !t.trim().is_empty())
		.ok_or_else(|| Error::Invalid("the reading needs content".into()))?;
	let assigned = pages(exec, who)
		.iter()
		.any(|(s, p)| *p == page && matches_source(s, &target));
	if !assigned
		|| !run
			.context
			.independent_pages
			.contains(&(target.clone(), page))
		|| committed(exec, &exec.readings, who, &source, page)
	{
		return Err(Error::ToolRefused(
			QueueRefusal::ReadingNotAssigned.refused(),
		));
	}
	let image = viewed(run, &target, page)
		.ok_or_else(|| Error::ToolRefused(QueueRefusal::PageImageNotViewed.refused()))?;
	// Readers compare one version of a page. When the file changed between two
	// readings, the reader of the older version starts over; otherwise both would
	// wait for a version that the other can never commit.
	let other_version = |r: &FirstReading| {
		r.participant != who
			&& r.image.origin.source_ref() == target
			&& r.image.page == page
			&& version(&r.image) != version(image)
			&& exec.reading_source(&r.participant, &r.origin)
	};
	let outdated: Vec<_> = prog
		.readings
		.iter()
		.filter(|r| other_version(r))
		.map(|r| (r.participant.clone(), r.origin.run))
		.collect();
	if !outdated.is_empty() && !current {
		return Err(Error::ToolRefused(
			QueueRefusal::PageImageOutdated.refused(),
		));
	}
	prog.readings.retain(|r| !other_version(r));
	for (reader, _) in &outdated {
		super::push_progress_event(
			prog,
			"reading_withdrawn",
			Some(reader.clone()),
			None,
			None,
			None,
			None,
			Some("The page changed before every reader had committed it.".into()),
		);
	}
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
	Ok(Submitted {
		receipt: receipt(exec, prog, who),
		outdated,
		page: (target, page),
	})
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
	release_with_wake(access, run_id, true).await
}

pub(super) async fn release_self(access: &mut Access, run_id: Uuid) -> Result<()> {
	release_with_wake(access, run_id, false).await
}

async fn release_with_wake(access: &mut Access, run_id: Uuid, wake: bool) -> Result<()> {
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
	if wake {
		// Wake a peer parked in WaitingForPeers even when it has no deferred notice.
		RunInput::request_wake(&mut **access.tx, run_id, "independent_reading_released").await?;
	}
	Ok(())
}

/// Extend a live isolated reader's `independent_pages` when an additional
/// preserved page is withdrawn after the successor Run already started (#1593).
pub(super) async fn assign_page(
	access: &mut Access,
	run_id: Uuid,
	target: &MediaSourceRef,
	page: u32,
) -> Result<bool> {
	let mut run = RunInput::queue_receiver(&mut **access.tx, run_id).await?;
	let assignment = (target.clone(), page);
	if run.context.independent_pages.contains(&assignment) {
		return Ok(false);
	}
	run.context.independent_pages.push(assignment);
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
	Ok(true)
}

#[cfg(test)]
mod tests {
	use super::{super::fixtures, *};
	use IndependentReadingReceipt::*;

	fn result_waiting() -> IndependentReadingReceipt {
		WaitingForPeers {
			wait_seconds: aidash_domain::BoundedWaitSeconds::TEAM_CEILING,
		}
	}
	#[rstest::rstest]
	#[case::qualified(false)]
	#[case::recovered_legacy_assignment(true)]
	fn both_readers_must_commit_both_pages_before_release(#[case] legacy: bool) {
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
					source: if legacy {
						EvidenceSource::LegacyUnqualified(path.into())
					} else {
						EvidenceSource::Bound(MediaSourceRef::drive(node, path).unwrap())
					},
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
			messages: vec![aidash_domain::agent_result::NoticeText::agent("compare")],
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
		// On migration, keep A's completed evidence with its original
		// source. Replacing B must restore the barrier even when B's
		// obsolete receipts are still in a replayed progress projection.
		let origin = exec.participants.remove("a").unwrap().source().unwrap();
		exec.preserved_readers
			.entry("a".into())
			.or_default()
			.insert(Uuid::new_v4(), origin);
		exec.participants.get_mut("b").unwrap().run = Some(Uuid::new_v4());
		assert!(remaining(&exec, "a").is_empty());
		assert_eq!(remaining(&exec, "b").len(), 2);
		assert!(waiting(&exec, "b"));
		let replacement = exec.participants["b"].source().unwrap();
		for reading in exec.readings.iter_mut().filter(|r| r.participant == "b") {
			reading.origin = replacement.clone();
		}
		assert!(!waiting(&exec, "b"));
		exec.preserved_readers.clear();
		assert!(waiting(&exec, "b"));
	}

	#[test]
	fn a_reader_of_an_older_version_reads_the_page_again() {
		let source = MediaSourceRef::drive("able-oak-abcd1234", "book.pdf").unwrap();
		let mut exec = ItemExecution::new("item", BTreeSet::new());
		let document = serde_json::from_value(json!({
			"participants": [], "threads": [], "entry_points": [], "exit_points": [],
			"why_entry_exit": "Readings only"
		}))
		.unwrap();
		let mut pin = fixtures::pin(&document);
		pin.evidence_requirements
			.push(EvidenceRequirement::IndependentReading {
				source: EvidenceSource::Bound(source.clone()),
				participants: vec!["a".into(), "b".into()],
				page: 1,
			});
		fixtures::start(&mut exec, pin);
		let mut runs = BTreeMap::new();
		for who in ["a", "b"] {
			let task = Uuid::new_v4();
			let mut run = Run {
				id: Uuid::new_v4(),
				task_id: task,
				thread_id: Uuid::new_v4(),
				node: "brave-otter-k3m9q2xa".parse().unwrap(),
				home_node: "aidash://journal".into(),
				agent_id: "reader".into(),
				agent_version: "1.0.0".into(),
				state_version: Default::default(),
				state: aidash_domain::run_state::RunState::Thinking(Default::default()),
				recovery: Default::default(),
				control: aidash_domain::RunControl::Active,
				context: Default::default(),
				step: 0,
				revision: 1,
				observed_input_seq: 0,
				ledger_worker_ready: true,
				control_revision: 0,
				control_source: Default::default(),
				causes: Default::default(),
				lease_owner: None,
				updated_at: chrono::Utc::now(),
			};
			run.context.independent_pages = vec![(source.clone(), 1)];
			exec.participants.insert(
				who.into(),
				ItemParticipant {
					name: who.into(),
					kind: ItemParticipantKind::Agent,
					task,
					run: Some(run.id),
					status: ItemParticipantStatus::Working,
					attempts: 1,
					wait_reason: None,
					role_prompt: None,
					external_agent: None,
				},
			);
			runs.insert(who, run);
		}
		let (old, new) = (Uuid::new_v4(), Uuid::new_v4());
		// The file changes from `old` to `new` after both readers viewed `old`, or one did.
		let mut read = |who: &str, viewed: Uuid| {
			let run = runs.get_mut(who).unwrap();
			run.context.accepted_page_images.push(PageImageSelection {
				origin: PageImageOrigin::Drive {
					node: "able-oak-abcd1234".into(),
					path: "book.pdf".into(),
					entry_id: viewed,
				},
				source_digest: viewed.to_string(),
				page_image: format!("png-{viewed}"),
				visual: None,
				page: 1,
			});
			let input =
				json!({"content": "text", "independent_reading": {"source": source, "page": 1}});
			let mut prog = ItemExecutionProgress::from_execution(&exec);
			let result = submit(
				&exec,
				&mut prog,
				run,
				who,
				"work_return",
				&input,
				viewed == new,
			);
			if result.is_ok() {
				prog.apply_to(&mut exec);
			}
			let readings = exec.readings.len();
			result.map(|done| {
				let outdated: Vec<_> = done.outdated.into_iter().map(|(who, _)| who).collect();
				(done.receipt, outdated, readings)
			})
		};
		assert_eq!(read("a", old).unwrap(), (result_waiting(), vec![], 1));
		// The newer version wins, and only the other reader starts over.
		assert_eq!(
			read("b", new).unwrap(),
			(result_waiting(), vec!["a".to_owned()], 1)
		);
		// The same old image is refused instead of withdrawing the current reading.
		assert!(matches!(
			read("a", old),
			Err(Error::ToolRefused(refusal)) if refusal == QueueRefusal::PageImageOutdated.refused()
		));
		assert_eq!(read("a", new).unwrap(), (AllReleased, vec![], 2));
	}

	#[test]
	fn has_unsatisfied_image_evidence_preserves_completed_readers_and_flags_outstanding() {
		let source = MediaSourceRef::drive("able-oak-abcd1234", "book.pdf").unwrap();
		let mut exec = ItemExecution::new("item", BTreeSet::new());
		let document = serde_json::from_value(json!({
			"participants": [], "threads": [], "entry_points": [], "exit_points": [],
			"why_entry_exit": "Readings and page image"
		}))
		.unwrap();
		let mut pin = fixtures::pin(&document);
		pin.evidence_requirements
			.push(EvidenceRequirement::IndependentReading {
				source: EvidenceSource::Bound(source.clone()),
				participants: vec!["a".into(), "b".into()],
				page: 1,
			});
		pin.evidence_requirements
			.push(EvidenceRequirement::PageImage {
				source: EvidenceSource::Bound(source.clone()),
				page: 1,
				participant: "c".into(),
			});
		fixtures::start(&mut exec, pin);
		let make_run = |exec: &mut ItemExecution, who: &str| {
			let task = Uuid::new_v4();
			let run = Run {
				id: Uuid::new_v4(),
				task_id: task,
				thread_id: Uuid::new_v4(),
				node: "brave-otter-k3m9q2xa".parse().unwrap(),
				home_node: "aidash://journal".into(),
				agent_id: "reader".into(),
				agent_version: "1.0.0".into(),
				state_version: Default::default(),
				state: aidash_domain::run_state::RunState::Thinking(Default::default()),
				recovery: Default::default(),
				control: aidash_domain::RunControl::Active,
				context: Default::default(),
				step: 0,
				revision: 1,
				observed_input_seq: 0,
				ledger_worker_ready: true,
				control_revision: 0,
				control_source: Default::default(),
				causes: Default::default(),
				lease_owner: None,
				updated_at: chrono::Utc::now(),
			};
			exec.participants.insert(
				who.into(),
				ItemParticipant {
					name: who.into(),
					kind: ItemParticipantKind::Agent,
					task,
					run: Some(run.id),
					status: ItemParticipantStatus::Working,
					attempts: 1,
					wait_reason: None,
					role_prompt: None,
					external_agent: None,
				},
			);
			run
		};
		let mut run_a = make_run(&mut exec, "a");
		let run_b = make_run(&mut exec, "b");
		let mut run_c = make_run(&mut exec, "c");
		let auth = |pairs: &[(ItemSource, &Run)]| AuthorizedImageEvidence {
			entries: pairs
				.iter()
				.map(|(origin, run)| (origin.clone(), run.context.accepted_page_images.clone()))
				.collect(),
		};
		let origin_a = exec.participants["a"].source().unwrap();
		let origin_b = exec.participants["b"].source().unwrap();
		let origin_c = exec.participants["c"].source().unwrap();
		assert!(has_unsatisfied_image_evidence_for(
			&exec,
			exec.evidence_requirements(),
			&auth(&[(origin_a.clone(), &run_a)]),
			"a",
		));
		assert!(has_unsatisfied_image_evidence_for(
			&exec,
			exec.evidence_requirements(),
			&auth(&[(origin_b.clone(), &run_b)]),
			"b",
		));
		assert!(has_unsatisfied_image_evidence_for(
			&exec,
			exec.evidence_requirements(),
			&auth(&[(origin_c.clone(), &run_c)]),
			"c",
		));

		let image = PageImageSelection {
			origin: PageImageOrigin::Drive {
				node: "able-oak-abcd1234".into(),
				path: "book.pdf".into(),
				entry_id: Uuid::new_v4(),
			},
			source_digest: "v1".into(),
			page_image: "png-1".into(),
			visual: None,
			page: 1,
		};
		run_a.context.record_accepted_page_images(&[image.clone()]);
		exec.readings.push(FirstReading {
			origin: origin_a.clone(),
			participant: "a".into(),
			image: image.clone(),
			text: "page 1".into(),
		});
		// Reader A's required image reading is durably committed; B and C still owe theirs.
		assert!(!has_unsatisfied_image_evidence_for(
			&exec,
			exec.evidence_requirements(),
			&auth(&[(origin_a.clone(), &run_a)]),
			"a",
		));
		assert!(has_unsatisfied_image_evidence_for(
			&exec,
			exec.evidence_requirements(),
			&auth(&[(origin_b, &run_b)]),
			"b",
		));
		assert!(has_unsatisfied_image_evidence_for(
			&exec,
			exec.evidence_requirements(),
			&auth(&[(origin_c.clone(), &run_c)]),
			"c",
		));

		// Even after migration removes A's active participant row, preserved A stays satisfied
		// when its original Run remains authorized, and fails closed when revoked/excluded.
		exec.participants.remove("a");
		exec.preserved_readers
			.entry("a".into())
			.or_default()
			.insert(Uuid::new_v4(), origin_a.clone());
		assert!(!has_unsatisfied_image_evidence_for(
			&exec,
			exec.evidence_requirements(),
			&auth(&[(origin_a, &run_a)]),
			"a",
		));
		assert!(has_unsatisfied_image_evidence_for(
			&exec,
			exec.evidence_requirements(),
			&AuthorizedImageEvidence::default(),
			"a",
		));

		// PageImage seat C stays satisfied across a successor Run with empty accepted views
		// as long as its preserved origin remains authorized, and fails closed if revoked.
		run_c.context.record_accepted_page_images(&[image]);
		exec.participants.remove("c");
		exec.preserved_readers
			.entry("c".into())
			.or_default()
			.insert(Uuid::new_v4(), origin_c.clone());
		let succ_c = make_run(&mut exec, "c");
		let succ_origin_c = exec.participants["c"].source().unwrap();
		assert!(!has_unsatisfied_image_evidence_for(
			&exec,
			exec.evidence_requirements(),
			&auth(&[(succ_origin_c.clone(), &succ_c), (origin_c, &run_c)]),
			"c",
		));
		assert!(has_unsatisfied_image_evidence_for(
			&exec,
			exec.evidence_requirements(),
			&auth(&[(succ_origin_c, &succ_c)]),
			"c",
		));
	}

	#[test]
	fn sequential_withdrawals_of_preserved_multipage_reader_report_each_withdrawn_page() {
		let source = MediaSourceRef::Reference {
			path: "books/book.pdf".into(),
		};
		let mut exec = ItemExecution::new("item", BTreeSet::new());
		let document = serde_json::from_value(json!({
			"participants": [], "threads": [], "entry_points": [], "exit_points": [],
			"why_entry_exit": "Multi-page preserved withdrawal"
		}))
		.unwrap();
		let mut pin = fixtures::pin(&document);
		for page in [1, 2] {
			pin.evidence_requirements
				.push(EvidenceRequirement::IndependentReading {
					source: EvidenceSource::Bound(source.clone()),
					participants: vec!["a".into(), "b".into()],
					page,
				});
		}
		fixtures::start(&mut exec, pin);
		let old_a = aidash_domain::topology::work_queue::execution::ItemSource {
			task: Uuid::new_v4(),
			run: Uuid::new_v4(),
			attempt: 1,
		};
		exec.preserved_readers
			.entry("a".into())
			.or_default()
			.insert(Uuid::new_v4(), old_a.clone());
		for page in [1, 2] {
			exec.readings.push(FirstReading {
				origin: old_a.clone(),
				participant: "a".into(),
				image: PageImageSelection {
					origin: PageImageOrigin::Reference {
						path: "books/book.pdf".into(),
					},
					source_digest: "v1".into(),
					page_image: format!("png-{page}-v1"),
					visual: None,
					page,
				},
				text: format!("old page {page}"),
			});
		}
		let make_run = |pages: Vec<(MediaSourceRef, u32)>| {
			let task = Uuid::new_v4();
			let mut run = Run {
				id: Uuid::new_v4(),
				task_id: task,
				thread_id: Uuid::new_v4(),
				node: "brave-otter-k3m9q2xa".parse().unwrap(),
				home_node: "aidash://journal".into(),
				agent_id: "reader".into(),
				agent_version: "1.0.0".into(),
				state_version: Default::default(),
				state: aidash_domain::run_state::RunState::Thinking(Default::default()),
				recovery: Default::default(),
				control: aidash_domain::RunControl::Active,
				context: Default::default(),
				step: 0,
				revision: 1,
				observed_input_seq: 0,
				ledger_worker_ready: true,
				control_revision: 0,
				control_source: Default::default(),
				causes: Default::default(),
				lease_owner: None,
				updated_at: chrono::Utc::now(),
			};
			run.context.independent_pages = pages;
			(task, run)
		};
		let (task_b, mut run_b) = make_run(vec![(source.clone(), 1), (source.clone(), 2)]);
		for page in [1, 2] {
			run_b.context.accepted_page_images.push(PageImageSelection {
				origin: PageImageOrigin::Reference {
					path: "books/book.pdf".into(),
				},
				source_digest: "v2".into(),
				page_image: format!("png-{page}-v2"),
				visual: None,
				page,
			});
		}
		exec.participants.insert(
			"b".into(),
			ItemParticipant {
				name: "b".into(),
				kind: ItemParticipantKind::Agent,
				task: task_b,
				run: Some(run_b.id),
				status: ItemParticipantStatus::Working,
				attempts: 1,
				wait_reason: None,
				role_prompt: None,
				external_agent: None,
			},
		);

		// Peer B submits v2 page 1 -> withdraws preserved A page 1.
		let mut prog = ItemExecutionProgress::from_execution(&exec);
		let first = submit(
			&exec,
			&mut prog,
			&run_b,
			"b",
			"work_return",
			&json!({"content":"new 1","independent_reading":{"source":source,"page":1}}),
			true,
		)
		.unwrap();
		prog.apply_to(&mut exec);
		assert_eq!(first.receipt, MorePages);
		assert_eq!(first.outdated, vec![("a".to_owned(), old_a.run)]);
		assert_eq!(first.page, (source.clone(), 1));

		// Successor A starts assigned only page 1 (the sole page withdrawn so far).
		let (task_a, mut succ_a) = make_run(vec![(source.clone(), 1)]);
		for page in [1, 2] {
			succ_a
				.context
				.accepted_page_images
				.push(PageImageSelection {
					origin: PageImageOrigin::Reference {
						path: "books/book.pdf".into(),
					},
					source_digest: "v2".into(),
					page_image: format!("png-{page}-v2"),
					visual: None,
					page,
				});
		}
		exec.participants.insert(
			"a".into(),
			ItemParticipant {
				name: "a".into(),
				kind: ItemParticipantKind::Agent,
				task: task_a,
				run: Some(succ_a.id),
				status: ItemParticipantStatus::Working,
				attempts: 1,
				wait_reason: None,
				role_prompt: None,
				external_agent: None,
			},
		);

		// Peer B submits v2 page 2 -> withdraws preserved A page 2 while succ_a is live.
		let mut prog = ItemExecutionProgress::from_execution(&exec);
		let second = submit(
			&exec,
			&mut prog,
			&run_b,
			"b",
			"work_return",
			&json!({"content":"new 2","independent_reading":{"source":source,"page":2}}),
			true,
		)
		.unwrap();
		prog.apply_to(&mut exec);
		assert_eq!(second.receipt, result_waiting());
		assert_eq!(second.outdated, vec![("a".to_owned(), old_a.run)]);
		assert_eq!(second.page, (source.clone(), 2));

		// Without extending independent_pages, page 2 is rejected as ReadingNotAssigned.
		let mut prog = ItemExecutionProgress::from_execution(&exec);
		assert!(matches!(
			submit(
				&exec,
				&mut prog,
				&succ_a,
				"a",
				"work_return",
				&json!({"content":"a new 2","independent_reading":{"source":source,"page":2}}),
				true,
			),
			Err(Error::ToolRefused(refusal)) if refusal == QueueRefusal::ReadingNotAssigned.refused()
		));

		// Extending succ_a.context.independent_pages with second.page unblocks the barrier.
		succ_a.context.independent_pages.push(second.page);
		let mut prog = ItemExecutionProgress::from_execution(&exec);
		let a1 = submit(
			&exec,
			&mut prog,
			&succ_a,
			"a",
			"work_return",
			&json!({"content":"a new 1","independent_reading":{"source":source,"page":1}}),
			true,
		)
		.unwrap();
		prog.apply_to(&mut exec);
		assert_eq!(a1.receipt, MorePages);
		let mut prog = ItemExecutionProgress::from_execution(&exec);
		let a2 = submit(
			&exec,
			&mut prog,
			&succ_a,
			"a",
			"work_return",
			&json!({"content":"a new 2","independent_reading":{"source":source,"page":2}}),
			true,
		)
		.unwrap();
		prog.apply_to(&mut exec);
		assert_eq!(a2.receipt, AllReleased);
	}
}
