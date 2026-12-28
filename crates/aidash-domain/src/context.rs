//! Durable context, inference budgeting, and pinned-context rules.

// Serializable contracts for harness.

use crate::agent_result::{GoalNotice, PodNotice};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MessageReadCoverage {
	pub total_chars: usize,
	pub ranges: Vec<[usize; 2]>,
}

/// Compact, text-free byte ranges read from an immutable Drive file version
/// (`#2565`, ADR 0274). Stored outside model history so compaction preserves it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DriveTextRead {
	pub node: String,
	pub path: String,
	pub version: i64,
	pub digest: String,
	pub bytes: u64,
	pub ranges: Vec<crate::goal::evidence::ByteRange>,
}

/// The contract marker of a revoked research result placeholder (ADR 0046).
/// Nothing writes one since #987 removed Research evidence; a Context Journal
/// recorded before then may still hold one.
pub const REVOKED_RESULT_CONTRACT: &str = "aidash.research.revoked/1";
/// Marks the placeholder of a research result the Research account terms no
/// longer kept (ADR 0058). Like the revoked placeholder, only a Context
/// Journal recorded before #987 may hold one.
pub const EXPIRED_RESULT_CONTRACT: &str = "aidash.research.expired/1";

/// One Context Projection event with its durable Context Journal sequence.
/// The journal keeps the original event; the projection may later truncate it.
#[derive(Debug, Clone, PartialEq, Serialize, schemars::JsonSchema)]
pub struct HistoryEntry {
	pub seq: u64,
	pub event: ContextEvent,
}

impl HistoryEntry {
	pub fn new(seq: u64, event: ContextEvent) -> Self {
		Self { seq, event }
	}
	pub fn media(&self) -> impl Iterator<Item = crate::media::AnchoredMedia> + '_ {
		self.media_with_message_seq().map(|(anchor, _)| anchor)
	}

	pub fn media_with_message_seq(
		&self,
	) -> impl Iterator<Item = (crate::media::AnchoredMedia, Option<i64>)> + '_ {
		let tool = match &self.event {
			ContextEvent::Tool { media, result, .. }
				if !ContextEvent::is_withheld_result(result)
					&& !ContextEvent::is_elided_result(result)
					&& crate::agent_result::payload(result)["contract"]
						!= "aidash.context.offloaded-result/1" =>
			{
				media.as_deref()
			}
			_ => None,
		};
		let items = match &self.event {
			ContextEvent::Evidence { items } => items.as_slice(),
			_ => &[],
		};
		tool.into_iter()
			.map(|reference| (reference, None))
			.chain(items.iter().flat_map(|item| {
				let seq = item.run_message_seq();
				item.media.iter().map(move |reference| (reference, seq))
			}))
			.enumerate()
			.map(|(index, (reference, seq))| {
				(
					crate::media::AnchoredMedia {
						key: crate::media::MediaKey {
							seq: self.seq,
							index,
						},
						reference: reference.clone(),
					},
					seq,
				)
			})
	}

	/// Canonical durable bytes of the event.
	pub fn durable_event(&self) -> Value {
		serde_json::to_value(&self.event).expect("ContextEvent is JSON")
	}
}

impl<'de> Deserialize<'de> for HistoryEntry {
	fn deserialize<D: serde::Deserializer<'de>>(
		deserializer: D,
	) -> std::result::Result<Self, D::Error> {
		#[derive(Deserialize)]
		#[serde(deny_unknown_fields)]
		struct Stored {
			seq: u64,
			event: ContextEvent,
			/// Written before #987 next to an escaped Research reference.
			#[serde(default, rename = "inline_result")]
			_inline_result: bool,
		}
		let stored = Stored::deserialize(deserializer)?;
		Ok(Self::new(stored.seq, stored.event))
	}
}

/// Context Journal position. Entries up to `imported_through` were recovered
/// from a projection saved before the journal existed and may already be lossy.
/// Entries up to `inferred_through` were present when an inference was accepted.
#[derive(
	Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct JournalCursor {
	pub head: u64,
	pub imported_through: u64,
	#[serde(default)]
	pub inferred_through: u64,
}

#[derive(Debug, Clone, Default, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Context {
	#[schemars(skip)]
	pub judgment_policy: crate::goal::investigation::Policy,
	/// Private execution checkpoint. Inspection uses the content-free report.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(skip)]
	pub investigation: Option<Box<crate::goal::investigation::Investigation>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub source_observation: Option<sources::SourceObservation>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub source_contributions: Vec<source::SourceContribution>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub source_deliveries: Vec<source::SourceDelivery>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub source_selections: Vec<source::SelectionEvidence>,
	/// Fixed alongside the Binding snapshot at admission. Before #1627 the
	/// only active projection was Native 3, so old contexts omit this field.
	#[serde(
		default,
		skip_serializing_if = "crate::projection::ProjectionVersion::is_original_native"
	)]
	pub native_revision: crate::projection::ProjectionVersion,
	/// Immutable, local execution policy pinned alongside the rendering (ADR 0203).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub cache_pin: Option<crate::projection::rollout::Pin>,
	/// Installed before activation and retained through every execution boundary.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub binding_snapshot: Option<Box<crate::registry::bindings::BindingSnapshot>>,
	/// Free-text `summary` of a context stored before Execution Summaries. No
	/// current path writes one; a non-empty value stays model-visible verbatim.
	#[serde(rename = "summary", skip_serializing_if = "String::is_empty")]
	pub legacy_summary: String,
	/// Opt-in Summary Stage output; absent for prune-only Context Policies.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub execution_summary: Option<Box<summary::ExecutionSummary>>,
	/// Sources of a revoked Execution Summary whose originals were restored
	/// into `history`. No request carries the restored originals until every
	/// one is readable again.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub revoked_summary_dependencies: Option<summary::SummaryDependencies>,
	/// The smallest journal sequence whose content was replaced because it
	/// was revoked or expired. Model Turns from it on never resend their
	/// recorded reasoning, which may quote that content (#942). It only ever
	/// lowers and outlives the placeholder itself, so a Summary or offload
	/// that absorbs the placeholder cannot bring the reasoning back.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub reasoning_withheld_from_seq: Option<u64>,
	// Older run messages are summarized in bounded pages before task execution.
	// Keep this separately from ordinary context compaction summaries.
	pub run_message_summary: String,
	pub run_message_summary_seq: i64,
	/// Highest run input whose attached media reached a successful inference.
	pub media_inferred_seq: i64,
	#[serde(default, skip_serializing_if = "crate::media::MediaReplay::is_empty")]
	pub media_replay: crate::media::MediaReplay,
	/// Page images actually delivered in an accepted model request, preserved
	/// across recovery and compaction for Work Queue evidence checks (ADR 0211).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub accepted_page_images: Vec<crate::media::PageImageSelection>,
	/// Source `(path, page)` pairs whose first reading must remain isolated
	/// until the work queue releases this Participant (ADR 0211).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub independent_pages: Vec<(crate::media::MediaSourceRef, u32)>,
	/// Unqualified pre-upgrade assignments remain isolated until the host resolves them.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub unresolved_independent_pages: Vec<(String, u32)>,
	pub history: Vec<HistoryEntry>,
	#[serde(default)]
	pub journal: JournalCursor,
	/// Read-back immunity and repeat counts for offloaded Journal ranges.
	#[serde(default, skip_serializing_if = "offload::ReadGuard::is_empty")]
	pub offload_reads: offload::ReadGuard,
	/// Set by offloading once this Run has material outside its projection.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub offloaded: Option<journal_query::Offloaded>,
	#[serde(default, skip_serializing_if = "recovery::RecoveryState::is_initial")]
	pub recovery: recovery::RecoveryState,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub input_anchor: Option<recovery::InputAnchor>,
	/// Stable media and route digests survive acceptance of a mandatory-only retry.
	#[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
	pub rejected_media: std::collections::BTreeSet<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub ineffective_summary: Option<String>,
	pub usage: Option<ContextUsage>,
	pub compactions: u32,
	/// Intake is counted as a compaction for recovery, even if the result
	/// has never been sent. Such an append cannot exempt an earlier prefix.
	#[serde(default, skip_serializing_if = "is_zero_u32")]
	pub intake_compactions: u32,
	/// Counts authorization- or confidentiality-driven rewrites of sent text
	/// history (such as revoked summary restoration, withheld reasoning, or
	/// changed `MemoryRecall` hydration). Advanced only when model-visible
	/// history actually changes so ADR 0203 `CacheProbe` records
	/// `Cause::Authorization` instead of `Cause::UnexpectedHistory`.
	#[serde(default, skip_serializing_if = "is_zero_u64")]
	pub authorization_rewrites: u64,
	/// Canonical SHA-256 digests of the last hydrated `MemoryRecall` payload
	/// sent per Context Journal sequence. Stores no memory text; detects when
	/// rehydration changes bytes after `content` is skipped on persistence
	/// (#852, #2024).
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub memory_recall_digests: BTreeMap<u64, String>,
	// Execution proof stays out of provider context and survives Jev history
	// compaction, which may remove the tool events that established it.
	pub message_read_coverage: BTreeMap<uuid::Uuid, MessageReadCoverage>,
	// A tool read is proof only after its content survived compaction and was
	// sent in a provider request. Keep that separate from completed tool reads.
	pub message_inference_coverage: BTreeMap<uuid::Uuid, MessageReadCoverage>,
	/// Load changes of a `deferred@1` Run; empty and absent for legacy Runs.
	#[serde(default, skip_serializing_if = "ExposureState::is_empty")]
	pub exposure: ExposureState,
	#[serde(
		default,
		skip_serializing_if = "crate::goal::JudgingProgress::is_empty"
	)]
	pub goal_judging: crate::goal::JudgingProgress,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub task_outcome: Option<crate::goal::OutcomeDeclaration>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub publish_failures: Vec<crate::goal::evidence::PublishAttempt>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub drive_text_reads: Option<Box<Vec<DriveTextRead>>>,
	// Keep Goal payloads off the stack of every worker step, including steps
	// that run deep tool calls without ever judging or completing the Task.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub goal_transcript: Option<Box<crate::provider::ModelContext>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub final_completion: Option<Box<crate::deliverable::Completion>>,
	#[serde(default, skip_serializing_if = "is_zero_u32")]
	pub completion_attempt: u32,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub goal_resume_message: Option<uuid::Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub goal_resume_settlement: Option<uuid::Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub goal_resume_operation: Option<uuid::Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	/// What this Node froze about the current attempt before it told the Home.
	/// Only the row's value counts; a worker may hold an older one.
	pub final_settlement: Option<Box<crate::federation::execution::settlement::FrozenSettlement>>,
	/// The plugin tools the Run pinned at its first step (ADR 0073). `None` means not pinned yet;
	/// a Run without Agent Plugins never sets it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub plugin_tools: Option<crate::agent_plugin::PluginTools>,
	/// The Tenant and Node Instructions pinned when the Run was claimed
	/// (#1010). `None` means none were pinned; editing them never changes a
	/// Run already under way.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub standing_instructions: Option<crate::standing_instructions::StandingInstructions>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub role_prompt: Option<crate::role_prompts::Pinned>,
	/// Pinned target for a direct External Agent seat Run (ADR 0252).
	/// `None` means `RunTarget::InternalAgent`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub external_agent_seat: Option<crate::external_agent::ExternalAgentSnapshot>,
	/// Caller requested share-intended start mode, omitting Personal L0 so the
	/// Run carries no Personal read dependencies (ADR 0241).
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub share_intended: bool,
}

