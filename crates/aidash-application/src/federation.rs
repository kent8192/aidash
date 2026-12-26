//! Requests to enabled peers, with replies classified for retries.
use crate::{
	Error, Result,
	ports::federation::{FederationRepository, PeerTransport},
};
use aidash_domain::ForbiddenReason;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::sync::Arc;

pub struct Federation {
	repository: Arc<dyn FederationRepository>,
	transport: Arc<dyn PeerTransport>,
}
impl Federation {
	pub fn new(
		repository: Arc<dyn FederationRepository>,
		transport: Arc<dyn PeerTransport>,
	) -> Self {
		Self {
			repository,
			transport,
		}
	}
	pub async fn request<T: DeserializeOwned>(
		&self,
		node: &str,
		method: &str,
		path: &str,
		body: Option<&Value>,
	) -> Result<T> {
		let route = self.repository.route(node).await?;
		let reply = self.transport.request(&route, method, path, body).await?;
		match reply.status {
			200..=299 => serde_json::from_value(reply.body).map_err(|error| {
				Error::upstream(
					crate::upstream::Service::Federation,
					"decode response",
					format!("invalid response JSON: {error}"),
				)
			}),
			503 if reply.transaction_pending => Err(Error::TransactionPending),
			409 if reply.run_message_pending => Err(Error::TransactionPending),
			403 if path.starts_with("/scoped/previews/") => {
				Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
			}
			404 if path.starts_with("/scoped/previews/") => Err(Error::NotFound(
				"remote preview resource unavailable".into(),
			)),
			409 if path.starts_with("/scoped/previews/") => {
				let message = reply.body.get("error").and_then(Value::as_str);
				match message {
					Some("PREVIEW_UNAVAILABLE") => {
						Err(Error::Conflict("PREVIEW_UNAVAILABLE".into()))
					}
					Some(message) if message.starts_with("FILE_VERSION_QUOTA_EXCEEDED:") => {
						Err(Error::Conflict(message.into()))
					}
					_ => Err(Error::Conflict("remote task state changed".into())),
				}
			}
			409 => Err(Error::Conflict("remote task state changed".into())),
			_ => Err(Error::upstream(
				crate::upstream::Service::Federation,
				"call peer",
				format!("peer {node} returned {}", reply.status_label),
			)),
		}
	}
}

#[cfg(test)]
mod tests;

pub mod dependencies;

pub mod deliveries;

pub mod admission;
pub mod foreign_reads;

pub mod key;

pub mod registry_reads;

pub mod authority;

pub mod run_messages;

pub mod inbound;

pub mod registrations;
