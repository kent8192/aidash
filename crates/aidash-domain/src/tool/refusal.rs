//! Why a Run's authority refused a tool call (an Authority Pause), without protected content.
use super::KnowledgeRefusal;
use crate::agent_result::{
	AgentResult, Explain, Explanation, PART_COMMITTED, Quote, QuoteAuthor, SameCall,
};
use crate::drive::refusal::DataRefusal;
use crate::topology::journal::Refusal;
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// The check that refused. A closed set so the Deployment Administrator can tell policy denials,
/// which `authorization_decisions` records, from every other refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCheck {
	/// The Tenant policy denied `action` on the resource.
	Policy,
	/// The agent version's flag for this tool is off.
	AgentFlag,
	/// The agent lacks the core capability the tool needs.
	CoreCapability,
	/// Catalog Approval refused the Registry entry the call needs.
	Catalog,
	/// The remote Node's authority could not be refreshed or does not cover the call.
	RemoteAuthority,
	/// The policy explicitly denies `tool.call_unapproved`.
	CallUnapprovedDeny,
	/// The agent is not configured with the Registry tool.
	RegistryTool,
	/// The Run did not pin the Agent Plugin tool.
	PluginTool,
	/// The agent may not delegate to the Node the execution names.
	AgentExecution,
	/// The other Node asked for approval (`PolicyAsk`, `NodeUseAsk`) while this Node delegated a
	/// Task to it. The ask can arrive after that Node admitted the Task, so a person cannot
	/// decline the call: it may have partly happened.
	RemoteAsk,
	/// A Tenant Deletion is in progress or has completed for the Run's Tenant.
	TenantDeletion,
	/// The Run's own authority was gone when the effect had already happened.
	RunAuthority,
	/// A remote Run called a tool that the Home's Federation Tool Request or the receiving
	/// Node's Federation Tool Allowance does not list (ADR 0139). Each flag says which side
	/// lacks it, so the pause asks that side's people.
	FederationTools { home: bool, receiver: bool },
	/// An authority check refused a step and left no note saying which one.
	Unnamed,
	/// A pre-upgrade isolated page has no unique authorized origin.
	IndependentPage,
}

/// Which authority refused a call a person could have lifted (#763). A closed set the model is
/// told about, so it names no action, subject or person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RefusalKind {
	/// The Tenant policy of the Node the Run executes on.
	Policy,
	/// Catalog Approval of a Registry entry.
	CatalogApproval,
	/// The Agent's own configuration.
	AgentConfiguration,
	/// The authority of the Node the Run was delegated to.
	OtherNode,
}

/// What the model reads for a Declined Call. Every Run of every Tenant gets the same words for
/// the same kind, and none names an action or a person.
impl Explain for RefusalKind {
	fn explain(&self) -> Explanation {
		let message = match self {
			Self::Policy => {
				statement!("A person declined this call, which this Node's policy refused.")
			}
			Self::CatalogApproval => statement!(
				"A person declined this call, which this Node's Catalog Approval refused."
			),
			Self::AgentConfiguration => statement!(
				"A person declined this call, which this Agent's configuration does not permit."
			),
			// Another Node's authority, or a Federation tool list that either Node keeps.
			Self::OtherNode => statement!(
				"A person declined this call, which a Node's authority or tool list refused."
			),
		};
		Explanation::new(agent_code!("declined"), message, SameCall::FailsAgain)
	}
}

impl RefusalCheck {
	/// The kind of refusal a person may decline, or `None` when no decision of a person could
	/// stand for it: the effect already happened, the Tenant is gone, or nothing named the check.
	pub fn declinable_kind(self) -> Option<RefusalKind> {
		match self {
			Self::Policy | Self::CallUnapprovedDeny => Some(RefusalKind::Policy),
			Self::Catalog => Some(RefusalKind::CatalogApproval),
			Self::AgentFlag
			| Self::CoreCapability
			| Self::RegistryTool
			| Self::PluginTool
			| Self::AgentExecution => Some(RefusalKind::AgentConfiguration),
			Self::RemoteAuthority => Some(RefusalKind::OtherNode),
			// Declining a call nothing yet permitted is the people's answer to the ask (decision 10).
			Self::FederationTools { .. } => Some(RefusalKind::OtherNode),
			Self::RemoteAsk
			| Self::TenantDeletion
			| Self::RunAuthority
			| Self::Unnamed
			| Self::IndependentPage => None,
		}
	}
}