/// Stored contexts written before the Context Journal carry bare history
/// events and a `summary` string. Reinhardt's filesystem
/// migrations only run SQL, and AGENTS.md forbids raw DML, so the upgrade
/// happens here: bare events receive journal sequences marked as imported.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredContext {
	#[serde(default)]
	judgment_policy: Option<crate::goal::investigation::Policy>,
	#[serde(default)]
	investigation: Option<Box<crate::goal::investigation::Investigation>>,
	#[serde(default)]
	source_observation: Option<sources::SourceObservation>,
	#[serde(default)]
	source_contributions: Vec<source::SourceContribution>,
	#[serde(default)]
	source_deliveries: Vec<source::SourceDelivery>,
	#[serde(default)]
	source_selections: Vec<source::SelectionEvidence>,
	#[serde(default)]
	native_revision: crate::projection::ProjectionVersion,
	#[serde(default)]
	cache_pin: Option<crate::projection::rollout::Pin>,
	#[serde(default)]
	binding_snapshot: Option<Box<crate::registry::bindings::BindingSnapshot>>,
	#[serde(default)]
	execution_summary: Option<Box<summary::ExecutionSummary>>,
	#[serde(default)]
	revoked_summary_dependencies: Option<summary::SummaryDependencies>,
	/// Written before #987; ignored.
	#[serde(default, rename = "research_revoked")]
	_research_revoked: bool,
	/// Written before #987; ignored.
	#[serde(default, rename = "research_expired_through")]
	_research_expired_through: Option<chrono::DateTime<chrono::Utc>>,
	#[serde(default)]
	reasoning_withheld_from_seq: Option<u64>,
	#[serde(default, rename = "summary")]
	legacy_summary: Option<String>,
	run_message_summary: String,
	run_message_summary_seq: i64,
	media_inferred_seq: i64,
	#[serde(default)]
	media_replay: crate::media::MediaReplay,
	#[serde(default)]
	accepted_page_images: Vec<crate::media::PageImageSelection>,
	#[serde(default)]
	independent_pages: Vec<(crate::topology::EvidenceSource, u32)>,
	#[serde(default)]
	unresolved_independent_pages: Vec<(String, u32)>,
	history: Vec<StoredHistory>,
	#[serde(default)]
	journal: Option<JournalCursor>,
	#[serde(default)]
	offload_reads: offload::ReadGuard,
	#[serde(default)]
	offloaded: Option<journal_query::Offloaded>,
	#[serde(default)]
	recovery: recovery::RecoveryState,
	#[serde(default)]
	input_anchor: Option<recovery::InputAnchor>,
	#[serde(default)]
	rejected_media: std::collections::BTreeSet<String>,
	#[serde(default)]
	ineffective_summary: Option<String>,
	#[serde(default, rename = "estimate_diagnostics")]
	_legacy_diagnostics: Option<serde::de::IgnoredAny>,
	#[serde(default, rename = "estimate")]
	_legacy_estimate: Option<serde::de::IgnoredAny>,
	usage: Option<ContextUsage>,
	compactions: u32,
	#[serde(default)]
	intake_compactions: u32,
	#[serde(default)]
	authorization_rewrites: u64,
	#[serde(default)]
	memory_recall_digests: BTreeMap<u64, String>,
	message_read_coverage: BTreeMap<uuid::Uuid, MessageReadCoverage>,
	message_inference_coverage: BTreeMap<uuid::Uuid, MessageReadCoverage>,
	#[serde(default)]
	exposure: ExposureState,
	#[serde(default)]
	goal_judging: crate::goal::JudgingProgress,
	#[serde(default)]
	task_outcome: Option<crate::goal::OutcomeDeclaration>,
	#[serde(default)]
	publish_failures: Vec<crate::goal::evidence::PublishAttempt>,
	#[serde(default)]
	// Boxed to keep `Context` / `Run` stack frames compact in debug builds.
	#[allow(clippy::box_collection)]
	drive_text_reads: Option<Box<Vec<DriveTextRead>>>,
	#[serde(default)]
	goal_transcript: Option<Box<crate::provider::ModelContext>>,
	#[serde(default)]
	final_completion: Option<Box<crate::deliverable::Completion>>,
	#[serde(default)]
	completion_attempt: u32,
	#[serde(default)]
	goal_resume_message: Option<uuid::Uuid>,
	#[serde(default)]
	goal_resume_settlement: Option<uuid::Uuid>,
	#[serde(default)]
	goal_resume_operation: Option<uuid::Uuid>,
	#[serde(default)]
	final_settlement: Option<Box<crate::federation::execution::settlement::FrozenSettlement>>,
	#[serde(default)]
	plugin_tools: Option<crate::agent_plugin::PluginTools>,
	#[serde(default)]
	standing_instructions: Option<crate::standing_instructions::StandingInstructions>,
	#[serde(default)]
	role_prompt: Option<crate::role_prompts::Pinned>,
	#[serde(default)]
	external_agent_seat: Option<crate::external_agent::ExternalAgentSnapshot>,
	#[serde(default)]
	share_intended: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredHistory {
	Entry(HistoryEntry),
	Legacy(ContextEvent),
}

