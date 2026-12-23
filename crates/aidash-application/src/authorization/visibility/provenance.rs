//! Iterative journal traversal terminates cycles without omitting any current read policy.
use super::resources::{
	conversation_resource, message_visible, person_visible_message, person_visible_task,
	task_visible,
};
use crate::ports::authorization::visibility::resources::ResourceVisibilityScope;
use crate::{
	Error, Result,
	ports::{
		authorization::visibility::provenance::{MemoryCause, ReadProvenanceScope, RecordedRead},
		federation::registry_reads::RemoteReads,
	},
};
use aidash_domain::provenance::{
	self, Content, ContentKind, Journal, Policy, Recheck, Step, Verdict,
};
use aidash_domain::semantic::Failure;
use aidash_domain::{HumanRequest, Task, policy::Resource, registry::EntityRef};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::BTreeSet;
use uuid::Uuid;
/// The read at which a walk of a Run's recorded reads stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadBlock {
	Definition(EntityRef),
	RemoteRead,
	SemanticRead,
	/// A Built-in Memory fact that `run` recalled, whose sources the reader may not see.
	Memory {
		run: Uuid,
		cause: MemoryCause,
	},
	/// A recorded read of a source (`kind` and `id`) the reader may no longer see.
	Source {
		kind: String,
		id: Uuid,
	},
	/// A recorded read of a source (`kind` and `id`) that no longer exists or was withdrawn.
	/// No change of anyone's authority brings it back, unlike [`Self::Source`].
	Removed {
		kind: String,
		id: Uuid,
	},
}

async fn registry_read_block(
	scope: &mut dyn ReadProvenanceScope,
	run: Uuid,
) -> Result<Option<EntityRef>> {
	for reference in scope.registry_entries(run).await? {
		match scope.catalog_read(run, &reference).await {
			Ok(()) => {}
			Err(Error::Forbidden | Error::ForbiddenBecause(_)) => return Ok(Some(reference)),
			Err(error) => return Err(error),
		}
	}
	Ok(None)
}
pub async fn registry_reads_visible(
	scope: &mut dyn ReadProvenanceScope,
	run: Uuid,
) -> Result<bool> {
	Ok(registry_read_block(scope, run).await?.is_none())
}
pub async fn run_reads_visible(scope: &mut dyn ReadProvenanceScope, run: Uuid) -> Result<bool> {
	Ok(run_reads_block(scope, run).await?.is_none())
}
/// Walk recorded reads via [`Recheck`]; a refusal takes precedence over silence and removal.
pub async fn run_reads_block(
	scope: &mut dyn ReadProvenanceScope,
	run: Uuid,
) -> Result<Option<ReadBlock>> {
	let verdict = drive_recheck(scope, run).await?;
	Ok(verdict_to_block(scope, verdict))
}

async fn drive_recheck(scope: &mut dyn ReadProvenanceScope, run: Uuid) -> Result<Verdict> {
	let mut walk = Recheck::start(run);
	loop {
		match walk.step() {
			Step::Journal(next) => {
				let journal = scope.journal(next).await?;
				walk.feed(journal);
			}
			Step::Done(verdict) => return Ok(verdict),
		}
	}
}

fn failure_tag(failure: Failure) -> String {
	serde_json::to_string(&failure).unwrap_or_else(|_| "\"authority\"".into())
}

fn parse_failure_tag(tag: &str) -> Failure {
	serde_json::from_str(tag).unwrap_or(Failure::Authority)
}

fn encode_memory_cause(cause: MemoryCause) -> String {
	match cause {
		MemoryCause::Thread(id) => format!("thread:{id}"),
		MemoryCause::File => "file".into(),
		MemoryCause::Bound => "bound".into(),
		MemoryCause::Unsourced => "unsourced".into(),
		MemoryCause::Unavailable => "unavailable".into(),
	}
}