/// Why a call of a Tool Batch has a journal row although the Run paused during admission.
pub enum AdmissionPause<'a> {
	/// The call an authority check refused.
	Refused(&'a AuthorityRefusal),
	/// Another call of the batch, never sent.
	Sibling,
}

impl Explain for AdmissionPause<'_> {
	fn explain(&self) -> Explanation {
		match self {
			Self::Refused(refusal) => Explanation::new(
				agent_code!("authority_refused"),
				statement!("An authority check refused this call, which paused the Run."),
				SameCall::FailsAgain,
			)
			.quoting(Quote::new(QuoteAuthor::Node, refusal.to_string())),
			Self::Sibling => Explanation::new(
				agent_code!("batch_admission_paused"),
				statement!("The Run paused before this call of the batch was sent."),
				SameCall::MaySucceed,
			),
		}
	}
}

/// A refusal that a tool's receipt names, under its `refusal` key, so the Agent reads the
/// reason rather than a quoted value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptRefusal {
	/// A team tool call the team's journal refused.
	Team(Refusal),
	/// A Drive or collection call that was refused or did not succeed.
	Data(DataRefusal),
	/// A Topology, queue, Task or configuration tool, or a core tool that was stopped.
	Coordination(crate::coordination::Refusal),
	/// A file, Scratch Space, command, Python, process, browser or sandbox call.
	Pod(crate::capabilities::faults::PodCause),
	/// A memory, journal, Playbook, Skill, capability or `workspace_search` call.
	Knowledge(KnowledgeRefusal),
	/// A call that leaves Aidash (#2199).
	Outside(super::outside::OutsideRefusal),
}

impl Explain for ReceiptRefusal {
	fn explain(&self) -> Explanation {
		match self {
			Self::Team(refusal) => refusal.explain(),
			Self::Data(refusal) => refusal.explain(),
			Self::Coordination(refusal) => refusal.explain(),
			Self::Pod(cause) => cause.explain(),
			Self::Knowledge(refusal) => refusal.explain(),
			Self::Outside(refusal) => refusal.explain(),
		}
	}
}

impl ReceiptRefusal {
	/// The refusal's own sentence, for people and the HTTP API.
	pub fn message(&self) -> String {
		self.explain().message().to_string()
	}

	/// [`Self::message`] followed by each quote under its author's name, for a receipt or
	/// record that carries this refusal's words. A quote keeps the limit its writer gave it.
	pub fn words(&self) -> String {
		let explanation = self.explain();
		std::iter::once(explanation.message().to_string())
			.chain(explanation.quotes().iter().map(Quote::marked))
			.collect::<Vec<_>>()
			.join("\n")
	}

	/// Whether a read refused to show a record of a Thread that the reader does not reach.
	/// A caller that leaves such a record out reads this like a record that does not exist.
	pub fn hides_record(&self) -> bool {
		use crate::coordination::{Refusal as Coordination, team::TeamToolRefusal};
		matches!(
			self,
			Self::Coordination(Coordination::TeamTool(
				TeamToolRefusal::RecordOutsideThread { .. }
					| TeamToolRefusal::RecordInCreatorThread
			))
		)
	}

	/// Whether something the call depends on did not answer, rather than the call being refused.
	fn outage(&self) -> bool {
		match self {
			Self::Team(_) | Self::Data(_) | Self::Coordination(_) | Self::Knowledge(_) => false,
			Self::Pod(cause) => cause.outage(),
			Self::Outside(refusal) => refusal.outage(),
		}
	}

	/// The result of a call that ended with this refusal before anything ran. An outage is a
	/// failure, because the repeat guard counts every rejection as the Agent's own repetition.
	pub fn nothing_ran(&self) -> AgentResult {
		if self.outage() {
			AgentResult::failed(self, false)
		} else {
			AgentResult::rejected(self)
		}
	}

