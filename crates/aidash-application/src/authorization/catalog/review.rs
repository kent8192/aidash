//! One Approval Review: the transitive closure of a root on one Node, the
//! readiness of every exact version and the one submission that decides what
//! the caller reviewed.
use super::approvals::{self, Approval};
use crate::{
	Error, Result,
	marketplace::operations::{
		approval_set::{ApprovalSelection, PendingSelection},
		restriction::{RestrictionSelection, RestrictionSet},
	},
	ports::catalog_review::ApprovalReviewScope,
	registry::system,
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	apps::{AppAgent, ChosenAgents, choose_agents},
	identity::catalog::{ApprovalScope, CatalogRestriction, validate_revision},
	nodes::NodeName,
	registry::{EntityRef, Entry, Localized, rules::digest},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_CLOSURE: usize = 512;

/// Whether one exact version can be used now, and if not, what stands in the
/// way. `Approved` means the Node's approval is enabled; a separate `widen`
/// reports an approved restriction that no longer admits every consumer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReviewStatus {
	Approved,
	/// This principal holds `catalog.approve` and can decide it.
	Approvable,
	/// Another subject holds `catalog.approve`.
	NeedsOtherApprover,
	/// An installed copy whose installation must be activated on this Node.
	NeedsMarketplaceActivation,
	/// The dependency is not registered in the Tenant.
	Missing,
	/// The Deployment does not offer the provider the definition needs.
	ProviderUnavailable,
	/// A Tenant Secret or connection the definition names is absent.
	SecretOrConnectionMissing,
}

/// The installed copy a review item can activate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReviewInstallation {
	pub installation: String,
	pub revision: i64,
	/// The immutable revision digest the activation fences on.
	pub digest: String,
	pub expected_activation_revision: i64,
	pub active_revision: Option<i64>,
}

/// An Agent an app version asks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AppReviewAgent {
	/// Names the place that asks it.
	pub id: String,
	pub purpose: String,
	/// The Agent the app names. Absent, the approver chooses.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub agent: Option<String>,
	/// The choice made for this or an earlier version. It stays.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub kept: Option<String>,
}

/// What one Script tool an app brings may do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AppReviewTool {
	pub name: String,
	pub description: String,
	pub effects: Vec<String>,
}

/// Everything an app version may do once approved (#1658 d43). It names no
/// source code, difference or test result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AppReview {
	/// What the app's own server and page may do.
	pub effects: Vec<String>,
	/// The Nodes it may reach. Absent, every Node its Placement and viewer allow.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub nodes: Option<Vec<String>>,
	pub agents: Vec<AppReviewAgent>,
	/// The built-in Agents a place may be given without an approval, when the
	/// approver has a place to fill.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub builtin_agents: Vec<String>,
	pub tools: Vec<AppReviewTool>,
}

impl AppReview {
	/// The Agents of the version once the approver chose `given`.
	fn settle(&self, given: &ChosenAgents) -> Result<ChosenAgents> {
		let places: Vec<AppAgent> = self
			.agents
			.iter()
			.map(|place| AppAgent {
				id: place.id.clone(),
				purpose: place.purpose.clone(),
				agent: place.agent.clone(),
			})
			.collect();
		let kept = self
			.agents
			.iter()
			.filter_map(|place| Some((place.id.clone(), place.kept.clone()?)))
			.collect();
		Ok(choose_agents(&places, &kept, given)?)
	}
}

