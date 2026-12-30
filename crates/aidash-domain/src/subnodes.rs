//! Pure authority and membership rules for Run-scoped Subnodes.
use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::agent_result::{Explain, Explanation, Quote, QuoteAuthor, SameCall};
use crate::registry::EntityRef;
use crate::{agent_code, statement};

/// Tools available independently of the allowance: Subnode coordination and
/// the Agent's own `task_outcome` declaration, which every Run has.
pub const COORDINATION_TOOLS: &[&str] = &[
	"task_create",
	"task_delegate",
	"task_assign",
	"agent_discover",
	"workspace_message",
	"thread_message",
	"subnode_message",
	"subnode_add_member",
	"subnode_remove_member",
	"task_outcome",
];

/// Tools only a conducted participant receives, independently of its
/// Bindings: a request to the Conductor to change the Topology.
pub const CONDUCTED_TOOLS: &[&str] = &["topology_request"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SubnodeId(pub Uuid);

/// Inclusive sequence range in the creating Run's Context Journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalRange {
	pub from_seq: u64,
	pub through_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
	pub agent_id: String,
	pub agent_version: String,
	pub added_by_run_id: Uuid,
	pub added_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
	Active,
	Dissolved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
	Dissolved,
	CreatorCompleted,
	CreatorFailed,
	CreatorCancelled,
	SafetyStop,
	/// The creating Agent version was disabled or its approval withdrawn
	/// (#1012): see [`creator_removed`].
	CreatorAgentRemoved,
}

/// Whether a Subnode's creating Agent version is definitely unusable on the
/// Subnode's Node, so the Subnode is deleted (#1012: "disabling or removing
/// the creating Agent deletes its Subnodes").
///
/// Only a definite signal counts: the version's Catalog Approval on that Node
/// is withdrawn or disabled (`catalog_enabled == Some(false)`), or the Tenant's
/// policy names its Agent subject and disables it (`subject_enabled ==
/// Some(false)`). A generated version's approval that its retirement
/// disabled counts too. An approval or subject missing from storage does not
/// by itself establish that the creating Agent was disabled.
pub fn creator_removed(catalog_enabled: Option<bool>, subject_enabled: Option<bool>) -> bool {
	catalog_enabled == Some(false) || subject_enabled == Some(false)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subnode {
	pub id: SubnodeId,
	pub tenant: String,
	pub node: String,
	pub creator_run_id: Uuid,
	pub creator_task_id: Uuid,
	pub creator_agent: EntityRef,
	pub leader: Option<EntityRef>,
	pub members: Vec<Member>,
	pub allowance: Allowance,
	pub thread_id: Uuid,
	pub title: Option<String>,
	pub state: State,
	pub created_at: DateTime<Utc>,
	pub ended_at: Option<DateTime<Utc>>,
	pub ended_reason: Option<EndReason>,
}

impl Member {
	fn is_agent(&self, agent: &EntityRef) -> bool {
		self.agent_id == agent.id && self.agent_version == agent.version
	}
}

impl Subnode {
	pub fn allows_delegation(&self, target: &EntityRef) -> bool {
		self.state == State::Active && self.members.iter().any(|member| member.is_agent(target))
	}

	/// The exact member `agent` names. An Agent belongs at one version, so a
	/// reference without a version names that member, not the newest version.
	pub fn member_reference(&self, agent: &EntityRef) -> EntityRef {
		self.members
			.iter()
			.find(|member| agent.is_latest() && member.agent_id == agent.id)
			.map_or_else(
				|| agent.clone(),
				|member| EntityRef {
					id: member.agent_id.clone(),
					version: member.agent_version.clone(),
				},
			)
	}

	pub fn check_removal(&self, agent: &EntityRef, has_active_run: bool) -> Result<(), Refusal> {
		if !self.members.iter().any(|member| member.is_agent(agent)) {
			return Err(Refusal::NotMember);
		}
		if self.leader.as_ref() == Some(agent) {
			return Err(Refusal::LeaderRemoval);
		}
		if has_active_run {
			return Err(Refusal::MemberHasWork);
		}
		Ok(())
	}
}

/// Check the intended member set before persistence, including the one-version-per-agent rule.
pub fn check_member_set(leader: &EntityRef, members: &[Member]) -> Result<(), Refusal> {
	let mut ids = BTreeSet::new();
	for member in members {
		if !ids.insert(&member.agent_id) {
			return Err(Refusal::DuplicateMember(member.agent_id.clone()));
		}
	}
	check_leader(leader, members)
}

pub fn check_leader(leader: &EntityRef, members: &[Member]) -> Result<(), Refusal> {
	if members.iter().any(|member| member.is_agent(leader)) {
		Ok(())
	} else {
		Err(Refusal::LeaderNotMember)
	}
}

/// The tools and Tenant Secrets the creator permits members to use.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Allowance {
	pub tools: BTreeSet<String>,
	pub secrets: BTreeSet<String>,
}