fn decode_memory_cause(subject: &str) -> Option<MemoryCause> {
	match subject {
		"file" => Some(MemoryCause::File),
		"bound" => Some(MemoryCause::Bound),
		"unsourced" => Some(MemoryCause::Unsourced),
		"unavailable" => Some(MemoryCause::Unavailable),
		_ => subject
			.strip_prefix("thread:")
			.and_then(|id| Uuid::parse_str(id).ok())
			.map(MemoryCause::Thread),
	}
}

pub fn definition_policy(reference: &EntityRef) -> Policy {
	Policy::Revoked {
		check: "definition".into(),
		subject: serde_json::to_string(reference).unwrap_or_else(|_| reference.id.clone()),
	}
}

pub fn remote_read_policy(run: Uuid) -> Policy {
	Policy::Revoked {
		check: "remote_read".into(),
		subject: run.to_string(),
	}
}

pub fn received_semantic_policy(run: Uuid) -> Policy {
	Policy::Revoked {
		check: "received_semantic".into(),
		subject: run.to_string(),
	}
}

pub fn semantic_policy(run: Uuid, failure: Failure, cause: Option<MemoryCause>) -> Policy {
	let tag = failure_tag(failure);
	match cause {
		Some(cause) => Policy::Revoked {
			check: format!("memory:{tag}"),
			subject: encode_memory_cause(cause),
		},
		None => Policy::Revoked {
			check: format!("semantic_read:{tag}"),
			subject: run.to_string(),
		},
	}
}

fn verdict_to_block(scope: &mut dyn ReadProvenanceScope, verdict: Verdict) -> Option<ReadBlock> {
	match verdict {
		Verdict::Allow => None,
		Verdict::NotDelivered { run, content } => {
			tracing::warn!(
				target: "aidash::provenance",
				%run,
				kind = content.kind.as_str(),
				id = %content.id,
				"Run Input missing"
			);
			Some(ReadBlock::Source {
				kind: content.kind.as_str().into(),
				id: content.id,
			})
		}
		Verdict::PolicyRevoked {
			run,
			check,
			subject,
		} => match check.as_str() {
			"definition" => Some(
				serde_json::from_str::<EntityRef>(&subject)
					.map(ReadBlock::Definition)
					.unwrap_or_else(|_| ReadBlock::Source {
						kind: check,
						id: run,
					}),
			),
			"remote_read" => Some(ReadBlock::RemoteRead),
			"received_semantic" | "semantic_read" => Some(ReadBlock::SemanticRead),
			_ if check.starts_with("semantic_read:") => Some(ReadBlock::SemanticRead),
			"memory" => Some(
				decode_memory_cause(&subject)
					.map(|cause| ReadBlock::Memory { run, cause })
					.unwrap_or(ReadBlock::SemanticRead),
			),
			_ if check.starts_with("memory:") => Some(
				decode_memory_cause(&subject)
					.map(|cause| ReadBlock::Memory { run, cause })
					.unwrap_or(ReadBlock::SemanticRead),
			),
			_ => Some(ReadBlock::Source {
				kind: check,
				id: Uuid::parse_str(&subject).unwrap_or(run),
			}),
		},
		Verdict::Unconfirmed { node, .. } => {
			scope.set_row_silence(Some(node));
			Some(ReadBlock::RemoteRead)
		}
		Verdict::Removed { run, content } => match content {
			Some(c) => Some(ReadBlock::Removed {
				kind: c.kind.as_str().into(),
				id: c.id,
			}),
			None => Some(ReadBlock::Removed {
				kind: "run".into(),
				id: run,
			}),
		},
	}
}

fn verdict_to_failure(verdict: Verdict) -> Option<Failure> {
	match verdict {
		Verdict::Allow => None,
		Verdict::NotDelivered { run, content } => {
			tracing::warn!(
				target: "aidash::provenance",
				%run,
				kind = content.kind.as_str(),
				id = %content.id,
				"Run Input missing"
			);
			Some(Failure::Invalidated)
		}
		Verdict::Unconfirmed { .. } | Verdict::Removed { .. } => Some(Failure::Invalidated),
		Verdict::PolicyRevoked { check, .. } => match check.as_str() {
			"remote_read" | "received_semantic" => Some(Failure::Invalidated),
			_ if check.starts_with("semantic_read:") => Some(parse_failure_tag(
				check.trim_start_matches("semantic_read:"),
			)),
			_ if check.starts_with("memory:") => {
				Some(parse_failure_tag(check.trim_start_matches("memory:")))
			}
			_ => Some(Failure::Authority),
		},
	}
}

