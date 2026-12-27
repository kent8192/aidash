//! Item-local evidence assembled with the creator's current read authority (ADR 0211).
use super::{
	Access, Error, Federation, ItemExecution, JudgeCandidate, Result, Run, TenancyScope, goals,
	json, packet, storage,
};
use crate::apps::execution::{models::RunInput, repositories::goal_evidence};
use aidash_domain::{
	goal::{Judgment, Verdict},
	registry::rules::digest,
	settlement::Sha256Digest,
	topology::EvidenceRequirement as Requirement,
};
use aidash_domain::{
	media::{MediaSourceRef, PageImageSelection},
	topology::{EvidenceSource, HandoffOperation},
};
use serde_json::Value;

#[derive(serde::Serialize)]
struct AcceptedImage {
	participant: String,
	source: MediaSourceRef,
	page: u32,
	source_digest: String,
	image_digest: String,
	#[serde(skip)]
	selection: PageImageSelection,
}
fn resolve(source: &EvidenceSource, page: u32, images: &[AcceptedImage]) -> Result<MediaSourceRef> {
	match source {
		EvidenceSource::Bound(target) => Ok(target.clone()),
		EvidenceSource::Input => Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		)),
		EvidenceSource::LegacyUnqualified(path) => {
			let drive = MediaSourceRef::legacy_drive(path);
			let mut candidates = images.iter().filter(|i| {
				i.page == page
					&& drive.as_ref().map_or_else(
						|| i.source.location() == path.trim_matches('/'),
						|d| d == &i.source,
					)
			});
			let first = candidates.next().ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
			if candidates.any(|other| other.selection.origin != first.selection.origin) {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
			Ok(first.source.clone())
		}
	}
}

async fn accepted_images(
	access: &mut Access,
	name: &str,
	run: &Run,
	images: &mut Vec<AcceptedImage>,
) -> Result<()> {
	for image in &run.context.accepted_page_images {
		if let aidash_domain::media::PageImageOrigin::Drive { entry_id, .. } = image.origin
			&& !crate::apps::drives::repository::source_visible(access, entry_id).await?
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::DriveAccessDenied,
			));
		}
		images.push(AcceptedImage {
			participant: name.to_owned(),
			source: image.origin.source_ref(),
			page: image.page,
			source_digest: image.source_digest.clone(),
			image_digest: image.page_image.clone(),
			selection: image.clone(),
		});
	}
	Ok(())
}

/// Use the same identity rule as judgment, under the reader's own lease.
/// Never expose a peer's history, image or answer to the reader.
pub(crate) async fn independent_page_origins(
	access: &mut Access,
	f: &Federation,
	reader: &Run,
) -> Result<Option<Vec<(MediaSourceRef, u32)>>> {
	use super::super::{card_of_task_in, participant_location, readings};
	let Some(card) = card_of_task_in(&mut **access.tx, reader.task_id).await? else {
		return Ok(None);
	};
	let Some(saved) = super::super::super::saved(access, card).await? else {
		return Ok(None);
	};
	let Some((queue, item, who)) = participant_location(&saved.runtime, reader.task_id) else {
		return Ok(None);
	};
	let Some(exec) = saved
		.runtime
		.queues
		.get(&queue)
		.and_then(|q| q.executions.get(&item))
	else {
		return Ok(None);
	};
	if exec.phase.is_terminal()
		|| exec.participants.get(&who).and_then(|p| p.run) != Some(reader.id)
	{
		return Ok(None);
	}
	let assignments = readings::pages(exec, &who);
	let mut images = Vec::new();
	for (name, participant) in &exec.participants {
		let Some(source) = participant.source() else {
			continue;
		};
		let run = RunInput::read_run(&mut **access.tx, source.run).await?;
		if run.task_id != source.task
			|| !run.is_local(f.store.deployment.as_str())
			|| !access.run_visible(run.metadata()).await?
			|| storage::run_revoked(&mut **access.tx, &access.identity.tenant, run.id).await?
		{
			return Ok(None);
		}
		accepted_images(access, name, &run, &mut images).await?;
	}
	bind_assignments(&reader.context, &assignments, &images)
}

fn bind_assignments(
	context: &aidash_domain::context::Context,
	assignments: &[(EvidenceSource, u32)],
	images: &[AcceptedImage],
) -> Result<Option<Vec<(MediaSourceRef, u32)>>> {
	let mut pages = Vec::new();
	for (path, page) in &context.unresolved_independent_pages {
		let source = EvidenceSource::LegacyUnqualified(path.clone());
		if !assignments.contains(&(source.clone(), *page)) {
			return Ok(None);
		}
		let target = resolve(&source, *page, images)?;
		if !matches!(target, MediaSourceRef::Drive { .. }) {
			return Ok(None);
		}
		pages.push((target, *page));
	}
	Ok(Some(pages))
}

