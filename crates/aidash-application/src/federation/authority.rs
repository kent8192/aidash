//! Authority RPCs preserve permanent denials, pending visibility and semantic reasons.
use crate::{
	Error, Result,
	ports::federation::authority::{Peers, Reply, Transport},
};
use aidash_domain::ForbiddenReason;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{sync::Arc, time::Duration};

pub const HOME_REQUEST_TIMEOUT: Duration = Duration::from_secs(25);
/// [`HOME_REQUEST_TIMEOUT`], or the budget this deployment was given. A build
/// that runs slower than the shipped 25 s — an instrumented test binary, or a
/// small runner — raises it with `AIDASH_FEDERATION_HOME_TIMEOUT_SECONDS`, so a
/// Home that answers in time is not abandoned and reported unreachable.
pub fn home_request_budget() -> Duration {
	use std::sync::OnceLock;
	static BUDGET: OnceLock<Duration> = OnceLock::new();
	*BUDGET.get_or_init(|| {
		std::env::var("AIDASH_FEDERATION_HOME_TIMEOUT_SECONDS")
			.ok()
			.and_then(|raw| raw.parse::<u64>().ok())
			.filter(|seconds| (1..=3600).contains(seconds))
			.map(Duration::from_secs)
			.unwrap_or(HOME_REQUEST_TIMEOUT)
	})
}
/// A Home command runs one use case, and that use case may itself ask other
/// Nodes: discovery reads cards from them, and an onward delegation prepares
/// and activates the next grant through two bounded authority calls. Budget
/// the command's own work and both calls, so a Home that is still delegating
/// answers rather than being abandoned after one leaf-call deadline. A
/// timeout this side of the effect is indistinguishable from a lost reply and
/// becomes an uncertain `NodeUnreachable`, which a caller can only reconcile.
pub const HOME_COMMAND_TIMEOUT: Duration = HOME_REQUEST_TIMEOUT.saturating_mul(3);
/// Only personal tool calls have an invocation journal that classifies delivery.
pub fn is_connection_call(path: &str, body: &Value) -> bool {
	path == "/scoped/execution/commands"
		&& body.get("operation").and_then(Value::as_str)
			== Some(aidash_domain::identity::commands::connections::CALL)
}

fn home_authority(path: &str) -> bool {
	path == "/scoped/execution/commands"
		|| path.starts_with("/scoped/execution/grants/")
		|| path.starts_with("/scoped/execution/deliveries/")
}

/// The budget a Home authority path allows. A command may make bounded calls
/// of its own, so it gets [`HOME_COMMAND_TIMEOUT`]; the other Home paths
/// answer one call within [`HOME_REQUEST_TIMEOUT`]. Non-Home paths are bounded
/// by their transport and answer `None`.
pub fn home_request_timeout(path: &str) -> Option<Duration> {
	let budget = home_request_budget();
	if path == "/scoped/execution/commands" {
		Some(budget.saturating_mul(3))
	} else if home_authority(path) {
		Some(budget)
	} else {
		None
	}
}

/// A peer's discovery read lists the receiver's catalog and decides every
/// entry, so it is a composite read rather than one leaf call, and gets the
/// composite budget. The receiver answers within its general HTTP deadline
/// (30 seconds by default); at the 10-second leaf deadline a loaded receiver
/// looked unreachable, and discovery silently dropped every Agent it served.
/// Staying under the outer deadline keeps the caller's own response in time,
/// and a lost discovery is re-read on the next request.
pub const PEER_DISCOVERY_TIMEOUT: Duration = HOME_REQUEST_TIMEOUT;

/// The budget a peer discovery read allows, or `None` for every other path,
/// which stays bounded by its transport.
pub fn peer_discovery_timeout(path: &str) -> Option<Duration> {
	(path == "/scoped/discover").then_some(home_request_budget())
}

