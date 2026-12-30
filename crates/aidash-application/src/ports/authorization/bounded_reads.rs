//! Bounded, policy-filtered Run and Human Request reads within one transaction.
use super::visibility::RowOutcome;
use crate::Result;
use aidash_domain::{HumanRequest, RunInspection, RunMetadata, policy::Resource};
use async_trait::async_trait;
use uuid::Uuid;

#[derive(Clone, Copy, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HumanState {
	#[default]
	Pending,
	Answered,
	All,
}

#[async_trait]
pub trait Scope: Send + RowOutcome {
	async fn require_thread(&mut self, id: Uuid) -> Result<()>;
	async fn thread_runs(
		&mut self,
		id: Uuid,
		live: bool,
		cursor: Option<Uuid>,
	) -> Result<Vec<RunMetadata>>;
	async fn require_task(&mut self, id: Uuid) -> Result<()>;
	async fn require_run(&mut self, id: Uuid) -> Result<RunInspection>;
	async fn visible_run(&mut self, id: Uuid) -> Result<Option<RunInspection>>;
	async fn runs(&mut self, task: Uuid, cursor: Option<Uuid>) -> Result<Vec<RunMetadata>>;
	async fn humans(
		&mut self,
		run: Option<Uuid>,
		state: HumanState,
		cursor: Option<Uuid>,
	) -> Result<Vec<HumanRequest>>;
	/// A person may receive a question published on a readable Card while its
	/// originating worker runs in a private team Thread.
	async fn addressed_to_reader(&mut self, _request: Uuid) -> Result<bool> {
		Ok(false)
	}
	async fn thread_allowed(&mut self, id: Uuid) -> Result<bool>;
	async fn human_resource(&mut self, request: &HumanRequest) -> Result<Resource>;
	async fn decide(&mut self, resource: &Resource, action: &str) -> Result<bool>;
}
