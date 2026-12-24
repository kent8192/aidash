//! Optional per-dispatch witness hand-off. No sink can request another inference.
use super::InferenceProgressSink;
use aidash_domain::{
	media::MediaKey,
	projection::CacheScope,
	provider::{
		cache::{CacheDecision, Diagnostic, HistoryWindow, Previous, Section},
		progress::InferenceProgress,
	},
};
use std::sync::{Mutex, PoisonError};
use uuid::Uuid;

/// ADR 0203 development check failed during encoding, before provider I/O.
/// Only the section may enter the failure report, never request content.
#[derive(Debug, thiserror::Error)]
#[error("pinned Native prefix contract violated in {0:?}")]
pub struct PrefixViolation(pub Option<Section>);

#[derive(Debug, Eq, PartialEq)]
enum IoFailure {
	Store,
	Timeout,
}

// Errors can include private request or database data. Only the coarse
// failure category may leave this boundary. A timed-out commit can still
// take effect, so only the persisted rows establish measurement coverage.
async fn bounded<T, E>(operation: impl Future<Output = Result<T, E>>) -> Result<T, IoFailure> {
	tokio::time::timeout(std::time::Duration::from_millis(250), operation)
		.await
		.map_err(|_| IoFailure::Timeout)?
		.map_err(|_| IoFailure::Store)
}

/// Never treat an unavailable previous request as the first in its chain.
pub async fn previous_or_gap<E>(
	attempt: Uuid,
	lookup: impl Future<Output = Result<Previous, E>>,
) -> Previous {
	bounded(lookup).await.unwrap_or_else(|reason| {
		tracing::warn!(%attempt, ?reason, "cache diagnostic lookup unavailable");
		Previous::Gap
	})
}

/// Diagnostic storage is independent of Usage settlement.
pub async fn write_diagnostic<E>(attempt: Uuid, write: impl Future<Output = Result<(), E>>) {
	if let Err(reason) = bounded(write).await {
		tracing::warn!(%attempt, ?reason, "cache diagnostic unavailable");
	}
}

/// Settle a dispatched attempt with an independent, bounded witness write
/// running in an isolated child task (ADR 0234).
pub async fn settle_with_diagnostic<T, E>(
	outside: &mut crate::OutsideTx,
	attempt: Uuid,
	settlement: impl Future<Output = T>,
	write: impl Future<Output = Result<(), E>> + Send + 'static,
) -> T
where
	E: Send + 'static,
{
	let mut witness = crate::task_group::spawn_isolated(outside, write_diagnostic(attempt, write));
	let result = settlement.await;
	let _ = witness.wait().await;
	result
}

/// Anchors omitted by this request's replay checks. Only their keyed
/// digests survive the request, so a continuing denial is not a new rewrite.
#[derive(Default)]
pub struct MediaOmissions {
	pub unavailable: Vec<MediaKey>,
	pub unsupported: Vec<MediaKey>,
}

/// Transient labels for portions of the Request Head. Neither this structure
/// nor any of its inputs is serialized or submitted to the diagnostic store.
pub struct CacheProbe {
	pub previous: Previous,
	pub scope: CacheScope,
	/// Set for requests an Agent makes.
	pub prompt_cache: Option<CacheDecision>,
	pub window: Option<HistoryWindow>,
	pub isolated_reading: bool,
	pub compactions: u64,
	pub authorization_rewrites: u64,
	pub generation: u64,
	pub fallback: bool,
	pub media_epoch: u64,
	pub omissions: MediaOmissions,
	/// Count of authorized Journal definitions at the end of the function
	/// list. Only V5 head-rebuild routes can gain them after first offload.
	pub journal_tools: Option<usize>,
	pub rebuild: bool,
	pub strict: bool,
	/// Bytes of the immutable instruction contract, excluding the transport's salt.
	pub fixed_instruction_bytes: usize,
	pub index: String,
	pub skills: Vec<String>,
	witness: Mutex<Option<Diagnostic>>,
}

impl CacheProbe {
	pub fn new(scope: CacheScope, previous: Previous) -> Self {
		Self {
			previous,
			scope,
			prompt_cache: None,
			window: None,
			isolated_reading: false,
			compactions: 0,
			authorization_rewrites: 0,
			generation: 0,
			fallback: false,
			media_epoch: 0,
			omissions: MediaOmissions::default(),
			journal_tools: None,
			rebuild: false,
			strict: false,
			fixed_instruction_bytes: 0,
			index: String::new(),
			skills: Vec::new(),
			witness: Mutex::new(None),
		}
	}

	pub fn offer(&self, diagnostic: Diagnostic) {
		*self.witness.lock().unwrap_or_else(PoisonError::into_inner) = Some(diagnostic);
	}

	pub fn take(&self) -> Option<Diagnostic> {
		self.witness
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.take()
	}
}

impl InferenceProgressSink for CacheProbe {
	fn offer(&self, _: InferenceProgress) {}
	fn cache_probe(&self) -> Option<&CacheProbe> {
		Some(self)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::future::{pending, ready};

	#[tokio::test(start_paused = true)]
	async fn the_witness_overlaps_settlement_and_only_the_witness_times_out() {
		use std::sync::{
			Arc,
			atomic::{AtomicBool, Ordering},
		};
		use tokio::time::{Duration, Instant, sleep};
		crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| {
				let start = Instant::now();
				let receipt = settle_with_diagnostic(
					outside,
					Uuid::nil(),
					async {
						sleep(Duration::from_millis(300)).await;
						Ok::<_, ()>(7)
					},
					pending::<Result<(), ()>>(),
				)
				.await;
				assert_eq!(receipt, Ok(7));
				assert_eq!(start.elapsed(), Duration::from_millis(300));

				let events = Arc::new(Mutex::new(Vec::new()));
				let recorded_events = Arc::clone(&events);
				let result = settle_with_diagnostic(
					outside,
					outside,
					Uuid::nil(),
					ready(Ok::<_, ()>(8)),
					async move {
						sleep(Duration::from_millis(40)).await;
						recorded_events.lock().unwrap().push("attempted");
						Err::<(), _>("diagnostic")
					},
				)
				.await;
				assert_eq!(result, Ok(8));
				assert_eq!(*events.lock().unwrap(), ["attempted"]);

				let wrote = Arc::new(AtomicBool::new(false));
				let wrote_flag = Arc::clone(&wrote);
				let failure = settle_with_diagnostic(
					outside,
					outside,
					Uuid::nil(),
					ready(Err::<(), _>("ledger")),
					async move {
						wrote_flag.store(true, Ordering::SeqCst);
						Err::<(), _>("diagnostic")
					},
				)
				.await;
				assert!(wrote.load(Ordering::SeqCst));
				assert_eq!(failure, Err("ledger"));
			},
		))
		.await;
	}

	#[tokio::test(start_paused = true)]
	async fn cache_io_distinguishes_late_storage_from_an_error_without_exposing_it() {
		struct Private;
		assert_eq!(bounded(ready(Ok::<_, Private>(7))).await, Ok(7));
		assert_eq!(
			bounded(ready(Err::<(), _>(Private))).await,
			Err(IoFailure::Store)
		);
		let start = tokio::time::Instant::now();
		assert_eq!(
			bounded(pending::<Result<(), Private>>()).await,
			Err(IoFailure::Timeout)
		);
		assert_eq!(start.elapsed(), std::time::Duration::from_millis(250));
	}
}