/// A correctable refusal, naming the first item outside the permitted set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
	#[error("coordination tool must not appear in the allowance: {0}")]
	CoordinationToolInAllowance(String),
	#[error("tool is outside the creator's authority: {0}")]
	CreatorTool(String),
	#[error("secret is outside the creator's authority: {0}")]
	CreatorSecret(String),
	#[error("member needs a tool outside the allowance: {0}")]
	MemberTool(String),
	#[error("member needs a secret outside the allowance: {0}")]
	MemberSecret(String),
	#[error("agent already belongs to the Subnode: {0}")]
	DuplicateMember(String),
	#[error("leader must be a member")]
	LeaderNotMember,
	#[error("leader cannot be removed")]
	LeaderRemoval,
	#[error("member has unfinished work")]
	MemberHasWork,
	#[error("agent is not a member")]
	NotMember,
	#[error("member needs a tool outside the Federation tool lists: {0}")]
	MemberToolOutsideFederationLists(String),
	#[error("Subnode has ended")]
	Ended,
	#[error("a Subnode member of a Run started by a Remote Grant cannot ask a person")]
	RemoteMemberCannotAskPerson,
	#[error("Agent Plugin tools cannot be constrained by a Subnode allowance")]
	PluginToolsNotConstrainable,
	#[error("member Binding exceeds creator restrictions: {0}")]
	MemberBindingExceedsCreator(String),
	#[error("member Binding cannot be checked against the Federation tool lists: {0}")]
	MemberBindingUnlistable(String),
	#[error("creating Run has ended")]
	CreatorRunEnded,
	/// The reference the call passed. An unregistered Agent and one this Run may
	/// not see are this same refusal (ADR 0258).
	#[error("member was not found or cannot be used: {0}")]
	MemberUnavailable(String),
}

impl Explain for Refusal {
	fn explain(&self) -> Explanation {
		let item = |code, message, item: &String| {
			Explanation::new(code, message, SameCall::FailsAgain)
				.quoting(Quote::new(QuoteAuthor::Node, item.clone()))
		};
		let plain = |code, message, same_call| Explanation::new(code, message, same_call);
		match self {
			Self::CoordinationToolInAllowance(tool) => item(
				agent_code!("subnode_coordination_tool_in_allowance"),
				statement!("A coordination tool, named here, cannot appear in an allowance."),
				tool,
			),
			Self::CreatorTool(tool) => item(
				agent_code!("subnode_tool_outside_creator"),
				statement!("The tool named here is outside the creator's authority."),
				tool,
			),
			Self::CreatorSecret(secret) => item(
				agent_code!("subnode_secret_outside_creator"),
				statement!("The secret named here is outside the creator's authority."),
				secret,
			),
			Self::MemberTool(tool) => item(
				agent_code!("subnode_member_tool_outside_allowance"),
				statement!("A member needs the tool named here, which is outside the allowance."),
				tool,
			),
			Self::MemberSecret(secret) => item(
				agent_code!("subnode_member_secret_outside_allowance"),
				statement!("A member needs the secret named here, which is outside the allowance."),
				secret,
			),
			Self::DuplicateMember(agent) => item(
				agent_code!("subnode_duplicate_member"),
				statement!("The agent named here already belongs to the Subnode."),
				agent,
			),
			Self::LeaderNotMember => plain(
				agent_code!("subnode_leader_not_member"),
				statement!("The leader must be a member."),
				SameCall::FailsAgain,
			),
			Self::LeaderRemoval => plain(
				agent_code!("subnode_leader_removal"),
				statement!("The leader of a Subnode cannot be removed."),
				SameCall::FailsAgain,
			),
			Self::MemberHasWork => plain(
				agent_code!("subnode_member_has_work"),
				statement!("The member has unfinished work."),
				SameCall::MaySucceed,
			),
			Self::NotMember => plain(
				agent_code!("subnode_not_member"),
				statement!("The agent is not a member of the Subnode."),
				SameCall::FailsAgain,
			),
			Self::MemberToolOutsideFederationLists(tool) => item(
				agent_code!("subnode_member_tool_outside_federation_lists"),
				statement!(
					"A member needs the tool named here, which the creating Run may not use under the Federation tool lists."
				),
				tool,
			),
			Self::Ended => plain(
				agent_code!("subnode_ended"),
				statement!("The Subnode has ended."),
				SameCall::FailsAgain,
			),
			Self::RemoteMemberCannotAskPerson => plain(
				agent_code!("subnode_remote_member_cannot_ask_person"),
				statement!(
					"A Subnode member of a Run started by a Remote Grant cannot ask a person."
				),
				SameCall::FailsAgain,
			),
			Self::PluginToolsNotConstrainable => plain(
				agent_code!("subnode_plugin_tools_not_constrainable"),
				statement!("Agent Plugin tools cannot be constrained by a Subnode allowance."),
				SameCall::FailsAgain,
			),
			Self::MemberBindingExceedsCreator(binding) => item(
				agent_code!("subnode_member_binding_exceeds_creator"),
				statement!("The member Binding named here exceeds the creator's restrictions."),
				binding,
			),
			Self::MemberBindingUnlistable(binding) => item(
				agent_code!("subnode_member_binding_unlistable"),
				statement!(
					"The member Binding named here cannot be checked against the Federation tool lists."
				),
				binding,
			),
			Self::CreatorRunEnded => plain(
				agent_code!("subnode_creator_run_ended"),
				statement!("The creating Run has ended."),
				SameCall::FailsAgain,
			),
			// The words are the Agent's: it passed this reference.
			Self::MemberUnavailable(member) => Explanation::new(
				agent_code!("subnode_member_unavailable"),
				statement!("The Agent named here was not found, or this Run cannot use it."),
				SameCall::FailsAgain,
			)
			.quoting(Quote::new(QuoteAuthor::Agent, member.clone())),
		}
	}
}