/// One exact definition in the reviewed closure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReviewItem {
	/// Readable agent subjects that directly use this item.
	pub consumers: Vec<String>,
	pub reference: EntityRef,
	pub kind: String,
	pub name: Localized,
	pub description: Localized,
	/// The earlier approved version used for the consent comparison, if visible.
	pub previous_version: Option<String>,
	/// Consent-relevant changes since the earlier approved version.
	pub consent_changes: Vec<String>,
	/// Disclosure required before approving this exact Provider tool.
	pub provider_warning: Option<String>,
	/// `digest(entry)`; absent only when the dependency is missing.
	pub digest: Option<String>,
	/// Full config of this exact readable Playbook, covered by the entry digest.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub playbook: Option<serde_json::Value>,
	pub status: ReviewStatus,
	pub approved: bool,
	/// Whether this principal can decide it with the visible review information.
	pub can_approve: bool,
	/// Widest scope the caller can make usable, including this item's dependencies.
	/// Absent when a prerequisite or this version cannot be made ready.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub available_scope: Option<ApprovalScope>,
	/// The current Catalog Approval revision, `0` when none exists.
	pub expected_revision: i64,
	pub expected_node_revisions: BTreeMap<String, i64>,
	/// For an item approved on this Node, the other current Nodes where it is
	/// not. A Deployment-wide submission may select it again to approve it
	/// there, so the items that depend on it can be approved on every Node.
	pub unapproved_nodes: Vec<String>,
	/// Existing carry preferences, or absent for a new approval.
	pub carry_over: Option<bool>,
	pub scope: Option<aidash_domain::identity::catalog::ApprovalScope>,
	/// The restriction already stored on this Node.
	pub restriction: Option<CatalogRestriction>,
	/// The restriction this Review proposes for the direct consumers.
	pub proposed_restriction: Option<CatalogRestriction>,
	/// An existing restriction would gain consumers.
	pub widen: bool,
	pub installation: Option<ReviewInstallation>,
	/// Everything an app version may do, for an item that is one.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub app: Option<AppReview>,
}

impl ReviewItem {
	/// This principal can still move the item forward: decide or activate it,
	/// or widen an approved restriction that no longer admits every consumer.
	pub fn awaits_approver(&self) -> bool {
		self.can_approve && (self.status != ReviewStatus::Approved || self.widen)
	}
}

/// The whole review of one root on one Node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ApprovalReview {
	pub node: NodeName,
	pub root: EntityRef,
	pub items: Vec<ReviewItem>,
	/// Closure definitions this principal may not read, counted but never named.
	pub hidden: usize,
	/// Stable hash over every reviewed exact version and its digest.
	pub closure_digest: String,
	/// Every named item is approved, admits its consumers and needs no widening.
	pub ready: bool,
}

/// One local approval the caller reviewed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReviewApproval {
	#[serde(default)]
	pub expected_node_revisions: BTreeMap<String, i64>,
	#[serde(default)]
	pub carry_over: Option<bool>,
	#[serde(default)]
	pub scope: Option<aidash_domain::identity::catalog::ApprovalScope>,
	pub reference: EntityRef,
	#[serde(default)]
	pub provider_warning_acknowledged: bool,
	pub digest: String,
	pub expected_revision: i64,
	/// The Agents for the places an app leaves open, by place.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub agents: ChosenAgents,
	/// An omitted restriction keeps the stored one; empty clears it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub restriction: Option<CatalogRestriction>,
}

/// One Marketplace activation the caller reviewed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReviewActivation {
	#[serde(default)]
	pub expected_node_revisions: BTreeMap<String, i64>,
	#[serde(default)]
	pub carry_over: Option<bool>,
	#[serde(default)]
	pub scope: Option<aidash_domain::identity::catalog::ApprovalScope>,
	#[serde(default)]
	pub provider_warning_acknowledged: bool,
	pub installation: String,
	pub revision: i64,
	/// The immutable revision digest (`Revision.digest`, no `sha256:` prefix).
	pub digest: String,
	pub expected_activation_revision: i64,
	/// An omitted restriction keeps the stored one; empty clears it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub restriction: Option<CatalogRestriction>,
}

/// The one submission that decides a reviewed subset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApprovalReviewSubmission {
	pub node: NodeName,
	pub root: EntityRef,
	pub closure_digest: String,
	/// Groups for a newly approved root agent subject.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub root_groups: Option<BTreeSet<String>>,
	/// An open Catalog Approval Request this submission answers.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub request: Option<uuid::Uuid>,
	#[serde(default)]
	pub items: Vec<ReviewApproval>,
	#[serde(default)]
	pub installations: Vec<ReviewActivation>,
}