impl<'de> Deserialize<'de> for Context {
	fn deserialize<D: serde::Deserializer<'de>>(
		deserializer: D,
	) -> std::result::Result<Self, D::Error> {
		use serde::de::Error as _;
		let stored = StoredContext::deserialize(deserializer)?;
		use crate::projection::ProjectionVersion::{Native, NativeV4, NativeV5};
		let valid = match (stored.native_revision, stored.cache_pin) {
			(Native | NativeV4, None) => true,
			(NativeV5, Some(pin)) => pin.features.rendering,
			(NativeV4, Some(pin)) => {
				!pin.task_state && !pin.features.rendering && pin.features != Default::default()
			}
			_ => false,
		};
		if !valid || stored.cache_pin.is_some_and(|pin| !pin.features.valid()) {
			return Err(D::Error::custom(
				"Native cache settings disagree with the pinned rendering",
			));
		}
		let legacy = stored
			.history
			.iter()
			.all(|entry| matches!(entry, StoredHistory::Legacy(_)));
		let journaled = stored
			.history
			.iter()
			.all(|entry| matches!(entry, StoredHistory::Entry(_)));
		let (history, journal) = match stored.journal {
			Some(journal) if journaled => {
				let history: Vec<HistoryEntry> = stored
					.history
					.into_iter()
					.filter_map(|entry| match entry {
						StoredHistory::Entry(entry) => Some(entry),
						StoredHistory::Legacy(_) => None,
					})
					.collect();
				if history.windows(2).any(|pair| pair[0].seq >= pair[1].seq)
					|| history
						.iter()
						.any(|entry| entry.seq == 0 || entry.seq > journal.head)
				{
					return Err(D::Error::custom(
						"context history is not ordered by journal sequence",
					));
				}
				(history, journal)
			}
			None if legacy => {
				let history: Vec<HistoryEntry> = stored
					.history
					.into_iter()
					.zip(1_u64..)
					.filter_map(|(entry, seq)| match entry {
						StoredHistory::Legacy(event) => Some(HistoryEntry::new(seq, event)),
						StoredHistory::Entry(_) => None,
					})
					.collect();
				let head = history.len() as u64;
				(
					history,
					JournalCursor {
						head,
						imported_through: head,
						inferred_through: 0,
					},
				)
			}
			_ => {
				return Err(D::Error::custom(
					"context mixes journaled and legacy history",
				));
			}
		};
		let mut independent_pages = Vec::new();
		let mut unresolved_independent_pages = stored.unresolved_independent_pages;
		for (source, page) in stored.independent_pages {
			use crate::topology::EvidenceSource;
			match source {
				EvidenceSource::Bound(target) => independent_pages.push((target, page)),
				EvidenceSource::LegacyUnqualified(path) => {
					if let Some(drive) = crate::media::MediaSourceRef::legacy_drive(&path) {
						independent_pages.push((drive, page));
					} else {
						unresolved_independent_pages.push((path, page));
					}
				}
				EvidenceSource::Input => return Err(D::Error::custom("unbound independent page")),
			}
		}
		Ok(Self {
			source_observation: stored.source_observation,
			source_contributions: stored.source_contributions,
			source_deliveries: stored.source_deliveries,
			source_selections: stored.source_selections,
			native_revision: stored.native_revision,
			cache_pin: stored.cache_pin,
			binding_snapshot: stored.binding_snapshot,
			legacy_summary: stored.legacy_summary.unwrap_or_default(),
			execution_summary: stored.execution_summary,
			revoked_summary_dependencies: stored.revoked_summary_dependencies,
			reasoning_withheld_from_seq: stored.reasoning_withheld_from_seq,
			run_message_summary: stored.run_message_summary,
			run_message_summary_seq: stored.run_message_summary_seq,
			media_inferred_seq: stored.media_inferred_seq,
			media_replay: stored.media_replay,
			accepted_page_images: stored.accepted_page_images,
			independent_pages,
			unresolved_independent_pages,
			history,
			journal,
			offload_reads: stored.offload_reads,
			offloaded: stored.offloaded,
			recovery: stored.recovery,
			input_anchor: stored.input_anchor,
			rejected_media: stored.rejected_media,
			ineffective_summary: stored.ineffective_summary,
			usage: stored.usage,
			compactions: stored.compactions,
			intake_compactions: stored.intake_compactions,
			authorization_rewrites: stored.authorization_rewrites,
			memory_recall_digests: stored.memory_recall_digests,
			message_read_coverage: stored.message_read_coverage,
			message_inference_coverage: stored.message_inference_coverage,
			exposure: stored.exposure,
			judgment_policy: stored
				.judgment_policy
				.unwrap_or(crate::goal::investigation::Policy::Legacy),
			investigation: stored.investigation,
			goal_judging: stored.goal_judging,
			task_outcome: stored.task_outcome,
			publish_failures: stored.publish_failures,
			drive_text_reads: stored.drive_text_reads,
			goal_transcript: stored.goal_transcript,
			final_completion: stored.final_completion,
			completion_attempt: stored.completion_attempt,
			goal_resume_message: stored.goal_resume_message,
			goal_resume_settlement: stored.goal_resume_settlement,
			goal_resume_operation: stored.goal_resume_operation,
			final_settlement: stored.final_settlement,
			plugin_tools: stored.plugin_tools,
			standing_instructions: stored.standing_instructions,
			role_prompt: stored.role_prompt,
			external_agent_seat: stored.external_agent_seat,
			share_intended: stored.share_intended,
		})
	}
}

impl Context {
	pub fn prefix_rewrites(&self) -> u64 {
		u64::from(self.compactions.saturating_sub(self.intake_compactions))
	}

	/// Record an authorization- or confidentiality-driven rewrite of sent text
	/// history so ADR 0203 `CacheProbe` classifies it as `Cause::Authorization`.
	pub fn record_authorization_rewrite(&mut self) {
		self.authorization_rewrites = self.authorization_rewrites.saturating_add(1);
	}

	/// Record a UTF-8 Drive text read without retaining any source bytes (`#2565`, ADR 0274).
	#[allow(clippy::too_many_arguments)]
	pub fn record_drive_text_read(
		&mut self,
		node: String,
		path: String,
		version: i64,
		digest: String,
		bytes: u64,
		start: u64,
		end: u64,
	) {
		const MAX_TRACKED_FILES: usize = 64;
		const MAX_TRACKED_RANGES: usize = 64;
		if node.trim().is_empty() || path.trim().is_empty() || digest.trim().is_empty() {
			return;
		}
		if start >= end || end > bytes {
			return;
		}
		let range = crate::goal::evidence::ByteRange { start, end };
		let reads = self
			.drive_text_reads
			.get_or_insert_with(|| Box::new(Vec::new()));
		if let Some(entry) = reads.iter_mut().find(|entry| {
			entry.node == node
				&& entry.path == path
				&& entry.version == version
				&& entry.digest == digest
				&& entry.bytes == bytes
		}) {
			if entry.ranges.len() >= MAX_TRACKED_RANGES {
				return;
			}
			entry.ranges.push(range);
			entry.ranges.sort_unstable_by_key(|r| (r.start, r.end));
			let mut merged: Vec<crate::goal::evidence::ByteRange> =
				Vec::with_capacity(entry.ranges.len());
			for r in entry.ranges.drain(..) {
				match merged.last_mut() {
					Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
					_ => merged.push(r),
				}
			}
			entry.ranges = merged;
		} else if reads.len() < MAX_TRACKED_FILES {
			reads.push(DriveTextRead {
				node,
				path,
				version,
				digest,
				bytes,
				ranges: vec![range],
			});
		}
	}

	/// Install a new Run's immutable rendering policy with its capabilities.
	/// Loading or rechecking an existing binding never calls this.
	pub fn admitted(
		snapshot: crate::registry::bindings::BindingSnapshot,
		standing: crate::standing_instructions::StandingInstructions,
	) -> Self {
		let mut context = Self {
			standing_instructions: Some(standing).filter(|standing| !standing.is_empty()),
			..Default::default()
		};
		context.install_binding(snapshot);
		context
	}

	/// Install a new direct External Agent seat Run without an internal
	/// `BindingSnapshot` or Aidash model (ADR 0252).
	pub fn admitted_external_agent(
		seat: crate::external_agent::ExternalAgentSnapshot,
		standing: crate::standing_instructions::StandingInstructions,
	) -> Self {
		Self {
			standing_instructions: Some(standing).filter(|standing| !standing.is_empty()),
			external_agent_seat: Some(seat),
			..Default::default()
		}
	}

	/// Returns the pinned External Agent seat snapshot when this Run targets one.
	pub fn external_agent_seat(&self) -> Option<&crate::external_agent::ExternalAgentSnapshot> {
		self.external_agent_seat.as_ref()
	}

	/// Whether this Run executes directly as an External Agent seat over ACP.
	pub fn is_external_agent_seat(&self) -> bool {
		self.external_agent_seat.is_some()
	}

	pub(crate) fn install_binding(&mut self, snapshot: crate::registry::bindings::BindingSnapshot) {
		self.binding_snapshot = Some(Box::new(snapshot));
		self.native_revision = crate::projection::ProjectionVersion::NativeV4;
	}

	/// Append an event to the projection with the next Context Journal sequence.
	pub fn push(&mut self, event: ContextEvent) {
		self.journal.head += 1;
		self.history
			.push(HistoryEntry::new(self.journal.head, event));
	}

	pub fn events(&self) -> impl DoubleEndedIterator<Item = &ContextEvent> + ExactSizeIterator {
		self.history.iter().map(|entry| &entry.event)
	}

	/// Projection entries not yet written to a journal whose head is `persisted`.
	pub fn unjournaled(&self, persisted: u64) -> impl Iterator<Item = &HistoryEntry> {
		self.history
			.iter()
			.filter(move |entry| entry.seq > persisted)
	}

