//! Item-local evidence assembled with the creator's current read authority (ADR 0211).
use super::{
	Access, Error, Federation, ItemExecution, JudgeCandidate, Result, Run, TenancyScope, goals,
	json, packet, storage,
};
use crate::apps::execution::{models::RunInput, repositories::goal_evidence};
use aidash_domain::{
	goal::{Judgment, Verdict},
	registry::rules::digest,
	topology::EvidenceRequirement as Requirement,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub(super) const STALE_MANIFEST: &str = "STORAGE_MANIFEST_STALE";

pub(super) struct Snapshot {
	pub data: Value,
	pub history: Value,
	pub fingerprint: String,
	pub failures: Vec<(Option<String>, String)>,
}

impl Snapshot {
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

fn handoff(exec: &ItemExecution, from: &str, to: &str, operation: &str) -> Option<Value> {
	let start = [from, to]
		.into_iter()
		.filter_map(|id| exec.participant_start.get(id))
		.max()
		.copied()
		.unwrap_or(0);
	let eligible = |e: &&aidash_domain::topology::work_queue::QueueEvent| e.seq >= start;
	let reply = matches!(operation, "work_return" | "return");
	let ask = if reply {
		let e = exec.history.iter().rev().filter(eligible).find(|e| {
			e.operation == "ask" && e.from.as_deref() == Some(to) && e.to.as_deref() == Some(from)
		})?;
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
				None if operation == "back_pass" => e.operation == "back_pass",
				None if operation == "pass" => {
					e.operation == "pass"
						|| (e.operation == "host_return" && e.request_id.is_none())
				}
				None => e.operation == operation && e.request_id.is_some(),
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
	a.source_path == b.source_path
		&& a.source_digest == b.source_digest
		&& a.page == b.page
		&& a.page_image == b.page_image
		&& a.drive_entry == b.drive_entry
		&& a.thread_attachment == b.thread_attachment
		&& a.reference_document == b.reference_document
}

async fn submitted_file(
	f: &Federation,
	access: &mut Access,
	runs: &BTreeMap<String, Run>,
	path: &str,
	named: Option<&str>,
	read: bool,
	manifests: &storage::LivePodManifests,
) -> Result<Option<Value>> {
	let mut verified = None;
	for (name, run) in runs {
		if named.is_some_and(|id| id != name) {
			continue;
		}
		match storage::check(f, access, run, path, read && named.is_some(), manifests).await? {
			storage::Check::Verified(record) => {
				if verified
					.as_ref()
					.is_some_and(|v: &Value| v["file"]["digest"] != record["digest"])
				{
					return Err(Error::Forbidden(
						aidash_domain::settlement::ForbiddenReason::Unspecified,
					));
				}
				verified = Some(
					json!({"file":record,"participant":name,"read_by":if read {Some(named.unwrap_or("host"))} else {None}}),
				);
			}
			storage::Check::Missing | storage::Check::Unread => {}
			storage::Check::Unavailable => {
				return Err(Error::Forbidden(
					aidash_domain::settlement::ForbiddenReason::Unspecified,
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

fn absolute_path(c: &JudgeCandidate, path: &str) -> String {
	if path.starts_with('/') {
		path.to_owned()
	} else {
		format!("{}{path}", c.output_dir)
	}
}

/// Prefetch live Pod file manifests outside any database transaction or judge lock.
pub(super) async fn prefetch(
	f: &Federation,
	scope: &TenancyScope,
	c: &JudgeCandidate,
) -> Result<storage::LivePodManifests> {
	if f.store.capabilities.0.runner.is_none() {
		return Ok(storage::LivePodManifests::default());
	}
	let mut runs = BTreeMap::new();
	for (name, p) in &c.exec.participants {
		let source = p.source().ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
		let run = f.store.run(scope, source.run).await?;
		if run.task_id != source.task || run.id != source.run {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		runs.insert(name.clone(), run);
	}
	let mut paths_by_run: BTreeMap<String, Vec<String>> = BTreeMap::new();
	for (name, path) in read_back_paths(&runs, &c.output_dir).0 {
		paths_by_run.entry(name).or_default().push(path);
	}
	for requirement in &c.exec.evidence_requirements {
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
		return Ok(storage::LivePodManifests::default());
	}
	let creator = f.store.run(scope, c.creator_run_id).await?;
	let mut access =
		crate::authorization::execution::access_for_run(&f.store, &creator.metadata(), true)
			.await?
			.ok_or(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			))?;
	let plan_result = async {
		let mut targets = Vec::new();
		for (name, paths) in &paths_by_run {
			if let Some(run) = runs.get(name) {
				targets.extend(storage::plan_live_pod_targets(f, &mut access, run, paths).await?);
			}
		}
		Ok(targets)
	}
	.await;
	let targets = access.finish(plan_result).await?;
	storage::fetch_live_pod_manifests(f, targets).await
}

/// Never combine the readers' permissions. A fresh access transaction rechecks transitive
/// reads even if a previous collection allowed the same Run. No Run history leaves this service.
pub(super) async fn collect(
	f: &Federation,
	scope: &TenancyScope,
	c: &JudgeCandidate,
	nonblocking_lock: bool,
) -> Result<Snapshot> {
	let manifests = prefetch(f, scope, c).await?;
	let creator = f.store.run(scope, c.creator_run_id).await?;
	let mut access = super::super::pass_access(&f.store, &creator, nonblocking_lock)
		.await?
		.ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
	let result =
		crate::database::native::borrowed(assemble(f, scope, &mut access, c, &manifests)).await;
	access.finish(result).await
}

pub(super) async fn assemble(
	f: &Federation,
	scope: &TenancyScope,
	access: &mut Access,
	c: &JudgeCandidate,
	manifests: &storage::LivePodManifests,
) -> Result<Snapshot> {
	let exec = &c.exec;
	let mut runs = BTreeMap::new();
	let mut records = Vec::new();
	let mut order = Vec::new();
	let mut sources = Vec::new();
	let mut images = Vec::new();
	for (name, p) in &exec.participants {
		let source = p.source().ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
		let task = goals::task(&mut **access.tx, source.task, false).await?;
		if task.parent_id != Some(c.item_task_id)
			|| name != &p.name
			|| (exec.participant_outputs.contains_key(name)
				&& exec.output_sources.get(name) != Some(&source))
		{
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		let run = RunInput::read_run(&mut **access.tx, source.run).await?;
		if run.task_id != source.task
			|| run.id != source.run
			|| !run.is_local(f.store.deployment.as_str())
			|| !access.run_visible(run.metadata()).await?
			|| storage::run_revoked(&mut **access.tx, &access.identity.tenant, run.id).await?
		{
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		let commands: Vec<_> = exec
			.evidence_requirements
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
		for image in &run.context.accepted_page_images {
			images.push(json!({"participant":name,"source":image.source_path,"page":image.page,"source_digest":image.source_digest,"image_digest":image.page_image}));
		}
		records.push((name.clone(), record));
		order.push(positions);
		runs.insert(name.clone(), run);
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
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		if let Some(source) = reply.run {
			let run = RunInput::read_run(&mut **access.tx, source).await?;
			if run.task_id != reply.task || !access.run_visible(run.metadata()).await? {
				return Err(Error::Forbidden(
					aidash_domain::settlement::ForbiddenReason::Unspecified,
				));
			}
		}
		replies.push(
			json!({"request_id":id,"sender":reply.sender,"task_id":reply.task,"text":reply.text}),
		);
	}
	let mut packet = packet::assemble(&records, &exec.evidence_requirements, &order)?;
	if packet.ambiguous {
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	// Preserve the existing queues' ability to prove a read-back without asking
	// the model to infer a file requirement or shell command from written prose.
	let mut read_backs = Vec::new();
	let (paths, remaining) = read_back_paths(&runs, &c.output_dir);
	for (name, path) in paths {
		match storage::check(f, access, &runs[name.as_str()], &path, true, manifests).await {
			Ok(storage::Check::Verified(file)) => {
				read_backs.push(json!({"participant":name,"file":file}))
			}
			Ok(storage::Check::Missing | storage::Check::Unread) => {}
			Ok(storage::Check::Stale) => {
				return Err(Error::Conflict(STALE_MANIFEST.into()));
			}
			Ok(storage::Check::Unavailable) | Err(Error::Forbidden(_) | Error::NotFound(_)) => {
				packet.omitted += 1
			}
			Err(e) => return Err(e),
		}
	}
	packet.omitted += remaining;
	let mut drafts = Vec::new();
	for requirement in &exec.evidence_requirements {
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
					manifests,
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
				format!("Complete the required {operation} from {from} to {to}."),
			),
			Requirement::PageImage {
				source,
				page,
				participant,
			} => {
				let image = images.iter().rev().find(|i| {
					i["participant"] == *participant && i["source"] == *source && i["page"] == *page
				});
				(
					image.cloned(),
					Some(participant.clone()),
					format!("Read {source} page {page} as an image."),
				)
			}
			Requirement::IndependentReading {
				source,
				page,
				participants,
			} => {
				let mut original = None;
				let mut ids = BTreeSet::new();
				for id in participants {
					let run = runs.get(id).ok_or(Error::Forbidden(
						aidash_domain::settlement::ForbiddenReason::Unspecified,
					))?;
					let reading = exec
						.readings
						.iter()
						.find(|r| {
							r.participant == *id
								&& r.image.source_path == *source
								&& r.image.page == *page && exec
								.participants
								.get(id)
								.and_then(|p| p.source())
								.as_ref() == Some(&r.origin)
						})
						.ok_or(Error::Forbidden(
							aidash_domain::settlement::ForbiddenReason::Unspecified,
						))?;
					if !ids.insert(run.id)
						|| !run.context.accepted_page_images.contains(&reading.image)
						|| original.is_some_and(|other| !same_page(other, &reading.image))
					{
						return Err(Error::Forbidden(
							aidash_domain::settlement::ForbiddenReason::Unspecified,
						));
					}
					original = Some(&reading.image);
					drafts.push(
						json!({"participant":id,"source":source,"page":page,"text":reading.text}),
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
	let metadata = json!({"item_task_id":c.item_task_id,"revision":exec.revision,"round":c.judge_round,"generation":exec.judge_generation,
        "attempt":c.attempt,"superseded_requests":exec.correction_links,"sources":sources,"checks":packet.checks,"omitted":packet.omitted,"page_images":images,"verified_read_backs":read_backs});
	let data = json!({"goal":c.goal,"item_id":c.item_id,"queue":c.queue_name,"participants":c.participants_summary,
        "transcript":{"answer":c.summary,"first_readings":drafts,"outside_replies":replies},
        "aidash_deliverable_record":packet.deliverable,"aidash_captured_shell_results":packet.commands,
        "aidash_item_evidence":metadata});
	let fingerprint = digest(&json!([
		data,
		packet.digest,
		exec.evidence_requirements,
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
	fn reply_is_bound_to_the_latest_ask_and_both_participant_attempts() {
		let mut exec = ItemExecution::new("page", 1, BTreeSet::new());
		let check = |exec: &ItemExecution| handoff(exec, "reviewer", "reader", "work_return");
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
		assert!(handoff(&exec, "reader", "reviewer", "ask").is_none());
	}
}
