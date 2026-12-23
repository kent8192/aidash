//! Host-owned opt-in Episode Promotion and non-escalation rules (ADR 0242).
use super::documents::{MemoryScope, PersonalOwner};
use crate::{Error, Result, nodes::NodeName};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fmt};
use uuid::Uuid;

/// Hard ceiling for reviewed/edited promoted Episode Markdown (UTF-8 bytes).
pub const MAX_EPISODE_BYTES: usize = 16 * 1024;
/// Hard ceiling for promoted Episode title (UTF-8 bytes).
pub const MAX_EPISODE_TITLE_BYTES: usize = 256;
/// Error code prefix surfaced as HTTP 403 with structured `blocked_reasons`.
pub const EPISODE_PROMOTION_BLOCKED_PREFIX: &str = "episode_promotion_blocked:";

/// Destination scope for an opt-in Episode Promotion.
/// Defaults to the source Run/Thread's Node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PromotionTarget {
	Node {
		#[serde(default)]
		node: Option<NodeName>,
	},
	Tenant,
}

impl Default for PromotionTarget {
	fn default() -> Self {
		Self::Node { node: None }
	}
}

impl PromotionTarget {
	pub fn resolve_scope(&self, default_node: &NodeName) -> MemoryScope {
		match self {
			Self::Node { node } => {
				MemoryScope::Node(node.clone().unwrap_or_else(|| default_node.clone()))
			}
			Self::Tenant => MemoryScope::Tenant,
		}
	}

	pub fn scope_kind(&self) -> &'static str {
		match self {
			Self::Node { .. } => "node",
			Self::Tenant => "tenant",
		}
	}
}

/// Completed personal Run or Deliverable eligible for opt-in Episode Promotion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PromotionSource {
	Run { run_id: Uuid },
	Deliverable { message_id: Uuid },
}

impl PromotionSource {
	pub fn kind(&self) -> &'static str {
		match self {
			Self::Run { .. } => "run",
			Self::Deliverable { .. } => "deliverable",
		}
	}

	pub fn entity_id(&self) -> Uuid {
		match self {
			Self::Run { run_id } => *run_id,
			Self::Deliverable { message_id } => *message_id,
		}
	}
}

/// Content-free refusal reasons returned when direct Episode Promotion is blocked.
/// Never leaks restricted source titles, paths, or bodies.
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PromotionBlockReason {
	NotCompleted,
	NotPersonalOwner,
	RemoteGrantRun,
	DutyThread,
	SharedOrMultiPartyThread,
	DerivedCardThread,
	CrossThreadRead,
	DriveReadDependency,
	MemoryDocumentRestricted,
	MemoryDocumentScopeExceedsTarget,
	MemoryDocumentSourceUnavailable,
	LegacyMemoryRead,
	SemanticRead,
	RemoteReadDependency,
	ExternalCallDependency,
	AppDataRead,
	SourceRevokedOrRestricted,
	TransitiveRunDependency,
}

