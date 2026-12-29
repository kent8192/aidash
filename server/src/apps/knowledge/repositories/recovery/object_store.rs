//! Stateless multi-Pod Built-in Memory revocation ledger backed by Object Storage (ADR 0276).
//!
//! `homes/{sha256(home)}/epoch.cbor` is written once (`ifGenerationMatch=0` / `If-None-Match: *`)
//! and never overwritten. `homes/{sha256(home)}/ledger.cbor` is updated via conditional
//! generation / ETag Compare-And-Swap (`put_if_generation`).
//!
//! Every Built-in Memory operation verifies `head_generation` against Object Storage and
//! downloads `ledger.cbor` only when the generation changed, eliminating any multi-Pod
//! stale-cache window while keeping steady-state reads metadata-only. Repeated checks
//! within a single Run step reuse the step-scoped `tokio::task_local!` snapshot, which is
//! invalidated immediately if the step itself records a withdrawal.
use super::{decode, encode, history};
use crate::{Error, Result};
use aidash_application::ports::memory::{MemoryRecovery, objects::RecoveryObjects};
use aidash_domain::memory::{documents::SourceRevocationKind, recovery::Ledger};
use std::{
	cell::RefCell,
	collections::{BTreeMap, BTreeSet},
	future::Future,
	sync::Arc,
};
use tokio::sync::RwLock;
use uuid::Uuid;

const CAS_RETRIES: usize = 16;

#[derive(Clone)]
struct CachedLedger {
	epoch: Uuid,
	generation: String,
	ledger: Arc<Ledger>,
}

tokio::task_local! {
	static STEP_RECOVERY_MEMO: RefCell<BTreeMap<String, CachedLedger>>;
}

/// Scope one Built-in Memory step so repeated `require_serving` and `withdrawals`
/// checks within that single step reuse one verified Object Storage generation check.
pub(crate) async fn with_step_memo<F, T>(work: F) -> T
where
	F: Future<Output = T>,
{
	if STEP_RECOVERY_MEMO.try_with(|_| ()).is_ok() {
		work.await
	} else {
		STEP_RECOVERY_MEMO
			.scope(RefCell::new(BTreeMap::new()), work)
			.await
	}
}

#[derive(Clone)]
pub(crate) struct ObjectStorageRecovery {
	objects: Arc<dyn RecoveryObjects>,
	home: String,
	prefix: String,
	cached: Arc<RwLock<Option<CachedLedger>>>,
}

impl ObjectStorageRecovery {
	pub fn new(home: String, objects: Arc<dyn RecoveryObjects>) -> Result<Self> {
		if home.trim().is_empty() {
			return Err(Error::Invalid(
				"memory recovery needs a non-empty Home identity".into(),
			));
		}
		let prefix = format!("homes/{}", history::digest(home.as_bytes()));
		Ok(Self {
			objects,
			home,
			prefix,
			cached: Arc::new(RwLock::new(None)),
		})
	}

	pub fn from_env(home: String) -> Result<Option<Self>> {
		if let Some(bucket) = std::env::var("AIDASH_MEMORY_RECOVERY_BUCKET")
			.ok()
			.filter(|value| !value.trim().is_empty())
		{
			let objects = Arc::new(aidash_integrations::recovery::GcsObjects::new(bucket)?);
			return Ok(Some(Self::new(home, objects)?));
		}
		if let Some(bucket) = std::env::var("AIDASH_MEMORY_RECOVERY_S3_BUCKET")
			.ok()
			.filter(|value| !value.trim().is_empty())
		{
			let objects =
				Arc::new(aidash_integrations::recovery::ObjectStoreRecoveryObjects::s3(&bucket)?);
			return Ok(Some(Self::new(home, objects)?));
		}
		Ok(None)
	}

	fn epoch_key(&self) -> String {
		format!("{}/epoch.cbor", self.prefix)
	}

	pub(super) fn ledger_key(&self) -> String {
		format!("{}/ledger.cbor", self.prefix)
	}

	fn step_memo_get(&self) -> Option<CachedLedger> {
		STEP_RECOVERY_MEMO
			.try_with(|cell| cell.borrow().get(&self.prefix).cloned())
			.ok()
			.flatten()
	}

	fn step_memo_put(&self, entry: CachedLedger) {
		let _ = STEP_RECOVERY_MEMO.try_with(|cell| {
			cell.borrow_mut().insert(self.prefix.clone(), entry);
		});
	}

	fn step_memo_clear(&self) {
		let _ = STEP_RECOVERY_MEMO.try_with(|cell| {
			cell.borrow_mut().remove(&self.prefix);
		});
	}

