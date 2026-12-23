//! Fsynced, independently retained CBOR fences and a persistent restore serving gate.
use crate::{Error, Result};
use aidash_application::ports::memory::MemoryRecovery;
use aidash_domain::memory::{
	Unit,
	documents::SourceRevocationKind,
	recovery::{Fence, Ledger},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
	collections::{BTreeMap, BTreeSet},
	fs::{File, OpenOptions, TryLockError},
	io::{Read, Write},
	path::{Path, PathBuf},
};

pub(crate) mod history;

const MAGIC: &[u8; 8] = b"AIDMEM01";
pub(crate) const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UnitFence {
	epoch: uuid::Uuid,
	id: uuid::Uuid,
	fence: Fence,
}
#[derive(Clone)]
pub(crate) struct FileRecovery {
	independent: Option<std::sync::Arc<history::HistoryStore>>,
	verified: std::sync::Arc<std::sync::atomic::AtomicBool>,
	required: bool,
	pub directory: PathBuf,
	pub home: String,
}
impl FileRecovery {
	pub fn new(directory: PathBuf, home: String) -> Result<Self> {
		if !directory.is_absolute() || home.trim().is_empty() {
			return Err(Error::Invalid(
				"memory recovery needs an absolute external directory and Home identity".into(),
			));
		}
		Ok(Self {
			directory,
			home,
			independent: None,
			verified: Default::default(),
			required: false,
		})
	}
	fn lock_file(&self) -> Result<File> {
		// Do not create directories during serving. Initialization is explicit;
		// a missing external volume/ledger is a closed gate, never a fresh epoch.
		let mut options = OpenOptions::new();
		options.read(true).write(true).create(true).truncate(false);
		#[cfg(unix)]
		{
			use std::os::unix::fs::OpenOptionsExt;
			options.mode(0o600);
		}
		let file = options
			.open(self.directory.join("ledger.lock"))
			.map_err(storage_error)?;
		Ok(file)
	}
	fn lock_wait(&self) -> Result<File> {
		let file = self.lock_file()?;
		file.lock().map_err(storage_error)?;
		Ok(file)
	}
	fn lock(&self) -> Result<File> {
		if !self.protection_requested()? {
			return self.lock_wait();
		}
		let file = self.lock_file()?;
		file.try_lock().map_err(|_| Error::SemanticUnavailable)?;
		Ok(file)
	}
	/// Readers of the ledger share it. Only a writer or a restore excludes them.
	fn read_lock(&self) -> Result<File> {
		let file = self.lock_file()?;
		if self.protection_requested()? {
			file.try_lock_shared()
				.map_err(|_| Error::SemanticUnavailable)?;
		} else {
			file.lock_shared().map_err(storage_error)?;
		}
		Ok(file)
	}
	// A serving transaction may already hold SQL locks. Competing with
	// restore or another publication must release them before retry. The
	// management paths can still wait before taking database ownership.
	fn serving_lock(&self) -> Result<File> {
		let file = self.lock_file()?;
		file.try_lock().map_err(closed_while_busy)?;
		Ok(file)
	}
	fn serving_read_lock(&self) -> Result<File> {
		let file = self.lock_file()?;
		file.try_lock_shared().map_err(closed_while_busy)?;
		Ok(file)
	}
	pub fn load(&self) -> Result<Ledger> {
		let _guard = self.lock()?;
		self.load_units_locked(self.load_locked()?)
	}
	fn load_units_locked(&self, mut ledger: Ledger) -> Result<Ledger> {
		for entry in std::fs::read_dir(self.directory.join("units")).map_err(storage_error)? {
			let path = entry.map_err(storage_error)?.path();
			if path.extension().is_none_or(|extension| extension != "cbor") {
				continue;
			}
			let record: UnitFence = read(&path)?;
			if record.epoch != ledger.epoch || self.unit_path(record.id) != path {
				return Err(Error::Internal(
					"memory recovery ledger is inconsistent".into(),
				));
			}
			ledger.units.insert(record.id, record.fence);
		}
		ledger.validate(&self.home)?;
		Ok(ledger)
	}
	fn unit_path(&self, id: uuid::Uuid) -> PathBuf {
		self.directory.join("units").join(format!("{id}.cbor"))
	}
	fn unit_locked(&self, ledger: &Ledger, id: uuid::Uuid) -> Result<Option<Fence>> {
		let path = self.unit_path(id);
		if !path.try_exists().map_err(storage_error)? {
			return Ok(None);
		}
		let record: UnitFence = read(&path)?;
		if record.id != id || record.epoch != ledger.epoch {
			return Err(Error::Internal(
				"memory recovery ledger is inconsistent".into(),
			));
		}
		let mut selected = Ledger::new(self.home.clone());
		selected.units.insert(id, record.fence.clone());
		selected.validate(&self.home)?;
		Ok(Some(record.fence))
	}
	fn observe_locked(&self, metadata: &Ledger, units: &[Unit]) -> Result<()> {
		let mut selected = Ledger::new(self.home.clone());
		selected.epoch = metadata.epoch;
		for unit in units {
			if let Some(fence) = self.unit_locked(metadata, unit.id)? {
				selected.units.insert(unit.id, fence);
			}
			selected.observe(unit)?;
		}
		// Validate the whole batch first. Every shard is fsynced before SQL commit;
		// a partial filesystem failure can only leave conservative revision floors.
		for (id, fence) in selected.units {
			atomic_write(
				&self.unit_path(id),
				&UnitFence {
					epoch: metadata.epoch,
					id,
					fence,
				},
			)?;
		}
		Ok(())
	}
	fn load_locked(&self) -> Result<Ledger> {
		let ledger: Ledger = read(&self.directory.join("ledger.cbor"))?;
		let epoch: uuid::Uuid = read(&self.directory.join("epoch.cbor"))?;
		if ledger.epoch != epoch {
			return Err(Error::Internal(
				"memory recovery ledger is inconsistent".into(),
			));
		}
		ledger.validate(&self.home)?;
		if !ledger.units.is_empty() {
			return Err(Error::SemanticUnavailable);
		}
		if !self.directory.join("units").is_dir() {
			return Err(Error::SemanticUnavailable);
		}
		Ok(ledger)
	}
	pub async fn initialize(&self, units: &[Unit]) -> Result<()> {
		std::fs::create_dir_all(&self.directory).map_err(storage_error)?;
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			std::fs::set_permissions(&self.directory, std::fs::Permissions::from_mode(0o700))
				.map_err(storage_error)?;
		}
		let _guard = self.waiting_lock().await?;
		if self.directory.join("ledger.cbor").exists() || self.directory.join("epoch.cbor").exists()
		{
			return Err(Error::Conflict(
				"external memory ledger already exists; never replace its epoch".into(),
			));
		}
		let mut ledger = Ledger::new(self.home.clone());
		for unit in units {
			ledger.observe(unit)?;
		}
		if self.protection_requested()? {
			self.initialize_publication(&ledger).await?;
		}
		let mut metadata = ledger.clone();
		metadata.units.clear();
		std::fs::create_dir_all(self.directory.join("units")).map_err(storage_error)?;
		// A crash after this permanent anchor leaves a closed gate. Initialization
		// can never replace a prior epoch when its ledger file is missing.
		atomic_write(&self.directory.join("epoch.cbor"), &ledger.epoch)?;
		atomic_write(&self.directory.join("ledger.cbor"), &metadata)?;
		self.observe_locked(&metadata, units)
	}
	pub fn gate(&self, restoring: bool, epoch: uuid::Uuid) -> Result<Ledger> {
		let _guard = self.lock()?;
		let mut ledger = self.load_locked()?;
		if ledger.epoch != epoch {
			return Err(Error::Conflict("memory recovery epoch changed".into()));
		}
		if !restoring {
			self.require_publication(epoch)?;
		}
		ledger.restoring = restoring;
		atomic_write(&self.directory.join("ledger.cbor"), &ledger)?;
		self.load_units_locked(ledger)
	}
	pub async fn advance_restore(&self, epoch: uuid::Uuid, unit: &Unit) -> Result<()> {
		let _guard = self.waiting_lock().await?;
		let ledger = self.load_locked()?;
		if !ledger.restoring || ledger.epoch != epoch {
			return Err(Error::Conflict(
				"memory recovery restore is not open for this epoch".into(),
			));
		}
		self.publish_locked(&ledger, std::slice::from_ref(unit))
			.await
	}
}
fn closed_while_busy(error: TryLockError) -> Error {
	match error {
		TryLockError::WouldBlock => Error::MemoryClosed,
		TryLockError::Error(error) => storage_error(error),
	}
}
#[async_trait::async_trait]
impl MemoryRecovery for FileRecovery {
	async fn verify(&self) -> aidash_application::Result<()> {
		Ok(FileRecovery::verify(self).await?)
	}
	fn objects(
		&self,
	) -> Option<std::sync::Arc<dyn aidash_application::ports::memory::objects::RecoveryObjects>> {
		self.independent
			.as_ref()
			.map(|history| history.objects.clone())
	}
	fn require_serving(&self) -> aidash_application::Result<()> {
		// A busy lock, an unproven publication or a restore close memory until
		// they end by themselves (ADR 0083), so they answer `MemoryClosed`
		// and a Run waits for them (ADR 0129). A ledger that cannot be read is
		// not something time fixes.
		let _guard = self.serving_read_lock()?;
		let ledger = self
			.load_locked()
			.map_err(|_| aidash_application::Error::SemanticUnavailable)?;
		self.require_publication(ledger.epoch)
			.map_err(|_| aidash_application::Error::MemoryClosed)?;
		if ledger.restoring {
			return Err(aidash_application::Error::MemoryClosed);
		}
		Ok(())
	}
	fn withdrawals(
		&self,
		sources: &BTreeSet<uuid::Uuid>,
	) -> aidash_application::Result<BTreeMap<uuid::Uuid, Vec<SourceRevocationKind>>> {
		let _guard = self.read_lock()?;
		let mut ledger = self.load_locked()?;
		self.require_publication(ledger.epoch)?;
		if ledger.restoring {
			return Err(aidash_application::Error::MemoryClosed);
		}
		Ok(sources
			.iter()
			.map(|id| (*id, ledger.withdrawals.remove(id).unwrap_or_default()))
			.collect())
	}
	async fn withdraw(
		&self,
		source: uuid::Uuid,
		prior: &[SourceRevocationKind],
		kind: &SourceRevocationKind,
	) -> aidash_application::Result<()> {
		let _guard = self.waiting_lock().await?;
		let mut ledger = self.load_locked()?;
		self.require_publication(ledger.epoch)?;
		if ledger.restoring {
			return Err(aidash_application::Error::MemoryClosed);
		}
		let log = ledger.withdrawals.entry(source).or_default();
		if log.as_slice() != prior {
			// Retry of an uncertain SQL commit can only replay the identical operation.
			if log.split_last() == Some((kind, prior)) {
				return Ok(());
			}
			return Err(aidash_application::Error::MemoryClosed);
		}
		log.push(kind.clone());
		ledger.validate(&self.home)?;
		atomic_write(&self.directory.join("ledger.cbor"), &ledger)?;
		Ok(())
	}
	fn epoch(&self) -> aidash_application::Result<uuid::Uuid> {
		let _guard = self.read_lock()?;
		Ok(self.load_locked()?.epoch)
	}
	fn require_current(&self, unit: &Unit) -> aidash_application::Result<()> {
		let _guard = self.serving_read_lock()?;
		let ledger = self
			.load_locked()
			.map_err(|_| aidash_application::Error::SemanticUnavailable)?;
		self.require_publication(ledger.epoch)
			.map_err(|_| aidash_application::Error::MemoryClosed)?;
		if ledger.restoring {
			return Err(aidash_application::Error::MemoryClosed);
		}
		let mut selected = Ledger::new(self.home.clone());
		if let Some(fence) = self
			.unit_locked(&ledger, unit.id)
			.map_err(|_| aidash_application::Error::SemanticUnavailable)?
		{
			selected.units.insert(unit.id, fence);
		}
		if !selected.matches(unit)? {
			return Err(aidash_application::Error::SemanticUnavailable);
		}
		Ok(())
	}
	async fn observe_many(&self, units: &[Unit]) -> aidash_application::Result<()> {
		let guard = self.serving_lock()?;
		let held = std::time::Instant::now();
		let result: Result<()> = async {
			let ledger = self.load_locked()?;
			self.require_publication(ledger.epoch)
				.map_err(|_| Error::MemoryClosed)?;
			if ledger.restoring {
				return Err(Error::MemoryClosed);
			}
			self.publish_locked(&ledger, units).await
		}
		.await;
		drop(guard);
		tracing::debug!(
			target: "aidash::memory_recovery",
			ledger_hold_us = held.elapsed().as_micros() as u64,
			units = units.len(),
			published = result.is_ok(),
			"memory publication finished"
		);
		result.map_err(Into::into)
	}
}
fn storage_error(_: std::io::Error) -> Error {
	Error::SemanticUnavailable
}

