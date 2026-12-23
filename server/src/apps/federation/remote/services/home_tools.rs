//! Home-forwarded tools of a Run that a Remote Grant started (ADR 0126, 0139).
//!
//! Each call is a scoped command to the Home, which executes it under its own authority for
//! the delegation chain. The command names the Run and its call key and nothing that steers
//! the Home: the memory banks, the assignee's Node and the Thread all come from the grant.
use super::runtime::Home;
use crate::Result;
use aidash_domain::{
	HumanRequest,
	memory::{Change, RecallQuery, Unit},
};
use serde_json::{Value, json};
use uuid::Uuid;

impl Home {
	/// `task_assign`, served by the Home's Generation policy. The key follows the task, the
	/// policy and the reason, so a resumed Run repeats the same command and a changed request
	/// is a new one that the Home judges as it does a local change.
	pub(crate) async fn forward_assign(
		&self,
		task: Uuid,
		policy: &str,
		reason: &str,
	) -> Result<Value> {
		let digest = crate::registry::digest(&json!([policy, reason]));
		let key = format!("run:{}:assign:{}:{}", self.run.id, task, digest);
		self.command(
			"task_assign",
			json!({"run_id":self.run.id,"key":key,"task_id":task,"policy":policy,"reason":reason}),
		)
		.await
	}
	/// `thread_search` over the Home's Thread, by text.
	pub(crate) async fn forward_thread_search(&self, input: Value) -> Result<Value> {
		self.command("thread_search", json!({"run_id":self.run.id,"input":input}))
			.await
	}
	/// `connection_request`: the Home's person at the root of the chain is asked to connect.
	pub(crate) async fn forward_connection_request(
		&self,
		prompt: &str,
		key: &str,
	) -> Result<HumanRequest> {
		self.command(
			"connection_request",
			json!({"run_id":self.run.id,"key":key,"prompt":prompt}),
		)
		.await
	}
	/// `memory_recall` and `memory_reflect`: the Home's published bank and this Agent's
	/// participant bank.
	pub(crate) async fn forward_memory_recall(
		&self,
		key: &str,
		query: &RecallQuery,
		reflect: bool,
	) -> Result<Value> {
		self.command(
			if reflect {
				"memory_reflect"
			} else {
				"memory_recall"
			},
			json!({"run_id":self.run.id,"key":key,"query":query}),
		)
		.await
	}
	pub(crate) async fn forward_memory_amend(
		&self,
		key: &str,
		edit: &aidash_domain::memory::edit::Amend,
	) -> Result<Value> {
		self.command(
			"memory_amend",
			json!({"run_id":self.run.id,"key":key,"edit":edit}),
		)
		.await
	}
	/// `memory_mutate`: the Home writes only this Agent's participant bank.
	pub(crate) async fn forward_memory_mutate(
		&self,
		key: &str,
		changes: &[Change],
	) -> Result<Vec<Unit>> {
		self.command(
			"memory_mutate",
			json!({"run_id":self.run.id,"key":key,"changes":changes}),
		)
		.await
	}

	/// `queue_delivery_read`: read one Work Queue Item Delivery owned by this Run's source Task.
	pub(crate) async fn forward_queue_delivery_read(
		&self,
		delivery_ref: uuid::Uuid,
	) -> Result<serde_json::Value> {
		if self.local() {
			return Err(crate::Error::Internal(
				"a local Run forwarded a queue delivery read".into(),
			));
		}
		self.command(
			crate::authorization::remote::execution::queue_deliveries::READ_OPERATION,
			json!({
				"run_id": self.run.id,
				"delivery_ref": delivery_ref,
			}),
		)
		.await
	}

	/// `queue_delivery_decide`: record a recipient decision on one Work Queue Item Delivery using
	/// the existing tool call `key` for durable replay.
	pub(crate) async fn forward_queue_delivery_decide(
		&self,
		key: &str,
		input: &serde_json::Value,
	) -> Result<serde_json::Value> {
		use crate::authorization::remote::execution::queue_deliveries::{
			DECIDE_OPERATION, parse_decide_args, validate_decision_key,
		};
		let key = validate_decision_key(key)?;
		let args = parse_decide_args(input)?;
		if self.local() {
			return Err(crate::Error::Internal(
				"a local Run forwarded a queue delivery decision".into(),
			));
		}
		let mut payload = json!({
			"run_id": self.run.id,
			"key": key,
			"delivery_ref": args.delivery_ref,
			"expected_version": args.expected_version,
			"decision": args.decision,
		});
		if let Some(reason) = args.reason {
			payload["reason"] = json!(reason);
		}
		if let Some(explanation) = args.explanation {
			payload["explanation"] = json!(explanation);
		}
		self.command(DECIDE_OPERATION, payload).await
	}
}
