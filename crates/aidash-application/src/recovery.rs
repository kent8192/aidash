//! Recovery signals from model provider adapters.
/// An explicit minimum delay returned by a provider.
#[derive(Debug, thiserror::Error)]
#[error("Provider returned HTTP {status} with a retry delay")]
pub struct ProviderBackoff {
	pub status: u16,
	pub minimum: chrono::Duration,
}

/// A provider answered that it cannot take the request now: 429, 503 with
/// `Retry-After`, or overloaded (#1403). A spent quota is not a Throttle.
#[derive(Clone, Debug, thiserror::Error)]
#[error("Provider throttled the request (HTTP {status}): {reason}")]
pub struct ProviderThrottle {
	pub status: u16,
	/// The provider's `Retry-After`, when it gave one.
	pub retry_after: Option<std::time::Duration>,
	pub reason: String,
}

/// A failure from before the adapter sent its request, of a kind that can also
/// follow one. The provider has done no work for the call.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct BeforeProviderDispatch(pub crate::Error);

pub use aidash_domain::outages::DependencyWait;

/// The shared provider gate parked this attempt before entering the adapter.
/// A wait returned after an HTTP failure has no such guarantee.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct ProviderAdmissionWait(pub DependencyWait);
