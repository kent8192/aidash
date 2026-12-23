//! Scratch Space request payloads.
use aidash_domain::{
	nodes::NodeName,
	scratch::{HostAllowlist, ScratchCeilings, ScratchSettings, ScratchSettingsRefusal},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScratchCreate {
	pub node: NodeName,
	pub name: String,
	#[serde(default)]
	pub settings: Option<ScratchSettings>,
}
#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScratchMember {
	pub subject: String,
}
#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScratchSettingsUpdate {
	pub revision: i64,
	pub settings: ScratchSettings,
}
#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScratchClear {
	/// Omit to list the affected Tasks. Confirm by submitting that exact list.
	pub confirmed_tasks: Option<Vec<uuid::Uuid>>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct ScratchClearResult {
	pub sent: bool,
	pub running_tasks: Vec<uuid::Uuid>,
}

/// Deleting a named space whose Threads have running Tasks names those
/// Tasks, as `running_tasks` of its Thread list shows them (#724).
#[derive(Deserialize, Serialize, JsonSchema)]
pub(crate) struct ScratchDeleteQuery {
	/// Comma-separated Task ids, in the order `running_tasks` lists them.
	#[serde(default)]
	pub confirmed_tasks: Option<String>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
pub(crate) struct ScratchThreadsQuery {
	/// The `next_cursor` of the previous page.
	#[serde(default)]
	pub before: Option<i64>,
}

/// The Duty a Card belongs to.
#[derive(Serialize, JsonSchema)]
pub(crate) struct ScratchCardDuty {
	pub id: Uuid,
	pub title: String,
}

/// A Card that works in the Scratch Space.
#[derive(Serialize, JsonSchema)]
pub(crate) struct ScratchThreadCard {
	#[serde(flatten)]
	pub card: aidash_domain::threads::kanban::Card,
	pub duty: Option<ScratchCardDuty>,
}

/// The Cards that work in a named Scratch Space and that the caller may read,
/// newest first. Every Thread of a Node may use its default space, so for the
/// default space the list is empty and `node_default` is set: the Node's
/// Kanban is that list.
#[derive(Serialize, JsonSchema)]
pub(crate) struct ScratchThreads {
	pub node_default: bool,
	pub cards: Vec<ScratchThreadCard>,
	pub next_cursor: Option<i64>,
	/// The Cards the caller may read in the space, across every page, so a
	/// confirmation can say how many follow the five it lists (#724). Only the
	/// first page (no `before`) counts them; later pages carry 0.
	pub total: i64,
	/// Running Tasks in Threads the caller may read. Only the first page (no
	/// `before`) lists them; later pages carry none.
	pub running_tasks: Vec<Uuid>,
}

/// One page of the Duties whose Tasks work in a named Scratch Space (#1377).
#[derive(Deserialize, Serialize, JsonSchema)]
pub(crate) struct ScratchDutiesQuery {
	/// The `next_cursor` of the previous page.
	#[serde(default)]
	pub after: Option<Uuid>,
}

/// The Duties that name a Scratch Space and that the caller may see, by
/// title, 50 a page. Deleting the space stops them (#1377).
#[derive(Serialize, JsonSchema)]
pub(crate) struct ScratchDuties {
	pub duties: Vec<ScratchCardDuty>,
	pub next_cursor: Option<Uuid>,
	/// Every Duty the caller may see that names the space, across pages.
	pub total: i64,
}

#[derive(Deserialize, Serialize, JsonSchema)]
pub(crate) struct ScratchList {
	pub node: NodeName,
}

#[derive(Deserialize, Serialize, JsonSchema)]
pub(crate) struct ChangePage {
	pub generation: i64,
	#[serde(default)]
	pub offset: u64,
	/// Only rows attributed to this Run.
	#[serde(default)]
	pub run: Option<Uuid>,
	#[serde(default)]
	pub limit: Option<u32>,
}

/// One Run named in a System Change record.
#[derive(Serialize, JsonSchema)]
pub(crate) struct SystemChangeRun {
	pub id: Uuid,
	/// The Task title, or the Agent and version when the Task has no title.
	pub name: Option<String>,
}

/// One parsed System Change record, in log order.
#[derive(Serialize, JsonSchema)]
pub(crate) struct SystemChangeRow {
	pub time: f64,
	pub runs: Vec<SystemChangeRun>,
	pub operations: Vec<String>,
	pub ambiguous: bool,
	pub gap: bool,
	pub added: Vec<String>,
	pub modified: Vec<String>,
	pub removed: Vec<String>,
}

/// A stable page of System Change records. `next_offset` is a byte cursor into
/// the append-only log, so appended records never shift an earlier page.
#[derive(Serialize, JsonSchema)]
pub(crate) struct SystemChangesPage {
	pub rows: Vec<SystemChangeRow>,
	pub next_offset: u64,
	pub eof: bool,
}

#[derive(Deserialize, Serialize, JsonSchema)]
pub(crate) struct ScratchLimits {
	pub ceilings: ScratchCeilings,
	pub tenant_hosts: HostAllowlist,
	/// The largest volume the cluster can still provision for a Task Layer,
	/// when its storage driver publishes it (#1384 decision 12). The Space's
	/// capacity cannot be used beyond it.
	#[serde(default)]
	pub cluster_free_bytes: Option<u64>,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ScratchSettingsErrorCode {
	ScratchSettingsInvalid,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct ScratchSettingsError<'a> {
	error: &'a str,
	code: ScratchSettingsErrorCode,
	details: &'a ScratchSettingsRefusal,
}

impl<'a> ScratchSettingsError<'a> {
	pub(crate) fn new(error: &'a str, details: &'a ScratchSettingsRefusal) -> Self {
		Self {
			error,
			code: ScratchSettingsErrorCode::ScratchSettingsInvalid,
			details,
		}
	}
}

/// Whether one External service on a Scratch Space is usable now (#738).
#[derive(Serialize, JsonSchema)]
pub(crate) struct ExternalServiceStatus {
	pub id: String,
	pub usable: bool,
	/// Reason for an unusable service. Values are `not_found`, `not_approved`, `approval_limited`, and `limits_exceeded`.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub reason: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct ScratchView {
	#[serde(flatten)]
	space: aidash_domain::scratch::ScratchSpace,
	/// One entry per External service in the settings, in the settings' order.
	external_service_status: Vec<ExternalServiceStatus>,
}

impl ScratchView {
	pub(crate) fn new(
		space: aidash_domain::scratch::ScratchSpace,
		services: Vec<crate::apps::workspaces::repositories::scratch::ServiceState>,
	) -> Self {
		let external_service_status = services
			.into_iter()
			.map(|state| ExternalServiceStatus {
				id: state.id,
				usable: state.usable,
				reason: state.reason.map(str::to_owned),
			})
			.collect();
		Self {
			space,
			external_service_status,
		}
	}
}

#[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub(crate) struct AllocationQuery {
	pub(crate) generation: i64,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SystemReset {
	pub generation: i64,
	pub pod_uid: Uuid,
}

#[cfg(test)]
mod tests {
	use super::*;
	use chrono::Utc;

	#[test]
	fn scratch_view_reports_space_scope() {
		let now = Utc::now();
		let space = aidash_domain::scratch::ScratchSpace {
			is_default: true,
			id: uuid::Uuid::new_v4(),
			node: aidash_domain::nodes::NodeName::derived("scratch"),
			name: "Node Scratch Space".into(),
			creator: "alice".into(),
			members: Default::default(),
			state: aidash_domain::scratch::ScratchState::Active,
			revision: 0,
			wipe_generation: 0,
			wipe_completed_generation: 0,
			settings: ScratchSettings::default(),
			created_at: now,
			last_used_at: now,
		};
		let value = serde_json::to_value(ScratchView::new(space, Vec::new())).unwrap();
		assert_eq!(value["is_default"], true);
		assert_eq!(value["name"], "Node Scratch Space");
		assert_eq!(value["external_service_status"], serde_json::json!([]));
		let schema = serde_json::to_value(crate::config::openapi::openapi().unwrap()).unwrap();
		assert_eq!(
			schema["components"]["schemas"]["ScratchView"]["properties"]["is_default"]["type"],
			"boolean"
		);
	}
}
