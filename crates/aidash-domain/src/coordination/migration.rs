//! Why a team migration was refused before it took effect.
use super::Refusal;
use crate::agent_result::{Explain, Explanation, Quote, QuoteAuthor, SameCall};
use crate::tool::ReceiptRefusal;
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// `words` are kept as a quote of the Node's own code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationRefusal {
	TooLarge,
	Unreadable { words: String },
	WithoutTopology,
	PlanRejected { words: String },
	NoSingleSuccessor { words: String },
	NeedsConfirmation { words: String },
	SelectHolderUnresolved,
	SelectHolderUnresolvedInPlan,
	EvidenceReused,
	NoLocalHolder { words: String },
	HolderNotStarted { words: String },
	HolderBusy { words: String },
	PinnedAgent { words: String },
	GrantPending { words: String },
	NodeStopPending { words: String },
	NoExplicitWork,
	StopNotConfirmed,
	TwoDelegationsOneNode,
	NodeStopsUnsettled,
	CoordinationAborted { words: String },
	ExplicitMigrationRequired,
	LocalStopOrBudget,
	NoRunningTeam { task: Uuid },
	TaskStopping { task: Uuid },
	MappingsNotPreserved,
	FreshWithMappings,
	PlanInvalid,
	SourcesOrHolder,
}

impl Explain for MigrationRefusal {
	fn explain(&self) -> Explanation {
		let plain = |code, message, same_call| Explanation::new(code, message, same_call);
		let quoting = |code, message, same_call, words: &str| {
			Explanation::new(code, message, same_call).quoting(Quote::new(QuoteAuthor::Node, words))
		};
		use SameCall::{FailsAgain, MaySucceed, Unknown};
		match self {
			Self::TooLarge => plain(
				agent_code!("migration_too_large"),
				statement!("The migration exceeds 256 KiB."),
				FailsAgain,
			),
			Self::Unreadable { words } => quoting(
				agent_code!("migration_unreadable"),
				statement!("The migration does not have its form; the decoder is quoted here."),
				FailsAgain,
				words,
			),
			Self::WithoutTopology => plain(
				agent_code!("migration_needs_topology"),
				statement!("No initial Topology is applied, so there is nothing to migrate."),
				FailsAgain,
			),
			Self::PlanRejected { words } => quoting(
				agent_code!("migration_plan_rejected"),
				statement!(
					"The team did not accept the migration plan; the reason is quoted here."
				),
				FailsAgain,
				words,
			),
			Self::NoSingleSuccessor { words } => quoting(
				agent_code!("migration_question_without_successor"),
				statement!(
					"A pending human question of the holder quoted here has more than one successor."
				),
				FailsAgain,
				words,
			),
			Self::NeedsConfirmation { words } => quoting(
				agent_code!("migration_needs_confirmation"),
				statement!(
					"This change requires a confirmation of the exact plan in Graph View. The reason is quoted here."
				),
				MaySucceed,
				words,
			),
			Self::SelectHolderUnresolved => plain(
				agent_code!("migration_select_holder_unresolved"),
				statement!("The plan names select_holder. topology_check resolves it to work IDs."),
				FailsAgain,
			),
			Self::SelectHolderUnresolvedInPlan => plain(
				agent_code!("plan_migration_select_holder_unresolved"),
				statement!("The plan names select_holder. task_plan_read resolves it to work IDs."),
				FailsAgain,
			),
			Self::EvidenceReused => plain(
				agent_code!("migration_evidence_reused"),
				statement!("The same reorganization already used the same evidence."),
				FailsAgain,
			),
			Self::NoLocalHolder { words } => quoting(
				agent_code!("migration_no_local_holder"),
				statement!("The holder quoted here has no local member."),
				FailsAgain,
				words,
			),
			Self::HolderNotStarted { words } => quoting(
				agent_code!("migration_holder_not_started"),
				statement!("The holder quoted here has not started."),
				MaySucceed,
				words,
			),
			Self::HolderBusy { words } => quoting(
				agent_code!("migration_holder_busy"),
				statement!(
					"The holder's active operation or stop has not settled; the holder is quoted here."
				),
				MaySucceed,
				words,
			),
			Self::PinnedAgent { words } => quoting(
				agent_code!("migration_participant_pins_agent"),
				statement!(
					"The participant quoted here pins an explicit agent instead of a Conductor Sub-Card Node."
				),
				FailsAgain,
				words,
			),
			Self::GrantPending { words } => quoting(
				agent_code!("migration_delegated_grant_pending"),
				statement!(
					"The delegated grant of the participant quoted here does not exist yet."
				),
				MaySucceed,
				words,
			),
			Self::NodeStopPending { words } => quoting(
				agent_code!("migration_node_stop_pending"),
				statement!(
					"A delegated Node stop has not settled; the participant is quoted here."
				),
				MaySucceed,
				words,
			),
			Self::NoExplicitWork => plain(
				agent_code!("migration_without_work_ids"),
				statement!(
					"A migration that coordinates delegated work names its work IDs explicitly."
				),
				FailsAgain,
			),
			Self::StopNotConfirmed => plain(
				agent_code!("migration_stop_not_confirmed"),
				statement!(
					"This exact migration is not confirmed, so delegated work is not stopped."
				),
				MaySucceed,
			),
			Self::TwoDelegationsOneNode => plain(
				agent_code!("migration_two_delegations_one_node"),
				statement!("One migration can affect only one delegation per remote Node."),
				FailsAgain,
			),
			Self::NodeStopsUnsettled => plain(
				agent_code!("migration_node_stops_unsettled"),
				statement!("Delegated Node stops have not settled."),
				MaySucceed,
			),
			Self::CoordinationAborted { words } => quoting(
				agent_code!("migration_coordination_aborted"),
				statement!("The Nodes did not commit the migration; the reason is quoted here."),
				Unknown,
				words,
			),
			Self::ExplicitMigrationRequired => plain(
				agent_code!("migration_required_for_delegated_work"),
				statement!("Delegated work moves only with an explicit migration."),
				FailsAgain,
			),
			Self::LocalStopOrBudget => plain(
				agent_code!("migration_local_stop_or_budget"),
				statement!("A local stop or budget prevents coordination."),
				MaySucceed,
			),
			Self::NoRunningTeam { task } => plain(
				agent_code!("migration_task_has_no_team"),
				statement!("Task {task} has no running team to migrate.", task = *task),
				FailsAgain,
			),
			Self::TaskStopping { task } => plain(
				agent_code!("migration_task_stopping"),
				statement!(
					"Task {task} is stopping or stopped and cannot migrate work.",
					task = *task
				),
				FailsAgain,
			),
			Self::MappingsNotPreserved => plain(
				agent_code!("migration_mappings_not_preserved"),
				statement!(
					"The person's explicit migration mappings are not the ones the call names."
				),
				FailsAgain,
			),
			Self::FreshWithMappings => plain(
				agent_code!("migration_fresh_replaces_mappings"),
				statement!("from: fresh would replace the person's explicit migration mappings."),
				FailsAgain,
			),
			Self::PlanInvalid => plain(
				agent_code!("migration_plan_invalid"),
				statement!("The migration plan is not valid."),
				FailsAgain,
			),
			Self::SourcesOrHolder => plain(
				agent_code!("migration_sources_and_select_holder"),
				statement!("A mapping specifies either sources or select_holder."),
				FailsAgain,
			),
		}
	}
}