	/// Model-visible summary, or `None` when there is neither an Execution
	/// Summary nor a stored legacy summary text.
	pub fn summary_projection(&self) -> Option<Value> {
		match (&self.execution_summary, self.legacy_summary.is_empty()) {
			(None, true) => None,
			(None, false) => Some(Value::String(self.legacy_summary.clone())),
			(Some(summary), legacy_empty) => {
				let mut view = summary.model_view();
				if !legacy_empty {
					view["legacy_summary"] = Value::String(self.legacy_summary.clone());
				}
				Some(view)
			}
		}
	}

	/// Provider-visible projection of this context.
	/// Lower [`Self::reasoning_withheld_from_seq`] to the earliest result now
	/// replaced as revoked or expired, and put the withheld form in place of
	/// the reasoning of every turn from it on, so no reader of the projection
	/// sees it either; the Context Journal keeps the original. Call it after
	/// every pass that replaces results so; it never raises the mark (#942).
	pub fn withhold_reasoning_after_withheld_results(&mut self) {
		let earliest = self
			.history
			.iter()
			.filter(|entry| {
				matches!(&entry.event, ContextEvent::Tool { result, .. } if ContextEvent::is_withheld_result(result))
			})
			.map(|entry| entry.seq)
			.min();
		let mut changed = false;
		if let Some(seq) = earliest {
			let updated = Some(
				self.reasoning_withheld_from_seq
					.map_or(seq, |kept| kept.min(seq)),
			);
			if updated != self.reasoning_withheld_from_seq {
				self.reasoning_withheld_from_seq = updated;
				changed = true;
			}
		}
		if let Some(from) = self.reasoning_withheld_from_seq {
			for entry in self.history.iter_mut().filter(|entry| entry.seq >= from) {
				if let ContextEvent::Assistant { reasoning, .. } = &mut entry.event
					&& let Some(recorded) = reasoning.as_ref()
				{
					let withheld = recorded.withheld();
					if withheld != *reasoning {
						*reasoning = withheld;
						changed = true;
					}
				}
			}
		}
		if changed {
			self.record_authorization_rewrite();
		}
	}

	/// Whether this Run is currently confined to isolated first reading (ADR 0211).
	pub fn is_independent_reading(&self) -> bool {
		!self.independent_pages.is_empty() || !self.unresolved_independent_pages.is_empty()
	}

	/// Whether `name` refers to `file_read` or `work_return` (never a provider tool)
	/// for isolated first reading.
	pub fn permits_isolated_tool_name(&self, name: &str) -> bool {
		if matches!(name, "file_read" | "work_return") {
			return true;
		}
		let Some(snapshot) = &self.binding_snapshot else {
			return false;
		};
		snapshot.bindings.iter().any(|binding| {
			binding.excluded_reason.is_none()
				&& binding.alias.as_deref() == Some(name)
				&& binding.narrow.provider_tool.is_none()
				&& binding.definition.config["provider"]
					.as_str()
					.and_then(crate::tool::provider_tools::declaration)
					.is_none() && ((binding.definition.config["operation"] == "file_read"
				&& binding.definition.config["provider"] == "core.files@1")
				|| binding.identity.id == "aidash.work_return")
		})
	}

	/// Return a sanitized projection of this context when [`Self::is_independent_reading`]
	/// holds, excluding inherited Memory, summaries, declared sources, and messages/tool
	/// history from other participants.
	pub fn isolated_for_independent_reading(&self) -> Self {
		if !self.is_independent_reading() {
			return self.clone();
		}
		let mut isolated = self.clone();
		isolated.source_observation = None;
		isolated.source_contributions.clear();
		isolated.source_deliveries.clear();
		isolated.source_selections.clear();
		isolated.legacy_summary.clear();
		isolated.execution_summary = None;
		isolated.revoked_summary_dependencies = None;
		isolated.memory_recall_digests.clear();
		isolated.run_message_summary.clear();
		isolated.run_message_summary_seq = 0;
		isolated.history = self
			.history
			.iter()
			.filter_map(|entry| {
				let event = match &entry.event {
					ContextEvent::MemoryRecall { .. }
					| ContextEvent::MemoryDeletionNotice { .. }
					| ContextEvent::Human { .. }
					| ContextEvent::ModelMediaObservation { .. }
					| ContextEvent::TaskLayerNotice { .. } => return None,
					ContextEvent::Evidence { items } => {
						let kept: Vec<_> = items
							.iter()
							.filter(|item| item.key == "run_messages")
							.cloned()
							.collect();
						if kept.is_empty() {
							return None;
						}
						ContextEvent::Evidence { items: kept }
					}
					ContextEvent::Tool { call, result, .. } => {
						let isolated_refusal = crate::agent_result::Recorded::read(result)
							.and_then(crate::agent_result::Recorded::code)
							== Some("independent_reading");
						if !self.permits_isolated_tool_name(&call.name) && !isolated_refusal {
							return None;
						}
						entry.event.clone()
					}
					_ => entry.event.clone(),
				};
				Some(HistoryEntry::new(entry.seq, event))
			})
			.collect();
		isolated
	}

	/// Return a fail-closed allowlisted pinned snapshot during isolated first reading.
	pub fn sanitize_pinned_for_independent_reading(&self, pinned: &Value) -> Value {
		if !self.is_independent_reading() {
			return pinned.clone();
		}
		let Some(fields) = pinned.as_object() else {
			return pinned.clone();
		};
		const ALLOWED_KEYS: [&str; 9] = [
			"identity",
			"task",
			"agent_state",
			"run_messages",
			"harness_requirements",
			"turn_instructions",
			"run_message_read_instruction",
			"deferred_run_message_reads",
			"snapshot_truncated",
		];
		let kept = fields
			.iter()
			.filter(|(key, _)| ALLOWED_KEYS.contains(&key.as_str()))
			.map(|(key, value)| (key.clone(), value.clone()))
			.collect();
		Value::Object(kept)
	}
}

/// Public inspection omits source content, detail routes, selection manifests
/// and delivery receipts; these execution records require source authority.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct InspectionContext<'a> {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub judgment_run: Option<crate::goal::investigation::JudgmentActivity>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub binding_snapshot: Option<&'a crate::registry::bindings::BindingSnapshot>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub execution_summary: Option<&'a summary::ExecutionSummary>,
	pub run_message_summary: &'a str,
	pub run_message_summary_seq: i64,
	pub media_inferred_seq: i64,
	pub history: &'a [HistoryEntry],
	pub journal: JournalCursor,
	pub usage: Option<&'a ContextUsage>,
	pub compactions: u32,
	pub message_read_coverage: &'a BTreeMap<uuid::Uuid, MessageReadCoverage>,
	pub message_inference_coverage: &'a BTreeMap<uuid::Uuid, MessageReadCoverage>,
	#[serde(skip_serializing_if = "ExposureState::is_empty")]
	pub exposure: &'a ExposureState,
	/// The most recent Goal verdict and the current no-progress count.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub goal_judging: Option<&'a crate::goal::JudgingProgress>,
	/// The plugin tools the Run pinned, with everything left out.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub plugin_tools: Option<&'a crate::agent_plugin::PluginTools>,
	/// The Tenant and Node Instructions the Run pinned at claim (#1010).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub standing_instructions: Option<&'a crate::standing_instructions::StandingInstructions>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub role_prompt: Option<&'a crate::role_prompts::Pinned>,
}
impl Context {
	pub fn inspection(&self) -> InspectionContext<'_> {
		InspectionContext {
			judgment_run: self.investigation.as_deref().map(|i| {
				let mut activity = i.activity();
				if self.goal_judging.pending.is_none()
					&& i.attempts
						.last()
						.is_some_and(|a| a.outcome == crate::goal::investigation::Outcome::Verdict)
				{
					activity.judgment = self
						.goal_judging
						.last
						.as_ref()
						.filter(|record| record.model.is_some())
						.map(|record| record.judgment.clone());
				}
				// Inspection is Run-scoped. Drive references need separate source authority.
				for tool in &mut activity.tools {
					tool.target = None;
				}
				activity
			}),
			binding_snapshot: self.binding_snapshot.as_deref(),
			execution_summary: self.execution_summary.as_deref(),
			run_message_summary: &self.run_message_summary,
			run_message_summary_seq: self.run_message_summary_seq,
			media_inferred_seq: self.media_inferred_seq,
			history: &self.history,
			journal: self.journal,
			usage: self.usage.as_ref(),
			compactions: self.compactions,
			message_read_coverage: &self.message_read_coverage,
			message_inference_coverage: &self.message_inference_coverage,
			exposure: &self.exposure,
			goal_judging: Some(&self.goal_judging).filter(|progress| !progress.is_empty()),
			plugin_tools: self.plugin_tools.as_ref(),
			standing_instructions: self.standing_instructions.as_ref(),
			role_prompt: self.role_prompt.as_ref(),
		}
	}
}
pub fn serialize_inspection_context<S: serde::Serializer>(
	context: &Option<Context>,
	serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
	context
		.as_ref()
		.map(Context::inspection)
		.serialize(serializer)
}