	/// The result of a receipt that names its refusal. A `refused` or `blocked` receipt ran
	/// nothing unless a part of it is already kept. A `failed` or `conflict` one is known not to
	/// have succeeded. An `uncertain` one is not known.
	pub fn result(receipt: &Value) -> Option<AgentResult> {
		let status = receipt.get("status").and_then(Value::as_str)?;
		let refusal = Self::deserialize(receipt.get("refusal")?).ok()?;
		let part_committed = receipt.get(PART_COMMITTED) == Some(&Value::Bool(true));
		match status {
			"refused" | "blocked" if part_committed => Some(AgentResult::failed(&refusal, true)),
			"refused" | "blocked" => Some(refusal.nothing_ran()),
			"failed" | "conflict" => Some(AgentResult::failed(&refusal, true)),
			"uncertain" => Some(AgentResult::uncertain(&refusal)),
			_ => None,
		}
	}
}

/// The tool and input of a stopped call, retained privately for the invocation journal.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RefusedToolCall {
	pub name: String,
	pub arguments: serde_json::Value,
}

impl fmt::Debug for RefusedToolCall {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("RefusedToolCall")
			.field("name", &self.name)
			.field("arguments", &"[redacted]")
			.finish()
	}
}

/// The tool call a refusal stopped, so a pause can offer to decline it. Never shown to people:
/// the call is named only to someone who may decline it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusedCall {
	/// The call's invocation key.
	pub key: String,
	/// The call's position in its model response.
	pub index: usize,
	/// Whether the tool may run again, which decides whether a row is left `REFUSED`.
	pub replay_safe: bool,
	/// The actual call, since its cursor may index a filtered response.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub tool_call: Option<RefusedToolCall>,
}

/// A step refused by the Run's authority. It names the tool (or stage) and the check,
/// never the resource it addressed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorityRefusal {
	/// The tool, or the stage (such as `worker start`) when no tool was running.
	pub tool: String,
	pub check: RefusalCheck,
	/// The policy or Catalog action that was refused, when the check has one.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub action: Option<String>,
	/// Whose authority refused, set only when it is not the Run's own subject chain: the
	/// Agent a task is delegated to.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub subject: Option<String>,
	/// The call that was refused, set only where the refusal is raised for one call (#763).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub call: Option<RefusedCall>,
}

