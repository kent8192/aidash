//! What a consumer verification is bound to, and the receipt that proves it.

use super::super::{
	lineage::DeliverableId,
	record::{AttemptId, Sha256Digest},
};
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Identity of one Work Queue. A queue name is unique only inside its Root
/// Thread, so the name alone would let one queue's proof open another.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "QueueIdWire")]
pub struct QueueId {
	tenant: String,
	root_thread_id: Uuid,
	queue: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct QueueIdWire {
	tenant: String,
	root_thread_id: Uuid,
	queue: String,
}

impl TryFrom<QueueIdWire> for QueueId {
	type Error = Error;

	fn try_from(wire: QueueIdWire) -> Result<Self> {
		Self::new(wire.tenant, wire.root_thread_id, wire.queue)
	}
}

impl QueueId {
	pub fn new(
		tenant: impl Into<String>,
		root_thread_id: Uuid,
		queue: impl Into<String>,
	) -> Result<Self> {
		let (tenant, queue) = (tenant.into(), queue.into());
		require_text("Work Queue identity", [&tenant, &queue])?;
		Ok(Self {
			tenant,
			root_thread_id,
			queue,
		})
	}

	pub fn tenant(&self) -> &str {
		&self.tenant
	}

	pub fn root_thread_id(&self) -> Uuid {
		self.root_thread_id
	}

	pub fn queue(&self) -> &str {
		&self.queue
	}
}

/// No Participant ID contains a control character.
const CONSUMER_SEPARATOR: &str = "\n";

/// Who produces, who consumes, with which tools, and where the output goes.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "PilotEndpointsWire")]
pub struct PilotEndpoints {
	producer: String,
	consumer: String,
	tools_fingerprint: String,
	destination: String,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	requires_files: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PilotEndpointsWire {
	producer: String,
	consumer: String,
	tools_fingerprint: String,
	destination: String,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	requires_files: bool,
}

impl TryFrom<PilotEndpointsWire> for PilotEndpoints {
	type Error = Error;

	fn try_from(wire: PilotEndpointsWire) -> Result<Self> {
		Self::new(
			wire.producer,
			wire.consumer,
			wire.tools_fingerprint,
			wire.destination,
		)
		.map(|mut endpoints| {
			endpoints.requires_files = wire.requires_files;
			endpoints
		})
	}
}

impl PilotEndpoints {
	pub fn new(
		producer: impl Into<String>,
		consumer: impl Into<String>,
		tools_fingerprint: impl Into<String>,
		destination: impl Into<String>,
	) -> Result<Self> {
		let endpoints = Self {
			producer: producer.into(),
			consumer: consumer.into(),
			tools_fingerprint: tools_fingerprint.into(),
			destination: destination.into(),
			requires_files: false,
		};
		require_text(
			"Pilot endpoints",
			[
				&endpoints.producer,
				&endpoints.consumer,
				&endpoints.tools_fingerprint,
				&endpoints.destination,
			],
		)?;
		Ok(endpoints)
	}

	pub fn producer(&self) -> &str {
		&self.producer
	}

	pub fn consumer(&self) -> &str {
		&self.consumer
	}

	/// The consumer side of a queue whose results go to `consumers`. Reading by
	/// any of them proves that the results arrive.
	pub fn consumer_of<'a>(consumers: impl IntoIterator<Item = &'a str>) -> String {
		consumers
			.into_iter()
			.collect::<Vec<_>>()
			.join(CONSUMER_SEPARATOR)
	}

	pub fn is_consumer(&self, who: &str) -> bool {
		self.consumer
			.split(CONSUMER_SEPARATOR)
			.any(|consumer| consumer == who)
	}

	pub fn tools_fingerprint(&self) -> &str {
		&self.tools_fingerprint
	}

	/// Set from the queue output contract before looking at the sample.
	pub fn requiring_files(mut self) -> Self {
		self.requires_files = true;
		self
	}
	pub fn requires_files(&self) -> bool {
		self.requires_files
	}

