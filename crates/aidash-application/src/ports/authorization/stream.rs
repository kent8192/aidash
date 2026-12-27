//! Idle stream snapshots grant no right to emit; each frame retains a live lease.
use super::visibility::RunVerdicts;
use crate::Result;
use aidash_domain::{Event, policy::Resource};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;
pub struct AuthorityRecord {
	pub conducted: bool,
	pub revision: i64,
	pub document: Value,
	pub owner_subject: Option<String>,
	/// The Duty whose own Thread the selected Thread is, read with its owner.
	pub duty_id: Option<Uuid>,
	/// The selected Thread's Node policy resource from the same snapshot.
	pub node: Option<Resource>,
	pub mapping_id: Option<Uuid>,
	pub mapping_enabled: Option<bool>,
	pub issuer: Option<String>,
	pub last_valid_at: Option<DateTime<Utc>>,
	pub disabled_at: Option<DateTime<Utc>>,
}
#[async_trait]
pub trait StreamAuthorityStore: Send + Sync {
	fn tenant(&self) -> &str;
	fn subject(&self) -> &str;
	fn node_id(&self) -> &str;
	/// Whether `issuer` reports Account Status, so its identities expire
	/// without a fresh status check.
	fn reports_status(&self, issuer: &str) -> bool;
	fn now(&self) -> DateTime<Utc>;
	/// One unlocked MVCC snapshot; credential expiry remains evaluated by PostgreSQL.
	async fn current(
		&self,
		outside: &mut crate::OutsideTx,
		thread: Option<Uuid>,
	) -> Result<Option<AuthorityRecord>>;
}
#[async_trait]
pub trait StreamSession: Send + super::visibility::RowOutcome {
	async fn event_threads(&mut self, thread: Option<Uuid>) -> Result<Vec<Uuid>>;
	async fn require_thread(&mut self, thread: Uuid, action: &str) -> Result<()>;
	async fn visible(&mut self, action: &str) -> Result<Vec<Uuid>>;
	async fn allowed(&mut self, thread: Uuid, action: &str) -> Result<bool>;
	async fn stream_rows(
		&mut self,
		after: i64,
		thread: Option<Uuid>,
		visible: &[Uuid],
	) -> Result<Vec<Event>>;
	async fn read_rows(
		&mut self,
		cursor: i64,
		thread: Option<Uuid>,
		visible: &[Uuid],
		page_size: usize,
	) -> Result<Vec<Event>>;
	/// Event disclosure within one scan; `runs` holds the scan's Run verdicts.
	async fn event_visible(&mut self, event: &Event, runs: &mut RunVerdicts) -> Result<bool>;
}