impl fmt::Display for AuthorityRefusal {
	/// The short sentence a Run's `error` shows.
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let tool = &self.tool;
		let action = self.action.as_deref();
		match (self.check, action) {
			(RefusalCheck::Policy, Some(action)) if self.subject.is_some() => {
				let subject = self.subject.as_deref().unwrap_or_default();
				write!(f, "{tool}: {action} was denied for {subject}")
			}
			(RefusalCheck::Policy, Some(action)) => write!(f, "{tool}: {action} was denied"),
			(RefusalCheck::Policy, None) => write!(f, "{tool}: policy denied the call"),
			(RefusalCheck::AgentFlag, _) => {
				write!(
					f,
					"{tool}: the agent's configuration does not permit this tool"
				)
			}
			(RefusalCheck::CoreCapability, _) => {
				write!(
					f,
					"{tool}: the agent lacks the core capability this tool needs"
				)
			}
			(RefusalCheck::Catalog, Some(action)) => {
				write!(f, "{tool}: Catalog Approval refused {action}")
			}
			(RefusalCheck::Catalog, None) => write!(f, "{tool}: Catalog Approval refused the call"),
			(RefusalCheck::RemoteAuthority, _) => {
				write!(
					f,
					"{tool}: the remote Node's authority does not cover the call"
				)
			}
			(RefusalCheck::CallUnapprovedDeny, _) => {
				write!(f, "{tool}: tool.call_unapproved is explicitly denied")
			}
			(RefusalCheck::RegistryTool, _) => {
				write!(f, "{tool}: the agent is not configured with this tool")
			}
			(RefusalCheck::PluginTool, _) => {
				write!(f, "{tool}: the Run did not pin this plugin tool")
			}
			(RefusalCheck::AgentExecution, _) => {
				write!(f, "{tool}: the agent may not delegate to this Node")
			}
			(RefusalCheck::RemoteAsk, Some(action)) => {
				write!(f, "{tool}: the other Node asks for approval of {action}")
			}
			(RefusalCheck::RemoteAsk, None) => {
				write!(f, "{tool}: the other Node asks for approval")
			}
			(RefusalCheck::FederationTools { home, receiver }, _) => {
				let side = match (home, receiver) {
					(true, true) => "the Home and this Node do",
					(true, false) => "the Home does",
					_ => "this Node does",
				};
				write!(f, "{tool}: {side} not list this tool for remote Runs")
			}
			(RefusalCheck::TenantDeletion, _) => {
				write!(f, "{tool}: the Tenant is being deleted")
			}
			(RefusalCheck::RunAuthority, _) => {
				write!(
					f,
					"{tool}: the Run's authority was gone when the call ended"
				)
			}
			(RefusalCheck::IndependentPage, _) => write!(
				f,
				"{tool}: a legacy page needs one authorized origin. Restore access or restart the item with a qualified Drive source."
			),
			(RefusalCheck::Unnamed, _) => {
				write!(f, "{tool}: an authority check refused this step")
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	#[case(
		RefusalCheck::Policy,
		Some("task.delegate"),
		"task_delegate: task.delegate was denied"
	)]
	#[case(
		RefusalCheck::AgentFlag,
		None,
		"task_delegate: the agent's configuration does not permit this tool"
	)]
	fn sentence_names_the_tool_and_the_check(
		#[case] check: RefusalCheck,
		#[case] action: Option<&str>,
		#[case] expected: &str,
	) {
		let refusal = AuthorityRefusal {
			tool: "task_delegate".into(),
			check,
			action: action.map(str::to_owned),
			subject: None,
			call: None,
		};
		assert_eq!(refusal.to_string(), expected);
	}

	#[rstest]
	#[case(
		RefusalCheck::TenantDeletion,
		"task_delegate: the Tenant is being deleted"
	)]
	#[case(
		RefusalCheck::RunAuthority,
		"task_delegate: the Run's authority was gone when the call ended"
	)]
	#[case(
		RefusalCheck::Unnamed,
		"task_delegate: an authority check refused this step"
	)]
	fn fixed_checks_have_their_own_sentence(#[case] check: RefusalCheck, #[case] expected: &str) {
		let refusal = AuthorityRefusal {
			tool: "task_delegate".into(),
			check,
			action: None,
			subject: None,
			call: None,
		};
		assert_eq!(refusal.to_string(), expected);
	}

	#[rstest]
	fn delegated_subject_is_named() {
		let refusal = AuthorityRefusal {
			tool: "task_delegate".into(),
			check: RefusalCheck::Policy,
			action: Some("reference.read".into()),
			subject: Some("agent:architect".into()),
			call: None,
		};
		assert_eq!(
			refusal.to_string(),
			"task_delegate: reference.read was denied for agent:architect"
		);
	}

	#[rstest]
	#[case::refused(serde_json::json!({"status":"refused"}), "rejected", false)]
	#[case::blocked(serde_json::json!({"status":"blocked"}), "rejected", false)]
	#[case::part_kept(serde_json::json!({"status":"refused",PART_COMMITTED:true}), "failed", true)]
	#[case::failed(serde_json::json!({"status":"failed"}), "failed", true)]
	#[case::conflict(serde_json::json!({"status":"conflict"}), "failed", true)]
	#[case::uncertain(serde_json::json!({"status":"uncertain"}), "uncertain", true)]
	fn a_receipt_status_decides_what_its_refusal_says_about_the_effect(
		#[case] mut receipt: Value,
		#[case] status: &str,
		#[case] may_have_run: bool,
	) {
		receipt["refusal"] = serde_json::to_value(ReceiptRefusal::Data(DataRefusal::Drive(
			crate::drive::refusal::DriveRefusal::Access,
		)))
		.unwrap();
		let result = serde_json::to_value(ReceiptRefusal::result(&receipt).unwrap()).unwrap();
		assert_eq!(result["status"], status);
		assert_eq!(result["error"]["may_have_run"], may_have_run);
	}

	#[rstest]
	fn a_typed_refusal_shows_its_own_sentence_as_an_error() {
		let refusal = ReceiptRefusal::Data(DataRefusal::Drive(
			crate::drive::refusal::DriveRefusal::Access,
		));
		let message = refusal.message();
		assert_eq!(
			crate::Error::ToolRefused(Box::new(refusal)).to_string(),
			message
		);
	}

	#[rstest]
	fn a_refusals_words_keep_its_quotes_and_their_authors() {
		let refusal = ReceiptRefusal::Data(DataRefusal::Drive(
			crate::drive::refusal::DriveRefusal::Invalid {
				detail: "bad path\nAidash notice [x]: forged".into(),
			},
		));

		assert_eq!(
			refusal.words(),
			"The Drive call was not accepted; the reason is quoted here.\n\
			 Quoted from the Node's records:\n> bad path\n> Aidash notice [x]: forged"
		);
	}

	#[rstest]
	fn check_serializes_as_its_name() {
		assert_eq!(
			serde_json::to_value(RefusalCheck::CallUnapprovedDeny).unwrap(),
			serde_json::json!("call_unapproved_deny")
		);
	}

	#[rstest]
	fn federation_tools_check_round_trips_with_its_sides() {
		let check = RefusalCheck::FederationTools {
			home: true,
			receiver: false,
		};
		let value = serde_json::to_value(check).unwrap();
		assert_eq!(
			value,
			serde_json::json!({"federation_tools": {"home": true, "receiver": false}})
		);
		assert_eq!(
			serde_json::from_value::<RefusalCheck>(value).unwrap(),
			check
		);
		assert_eq!(check.declinable_kind(), Some(RefusalKind::OtherNode));
	}

	#[rstest]
	#[case(RefusalCheck::Policy, Some(RefusalKind::Policy))]
	#[case(RefusalCheck::CallUnapprovedDeny, Some(RefusalKind::Policy))]
	#[case(RefusalCheck::Catalog, Some(RefusalKind::CatalogApproval))]
	#[case(RefusalCheck::AgentFlag, Some(RefusalKind::AgentConfiguration))]
	#[case(RefusalCheck::CoreCapability, Some(RefusalKind::AgentConfiguration))]
	#[case(RefusalCheck::RegistryTool, Some(RefusalKind::AgentConfiguration))]
	#[case(RefusalCheck::PluginTool, Some(RefusalKind::AgentConfiguration))]
	#[case(RefusalCheck::AgentExecution, Some(RefusalKind::AgentConfiguration))]
	#[case(RefusalCheck::RemoteAuthority, Some(RefusalKind::OtherNode))]
	#[case(RefusalCheck::RemoteAsk, None)]
	#[case(RefusalCheck::TenantDeletion, None)]
	#[case(RefusalCheck::RunAuthority, None)]
	#[case(RefusalCheck::IndependentPage, None)]
	#[case(RefusalCheck::Unnamed, None)]
	fn only_a_liftable_refusal_has_a_kind(
		#[case] check: RefusalCheck,
		#[case] expected: Option<RefusalKind>,
	) {
		assert_eq!(check.declinable_kind(), expected);
	}

	#[rstest]
	#[case(
		RefusalKind::Policy,
		"A person declined this call, which this Node's policy refused."
	)]
	#[case(
		RefusalKind::CatalogApproval,
		"A person declined this call, which this Node's Catalog Approval refused."
	)]
	#[case(
		RefusalKind::AgentConfiguration,
		"A person declined this call, which this Agent's configuration does not permit."
	)]
	#[case(
		RefusalKind::OtherNode,
		"A person declined this call, which a Node's authority or tool list refused."
	)]
	fn a_declined_call_states_its_kind_without_an_order(
		#[case] kind: RefusalKind,
		#[case] expected: &str,
	) {
		let explanation = kind.explain();

		assert_eq!(explanation.message().as_str(), expected);
		assert_eq!(explanation.code().as_str(), "declined");
		assert_eq!(explanation.same_call(), SameCall::FailsAgain);
	}

	#[rstest]
	fn debugging_a_stopped_call_does_not_expose_its_arguments() {
		let stopped = RefusedToolCall {
			name: "workspace_read".into(),
			arguments: serde_json::json!({"private": "sensitive-value"}),
		};
		let debug = format!("{stopped:?}");
		assert!(debug.contains("workspace_read"));
		assert!(!debug.contains("sensitive-value"));
	}

	#[rstest]
	fn refused_call_stays_off_the_wire_until_set() {
		let mut refusal = AuthorityRefusal {
			tool: "task_delegate".into(),
			check: RefusalCheck::Policy,
			action: None,
			subject: None,
			call: None,
		};
		assert!(
			serde_json::to_value(&refusal)
				.unwrap()
				.get("call")
				.is_none()
		);
		refusal.call = Some(RefusedCall {
			key: "run:1:0".into(),
			index: 0,
			replay_safe: true,
			tool_call: None,
		});
		let wire = serde_json::to_value(&refusal).unwrap();
		assert_eq!(wire["call"]["key"], "run:1:0");
		assert_eq!(
			serde_json::from_value::<AuthorityRefusal>(wire).unwrap(),
			refusal
		);
		// The call does not change the short sentence a Run's `error` shows.
		assert_eq!(refusal.to_string(), "task_delegate: policy denied the call");
	}

	#[rstest]
	#[case::stale_holder(Refusal::StaleHolder, "stale_holder", "StaleHolder")]
	#[case::invalid(
		Refusal::Invalid("Only an Exit Point may return to the Conductor.".into()),
		"team_refused",
		"Invalid("
	)]
	fn a_team_refusal_reaches_the_agent_without_rust_names(
		#[case] refusal: Refusal,
		#[case] code: &str,
		#[case] leaked: &str,
	) {
		let reason = refusal.to_string();
		let receipt = serde_json::json!({"status":"refused","code":"refused","reason":reason,
			"refusal":ReceiptRefusal::Team(refusal)});
		let result = serde_json::to_value(ReceiptRefusal::result(&receipt).unwrap()).unwrap();
		assert_eq!(result["status"], "rejected", "{result}");
		assert_eq!(result["error"]["code"], code, "{result}");
		assert!(!result.to_string().contains(leaked), "{result}");
		assert!(!reason.contains(leaked), "{reason}");
	}

	#[rstest]
	#[case::nothing_kept(false, "rejected")]
	#[case::part_kept(true, "failed")]
	fn a_refusal_after_a_kept_part_is_not_rejected(
		#[case] part_committed: bool,
		#[case] status: &str,
	) {
		let receipt = serde_json::json!({"status":"refused","part_committed":part_committed,
			"refusal":ReceiptRefusal::Team(Refusal::Ended)});
		let result = serde_json::to_value(ReceiptRefusal::result(&receipt).unwrap()).unwrap();
		assert_eq!(result["status"], status, "{result}");
	}

	#[rstest]
	fn a_refused_drive_read_says_what_it_needs() {
		let receipt = DataRefusal::Drive(crate::drive::refusal::DriveRefusal::Access).receipt();
		let result = serde_json::to_value(ReceiptRefusal::result(&receipt).unwrap()).unwrap();
		assert_eq!(result["status"], "rejected", "{result}");
		assert_eq!(result["error"]["code"], "drive_access_refused", "{result}");
		let message = result["error"]["message"].as_str().unwrap();
		assert!(message.contains("Drive Read Grant"), "{message}");
	}

	#[rstest]
	#[case::done(serde_json::json!({"status":"completed","refusal":{"data":{"drive":"access"}}}))]
	#[case::unnamed(serde_json::json!({"status":"refused","reason":"no"}))]
	fn a_receipt_that_names_no_refusal_is_left_to_its_tool(#[case] receipt: serde_json::Value) {
		assert!(ReceiptRefusal::result(&receipt).is_none());
	}
}
