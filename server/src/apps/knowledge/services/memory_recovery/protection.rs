//! Home-wide ledger reconciliation and CronJob reporting after retiring legacy Hindsight banks.
use super::*;
use aidash_application::ports::memory::objects::RecoveryObjects;
use aidash_domain::memory::Bank;
use aidash_domain::memory::recovery::history::Head;
use aidash_domain::registry::EntityRef;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy)]
pub struct SpoolLimits {
	pub files: usize,
	pub bytes: u64,
}
impl Default for SpoolLimits {
	fn default() -> Self {
		Self {
			files: 128,
			bytes: 512 * 1024 * 1024,
		}
	}
}
impl SpoolLimits {
	pub fn from_env() -> Result<Self> {
		let defaults = Self::default();
		let limits = Self {
			files: std::env::var("AIDASH_MEMORY_RECOVERY_SPOOL_MAX_FILES")
				.ok()
				.map(|value| value.parse())
				.transpose()
				.map_err(|_| Error::Invalid("invalid recovery spool file limit".into()))?
				.unwrap_or(defaults.files),
			bytes: std::env::var("AIDASH_MEMORY_RECOVERY_SPOOL_MAX_BYTES")
				.ok()
				.map(|value| value.parse())
				.transpose()
				.map_err(|_| Error::Invalid("invalid recovery spool byte limit".into()))?
				.unwrap_or(defaults.bytes),
		};
		if limits.files == 0 || limits.bytes < recovery::MAX_FILE_BYTES {
			return Err(Error::Invalid(
				"recovery spool must fit at least one maximum-size archive".into(),
			));
		}
		Ok(limits)
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BankState {
	pub id: Uuid,
	pub bank: Bank,
	pub provider: EntityRef,
	pub revision: i64,
	pub eligible_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
pub struct BankOutcome {
	pub bank: Uuid,
	pub state: &'static str,
}

#[derive(Debug, Serialize)]
pub struct BackupReport {
	pub event: &'static str,
	pub home: String,
	pub cut: DateTime<Utc>,
	pub complete: bool,
	pub banks: Vec<BankOutcome>,
}

/// Non-built-in Hindsight banks are retired; verify the external ledger and report zero banks.
pub async fn backup_all(
	store: &Store,
	directory: &Path,
	_remote: Arc<dyn RecoveryObjects>,
	_limits: SpoolLimits,
) -> Result<BackupReport> {
	let _ = active_external(store, directory).await?;
	Ok(BackupReport {
		event: "memory_recovery_archive_succeeded",
		home: store.deployment.to_string(),
		cut: Utc::now(),
		complete: true,
		banks: Vec::new(),
	})
}

#[derive(Debug, Serialize)]
pub struct PruneReport {
	pub event: &'static str,
	pub stale_count: usize,
	pub complete: bool,
	pub deleted: usize,
	pub failed: usize,
	pub stale: Vec<Uuid>,
}

pub fn emit_prune_succeeded() -> PruneReport {
	tracing::info!(
		event = "memory_recovery_prune_succeeded",
		"memory recovery remote pruning succeeded"
	);
	PruneReport {
		event: "memory_recovery_prune_succeeded",
		stale_count: 0,
		complete: true,
		deleted: 0,
		failed: 0,
		stale: Vec::new(),
	}
}

pub async fn prune_remote(
	_store: &Store,
	_remote: Arc<dyn RecoveryObjects>,
) -> Result<PruneReport> {
	Ok(emit_prune_succeeded())
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HomeReport {
	pub archive_unavailable: bool,
	pub format: u32,
	pub home: String,
	pub epoch: Uuid,
	pub head: Head,
	pub banks: Vec<BankState>,
	pub restored: usize,
	pub withheld: usize,
}

pub async fn reconcile_all(
	store: &Store,
	directory: &Path,
	_remote: Arc<dyn RecoveryObjects>,
) -> Result<HomeReport> {
	let recovery = active_external(store, directory).await?;
	if !recovery.reconstructed()? {
		return Err(Error::Conflict(
			"Home reconciliation requires a reconstructed closed ledger".into(),
		));
	}
	let initial = recovery.load()?;
	Ok(HomeReport {
		archive_unavailable: false,
		format: 1,
		home: store.deployment.to_string(),
		epoch: initial.epoch,
		head: recovery.publication_head()?,
		banks: Vec::new(),
		restored: 0,
		withheld: initial.units.len(),
	})
}

pub async fn resume(
	store: &Store,
	directory: &Path,
	remote: Arc<dyn RecoveryObjects>,
	report: &HomeReport,
) -> Result<()> {
	if report.format != 1 || report.home != store.deployment {
		return Err(Error::Invalid(
			"memory recovery report does not apply to this deployment".into(),
		));
	}
	let recovery = active_external(store, directory).await?;
	let ledger = recovery.load()?;
	if ledger.epoch != report.epoch {
		return Err(Error::Conflict(
			"memory recovery report is from another epoch".into(),
		));
	}
	if recovery.reconstructed()? && recovery.publication_head()?.recovering {
		let current = reconcile_all(store, directory, remote).await?;
		if current.head != report.head
			|| current.banks != report.banks
			|| current.restored != report.restored
			|| current.withheld != report.withheld
		{
			return Err(Error::Conflict(
				"Home reconciliation report is no longer current; save a fresh report".into(),
			));
		}
	}
	let evidence = recovery::history::digest(&serde_json::to_vec(report)?);
	recovery.resume_reconstructed(&report.head, evidence).await
}