use crate::{Error, Result, exposure::ExposureState};
use serde_json::{Value, json};

/// Legacy text quotas count UTF-8 bytes. They do not predict provider usage.
pub fn estimated_tokens(value: &str) -> usize {
	estimated_tokens_for_bytes(value.len() as u64)
}

/// [`estimated_tokens`] for UTF-8 text known only by its byte length, such
/// as a stored Reference Document text that is not loaded.
pub fn estimated_tokens_for_bytes(bytes: u64) -> usize {
	usize::try_from(bytes).unwrap_or(usize::MAX)
}

/// Measure the encoded growth in bytes for the tool result quota.
/// Fixed instructions and tools cancel out. Provider activity may also
/// produce Responses items, so reserve the larger of the two envelopes.
pub fn tool_event_growth(context: &Context, event: &ContextEvent) -> usize {
	use crate::provider::{InputFormat, ModelContext, ModelRequest};

	let estimate = |context: &Context, input_format| {
		ModelRequest {
			context: ModelContext::Native(crate::projection::native::native_context(
				context,
				&Value::Null,
			)),
			input_format,
			// This is growth in the unit of the Run's current byte quotas.
			..Default::default()
		}
		.projection_bytes()
	};
	let base = context.isolated_for_independent_reading();
	let mut after = base.clone();
	after.push(event.clone());
	let growth = |format| estimate(&after, format).saturating_sub(estimate(&base, format));
	let has_activity = |event: &ContextEvent| matches!(event, ContextEvent::Assistant { provider_activity, .. } if !provider_activity.is_empty());
	let chat = growth(InputFormat::Chat);
	if has_activity(event) || base.events().any(has_activity) {
		chat.max(growth(InputFormat::Responses))
	} else {
		chat
	}
}

/// The Cache Scope pinned for a Native Run step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestProjection {
	Native(crate::projection::CacheScope),
}

#[derive(Clone, Copy)]
pub struct RequestBudget<'a> {
	pub input_format: crate::provider::InputFormat,
	pub window: usize,
	pub instructions: &'a str,
	pub tools: &'a [crate::provider::ToolSpec],
	pub projection: &'a RequestProjection,
}

/// The upstream tool a binding pins when it is a provider-owned tool, one the
/// provider runs inside the model request.
fn provider_tool_of(
	binding: &crate::registry::bindings::ResolvedBinding,
) -> Option<crate::tool::provider_tools::PinnedTool> {
	let tool = binding.definition.config["provider"]
		.as_str()
		.and_then(crate::tool::provider_tools::declaration)?;
	let parameters = binding.narrow.provider_tool.as_ref()?;
	Some(crate::tool::provider_tools::PinnedTool {
		tool_type: tool.tool_type.into(),
		binding: parameters.clone(),
	})
}

/// Whether `alias` names a provider-owned tool of the snapshot. The provider
/// enables such a tool only from the request's own provider tool list, so an
/// in-history Run rewrites its head to load or unload one (ADR 0188).
pub fn is_provider_owned(
	snapshot: &crate::registry::bindings::BindingSnapshot,
	alias: &str,
) -> bool {
	snapshot.bindings.iter().any(|binding| {
		binding.excluded_reason.is_none()
			&& binding.alias.as_deref() == Some(alias)
			&& provider_tool_of(binding).is_some()
	})
}

impl RequestBudget<'_> {
	pub fn request(&self, context: &Context, pinned: &Value) -> crate::provider::ModelRequest {
		let isolated = context.is_independent_reading();
		let isolated_context;
		let effective_context = if isolated {
			isolated_context = context.isolated_for_independent_reading();
			&isolated_context
		} else {
			context
		};
		let isolated_pinned;
		let effective_pinned = if isolated {
			isolated_pinned = context.sanitize_pinned_for_independent_reading(pinned);
			&isolated_pinned
		} else {
			pinned
		};
		let context_sources = &effective_context.source_contributions;
		let mut tools = self.tools.to_vec();
		let mut provider_tools = Vec::new();
		if isolated {
			tools.retain(|spec| context.permits_isolated_tool_name(&spec.name));
		} else if let Some(snapshot) = &effective_context.binding_snapshot {
			for binding in &snapshot.bindings {
				if binding.excluded_reason.is_some()
					|| !tools
						.iter()
						.any(|spec| Some(spec.name.as_str()) == binding.alias.as_deref())
				{
					continue;
				}
				if let Some(pinned) = provider_tool_of(binding) {
					// OpenRouter runs these calls inside inference and cannot
					// pause for approval of a particular effect.
					let read_only = binding.definition.config["provider"]
						.as_str()
						.and_then(crate::tool::provider_tools::declaration)
						.is_some_and(|tool| tool.is_read_only());
					if read_only {
						provider_tools.push(pinned);
					}
					tools.retain(|spec| Some(spec.name.as_str()) != binding.alias.as_deref());
				}
			}
		}
		let RequestProjection::Native(scope) = self.projection;
		// An in-history head travels with the context, so every request
		// built from it (the step's and its Summary Stage continuation)
		// uses the same wire layout and shares its prefix (ADR 0188).
		let in_history_exposure = context.exposure.head_view().is_some();
		let context = crate::provider::ModelContext::Native(
			crate::projection::native::native_context(effective_context, effective_pinned),
		);
		let mut request = crate::provider::ModelRequest {
			provider_tools,
			instructions: self.instructions.into(),
			context,
			tools,
			max_output_tokens: None,
			response_format: None,
			media_anchors: Default::default(),
			content_parts: vec![],
			cache_scope: Some(scope.clone()),
			// Enabled per step by the harness.
			cache_breakpoints: false,
			cache_ttl: None,
			tool_choice_none: false,
			in_history_exposure,
			routing_run: None,
			input_format: self.input_format,
		};
		source::fit_declared(&mut request, context_sources, self.window);
		request
	}

	pub fn remaining(&self, context: &Context, pinned: &Value) -> usize {
		self.window
			.saturating_sub(self.request(context, pinned).projection_bytes())
	}
}

/// Pinned keys that belong to the Stable Prefix part of a Native request, in
/// send order. Every other pinned key is per-step and goes to the volatile part.
pub const STABLE_KEYS: [&str; 3] = ["identity", "task", "reference_documents"];

/// Volatile keys in send order. Unlisted keys follow them alphabetically, so a
/// new pinned key can never move into, or reorder, the Stable Prefix.
const VOLATILE_KEYS: [&str; 11] = [
	"agent_state",
	"thread",
	"run_messages",
	"run_message_read_instruction",
	"deferred_run_message_reads",
	"deferred_skill_read",
	"deferred_thread_observation",
	"deferred_thread_read",
	"snapshot_truncated",
	"semantic_memory",
	"turn_instructions",
];

/// The per-step part of a Native request: the volatile pinned keys
/// in send order, then unlisted keys alphabetically, then `extra`.
pub(crate) fn volatile_part(pinned: &Value, extra: Option<(&str, &Value)>) -> String {
	struct Volatile<'a>(Vec<(&'a str, &'a Value)>);
	impl Serialize for Volatile<'_> {
		fn serialize<S: serde::Serializer>(
			&self,
			serializer: S,
		) -> std::result::Result<S::Ok, S::Error> {
			use serde::ser::SerializeMap;
			let mut map = serializer.serialize_map(Some(self.0.len()))?;
			for (key, value) in &self.0 {
				map.serialize_entry(key, value)?;
			}
			map.end()
		}
	}
	let empty = serde_json::Map::new();
	let fields = pinned.as_object().unwrap_or(&empty);
	let mut volatile = VOLATILE_KEYS
		.iter()
		.filter_map(|key| fields.get(*key).map(|value| (*key, value)))
		.collect::<Vec<_>>();
	volatile.extend(fields.iter().filter_map(|(key, value)| {
		(!STABLE_KEYS.contains(&key.as_str()) && !VOLATILE_KEYS.contains(&key.as_str()))
			.then_some((key.as_str(), value))
	}));
	volatile.extend(extra);
	serde_json::to_string(&Volatile(volatile)).expect("serializable volatile part")
}

/// Byte quota for the Stable Prefix snapshot fields of a Native request. It
/// depends only on Run-stable model limits, so bounding the same task yields
/// the same bytes on every step regardless of history or Exposure changes.
pub fn stable_snapshot_quota(window: usize) -> usize {
	window / 4
}