	async fn read_epoch(&self, known: Option<Uuid>) -> Result<Uuid> {
		if let Some(epoch) = known {
			return Ok(epoch);
		}
		let object = self
			.objects
			.get(&self.epoch_key(), None)
			.await
			.map_err(|_| Error::SemanticUnavailable)?
			.ok_or(Error::SemanticUnavailable)?;
		let epoch: Uuid = decode(&object.bytes)?;
		if epoch.is_nil() {
			return Err(Error::Internal(
				"memory recovery epoch must not be nil".into(),
			));
		}
		Ok(epoch)
	}

	fn validate_ledger(&self, ledger: &Ledger, expected_epoch: Uuid) -> Result<()> {
		if ledger.epoch != expected_epoch {
			return Err(Error::Internal(
				"memory recovery ledger is inconsistent".into(),
			));
		}
		ledger.validate(&self.home)?;
		if !ledger.units.is_empty() {
			return Err(Error::SemanticUnavailable);
		}
		Ok(())
	}

	/// Verify metadata generation on Object Storage and download `ledger.cbor`
	/// only when its generation changed since the last verified snapshot.
	pub async fn load_fresh(&self) -> Result<Arc<Ledger>> {
		if let Some(memoized) = self.step_memo_get() {
			return Ok(memoized.ledger);
		}
		let current_generation = self
			.objects
			.head_generation(&self.ledger_key())
			.await
			.map_err(|_| Error::SemanticUnavailable)?
			.ok_or(Error::SemanticUnavailable)?;

		let known_epoch = {
			let guard = self.cached.read().await;
			if let Some(cached) = guard.as_ref() {
				if cached.generation == current_generation {
					self.step_memo_put(cached.clone());
					return Ok(cached.ledger.clone());
				}
				Some(cached.epoch)
			} else {
				None
			}
		};

		let epoch = self.read_epoch(known_epoch).await?;
		let object = match self
			.objects
			.get(&self.ledger_key(), Some(&current_generation))
			.await
			.map_err(|_| Error::SemanticUnavailable)?
		{
			Some(object) => object,
			None => self
				.objects
				.get(&self.ledger_key(), None)
				.await
				.map_err(|_| Error::SemanticUnavailable)?
				.ok_or(Error::SemanticUnavailable)?,
		};
		let ledger: Ledger = decode(&object.bytes)?;
		self.validate_ledger(&ledger, epoch)?;
		let entry = CachedLedger {
			epoch,
			generation: object.generation,
			ledger: Arc::new(ledger),
		};
		*self.cached.write().await = Some(entry.clone());
		self.step_memo_put(entry.clone());
		Ok(entry.ledger)
	}

	pub async fn initialize(&self) -> Result<()> {
		if self
			.objects
			.head_generation(&self.epoch_key())
			.await?
			.is_some()
			|| self
				.objects
				.head_generation(&self.ledger_key())
				.await?
				.is_some()
		{
			return Err(Error::Conflict(
				"external memory ledger already exists; never replace its epoch".into(),
			));
		}
		let ledger = Ledger::new(self.home.clone());
		let epoch_bytes = encode(&ledger.epoch)?;
		let ledger_bytes = encode(&ledger)?;
		self.objects
			.put_if_generation(&self.epoch_key(), None, &epoch_bytes)
			.await
			.map_err(|error| match error {
				aidash_application::Error::Conflict(_) => Error::Conflict(
					"external memory ledger already exists; never replace its epoch".into(),
				),
				other => other.into(),
			})?;
		let generation = self
			.objects
			.put_if_generation(&self.ledger_key(), None, &ledger_bytes)
			.await?;
		let entry = CachedLedger {
			epoch: ledger.epoch,
			generation,
			ledger: Arc::new(ledger),
		};
		*self.cached.write().await = Some(entry.clone());
		self.step_memo_put(entry);
		Ok(())
	}

	pub async fn initialize_if_missing(&self) -> Result<()> {
		let has_epoch = self
			.objects
			.head_generation(&self.epoch_key())
			.await?
			.is_some();
		let has_ledger = self
			.objects
			.head_generation(&self.ledger_key())
			.await?
			.is_some();
		if has_epoch || has_ledger {
			self.step_memo_clear();
			self.load_fresh().await?;
			Ok(())
		} else {
			self.initialize().await
		}
	}