/// The validated write plan. The server applies it in one transaction.
pub struct ReviewPlan {
	pub approvals: Vec<Approval>,
	pub installations: Vec<ReviewActivation>,
	/// Restriction-only edits of active installed revisions. They never
	/// activate, so a newer staged revision does not block them.
	pub restrictions: Vec<ReviewActivation>,
	/// Definitions the same submission approves by activation.
	pub satisfied_by_activation: BTreeSet<(String, String)>,
	pub activated: BTreeSet<(String, String)>,
}

/// The digest of what an approver decides on. An app's stored definition also
/// records its own approval, which must not make the review it answers stale.
fn reviewed_digest(entry: &Entry) -> Result<String> {
	let mut definition = serde_json::to_value(entry)?;
	if entry.kind == aidash_domain::apps::REGISTRY_KIND
		&& let Some(config) = definition["config"].as_object_mut()
	{
		config.retain(|key, _| !aidash_domain::apps::LIFECYCLE_FIELDS.contains(&key.as_str()));
	}
	Ok(digest(&definition))
}

/// Compute the reviewed closure under the caller's authority.
pub async fn review(
	scope: &mut dyn ApprovalReviewScope,
	root: &EntityRef,
) -> Result<ApprovalReview> {
	let root_entry = scope
		.definition(root)
		.await?
		.ok_or_else(|| Error::NotFound("registry entry".into()))?;
	scope.require_read(&root_entry).await?;
	let node_address = scope.node().clone();
	let node = node_address.node.clone();

	let mut queue = vec![root_entry.clone()];
	let mut seen = BTreeSet::new();
	let mut entries: BTreeMap<(String, String), Entry> = BTreeMap::new();
	let mut missing: BTreeMap<(String, String), bool> = BTreeMap::new();
	let mut readability: BTreeMap<(String, String), bool> = BTreeMap::new();
	let mut edges = BTreeMap::new();
	let mut hidden = 0usize;
	while let Some(entry) = queue.pop() {
		let key = (entry.id.clone(), entry.version.clone());
		if !seen.insert(key.clone()) {
			continue;
		}
		if seen.len() > MAX_CLOSURE {
			return Err(Error::Invalid(
				"approval review closure exceeds 512 definitions".into(),
			));
		}
		let dependencies = approvals::dependencies(&entry, node_address.deployment.as_str())?;
		edges.insert(
			key.clone(),
			dependencies
				.iter()
				.map(|d| (d.id.clone(), d.version.clone()))
				.collect::<Vec<_>>(),
		);
		let needs_approval = !system::approval_exempt(&entry);
		let readable = scope.can_read(&entry).await?;
		if !readable && needs_approval && key != (root.id.clone(), root.version.clone()) {
			hidden += 1;
		}
		readability.insert(key.clone(), readable);
		entries.insert(key.clone(), entry.clone());
		for dependency in dependencies {
			let key = (dependency.id.clone(), dependency.version.clone());
			if seen.contains(&key) {
				continue;
			}
			if let Some(visible) = missing.get_mut(&key) {
				*visible |= readable;
				continue;
			}
			match scope.definition(&dependency).await? {
				Some(entry) => queue.push(entry),
				None => {
					missing.insert(key, readable);
				}
			}
		}
	}

	// The digest covers every closure definition that needs approval, including
	// hidden ones, so a client cannot hide a change behind a shorter set.
	let mut digest_parts = vec![];
	for (key, entry) in &entries {
		if !system::approval_exempt(entry) {
			digest_parts.push(format!("{}@{}:{}", key.0, key.1, reviewed_digest(entry)?));
		}
	}
	for key in missing.keys() {
		digest_parts.push(format!("{}@{}:missing", key.0, key.1));
	}
	digest_parts.sort();
	let closure_digest = digest(&serde_json::json!(digest_parts));

	// Propagate nearest agents along every path, including paths discovered after
	// a definition was expanded and cycles back to the root.
	let mut consumers: BTreeMap<(String, String), BTreeSet<(String, String)>> = BTreeMap::new();
	loop {
		let mut changed = false;
		for (key, targets) in &edges {
			let incoming = if entries[key].kind == "agent" {
				BTreeSet::from([key.clone()])
			} else {
				consumers.get(key).cloned().unwrap_or_default()
			};
			for target in targets {
				let set = consumers.entry(target.clone()).or_default();
				let before = set.len();
				set.extend(incoming.iter().cloned());
				changed |= set.len() != before;
			}
		}
		if !changed {
			break;
		}
	}
	let mut groups = BTreeMap::new();
	for (key, entry) in &entries {
		if entry.kind == "agent" {
			let subject = aidash_domain::qualified_agent(&node_address, &key.0, &key.1);
			groups.insert(
				key.clone(),
				(subject.clone(), scope.subject_groups(&subject).await?),
			);
		}
	}
	let hidden_subjects: BTreeSet<_> = groups
		.iter()
		.filter(|(key, _)| !readability.get(*key).copied().unwrap_or(false))
		.map(|(_, (subject, _))| subject.clone())
		.collect();
	let mut items = vec![];
	for (key, entry) in &entries {
		if system::approval_exempt(entry) {
			continue;
		}
		if !readability.get(key).copied().unwrap_or(false)
			&& *key != (root.id.clone(), root.version.clone())
		{
			continue;
		}
		let agents = consumers.get(key).cloned().unwrap_or_default();
		let hidden_consumer = agents
			.iter()
			.any(|agent| !readability.get(agent).copied().unwrap_or(false));
		let visible = agents
			.iter()
			.filter(|agent| readability.get(*agent).copied().unwrap_or(false))
			.filter_map(|agent| groups.get(agent).cloned())
			.collect::<Vec<_>>();
		items.push(
			review_item(
				scope,
				entry,
				&visible,
				&hidden_subjects,
				hidden_consumer,
				*key == (root.id.clone(), root.version.clone()),
			)
			.await?,
		);
	}
	for (key, visible) in &missing {
		if !visible {
			hidden += 1;
			continue;
		}
		let hidden_consumer = consumers
			.get(key)
			.into_iter()
			.flatten()
			.any(|agent| !readability.get(agent).copied().unwrap_or(false));
		items.push(ReviewItem {
			consumers: consumers
				.get(key)
				.into_iter()
				.flatten()
				.filter(|agent| readability.get(*agent).copied().unwrap_or(false))
				.filter_map(|agent| groups.get(agent).map(|(subject, _)| subject.clone()))
				.collect(),
			reference: EntityRef {
				id: key.0.clone(),
				version: key.1.clone(),
			},
			kind: String::new(),
			name: Localized::new(),
			description: Localized::new(),
			previous_version: None,
			consent_changes: Vec::new(),
			provider_warning: None,
			digest: None,
			playbook: None,
			status: if hidden_consumer {
				ReviewStatus::NeedsOtherApprover
			} else {
				ReviewStatus::Missing
			},
			approved: false,
			can_approve: false,
			available_scope: None,
			expected_revision: 0,
			expected_node_revisions: BTreeMap::new(),
			unapproved_nodes: Vec::new(),
			carry_over: None,
			scope: None,
			restriction: None,
			proposed_restriction: None,
			widen: false,
			installation: None,
			app: None,
		});
	}
	// A partial submission can approve independent branches. A dependent may
	// only be approved where all of its prerequisites are (or can become) ready.
	let mut limits: BTreeMap<_, _> = entries
		.iter()
		.filter(|(_, e)| system::approval_exempt(e))
		.map(|(key, _)| (key.clone(), Some(ApprovalScope::Deployment)))
		.collect();
	for item in &items {
		limits.insert(
			(item.reference.id.clone(), item.reference.version.clone()),
			item.available_scope,
		);
	}
	loop {
		let mut changed = false;
		for (key, dependencies) in &edges {
			let Some(Some(scope)) = limits.get(key).copied() else {
				continue;
			};
			let limit = dependencies
				.iter()
				.try_fold(scope, |limit, dep| {
					Some(limit.min(limits.get(dep).copied().flatten()?))
				})
				.filter(|limit| {
					*limit == ApprovalScope::Deployment || entries[key].kind != "model"
				});
			if limit != Some(scope) {
				limits.insert(key.clone(), limit);
				changed = true;
			}
		}
		if !changed {
			break;
		}
	}
	for item in &mut items {
		item.available_scope = limits[&(item.reference.id.clone(), item.reference.version.clone())];
	}

	items.sort_by(|left, right| {
		let left_root = left.reference == *root;
		let right_root = right.reference == *root;
		right_root
			.cmp(&left_root)
			.then_with(|| left.reference.id.cmp(&right.reference.id))
			.then_with(|| left.reference.version.cmp(&right.reference.version))
	});
	for item in &mut items {
		item.consumers.sort();
	}
	let ready = hidden == 0
		&& items
			.iter()
			.all(|item| item.status == ReviewStatus::Approved && !item.widen);
	Ok(ApprovalReview {
		node,
		root: root.clone(),
		items,
		hidden,
		closure_digest,
		ready,
	})
}