/// Bound a Native snapshot: Stable Prefix fields with the Run-stable quota,
/// volatile fields with this step's budget. Reference documents are added by
/// the caller afterwards and are never shrunk.
pub fn bound_native_snapshot(
	pinned: &mut Value,
	stable_quota: usize,
	volatile_budget: usize,
) -> Result<()> {
	let Some(fields) = pinned.as_object_mut() else {
		return bound_snapshot(pinned, volatile_budget);
	};
	let mut stable = serde_json::Map::new();
	for key in STABLE_KEYS {
		if let Some(value) = fields.remove(key) {
			stable.insert(key.into(), value);
		}
	}
	let mut stable = Value::Object(stable);
	let stable_fit = bound_snapshot(&mut stable, stable_quota);
	let volatile_fit = bound_snapshot(pinned, volatile_budget);
	let mut truncated = false;
	if let Value::Object(mut stable) = stable {
		truncated = stable.remove("snapshot_truncated").is_some();
		pinned
			.as_object_mut()
			.expect("volatile snapshot stays an object")
			.extend(stable);
	}
	if truncated {
		pinned["snapshot_truncated"] = json!(true);
	}
	stable_fit.and(volatile_fit)
}

/// Run-fixed byte quota for optional context. Never gates inference.
pub fn request_context_budget(
	window: usize,
	instructions: &str,
	specifications: &[crate::provider::ToolSpec],
	private_context: &Value,
	projection: &RequestProjection,
	input_format: crate::provider::InputFormat,
) -> Result<usize> {
	let request = RequestBudget {
		input_format,
		window,
		instructions,
		tools: specifications,
		projection,
	}
	.request(&Context::default(), private_context);
	Ok(window.saturating_sub(request.projection_bytes()))
}

/// Strip personal documents before sending pinned context to a compaction
/// provider. Complete-request fitting still counts the original pinned context.
pub fn compaction_snapshot(pinned: &Value) -> Value {
	let mut snapshot = pinned.clone();
	if let Some(object) = snapshot.as_object_mut() {
		object.remove("reference_documents");
	}
	snapshot
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContextUsage {
	pub input_tokens: Option<u64>,
	pub output_tokens: Option<u64>,
	pub context_window: usize,
	pub compactions: u32,
	/// Exposure accounting of a `deferred@1` request.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub exposure: Option<crate::exposure::ExposureUsage>,
}

/// Bound optional snapshot material independently of the durable journal. IDs
/// remain intact; a marker tells the model to retrieve omitted details via tools.
pub fn bound_snapshot(pinned: &mut Value, budget: usize) -> Result<()> {
	if estimated_tokens(&pinned.to_string()) <= budget {
		return Ok(());
	}
	pinned["snapshot_truncated"] = json!(true);
	fn shrink(value: &mut Value, field: &str) -> bool {
		match value {
			Value::String(text)
				if text.len() > 256 && !field.ends_with("id") && !field.ends_with("version") =>
			{
				let end = text
					.char_indices()
					.take_while(|(i, _)| *i <= text.len() / 2)
					.last()
					.map_or(0, |(i, _)| i);
				text.truncate(end);
				text.push_str("… [truncated]");
				true
			}
			Value::Array(values) if values.len() > 1 => {
				values.drain(..values.len() / 2);
				true
			}
			Value::Array(values) => values.iter_mut().any(|v| shrink(v, field)),
			Value::Object(values) => {
				if values.iter_mut().any(|(key, v)| shrink(v, key)) {
					return true;
				}
				if matches!(
					field,
					"state" | "requirements" | "content" | "data" | "memory"
				) && values.len() > 1
				{
					let keys = values
						.keys()
						.take(values.len() / 2)
						.cloned()
						.collect::<Vec<_>>();
					for key in keys {
						values.remove(&key);
					}
					return true;
				}
				false
			}
			_ => false,
		}
	}
	while estimated_tokens(&pinned.to_string()) > budget {
		if !shrink(pinned, "") {
			return Err(Error::Invalid(
				"model window cannot fit the minimum task context".into(),
			));
		}
	}
	Ok(())
}

/// Reads and discards a removed field; it holds nothing and is never written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LegacyUnavailable(());

impl<'de> Deserialize<'de> for LegacyUnavailable {
	fn deserialize<D: serde::Deserializer<'de>>(
		deserializer: D,
	) -> std::result::Result<Self, D::Error> {
		serde::de::IgnoredAny::deserialize(deserializer).map(|_| Self(()))
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContextEvent {
	MemoryDeletionNotice {
		notice: crate::memory::DeletionNotice,
	},
	/// Bounded cross-Run memory recalled from the Task at Run start.
	MemoryRecall {
		sources: Vec<crate::memory::Evidence>,
		/// Delivered L0 Memory Index references (without bodies) for live
		/// hydration and Read Recheck fidelity (ADR 0241/0242).
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		documents: Vec<crate::memory::l0::DeliveredDocument>,
		/// Hydrated only for a provider request; never persisted in the Journal.
		#[serde(skip)]
		#[schemars(skip)]
		content: Option<Value>,
		// Stored Runs still carry the removed `unavailable` key (#1450).
		#[serde(default, skip_serializing, rename = "unavailable")]
		#[schemars(skip)]
		legacy_unavailable: LegacyUnavailable,
	},
	Tool {
		call: crate::provider::ToolCall,
		#[serde(deserialize_with = "crate::entities::required_json")]
		result: Value,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		media: Option<Box<crate::media::MediaReference>>,
	},
	Human {
		request: String,
		request_kind: String,
		#[serde(deserialize_with = "crate::entities::required_json")]
		response: Value,
	},
	ModelMediaObservation {
		text: String,
		through_seq: Option<i64>,
		truncated: bool,
	},
	RunMessageReadRequired {
		message_ids: Vec<uuid::Uuid>,
	},
	RunMessageSummaryRequired {
		through_seq: i64,
		max_bytes: Option<usize>,
		reason: Option<String>,
	},
	/// The accepted response that opens a Model Turn, recorded only for Runs
	/// on the Native Projection Version: its text and the IDs of its tool
	/// calls in the model's order. Each executed call's `Tool` event follows
	/// and carries the call itself. The provider's reasoning is recorded as
	/// received when the route passes it back, and every later request of the
	/// Run resends it unchanged (#942); events recorded before have none.
	Assistant {
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		provider_activity: Vec<Value>,
		epoch: i64,
		text: String,
		calls: Vec<String>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		reasoning: Option<crate::provider::reasoning::Reasoning>,
	},
	/// A final answer cited evidence this Run never received. Recorded once
	/// per user input (`through_seq` is the Run's observed input sequence); a
	/// second invalid answer to the same input is withheld.
	CitationCorrectionRequired {
		invalid: Vec<String>,
		through_seq: i64,
	},
	/// A final answer was held because the only open subtasks are ones nobody
	/// will run. Each Task is named here once; a later final answer abandons
	/// those this Run created (#772).
	UnassignedTasksTold {
		tasks: Vec<ToldTask>,
	},
	TaskLayerNotice {
		stint: uuid::Uuid,
		notice: PodNotice,
	},
	GoalFeedback {
		notice: GoalNotice,
	},
	/// The bookkeeping of a Native step (#942): the Agent's state, this
	/// step's instructions and deferred reads, and open markers. It holds no
	/// evidence, so no authority change ever alters it. It is recorded only
	/// when it differs from the last one in history and is sent at its
	/// position, so later requests keep the same prefix.
	StepState {
		state: Value,
		/// The Harness requirements of a `structured@*` contract, sent with
		/// trust `aidash` after the state.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		harness: Option<Value>,
	},
	/// Evidence a Native step admitted that history did not hold yet (#942):
	/// thread observation entries and Run messages. Like a tool result it
	/// is appended once and sent at its position; only offloading or
	/// compaction removes it.
	Evidence {
		items: Vec<EvidenceItem>,
	},
	/// What a Load or Unload changed for an in-history Run (ADR 0188),
	/// recorded where the step that made it ended. It renders only while the
	/// Request Head it was appended to is current; the Context Journal keeps
	/// it for good.
	ExposureEntry {
		entry: crate::exposure::ExposureEntry,
	},
}

/// One admitted piece of per-step evidence: an entry of a collection, or a
/// whole field, of one pinned key.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EvidenceItem {
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub media: Vec<crate::media::MediaReference>,
	/// Original Run message number when a Journal marker replaces the message.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub media_message_seq: Option<i64>,
	/// The pinned key, such as `thread` or `run_messages`.
	pub key: String,
	/// The field of the key's object the item belongs to; absent when the key
	/// holds a list.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub field: Option<String>,
	/// Whether the item is one entry of a list rather than a whole field.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub listed: bool,
	/// Digest of the key, field and content. It identifies the item after
	/// its content was offloaded, so a later step never appends it again.
	pub digest: String,
	pub content: Value,
}

impl EvidenceItem {
	pub fn run_message_seq(&self) -> Option<i64> {
		if self.key != "run_messages" {
			return None;
		}
		self.media_message_seq
			.or_else(|| self.content["seq"].as_i64())
			.or_else(|| self.content["content"]["seq"].as_i64())
	}

	pub fn new(key: &str, field: Option<&str>, listed: bool, content: Value) -> Self {
		Self {
			media: Vec::new(),
			media_message_seq: None,
			key: key.to_owned(),
			field: field.map(str::to_owned),
			listed,
			digest: Self::digest(key, field, &content),
			content,
		}
	}

	/// The identity of `content` under `key` and `field`.
	pub fn digest(key: &str, field: Option<&str>, content: &Value) -> String {
		crate::registry::rules::digest(&json!([key, field, content]))
	}
}

/// A subtask the model was told has nobody to run it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToldTask {
	pub id: uuid::Uuid,
	pub title: String,
}