/// Reject an allowance that exceeds what the creating Run may use.
pub fn allowance_within(creator: &Allowance, requested: &Allowance) -> Result<(), Refusal> {
	if let Some(item) = requested
		.tools
		.iter()
		.find(|tool| COORDINATION_TOOLS.contains(&tool.as_str()))
	{
		return Err(Refusal::CoordinationToolInAllowance(item.clone()));
	}
	if let Some(item) = requested.tools.difference(&creator.tools).next() {
		return Err(Refusal::CreatorTool(item.clone()));
	}
	if let Some(item) = requested.secrets.difference(&creator.secrets).next() {
		return Err(Refusal::CreatorSecret(item.clone()));
	}
	Ok(())
}

/// Reject a member whose binding requires authority outside the allowance.
pub fn member_fits(required: &Allowance, allowance: &Allowance) -> Result<(), Refusal> {
	if let Some(item) = required
		.tools
		.difference(&allowance.tools)
		.find(|tool| !COORDINATION_TOOLS.contains(&tool.as_str()))
	{
		return Err(Refusal::MemberTool(item.clone()));
	}
	if let Some(item) = required.secrets.difference(&allowance.secrets).next() {
		return Err(Refusal::MemberSecret(item.clone()));
	}
	Ok(())
}

/// Tenant settings for Subnodes. There is no cap on how many Subnodes a Run
/// creates, how many members one has or how deeply they nest (#1012, ADR
/// 0143), and a remote Run's consent comes from both Nodes' Federation tool
/// lists (ADR 0139), so nothing here is read any more.
#[derive(
	Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct SubnodeLimits {
	// No longer read: the receiving Node's Federation Tool Allowance replaced this setting
	// (ADR 0110, ADR 0139). It stays in the stored and API shape until a migration drops it.
	pub remote_runs_may_create: bool,
}

#[cfg(test)]
mod tests {
	use super::*;

	fn allowance(tools: &[&str], secrets: &[&str]) -> Allowance {
		Allowance {
			tools: tools.iter().map(|s| (*s).into()).collect(),
			secrets: secrets.iter().map(|s| (*s).into()).collect(),
		}
	}

	#[test]
	fn authority_is_narrowed_at_both_boundaries() {
		let creator = allowance(&["a", "b"], &["s"]);
		let allowed = allowance(&["a"], &[]);
		assert_eq!(allowance_within(&creator, &allowed), Ok(()));
		assert_eq!(
			allowance_within(&creator, &allowance(&["c"], &[])),
			Err(Refusal::CreatorTool("c".into()))
		);
		assert_eq!(
			allowance_within(&creator, &allowance(&[], &["t"])),
			Err(Refusal::CreatorSecret("t".into()))
		);
		assert_eq!(
			member_fits(&allowance(&["b"], &[]), &allowed),
			Err(Refusal::MemberTool("b".into()))
		);
		assert_eq!(
			member_fits(&allowance(&[], &["s"]), &allowed),
			Err(Refusal::MemberSecret("s".into()))
		);
		assert_eq!(member_fits(&allowed, &allowed), Ok(()));
		assert_eq!(
			allowance_within(&creator, &allowance(&["task_create"], &[])),
			Err(Refusal::CoordinationToolInAllowance("task_create".into()))
		);
	}