/// The response deadline a receiver must allow for a Federation path, with the
/// `/federation/v0.1` prefix removed. It mirrors [`home_request_timeout`] and
/// [`peer_discovery_timeout`] so the receiver does not answer `504` while the
/// sender still waits: a Home command or a discovery read may take longer than
/// the deployment's general HTTP deadline.
pub fn inbound_request_timeout(path: &str) -> Option<Duration> {
	home_request_timeout(path).or_else(|| peer_discovery_timeout(path))
}

fn home_unreachable(node: &str) -> Error {
	// A lost reply cannot establish whether a command took effect. Keep its
	// invocation for reconciliation when the Home answers again.
	Error::NodeUnreachable {
		node: node.to_owned(),
		after_effect: true,
	}
}

pub struct Client {
	peers: Arc<dyn Peers>,
	transport: Arc<dyn Transport>,
}
impl Client {
	pub fn new(peers: Arc<dyn Peers>, transport: Arc<dyn Transport>) -> Self {
		Self { peers, transport }
	}
	pub async fn request<T: DeserializeOwned>(
		&self,
		node: &str,
		path: &str,
		body: &Value,
	) -> Result<T> {
		let connection_call = is_connection_call(path, body);
		let bytes = serde_json::to_vec(body)?;
		let request = super::inbound::RequestDigest {
			method: "POST",
			path,
			body: &bytes,
		};
		let route = self.peers.route(node, &request).await.map_err(|error| {
			if error.is_forbidden() {
				return error;
			}
			if matches!(error, Error::Unauthorized) {
				return Error::ForbiddenBecause(ForbiddenReason::NotVisible);
			}
			tracing::warn!(%node, %path, %error, "authority route failed");
			if connection_call {
				Error::ToolNotDelivered {
					message: "remote execution authority unavailable".into(),
					retry_after: None,
				}
			} else {
				Error::upstream(
					crate::upstream::Service::Federation,
					"call remote authority",
					"remote execution authority unavailable",
				)
			}
		})?;
		let home = home_authority(path);
		let budget = home_request_timeout(path);
		let request = self.transport.request(&route, path, body);
		let reply = if let Some(budget) = budget {
			tokio::time::timeout(budget, request)
				.await
				.map_err(|_| home_unreachable(node))?
		} else {
			request.await
		}
		.map_err(|error| {
			if error.is_forbidden() {
				return error;
			}
			if matches!(error, Error::Unauthorized) {
				return Error::ForbiddenBecause(ForbiddenReason::NotVisible);
			}
			tracing::warn!(%node, %path, %error, "authority request failed");
			// A proven non-delivery keeps the invocation eligible for a safe retry.
			if connection_call && matches!(error, Error::ToolNotDelivered { .. }) {
				error
			} else if home {
				home_unreachable(node)
			} else {
				Error::upstream(
					crate::upstream::Service::Federation,
					"call remote authority",
					"remote execution authority unavailable",
				)
			}
		})?;
		let status = reply.status;
		let value = classify_request(path, body, reply)
			.map_err(|error| {
				if home && matches!(status, 502..=504) && error.is_flattened() {
					home_unreachable(node)
				} else {
					error
				}
			})
			.inspect_err(|error| {
				if error.flattened_text().as_deref()
					== Some("remote execution authority unavailable")
				{
					tracing::warn!(%node,%path,status,"authority request rejected");
				}
			})?;
		serde_json::from_slice(&value).map_err(|_| {
			Error::upstream(
				crate::upstream::Service::Federation,
				"read remote authority response",
				"invalid remote authority response",
			)
		})
	}
}
fn classify_request(path: &str, request: &Value, reply: Reply) -> Result<Vec<u8>> {
	// Only an explicit refusal of this completion lets the worker move on
	// from the settlement it froze before sending the command.
	if reply.status == 409
		&& path == "/scoped/execution/commands"
		&& request["operation"] == "run_message_complete"
		&& let Ok(body) = &reply.body
		&& let Ok(envelope) = serde_json::from_slice::<Value>(body)
		&& envelope["code"] == "unresolved_children"
	{
		return Err(Error::UnresolvedChildren);
	}
	if reply.status == 400
		&& path == "/scoped/execution/commands"
		&& let Ok(body) = &reply.body
		&& let Ok(envelope) = serde_json::from_slice::<Value>(body)
		&& let Some(raw) = envelope.get("delegation_refusal")
		&& let Ok(wire) = serde_json::from_value::<
			aidash_domain::federation::execution::RemoteDelegationRefusal,
		>(raw.clone())
	{
		use aidash_domain::coordination::task::TaskRefusal;
		use aidash_domain::federation::execution::{ReceiverRefusal, Refusal};

		let refusal = match wire.into_task_refusal() {
			TaskRefusal::TargetRefused(Refusal::ReceiverRefused(ReceiverRefusal::Unclassified))
				if envelope.get("tool_refusal").and_then(Value::as_bool) == Some(true)
					&& envelope.get("code").and_then(Value::as_str)
						== Some("remote_goal_pinned") =>
			{
				TaskRefusal::RemoteGoalPinned
			}
			other => other,
		};
		return Err(Error::ToolRefused(refusal.refused()));
	}
	if reply.status == 422
		&& let Ok(body) = &reply.body
		&& let Ok(refusal) = serde_json::from_slice::<aidash_domain::TaskModelRefusal>(body)
	{
		return Err(Error::TaskModel(refusal));
	}
	if reply.status == 409
		&& path.starts_with("/scoped/execution/")
		&& let Some(envelope) = reply
			.body
			.as_ref()
			.ok()
			.and_then(|body| serde_json::from_slice::<Value>(body).ok())
	{
		if envelope["code"] == "projection_retired" {
			return Err(Error::ProjectionRetired(
				"the receiver's execution pin has been retired".into(),
			));
		}
		if envelope["code"] == "exposure_retired" {
			return Err(Error::ExposureRetired(
				"the receiver's exposure policy has been retired".into(),
			));
		}
	}
	if path == "/scoped/execution/inspect" && (400..500).contains(&reply.status) {
		use aidash_domain::federation::execution::{ReceiverRefusal, Refusal};

		return Err(Error::RemoteExecutionRefused(
			reply
				.execution_refusal
				.filter(|reason| *reason != Refusal::NodeUnreachable)
				.unwrap_or(Refusal::ReceiverRefused(ReceiverRefusal::Unclassified)),
		));
	}
	classify(reply)
}