async fn review_item(
	scope: &mut dyn ApprovalReviewScope,
	entry: &Entry,
	consumers: &[(String, BTreeSet<String>)],
	hidden_subjects: &BTreeSet<String>,
	hidden_consumer: bool,
	is_root: bool,
) -> Result<ReviewItem> {
	let approval = scope
		.approval(&EntityRef {
			id: entry.id.clone(),
			version: entry.version.clone(),
		})
		.await?;
	let installed = match &entry.installation {
		Some(projection) => scope.installed(projection).await?,
		None => None,
	};
	let installed_missing = entry.installation.is_some() && installed.is_none();
	let approved = approval.as_ref().is_some_and(|approval| approval.enabled);
	let current = approval
		.as_ref()
		.and_then(|approval| approval.restriction.clone());
	let hidden_consumer = hidden_consumer
		|| current
			.as_ref()
			.is_some_and(|restriction| !restriction.subjects.is_disjoint(hidden_subjects));
	let expected_revision = approval.as_ref().map_or(0, |approval| approval.revision);
	let expected_node_revisions = scope
		.node_revisions(&EntityRef {
			id: entry.id.clone(),
			version: entry.version.clone(),
		})
		.await?;
	let unapproved_nodes = if approved && installed.is_none() {
		scope
			.unapproved_nodes(&EntityRef {
				id: entry.id.clone(),
				version: entry.version.clone(),
			})
			.await?
	} else {
		Vec::new()
	};
	let provider_available = scope.provider_available(entry).await?;
	let source_available = scope.source_slot_available(entry).await?;
	let can_approve = scope.can_approve(entry).await? && !hidden_consumer;
	let status = if hidden_consumer {
		ReviewStatus::NeedsOtherApprover
	} else if installed_missing {
		ReviewStatus::Missing
	} else if provider_available {
		if source_available {
			match (&installed, approved) {
				(Some(installed), _) if !approved || !installed.active => {
					ReviewStatus::NeedsMarketplaceActivation
				}
				(_, true) => ReviewStatus::Approved,
				(_, false) if can_approve => ReviewStatus::Approvable,
				(_, false) => ReviewStatus::NeedsOtherApprover,
			}
		} else {
			ReviewStatus::SecretOrConnectionMissing
		}
	} else {
		ReviewStatus::ProviderUnavailable
	};
	let missing: BTreeSet<String> = consumers
		.iter()
		.filter(|(subject, groups)| {
			current
				.as_ref()
				.is_none_or(|restriction| !restriction.allows(subject, groups))
		})
		.map(|(subject, _)| subject.clone())
		.collect();
	let (proposed_restriction, widen) = if hidden_consumer {
		(None, false)
	} else if consumers.is_empty() || (is_root && current.is_none()) {
		(current.clone(), false)
	} else if let Some(current) = &current {
		if missing.is_empty() {
			(Some(current.clone()), false)
		} else {
			(
				Some(current.union(&CatalogRestriction {
					subjects: missing,
					groups: BTreeSet::new(),
				})),
				true,
			)
		}
	} else {
		(
			Some(CatalogRestriction {
				subjects: missing,
				groups: BTreeSet::new(),
			}),
			false,
		)
	};
	let available_scope = match status {
		ReviewStatus::Approved if installed.is_some() => {
			if widen && !can_approve {
				None
			} else {
				approval.as_ref().map(|a| a.scope)
			}
		}
		ReviewStatus::Approved
			if !widen
				&& unapproved_nodes.is_empty()
				&& approval
					.as_ref()
					.is_some_and(|a| a.scope == ApprovalScope::Deployment) =>
		{
			Some(ApprovalScope::Deployment)
		}
		ReviewStatus::Approved
		| ReviewStatus::Approvable
		| ReviewStatus::NeedsMarketplaceActivation
			if can_approve =>
		{
			if scope.can_approve_everywhere(entry).await? {
				Some(ApprovalScope::Deployment)
			} else if entry.kind == "model" {
				None
			} else {
				Some(ApprovalScope::Node)
			}
		}
		ReviewStatus::Approved if !widen => Some(ApprovalScope::Node),
		_ => None,
	};
	// An app's review lists what it may do, not what changed (#1658 d43).
	let previous = if approved || entry.kind == aidash_domain::apps::REGISTRY_KIND {
		None
	} else {
		scope.previous_approved(entry).await?
	};
	let consent_changes = previous
		.as_ref()
		.map(|old| {
			aidash_domain::catalog::carry_over::compare(old, entry)
				.unwrap_or_else(|error| vec![format!("comparison unavailable: {error}")])
		})
		.unwrap_or_default();
	Ok(ReviewItem {
		app: scope.app(entry).await?,
		previous_version: previous.map(|old| old.version),
		consent_changes,
		consumers: consumers
			.iter()
			.map(|(subject, _)| subject.clone())
			.collect(),
		reference: EntityRef {
			id: entry.id.clone(),
			version: entry.version.clone(),
		},
		kind: entry.kind.clone(),
		name: entry.name.clone(),
		description: entry.description.clone(),
		provider_warning: aidash_domain::tool::provider_tools::warning_acknowledgment(
			&entry.id,
			&entry.version,
		),
		digest: Some(reviewed_digest(entry)?),
		playbook: (can_approve && entry.kind == aidash_domain::playbook::KIND)
			.then(|| entry.config.clone()),
		status,
		available_scope,
		approved,
		can_approve,
		expected_revision,
		expected_node_revisions,
		unapproved_nodes,
		carry_over: approval.as_ref().map(|approval| approval.carry_over),
		scope: approval.as_ref().map(|approval| approval.scope),
		restriction: if hidden_consumer { None } else { current },
		proposed_restriction,
		widen,
		installation: installed.map(|installed| ReviewInstallation {
			installation: installed.installation.id,
			revision: installed.revision,
			digest: installed.digest,
			expected_activation_revision: installed.activation_revision,
			active_revision: installed.installation.active_revision,
		}),
	})
}

