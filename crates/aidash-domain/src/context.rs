//! Durable context, inference budgeting, and pinned-context rules.

use crate::notice::TurnNotice;
use crate::{Error, Result, exposure::ExposureState};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MessageReadCoverage {
	pub total_chars: usize,
	pub ranges: Vec<[usize; 2]>,
}

/// Identifies withheld results even when a tool also returns a `revoked` field.
pub const REVOKED_RESULT_CONTRACT: &str = "aidash.research.revoked/1";
/// Marks an expired result, whose arguments are still visible.
pub const EXPIRED_RESULT_CONTRACT: &str = "aidash.research.expired/1";

/// One Context Projection event with its durable Context Journal sequence.
/// The journal keeps the original event; the projection may later truncate it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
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

/// Position within one Run's Context Journal.
/// Entries up to `inferred_through` were present when an inference was accepted.
#[derive(
	Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct JournalCursor {
	pub head: u64,
	#[serde(default)]
	pub inferred_through: u64,
}

#[derive(Debug, Clone, Default, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Context {
	/// Immutable rendering policy pinned at admission.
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
	/// across recovery and compaction for this Run.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub accepted_page_images: Vec<crate::media::PageImageSelection>,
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
	/// history, including revoked summaries and withheld reasoning.
	#[serde(default, skip_serializing_if = "is_zero_u64")]
	pub authorization_rewrites: u64,
	// Execution proof stays out of provider context and survives history
	// compaction, which may remove the tool events that established it.
	pub message_read_coverage: BTreeMap<crate::ids::MessageId, MessageReadCoverage>,
	// A tool read is proof only after its content survived compaction and was
	// sent in a provider request. Keep that separate from completed tool reads.
	pub message_inference_coverage: BTreeMap<crate::ids::MessageId, MessageReadCoverage>,
	/// Load changes of a `deferred@1` Run.
	#[serde(default, skip_serializing_if = "ExposureState::is_empty")]
	pub exposure: ExposureState,
	/// The plugin tools the Run pinned at its first step (ADR 0073). `None` means not pinned yet;
	/// a Run without Agent Plugins never sets it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub plugin_tools: Option<crate::agent_plugin::PluginTools>,
	/// The Workspace and Duty instructions pinned when the Run was claimed
	/// (#1010). `None` means none were pinned; editing them never changes a
	/// Run already under way.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub standing_instructions: Option<crate::standing_instructions::StandingInstructions>,
	/// What an External Agent's Run is pinned to (ADR 0291).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub external_agent: Option<crate::external_agent::ExternalAgentSnapshot>,
}