	#[test]
	fn a_member_can_declare_could_not_with_a_minimal_allowance() {
		let required = allowance(&["task_outcome"], &[]);
		let minimal = allowance(&[], &[]);
		assert_eq!(member_fits(&required, &minimal), Ok(()));
		// The exemption covers the declaration, not another required tool.
		assert_eq!(
			member_fits(
				&allowance(&["task_outcome", "drive_publish"], &[]),
				&minimal
			),
			Err(Refusal::MemberTool("drive_publish".into()))
		);
		assert_eq!(
			allowance_within(&required, &required),
			Err(Refusal::CoordinationToolInAllowance("task_outcome".into()))
		);
	}
	#[test]
	fn membership_controls_delegation_and_removal() {
		let leader = EntityRef {
			id: "leader".into(),
			version: "1".into(),
		};
		let worker = EntityRef {
			id: "worker".into(),
			version: "2".into(),
		};
		let member = |agent: EntityRef| Member {
			agent_id: agent.id,
			agent_version: agent.version,
			added_by_run_id: Uuid::nil(),
			added_at: Utc::now(),
		};
		let members = vec![member(leader.clone()), member(worker.clone())];
		assert_eq!(check_member_set(&worker, &members), Ok(()));
		let duplicate = vec![member(leader.clone()), member(leader.clone())];
		assert_eq!(
			check_member_set(&leader, &duplicate),
			Err(Refusal::DuplicateMember("leader".into()))
		);
		let outsider = EntityRef {
			id: "worker".into(),
			version: "3".into(),
		};
		assert_eq!(
			check_leader(&outsider, &members),
			Err(Refusal::LeaderNotMember)
		);
		let mut subnode = Subnode {
			id: SubnodeId(Uuid::nil()),
			tenant: "tenant".into(),
			node: "node".into(),
			creator_run_id: Uuid::nil(),
			creator_task_id: Uuid::nil(),
			creator_agent: outsider.clone(),
			leader: Some(leader.clone()),
			members,
			allowance: Allowance::default(),
			thread_id: Uuid::nil(),
			title: None,
			state: State::Active,
			created_at: Utc::now(),
			ended_at: None,
			ended_reason: None,
		};
		assert!(subnode.allows_delegation(&worker));
		assert!(!subnode.allows_delegation(&outsider));
		assert_eq!(
			subnode.check_removal(&leader, false),
			Err(Refusal::LeaderRemoval)
		);
		assert_eq!(
			subnode.check_removal(&worker, true),
			Err(Refusal::MemberHasWork)
		);
		assert_eq!(subnode.check_removal(&worker, false), Ok(()));
		assert_eq!(
			subnode.check_removal(&outsider, false),
			Err(Refusal::NotMember)
		);
		// A reference without a version names the member at its own version.
		let latest = |id: &str| EntityRef {
			id: id.into(),
			version: crate::registry::LATEST.into(),
		};
		assert_eq!(subnode.member_reference(&latest("worker")), worker);
		assert_eq!(subnode.member_reference(&outsider), outsider);
		assert_eq!(
			subnode.member_reference(&latest("absent")),
			latest("absent")
		);
		subnode.state = State::Dissolved;
		assert!(!subnode.allows_delegation(&worker));
	}

	#[rstest::rstest]
	#[case::approved_and_enabled(Some(true), Some(true), false)]
	#[case::never_approved_nor_named(None, None, false)]
	#[case::no_approval_row(None, Some(true), false)]
	#[case::approved_but_not_a_subject(Some(true), None, false)]
	#[case::approval_withdrawn(Some(false), Some(true), true)]
	#[case::approval_withdrawn_subject_absent(Some(false), None, true)]
	#[case::subject_disabled(Some(true), Some(false), true)]
	#[case::subject_disabled_without_approval(None, Some(false), true)]
	#[case::both(Some(false), Some(false), true)]
	fn only_a_definite_signal_removes_the_creator(
		#[case] catalog: Option<bool>,
		#[case] subject: Option<bool>,
		#[case] removed: bool,
	) {
		assert_eq!(creator_removed(catalog, subject), removed);
	}

	#[test]
	fn the_creator_removal_reason_is_stored_in_snake_case() {
		assert_eq!(
			serde_json::to_value(EndReason::CreatorAgentRemoved).unwrap(),
			serde_json::json!("creator_agent_removed")
		);
	}

	#[test]
	fn coordination_tools_do_not_need_explicit_allowance() {
		assert_eq!(
			member_fits(
				&allowance(&["task_delegate", "subnode_message"], &[]),
				&Allowance::default()
			),
			Ok(())
		);
	}
}