pub(crate) fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
	decode(&bytes(path)?)
}
pub(crate) fn bytes(path: &Path) -> Result<Vec<u8>> {
	let file = File::open(path).map_err(storage_error)?;
	if file.metadata().map_err(storage_error)?.len() > MAX_FILE_BYTES {
		return Err(Error::Invalid(
			"memory recovery file exceeds its declared size cap".into(),
		));
	}
	let mut data = Vec::new();
	file.take(MAX_FILE_BYTES + 1)
		.read_to_end(&mut data)
		.map_err(storage_error)?;
	if data.len() as u64 > MAX_FILE_BYTES {
		return Err(Error::Invalid(
			"memory recovery file exceeds its declared size cap".into(),
		));
	}
	Ok(data)
}
pub(crate) fn decode<T: DeserializeOwned>(data: &[u8]) -> Result<T> {
	if data.len() < 40
		|| data.len() as u64 > MAX_FILE_BYTES
		|| &data[..8] != MAGIC
		|| Sha256::digest(&data[40..]).as_slice() != &data[8..40]
	{
		return Err(Error::Invalid(
			"invalid or truncated new-format memory recovery file".into(),
		));
	}
	let mut cursor = std::io::Cursor::new(&data[40..]);
	let value = ciborium::de::from_reader(&mut cursor)
		.map_err(|_| Error::Invalid("invalid typed CBOR memory recovery file".into()))?;
	if cursor.position() as usize != data.len() - 40 {
		return Err(Error::Invalid("trailing memory recovery data".into()));
	}
	Ok(value)
}
pub(crate) fn atomic_write<T: Serialize>(path: &Path, value: &T) -> Result<()> {
	let mut data = Vec::new();
	ciborium::ser::into_writer(value, &mut data)
		.map_err(|_| Error::Invalid("memory recovery serialization failed".into()))?;
	if data.len() as u64 + 40 > MAX_FILE_BYTES {
		return Err(Error::Invalid(
			"memory recovery file exceeds its declared size cap".into(),
		));
	}
	let parent = path
		.parent()
		.ok_or_else(|| Error::Internal("memory recovery path has no parent".into()))?;
	let temporary = parent.join(format!(".memory-{}.pending", uuid::Uuid::new_v4()));
	struct Pending(PathBuf);
	impl Drop for Pending {
		fn drop(&mut self) {
			let _ = std::fs::remove_file(&self.0);
		}
	}
	let pending = Pending(temporary.clone());
	let mut options = OpenOptions::new();
	options.write(true).create_new(true);
	#[cfg(unix)]
	{
		use std::os::unix::fs::OpenOptionsExt;
		options.mode(0o600);
	}
	let mut file = options.open(&temporary).map_err(storage_error)?;
	file.write_all(MAGIC).map_err(storage_error)?;
	file.write_all(&Sha256::digest(&data))
		.map_err(storage_error)?;
	file.write_all(&data).map_err(storage_error)?;
	let sync = std::time::Instant::now();
	file.sync_all().map_err(storage_error)?;
	std::fs::rename(&temporary, path).map_err(storage_error)?;
	File::open(parent)
		.and_then(|directory| directory.sync_all())
		.map_err(storage_error)?;
	drop(pending);
	tracing::debug!(
		target: "aidash::memory_recovery",
		sync_rename_us = sync.elapsed().as_micros() as u64,
		"synced recovery file and directory"
	);
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	/// Neither fault is a refusal of the caller: one is a stale request, the
	/// other a damaged ledger (#2199).
	#[rstest]
	#[tokio::test]
	async fn an_epoch_mismatch_is_not_reported_as_a_refusal() {
		// Arrange
		let directory = tempfile::tempdir().unwrap();
		let recovery =
			FileRecovery::new(directory.path().to_owned(), "aidash://home".into()).unwrap();
		recovery.initialize(&[]).await.unwrap();

		// Act
		let stale = recovery.gate(true, uuid::Uuid::new_v4());
		atomic_write(&directory.path().join("epoch.cbor"), &uuid::Uuid::new_v4()).unwrap();
		let damaged = recovery.load();

		// Assert
		assert!(matches!(stale, Err(Error::Conflict(_))));
		assert!(matches!(damaged, Err(Error::Internal(_))));
	}
}
