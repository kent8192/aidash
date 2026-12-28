//! Business models, authorization rules, and state invariants.
pub mod accounts;
pub mod agent_plugin;
pub mod agent_result;
pub mod app_api;
pub mod approval_rules;
pub mod apps;
pub mod browser;
pub mod budgets;
pub mod capacity;
pub mod catalog;
pub mod collections;
pub mod conductor_request;
pub mod conductor_wait;
pub mod context;
pub mod coordination;
pub mod data_protection;
pub mod decision;
pub mod deliverable;
pub mod deployment;
pub mod digest;
pub mod drive;
pub mod duties;
pub mod entities;
pub mod exposure;
pub mod external_agent;
pub mod forbidden;
pub mod goal;
pub mod human_requests;
pub mod identity;
pub mod intervention;
pub mod keyless;
pub mod lost_call;
pub mod media;
pub mod memory;
pub mod merge;
pub mod model;
pub mod model_call;
pub mod nodes;
pub mod oauth_connections;
pub mod offering;
pub mod outages;
pub mod plan_connections;
pub mod playbook;
pub mod policy;
pub mod preview;
pub mod projection;
pub mod provenance;
pub mod provider;
pub mod provider_credentials;
pub mod retry;
pub mod rotation;
pub mod run_input;
pub mod run_state;
pub mod safety_stop;
pub mod scratch;
pub mod site_signins;
pub mod subnodes;
pub mod unassigned;
pub mod uploads;

pub mod semantic;
pub mod setting_requests;
pub mod settlement;
pub mod tenancy;
pub mod tenant_secrets;
pub mod unconfirmed;

pub use entities::*;
pub use forbidden::ForbiddenReason;

/// An invariant rejected before any external effect is performed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
	#[error(transparent)]
	ScratchSettings(Box<scratch::ScratchSettingsRefusal>),
	#[error("{0}")]
	Invalid(String),
	#[error("{0}")]
	Conflict(String),
	/// Persisted state written by a build that knows more than this one. The Run is
	/// intact; a worker with the missing capability can load it.
	#[error("persisted state needs a newer worker: {0}")]
	UnsupportedState(String),
	/// A rule refused the operation. The message never names the reason.
	#[error("forbidden")]
	ForbiddenBecause(ForbiddenReason),
	/// The Agent definition's Exposure policy has been retired (`legacy@1` or omitted).
	#[error("{0}")]
	ExposureRetired(String),
	/// A rule refused a tool call before it had any effect, with the text an Agent reads
	/// (#2199). After an effect, a tool returns a receipt that names the refusal instead.
	#[error("{}", .0.message())]
	ToolRefused(Box<tool::ReceiptRefusal>),
}

impl Error {
	pub fn is_forbidden(&self) -> bool {
		self.forbidden_reason().is_some()
	}

	pub fn forbidden_reason(&self) -> Option<ForbiddenReason> {
		match self {
			Self::ForbiddenBecause(reason) => Some(*reason),
			_ => None,
		}
	}
}

pub type Result<T> = std::result::Result<T, Error>;

impl From<serde_json::Error> for Error {
	fn from(error: serde_json::Error) -> Self {
		Self::Invalid(error.to_string())
	}
}

pub mod registry;
pub mod research;
pub mod tool;

pub mod capabilities;
pub mod federation;

pub mod configuration;

pub mod threads;
pub mod topology;

pub mod marketplace;

pub mod generation;

pub mod harness_contract;

pub mod role_prompts;
pub mod standing_instructions;

pub mod invocation;

pub mod transactions;

pub mod activation;
pub mod card_settlement;

pub mod egress;

pub mod workload;

pub mod wait;
pub use wait::{
	BoundedWaitSeconds, HandoffOutcome, TeamActionOutcome, TeamWaitCause, ToolContinuation,
	ToolOutcome, WaitContinuation, WaitFilter, WaitReceipt, WorkReturnOutcome,
};
