//! MCP authentication challenges retain structured, model-visible context across SDK errors.
use aidash_application::ports::oauth::{Challenge, parse_challenge};
use aidash_application::upstream::Service;
use aidash_application::{Error, workspace_secrets::CallSecret};
use aidash_domain::oauth_connections::{
	CONNECTION_REQUIRED, CONNECTION_SCOPE, CONNECTION_UNAVAILABLE,
};
use aidash_domain::tool::outside::{Ended, OutsideRefusal};
use serde_json::{Value, json};

pub(crate) fn challenge(
	response: &reqwest::Response,
	endpoint: &str,
	anonymous_preinstalled: bool,
) -> Option<Error> {
	let status = response.status().as_u16();
	let challenge = match parse_challenge(
		status,
		response
			.headers()
			.get(reqwest::header::WWW_AUTHENTICATE)
			.and_then(|v| v.to_str().ok()),
	) {
		Challenge::None if anonymous_preinstalled && status == 429 => Challenge::Unauthorized {
			resource_metadata: None,
			scope: None,
		},
		other => other,
	};
	let resource = aidash_domain::oauth_connections::canonical_resource(endpoint).ok()?;
	let cause = match challenge {
		Challenge::Unauthorized { .. } => {
			aidash_domain::agent_plugin::ConnectionCause::ConnectionRequired { resource }
		}
		Challenge::InsufficientScope { scope } => {
			aidash_domain::agent_plugin::ConnectionCause::ConnectionScopeInsufficient {
				resource,
				scope,
			}
		}
		Challenge::None => return None,
	};
	Some(
		if matches!(
			cause,
			aidash_domain::agent_plugin::ConnectionCause::ConnectionRequired { .. }
		) {
			Error::Port(Box::new(RefusedBearer(cause)))
		} else {
			Error::Connection(cause)
		},
	)
}

/// Store outages and a refused pasted secret are ordinary failures, never a waitable
/// authentication refusal.
pub(crate) fn error_value(error: &Error) -> Option<Value> {
	let Error::ToolRefused(refusal) = error else {
		return None;
	};
	let refusal = OutsideRefusal::named(refusal)?;
	let receipt = if *refusal == OutsideRefusal::SecretRejected {
		json!({
			"error": aidash_domain::workspace_secrets::REJECTED,
			"hint": "The server refused the configured secret. Nothing was executed.",
		})
	} else if let OutsideRefusal::ConnectionUnavailable {
		resource: Some(resource),
	} = refusal
	{
		json!({"error": CONNECTION_UNAVAILABLE, "resource": resource})
	} else {
		return None;
	};
	Some(refusal.clone().mark(Ended::Refused, receipt))
}

/// The failure of a call whose server refused the pasted secret it carried.
fn secret_rejected() -> Error {
	OutsideRefusal::SecretRejected.error().into()
}

/// Private transport provenance: an actual server refused a bearer. It is
/// normalized to Connection only after the single refresh attempt is decided.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{}", .0.code())]
struct RefusedBearer(aidash_domain::agent_plugin::ConnectionCause);
fn refused(error: &Error) -> Option<&RefusedBearer> {
	if let Error::Port(error) = error {
		error.downcast_ref::<RefusedBearer>()
	} else {
		None
	}
}
pub(crate) fn is_connection(error: &Error) -> bool {
	matches!(error, Error::Connection(_)) || refused(error).is_some()
}
pub(crate) fn repeat(error: &Error) -> Option<Error> {
	if let Some(refused) = refused(error) {
		return Some(Error::Port(Box::new(refused.clone())));
	}
	match error {
		Error::Port(source) => source
			.downcast_ref::<aidash_application::ports::tools::ListFailure>()
			.copied()
			.map(Error::from),
		Error::Connection(cause) => Some(Error::Connection(cause.clone())),
		Error::Invalid(message) => Some(Error::Invalid(message.clone())),
		Error::ToolRefused(refusal) => Some(Error::ToolRefused(refusal.clone())),
		_ => None,
	}
}
/// The final form of a transport error. An authentication challenge to a call that carried a
/// pasted secret (shared or personal, read directly or forwarded by the broker) becomes
/// `secret_rejected`: there is no OAuth Connection to make or consent to give, so it must not
/// read as `connection_required`.
pub(crate) fn finish(error: Error, auth: Option<&CallSecret>) -> Error {
	if matches!(
		auth,
		Some(CallSecret::Value { .. } | CallSecret::Brokered { .. })
	) && is_connection(&error)
	{
		return secret_rejected();
	}
	if let Some(refused) = refused(&error) {
		Error::Connection(refused.0.clone())
	} else {
		error
	}
}
pub(crate) async fn retry(error: &Error, auth: Option<&CallSecret>) -> bool {
	if refused(error).is_none() {
		return false;
	}
	if let Some(CallSecret::Connection { source, .. }) = auth {
		source.invalidate().await;
		true
	} else if let Some(CallSecret::BrokeredConnection { source, .. }) = auth {
		source.invalidate().await;
		true
	} else {
		false
	}
}