/// Evaluate registry, remote and semantic gates for `run` into a [`Policy`].
pub async fn evaluate_run_gates(scope: &mut dyn ReadProvenanceScope, run: Uuid) -> Result<Policy> {
	let mut silent = None;
	if let Some(reference) = registry_read_block(scope, run).await? {
		return Ok(definition_policy(&reference));
	}
	match scope.remote_reads(run).await? {
		RemoteReads::Visible => {}
		RemoteReads::Definition(reference) => return Ok(definition_policy(&reference)),
		RemoteReads::Unconfirmed => {
			if let Some(node) = scope.take_row_silence() {
				silent.get_or_insert(Policy::Unconfirmed { node });
			} else {
				return Ok(remote_read_policy(run));
			}
		}
	}
	if !scope.semantic_reads(run).await? {
		let cause = scope.take_memory_cause();
		if let Some(node) = scope.take_row_silence() {
			silent.get_or_insert(Policy::Unconfirmed { node });
		} else {
			let failure = scope
				.semantic_invalidity(run, &mut Vec::new())
				.await?
				.unwrap_or(Failure::Authority);
			let cause = scope.take_memory_cause().or(cause);
			return Ok(semantic_policy(run, failure, cause));
		}
	}
	if !scope.received_semantic(run).await? {
		if let Some(node) = scope.take_row_silence() {
			silent.get_or_insert(Policy::Unconfirmed { node });
		} else {
			return Ok(received_semantic_policy(run));
		}
	}
	if !scope.app_reads_visible(run).await? {
		if let Some(node) = scope.take_row_silence() {
			silent.get_or_insert(Policy::Unconfirmed { node });
		} else {
			return Ok(Policy::Revoked {
				check: "app_aidash".into(),
				subject: run.to_string(),
			});
		}
	}
	Ok(silent.unwrap_or(Policy::Allowed))
}

/// Evaluate the reader's current policy for one recorded read without walking producer outputs.
pub async fn evaluate_read_policy(
	scope: &mut dyn ReadProvenanceScope,
	thread: Uuid,
	kind: &str,
	id: Uuid,
) -> Result<Policy> {
	let visible = match kind {
		"drive_file" => scope.drive_source_visible(id).await?,
		"workspace_events" => {
			let resource = scope.thread(thread).await?;
			scope.decide(&resource, "thread.events").await?
		}
		"task" => match scope.source_task(id, thread).await? {
			Some(task) => person_visible_task(scope, &task).await?,
			None => return Ok(Policy::Removed),
		},
		"attachment" => match scope.source_attachment_message(id, thread).await? {
			Some(row) => {
				person_visible_message(scope, &row).await?
					&& scope
						.output_producers(thread, "message", row.id)
						.await?
						.is_some()
			}
			None => return Ok(Policy::Removed),
		},
		"message" => match scope.source_message(id, thread).await? {
			Some(row) => person_visible_message(scope, &row).await?,
			None => return Ok(Policy::Removed),
		},
		"run" => match scope.source_run(id, thread).await? {
			Some(run) => scope.run_dependency_visible(&run).await?,
			None => return Ok(Policy::Removed),
		},
		"conversation" => match scope.source_conversation(id, thread).await? {
			Some(row) => {
				let resource = conversation_resource(scope, &row).await?;
				scope.decide(&resource, "conversation.read").await?
			}
			None => return Ok(Policy::Removed),
		},
		"generation" => match scope.source_generation(id, thread).await? {
			Some(row) => scope.generation_visible(&row).await?,
			None => return Ok(Policy::Removed),
		},
		"memory" => true,
		_ => false,
	};
	// Publications identify local producers for the walker. A Remote Grant is
	// independent of that graph and can be the only provenance of a delivery.
	if visible
		&& (!matches!(kind, "message" | "task" | "attachment")
			|| scope.output_producers(thread, kind, id).await?.is_some())
	{
		return Ok(Policy::Allowed);
	}
	if let Some(node) = scope.take_row_silence() {
		return Ok(Policy::Unconfirmed { node });
	}
	Ok(Policy::Revoked {
		check: kind.into(),
		subject: id.to_string(),
	})
}