/// Check the cache policy and history together when loading a Run's context.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredContext {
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
	#[serde(default)]
	reasoning_withheld_from_seq: Option<u64>,
	run_message_summary: String,
	run_message_summary_seq: i64,
	media_inferred_seq: i64,
	#[serde(default)]
	media_replay: crate::media::MediaReplay,
	#[serde(default)]
	accepted_page_images: Vec<crate::media::PageImageSelection>,
	history: Vec<HistoryEntry>,
	journal: JournalCursor,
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
	usage: Option<ContextUsage>,
	compactions: u32,
	#[serde(default)]
	intake_compactions: u32,
	#[serde(default)]
	authorization_rewrites: u64,
	message_read_coverage: BTreeMap<crate::ids::MessageId, MessageReadCoverage>,
	message_inference_coverage: BTreeMap<crate::ids::MessageId, MessageReadCoverage>,
	#[serde(default)]
	exposure: ExposureState,
	#[serde(default)]
	plugin_tools: Option<crate::agent_plugin::PluginTools>,
	#[serde(default)]
	standing_instructions: Option<crate::standing_instructions::StandingInstructions>,
	#[serde(default)]
	external_agent: Option<crate::external_agent::ExternalAgentSnapshot>,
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
		let history = stored.history;
		let journal = stored.journal;
		if journal.inferred_through > journal.head
			|| history.windows(2).any(|pair| pair[0].seq >= pair[1].seq)
			|| history
				.iter()
				.any(|entry| entry.seq == 0 || entry.seq > journal.head)
		{
			return Err(D::Error::custom(
				"context history is not ordered by journal sequence",
			));
		}
		Ok(Self {
			native_revision: stored.native_revision,
			cache_pin: stored.cache_pin,
			binding_snapshot: stored.binding_snapshot,
			execution_summary: stored.execution_summary,
			revoked_summary_dependencies: stored.revoked_summary_dependencies,
			reasoning_withheld_from_seq: stored.reasoning_withheld_from_seq,
			run_message_summary: stored.run_message_summary,
			run_message_summary_seq: stored.run_message_summary_seq,
			media_inferred_seq: stored.media_inferred_seq,
			media_replay: stored.media_replay,
			accepted_page_images: stored.accepted_page_images,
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
			message_read_coverage: stored.message_read_coverage,
			message_inference_coverage: stored.message_inference_coverage,
			exposure: stored.exposure,
			plugin_tools: stored.plugin_tools,
			standing_instructions: stored.standing_instructions,
			external_agent: stored.external_agent,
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

	/// Install a new External Agent Run without an internal `BindingSnapshot`
	/// or Aidash model (ADR 0291).
	pub fn admitted_external_agent(
		agent: crate::external_agent::ExternalAgentSnapshot,
		standing: crate::standing_instructions::StandingInstructions,
	) -> Self {
		Self {
			standing_instructions: Some(standing).filter(|standing| !standing.is_empty()),
			external_agent: Some(agent),
			..Default::default()
		}
	}

	/// Returns the ACP target pinned by this Run.
	pub fn external_agent(&self) -> Option<&crate::external_agent::ExternalAgentSnapshot> {
		self.external_agent.as_ref()
	}

	/// Whether this Run executes directly as an External Agent over ACP.
	pub fn is_external_agent(&self) -> bool {
		self.external_agent.is_some()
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

	/// A structured summary only, never an implicit source of Workspace Memory.
	pub fn summary_projection(&self) -> Option<Value> {
		self.execution_summary
			.as_ref()
			.map(|summary| summary.model_view())
	}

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
}

/// Omit internal execution details such as accepted media and provider cache policy.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct InspectionContext<'a> {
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
	pub message_read_coverage: &'a BTreeMap<crate::ids::MessageId, MessageReadCoverage>,
	pub message_inference_coverage: &'a BTreeMap<crate::ids::MessageId, MessageReadCoverage>,
	#[serde(skip_serializing_if = "ExposureState::is_empty")]
	pub exposure: &'a ExposureState,
	/// The plugin tools the Run pinned, with everything left out.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub plugin_tools: Option<&'a crate::agent_plugin::PluginTools>,
	/// The Workspace and Duty instructions the Run pinned at claim (#1010).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub standing_instructions: Option<&'a crate::standing_instructions::StandingInstructions>,
}
impl Context {
	pub fn inspection(&self) -> InspectionContext<'_> {
		InspectionContext {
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
			plugin_tools: self.plugin_tools.as_ref(),
			standing_instructions: self.standing_instructions.as_ref(),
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
	let mut after = context.clone();
	after.push(event.clone());
	let growth = |format| estimate(&after, format).saturating_sub(estimate(context, format));
	let has_activity = |event: &ContextEvent| matches!(event, ContextEvent::Assistant { provider_activity, .. } if !provider_activity.is_empty());
	let chat = growth(InputFormat::Chat);
	if has_activity(event) || context.events().any(has_activity) {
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
		let mut tools = self.tools.to_vec();
		let mut provider_tools = Vec::new();
		if let Some(snapshot) = &context.binding_snapshot {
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
			crate::projection::native::native_context(context, pinned),
		);
		crate::provider::ModelRequest {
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
		}
	}

	pub fn remaining(&self, context: &Context, pinned: &Value) -> usize {
		self.window
			.saturating_sub(self.request(context, pinned).projection_bytes())
	}
}

/// Pinned keys that belong to the Stable Prefix part of a Native request, in
/// send order. Other per-step keys require explicit admission.
pub const STABLE_KEYS: [&str; 3] = ["identity", "task", "reference_documents"];

/// Per-step fields allowed outside the recorded history and the stable attachments.
/// Unknown fields, in particular an unsolicited Memory index, never reach the model.
pub(crate) fn volatile_part(pinned: &Value) -> String {
	const FIELDS: &[&str] = &[
		"clock",
		"remaining_budget",
		"current_services",
		"snapshot_truncated",
		"url_intents",
		"reference_images",
	];
	let fields: BTreeMap<_, _> = FIELDS
		.iter()
		.filter_map(|key| {
			pinned
				.get(*key)
				.filter(|value| !value.is_null())
				.map(|value| (*key, value))
		})
		.collect();
	serde_json::to_string(&fields).expect("serializable volatile fields")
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
				if matches!(field, "state" | "requirements" | "content" | "data")
					&& values.len() > 1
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

/// JSON null is a valid response. An absent field is a malformed event.
fn required_json<'de, D: serde::Deserializer<'de>>(
	deserializer: D,
) -> std::result::Result<Value, D::Error> {
	Value::deserialize(deserializer)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContextEvent {
	/// Delivered at a turn boundary, independently of any tool result (ADR 0290).
	TurnNotice { notice: TurnNotice },
	PodNotice {
		notice: crate::agent_result::PodNotice,
	},
	Tool {
		call: crate::provider::ToolCall,
		#[serde(deserialize_with = "required_json")]
		result: Value,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		media: Option<Box<crate::media::MediaReference>>,
	},
	Human {
		request: String,
		request_kind: String,
		#[serde(deserialize_with = "required_json")]
		response: Value,
	},
	ModelMediaObservation {
		text: String,
		through_seq: Option<i64>,
		truncated: bool,
	},
	RunMessageReadRequired {
		message_ids: Vec<crate::ids::MessageId>,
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
	/// Board entries and Run messages. Like a tool result it
	/// is appended once and sent at its position; only offloading or
	/// compaction removes it.
	Evidence { items: Vec<EvidenceItem> },
	/// What a Load or Unload changed for an in-history Run (ADR 0188),
	/// recorded where the step that made it ended. It renders only while the
	/// Request Head it was appended to is current; the Context Journal keeps
	/// it for good.
	ExposureEntry {
		entry: crate::exposure::ExposureEntry,
	},
}

crate::text::text_enum! {
	/// Only these sources may enter the model history as automatic evidence.
	pub enum EvidenceKey {
		Board => "board",
		RunMessages => "run_messages",
	}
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
	/// The pinned key, such as `board` or `run_messages`.
	pub key: EvidenceKey,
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
		if self.key != EvidenceKey::RunMessages {
			return None;
		}
		self.media_message_seq
			.or_else(|| self.content["seq"].as_i64())
	}

	pub fn new(key: EvidenceKey, field: Option<&str>, listed: bool, content: Value) -> Self {
		Self {
			media: Vec::new(),
			media_message_seq: None,
			key,
			field: field.map(str::to_owned),
			listed,
			digest: Self::digest(key, field, &content),
			content,
		}
	}

	/// The identity of `content` under `key` and `field`.
	pub fn digest(key: EvidenceKey, field: Option<&str>, content: &Value) -> String {
		crate::registry::rules::digest(&json!([key, field, content]))
	}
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

pub mod offload;
pub mod page_images;

pub mod journal_export;
pub mod journal_query;
pub mod lifecycle;
pub mod policy;
pub mod recovery;
pub mod summary;

#[cfg(test)]
mod budget_tests;
#[cfg(test)]
mod journal_tests;
#[cfg(test)]
mod page_images_tests;
#[cfg(test)]
mod plugin_tools_tests;

fn is_zero_u32(value: &u32) -> bool {
	*value == 0
}

fn is_zero_u64(value: &u64) -> bool {
	*value == 0
}

#[cfg(test)]
mod tests {
	use rstest::rstest;
	use serde_json::json;

	#[rstest]
	fn authorization_rewrite_fields_default_omitted_and_roundtrip() {
		use super::Context;
		let default = Context::default();
		let encoded = serde_json::to_value(&default).unwrap();
		assert!(encoded.get("authorization_rewrites").is_none());
		let decoded: Context = serde_json::from_value(encoded).unwrap();
		assert_eq!(decoded.authorization_rewrites, 0);

		let mut changed = default;
		changed.record_authorization_rewrite();
		let stored = serde_json::to_value(&changed).unwrap();
		assert_eq!(stored["authorization_rewrites"], json!(1));
		let roundtripped: Context = serde_json::from_value(stored).unwrap();
		assert_eq!(roundtripped.authorization_rewrites, 1);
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
			name: "message_read".into(),
			arguments: json!({"message_id": id}),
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