impl PromotionBlockReason {
	pub fn code(self) -> &'static str {
		match self {
			Self::NotCompleted => "not_completed",
			Self::NotPersonalOwner => "not_personal_owner",
			Self::RemoteGrantRun => "remote_grant_run",
			Self::DutyThread => "duty_thread",
			Self::SharedOrMultiPartyThread => "shared_or_multi_party_thread",
			Self::DerivedCardThread => "derived_card_thread",
			Self::CrossThreadRead => "cross_thread_read",
			Self::DriveReadDependency => "drive_read_dependency",
			Self::MemoryDocumentRestricted => "memory_document_restricted",
			Self::MemoryDocumentScopeExceedsTarget => "memory_document_scope_exceeds_target",
			Self::MemoryDocumentSourceUnavailable => "memory_document_source_unavailable",
			Self::LegacyMemoryRead => "legacy_memory_read",
			Self::SemanticRead => "semantic_read",
			Self::RemoteReadDependency => "remote_read_dependency",
			Self::ExternalCallDependency => "external_call_dependency",
			Self::AppDataRead => "app_data_read",
			Self::SourceRevokedOrRestricted => "source_revoked_or_restricted",
			Self::TransitiveRunDependency => "transitive_run_dependency",
		}
	}

	pub fn message(self) -> &'static str {
		match self {
			Self::NotCompleted => "Only completed personal Runs or Deliverables can be promoted.",
			Self::NotPersonalOwner => "Only your own personal Run or Deliverable can be promoted.",
			Self::RemoteGrantRun => "Runs started by a Remote Grant cannot be promoted directly.",
			Self::DutyThread => "Duty Runs cannot be promoted directly.",
			Self::SharedOrMultiPartyThread => {
				"Runs in shared or multi-party Threads cannot be promoted directly; publish an independent human-authored note instead."
			}
			Self::DerivedCardThread => "Runs in card-derived Threads cannot be promoted directly.",
			Self::CrossThreadRead => {
				"This Run read data from another Thread and cannot be promoted directly; publish an independent human-authored note instead."
			}
			Self::DriveReadDependency => {
				"This Run read a restricted or unverified Drive dependency and cannot be promoted directly; publish an independent human-authored note instead."
			}
			Self::MemoryDocumentRestricted => {
				"This Run read a third-party restricted memory source and cannot be promoted directly; publish an independent human-authored note instead."
			}
			Self::MemoryDocumentScopeExceedsTarget => {
				"This Run read memory from a scope that cannot be escalated to the selected target scope."
			}
			Self::MemoryDocumentSourceUnavailable => {
				"A memory source read by this Run is unavailable or revoked; direct promotion is blocked."
			}
			Self::LegacyMemoryRead => {
				"This Run read legacy memory units whose scope cannot be verified for promotion."
			}
			Self::SemanticRead => {
				"This Run read semantic index entries whose scope cannot be verified for promotion."
			}
			Self::RemoteReadDependency => {
				"This Run read a cross-Tenant remote dependency and cannot be promoted directly."
			}
			Self::ExternalCallDependency => {
				"This Run read external service/tool output and cannot be promoted directly; publish an independent human-authored note instead."
			}
			Self::AppDataRead => {
				"This Run read Aidash data through the App API and cannot be promoted directly; publish an independent human-authored note instead."
			}
			Self::SourceRevokedOrRestricted => {
				"The underlying memory source is revoked or marked third-party restricted."
			}
			Self::TransitiveRunDependency => {
				"An upstream producer Run read restricted or unverifiable dependencies."
			}
		}
	}
}

impl fmt::Display for PromotionBlockReason {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.code())
	}
}

pub fn format_blocked_error(reasons: &BTreeSet<PromotionBlockReason>) -> String {
	let codes: Vec<&str> = reasons
		.iter()
		.copied()
		.map(PromotionBlockReason::code)
		.collect();
	format!("{EPISODE_PROMOTION_BLOCKED_PREFIX}{}", codes.join(","))
}

/// Evaluate whether a `memory_document_reads` / `memory_remote_document_reads`
/// dependency allows direct opt-in Episode Promotion by `actor_subject` into `target`.
///
/// Distinguishes the user's own publishable `Personal` information (allowed via
/// explicit opt-in) from third-party restricted sources (strictly blocked, with
/// no confirmation bypass) and prevents cross-Node / Node->Tenant escalation.
pub fn evaluate_memory_read(
	actor_subject: &str,
	target: &MemoryScope,
	read_scope: &MemoryScope,
	has_restricted_source: bool,
	has_unavailable_source: bool,
) -> std::result::Result<(), PromotionBlockReason> {
	if matches!(target, MemoryScope::Personal(_)) {
		return Err(PromotionBlockReason::MemoryDocumentScopeExceedsTarget);
	}
	if has_unavailable_source {
		return Err(PromotionBlockReason::MemoryDocumentSourceUnavailable);
	}
	if has_restricted_source {
		return Err(PromotionBlockReason::MemoryDocumentRestricted);
	}
	match (read_scope, target) {
		(MemoryScope::Tenant, _) => Ok(()),
		(MemoryScope::Node(src), MemoryScope::Node(dst)) if src == dst => Ok(()),
		(MemoryScope::Node(_), _) => Err(PromotionBlockReason::MemoryDocumentScopeExceedsTarget),
		(MemoryScope::Personal(PersonalOwner::Subject(owner)), _) if owner == actor_subject => {
			Ok(())
		}
		(MemoryScope::Personal(_), _) => Err(PromotionBlockReason::MemoryDocumentRestricted),
	}
}

