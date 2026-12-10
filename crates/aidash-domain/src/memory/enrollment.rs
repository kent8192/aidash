//! User consent and pinned billing for system-managed memory Duties.
use crate::registry::EntityRef;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Route {
	ChatGptPlan,
	OpenRouter,
	DeploymentHosted,
}

/// A persisted choice of the two catalog entries and the intended billing route.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Selection {
	pub extraction_agent: EntityRef,
	pub consolidation_agent: EntityRef,
	pub route: Route,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub external_scopes: Vec<ExternalScope>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub historical_drive_versions: Vec<i64>,
}

/// One explicitly selected read-only Tool version over the Requester's own
/// OAuth Connection. An unselected Connection never supplies intake.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExternalScope {
	pub tool: EntityRef,
	pub connection: Uuid,
}

impl Ord for ExternalScope {
	fn cmp(&self, other: &Self) -> Ordering {
		(&self.tool.id, &self.tool.version, self.connection).cmp(&(
			&other.tool.id,
			&other.tool.version,
			other.connection,
		))
	}
}

impl PartialOrd for ExternalScope {
	fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
		Some(self.cmp(other))
	}
}

/// Concrete authority resolved from the Requester's selection by the host.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Payer {
	ChatGptPlan { connection: Uuid, identity: Uuid },
	OpenRouter { credential: Uuid },
	DeploymentHosted,
}

impl Payer {
	pub fn route(&self) -> Route {
		match self {
			Self::ChatGptPlan { .. } => Route::ChatGptPlan,
			Self::OpenRouter { .. } => Route::OpenRouter,
			Self::DeploymentHosted => Route::DeploymentHosted,
		}
	}
}
