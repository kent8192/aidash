//! The process budget for archive spools and blocking archive work (ADR 0239
//! section 4).
//!
//! A standalone interface: when the #1957 / ADR 0228 resource budget lands,
//! it implements [`ArchiveBudget`] and replaces [`shared`] without touching
//! the archive engine.
use crate::{Error, Result};
use async_trait::async_trait;
use std::{
	sync::{Arc, LazyLock},
	time::Duration,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Spool bytes one process may hold at once unless
/// `AIDASH_ARCHIVE_SPOOL_BYTES` says otherwise. It admits several
/// multi-gigabyte checkpoints (#2101 saw 1.81 GB).
const DEFAULT_SPOOL_BYTES: u64 = 16 << 30;
/// Blocking archive operations at once unless `AIDASH_ARCHIVE_BLOCKING_OPS`
/// says otherwise.
const DEFAULT_BLOCKING_OPS: usize = 4;
/// How long a spool waits for bytes another spool holds unless
/// `AIDASH_ARCHIVE_SPOOL_WAIT_SECONDS` says otherwise.
const DEFAULT_SPOOL_WAIT: Duration = Duration::from_secs(120);

/// Budget held until dropped. Whoever owns the lease owns the budget: a
/// blocking closure that captures it keeps it until the closure exits.
pub(crate) struct BudgetLease {
	_held: Box<dyn Send + Sync>,
}

/// Limits on spool bytes and concurrent blocking archive operations.
#[async_trait]
pub(crate) trait ArchiveBudget: Send + Sync {
	/// The largest spool one archive may hold.
	fn spool_capacity(&self) -> u64;
	/// Reserve `bytes` more spool bytes. Any amount up to
	/// [`ArchiveBudget::spool_capacity`] is valid; more fails at once. Waits a
	/// bounded time for other spools to release theirs, then reports the
	/// budget exhausted as a retryable [`Error::Unavailable`].
	async fn reserve_spool(&self, bytes: u64) -> Result<BudgetLease>;
	/// One slot for a blocking archive operation.
	async fn blocking_slot(&self) -> Result<BudgetLease>;
}

/// [`ArchiveBudget`] backed by two semaphores.
pub(crate) struct SemaphoreBudget {
	spool: Arc<Semaphore>,
	capacity: u64,
	/// Serializes reservations larger than one semaphore acquisition.
	large: tokio::sync::Mutex<()>,
	slots: Arc<Semaphore>,
	#[cfg(test)]
	slot_count: usize,
	wait: Duration,
}

impl SemaphoreBudget {
	pub(crate) fn new(spool_bytes: u64, blocking_ops: usize, wait: Duration) -> Self {
		let capacity = spool_bytes.min(Semaphore::MAX_PERMITS as u64);
		let blocking_ops = blocking_ops.max(1);
		Self {
			spool: Arc::new(Semaphore::new(capacity as usize)),
			capacity,
			large: tokio::sync::Mutex::new(()),
			slots: Arc::new(Semaphore::new(blocking_ops)),
			#[cfg(test)]
			slot_count: blocking_ops,
			wait,
		}
	}

	fn from_env() -> Self {
		Self::new(
			setting("AIDASH_ARCHIVE_SPOOL_BYTES", DEFAULT_SPOOL_BYTES),
			setting("AIDASH_ARCHIVE_BLOCKING_OPS", DEFAULT_BLOCKING_OPS),
			Duration::from_secs(setting(
				"AIDASH_ARCHIVE_SPOOL_WAIT_SECONDS",
				DEFAULT_SPOOL_WAIT.as_secs(),
			)),
		)
	}

	/// Spool bytes currently reserved.
	#[cfg(test)]
	pub(crate) fn reserved_bytes(&self) -> u64 {
		self.capacity - self.spool.available_permits() as u64
	}

	/// Blocking operations currently running or admitted.
	#[cfg(test)]
	pub(crate) fn busy_slots(&self) -> usize {
		self.slot_count - self.slots.available_permits()
	}
}

/// A positive setting from the environment, or `default` when it is unset or
/// invalid (logged).
fn setting<T: std::str::FromStr + PartialOrd + Default + Copy>(name: &str, default: T) -> T {
	match std::env::var(name) {
		Ok(value) => match value.trim().parse::<T>() {
			Ok(parsed) if parsed > T::default() => parsed,
			_ => {
				tracing::warn!(setting = name, %value, "ignoring invalid archive budget setting");
				default
			}
		},
		Err(_) => default,
	}
}

#[async_trait]
impl ArchiveBudget for SemaphoreBudget {
	fn spool_capacity(&self) -> u64 {
		self.capacity
	}

	async fn reserve_spool(&self, bytes: u64) -> Result<BudgetLease> {
		if bytes > self.capacity {
			return Err(Error::Unavailable(format!(
				"Task Layer archive needs more than the {} byte archive spool budget",
				self.capacity
			)));
		}
		// One permit per byte, so the budget accounts exact bytes. A single
		// acquisition, and a single permit (whose count is a `u32`), covers at
		// most `u32::MAX` bytes, so a larger reservation holds several permits.
		// Only one such reservation gathers chunks at a time, so two of them
		// cannot each hold part of the budget while waiting for the rest. The
		// timeout covers every chunk, and the chunks taken before a timeout are
		// dropped with it, returning what they held.
		let acquire = async {
			let _large = if bytes > u64::from(u32::MAX) {
				Some(self.large.lock().await)
			} else {
				None
			};
			let mut held: Vec<OwnedSemaphorePermit> = Vec::new();
			let mut remaining = bytes;
			loop {
				let chunk = remaining.min(u64::from(u32::MAX)) as u32;
				held.push(self.spool.clone().acquire_many_owned(chunk).await?);
				remaining -= u64::from(chunk);
				if remaining == 0 {
					break Ok::<_, tokio::sync::AcquireError>(held);
				}
			}
		};
		match tokio::time::timeout(self.wait, acquire).await {
			Ok(Ok(permit)) => Ok(BudgetLease {
				_held: Box::new(permit),
			}),
			Ok(Err(_)) => Err(Error::Internal("archive spool budget closed".into())),
			Err(_) => Err(Error::Unavailable(
				"archive spool budget exhausted; retry when other archives finish".into(),
			)),
		}
	}

	async fn blocking_slot(&self) -> Result<BudgetLease> {
		let permit = self
			.slots
			.clone()
			.acquire_owned()
			.await
			.map_err(|_| Error::Internal("blocking archive budget closed".into()))?;
		Ok(BudgetLease {
			_held: Box::new(permit),
		})
	}
}

static SHARED: LazyLock<Arc<dyn ArchiveBudget>> =
	LazyLock::new(|| Arc::new(SemaphoreBudget::from_env()));

/// The process-wide archive budget.
pub(crate) fn shared() -> Arc<dyn ArchiveBudget> {
	SHARED.clone()
}
