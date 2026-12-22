//! The process budget for archive spools and blocking archive work (ADR 0239
//! section 4).
//!
//! A standalone interface: when the #1957 / ADR 0228 resource budget lands,
//! it implements [`ArchiveBudget`] and replaces [`shared`] without touching
//! the archive engine.
use crate::{Error, Result};
use async_trait::async_trait;
use std::{
	path::{Path, PathBuf},
	sync::{Arc, LazyLock},
	time::Duration,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The directory the spools live in: a volume of its own in a Pod, whose
/// `/tmp` is far smaller than one checkpoint. Unset, spools go to the host's
/// temporary directory.
const SPOOL_DIR: &str = "AIDASH_ARCHIVE_SPOOL_DIR";
/// Spool bytes one process may hold at once.
const SPOOL_BYTES: &str = "AIDASH_ARCHIVE_SPOOL_BYTES";
/// Spool files one process may hold open at once.
const SPOOL_FILES: &str = "AIDASH_ARCHIVE_SPOOL_FILES";
/// Used when neither the directory nor its size is configured. It admits
/// several multi-gigabyte checkpoints (#2101 saw 1.81 GB).
const DEFAULT_SPOOL_BYTES: u64 = 16 << 30;
/// Every open spool also buffers up to one 1 MiB chunk, so this bounds file
/// descriptors and 32 MiB of a worker's memory.
const DEFAULT_SPOOL_FILES: usize = 32;
/// Blocking archive operations at once unless `AIDASH_ARCHIVE_BLOCKING_OPS`
/// says otherwise.
const DEFAULT_BLOCKING_OPS: usize = 4;
/// How long a spool waits for bytes another spool holds unless
/// `AIDASH_ARCHIVE_SPOOL_WAIT_SECONDS` says otherwise.
const DEFAULT_SPOOL_WAIT: Duration = Duration::from_secs(120);
/// How long a stream may take to deliver its next 1 MiB, or to end. Shorter than
/// [`DEFAULT_SPOOL_WAIT`], so an archive that waits for a growth turn outlasts
/// one stalled stream that holds it.
const STREAM_STALL: Duration = Duration::from_secs(60);

/// Budget held until dropped. Whoever owns the lease owns the budget: a
/// blocking closure that captures it keeps it until the closure exits.
pub(crate) struct BudgetLease {
	_held: Box<dyn Send + Sync>,
}

/// The right to grow a spool whose length is not known in advance.
pub(crate) struct GrowthTurn {
	_held: BudgetLease,
}

/// Limits on spool bytes, open spool files and concurrent blocking archive
/// operations.
///
/// No spool waits for bytes that another unfinished spool holds while it
/// holds bytes itself. A measured spool takes all of its bytes at once, and
/// only the owner of the one [`GrowthTurn`] takes them piece by piece. Every
/// spool takes its file before its bytes, so a holder of bytes never waits
/// for a file either. Whoever waits is therefore waiting for spools that can
/// finish. One caller must not hold a spool while it asks for another.
#[async_trait]
pub(crate) trait ArchiveBudget: Send + Sync {
	/// Where spool files are created; `None` is the host's temporary
	/// directory.
	fn spool_dir(&self) -> Option<&Path>;
	/// The largest spool one archive may hold.
	fn spool_capacity(&self) -> u64;
	/// One open spool file, for as long as the file lives.
	async fn spool_file(&self) -> Result<BudgetLease>;
	/// Reserve all the bytes of a spool of known length. Any amount up to
	/// [`ArchiveBudget::spool_capacity`] is valid; more fails at once. Waits a
	/// bounded time for other spools to release theirs, then reports the
	/// budget exhausted as a retryable [`Error::Unavailable`].
	async fn reserve_spool(&self, bytes: u64) -> Result<BudgetLease>;
	/// The turn to fill a spool of unknown length, held until it is full.
	async fn growth_turn(&self) -> Result<GrowthTurn>;
	/// Reserve `bytes` more for the spool that owns `turn`.
	async fn grow_spool(&self, turn: &GrowthTurn, bytes: u64) -> Result<BudgetLease>;
	/// How long a spooled stream may take to deliver one more chunk before it
	/// counts as stalled and gives its budget back.
	fn stream_stall(&self) -> Duration;
	/// One slot for a blocking archive operation.
	async fn blocking_slot(&self) -> Result<BudgetLease>;
}

/// [`ArchiveBudget`] backed by semaphores.
pub(crate) struct SemaphoreBudget {
	dir: Option<PathBuf>,
	files: Arc<Semaphore>,
	file_limit: usize,
	spool: Arc<Semaphore>,
	capacity: u64,
	/// Owned by whoever may wait for `spool`: a waiting acquisition already
	/// keeps the permits that were free, so a second waiter could keep the
	/// rest and neither would proceed.
	waiting: Arc<tokio::sync::Mutex<()>>,
	slots: Arc<Semaphore>,
	#[cfg(test)]
	slot_count: usize,
	wait: Duration,
	stall: Duration,
}

impl SemaphoreBudget {
	pub(crate) fn new(spool_bytes: u64, blocking_ops: usize, wait: Duration) -> Self {
		let capacity = spool_bytes.min(Semaphore::MAX_PERMITS as u64);
		let blocking_ops = blocking_ops.max(1);
		Self {
			dir: None,
			files: Arc::new(Semaphore::new(DEFAULT_SPOOL_FILES)),
			file_limit: DEFAULT_SPOOL_FILES,
			spool: Arc::new(Semaphore::new(capacity as usize)),
			capacity,
			waiting: Arc::new(tokio::sync::Mutex::new(())),
			slots: Arc::new(Semaphore::new(blocking_ops)),
			#[cfg(test)]
			slot_count: blocking_ops,
			wait,
			stall: STREAM_STALL,
		}
	}

	/// Give up on a stream that delivers no chunk for `stall`.
	#[cfg(test)]
	pub(crate) fn stalling_after(mut self, stall: Duration) -> Self {
		self.stall = stall;
		self
	}

	/// Keep at most `files` spool files open.
	pub(crate) fn with_files(mut self, files: usize) -> Self {
		let files = files.max(1);
		self.files = Arc::new(Semaphore::new(files));
		self.file_limit = files;
		self
	}

	/// Create the spool files in `dir`.
	pub(crate) fn in_dir(mut self, dir: Option<PathBuf>) -> Self {
		self.dir = dir;
		self
	}

	fn from_env() -> Self {
		Self::new(
			setting(SPOOL_BYTES, DEFAULT_SPOOL_BYTES),
			setting("AIDASH_ARCHIVE_BLOCKING_OPS", DEFAULT_BLOCKING_OPS),
			Duration::from_secs(setting(
				"AIDASH_ARCHIVE_SPOOL_WAIT_SECONDS",
				DEFAULT_SPOOL_WAIT.as_secs(),
			)),
		)
		.with_files(setting(SPOOL_FILES, DEFAULT_SPOOL_FILES))
		.in_dir(spool_dir())
	}

	/// Take `bytes` permits, one per byte, so the budget accounts exact bytes.
	/// The caller owns `waiting`, which makes it the only waiter: it keeps the
	/// permits it already has and gets every one that is released. A single
	/// acquisition covers at most `u32::MAX` bytes, so a larger reservation
	/// holds several permits. After a timeout they all return.
	async fn acquire(&self, bytes: u64) -> Result<BudgetLease> {
		let acquire = async {
			let mut held: Vec<OwnedSemaphorePermit> = Vec::new();
			let mut remaining = bytes;
			while remaining > 0 {
				let chunk = remaining.min(u64::from(u32::MAX)) as u32;
				held.push(self.spool.clone().acquire_many_owned(chunk).await?);
				remaining -= u64::from(chunk);
			}
			Ok::<_, tokio::sync::AcquireError>(held)
		};
		match tokio::time::timeout(self.wait, acquire).await {
			Ok(Ok(permits)) => Ok(BudgetLease {
				_held: Box::new(permits),
			}),
			Ok(Err(_)) => Err(Error::Internal("archive spool budget closed".into())),
			Err(_) => Err(self.exhausted()),
		}
	}

	/// Take `bytes` permits if all of them are free now.
	fn try_acquire(&self, bytes: u64) -> Option<BudgetLease> {
		let mut held: Vec<OwnedSemaphorePermit> = Vec::new();
		let mut remaining = bytes;
		while remaining > 0 {
			let chunk = remaining.min(u64::from(u32::MAX)) as u32;
			held.push(self.spool.clone().try_acquire_many_owned(chunk).ok()?);
			remaining -= u64::from(chunk);
		}
		Some(BudgetLease {
			_held: Box::new(held),
		})
	}

	fn exhausted(&self) -> Error {
		Error::Unavailable(format!(
			"the {}-byte archive spool budget ({SPOOL_BYTES}) is exhausted; retry when other archives finish",
			self.capacity
		))
	}

	/// Spool bytes currently reserved.
	#[cfg(test)]
	pub(crate) fn reserved_bytes(&self) -> u64 {
		self.capacity - self.spool.available_permits() as u64
	}

	/// Spool files currently open or admitted.
	#[cfg(test)]
	pub(crate) fn open_files(&self) -> usize {
		self.file_limit - self.files.available_permits()
	}

	/// Blocking operations currently running or admitted.
	#[cfg(test)]
	pub(crate) fn busy_slots(&self) -> usize {
		self.slot_count - self.slots.available_permits()
	}
}

fn spool_dir() -> Option<PathBuf> {
	std::env::var_os(SPOOL_DIR)
		.filter(|dir| !dir.is_empty())
		.map(PathBuf::from)
}

/// Refuse a spool volume whose size is not stated: the default budget is
/// larger than a Pod's volume, and filling one evicts the Pod.
pub(crate) fn check_settings() -> Result<()> {
	let Some(dir) = spool_dir() else {
		return Ok(());
	};
	let bytes = std::env::var(SPOOL_BYTES).unwrap_or_default();
	if bytes.trim().parse::<u64>().is_ok_and(|bytes| bytes > 0) {
		return Ok(());
	}
	Err(Error::Invalid(format!(
		"{SPOOL_DIR} is {}, so {SPOOL_BYTES} must state the volume's size as a positive number of bytes; it is {bytes:?}",
		dir.display()
	)))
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
	fn spool_dir(&self) -> Option<&Path> {
		self.dir.as_deref()
	}

	fn spool_capacity(&self) -> u64 {
		self.capacity
	}

	async fn spool_file(&self) -> Result<BudgetLease> {
		match tokio::time::timeout(self.wait, self.files.clone().acquire_owned()).await {
			Ok(Ok(permit)) => Ok(BudgetLease {
				_held: Box::new(permit),
			}),
			Ok(Err(_)) => Err(Error::Internal("archive spool files closed".into())),
			Err(_) => Err(Error::Unavailable(format!(
				"all {} archive spool files ({SPOOL_FILES}) are open; retry when other archives finish",
				self.file_limit
			))),
		}
	}

	async fn reserve_spool(&self, bytes: u64) -> Result<BudgetLease> {
		if bytes > self.capacity {
			return Err(Error::Unavailable(format!(
				"Task Layer archive needs more than the {} byte archive spool budget ({SPOOL_BYTES})",
				self.capacity
			)));
		}
		if let Some(lease) = self.try_acquire(bytes) {
			return Ok(lease);
		}
		let Ok(_waiting) = tokio::time::timeout(self.wait, self.waiting.lock()).await else {
			return Err(self.exhausted());
		};
		self.acquire(bytes).await
	}

	async fn growth_turn(&self) -> Result<GrowthTurn> {
		match tokio::time::timeout(self.wait, self.waiting.clone().lock_owned()).await {
			Ok(turn) => Ok(GrowthTurn {
				_held: BudgetLease {
					_held: Box::new(turn),
				},
			}),
			Err(_) => Err(Error::Unavailable(
				"another archive of unknown length is being spooled or waits for spool bytes; retry when it finishes"
					.into(),
			)),
		}
	}

	async fn grow_spool(&self, _turn: &GrowthTurn, bytes: u64) -> Result<BudgetLease> {
		self.acquire(bytes).await
	}

	fn stream_stall(&self) -> Duration {
		self.stall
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
