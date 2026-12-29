//! ADR 0256. One linear extension of the wait graph. A foreign key locks its
//! parent, so a parent comes before its children wherever the graph allows it.
//! Where two tables refer to each other, the one that a unit of work locks first
//! comes first: a Task before its Goal revisions and its candidates, a Workspace
//! before its members, an outside operation before the consents asked for it.
//!
//! Every table of `database::classification` is here. Tables of the `runner`
//! schema are locked by the Runner alone.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Rank(pub u16);

macro_rules! resources {
    ($($variant:ident = $rank:literal => $name:literal,)*) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
        #[repr(u16)]
        pub enum LockResource { $($variant = $rank,)* }
        impl LockResource {
            #[cfg(test)]
            pub(super) const ALL: &'static [Self] = &[$(Self::$variant,)*];
            pub const fn rank(self) -> Rank {Rank(self as u16)}
            pub const fn name(self) -> &'static str {match self {$(Self::$variant => $name,)*}}
            pub fn from_table(table: &str) -> Option<Self> {
                match table {
                    $($name => Some(Self::$variant),)*
                    _ => None,
                }
            }
        }
    }
}

resources! {
	AdvisoryMigration = 10 => "@migration 71003203",
	// Who somebody is, before any Workspace is known.
	Identities = 100 => "identities",
	OidcExchanges = 110 => "oidc_exchanges",
	CredentialStoreKeys = 120 => "credential_store_keys",
	// A Workspace, its members and what it may reach.
	Workspaces = 200 => "workspaces",
	WorkspaceBilling = 205 => "workspace_billing",
	WorkspaceMembers = 210 => "workspace_members",
	WorkspaceInvitations = 220 => "workspace_invitations",
	CredentialStoreResources = 230 => "credential_store_resources",
	CredentialStoreVersions = 240 => "credential_store_versions",
	PlanConnections = 250 => "plan_connections",
	WorkspaceConnections = 260 => "workspace_connections",
	WorkspaceModels = 270 => "workspace_models",
	WorkspaceSkills = 280 => "workspace_skills",
	ScriptTools = 290 => "script_tools",
	// A Duty and its events start Tasks.
	Duties = 300 => "duties",
	DutyAdvanceConsents = 310 => "duty_advance_consents",
	DutyEvents = 320 => "duty_events",
	// A Task and the Runs that work on it.
	Tasks = 400 => "tasks",
	TaskGoalRevisions = 410 => "task_goal_revisions",
	TaskRuns = 420 => "task_runs",
	TaskHelpRequests = 430 => "task_help_requests",
	ScriptCalls = 440 => "script_calls",
	// What the Runs share.
	WorkClaims = 500 => "work_claims",
	WorkClaimRenewals = 510 => "work_claim_renewals",
	Messages = 520 => "messages",
	RunNotices = 530 => "run_notices",
	Artifacts = 540 => "artifacts",
	CompletionCandidates = 550 => "completion_candidates",
	JudgmentAttempts = 560 => "judgment_attempts",
	// What the Runs do outside, and what it costs.
	InferenceAttempts = 600 => "inference_attempts",
	ExternalOperations = 610 => "external_operations",
	ToolConsents = 620 => "tool_consents",
	EgressGrants = 630 => "egress_grants",
	// What outlives a Task. A Run can save each of these while it holds its Task.
	WorkspaceAgents = 700 => "workspace_agents",
	Plugins = 710 => "plugins",
	PluginData = 720 => "plugin_data",
	Uploads = 730 => "uploads",
	WorkspaceFiles = 740 => "workspace_files",
	MemoryNotes = 750 => "memory_notes",
	Collections = 760 => "collections",
	CollectionRules = 770 => "collection_rules",
	CollectionRecords = 780 => "collection_records",
	CollectionRecordVersions = 790 => "collection_record_versions",
	CollectionUniqueValues = 800 => "collection_unique_values",
}