fn classify(reply: Reply) -> Result<Vec<u8>> {
	if reply.status == 403
		&& let Some(reason) = reply.execution_refusal
	{
		return Err(Error::RemoteExecutionRefused(reason));
	}
	if !(200..=299).contains(&reply.status)
		&& let Some(reason) = reply.semantic_reason
	{
		return Err(Error::RemoteSemantic(reason));
	}
	// Another Node could not be reached from the peer: the call is retried or
	// paused like a local one, never reported as an unavailable authority (#770).
	if reply.status == 503
		&& !reply.transaction_pending
		&& let Some(found) = reply.unreachable
	{
		return Err(Error::NodeUnreachable {
			node: found.node,
			after_effect: found.after_effect,
		});
	}
	match reply.status {
		200..=299 => reply.body.map_err(|_| {
			Error::upstream(
				crate::upstream::Service::Federation,
				"read remote authority response",
				"invalid remote authority response",
			)
		}),
		401 | 403 => Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible)),
		// The receiver did not find it. That is no denial: the model hears it as a Rejected
		// Call, and an authority refresh maps it back to `Forbidden` itself.
		404 => Err(Error::NotFound("the target Node did not find it".into())),
		409 => Err(Error::Conflict("remote execution authority changed".into())),
		503 if reply.transaction_pending => Err(Error::TransactionPending),
		503 if reply.policy_busy.is_some() => Err(Error::PolicyBusy {
			retry_after: reply.policy_busy.unwrap_or(1),
		}),
		_ => Err(Error::upstream(
			crate::upstream::Service::Federation,
			"call remote authority",
			"remote execution authority unavailable",
		)),
	}
}
#[cfg(test)]
mod tests;