/// What an elided result tells the model in place of the content it removed.
pub const ELIDED_NOTE: &str = "The original result remains in the Context Journal. Use Journal Query or its range-read fallback to inspect it.";

impl ContextEvent {
	pub fn tool(call: crate::provider::ToolCall, result: Value) -> Self {
		Self::Tool {
			call,
			result,
			media: None,
		}
	}

	/// A Native tool result removed by compaction. It keeps its call, so the
	/// rendered Model Turn still pairs the same `tool_call_id` (ADR 0015).
	pub fn elided_result(call_id: &str) -> Value {
		// The note keeps a model from fetching the result again by reflex (#626).
		json!({"elided": true, "invocation": call_id, "note": ELIDED_NOTE})
	}

	/// Whether this result has the shape of an [`Self::elided_result`]. Any
	/// tool may return it too, so only the journaled original tells what the
	/// call returned.
	pub fn is_elided_result(result: &Value) -> bool {
		let result = crate::agent_result::payload(result);
		result["elided"] == json!(true) && result["invocation"].is_string()
	}

	/// A research tool result whose evidence was revoked. Later model requests
	/// carry this instead; the Context Journal keeps the original (ADR 0046).
	pub fn revoked_result(call_id: &str) -> Value {
		json!({
			"contract": REVOKED_RESULT_CONTRACT,
			"revoked": true,
			"invocation": call_id,
			"explanation": "This Run's Research evidence was revoked. Its content can no longer be read or cited.",
		})
	}

	/// Whether this result is already a [`Self::revoked_result`]. Only its
	/// contract marker counts: any tool may return the other fields.
	pub fn is_revoked_result(result: &Value) -> bool {
		let result = crate::agent_result::payload(result);
		result["contract"] == REVOKED_RESULT_CONTRACT
			&& result["revoked"] == json!(true)
			&& result["invocation"].is_string()
	}

	/// A research result the Research account terms no longer keep. Later
	/// model requests carry this instead; the Context Journal keeps the
	/// reference (ADR 0083). Unlike a revoked result, its call's arguments,
	/// which Aidash itself sent, stay.
	pub fn expired_result(call_id: &str) -> Value {
		json!({
			"contract": EXPIRED_RESULT_CONTRACT,
			"expired": true,
			"invocation": call_id,
			"explanation": "The research service's account terms no longer let this result be kept. Search or read again if it is still needed.",
		})
	}

	/// Whether this result is already an [`Self::expired_result`]. Only its
	/// contract marker counts: any tool may return the other fields.
	pub fn is_expired_result(result: &Value) -> bool {
		let result = crate::agent_result::payload(result);
		result["contract"] == EXPIRED_RESULT_CONTRACT
			&& result["expired"] == json!(true)
			&& result["invocation"].is_string()
	}

	/// This event without recorded reasoning, as every reader other than the
	/// Run's own later requests receives it (#942).
	pub fn without_reasoning(mut self) -> Self {
		if let Self::Assistant { reasoning, .. } = &mut self {
			*reasoning = None;
		}
		self
	}

	/// Whether this result is a placeholder for content the Run may no longer
	/// send: revoked (ADR 0046) or expired research. Reasoning recorded after
	/// it is not resent (#942).
	pub fn is_withheld_result(result: &Value) -> bool {
		Self::is_revoked_result(result) || Self::is_expired_result(result)
	}

	/// What replaces a revoked research call's arguments, which name the
	/// query or address that was disclosed.
	pub fn revoked_arguments() -> Value {
		json!({"revoked": true})
	}
}

impl ContextEvent {
	pub fn encoded_len(&self) -> usize {
		serde_json::to_vec(self).map_or(usize::MAX, |v| v.len())
	}
}

impl std::fmt::Display for ContextEvent {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		serde_json::to_string(self)
			.map_err(|_| std::fmt::Error)?
			.fmt(f)
	}
}

impl std::fmt::Display for Context {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		serde_json::to_string(self)
			.map_err(|_| std::fmt::Error)?
			.fmt(f)
	}
}
use serde::{Deserialize, Serialize};

pub mod observation;
pub mod offload;
pub mod page_images;

pub mod sources;

pub mod journal_export;
pub mod journal_query;
pub mod lifecycle;
pub mod policy;
pub mod recovery;
pub mod summary;

#[cfg(test)]
mod journal_tests;
#[cfg(test)]
mod page_images_tests;
#[cfg(test)]
mod plugin_tools_tests;

pub mod source;

fn is_zero_u32(value: &u32) -> bool {
	*value == 0
}

fn is_zero_u64(value: &u64) -> bool {
	*value == 0
}

#[cfg(test)]
mod memory_recall_legacy_tests {
	use super::ContextEvent;
	use rstest::rstest;
	use serde_json::json;

	/// Stored Runs carry `unavailable`, which no longer exists (#1450).
	#[rstest]
	#[case(false)]
	#[case(true)]
	fn a_stored_memory_recall_reads_without_its_removed_key(#[case] unavailable: bool) {
		// Arrange
		let stored = json!({"kind":"memory_recall","sources":[],"unavailable":unavailable});

		// Act
		let event: ContextEvent = serde_json::from_value(stored).unwrap();
		let written = serde_json::to_value(&event).unwrap();

		// Assert
		assert!(matches!(event, ContextEvent::MemoryRecall { .. }));
		assert_eq!(written, json!({"kind":"memory_recall","sources":[]}));
		let schema = json!(schemars::schema_for!(ContextEvent));
		let recall = schema["oneOf"]
			.as_array()
			.unwrap()
			.iter()
			.map(|variant| &variant["properties"])
			.find(|fields| fields["kind"]["const"] == "memory_recall")
			.unwrap();
		assert!(recall["sources"].is_object());
		assert!(recall["unavailable"].is_null());
	}

	#[rstest]
	fn authorization_rewrite_fields_default_omitted_and_roundtrip() {
		use super::Context;
		let default = Context::default();
		let encoded = serde_json::to_value(&default).unwrap();
		assert!(encoded.get("authorization_rewrites").is_none());
		assert!(encoded.get("memory_recall_digests").is_none());
		let decoded: Context = serde_json::from_value(encoded).unwrap();
		assert_eq!(decoded.authorization_rewrites, 0);
		assert!(decoded.memory_recall_digests.is_empty());

		let mut changed = default;
		changed.record_authorization_rewrite();
		changed.memory_recall_digests.insert(1, "sha256:abc".into());
		let stored = serde_json::to_value(&changed).unwrap();
		assert_eq!(stored["authorization_rewrites"], json!(1));
		assert_eq!(stored["memory_recall_digests"], json!({"1": "sha256:abc"}));
		let roundtripped: Context = serde_json::from_value(stored).unwrap();
		assert_eq!(roundtripped.authorization_rewrites, 1);
		assert_eq!(
			roundtripped
				.memory_recall_digests
				.get(&1)
				.map(String::as_str),
			Some("sha256:abc")
		);
	}

	#[rstest]
	fn withhold_reasoning_advances_counter_only_when_state_changes() {
		use super::{Context, ContextEvent};
		use crate::provider::{
			ToolCall,
			reasoning::{ChatTextField, Reasoning},
		};
		let call = |id: &str| ToolCall {
			id: id.into(),
			name: "workspace_read".into(),
			arguments: json!({"id": id}),
		};
		let mut context = Context::default();
		context.push(ContextEvent::Assistant {
			provider_activity: vec![],
			epoch: 1,
			text: String::new(),
			calls: vec!["a".into()],
			reasoning: Some(Reasoning::ChatText {
				field: ChatTextField::ReasoningContent,
				text: "before".into(),
			}),
		});
		context.push(ContextEvent::tool(call("a"), json!({"ok": true})));
		context.withhold_reasoning_after_withheld_results();
		assert_eq!(context.authorization_rewrites, 0);

		context.history[1].event = ContextEvent::tool(call("a"), ContextEvent::revoked_result("a"));
		context.push(ContextEvent::Assistant {
			provider_activity: vec![],
			epoch: 2,
			text: String::new(),
			calls: vec!["b".into()],
			reasoning: Some(Reasoning::ChatText {
				field: ChatTextField::ReasoningContent,
				text: "secret".into(),
			}),
		});
		context.withhold_reasoning_after_withheld_results();
		assert_eq!(context.authorization_rewrites, 1);
		context.withhold_reasoning_after_withheld_results();
		assert_eq!(context.authorization_rewrites, 1);

		// A newly added turn with reasoning after the withheld mark also advances once.
		context.push(ContextEvent::Assistant {
			provider_activity: vec![],
			epoch: 3,
			text: String::new(),
			calls: vec!["c".into()],
			reasoning: Some(Reasoning::ChatText {
				field: ChatTextField::ReasoningContent,
				text: "later secret".into(),
			}),
		});
		context.withhold_reasoning_after_withheld_results();
		assert_eq!(context.authorization_rewrites, 2);
		context.withhold_reasoning_after_withheld_results();
		assert_eq!(context.authorization_rewrites, 2);
	}
}