/// Helper to build a [`Journal`] from [`ReadProvenanceScope`] primitives and a [`provenance::Ledger`]
/// plus producer lookup map.
pub async fn build_journal<F, Fut>(
	scope: &mut dyn ReadProvenanceScope,
	run: Uuid,
	ledger: provenance::Ledger,
	load_producers: F,
) -> Result<Journal>
where
	F: FnOnce(&[RecordedRead]) -> Fut,
	Fut:
		std::future::Future<Output = Result<std::collections::BTreeMap<(String, Uuid), Vec<Uuid>>>>,
{
	if !scope.first_visit(run) {
		return Ok(Journal {
			run,
			gates: Policy::Allowed,
			reads: Vec::new(),
			ledger,
		});
	}
	let opened = scope.open_run_reads(run).await?;
	let outer = scope.enter_run(run);
	let result = async {
		let gates = evaluate_run_gates(scope, run).await?;
		if matches!(gates, Policy::Revoked { .. }) {
			return Ok(Journal {
				run,
				gates,
				reads: Vec::new(),
				ledger,
			});
		}
		let sources = scope.sources(run).await?;
		scope.prepare_sources(&sources).await?;
		let producers_map = load_producers(&sources).await?;
		let mut reads = Vec::with_capacity(sources.len());
		for (thread, kind, id) in sources {
			let Some(content_kind) = ContentKind::parse(&kind) else {
				return Ok(Journal {
					run,
					gates: Policy::Revoked {
						check: kind,
						subject: id.to_string(),
					},
					reads: Vec::new(),
					ledger,
				});
			};
			let content = Content::new(content_kind, id);
			if ledger.outputs.contains(&content) {
				reads.push(provenance::Read {
					content,
					policy: Policy::Allowed,
					producers: Vec::new(),
				});
				continue;
			}
			if !ledger.inputs.contains_key(&content) {
				reads.push(provenance::Read {
					content,
					policy: Policy::Allowed,
					producers: Vec::new(),
				});
				break;
			}
			let policy = evaluate_read_policy(scope, thread, &kind, id).await?;
			let revoked = matches!(policy, Policy::Revoked { .. });
			let mut producers =
				if !revoked && ledger.inputs.get(&content) == Some(&provenance::Walk::Producer) {
					producers_map.get(&(kind, id)).cloned().unwrap_or_default()
				} else {
					Vec::new()
				};
			if !revoked
				&& content_kind == ContentKind::Run
				&& ledger.inputs.get(&content) == Some(&provenance::Walk::Producer)
				&& !producers.contains(&id)
			{
				producers.push(id);
			}
			reads.push(provenance::Read {
				content,
				policy,
				producers,
			});
			if revoked {
				break;
			}
		}
		Ok(Journal {
			run,
			gates,
			reads,
			ledger,
		})
	}
	.await;
	scope.leave_run(outer);
	if opened {
		scope.close_run_reads();
	}
	result
}

/// Classify the same dependency graph for memory execution recovery.
pub async fn run_reads_invalidity(
	scope: &mut dyn ReadProvenanceScope,
	run: Uuid,
) -> Result<Option<Failure>> {
	run_reads_invalidity_with_pending(scope, run, vec![]).await
}