use std::collections::{BTreeMap, BTreeSet};

pub(in super::super) const STALE_MANIFEST: &str = "STORAGE_MANIFEST_STALE";

/// The files changed since they were read, or are still being saved.
pub(super) fn is_stale(error: &Error) -> bool {
	matches!(error, Error::Conflict(message) if message == STALE_MANIFEST)
}

/// The Runner could not answer for a live Pod's files.
pub(super) fn is_runner_outage(error: &Error) -> bool {
	matches!(error, Error::Upstream(failure)
		if failure.service == aidash_application::upstream::Service::Runner)
}

/// `data` without where each verified file was read. The same bytes are the
/// same evidence whether a Pod served them or, once it stopped, its copy.
fn by_content(data: &Value) -> Value {
	let mut data = data.clone();
	for (list, file) in [
		("/aidash_item_evidence/checks", "/observation/file"),
		("/aidash_item_evidence/verified_read_backs", "/file"),
	] {
		for entry in data
			.pointer_mut(list)
			.and_then(Value::as_array_mut)
			.into_iter()
			.flatten()
		{
			if let Some(file) = entry.pointer_mut(file).and_then(Value::as_object_mut) {
				file.remove("version");
				file.remove("source");
			}
		}
	}
	data
}

pub(super) struct Snapshot {
	pub data: Value,
	pub history: Value,
	pub fingerprint: String,
	pub failures: Vec<(Option<String>, String)>,
}

impl Snapshot {
	/// Digest of what the judge was shown.
	pub fn digest(&self) -> Sha256Digest {
		Sha256Digest::of(&[
			self.data.to_string().as_bytes(),
			self.history.to_string().as_bytes(),
		])
	}
	pub fn refusal(&self) -> Option<Judgment> {
		(!self.failures.is_empty()).then(|| Judgment {
			verdict: Verdict::NotYet,
			reason: self
				.failures
				.iter()
				.map(|(_, gap)| gap.as_str())
				.collect::<Vec<_>>()
				.join(" ")
				.chars()
				.take(aidash_domain::goal::MAX_REASON_CHARACTERS)
				.collect(),
		})
	}

	pub fn targets(&self, exec: &ItemExecution) -> BTreeSet<String> {
		self.failures
			.iter()
			.filter_map(|(id, _)| id.as_ref().or(exec.last_exit_participant.as_ref()).cloned())
			.collect()
	}
}

fn handoff(
	exec: &ItemExecution,
	from: &str,
	to: &str,
	operation: &HandoffOperation,
) -> Option<Value> {
	let start = [from, to]
		.into_iter()
		.filter_map(|id| exec.participant_start.get(id))
		.max()
		.copied()
		.unwrap_or(0);
	let eligible = |e: &&aidash_domain::topology::work_queue::QueueEvent| e.seq >= start;
	use HandoffOperation::*;
	let reply = *operation == WorkReturn;
	if reply && exec.phase == aidash_domain::topology::work_queue::execution::ItemPhase::Cancelled {
		return None;
	}
	let ask = if reply {
		let e = exec.history.iter().rev().filter(eligible).find(|e| {
			e.operation == "ask"
				&& e.from.as_deref() == Some(to)
				&& (e.to.as_deref() == Some(from)
					|| exec.history.iter().any(|r| {
						r.seq > e.seq
							&& r.request_id == e.request_id
							&& r.from.as_deref() == Some(from)
							&& r.to.as_deref() == Some(to)
							&& matches!(r.operation.as_str(), "host_return" | "work_return")
					}))
		})?;
		if let Some(doc) = exec.pinned_document()
			&& !aidash_domain::topology::evidence::reply_route(
				doc,
				&exec.entries,
				to,
				e.to.as_deref()?,
				from,
			) {
			return None;
		}
		Some((e.seq, e.request_id.as_deref()?))
	} else {
		None
	};
	let found = exec.history.iter().rev().filter(eligible).find(|e| {
		e.from.as_deref() == Some(from)
			&& e.to
				.as_deref()
				.is_some_and(|ids| ids.split(',').any(|id| id == to))
			&& match ask {
				Some((seq, id)) => {
					matches!(e.operation.as_str(), "work_return" | "host_return")
						&& e.seq > seq && e.request_id.as_deref() == Some(id)
				}
				None if *operation == BackPass => e.operation == "back_pass",
				None if *operation == Pass => {
					e.operation == "pass"
						|| (e.operation == "host_return" && e.request_id.is_none())
				}
				None => *operation == Ask && e.operation == "ask" && e.request_id.is_some(),
			}
	})?;
	Some(
		json!({"sequence":found.seq,"request_id":found.request_id,"thread":found.thread,"action":found.operation}),
	)
}

