//! JetStream transport, wire envelopes, payload limits, and acknowledgements.
use crate::{Error, Result};
use aidash_application::ports::events::*;
use aidash_application::upstream::Service;
use aidash_domain::Event;
use async_nats::jetstream::{
	self,
	consumer::{AckPolicy, pull},
	stream,
};
use async_trait::async_trait;
use futures_util::StreamExt;
use std::time::Duration;
use uuid::Uuid;

#[derive(Clone)]
pub struct NatsBus {
	_lifetime: connection::Lifetime,
	pub context: jetstream::Context,
	pub stream_name: String,
	pub subject: String,
	/// The Deployment whose events this bus carries; the CloudEvent source names
	/// the Node an event belongs to under it.
	pub deployment: String,
}
impl NatsBus {
	pub async fn connect(url: &str, node_id: &str) -> Result<Self> {
		let client = connection::connect(url).await?;
		let lifetime = connection::Lifetime::retire(client.clone());
		let context = jetstream::new(client);
		let suffix = node_id
			.strip_prefix("aidash://")
			.ok_or_else(|| Error::Invalid("invalid node id".into()))?;
		let stream_name = format!("AIDASH_{}", suffix.replace('-', "_"));
		let subject = format!("aidash.{suffix}.events");
		let num_replicas = std::env::var("AIDASH_NATS_EVENT_REPLICAS")
			.or_else(|_| std::env::var("AIDASH_ACTIVATION_REPLICAS"))
			.ok()
			.and_then(|raw| raw.parse::<usize>().ok())
			.filter(|&replicas| (1..=5).contains(&replicas))
			.unwrap_or(1);
		context
			.get_or_create_stream(stream::Config {
				name: stream_name.clone(),
				subjects: vec![subject.clone()],
				storage: stream::StorageType::Memory,
				// Reclaim acknowledged deliveries immediately so the memory-backed
				// broker never retains the full historical event log in RAM.
				// PostgreSQL holds durable event history for replay/dataref reads.
				retention: stream::RetentionPolicy::WorkQueue,
				max_bytes: 256 * 1024 * 1024,
				discard: stream::DiscardPolicy::New,
				duplicate_window: Duration::from_secs(120),
				num_replicas,
				..Default::default()
			})
			.await
			.map_err(|e| Error::upstream(Service::Nats, "use NATS", e.to_string()))?;
		Ok(Self {
			_lifetime: lifetime,
			context,
			stream_name,
			subject,
			deployment: node_id.to_owned(),
		})
	}
	pub async fn subscribe(&self) -> Result<NatsSubscription> {
		let stream = self
			.context
			.get_stream(&self.stream_name)
			.await
			.map_err(|error| Error::upstream(Service::Nats, "use NATS", error.to_string()))?;
		let consumer = stream
			.get_or_create_consumer(
				"execution",
				pull::Config {
					durable_name: Some("execution".into()),
					ack_policy: AckPolicy::Explicit,
					filter_subject: self.subject.clone(),
					ack_wait: Duration::from_secs(30),
					memory_storage: true,
					..Default::default()
				},
			)
			.await
			.map_err(|error| Error::upstream(Service::Nats, "use NATS", error.to_string()))?;
		Ok(NatsSubscription {
			consumer,
			messages: None,
		})
	}
}
#[async_trait]
impl EventPublisher for NatsBus {
	async fn publish(&self, event: &Event) -> Result<()> {
		let mut headers = async_nats::HeaderMap::new();
		let message_id = event.id.to_string();
		let header_len = b"NATS/1.0\r\nNats-Msg-Id: \r\n\r\n".len() + message_id.len();
		headers.insert("Nats-Msg-Id", message_id);
		let mut envelope = event.cloud_event(&self.deployment);
		let mut payload = envelope.to_string();
		let limit = self.context.client().server_info().max_payload;
		// Keep the durable payload in PostgreSQL and publish a reference
		// when broker limits cannot accommodate the complete event.
		if payload.len().saturating_add(header_len) > limit {
			envelope
				.as_object_mut()
				.expect("CloudEvent object")
				.remove("data");
			envelope["dataref"] =
				serde_json::json!(format!("/api/events?after={}", event.sequence - 1));
			payload = envelope.to_string();
		}
		// Even reference envelopes must fit before HPUB: oversize frames
		// disconnect the shared connection and disrupt healthy events.
		if payload.len().saturating_add(header_len) > limit {
			return Err(Error::upstream(
				Service::Nats,
				"use NATS",
				format!("event exceeds NATS max_payload {limit}"),
			));
		}
		self.context
			.publish_with_headers(self.subject.clone(), headers, payload.into())
			.await
			.map_err(|error| Error::upstream(Service::Nats, "use NATS", error.to_string()))?
			.await
			.map_err(|error| Error::upstream(Service::Nats, "use NATS", error.to_string()))?;
		Ok(())
	}
}
pub struct NatsSubscription {
	consumer: jetstream::consumer::Consumer<pull::Config>,
	messages: Option<pull::Stream>,
}
#[async_trait]
impl EventSubscription for NatsSubscription {
	async fn next(&mut self) -> Result<Box<dyn EventDelivery>> {
		loop {
			if self.messages.is_none() {
				self.messages = Some(self.consumer.messages().await.map_err(|error| {
					Error::upstream(Service::Nats, "use NATS", error.to_string())
				})?);
			}
			if let Some(message) = self
				.messages
				.as_mut()
				.expect("initialized stream")
				.next()
				.await
			{
				return Ok(Box::new(NatsDelivery(message.map_err(|error| {
					Error::upstream(Service::Nats, "use NATS", error.to_string())
				})?)));
			}
			self.messages = None;
		}
	}
}
struct NatsDelivery(jetstream::Message);
#[async_trait]
impl EventDelivery for NatsDelivery {
	fn event_id(&self) -> Option<Uuid> {
		serde_json::from_slice::<serde_json::Value>(&self.0.payload)
			.ok()
			.and_then(|event| event["id"].as_str().and_then(|id| id.parse().ok()))
	}
	async fn acknowledge(self: Box<Self>) -> Result<()> {
		self.0
			.ack()
			.await
			.map_err(|error| Error::upstream(Service::Nats, "use NATS", error.to_string()))
	}
	async fn discard(self: Box<Self>) -> Result<()> {
		self.0
			.ack_with(jetstream::AckKind::Term)
			.await
			.map_err(|error| Error::upstream(Service::Nats, "use NATS", error.to_string()))
	}
}
pub mod connection;
