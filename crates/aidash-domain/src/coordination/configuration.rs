//! Why a Tenant Configurator call was not accepted.
use super::Refusal;
use crate::agent_result::{Explain, Explanation, Quote, QuoteAuthor, SameCall};
use crate::tool::ReceiptRefusal;
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};

/// `words` are kept as a quote of the Node's own code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfiguratorRefusal {
	SecretHostsChange,
	HttpMethodInvalid,
	ResponseNotJson { words: String },
	ResponseTooLarge,
	ApiRefused { words: String },
	DraftOrApprovalMissing,
	InstructionsNotText,
	SkillOrApprovalMissing,
	DraftWithoutId,
	AttachmentFieldMissing { words: String },
	AttachmentTooLarge,
	AttachmentNotBase64,
	UnknownConfigurationTool,
	ArgumentsNotObject,
	ArgumentMissing { words: String },
	ArgumentInvalid { words: String },
	DefinitionExpected { words: String },
	NodeUpdateUnknown,
	RegistrationOrMappingMissing,
	PolicyOrSettingsMissing,
	ConflictingSwitches { words: String },
	LevelBelowFloor { words: String },
	NodeListedTwice,
}

impl Explain for ConfiguratorRefusal {
	fn explain(&self) -> Explanation {
		let plain = |code, message| Explanation::new(code, message, SameCall::FailsAgain);
		let quoting = |code, message, words: &str| {
			plain(code, message).quoting(Quote::new(QuoteAuthor::Node, words))
		};
		match self {
			Self::SecretHostsChange => plain(
				agent_code!("secret_hosts_change"),
				statement!(
					"The Tenant Configurator cannot change a Tenant Secret's hosts. A person changes them."
				),
			),
			Self::HttpMethodInvalid => plain(
				agent_code!("http_method_invalid"),
				statement!("The HTTP method of the call is not valid."),
			),
			Self::ResponseNotJson { words } => quoting(
				agent_code!("response_not_json"),
				statement!("The API answered without JSON; the status and path are quoted here."),
				words,
			),
			Self::ResponseTooLarge => plain(
				agent_code!("response_too_large"),
				statement!("The API response exceeds 8 MiB."),
			),
			Self::ApiRefused { words } => Explanation::new(
				agent_code!("api_refused"),
				statement!("The API did not accept the request; its answer is quoted here."),
				SameCall::Unknown,
			)
			.quoting(Quote::new(QuoteAuthor::Node, words)),
			Self::DraftOrApprovalMissing => plain(
				agent_code!("draft_or_approval_missing"),
				statement!("The call has no agent draft or no Catalog Approval for it."),
			),
			Self::InstructionsNotText => plain(
				agent_code!("instructions_not_text"),
				statement!("The agent instructions are not text."),
			),
			Self::SkillOrApprovalMissing => plain(
				agent_code!("skill_or_approval_missing"),
				statement!("The call has no Skill definition or no Catalog Approval for it."),
			),
			Self::DraftWithoutId => plain(
				agent_code!("draft_without_id"),
				statement!("The saved draft has no id."),
			),
			Self::AttachmentFieldMissing { words } => quoting(
				agent_code!("attachment_field_missing"),
				statement!("The call lacks an attachment field, which is quoted here."),
				words,
			),
			Self::AttachmentTooLarge => plain(
				agent_code!("attachment_too_large"),
				statement!("The attachment exceeds 8 MiB."),
			),
			Self::AttachmentNotBase64 => plain(
				agent_code!("attachment_not_base64"),
				statement!("The attachment data is not valid base64."),
			),
			Self::UnknownConfigurationTool => plain(
				agent_code!("unknown_configuration_tool"),
				statement!("The configuration tool is not known."),
			),
			Self::ArgumentsNotObject => plain(
				agent_code!("arguments_not_object"),
				statement!("The arguments, or the body, are not a JSON object."),
			),
			Self::ArgumentMissing { words } => quoting(
				agent_code!("argument_missing"),
				statement!("The call lacks an argument, which is quoted here."),
				words,
			),
			Self::ArgumentInvalid { words } => quoting(
				agent_code!("argument_invalid"),
				statement!("An argument of the call is not valid; it is quoted here."),
				words,
			),
			Self::DefinitionExpected { words } => quoting(
				agent_code!("definition_expected"),
				statement!("The call needs a definition of the kind quoted here."),
				words,
			),
			Self::NodeUpdateUnknown => plain(
				agent_code!("node_update_unknown"),
				statement!("The Node update action is not known."),
			),
			Self::RegistrationOrMappingMissing => plain(
				agent_code!("registration_or_mapping_missing"),
				statement!("The call has neither a registration nor a peer mapping."),
			),
			Self::PolicyOrSettingsMissing => plain(
				agent_code!("policy_or_settings_missing"),
				statement!(
					"The call takes either a policy document or individual settings, not both."
				),
			),
			Self::ConflictingSwitches { words } => quoting(
				agent_code!("conflicting_switches"),
				statement!(
					"The allow and forbid switches of the setting quoted here contradict each other."
				),
				words,
			),
			Self::LevelBelowFloor { words } => quoting(
				agent_code!("level_below_floor"),
				statement!(
					"The Data Protection Level is below the Deployment floor; both are quoted here."
				),
				words,
			),
			Self::NodeListedTwice => plain(
				agent_code!("node_listed_twice"),
				statement!("expected_node_revisions names the same Node more than once."),
			),
		}
	}
}