#[cfg(test)]
mod independent_reading_tests {
	use super::*;
	use crate::{
		context::source::{
			CandidateIdentity, Completeness, SourceContribution, SourcePlacement, Volatility,
		},
		memory::{DeletionNotice, Evidence as MemoryEvidence},
		projection::CacheScope,
		provider::{InputFormat, ModelContext, ToolCall, ToolSpec},
		registry::{
			Entry,
			bindings::{BindingOrigin, BindingSnapshot, Narrowing, QualifiedRef, ResolvedBinding},
		},
	};
	use serde_json::json;
	use uuid::Uuid;

	#[test]
	fn independent_pages_defaults_empty_and_roundtrips_with_stored_context() {
		let default = Context::default();
		assert!(default.independent_pages.is_empty());
		assert!(!default.is_independent_reading());
		let serialized = serde_json::to_value(&default).unwrap();
		assert!(serialized.get("independent_pages").is_none());

		let mut stored = serialized;
		stored["independent_pages"] = json!([
			["docs/scan.pdf", 2],
			["Drive able-oak-abcd1234:/docs/book.pdf", 3]
		]);
		let decoded: Context = serde_json::from_value(stored).unwrap();
		assert!(decoded.is_independent_reading());
		assert_eq!(
			decoded.unresolved_independent_pages,
			vec![("docs/scan.pdf".into(), 2)]
		);
		assert_eq!(
			decoded.independent_pages,
			vec![(
				crate::media::MediaSourceRef::drive("able-oak-abcd1234", "docs/book.pdf").unwrap(),
				3
			)]
		);
		let again: Context = serde_json::from_value(json!(decoded)).unwrap();
		assert_eq!(again.independent_pages, decoded.independent_pages);
		assert_eq!(
			again.unresolved_independent_pages,
			decoded.unresolved_independent_pages
		);
	}

	#[test]
	fn request_budget_strips_memory_thread_summaries_and_provider_tools_when_isolated() {
		let provider_ref = QualifiedRef {
			registry_deployment: String::new(),
			id: "provider.openrouter.web_search@1".into(),
			version: "1.0.0".into(),
		};
		let provider_entry: Entry = serde_json::from_value(json!({
			"id": "provider.openrouter.web_search@1",
			"version": "1.0.0",
			"kind": "tool",
			"name": {"en": "Web Search"},
			"description": {"en": "Provider web search"},
			"config": {"provider": "provider.openrouter.web_search@1", "operation": "web_search"}
		}))
		.unwrap();
		let source_ref = QualifiedRef {
			registry_deployment: String::new(),
			id: "aidash.semantic_memory".into(),
			version: "1.0.0".into(),
		};
		let mut context = Context {
			independent_pages: vec![(
				crate::media::MediaSourceRef::drive("able-oak-abcd1234", "docs/scan.pdf").unwrap(),
				1,
			)],
			legacy_summary: "prior reader summary".into(),
			run_message_summary: "other participant said hi".into(),
			run_message_summary_seq: 3,
			binding_snapshot: Some(Box::new(BindingSnapshot {
				task_model: None,
				schema_version: 1,
				agent: QualifiedRef {
					registry_deployment: String::new(),
					id: "aidash.worker".into(),
					version: "1.0.0".into(),
				},
				remote: false,
				bindings: vec![ResolvedBinding {
					identity: provider_ref,
					definition: provider_entry,
					digest: "d".into(),
					origin: BindingOrigin::Explicit,
					alias: Some("web_search".into()),
					narrow: Narrowing {
						provider_tool: Some(crate::tool::provider_tools::Parameters {
							max_tool_calls: 2,
							parameters: json!({}),
						}),
						..Default::default()
					},
					installation: None,
					provider_contract_digest: None,
					provider_implementation: None,
					excluded_reason: None,
				}],
				definitions: vec![],
				agent_plugins: vec![],
			})),
			source_contributions: vec![SourceContribution {
				identity: CandidateIdentity {
					source: source_ref,
					item: "semantic_memory/0".into(),
					revision: "1".into(),
					range: None,
				},
				content: json!({"secret": "inherited memory"}),
				provenance: vec![],
				dependencies: vec![],
				completeness: Completeness::Complete,
				detail: None,
				placement: Some(SourcePlacement {
					slot: "semantic_memory".into(),
					pointer: String::new(),
					volatility: Some(Volatility::Step),
				}),
				mandatory: true,
				fetched_digest: "d".into(),
				content_digest: "d".into(),
			}],
			..Default::default()
		};
		context.push(ContextEvent::MemoryRecall {
			sources: vec![MemoryEvidence::Publication {
				id: Uuid::nil(),
				revision: 1,
			}],
			documents: vec![],
			content: Some(json!({"facts": ["peer transcription"]})),
			legacy_unavailable: Default::default(),
		});
		context.push(ContextEvent::MemoryDeletionNotice {
			notice: DeletionNotice {
				deleted_unit: Uuid::nil(),
				deleted_text: "deleted fact".into(),
				read_deleted_unit: true,
				marked_facts: vec![],
			},
		});
		context.push(ContextEvent::Evidence {
			items: vec![
				EvidenceItem::new("thread", None, false, json!({"messages": ["peer answer"]})),
				EvidenceItem::new(
					"run_messages",
					None,
					true,
					json!({"seq": 1, "content": "Read docs/scan.pdf page 1"}),
				),
			],
		});
		context.push(ContextEvent::Tool {
			call: ToolCall {
				id: "c1".into(),
				name: "thread_read".into(),
				arguments: json!({}),
			},
			result: json!({"content": "other reader draft"}),
			media: None,
		});
		context.push(ContextEvent::Tool {
			call: ToolCall {
				id: "c2".into(),
				name: "file_read".into(),
				arguments: json!({"path": "docs/scan.pdf", "page": 1, "representation": "page_image"}),
			},
			result: json!({"status": "completed"}),
			media: None,
		});

		let tools = vec![
			ToolSpec {
				name: "file_read".into(),
				description: "read".into(),
				parameters: json!({"type": "object"}),
			},
			ToolSpec {
				name: "work_return".into(),
				description: "return".into(),
				parameters: json!({"type": "object"}),
			},
			ToolSpec {
				name: "web_search".into(),
				description: "search".into(),
				parameters: json!({"type": "object"}),
			},
			ToolSpec {
				name: "shell".into(),
				description: "shell".into(),
				parameters: json!({"type": "object"}),
			},
		];
		let pinned = json!({
			"identity": {"agent_id": "reader-a"},
			"task": {"id": Uuid::nil()},
			"run_messages": [{"seq": 1, "content": "Read docs/scan.pdf page 1"}],
			"semantic_memory": {"facts": ["do not leak"]},
			"thread": {"messages": ["peer text"]},
			"subnode_results": {"items": ["peer output"]}
		});
		let projection = RequestProjection::Native(CacheScope {
			tenant: "t".into(),
			key_version: 1,
		});
		let budget = RequestBudget {
			input_format: InputFormat::Chat,
			window: 128_000,
			instructions: "sys",
			tools: &tools,

			projection: &projection,
		};

		let request = budget.request(&context, &pinned);
		assert!(request.provider_tools.is_empty());
		let tool_names: Vec<_> = request.tools.iter().map(|t| t.name.as_str()).collect();
		assert_eq!(tool_names, vec!["file_read", "work_return"]);

		let serialized = serde_json::to_string(&request.context).unwrap();
		assert!(!serialized.contains("inherited memory"));
		assert!(!serialized.contains("peer transcription"));
		assert!(!serialized.contains("deleted fact"));
		assert!(!serialized.contains("peer answer"));
		assert!(!serialized.contains("other reader draft"));
		assert!(!serialized.contains("prior reader summary"));
		assert!(!serialized.contains("other participant said hi"));
		assert!(!serialized.contains("do not leak"));
		assert!(!serialized.contains("peer text"));
		assert!(!serialized.contains("peer output"));
		assert!(serialized.contains("Read docs/scan.pdf page 1"));
		assert!(serialized.contains("file_read"));

		let ModelContext::Native(native) = &request.context else {
			panic!("expected native context");
		};
		assert!(native.attachments.iter().all(|env| !matches!(
			env.source,
			crate::projection::native::Source::ExecutionSummary
				| crate::projection::native::Source::RunMessageSummary
				| crate::projection::native::Source::ContextSource
		)));
	}
}