/// A forced refresh can discover revoked consent before another HTTP request is sent.
pub(crate) fn source_error(error: Error, endpoint: &str) -> Error {
	let code = match &error {
		Error::Invalid(code) => Some(code.clone()),
		error => error.flattened_text(),
	};
	match code {
		Some(code)
			if matches!(
				code.as_str(),
				CONNECTION_REQUIRED | CONNECTION_SCOPE | CONNECTION_UNAVAILABLE
			) =>
		{
			let resource = aidash_domain::oauth_connections::canonical_resource(endpoint)
				.unwrap_or_else(|_| endpoint.to_owned());
			match code.as_str() {
				CONNECTION_REQUIRED => Error::Connection(
					aidash_domain::agent_plugin::ConnectionCause::ConnectionRequired { resource },
				),
				CONNECTION_SCOPE => Error::Connection(
					aidash_domain::agent_plugin::ConnectionCause::ConnectionScopeInsufficient {
						resource,
						scope: None,
					},
				),
				_ => OutsideRefusal::ConnectionUnavailable {
					resource: Some(resource),
				}
				.error()
				.into(),
			}
		}
		_ => error,
	}
}

pub(crate) fn validate_workspace(
	auth: Option<&CallSecret>,
	workspace_id: aidash_domain::WorkspaceId,
) -> aidash_application::Result<()> {
	let source_workspace = match auth {
		Some(
			CallSecret::Brokered { source, .. } | CallSecret::BrokeredConnection { source, .. },
		) => source.workspace_id(),
		Some(CallSecret::Connection { source, .. }) => source.workspace_id(),
		Some(CallSecret::Value { .. }) | None => return Ok(()),
	};
	if source_workspace != workspace_id {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	Ok(())
}

/// A bearer source is confined to the canonical resource recorded when it was resolved.
pub(crate) fn validate(
	auth: Option<&CallSecret>,
	endpoint: &str,
) -> aidash_application::Result<()> {
	if let Some(record) = auth.and_then(CallSecret::record)
		&& record.host != aidash_domain::workspace_secrets::endpoint_host(endpoint)?
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	if let Some(
		CallSecret::Connection { record, .. } | CallSecret::BrokeredConnection { record, .. },
	) = auth
	{
		let resource = aidash_domain::oauth_connections::canonical_resource(endpoint)?;
		if resource != record.resource {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			));
		}
	}
	Ok(())
}

/// A connection code promises that the operation did not execute. Once a tools/call
/// request was accepted (including an input-required 2xx), later stream/continuation
/// auth failures are ordinary MCP failures: redispatch could repeat an effect.
#[derive(Default)]
pub(crate) struct CallProgress {
	anonymous_preinstalled: bool,
	in_flight: std::sync::atomic::AtomicBool,
	accepted: std::sync::atomic::AtomicBool,
}
impl CallProgress {
	pub(crate) fn with_anonymous_preinstalled(anonymous_preinstalled: bool) -> Self {
		Self {
			anonymous_preinstalled,
			..Default::default()
		}
	}
	pub(crate) fn begin(&self, previously_accepted: bool) {
		use std::sync::atomic::Ordering::SeqCst;
		self.in_flight.store(previously_accepted, SeqCst);
		self.accepted.store(previously_accepted, SeqCst);
	}
	pub(crate) fn sent(&self) {
		self.in_flight
			.store(true, std::sync::atomic::Ordering::SeqCst);
	}
	pub(crate) fn challenge(
		&self,
		response: &reqwest::Response,
		endpoint: &str,
		tool_response: bool,
	) -> Option<Error> {
		use std::sync::atomic::Ordering::SeqCst;
		let accepted = self.accepted.load(SeqCst);
		// A definitive auth refusal of this tools/call is safe. A background
		// request's auth refusal while the tool is in flight has an uncertain outcome.
		let safe = !accepted && (tool_response || !self.in_flight.load(SeqCst));
		let error = if safe {
			challenge(response, endpoint, self.anonymous_preinstalled)
		} else {
			None
		};
		if tool_response && response.status().is_success() {
			self.accepted.store(true, SeqCst);
		}
		error
	}
	pub(crate) fn source_error(&self, error: Error, endpoint: &str) -> Error {
		use std::sync::atomic::Ordering::SeqCst;
		if self.accepted.load(SeqCst) || self.in_flight.load(SeqCst) {
			Error::upstream(
				Service::Mcp,
				"authenticate tool call",
				"MCP authentication failed after the tool request was sent",
			)
		} else {
			source_error(error, endpoint)
		}
	}
}