/// Validate and normalize user-reviewed/edited Episode title and Markdown body.
pub fn validate_episode_markdown(title: Option<&str>, markdown: &str) -> Result<(String, String)> {
	let normalized_title = title
		.map(str::trim)
		.filter(|s| !s.is_empty())
		.unwrap_or("Promoted episode");
	if normalized_title.len() > MAX_EPISODE_TITLE_BYTES
		|| normalized_title.chars().any(|c| c.is_control())
	{
		return Err(Error::Invalid(
			"promoted episode title must be <= 256 bytes without control characters".into(),
		));
	}
	let body = markdown.trim();
	if body.is_empty() {
		return Err(Error::Invalid(
			"promoted episode markdown cannot be empty".into(),
		));
	}
	if body.len() > MAX_EPISODE_BYTES {
		return Err(Error::Invalid(
			"promoted episode markdown exceeds 16384 byte limit".into(),
		));
	}
	if body.contains('\0') {
		return Err(Error::Invalid(
			"promoted episode markdown cannot contain NUL bytes".into(),
		));
	}
	Ok((normalized_title.to_owned(), body.to_owned()))
}

/// Build an initial Phase 1 Episode Markdown preview from a Run completion or
/// Deliverable summary (never from raw Context Journal tool-call logs).
pub fn render_episode_candidate(
	kind: &str,
	summary: &str,
	drive_paths: &[String],
	outside_refs: &[String],
) -> String {
	let mut out = format!("# Memory Episode\n\nSource: {kind}\n");
	let trimmed = summary.trim();
	if !trimmed.is_empty() {
		out.push('\n');
		out.push_str(trimmed);
		out.push('\n');
	}
	if !drive_paths.is_empty() {
		out.push_str("\n## Drive artifacts\n");
		for path in drive_paths {
			out.push_str(&format!("- {path}\n"));
		}
	}
	if !outside_refs.is_empty() {
		out.push_str("\n## External references\n");
		for item in outside_refs {
			out.push_str(&format!("- {item}\n"));
		}
	}
	if out.len() > MAX_EPISODE_BYTES {
		let cut = out.floor_char_boundary(MAX_EPISODE_BYTES);
		out.truncate(cut);
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn target_defaults_to_runs_node_and_resolves_explicit_targets() {
		let home = NodeName::derived("home");
		let other = NodeName::derived("other");
		assert_eq!(
			PromotionTarget::default().resolve_scope(&home),
			MemoryScope::Node(home.clone())
		);
		assert_eq!(
			PromotionTarget::Node {
				node: Some(other.clone())
			}
			.resolve_scope(&home),
			MemoryScope::Node(other)
		);
		assert_eq!(
			PromotionTarget::Tenant.resolve_scope(&home),
			MemoryScope::Tenant
		);
	}

	#[test]
	fn non_escalation_distinguishes_own_personal_from_third_party_restricted() {
		let node_a = NodeName::derived("node-a");
		let node_b = NodeName::derived("node-b");
		let target_a = MemoryScope::Node(node_a.clone());
		let target_b = MemoryScope::Node(node_b.clone());
		let tenant = MemoryScope::Tenant;
		let alice = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
		let bob = MemoryScope::Personal(PersonalOwner::Subject("bob".into()));
		let duty = MemoryScope::Personal(PersonalOwner::Duty {
			duty_id: Uuid::new_v4(),
			thread_generation: 1,
		});
		let remote = MemoryScope::Personal(PersonalOwner::RemoteParticipant {
			home_node: "home".into(),
			participant: "p".into(),
		});

		// Own publishable Personal memory is promotable via explicit opt-in.
		assert_eq!(
			evaluate_memory_read("alice", &target_a, &alice, false, false),
			Ok(())
		);
		assert_eq!(
			evaluate_memory_read("alice", &tenant, &alice, false, false),
			Ok(())
		);
		// Own Personal memory tainted by a third-party restricted source is strictly blocked.
		assert_eq!(
			evaluate_memory_read("alice", &target_a, &alice, true, false),
			Err(PromotionBlockReason::MemoryDocumentRestricted)
		);
		assert_eq!(
			evaluate_memory_read("alice", &tenant, &alice, true, false),
			Err(PromotionBlockReason::MemoryDocumentRestricted)
		);
		// Unavailable/revoked sources fail closed.
		assert_eq!(
			evaluate_memory_read("alice", &target_a, &alice, false, true),
			Err(PromotionBlockReason::MemoryDocumentSourceUnavailable)
		);
		// Another person's, Duty's, or RemoteParticipant's Personal memory is strictly blocked.
		for restricted in [&bob, &duty, &remote] {
			assert_eq!(
				evaluate_memory_read("alice", &target_a, restricted, false, false),
				Err(PromotionBlockReason::MemoryDocumentRestricted)
			);
		}
		// Same-Node reads are allowed; cross-Node and Node->Tenant escalations are blocked.
		assert_eq!(
			evaluate_memory_read("alice", &target_a, &target_a, false, false),
			Ok(())
		);
		assert_eq!(
			evaluate_memory_read("alice", &target_b, &target_a, false, false),
			Err(PromotionBlockReason::MemoryDocumentScopeExceedsTarget)
		);
		assert_eq!(
			evaluate_memory_read("alice", &tenant, &target_a, false, false),
			Err(PromotionBlockReason::MemoryDocumentScopeExceedsTarget)
		);
		// Tenant non-restricted reads may go to Node or Tenant; restricted Tenant reads block.
		assert_eq!(
			evaluate_memory_read("alice", &target_a, &tenant, false, false),
			Ok(())
		);
		assert_eq!(
			evaluate_memory_read("alice", &tenant, &tenant, false, false),
			Ok(())
		);
		assert_eq!(
			evaluate_memory_read("alice", &tenant, &tenant, true, false),
			Err(PromotionBlockReason::MemoryDocumentRestricted)
		);
		// Cannot target Personal scope.
		assert_eq!(
			evaluate_memory_read("alice", &alice, &tenant, false, false),
			Err(PromotionBlockReason::MemoryDocumentScopeExceedsTarget)
		);
	}

	#[test]
	fn markdown_validation_and_candidate_rendering_are_bounded_and_utf8_safe() {
		assert!(validate_episode_markdown(None, "   ").is_err());
		assert!(validate_episode_markdown(None, "ok\0bad").is_err());
		assert!(validate_episode_markdown(Some("bad\ntitle"), "ok").is_err());
		assert!(validate_episode_markdown(None, &"a".repeat(MAX_EPISODE_BYTES + 1)).is_err());
		assert_eq!(
			validate_episode_markdown(None, "  手順メモ  ").unwrap(),
			("Promoted episode".into(), "手順メモ".into())
		);
		let big = "日本語".repeat(MAX_EPISODE_BYTES);
		let rendered = render_episode_candidate("run", &big, &["docs/spec.md".into()], &[]);
		assert!(rendered.starts_with("# Memory Episode\n"));
		assert!(rendered.len() <= MAX_EPISODE_BYTES);
		assert!(std::str::from_utf8(rendered.as_bytes()).is_ok());
		let formatted = format_blocked_error(&BTreeSet::from([
			PromotionBlockReason::ExternalCallDependency,
			PromotionBlockReason::MemoryDocumentRestricted,
		]));
		assert_eq!(
			formatted,
			"episode_promotion_blocked:memory_document_restricted,external_call_dependency"
		);
	}
}