/// Include producers discovered while checking the Run's own resource gates.
pub async fn run_reads_invalidity_with_pending(
	scope: &mut dyn ReadProvenanceScope,
	run: Uuid,
	mut pending: Vec<Uuid>,
) -> Result<Option<Failure>> {
	pending.insert(0, run);
	let mut visited = BTreeSet::new();
	let mut first_invalidated = None;
	let mut i = 0;
	while i < pending.len() {
		let target = pending[i];
		i += 1;
		if !visited.insert(target) {
			continue;
		}
		let mut extra = Vec::new();
		if let Some(failure) = scope.semantic_invalidity(target, &mut extra).await? {
			if failure == Failure::Invalidated {
				first_invalidated.get_or_insert(failure);
			} else {
				return Ok(Some(failure));
			}
		}
		pending.extend(extra);
		match verdict_to_failure(drive_recheck(scope, target).await?) {
			None => {}
			Some(Failure::Invalidated) => {
				first_invalidated.get_or_insert(Failure::Invalidated);
			}
			Some(failure) => return Ok(Some(failure)),
		}
	}
	Ok(first_invalidated)
}

/// Check the Task's current policy while deferring local producer journals.
pub async fn classified_task_visible(
	scope: &mut dyn ReadProvenanceScope,
	task: &Task,
	pending: &mut Vec<Uuid>,
) -> Result<bool> {
	task_visible(&mut ClassifiedOutputs { scope, pending }, task).await
}

/// Resolve a locked semantic output source using the same policies as direct reads,
/// and defer producer journals to the caller's cycle-safe worklist.
pub async fn classified_semantic_output_source(
	scope: &mut dyn ReadProvenanceScope,
	thread: Uuid,
	source: &aidash_domain::semantic::Source,
	pending: &mut Vec<Uuid>,
) -> Result<Option<String>> {
	use aidash_domain::semantic::Source;
	match source {
		Source::Message { id } => {
			let Some(row) = scope.source_message(*id, thread).await? else {
				return Ok(None);
			};
			if !message_visible(&mut ClassifiedOutputs { scope, pending }, &row).await? {
				return Ok(None);
			}
			Ok(Some(row.content))
		}
		_ => unreachable!("classified semantic output must be a message"),
	}
}

async fn source_invalidity(
	scope: &mut dyn ReadProvenanceScope,
	thread: Uuid,
	kind: &str,
	id: Uuid,
	pending: &mut Vec<Uuid>,
	classify_outputs: bool,
) -> Result<Option<Failure>> {
	let visible = match kind {
		"drive_file" => scope.drive_source_visible(id).await?,
		"workspace_events" => {
			let resource = scope.thread(thread).await?;
			scope.decide(&resource, "thread.events").await?
		}
		"task" => match scope.source_task(id, thread).await? {
			Some(task) if classify_outputs => {
				task_visible(&mut ClassifiedOutputs { scope, pending }, &task).await?
			}
			Some(task) => task_visible(scope, &task).await?,
			None => return Ok(Some(Failure::Invalidated)),
		},
		"attachment" => match scope.source_attachment_message(id, thread).await? {
			Some(row) if classify_outputs => {
				message_visible(&mut ClassifiedOutputs { scope, pending }, &row).await?
			}
			Some(row) => message_visible(scope, &row).await?,
			None => return Ok(Some(Failure::Invalidated)),
		},
		"message" => match scope.source_message(id, thread).await? {
			Some(row) if classify_outputs => {
				message_visible(&mut ClassifiedOutputs { scope, pending }, &row).await?
			}
			Some(row) => message_visible(scope, &row).await?,
			None => return Ok(Some(Failure::Invalidated)),
		},
		"run" => match scope.source_run(id, thread).await? {
			Some(run) => {
				pending.push(run.id);
				if classify_outputs {
					scope
						.classified_run_dependency_visible(&run, pending)
						.await?
				} else {
					scope.run_dependency_visible(&run).await?
				}
			}
			None => return Ok(Some(Failure::Invalidated)),
		},
		"conversation" => match scope.source_conversation(id, thread).await? {
			Some(row) => {
				let resource = conversation_resource(scope, &row).await?;
				scope.decide(&resource, "conversation.read").await?
			}
			None => return Ok(Some(Failure::Invalidated)),
		},
		"generation" => match scope.source_generation(id, thread).await? {
			Some(row) => scope.generation_visible(&row).await?,
			None => return Ok(Some(Failure::Invalidated)),
		},
		_ => false,
	};
	Ok((!visible).then_some(Failure::Authority))
}
pub async fn source_visible(
	scope: &mut dyn ReadProvenanceScope,
	thread: Uuid,
	kind: &str,
	id: Uuid,
	pending: &mut Vec<Uuid>,
) -> Result<bool> {
	Ok(source_invalidity(scope, thread, kind, id, pending, false)
		.await?
		.is_none())
}