fn same_page(
	a: &aidash_domain::media::PageImageSelection,
	b: &aidash_domain::media::PageImageSelection,
) -> bool {
	a == b
}

async fn submitted_file(
	f: &Federation,
	access: &mut Access,
	runs: &BTreeMap<String, Run>,
	path: &str,
	named: Option<&str>,
	read: bool,
	files: &storage::FetchedFiles,
) -> Result<Option<Value>> {
	let mut verified = None;
	for (name, run) in runs {
		if named.is_some_and(|id| id != name) {
			continue;
		}
		match storage::check(f, access, run, path, read && named.is_some(), files).await? {
			storage::Check::Verified(record) => {
				if verified
					.as_ref()
					.is_some_and(|v: &Value| v["file"]["digest"] != record["digest"])
				{
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::AuthorityChanged,
					));
				}
				verified = Some(
					json!({"file":record,"participant":name,"read_by":if read {Some(named.unwrap_or("host"))} else {None}}),
				);
			}
			storage::Check::Missing | storage::Check::Unread => {}
			storage::Check::Unavailable => {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ReadRecheckFailed,
				));
			}
			storage::Check::Stale => return Err(Error::Conflict(STALE_MANIFEST.into())),
		}
	}
	Ok(verified)
}

/// Use the same round-robin budget for planning and for the locked evidence packet.
fn read_back_paths(
	runs: &BTreeMap<String, Run>,
	output_dir: &str,
) -> (Vec<(String, String)>, usize) {
	let mut observed: Vec<_> = runs
		.iter()
		.map(|(name, run)| (name, storage::observed_paths(run, output_dir).into_iter()))
		.collect();
	let mut remaining = observed.iter().map(|(_, paths)| paths.len()).sum::<usize>();
	let mut selected = Vec::new();
	while selected.len() < 8 && remaining > 0 {
		for (name, paths) in &mut observed {
			if selected.len() == 8 {
				break;
			}
			if let Some(path) = paths.next() {
				selected.push(((*name).clone(), path));
				remaining -= 1;
			}
		}
	}
	(selected, remaining)
}

pub(in super::super) fn absolute_path_in(output_dir: &str, path: &str) -> String {
	if path.starts_with('/') {
		path.to_owned()
	} else {
		format!("{output_dir}{path}")
	}
}

fn absolute_path(c: &JudgeCandidate, path: &str) -> String {
	absolute_path_in(&c.output_dir, path)
}

/// Read the candidate's file evidence, from live Pods and saved trees, outside any database
/// transaction or judge lock.
pub(super) async fn prefetch(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	scope: &TenancyScope,
	c: &JudgeCandidate,
) -> Result<storage::FetchedFiles> {
	let mut runs = BTreeMap::new();

	for (name, p) in &c.exec.participants {
		let source = p.source().ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		let run = f.store.run(scope, source.run).await?;
		if run.task_id != source.task || run.id != source.run {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		runs.insert(name.clone(), run);
	}
	let mut paths_by_run: BTreeMap<String, Vec<String>> = BTreeMap::new();
	for (name, path) in read_back_paths(&runs, &c.output_dir).0 {
		paths_by_run.entry(name).or_default().push(path);
	}
	for requirement in c.exec.evidence_requirements() {
		if let Requirement::File { path, participant }
		| Requirement::ReadBack { path, participant } = requirement
		{
			let absolute = absolute_path(c, path);
			for name in runs.keys() {
				if participant.as_deref().is_none_or(|id| id == name) {
					paths_by_run
						.entry(name.clone())
						.or_default()
						.push(absolute.clone());
				}
			}
		}
	}
	if paths_by_run.is_empty() {
		return Ok(storage::FetchedFiles::default());
	}
	let creator = f.store.run(scope, c.creator_run_id).await?;
	let targets = crate::authorization::execution::with_run_access(
		outside,
		&f.store,
		&creator.metadata(),
		true,
		async |access| {
			let mut targets = Vec::new();
			for (name, paths) in &paths_by_run {
				if let Some(run) = runs.get(name) {
					targets.extend(storage::plan_files(f, access, run, paths).await?);
				}
			}
			Ok(targets)
		},
	)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;
	storage::fetch_files(outside, f, targets).await
}

/// Never combine the readers' permissions. A fresh access transaction rechecks transitive
/// reads even if a previous collection allowed the same Run. No Run history leaves this service.
pub(super) async fn collect(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	scope: &TenancyScope,
	c: &JudgeCandidate,
	nonblocking_lock: bool,
) -> Result<Snapshot> {
	let files = prefetch(outside, f, scope, c).await?;
	let creator = f.store.run(scope, c.creator_run_id).await?;
	// This reads the evidence and writes nothing, so it leaves the Card free.
	let metadata = creator.metadata();
	Access::scoped_with_setup(
		outside,
		async || {
			super::super::during_pass(
				nonblocking_lock,
				crate::authorization::execution::access_for_run(&f.store, &metadata, true),
			)
			.await
		},
		async |access| {
			crate::database::native::borrowed(assemble(f, scope, access, c, &files)).await
		},
	)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))
}

