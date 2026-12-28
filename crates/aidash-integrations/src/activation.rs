//! Node-scoped JetStream transport carries durable references, never execution authority.
use crate::{Error, Result};
use aidash_application::ports::activation::{
	ActivationConnector, ActivationDelivery, ActivationTransport, Publish, StreamPosition,
	StreamStatus,
};
use aidash_application::upstream::Service;
use aidash_domain::activation::Envelope;
use async_nats::jetstream::{
	self,
	consumer::{AckPolicy, PullConsumer, pull},
	stream,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use std::{
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct Configuration {
	pub namespace: String,
	pub bootstrap: bool,
	pub replicas: usize,
}

/// How long JetStream remembers a `Nats-Msg-Id`, so that an uncertain publish
/// retried with the same id is stored once.
const DUPLICATE_WINDOW: Duration = Duration::from_secs(120);

/// How long one stream or consumer read may take before the caller skips it.
const STATUS_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub struct Broker {
	pub context: jetstream::Context,
	pub subject: String,
	pub stream_name: String,
	pub consumer: Option<PullConsumer>,
	disconnected: Arc<AtomicBool>,
	retire_at: tokio::time::Instant,
	_deadline: Arc<HardDeadline>,
}
struct HardDeadline(tokio::task::JoinHandle<()>);
impl Drop for HardDeadline {
	fn drop(&mut self) {
		self.0.abort();
	}
}
impl Broker {
	pub fn names(node: &str, settings: &Configuration) -> (String, String) {
		// Length-delimited, collision-resistant, stable across Pod replacement.
		let key = format!(
			"{}:{}:{}:{}:v1",
			settings.namespace.len(),
			settings.namespace,
			node.len(),
			node
		);
		let digest = format!("{:x}", Sha256::digest(key.as_bytes()));
		(
			format!("AIDASH_ACT_V1_{digest}"),
			format!("aidash.activation.v1.{digest}"),
		)
	}
	pub async fn connect(
		url: &str,
		node: &str,
		settings: &Configuration,
		worker: bool,
	) -> Result<Self> {
		tokio::time::timeout(
			Duration::from_secs(5),
			Self::setup(url, node, settings, worker),
		)
		.await
		.map_err(|_| {
			Error::upstream(
				Service::Nats,
				"reach activation broker",
				"activation setup timeout",
			)
		})?
	}
	async fn setup(url: &str, node: &str, settings: &Configuration, worker: bool) -> Result<Self> {
		let disconnected = Arc::new(AtomicBool::new(false));
		let lost = disconnected.clone();
		let client = crate::nats::connection::connect_with(url, |options| {
			options.event_callback(move |event| {
				let lost = lost.clone();
				async move {
					if matches!(
						event,
						async_nats::Event::Disconnected | async_nats::Event::Closed
					) {
						lost.store(true, Ordering::Release);
						metrics::counter!("aidash_activation_disconnects_total").increment(1);
					}
				}
			})
		})
		.await?;
		let old = client.clone();
		let opened = tokio::time::Instant::now();
		let deadline = Arc::new(HardDeadline(tokio::spawn(async move {
			tokio::time::sleep_until(opened + Duration::from_secs(3600)).await;
			let _ = old.drain().await;
		})));
		let context = jetstream::new(client);
		let (stream_name, subject) = Self::names(node, settings);
		let wanted = stream::Config {
			name: stream_name.clone(),
			subjects: vec![subject.clone()],
			retention: stream::RetentionPolicy::WorkQueue,
			storage: stream::StorageType::Memory,
			discard: stream::DiscardPolicy::New,
			// No byte or age limit (ADR 0167): the stream holds at most one message
			// per unsettled obligation, so its size follows the database's backlog.
			max_age: Duration::ZERO,
			max_bytes: -1,
			duplicate_window: DUPLICATE_WINDOW,
			num_replicas: settings.replicas,
			..Default::default()
		};
		let mut stream = if settings.bootstrap {
			context
				.get_or_create_stream(wanted.clone())
				.await
				.map_err(|_| unavailable())?
		} else {
			match context.get_stream(&stream_name).await {
				Ok(existing) => existing,
				Err(_) => context
					.get_or_create_stream(wanted.clone())
					.await
					.map_err(|_| unavailable())?,
			}
		};
		if settings.bootstrap && !unlimited(&stream.cached_info().config) {
			// Provisioning lifts the limits of a stream created before #1203 in place.
			// Messages and the consumer are kept; only the limits change.
			let mut lifted = stream.cached_info().config.clone();
			lifted.max_age = Duration::ZERO;
			lifted.max_bytes = -1;
			lifted.duplicate_window = DUPLICATE_WINDOW;
			context
				.update_stream(&lifted)
				.await
				.map_err(|_| unavailable())?;
			stream = context
				.get_stream(&stream_name)
				.await
				.map_err(|_| unavailable())?;
		}
		let actual = &stream.cached_info().config;
		let maximum_message_size = maximum_message_size(node)?;
		if !unlimited(actual) {
			return Err(Error::Invalid(
				"activation stream still has a byte or age limit; run `manage activation-provision`"
					.into(),
			));
		}
		if actual.subjects != wanted.subjects
			|| actual.subject_transform.is_some()
			|| actual.retention != wanted.retention
			|| actual.storage != wanted.storage
			|| actual.discard != wanted.discard
			|| actual.num_replicas != wanted.num_replicas
			|| (actual.max_message_size > 0
				&& (actual.max_message_size as usize) < maximum_message_size)
			|| actual.max_messages > 0
			|| actual.max_messages_per_subject > 0
			|| actual.sealed
			|| actual.allow_rollup
		{
			return Err(Error::Invalid(
				"activation stream configuration mismatch; manual repair required".into(),
			));
		}
		let config = pull::Config {
			durable_name: Some("workers-v1".into()),
			ack_policy: AckPolicy::Explicit,
			ack_wait: Duration::from_secs(30),
			filter_subject: subject.clone(),
			max_batch: 1,
			max_ack_pending: 1024,
			max_waiting: 1024,
			max_expires: Duration::from_secs(1),
			memory_storage: true,
			..Default::default()
		};
		let consumer = if worker || settings.bootstrap {
			let consumer: PullConsumer = if settings.bootstrap {
				stream
					.get_or_create_consumer("workers-v1", config.clone())
					.await
					.map_err(|_| unavailable())?
			} else {
				match stream.get_consumer("workers-v1").await {
					Ok(existing) => existing,
					Err(_) => stream
						.get_or_create_consumer("workers-v1", config.clone())
						.await
						.map_err(|_| unavailable())?,
				}
			};
			let actual = &consumer.cached_info().config;
			if actual.ack_policy != config.ack_policy
				|| actual.ack_wait != config.ack_wait
				|| actual.filter_subject != config.filter_subject
				|| actual.max_batch != 1
				|| actual.max_ack_pending != 1024
				|| actual.max_waiting != 1024
				|| actual.max_expires != config.max_expires
				|| actual.deliver_subject.is_some()
				|| actual.deliver_policy != config.deliver_policy
				|| actual.max_deliver > 0
				|| !actual.backoff.is_empty()
				|| actual.inactive_threshold != Duration::ZERO
				|| actual.memory_storage != config.memory_storage
				|| actual.headers_only
			{
				return Err(Error::Invalid(
					"activation consumer configuration mismatch; manual repair required".into(),
				));
			}
			worker.then_some(consumer)
		} else {
			None
		};
		Ok(Self {
			context,
			subject,
			stream_name,
			consumer,
			retire_at: opened + crate::nats::connection::connection_lifetime(),
			_deadline: deadline,
			disconnected,
		})
	}
	pub async fn provision(url: &str, node: &str, settings: &Configuration) -> Result<Self> {
		let mut settings = settings.clone();
		settings.bootstrap = true;
		Self::connect(url, node, &settings, true).await
	}
}

fn unavailable() -> Error {
	Error::upstream(
		Service::Nats,
		"reach activation broker",
		"activation broker unavailable",
	)
}

fn timed_out() -> Error {
	Error::upstream(
		Service::Nats,
		"reach activation broker",
		"activation broker did not answer in time",
	)
}

fn publish_error(reason: &'static str) {
	metrics::counter!("aidash_activation_publish_errors_total", "reason" => reason).increment(1);
}

/// The stream has neither a byte nor an age limit and the expected duplicate window.
/// JetStream reports an unset byte limit as -1 and an unset age as zero.
fn unlimited(config: &stream::Config) -> bool {
	config.max_bytes <= 0
		&& config.max_age == Duration::ZERO
		&& config.duplicate_window == DUPLICATE_WINDOW
}

/// JetStream reports times as nanoseconds since the Unix epoch.
fn utc(nanos: i128) -> DateTime<Utc> {
	DateTime::from_timestamp_nanos(i64::try_from(nanos).unwrap_or(i64::MAX))
}

/// JetStream's message limit includes the payload and serialized NATS headers.
fn maximum_message_size(node: &str) -> Result<usize> {
	let envelope = Envelope {
		version: 1,
		node_id: node.into(),
		run_id: Uuid::nil(),
		activation_id: Uuid::nil(),
		generation: i64::MAX,
	};
	let header = format!(
		"NATS/1.0\r\nNats-Msg-Id: {}:{}\r\n\r\n",
		Uuid::nil(),
		i64::MAX
	);
	Ok(serde_json::to_vec(&envelope)?.len() + header.len())
}

/// Resolve rotating credential files and sanitized connection options on every reconnect.
pub struct Connector {
	url: String,
	node: String,
	configuration: Configuration,
	worker: bool,
}
impl Connector {
	pub fn new(url: String, node: String, configuration: Configuration, worker: bool) -> Self {
		Self {
			url,
			node,
			configuration,
			worker,
		}
	}
}
#[async_trait]
impl ActivationConnector for Connector {
	async fn connect(&self) -> Result<Arc<dyn ActivationTransport>> {
		Ok(Arc::new(
			Broker::connect(&self.url, &self.node, &self.configuration, self.worker).await?,
		))
	}
}
#[async_trait]
impl ActivationTransport for Broker {
	fn rotation_due(&self) -> bool {
		tokio::time::Instant::now() >= self.retire_at
	}
	fn disconnected(&self) -> bool {
		self.disconnected.load(Ordering::Acquire)
	}
	fn connected(&self) -> bool {
		self.context.client().connection_state() == async_nats::connection::State::Connected
	}
	async fn publish(&self, envelope: &Envelope, epoch: i64) -> Result<Publish> {
		let mut headers = async_nats::HeaderMap::new();
		headers.insert(
			"Nats-Msg-Id",
			format!("{}:{}", envelope.activation_id, epoch),
		);
		let bytes = serde_json::to_vec(envelope)?;
		let sent = tokio::time::timeout(Duration::from_secs(2), async {
			let ack = self
				.context
				.publish_with_headers(self.subject.clone(), headers, bytes.into())
				.await
				.map_err(|_| unavailable())?
				.await;
			match ack {
				// A duplicate within the window reports the original message's sequence.
				Ok(ack) => Ok(Publish::Stored {
					sequence: ack.sequence,
				}),
				Err(error)
					if std::error::Error::source(&error)
						.and_then(|source| source.downcast_ref::<jetstream::Error>())
						.is_some_and(|source| {
							matches!(
								source.error_code(),
								jetstream::ErrorCode::STREAM_STORE_FAILED
									| jetstream::ErrorCode::STORAGE_RESOURCES_EXCEEDED
									| jetstream::ErrorCode::MEMORY_RESOURCES_EXCEEDED
									| jetstream::ErrorCode::ACCOUNT_RESOURCES_EXCEEDED
									| jetstream::ErrorCode::INSUFFICIENT_RESOURCES
							)
						}) =>
				{
					Ok(Publish::Backpressured)
				}
				Err(_) => Err(unavailable()),
			}
		})
		.await;
		match sent {
			Ok(Ok(Publish::Backpressured)) => {
				publish_error("backpressured");
				Ok(Publish::Backpressured)
			}
			Ok(Ok(stored)) => Ok(stored),
			Ok(Err(error)) => {
				publish_error("unavailable");
				Err(error)
			}
			Err(_) => {
				publish_error("timeout");
				Err(timed_out())
			}
		}
	}
	async fn status(&self) -> Result<StreamStatus> {
		let stream =
			tokio::time::timeout(STATUS_TIMEOUT, self.context.get_stream(&self.stream_name))
				.await
				.map_err(|_| timed_out())?
				.map_err(|_| unavailable())?;
		let info = stream.cached_info();
		// Server identities may not read the consumer; only workers report its backlog.
		let consumer_pending = match self.consumer.clone() {
			Some(mut consumer) => Some(
				tokio::time::timeout(STATUS_TIMEOUT, consumer.info())
					.await
					.map_err(|_| timed_out())?
					.map_err(|_| unavailable())?
					.num_pending,
			),
			None => None,
		};
		Ok(StreamStatus {
			position: StreamPosition {
				created: utc(info.created.unix_timestamp_nanos()),
				first_sequence: info.state.first_sequence,
			},
			messages: info.state.messages,
			bytes: info.state.bytes,
			oldest: (info.state.messages > 0)
				.then(|| utc(info.state.first_timestamp.unix_timestamp_nanos())),
			consumer_pending,
		})
	}
	async fn fetch(&self) -> Result<Option<Box<dyn ActivationDelivery>>> {
		let consumer = self
			.consumer
			.as_ref()
			.ok_or_else(|| Error::Invalid("worker has no activation consumer".into()))?;
		let mut batch = consumer
			.fetch()
			.max_messages(1)
			.expires(Duration::from_millis(250))
			.messages()
			.await
			.map_err(|_| unavailable())?;
		batch
			.next()
			.await
			.transpose()
			.map_err(|_| unavailable())
			.map(|message| {
				message.map(|message| Box::new(Delivery(message)) as Box<dyn ActivationDelivery>)
			})
	}
}
struct Delivery(jetstream::Message);
#[async_trait]
impl ActivationDelivery for Delivery {
	fn payload(&self) -> &[u8] {
		&self.0.payload
	}
	fn sequence(&self) -> Option<u64> {
		self.0.info().ok().map(|i| i.stream_sequence)
	}
	async fn acknowledge(&self) -> Result<()> {
		self.0.ack().await.map_err(|_| unavailable())
	}
	async fn defer(&self) -> Result<()> {
		self.0
			.ack_with(jetstream::AckKind::Nak(Some(Duration::from_millis(250))))
			.await
			.map_err(|_| unavailable())
	}
	async fn discard(&self) -> Result<()> {
		self.0
			.ack_with(jetstream::AckKind::Term)
			.await
			.map_err(|_| unavailable())
	}
}