/// Reuse resource policy checks while deferring local producer journals to the
/// classified worklist, which also handles cycles between outputs and reads.
struct ClassifiedOutputs<'a> {
	scope: &'a mut dyn ReadProvenanceScope,
	pending: &'a mut Vec<Uuid>,
}

impl crate::ports::authorization::visibility::RowOutcome for ClassifiedOutputs<'_> {}
#[async_trait]
impl ResourceVisibilityScope for ClassifiedOutputs<'_> {
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		self.scope.resource(kind, id, attributes)
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		self.scope.thread(id).await
	}
	async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		self.scope.decide(resource, action).await
	}
	async fn output_visible(&mut self, thread: Uuid, kind: &str, id: Uuid) -> Result<bool> {
		match self.scope.output_producers(thread, kind, id).await? {
			Some(producers) => {
				self.pending.extend(producers);
				Ok(true)
			}
			None => Ok(false),
		}
	}
	fn cached_human(&self, id: Uuid) -> Option<bool> {
		self.scope.cached_human(id)
	}
	fn remember_human(&mut self, id: Uuid, allowed: bool) {
		self.scope.remember_human(id, allowed);
	}
	async fn humans(&mut self, thread: Uuid, run: Uuid) -> Result<Vec<HumanRequest>> {
		self.scope.humans(thread, run).await
	}
}

#[cfg(test)]
mod tests;

/// The native local journal checks local producers; its foreign reader owns grant provenance.
pub async fn local_output_visible(
	scope: &mut dyn crate::ports::authorization::visibility::provenance::LocalOutputScope,
	thread: Uuid,
	kind: &str,
	id: Uuid,
) -> Result<bool> {
	let mut silent = None;
	// A Run always sees its own outputs: its Read dependencies are the ones its
	// own Read Recheck checks, so walking them here discloses nothing new and
	// would only let the two checks disagree (#1058).
	let reader = scope.reading_run();
	for producer in scope.producers(thread, kind, id).await? {
		if Some(producer) == reader {
			continue;
		}
		if !scope.producer_reads_visible(producer).await? {
			match scope.take_row_silence() {
				Some(node) => {
					silent.get_or_insert(node);
				}
				None => return Ok(false),
			}
		}
	}
	let visible = silent.is_none();
	scope.set_row_silence(silent);
	Ok(visible)
}
pub async fn output_visible(
	scope: &mut dyn crate::ports::authorization::visibility::provenance::OutputScope,
	thread: Uuid,
	kind: &str,
	id: Uuid,
) -> Result<bool> {
	let mut silent = None;
	for grant in scope.remote_grants(thread, kind, id).await? {
		if !scope.grant_visible(grant).await? {
			match scope.take_row_silence() {
				Some(node) => {
					silent.get_or_insert(node);
				}
				None => return Ok(false),
			}
		}
	}
	if !local_output_visible(scope, thread, kind, id).await? {
		match scope.take_row_silence() {
			Some(node) => {
				silent.get_or_insert(node);
			}
			None => return Ok(false),
		}
	}
	let visible = silent.is_none();
	scope.set_row_silence(silent);
	Ok(visible)
}

#[cfg(test)]
mod output_tests;