pub(super) async fn assemble(
	f: &Federation,
	scope: &TenancyScope,
	access: &mut Access,
	c: &JudgeCandidate,
	files: &storage::FetchedFiles,
) -> Result<Snapshot> {
	let exec = &c.exec;
	let mut shared = Vec::new();
	let exits = c.final_submitters();
	let mut runs = BTreeMap::new();
	let mut records = Vec::new();
	let mut order = Vec::new();
	let mut sources = Vec::new();
	let mut images = Vec::new();
	for (name, p) in &exec.participants {
		let source = p.source().ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		let task = goals::task(&mut **access.tx, source.task, false).await?;
		if task.parent_id != Some(c.item_task_id)
			|| name != &p.name
			|| (exec.participant_outputs.contains_key(name)
				&& exec.output_sources.get(name) != Some(&source))
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let run = RunInput::read_run(&mut **access.tx, source.run).await?;
		if run.task_id != source.task
			|| run.id != source.run
			|| !run.is_local(f.store.deployment.as_str())
			|| !access.run_visible(run.metadata()).await?
			|| storage::run_revoked(&mut **access.tx, &access.identity.tenant, run.id).await?
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ReadRecheckFailed,
			));
		}
		if exec.investigate {
			super::investigation::verify(access, &f.store, &run).await?;
			if exits.contains(name) {
				let context = aidash_domain::provider::ModelContext::Native(
					aidash_domain::projection::native::native_context(&run.context, &json!({})),
				);
				shared.push(json!({"participant":name,"run":run.id,"attempt":source.attempt,
                    "context":aidash_application::ports::execution::investigation::conversation(&context)}));
			}
		}
		let commands: Vec<_> = exec
			.evidence_requirements()
			.iter()
			.filter_map(|req| match req {
				Requirement::Command {
					command,
					participant,
				} => Some(
					participant
						.as_ref()
						.is_none_or(|id| id == name)
						.then(|| command.trim()),
				),
				_ => None,
			})
			.collect();
		let (record, positions) =
			goal_evidence::item_record(&f.store, scope, access, &run, &commands).await?;
		sources.push(
			json!({"participant":name,"task_id":source.task,"run_id":source.run,"attempt":source.attempt}),
		);
		accepted_images(access, name, &run, &mut images).await?;
		records.push((name.clone(), record));
		order.push(positions);
		runs.insert(name.clone(), run);
	}
	// A Migration can carry finished first readings or accepted `PageImage`
	// provenances across repeated recoveries, never a Run's other authority.
	// Verify every original parent, Run, current grant and image individually.
	// Do not let that Run satisfy new command/file requirements.
	let mut previous = BTreeMap::new();
	for (name, origins) in &exec.preserved_readers {
		let page_image_reqs: Vec<_> = exec
			.evidence_requirements()
			.iter()
			.filter_map(|req| match req {
				Requirement::PageImage {
					source,
					page,
					participant,
				} if participant == name
					&& !images.iter().any(|existing| {
						existing.participant == *name
							&& existing.page == *page
							&& super::super::readings::matches_source(source, &existing.source)
					}) =>
				{
					Some((source, *page))
				}
				_ => None,
			})
			.collect();
		let mut verified_origins = BTreeSet::new();
		// Pass 1: every origin referenced by an active FirstReading must pass all
		// provenance, locality, visibility, revocation, and Drive checks fail-closed.
		for (parent, origin) in origins.iter() {
			let has_readings = exec
				.readings
				.iter()
				.any(|r| r.participant == *name && r.origin == *origin);
			if !has_readings {
				continue;
			}
			let task = goals::task(&mut **access.tx, origin.task, false).await?;
			let run = RunInput::read_run(&mut **access.tx, origin.run).await?;
			if task.parent_id != Some(*parent)
				|| run.id != origin.run
				|| run.task_id != origin.task
				|| !run.is_local(f.store.deployment.as_str())
				|| !access.run_visible(run.metadata()).await?
				|| storage::run_revoked(&mut **access.tx, &access.identity.tenant, run.id).await?
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ReadRecheckFailed,
				));
			}
			for reading in exec
				.readings
				.iter()
				.filter(|r| r.participant == *name && r.origin == *origin)
			{
				let image = &reading.image;
				if !run.context.accepted_page_images.contains(image) {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::WrongScope,
					));
				}
				if let aidash_domain::media::PageImageOrigin::Drive { entry_id, .. } = image.origin
					&& !crate::apps::drives::repository::source_visible(access, entry_id).await?
				{
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::DriveAccessDenied,
					));
				}
				images.push(AcceptedImage {
					participant: name.clone(),
					source: image.origin.source_ref(),
					page: image.page,
					source_digest: image.source_digest.clone(),
					image_digest: image.page_image.clone(),
					selection: image.clone(),
				});
			}
			for &(req_source, req_page) in &page_image_reqs {
				for image in run.context.accepted_page_images.iter().filter(|img| {
					img.page == req_page
						&& super::super::readings::matches_source(
							req_source,
							&img.origin.source_ref(),
						)
				}) {
					if let aidash_domain::media::PageImageOrigin::Drive { entry_id, .. } =
						image.origin && !crate::apps::drives::repository::source_visible(
						access, entry_id,
					)
					.await?
					{
						continue;
					}
					let already_recorded = images.iter().any(|existing| {
						existing.participant == *name && existing.selection == *image
					});
					if !already_recorded {
						images.push(AcceptedImage {
							participant: name.clone(),
							source: image.origin.source_ref(),
							page: image.page,
							source_digest: image.source_digest.clone(),
							image_digest: image.page_image.clone(),
							selection: image.clone(),
						});
					}
				}
			}
			sources.push(json!({"participant":name, "task_id":origin.task, "run_id":origin.run, "attempt":origin.attempt, "original_item_task":parent}));
			previous.insert(run.id, run);
			verified_origins.insert(origin.run);
		}

		// Pass 2: satisfy any remaining standalone PageImage requirements from
		// verified historical origins, excluding superseded revoked/unauthorized
		// origins when a verified replacement satisfies the requirement, while
		// still failing closed if any requirement remains unsatisfied.
		if !page_image_reqs.is_empty() {
			let mut first_page_image_err: Option<Error> = None;
			for (parent, origin) in origins.iter() {
				if verified_origins.contains(&origin.run) {
					continue;
				}
				let remaining_reqs: Vec<_> = page_image_reqs
					.iter()
					.copied()
					.filter(|&(req_source, req_page)| {
						!images.iter().any(|existing| {
							existing.participant == *name
								&& existing.page == req_page
								&& super::super::readings::matches_source(
									req_source,
									&existing.source,
								)
						})
					})
					.collect();
				if remaining_reqs.is_empty() {
					break;
				}
				let task = goals::task(&mut **access.tx, origin.task, false).await?;
				let run = RunInput::read_run(&mut **access.tx, origin.run).await?;
				let has_matching_page_image =
					remaining_reqs.iter().any(|&(req_source, req_page)| {
						run.context.accepted_page_images.iter().any(|img| {
							img.page == req_page
								&& super::super::readings::matches_source(
									req_source,
									&img.origin.source_ref(),
								)
						})
					});
				if !has_matching_page_image {
					continue;
				}
				if task.parent_id != Some(*parent)
					|| run.id != origin.run
					|| run.task_id != origin.task
					|| !run.is_local(f.store.deployment.as_str())
					|| !access.run_visible(run.metadata()).await?
					|| storage::run_revoked(&mut **access.tx, &access.identity.tenant, run.id)
						.await?
				{
					first_page_image_err.get_or_insert(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::ReadRecheckFailed,
					));
					continue;
				}
				let mut contributed = false;
				for &(req_source, req_page) in &remaining_reqs {
					for image in run.context.accepted_page_images.iter().filter(|img| {
						img.page == req_page
							&& super::super::readings::matches_source(
								req_source,
								&img.origin.source_ref(),
							)
					}) {
						if let aidash_domain::media::PageImageOrigin::Drive { entry_id, .. } =
							image.origin && !crate::apps::drives::repository::source_visible(
							access, entry_id,
						)
						.await?
						{
							first_page_image_err.get_or_insert(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::DriveAccessDenied,
							));
							continue;
						}
						let already_recorded = images.iter().any(|existing| {
							existing.participant == *name && existing.selection == *image
						});
						if !already_recorded {
							images.push(AcceptedImage {
								participant: name.clone(),
								source: image.origin.source_ref(),
								page: image.page,
								source_digest: image.source_digest.clone(),
								image_digest: image.page_image.clone(),
								selection: image.clone(),
							});
						}
						contributed = true;
					}
				}
				if contributed {
					sources.push(json!({"participant":name, "task_id":origin.task, "run_id":origin.run, "attempt":origin.attempt, "original_item_task":parent}));
					previous.insert(run.id, run);
					verified_origins.insert(origin.run);
				}
			}
			let still_unsatisfied = page_image_reqs.iter().any(|&(req_source, req_page)| {
				!images.iter().any(|existing| {
					existing.participant == *name
						&& existing.page == req_page
						&& super::super::readings::matches_source(req_source, &existing.source)
				})
			});
			if still_unsatisfied && let Some(err) = first_page_image_err {
				return Err(err);
			}
		}
	}
	let mut replies = Vec::new();
	for (id, reply) in &exec.routed_replies {
		if !exec
			.participants
			.values()
			.any(|p| p.source().as_ref() == Some(&reply.recipient))
			|| exec.correction_links.values().any(|prior| prior == id)
		{
			continue;
		}
		let task = goals::task(&mut **access.tx, reply.task, false).await?;
		if !access.task_visible(&task).await? {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ReadRecheckFailed,
			));
		}
		if let Some(source) = reply.run {
			let run = RunInput::read_run(&mut **access.tx, source).await?;
			if run.task_id != reply.task || !access.run_visible(run.metadata()).await? {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ReadRecheckFailed,
				));
			}
		}
		replies.push(
			json!({"request_id":id,"sender":reply.sender,"task_id":reply.task,"text":reply.text}),
		);
	}
	let mut packet = packet::assemble(&records, exec.evidence_requirements(), &order)?;
	if packet.ambiguous {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	// Preserve the existing queues' ability to prove a read-back without asking
	// the model to infer a file requirement or shell command from written prose.
	let mut read_backs = Vec::new();
	let (paths, remaining) = read_back_paths(&runs, &c.output_dir);
	for (name, path) in paths {
		match storage::check(f, access, &runs[name.as_str()], &path, true, files).await {
			Ok(storage::Check::Verified(file)) => {
				read_backs.push(json!({"participant":name,"file":file}))
			}
			Ok(storage::Check::Missing | storage::Check::Unread) => {}
			Ok(storage::Check::Stale) => {
				return Err(Error::Conflict(STALE_MANIFEST.into()));
			}
			Ok(storage::Check::Unavailable)
			| Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => packet.omitted += 1,
			Err(e) => return Err(e),
		}
	}
	packet.omitted += remaining;
	let mut drafts = Vec::new();
	for requirement in exec.evidence_requirements() {
		let (observation, who, gap) = match requirement {
			Requirement::Command { .. } => continue,
			Requirement::File { path, participant }
			| Requirement::ReadBack { path, participant } => {
				let read = matches!(requirement, Requirement::ReadBack { .. });
				let absolute = absolute_path(c, path);
				let record = submitted_file(
					f,
					access,
					&runs,
					&absolute,
					participant.as_deref(),
					read,
					files,
				)
				.await?;
				(
					record,
					participant.clone(),
					if read {
						format!("Save and read back the complete current version of {path}.")
					} else {
						format!("Save the required file {path}.")
					},
				)
			}
			Requirement::Handoff {
				from,
				to,
				operation,
			} => (
				handoff(exec, from, to, operation),
				Some(from.clone()),
				format!("Complete the required {operation:?} from {from} to {to}."),
			),
			Requirement::PageImage {
				source,
				page,
				participant,
			} => {
				let source = resolve(source, *page, &images)?;
				let image = images.iter().rev().find(|i| {
					i.participant == *participant && i.source == source && i.page == *page
				});
				(
					image.map(|i| json!(i)),
					Some(participant.clone()),
					format!("Read {source} page {page} as an image."),
				)
			}
			Requirement::IndependentReading {
				source,
				page,
				participants,
			} => {
				let source = resolve(source, *page, &images)?;
				let mut original = None;
				let mut ids = BTreeSet::new();
				for id in participants {
					let reading = exec
						.readings
						.iter()
						.find(|r| {
							r.participant == *id
								&& r.image.origin.source_ref() == source
								&& r.image.page == *page && exec.reading_source(id, &r.origin)
						})
						.ok_or(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						))?;
					let run = runs
						.get(id)
						.filter(|run| run.id == reading.origin.run)
						.or_else(|| previous.get(&reading.origin.run))
						.ok_or(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						))?;
					if !ids.insert(run.id)
						|| !run.context.accepted_page_images.contains(&reading.image)
						|| original.is_some_and(|other| !same_page(other, &reading.image))
					{
						return Err(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::WrongScope,
						));
					}
					original = Some(&reading.image);
					drafts.push(
						json!({"participant":id,"source":source,"page":page,"text":reading.text,"run_id":reading.origin.run,"task_id":reading.origin.task}),
					);
				}
				(
					original.map(
						|image| json!({"image_digest":image.page_image,"source_digest":image.source_digest}),
					),
					None,
					"Independent readings are missing.".to_owned(),
				)
			}
		};
		packet.checks.push(
			json!({"requirement":requirement,"satisfied":observation.is_some(),"observation":observation}),
		);
		if observation.is_none() {
			packet.failures.push((who, gap));
		}
	}
	let metadata = json!({"item_task_id":c.item_task_id,"revision":exec.pinned().map(|pin| pin.revision),"round":c.judge_round,"generation":exec.judge_generation,
        "attempt":c.attempt,"superseded_requests":exec.correction_links,"sources":sources,"checks":packet.checks,"omitted":packet.omitted,"page_images":images,"verified_read_backs":read_backs});
	let mut data = json!({"goal":c.goal,"item_id":c.item_id,"queue":c.queue_name,"participants":c.participants_summary,
        "transcript":{"answer":c.summary,"first_readings":drafts,"outside_replies":replies},
        "aidash_deliverable_record":packet.deliverable,"aidash_captured_shell_results":packet.commands,
        "aidash_item_evidence":metadata});
	// Include the precise item projection in the receipt fingerprint. Never
	// serialize the topology or a source manifest into the model request.
	if let (Some(goal), Some(spec), Some(pin)) = (&c.goal, &c.item_spec, exec.pinned()) {
		let queue = pin
			.document
			.load_balancing
			.iter()
			.find(|queue| queue.queue == c.queue_name)
			.ok_or_else(|| Error::Internal("Missing pinned Work Queue".into()))?;
		let task = goals::task(&mut **access.tx, c.item_task_id, false).await?;
		let revision = goals::detail(&mut **access.tx, &task).await?.revision();
		data["goal_scope"] = super::item_goal_scope(queue, spec, goal, revision)?;
	}
	if exec.investigate {
		data["transcript"]["shared"] = Value::Array(shared);
		data["journal_sources"] = Value::Array(
			runs.iter()
				.map(|(name, run)| {
					let mut source = aidash_application::ports::execution::investigation::source(
						run,
						f.store.capabilities.0.runner.is_some(),
					);
					source["participant"] = json!(name);
					source
				})
				.collect(),
		);
	}
	// Preserve legacy Pod-to-Layer equivalence only for pre-adoption items.
	// New assessments bind exact source versions and the topology privately.
	let identity = if exec.investigate {
		json!([
			&data,
			exec.pinned(),
			exec.output_sources,
			exec.participants
				.iter()
				.map(|(name, p)| (name, p.source()))
				.collect::<BTreeMap<_, _>>()
		])
	} else {
		by_content(&data)
	};
	let fingerprint = digest(&json!([
		identity,
		packet.digest,
		exec.evidence_requirements(),
		packet.failures
	]));
	let history = json!({"metadata":metadata,"fingerprint":fingerprint});
	Ok(Snapshot {
		data,
		history,
		fingerprint,
		failures: packet.failures,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_same_bytes_are_the_same_evidence_from_a_pod_and_from_its_copy() {
		let data = |version: &str, source: &str, digest: &str| {
			let file =
				json!({"path": "out.txt", "version": version, "source": source, "digest": digest});
			json!({
				"transcript": {"first_readings": [{"participant": "reader", "source": "task_pod"}]},
				"aidash_item_evidence": {
					"checks": [
						{"requirement": {}, "satisfied": true, "observation": {"file": file, "participant": "reader"}},
						{"requirement": {}, "satisfied": false, "observation": null},
					],
					"verified_read_backs": [{"participant": "reader", "file": file}],
				},
			})
		};
		let pod = by_content(&data("pod:1:1:a", "task_pod", "a"));
		assert_eq!(pod, by_content(&data("v2:a", "task_layer", "a")));
		assert_ne!(pod, by_content(&data("v2:b", "task_layer", "b")));
	}

	#[test]
	fn only_a_runner_that_does_not_answer_is_an_outage() {
		use aidash_application::upstream::Service;
		let failed = |service| Error::upstream(service, "file_manifest", "connection reset");
		assert!(is_runner_outage(&failed(Service::Runner)));
		assert!(!is_runner_outage(&failed(Service::ModelProvider)));
		assert!(!is_runner_outage(&Error::OrchestrationUnavailable));
	}

	#[test]
	fn reply_is_bound_to_the_latest_ask_and_both_participant_attempts() {
		let mut exec = ItemExecution::new("page", BTreeSet::new());
		let check = |exec: &ItemExecution| {
			handoff(exec, "reviewer", "reader", &HandoffOperation::WorkReturn)
		};
		for (op, from, to, id, matched) in [
			("ask", "reader", "reviewer", "old", false),
			("work_return", "reviewer", "reader", "old", true),
			("ask", "reader", "reviewer", "current", false),
			("work_return", "reviewer", "reader", "old", false),
			("work_return", "reviewer", "reader", "current", true),
		] {
			exec.push_event(
				op,
				Some(from.into()),
				Some(to.into()),
				None,
				None,
				Some(id.into()),
				None,
			);
			assert_eq!(check(&exec).is_some(), matched);
		}
		exec.replace_participant("reviewer");
		assert!(check(&exec).is_none());
		assert!(handoff(&exec, "reader", "reviewer", &HandoffOperation::Ask).is_none());
	}

	#[test]
	fn legacy_resolution_requires_a_unique_authorized_origin() {
		let req: Requirement = serde_json::from_value(
			json!({"kind":"page_image","source":"books/a.pdf","page":1,"participant":"reader"}),
		)
		.unwrap();
		let Requirement::PageImage { source, .. } = req else {
			unreachable!()
		};
		let mut saved = json!(aidash_domain::context::Context::default());
		saved["independent_pages"] = json!([["books/a.pdf", 1]]);
		let reader = serde_json::from_value(saved).unwrap();
		let assignments = [(source.clone(), 1)];
		let mut images = vec![];
		assert!(bind_assignments(&reader, &assignments, &images).is_err());
		for node in ["able-oak-abcd1234", "able-oak-abcd1235"] {
			let selection:PageImageSelection=serde_json::from_value(json!({"source_path":format!("Drive {node}:/books/a.pdf/"),"drive_entry":uuid::Uuid::nil(),"page":1,"source_digest":"doc","page_image":"png"})).unwrap();
			images.push(AcceptedImage {
				participant: "reader".into(),
				source: selection.origin.source_ref(),
				page: 1,
				source_digest: "doc".into(),
				image_digest: "png".into(),
				selection,
			});
			if images.len() == 1 {
				assert_eq!(
					bind_assignments(&reader, &assignments, &images).unwrap(),
					Some(vec![(images[0].source.clone(), 1)])
				);
				assert_eq!(bind_assignments(&reader, &[], &images).unwrap(), None);
			}
		}
		assert_ne!(images[0].source, images[1].source);
		let err = bind_assignments(&reader, &assignments, &images).unwrap_err();
		assert!(matches!(
			super::super::unavailable(err),
			Ok(super::super::Decision::Hold(_))
		));
		assert_eq!(
			resolve(&EvidenceSource::Bound(images[0].source.clone()), 1, &images).unwrap(),
			images[0].source
		);
	}
	#[test]
	fn same_page_includes_authority_version_and_visual() {
		let image = |origin: Value| {
			serde_json::from_value::<PageImageSelection>(
				json!({"origin":origin,"page":1,"source_digest":"same","page_image":"png"}),
			)
			.unwrap()
		};
		let attachment = |id| {
			image(
				json!({"kind":"thread_attachment","filename":"same.pdf","attachment":{"attachment_id":id,"message_id":uuid::Uuid::nil(),"expected_digest":"same","wav":false}}),
			)
		};
		assert!(!same_page(
			&attachment(uuid::Uuid::new_v4()),
			&attachment(uuid::Uuid::new_v4())
		));
		let doc = |version: &str| {
			image(
				json!({"kind":"reference_document","path":"same.pdf","source":{"agent_id":"reader","agent_version":version}}),
			)
		};
		assert!(!same_page(&doc("1"), &doc("2")));
		let original = image(
			json!({"kind":"drive","node":"able-oak-abcd1234","path":"same.pdf","entry_id":uuid::Uuid::nil()}),
		);
		let mut updated = original.clone();
		updated.source_digest = "changed".into();
		assert!(!same_page(&original, &updated));
		let mut sheet = original.clone();
		sheet.visual = Some(aidash_domain::capabilities::extraction::VisualOptions {
			sheet: Some("Revenue".into()),
			cell_range: Some("A1:B2".into()),
			..Default::default()
		});
		assert!(!same_page(&original, &sheet));
	}
	#[test]
	fn forwarded_answer_and_mixed_pass_routes_are_distinct() {
		let mut exec = ItemExecution::new("p", BTreeSet::new());
		for (op, from, to, id) in [
			("ask", "a", "b", Some("id")),
			("pass", "b", "c", None),
			("back_pass", "b", "d", None),
			("work_return", "c", "a", Some("id")),
		] {
			exec.push_event(
				op,
				Some(from.into()),
				Some(to.into()),
				None,
				None,
				id.map(str::to_owned),
				None,
			);
		}
		assert!(handoff(&exec, "c", "a", &HandoffOperation::WorkReturn).is_some());
		assert!(handoff(&exec, "b", "c", &HandoffOperation::Pass).is_some());
		assert!(handoff(&exec, "b", "d", &HandoffOperation::Pass).is_none());
		assert!(handoff(&exec, "b", "d", &HandoffOperation::BackPass).is_some());
		exec.phase = aidash_domain::topology::work_queue::execution::ItemPhase::Cancelled;
		exec.push_event(
			"work_return",
			Some("c".into()),
			Some("a".into()),
			None,
			None,
			Some("id".into()),
			None,
		);
		assert!(handoff(&exec, "c", "a", &HandoffOperation::WorkReturn).is_none());
	}
}
