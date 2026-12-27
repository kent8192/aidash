//! Every authority scope owns its transaction until durable admission or publication finishes.
use crate::{OutsideTx, Result};
use aidash_domain::capabilities::records::Record;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;
pub struct FetchPolicy {
	pub origins: Vec<String>,
	pub output_bytes: u64,
}
#[async_trait]
pub trait OutboundTransport: Send + Sync {
	async fn fetch(
		&self,
		outside: &mut OutsideTx,
		url: &str,
		targets: &Value,
		policy: &FetchPolicy,
	) -> Result<(u16, Vec<u8>, String)>;
}
#[async_trait]
pub trait OutboundRepository: Send + Sync {
	fn fetch_policy(&self) -> FetchPolicy;
	async fn active_operations(&self, outside: &mut crate::OutsideTx) -> Result<Vec<Uuid>>;
	async fn snapshot(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<Record>;
	async fn check_withdrawn(&self, outside: &mut OutsideTx, record: &Record) -> Result<()>;
	async fn admit_attempt(
		&self,
		outside: &mut OutsideTx,
		snapshot: &Record,
		now: DateTime<Utc>,
		deadline: DateTime<Utc>,
	) -> Result<Option<Record>>;
	async fn complete_attempt(
		&self,
		outside: &mut OutsideTx,
		record: &Record,
		status: u16,
		bytes: &[u8],
		final_url: &str,
	) -> Result<()>;
	async fn fail(&self, outside: &mut crate::OutsideTx, id: Uuid, message: &str) -> Result<()>;
}
