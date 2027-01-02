//! ADR 0256. One linear extension of the wait graph. A foreign key locks its
//! parent, so a parent comes before its children wherever the graph allows it.
//! Where two tables refer to each other, the one that a unit of work locks first
//! comes first: a Tenant before its members, a Task before its Goal revisions and
//! its candidates, an outside operation before the consents asked for it.
//!
//! Every table of `database::classification` is here, and so are the Enterprise
//! build's. Tables of the `runner` schema are locked by the Runner alone.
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
	// Who somebody is, before any Tenant is known.
	Identities = 100 => "identities",
	OidcExchanges = 110 => "oidc_exchanges",
	McpClientSessions = 115 => "mcp_client_sessions",
	McpProtocolSessions = 116 => "mcp_protocol_sessions",
	CredentialStoreKeys = 120 => "credential_store_keys",
	DeploymentDependencyPolicy = 125 => "deployment_dependency_policy",
	ImageWithdrawals = 126 => "image_withdrawals",
	PublicImageInspections = 127 => "public_image_inspections",
	// A Tenant, a Workspace of it, and who belongs to them.
	Tenants = 200 => "tenants",
	TenantBilling = 205 => "tenant_billing",
	Workspaces = 210 => "workspaces",
	WorkspaceBilling = 215 => "workspace_billing",
	TenantMembers = 220 => "tenant_members",
	WorkspaceMembers = 230 => "workspace_members",
	TenantInvitations = 240 => "tenant_invitations",
	// What the Workspaces of a Tenant share, and the talk that changes it.
	ConfiguratorSessions = 250 => "configurator_sessions",
	CredentialStoreResources = 255 => "credential_store_resources",
	CredentialStoreVersions = 260 => "credential_store_versions",
	PlanConnections = 265 => "plan_connections",
	ExternalAgentProfiles = 270 => "external_agent_profiles",
	TenantConnections = 275 => "tenant_connections",
	TenantModels = 280 => "tenant_models",
	TenantSkills = 285 => "tenant_skills",
	TenantScriptTools = 290 => "tenant_script_tools",
	TenantImages = 292 => "tenant_images",
	ConfiguratorModels = 295 => "configurator_models",
	TenantDependencyPolicies = 296 => "tenant_dependency_policies",
	TenantDependencyExceptions = 297 => "tenant_dependency_exceptions",
	WorkspaceImageApprovals = 298 => "workspace_image_approvals",
	PackageCacheEntries = 299 => "package_cache_entries",
	// A Duty and its events start Tasks.
	Duties = 300 => "duties",
	DutyAdvanceConsents = 310 => "duty_advance_consents",
	DutyEvents = 320 => "duty_events",
	// A Task and the Runs that work on it.
	Tasks = 400 => "tasks",
	TaskGoalRevisions = 410 => "task_goal_revisions",
	TaskRuns = 420 => "task_runs",
	ExecutionPods = 425 => "execution_pods",
	TaskSpecialists = 430 => "task_specialists",
	TaskHelpRequests = 440 => "task_help_requests",
	ScriptCalls = 450 => "script_calls",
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
	RunActivities = 640 => "run_activities",
	RunActivityContents = 642 => "run_activity_contents",
	RunPhaseTransitions = 644 => "run_phase_transitions",
	TaskStateEvents = 646 => "task_state_events",
	RunPackageEvents = 648 => "run_package_events",
	// What outlives a Task. A Run can save each of these while it holds its Task.
	TenantAgents = 700 => "tenant_agents",
	TenantPlugins = 710 => "tenant_plugins",
	DependencyEvidence = 712 => "dependency_evidence",
	TenantImageInspections = 714 => "tenant_image_inspections",
	TenantImageDecisions = 716 => "tenant_image_decisions",
	TenantInspectionUsage = 718 => "tenant_inspection_usage",
	PluginData = 720 => "plugin_data",
	Uploads = 730 => "uploads",
	WorkspaceFiles = 740 => "workspace_files",
	MemoryNotes = 750 => "memory_notes",
	Collections = 760 => "collections",
	CollectionRules = 770 => "collection_rules",
	CollectionRecords = 780 => "collection_records",
	CollectionRecordVersions = 790 => "collection_record_versions",
	CollectionUniqueValues = 800 => "collection_unique_values",
	// Tenant audit log is append-only and written after Registry/Workspace state changes (contracts.md #2).
	TenantAuditEvents = 890 => "tenant_audit_events",
	// The Configurator reports a change after making it.
	ConfiguratorMessages = 900 => "configurator_messages",
	AdvisoryStream = 1000 => "@stream 71003204",
}
