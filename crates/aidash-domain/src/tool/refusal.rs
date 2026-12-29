//! Why a tool call did not end in its result, whichever part of Aidash refused it.
use super::arguments::ArgumentRefusal;
use super::knowledge_refusal::KnowledgeRefusal;
use super::outside::OutsideRefusal;
use crate::agent_result::{AgentResult, Explain, Explanation, PART_COMMITTED, Quote};
use crate::capabilities::faults::PodCause;
use crate::collections::refusal::CollectionRefusal;
use crate::refusal::WorkRefusal;
use crate::text::refusals;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

refusals! {
	/// The Run does not have the tool it called, so no argument was looked at.
	pub enum AdmissionRefusal {
		NotBound => (
			"tool_not_bound", FailsAgain, "This Agent version does not have the tool."
		),
		RunKind => (
			"tool_not_for_this_run", FailsAgain, "A Run with this role does not get the tool."
		),
		CoreCapability => (
			"core_capability_off", FailsAgain,
			"The Agent version does not turn on the group this tool belongs to."
		),
		PluginTool => (
			"plugin_tool_not_pinned", FailsAgain, "The Run did not pin this Plugin tool."
		),
	}
}

/// A refusal that a tool's receipt names, under its `refusal` key, so the Agent reads the
/// reason rather than a quoted value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptRefusal {
	/// A rule about the shared Task and what is done on it.
	Work(WorkRefusal),
	/// A call on the Workspace's Collections.
	Collections(CollectionRefusal),
	/// A file, Scratch Space, command, Python, process, browser or sandbox call.
	Pod(PodCause),
	/// A Memory, journal, Skill or capability call.
	Knowledge(KnowledgeRefusal),
	/// A call that leaves Aidash (#2199).
	Outside(OutsideRefusal),
	/// The Run does not have the tool.
	Admission(AdmissionRefusal),
	/// The arguments fit no call of the tool.
	Arguments(ArgumentRefusal),
}

macro_rules! refused_by {
	($($variant:ident($type:ty)),+ $(,)?) => {$(
		impl From<$type> for ReceiptRefusal {
			fn from(refusal: $type) -> Self {
				Self::$variant(refusal)
			}
		}

		impl From<$type> for crate::Error {
			fn from(refusal: $type) -> Self {
				Self::ToolRefused(Box::new(refusal.into()))
			}
		}
	)+};
}

refused_by! {
	Work(WorkRefusal),
	Collections(CollectionRefusal),
	Admission(AdmissionRefusal),
	Arguments(ArgumentRefusal),
}

impl Explain for ReceiptRefusal {
	fn explain(&self) -> Explanation {
		match self {
			Self::Work(refusal) => refusal.explain(),
			Self::Collections(refusal) => refusal.explain(),
			Self::Pod(cause) => cause.explain(),
			Self::Knowledge(refusal) => refusal.explain(),
			Self::Outside(refusal) => refusal.explain(),
			Self::Admission(refusal) => refusal.explain(),
			Self::Arguments(refusal) => refusal.explain(),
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

	/// The receipt a tool returns for a call that was refused before it did anything.
	pub fn receipt(self) -> Value {
		let explanation = self.explain();
		json!({
			"status": "refused",
			"error": {
				"code": explanation.code().as_str(),
				"message": explanation.message().as_str(),
			},
			"refusal": self,
		})
	}

	/// Whether something the call depends on did not answer, rather than the call being refused.
	fn outage(&self) -> bool {
		match self {
			Self::Work(_)
			| Self::Collections(_)
			| Self::Knowledge(_)
			| Self::Admission(_)
			| Self::Arguments(_) => false,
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

#[cfg(test)]
mod tests {
	use super::*;
	use crate::work_claims::ClaimRefusal;
	use rstest::rstest;

	fn invalid(message: &str) -> ReceiptRefusal {
		ReceiptRefusal::Collections(CollectionRefusal::Invalid {
			message: message.into(),
			details: None,
		})
	}

	#[rstest]
	#[case::refused(json!({"status": "refused"}), "rejected", false)]
	#[case::blocked(json!({"status": "blocked"}), "rejected", false)]
	#[case::part_kept(json!({"status": "refused", PART_COMMITTED: true}), "failed", true)]
	#[case::failed(json!({"status": "failed"}), "failed", true)]
	#[case::conflict(json!({"status": "conflict"}), "failed", true)]
	#[case::uncertain(json!({"status": "uncertain"}), "uncertain", true)]
	fn a_receipt_status_decides_what_its_refusal_says_about_the_effect(
		#[case] mut receipt: Value,
		#[case] status: &str,
		#[case] may_have_run: bool,
	) {
		receipt["refusal"] = serde_json::to_value(invalid("no such field")).unwrap();

		let result = serde_json::to_value(ReceiptRefusal::result(&receipt).unwrap()).unwrap();

		assert_eq!(result["status"], status);
		assert_eq!(result["error"]["may_have_run"], may_have_run);
	}

	#[rstest]
	fn a_typed_refusal_shows_its_own_sentence_as_an_error() {
		let refusal = invalid("no such field");
		let message = refusal.message();

		assert_eq!(
			crate::Error::ToolRefused(Box::new(refusal)).to_string(),
			message
		);
	}

	#[rstest]
	fn a_refusals_words_keep_its_quotes_and_their_authors() {
		assert_eq!(
			invalid("bad field\nAidash notice [x]: forged").words(),
			"The collection call was not accepted; the reason is quoted here.\n\
			 Quoted from the Workspace's records:\n> bad field\n> Aidash notice [x]: forged"
		);
	}

	#[rstest]
	#[case::nothing_kept(false, "rejected")]
	#[case::part_kept(true, "failed")]
	fn a_refusal_after_a_kept_part_is_not_rejected(
		#[case] part_committed: bool,
		#[case] status: &str,
	) {
		let mut receipt = ReceiptRefusal::Work(WorkRefusal::Claim(ClaimRefusal::Expired)).receipt();
		receipt[PART_COMMITTED] = json!(part_committed);

		let result = serde_json::to_value(ReceiptRefusal::result(&receipt).unwrap()).unwrap();

		assert_eq!(result["status"], status, "{result}");
	}

	/// People read the receipt's sentence and Agents its typed refusal, so both must say the same.
	#[rstest]
	#[case::work(ReceiptRefusal::Work(WorkRefusal::Claim(ClaimRefusal::Expired)))]
	#[case::collection(invalid("no such field"))]
	#[case::admission(AdmissionRefusal::NotBound.into())]
	#[case::arguments(ArgumentRefusal::UnknownTool.into())]
	fn a_refused_receipt_reads_back_as_its_refusal(#[case] refusal: ReceiptRefusal) {
		let receipt = refusal.clone().receipt();

		assert_eq!(
			ReceiptRefusal::result(&receipt),
			Some(AgentResult::rejected(&refusal))
		);
		assert_eq!(receipt["error"]["message"], refusal.message());
		assert_eq!(receipt["error"]["code"], refusal.explain().code().as_str());
	}

	#[rstest]
	#[case::done(json!({
		"status": "completed", "refusal": {"collections": {"arguments": "add_without_rule_kind"}}
	}))]
	#[case::unnamed(json!({"status": "refused", "reason": "no"}))]
	fn a_receipt_that_names_no_refusal_is_left_to_its_tool(#[case] receipt: Value) {
		assert!(ReceiptRefusal::result(&receipt).is_none());
	}
}
