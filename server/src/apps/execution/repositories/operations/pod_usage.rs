//! Trusted runner housekeeping outlives Run authority and all Tenant-owned rows.
use super::reconciliation::Repository;
use aidash_application::{
	Error, Result,
	ports::capabilities::{
		pod_usage::{AllocationPage, AllocationReceipt, PodUsageRepository},
		processing::OperationProcessingRepository,
	},
	usage::PodTime,
};
use async_trait::async_trait;
use uuid::Uuid;

use aidash_application::ports::capabilities::execution_pod::control::ReceiptPage as Page;
#[async_trait]
impl PodUsageRepository for Repository<'_> {
	async fn pending_allocations(
		&self,
		outside: &mut aidash_application::OutsideTx,
		after: Option<Uuid>,
	) -> Result<AllocationPage> {
		let health = self
			.runner_request(outside, "GET", "/v1/health", None)
			.await?;
		let page = self
			.runner_request(
				outside,
				"GET",
				&format!(
					"/v1/allocations/receipts?limit=16&after={}",
					after.map(|id| id.to_string()).unwrap_or_default()
				),
				None,
			)
			.await?;
		let page: Page = serde_json::from_value(page)?;
		if health["instance"].as_str() != Some(page.instance.to_string().as_str()) {
			return Err(Error::upstream(
				aidash_application::upstream::Service::Runner,
				"read allocation journal",
				"allocation journal identity unavailable",
			));
		}
		crate::apps::execution::models::runner_allocation_journal::confirm(
			outside,
			&self.store.pool,
			&self.store.deployment,
			page.instance,
		)
		.await
		.map_err(Error::from)?;
		let next_after = if page.next_after.is_empty() {
			None
		} else {
			Some(Uuid::parse_str(&page.next_after).map_err(|_| {
				Error::upstream(
					aidash_application::upstream::Service::Runner,
					"read allocation journal",
					"invalid allocation cursor",
				)
			})?)
		};
		Ok(AllocationPage {
			instance: page.instance,
			receipts: page.receipts,
			next_after,
			pending_evidence: page.pending_evidence,
		})
	}
	async fn deliver_allocation(
		&self,
		outside: &mut aidash_application::OutsideTx,
		event: PodTime,
	) -> Result<()> {
		self.store.usage.pod_time(outside, event).await
	}
	async fn acknowledge_allocation(
		&self,
		outside: &mut aidash_application::OutsideTx,
		receipt: &AllocationReceipt,
	) -> Result<()> {
		let ack = self
			.runner_request(
				outside,
				"POST",
				&format!("/v1/allocations/{}/ack", receipt.allocation_id),
				Some(aidash_application::ports::capabilities::runner::allocation_ack(receipt)),
			)
			.await?;
		if !aidash_application::ports::capabilities::runner::allocation_acknowledged(receipt, &ack)
		{
			return Err(Error::upstream(
				aidash_application::upstream::Service::Runner,
				"acknowledge allocation",
				"allocation acknowledgement identity mismatch",
			));
		}
		Ok(())
	}
}

#[test]
fn runner_response_fixture() {
	let cases: serde_json::Value = serde_json::from_str(include_str!(concat!(
		env!("CARGO_MANIFEST_DIR"),
		"/../runner/fixtures/runner-responses.json"
	)))
	.unwrap();
	let case = cases
		.as_array()
		.unwrap()
		.iter()
		.find(|v| v["scenario"] == "allocation_receipts")
		.unwrap();
	let reply: Page = serde_json::from_str(case["wire"].as_str().unwrap()).unwrap();
	assert_eq!(reply.receipts[0].runner_instance, reply.instance);
	assert_eq!(reply.pending_evidence, 0);
	// The Python handler's acknowledgement passes the production check, and a
	// later listing no longer carries the receipt (ADR 0237).
	let receipt = &reply.receipts[0];
	let ack = cases
		.as_array()
		.unwrap()
		.iter()
		.find(|v| v["scenario"] == "allocation_ack")
		.unwrap();
	let ack: serde_json::Value = serde_json::from_str(ack["wire"].as_str().unwrap()).unwrap();
	assert!(
		aidash_application::ports::capabilities::runner::allocation_acknowledged(receipt, &ack)
	);
	let mut stale = ack.clone();
	stale["digest"] = serde_json::json!("0".repeat(64));
	assert!(
		!aidash_application::ports::capabilities::runner::allocation_acknowledged(receipt, &stale)
	);
	let relisted: Page = serde_json::from_str(
		cases
			.as_array()
			.unwrap()
			.iter()
			.find(|v| v["scenario"] == "allocation_receipts_after_ack")
			.unwrap()["wire"]
			.as_str()
			.unwrap(),
	)
	.unwrap();
	assert!(relisted.receipts.is_empty());
}