	pub fn destination(&self) -> &str {
		&self.destination
	}
}

fn require_text<const N: usize>(what: &str, fields: [&String; N]) -> Result<()> {
	if fields.iter().any(|field| field.trim().is_empty()) {
		return Err(Error::Invalid(format!("{what} requires non-empty fields")));
	}
	Ok(())
}

/// The queue-side half of a [`PilotBinding`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PilotRoute {
	pub queue: QueueId,
	pub endpoints: PilotEndpoints,
	/// Raised by every configuration change, so a return to an earlier
	/// configuration never revives its proof.
	pub config_generation: u64,
}

/// The sample-side half of a [`PilotBinding`]: one delivered result.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PilotDelivery {
	pub item_id: String,
	pub attempt_id: AttemptId,
	pub deliverable_id: DeliverableId,
	pub delivery_version: u64,
	pub digest: Sha256Digest,
}

/// Everything a consumer verification depends on. A change to any part needs a
/// fresh verification, so proofs are compared as one whole value.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PilotBinding {
	pub route: PilotRoute,
	pub delivery: PilotDelivery,
}

/// Authority under which a [`ConsumerReceipt`] verified readability.
///
/// Host-admin BlobStore access is intentionally unrepresentable here:
///
/// ```compile_fail
/// use aidash_domain::settlement::VerificationAuthority;
/// let _ = VerificationAuthority::HostAdmin;
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VerificationAuthority {
	IntendedConsumerRole { role: String },
	ConsumerDelegatedVerifier { consumer_role: String },
}

impl VerificationAuthority {
	fn consumer_role(&self) -> &str {
		match self {
			Self::IntendedConsumerRole { role } => role,
			Self::ConsumerDelegatedVerifier { consumer_role } => consumer_role,
		}
	}
}

/// Post-settlement proof that the intended consumer read one delivered result
/// and matched its SHA-256 digest under its own authority.
///
/// Cannot be constructed directly without validation, and deserialization runs
/// the same validation:
///
/// ```compile_fail
/// use aidash_domain::settlement::ConsumerReceipt;
/// let _ = ConsumerReceipt { binding: todo!(), ..todo!() };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "ConsumerReceiptWire")]
pub struct ConsumerReceipt {
	binding: PilotBinding,
	authority: VerificationAuthority,
	verified_at: DateTime<Utc>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ConsumerReceiptWire {
	binding: PilotBinding,
	authority: VerificationAuthority,
	verified_at: DateTime<Utc>,
}

impl TryFrom<ConsumerReceiptWire> for ConsumerReceipt {
	type Error = Error;

	fn try_from(wire: ConsumerReceiptWire) -> Result<Self> {
		Self::new(wire.binding, wire.authority, wire.verified_at)
	}
}

impl ConsumerReceipt {
	pub fn new(
		binding: PilotBinding,
		authority: VerificationAuthority,
		verified_at: DateTime<Utc>,
	) -> Result<Self> {
		require_text("ConsumerReceipt item", [&binding.delivery.item_id])?;
		if !binding
			.route
			.endpoints
			.is_consumer(authority.consumer_role())
		{
			return Err(Error::Invalid(
				"ConsumerReceipt requires the authority of its intended consumer".into(),
			));
		}
		Ok(Self {
			binding,
			authority,
			verified_at,
		})
	}

	pub fn binding(&self) -> &PilotBinding {
		&self.binding
	}

	pub fn deliverable_id(&self) -> DeliverableId {
		self.binding.delivery.deliverable_id
	}

	pub fn verified_digest(&self) -> &Sha256Digest {
		&self.binding.delivery.digest
	}

	pub fn authority(&self) -> &VerificationAuthority {
		&self.authority
	}

	pub fn verified_at(&self) -> DateTime<Utc> {
		self.verified_at
	}
}