impl MigrationRefusal {
	pub fn refused(self) -> Box<ReceiptRefusal> {
		Refusal::Migration(self).refused()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	#[case::too_large(
		MigrationRefusal::TooLarge,
		"migration_too_large",
		"The migration exceeds 256 KiB."
	)]
	#[case::unreadable(
		MigrationRefusal::Unreadable { words: "w".into() },
		"migration_unreadable",
		"The migration does not have its form; the decoder is quoted here."
	)]
	#[case::without_topology(
		MigrationRefusal::WithoutTopology,
		"migration_needs_topology",
		"No initial Topology is applied, so there is nothing to migrate."
	)]
	#[case::plan_rejected(
		MigrationRefusal::PlanRejected { words: "w".into() },
		"migration_plan_rejected",
		"The team did not accept the migration plan; the reason is quoted here."
	)]
	#[case::no_single_successor(
		MigrationRefusal::NoSingleSuccessor { words: "w".into() },
		"migration_question_without_successor",
		"A pending human question of the holder quoted here has more than one successor."
	)]
	#[case::needs_confirmation(
		MigrationRefusal::NeedsConfirmation { words: "w".into() },
		"migration_needs_confirmation",
		"This change requires a confirmation of the exact plan in Graph View. The reason is quoted here."
	)]
	#[case::select_holder_unresolved(
		MigrationRefusal::SelectHolderUnresolved,
		"migration_select_holder_unresolved",
		"The plan names select_holder. topology_check resolves it to work IDs."
	)]
	#[case::select_holder_unresolved_in_plan(
		MigrationRefusal::SelectHolderUnresolvedInPlan,
		"plan_migration_select_holder_unresolved",
		"The plan names select_holder. task_plan_read resolves it to work IDs."
	)]
	#[case::evidence_reused(
		MigrationRefusal::EvidenceReused,
		"migration_evidence_reused",
		"The same reorganization already used the same evidence."
	)]
	#[case::no_local_holder(
		MigrationRefusal::NoLocalHolder { words: "w".into() },
		"migration_no_local_holder",
		"The holder quoted here has no local member."
	)]
	#[case::holder_not_started(
		MigrationRefusal::HolderNotStarted { words: "w".into() },
		"migration_holder_not_started",
		"The holder quoted here has not started."
	)]
	#[case::holder_busy(
		MigrationRefusal::HolderBusy { words: "w".into() },
		"migration_holder_busy",
		"The holder's active operation or stop has not settled; the holder is quoted here."
	)]
	#[case::pinned_agent(
		MigrationRefusal::PinnedAgent { words: "w".into() },
		"migration_participant_pins_agent",
		"The participant quoted here pins an explicit agent instead of a Conductor Sub-Card Node."
	)]
	#[case::grant_pending(
		MigrationRefusal::GrantPending { words: "w".into() },
		"migration_delegated_grant_pending",
		"The delegated grant of the participant quoted here does not exist yet."
	)]
	#[case::node_stop_pending(
		MigrationRefusal::NodeStopPending { words: "w".into() },
		"migration_node_stop_pending",
		"A delegated Node stop has not settled; the participant is quoted here."
	)]
	#[case::no_explicit_work(
		MigrationRefusal::NoExplicitWork,
		"migration_without_work_ids",
		"A migration that coordinates delegated work names its work IDs explicitly."
	)]
	#[case::stop_not_confirmed(
		MigrationRefusal::StopNotConfirmed,
		"migration_stop_not_confirmed",
		"This exact migration is not confirmed, so delegated work is not stopped."
	)]
	#[case::two_delegations_one_node(
		MigrationRefusal::TwoDelegationsOneNode,
		"migration_two_delegations_one_node",
		"One migration can affect only one delegation per remote Node."
	)]
	#[case::node_stops_unsettled(
		MigrationRefusal::NodeStopsUnsettled,
		"migration_node_stops_unsettled",
		"Delegated Node stops have not settled."
	)]
	#[case::coordination_aborted(
		MigrationRefusal::CoordinationAborted { words: "w".into() },
		"migration_coordination_aborted",
		"The Nodes did not commit the migration; the reason is quoted here."
	)]
	#[case::explicit_migration_required(
		MigrationRefusal::ExplicitMigrationRequired,
		"migration_required_for_delegated_work",
		"Delegated work moves only with an explicit migration."
	)]
	#[case::local_stop_or_budget(
		MigrationRefusal::LocalStopOrBudget,
		"migration_local_stop_or_budget",
		"A local stop or budget prevents coordination."
	)]
	#[case::no_running_team(
		MigrationRefusal::NoRunningTeam { task: Uuid::nil() },
		"migration_task_has_no_team",
		"Task 00000000-0000-0000-0000-000000000000 has no running team to migrate."
	)]
	#[case::task_stopping(
		MigrationRefusal::TaskStopping { task: Uuid::nil() },
		"migration_task_stopping",
		"Task 00000000-0000-0000-0000-000000000000 is stopping or stopped and cannot migrate work."
	)]
	#[case::mappings_not_preserved(
		MigrationRefusal::MappingsNotPreserved,
		"migration_mappings_not_preserved",
		"The person's explicit migration mappings are not the ones the call names."
	)]
	#[case::fresh_with_mappings(
		MigrationRefusal::FreshWithMappings,
		"migration_fresh_replaces_mappings",
		"from: fresh would replace the person's explicit migration mappings."
	)]
	#[case::plan_invalid(
		MigrationRefusal::PlanInvalid,
		"migration_plan_invalid",
		"The migration plan is not valid."
	)]
	#[case::sources_or_holder(
		MigrationRefusal::SourcesOrHolder,
		"migration_sources_and_select_holder",
		"A mapping specifies either sources or select_holder."
	)]
	fn a_refusal_has_its_own_code_and_text(
		#[case] refusal: MigrationRefusal,
		#[case] code: &str,
		#[case] message: &str,
	) {
		let explanation = refusal.explain();

		assert_eq!(explanation.code().as_str(), code);
		assert_eq!(explanation.message().as_str(), message);
	}
}
