//! Usage settlement retains the same owned attempt and budget transaction.
use crate::Result;
use aidash_domain::generation::{
	remote::{Attempt, Purpose, ReservedCharge, Usage},
	requests::Request,
};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;

#[async_trait]
pub trait GenerationSettlementScope: Send {
	/// Insert idempotently and lock the attempt before any usage row operation.
	async fn lock_attempt(&mut self, attempt: Uuid, digest: &str) -> Result<Attempt>;
	/// Return matching rows sorted by request ID, holding update locks throughout.
	async fn reservations(&mut self, attempt: Uuid, digest: &str) -> Result<Vec<ReservedCharge>>;
	/// Keep token/call decrements and their nonnegative predicates in one CAS.
	async fn record_usage(
		&mut self,
		request: Uuid,
		tokens: i64,
		purpose: Purpose,
		release_call: bool,
	) -> Result<u64>;
	async fn request(&mut self, id: Uuid) -> Result<Request>;
	/// Retain the policy allocation CAS when terminal lifecycle released quota.
	async fn refund_policy(
		&mut self,
		job: &Request,
		purpose: Purpose,
		release_call: bool,
	) -> Result<u64>;
	async fn settle_reservation(
		&mut self,
		request: Uuid,
		attempt: Uuid,
		state: aidash_domain::generation::lifecycle::ReservationState,
		reported: Option<i64>,
	) -> Result<()>;
	async fn save_finalization(&mut self, attempt: Uuid, result: &Value) -> Result<()>;
}

#[async_trait]
pub trait GenerationSettlementRepository: Send + Sync {
	async fn finalize_all(
		&self,
		usage: &Usage,
		result: &aidash_domain::generation::remote::Finalization,
		digest: &str,
		decision: &aidash_domain::generation::remote::Settlement,
	) -> Result<()>;
}