impl ConfiguratorRefusal {
	#[must_use]
	pub fn refused(self) -> Box<ReceiptRefusal> {
		Refusal::Configurator(self).refused()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	#[case::secret_hosts_change(
		ConfiguratorRefusal::SecretHostsChange,
		"secret_hosts_change",
		"The Tenant Configurator cannot change a Tenant Secret's hosts. A person changes them."
	)]
	#[case::http_method_invalid(
		ConfiguratorRefusal::HttpMethodInvalid,
		"http_method_invalid",
		"The HTTP method of the call is not valid."
	)]
	#[case::response_not_json(ConfiguratorRefusal::ResponseNotJson { words: "w".into() }, "response_not_json", "The API answered without JSON; the status and path are quoted here.")]
	#[case::response_too_large(
		ConfiguratorRefusal::ResponseTooLarge,
		"response_too_large",
		"The API response exceeds 8 MiB."
	)]
	#[case::api_refused(ConfiguratorRefusal::ApiRefused { words: "w".into() }, "api_refused", "The API did not accept the request; its answer is quoted here.")]
	#[case::draft_or_approval_missing(
		ConfiguratorRefusal::DraftOrApprovalMissing,
		"draft_or_approval_missing",
		"The call has no agent draft or no Catalog Approval for it."
	)]
	#[case::instructions_not_text(
		ConfiguratorRefusal::InstructionsNotText,
		"instructions_not_text",
		"The agent instructions are not text."
	)]
	#[case::skill_or_approval_missing(
		ConfiguratorRefusal::SkillOrApprovalMissing,
		"skill_or_approval_missing",
		"The call has no Skill definition or no Catalog Approval for it."
	)]
	#[case::draft_without_id(
		ConfiguratorRefusal::DraftWithoutId,
		"draft_without_id",
		"The saved draft has no id."
	)]
	#[case::attachment_field_missing(ConfiguratorRefusal::AttachmentFieldMissing { words: "w".into() }, "attachment_field_missing", "The call lacks an attachment field, which is quoted here.")]
	#[case::attachment_too_large(
		ConfiguratorRefusal::AttachmentTooLarge,
		"attachment_too_large",
		"The attachment exceeds 8 MiB."
	)]
	#[case::attachment_not_base64(
		ConfiguratorRefusal::AttachmentNotBase64,
		"attachment_not_base64",
		"The attachment data is not valid base64."
	)]
	#[case::unknown_configuration_tool(
		ConfiguratorRefusal::UnknownConfigurationTool,
		"unknown_configuration_tool",
		"The configuration tool is not known."
	)]
	#[case::arguments_not_object(
		ConfiguratorRefusal::ArgumentsNotObject,
		"arguments_not_object",
		"The arguments, or the body, are not a JSON object."
	)]
	#[case::argument_missing(ConfiguratorRefusal::ArgumentMissing { words: "w".into() }, "argument_missing", "The call lacks an argument, which is quoted here.")]
	#[case::argument_invalid(ConfiguratorRefusal::ArgumentInvalid { words: "w".into() }, "argument_invalid", "An argument of the call is not valid; it is quoted here.")]
	#[case::definition_expected(ConfiguratorRefusal::DefinitionExpected { words: "w".into() }, "definition_expected", "The call needs a definition of the kind quoted here.")]
	#[case::node_update_unknown(
		ConfiguratorRefusal::NodeUpdateUnknown,
		"node_update_unknown",
		"The Node update action is not known."
	)]
	#[case::registration_or_mapping_missing(
		ConfiguratorRefusal::RegistrationOrMappingMissing,
		"registration_or_mapping_missing",
		"The call has neither a registration nor a peer mapping."
	)]
	#[case::policy_or_settings_missing(
		ConfiguratorRefusal::PolicyOrSettingsMissing,
		"policy_or_settings_missing",
		"The call takes either a policy document or individual settings, not both."
	)]
	#[case::conflicting_switches(ConfiguratorRefusal::ConflictingSwitches { words: "w".into() }, "conflicting_switches", "The allow and forbid switches of the setting quoted here contradict each other.")]
	#[case::level_below_floor(ConfiguratorRefusal::LevelBelowFloor { words: "w".into() }, "level_below_floor", "The Data Protection Level is below the Deployment floor; both are quoted here.")]
	#[case::node_listed_twice(
		ConfiguratorRefusal::NodeListedTwice,
		"node_listed_twice",
		"expected_node_revisions names the same Node more than once."
	)]
	fn a_refusal_has_its_own_code_and_text(
		#[case] refusal: ConfiguratorRefusal,
		#[case] code: &str,
		#[case] text: &str,
	) {
		let explanation = refusal.explain();

		assert_eq!(explanation.code().as_str(), code);
		assert_eq!(explanation.message().as_str(), text);
	}
}