/// Validate a submission against the freshly recomputed review and return the
/// exact write plan. Any stale fence or unapproved authority rejects the whole
/// submission before a write.
pub fn plan(review: &ApprovalReview, submission: &ApprovalReviewSubmission) -> Result<ReviewPlan> {
	if submission.root != review.root || submission.node != review.node {
		return Err(Error::Conflict(
			"APPROVAL_REVIEW_STALE: root or node changed".into(),
		));
	}
	if submission.closure_digest != review.closure_digest {
		return Err(Error::Conflict(
			"APPROVAL_REVIEW_STALE: closure changed".into(),
		));
	}
	if submission.items.is_empty() && submission.installations.is_empty() {
		return Err(Error::Invalid("APPROVAL_REVIEW_EMPTY".into()));
	}
	let by_reference: BTreeMap<(&str, &str), &ReviewItem> = review
		.items
		.iter()
		.map(|item| {
			(
				(item.reference.id.as_str(), item.reference.version.as_str()),
				item,
			)
		})
		.collect();
	let mut approvals = vec![];
	let mut installations = vec![];
	let mut restrictions = vec![];
	let mut satisfied = BTreeSet::new();
	let mut activated = BTreeSet::new();
	for item in &submission.items {
		let key = (item.reference.id.as_str(), item.reference.version.as_str());
		let reviewed = by_reference.get(&key).ok_or_else(|| {
			Error::Conflict("APPROVAL_REVIEW_STALE: item left the closure".into())
		})?;
		if reviewed.installation.is_some() {
			return Err(Error::Conflict(
				"APPROVAL_REVIEW_STALE: an installed copy is submitted as activation".into(),
			));
		}
		if !reviewed.can_approve {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		if reviewed.digest.as_deref() != Some(item.digest.as_str())
			|| reviewed.expected_revision != item.expected_revision
		{
			return Err(Error::Conflict(
				"APPROVAL_REVIEW_STALE: item revision or digest changed".into(),
			));
		}
		let scope = if reviewed.kind == "model" {
			aidash_domain::identity::catalog::ApprovalScope::Deployment
		} else {
			item.scope
				.or(reviewed.scope)
				.unwrap_or_else(approvals::default_scope)
		};
		match reviewed.status {
			ReviewStatus::Approvable => {}
			ReviewStatus::Approved => {
				// Approving it again Deployment-wide approves it on the Nodes
				// that lack it, which the items using it may need there.
				let spreads = scope == aidash_domain::identity::catalog::ApprovalScope::Deployment
					&& (reviewed.scope == Some(ApprovalScope::Node)
						|| !reviewed.unapproved_nodes.is_empty());
				if !spreads
					&& (item.restriction.is_none() || item.restriction == reviewed.restriction)
				{
					return Err(Error::Invalid("APPROVAL_REVIEW_NO_CHANGE".into()));
				}
			}
			ReviewStatus::NeedsOtherApprover => {
				return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
			}
			_ => {
				return Err(Error::Conflict(
					"APPROVAL_REVIEW_STALE: item is not approvable".into(),
				));
			}
		}
		let agents = match &reviewed.app {
			Some(app) => app.settle(&item.agents)?,
			None if item.agents.is_empty() => ChosenAgents::new(),
			None => {
				return Err(Error::Invalid(
					"only an app leaves Agents to its approver".into(),
				));
			}
		};
		validate_revision(item.expected_revision)?;
		if let Some(restriction) = &item.restriction {
			restriction.validate()?;
		}
		if !satisfied.insert((item.reference.id.clone(), item.reference.version.clone())) {
			return Err(Error::Invalid("APPROVAL_REVIEW_DUPLICATE".into()));
		}
		approvals.push(Approval {
			expected_node_revisions: item.expected_node_revisions.clone(),
			carry_over: item.carry_over.or(reviewed.carry_over).unwrap_or(true),
			scope,
			entry: item.reference.clone(),
			provider_warning_acknowledged: item.provider_warning_acknowledged,
			enabled: true,
			expected_revision: item.expected_revision,
			groups: if item.reference == review.root && reviewed.kind == "agent" {
				submission.root_groups.clone()
			} else {
				None
			},
			restriction: item.restriction.clone(),
			agents,
		});
	}
	for activation in &submission.installations {
		let reviewed = review
			.items
			.iter()
			.find(|item| {
				item.installation.as_ref().is_some_and(|installed| {
					installed.installation == activation.installation
						&& installed.revision == activation.revision
				})
			})
			.ok_or_else(|| {
				Error::Conflict("APPROVAL_REVIEW_STALE: installation left the closure".into())
			})?;
		if !reviewed.can_approve {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		let installed = reviewed
			.installation
			.as_ref()
			.ok_or_else(|| Error::Conflict("APPROVAL_REVIEW_STALE: not an installation".into()))?;
		if installed.digest != activation.digest
			|| installed.expected_activation_revision != activation.expected_activation_revision
		{
			return Err(Error::Conflict(
				"APPROVAL_REVIEW_STALE: installation revision or digest changed".into(),
			));
		}
		// An approved installed item is active, so the only change left is its
		// restriction.
		let restriction_only = match reviewed.status {
			ReviewStatus::NeedsMarketplaceActivation => false,
			ReviewStatus::Approved => {
				if activation.restriction.is_none()
					|| activation.restriction == reviewed.restriction
				{
					return Err(Error::Invalid("APPROVAL_REVIEW_NO_CHANGE".into()));
				}
				true
			}
			ReviewStatus::NeedsOtherApprover => {
				return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
			}
			_ => {
				return Err(Error::Conflict(
					"APPROVAL_REVIEW_STALE: installation is not activatable".into(),
				));
			}
		};
		if let Some(restriction) = &activation.restriction {
			restriction.validate()?;
		}
		if !satisfied.insert((
			reviewed.reference.id.clone(),
			reviewed.reference.version.clone(),
		)) {
			return Err(Error::Invalid("APPROVAL_REVIEW_DUPLICATE".into()));
		}
		if restriction_only {
			restrictions.push(activation.clone());
			continue;
		}
		activated.insert((
			reviewed.reference.id.clone(),
			reviewed.reference.version.clone(),
		));
		installations.push(activation.clone());
	}
	Ok(ReviewPlan {
		approvals,
		installations,
		restrictions,
		satisfied_by_activation: activated.clone(),
		activated,
	})
}

/// Turn a validated activation plan into the existing Marketplace approval-set
/// input, with the review Node and each installation's restriction.
pub fn approval_set(
	tenant: &str,
	node: &NodeName,
	review: &ApprovalReview,
	plan: &ReviewPlan,
) -> Result<crate::marketplace::operations::approval_set::ApprovalSet> {
	let mut selections = vec![];
	let mut approvals = vec![];
	for activation in &plan.installations {
		let reviewed = review
			.items
			.iter()
			.find(|item| {
				item.installation.as_ref().is_some_and(|installed| {
					installed.installation == activation.installation
						&& installed.revision == activation.revision
				})
			})
			.ok_or_else(|| Error::Conflict("APPROVAL_REVIEW_STALE: installation changed".into()))?;
		selections.push(PendingSelection {
			installation: activation.installation.clone(),
			revision: activation.revision,
			digest: activation.digest.clone(),
			expected_activation_revision: activation.expected_activation_revision,
			restriction: activation.restriction.clone(),
		});
		approvals.push(ApprovalSelection {
			reference: reviewed.reference.clone(),
			expected_catalog_revision: reviewed.expected_revision,
			restriction: activation.restriction.clone(),
		});
	}
	Ok(crate::marketplace::operations::approval_set::ApprovalSet {
		tenant: tenant.into(),
		node: Some(node.clone()),
		installations: selections,
		approvals,
	})
}

/// Turn the plan's restriction-only edits into the Marketplace restriction
/// input, fenced on the reviewed Catalog Approval revisions.
pub fn restriction_set(
	tenant: &str,
	node: &NodeName,
	review: &ApprovalReview,
	plan: &ReviewPlan,
) -> Result<RestrictionSet> {
	let mut installations = vec![];
	for edit in &plan.restrictions {
		let reviewed = review
			.items
			.iter()
			.find(|item| {
				item.installation.as_ref().is_some_and(|installed| {
					installed.installation == edit.installation
						&& installed.revision == edit.revision
				})
			})
			.ok_or_else(|| Error::Conflict("APPROVAL_REVIEW_STALE: installation changed".into()))?;
		installations.push(RestrictionSelection {
			installation: edit.installation.clone(),
			revision: edit.revision,
			digest: edit.digest.clone(),
			expected_activation_revision: edit.expected_activation_revision,
			expected_catalog_revision: reviewed.expected_revision,
			restriction: edit
				.restriction
				.clone()
				.ok_or_else(|| Error::Invalid("APPROVAL_REVIEW_NO_CHANGE".into()))?,
		});
	}
	Ok(RestrictionSet {
		tenant: tenant.into(),
		node: Some(node.clone()),
		installations,
	})
}

#[cfg(test)]
mod tests;