	pub async fn gate(&self, restoring: bool, expected_epoch: Uuid) -> Result<Ledger> {
		self.step_memo_clear();
		for _ in 0..CAS_RETRIES {
			let known_epoch = self.cached.read().await.as_ref().map(|c| c.epoch);
			let epoch = self.read_epoch(known_epoch).await?;
			let object = self
				.objects
				.get(&self.ledger_key(), None)
				.await
				.map_err(|_| Error::SemanticUnavailable)?
				.ok_or(Error::SemanticUnavailable)?;
			let mut ledger: Ledger = decode(&object.bytes)?;
			self.validate_ledger(&ledger, epoch)?;
			if ledger.epoch != expected_epoch {
				return Err(Error::Conflict("memory recovery epoch changed".into()));
			}
			ledger.restoring = restoring;
			let bytes = encode(&ledger)?;
			match self
				.objects
				.put_if_generation(&self.ledger_key(), Some(&object.generation), &bytes)
				.await
			{
				Ok(new_generation) => {
					let entry = CachedLedger {
						epoch,
						generation: new_generation,
						ledger: Arc::new(ledger.clone()),
					};
					*self.cached.write().await = Some(entry.clone());
					self.step_memo_put(entry);
					return Ok(ledger);
				}
				Err(aidash_application::Error::Conflict(_)) => continue,
				Err(other) => return Err(other.into()),
			}
		}
		Err(Error::Conflict(
			"memory recovery ledger contention exceeded retry budget".into(),
		))
	}
}

#[async_trait::async_trait]
impl MemoryRecovery for ObjectStorageRecovery {
	async fn verify(&self) -> aidash_application::Result<()> {
		self.step_memo_clear();
		if let Err(err) = self.load_fresh().await {
			super::history::notify_closed("verification_failed");
			return Err(err.into());
		}
		Ok(())
	}

	fn objects(&self) -> Option<Arc<dyn RecoveryObjects>> {
		Some(self.objects.clone())
	}

	async fn require_serving(&self) -> aidash_application::Result<()> {
		let ledger = self
			.load_fresh()
			.await
			.map_err(|_| aidash_application::Error::SemanticUnavailable)?;
		if ledger.restoring {
			return Err(aidash_application::Error::MemoryClosed);
		}
		Ok(())
	}

	async fn withdrawals(
		&self,
		sources: &BTreeSet<Uuid>,
	) -> aidash_application::Result<BTreeMap<Uuid, Vec<SourceRevocationKind>>> {
		let ledger = self.load_fresh().await?;
		if ledger.restoring {
			return Err(aidash_application::Error::MemoryClosed);
		}
		Ok(sources
			.iter()
			.map(|id| (*id, ledger.withdrawals.get(id).cloned().unwrap_or_default()))
			.collect())
	}

	async fn withdraw(
		&self,
		source: Uuid,
		prior: &[SourceRevocationKind],
		kind: &SourceRevocationKind,
	) -> aidash_application::Result<()> {
		self.step_memo_clear();
		for _ in 0..CAS_RETRIES {
			let known_epoch = self.cached.read().await.as_ref().map(|c| c.epoch);
			let epoch = self.read_epoch(known_epoch).await?;
			let object = self
				.objects
				.get(&self.ledger_key(), None)
				.await
				.map_err(|_| aidash_application::Error::SemanticUnavailable)?
				.ok_or(aidash_application::Error::SemanticUnavailable)?;
			let mut ledger: Ledger = decode(&object.bytes)?;
			self.validate_ledger(&ledger, epoch)?;
			if ledger.restoring {
				return Err(aidash_application::Error::MemoryClosed);
			}
			let log = ledger.withdrawals.entry(source).or_default();
			if log.as_slice() != prior {
				if log.split_last() == Some((kind, prior)) {
					let entry = CachedLedger {
						epoch,
						generation: object.generation,
						ledger: Arc::new(ledger),
					};
					*self.cached.write().await = Some(entry.clone());
					self.step_memo_put(entry);
					return Ok(());
				}
				return Err(aidash_application::Error::MemoryClosed);
			}
			log.push(kind.clone());
			ledger.validate(&self.home)?;
			let bytes = encode(&ledger)?;
			match self
				.objects
				.put_if_generation(&self.ledger_key(), Some(&object.generation), &bytes)
				.await
			{
				Ok(new_generation) => {
					let entry = CachedLedger {
						epoch,
						generation: new_generation,
						ledger: Arc::new(ledger),
					};
					*self.cached.write().await = Some(entry.clone());
					self.step_memo_put(entry);
					return Ok(());
				}
				Err(aidash_application::Error::Conflict(_)) => continue,
				Err(_) => return Err(aidash_application::Error::SemanticUnavailable),
			}
		}
		Err(aidash_application::Error::MemoryClosed)
	}

	async fn epoch(&self) -> aidash_application::Result<Uuid> {
		Ok(self.load_fresh().await?.epoch)
	}
}
