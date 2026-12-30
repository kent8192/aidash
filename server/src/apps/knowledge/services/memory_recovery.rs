//! Independent external anti-rollback ledger lifecycle for Built-in Memory revocation fences.
//! Legacy Hindsight unit/history/candidate archive recovery is retired (ADR 0242).
use crate::apps::knowledge::repositories::recovery::{
	self, FileRecovery, object_store::ObjectStorageRecovery,
};
use crate::{Error, Result, store::Store};
use aidash_application::ports::memory::MemoryRecovery;
use aidash_domain::memory::recovery::history::Head;
use std::{
	path::{Path, PathBuf},
	sync::Arc,
};
use uuid::Uuid;

pub mod protection;

/// Attach an existing external ledger, including its persistent closed state.
/// A missing/corrupt ledger is never initialized implicitly.
pub async fn attach(store: Store, directory: PathBuf) -> Result<Store> {
	let ledger = external(&store, &directory)?;
	attach_ledger(store, ledger).await
}
/// Compose an independently durable store, also used by supervised recovery tools.
pub async fn attach_protected(
	store: Store,
	directory: PathBuf,
	objects: Arc<dyn aidash_application::ports::memory::objects::RecoveryObjects>,
) -> Result<Store> {
	let ledger = FileRecovery::new(directory, store.deployment.to_string())?.with_objects(objects);
	attach_ledger(store, ledger).await
}
async fn attach_ledger(store: Store, ledger: FileRecovery) -> Result<Store> {
	// Missing/corrupt protection closes only memory, preserving management access.
	let _ = ledger.verify().await;
	Ok(store.with_memory_recovery(Some(Arc::new(ledger))))
}
fn external(store: &Store, directory: &Path) -> Result<FileRecovery> {
	let mut recovery = FileRecovery::from_env(directory.to_owned(), store.deployment.to_string())?;
	if let Some(objects) = store
		.pool
		.memory_recovery()
		.and_then(|active| active.objects())
	{
		recovery = recovery.with_objects(objects);
	}
	Ok(recovery)
}
async fn active_external(store: &Store, directory: &Path) -> Result<FileRecovery> {
	let recovery = external(store, directory)?;
	let active = store
		.pool
		.memory_recovery()
		.ok_or(Error::SemanticUnavailable)?;
	if active.epoch().await? != recovery.load()?.epoch {
		return Err(Error::Conflict("memory recovery epoch changed".into()));
	}
	recovery.verify().await?;
	Ok(recovery)
}
/// Activate independent protection after every floor-advancing writer is fenced.
/// This seeds every local shard, including floors ahead of PostgreSQL.
pub async fn protect(store: &Store, directory: &Path) -> Result<Store> {
	let recovery = external(store, directory)?;
	recovery.protect().await?;
	attach_ledger(store.clone(), recovery).await
}
/// Rebuild a replacement disk behind a new create-only recovery barrier.
pub async fn reconstruct(store: &Store, directory: &Path) -> Result<Head> {
	external(store, directory)?.reconstruct().await
}

/// Explicit initialization of the external anti-rollback ledger.
pub async fn initialize(store: &Store, directory: PathBuf) -> Result<Store> {
	let recovery = external(store, &directory)?;
	recovery.initialize().await?;
	attach(store.clone(), directory).await
}

/// Explicit deployment bootstrap preserves every existing epoch and closed gate.
/// Partial or corrupt state requires recovery; it is never replaced.
pub async fn initialize_if_missing(store: &Store, directory: PathBuf) -> Result<Store> {
	let recovery = external(store, &directory)?;
	if directory.join("epoch.cbor").exists() || directory.join("ledger.cbor").exists() {
		recovery.load()?;
		recovery.verify().await?;
		attach(store.clone(), directory).await
	} else {
		initialize(store, directory).await
	}
}

/// Persistently close memory serving before Deployment Administrator recovery work.
pub async fn prepare_restore(store: &Store, directory: &Path) -> Result<Uuid> {
	let recovery = active_external(store, directory).await?;
	let epoch = recovery.load()?.epoch;
	recovery.gate(true, epoch)?;
	Ok(epoch)
}

pub struct Command;
#[async_trait::async_trait]
impl reinhardt::commands::CapabilityCommand for Command {
	fn cli(&self) -> clap::Command {
		clap::Command::new("memory-recovery")
			.about("Manage the independent Built-in Memory revocation ledger")
			.arg(
				clap::Arg::new("cell")
					.long("cell")
					.default_value("default")
					.help("Cell that owns this recovery directory"),
			)
			.arg(
				clap::Arg::new("action")
					.value_parser([
						"init",
						"init-if-missing",
						"prepare-restore",
						"status",
						"protect",
						"backup-all",
						"prune-remote",
						"reconstruct",
						"reconcile-all",
						"resume",
					])
					.required(true),
			)
			.arg(
				clap::Arg::new("directory")
					.long("directory")
					.value_parser(clap::value_parser!(PathBuf)),
			)
			.arg(
				clap::Arg::new("bucket")
					.long("bucket")
					.help("GCS bucket for stateless Object Storage revocation ledger (ADR 0276)"),
			)
			.arg(
				clap::Arg::new("s3-bucket")
					.long("s3-bucket")
					.help("S3 bucket for stateless Object Storage revocation ledger (ADR 0276)"),
			)
			.arg(
				clap::Arg::new("json")
					.long("json")
					.action(clap::ArgAction::SetTrue),
			)
			.arg(
				clap::Arg::new("writers-fenced")
					.long("writers-fenced")
					.action(clap::ArgAction::SetTrue)
					.help("Attest all server, worker and maintenance floor writers are stopped"),
			)
			.arg(
				clap::Arg::new("report")
					.long("report")
					.value_parser(clap::value_parser!(PathBuf)),
			)
	}
	fn requirements(
		&self,
		_: &clap::ArgMatches,
	) -> Vec<reinhardt::commands::CapabilityRequirement> {
		Vec::new()
	}
	async fn execute(
		&self,
		matches: &clap::ArgMatches,
		_: &reinhardt::commands::CapabilityContext,
	) -> reinhardt::commands::CommandResult<()> {
		let result: Result<()> = async {
			let settings = crate::config::startup::load_settings()?;
			if matches!(matches.subcommand_name(), Some("backup-all" | "prune-remote")) {
				crate::database::workload::require_single_database(&settings)?;
			}
			crate::bootstrap::require_migrated(&settings).await?;
			let config = crate::config::Config::from_settings(&settings)?;
			let cell = matches.get_one::<String>("cell").expect("default Cell");
			let url = crate::database::cells::endpoint(&settings, &config.database_url, cell)?;
			let database = crate::database::runtime::connect_maintenance(&url, 8).await?;
			let action = matches.get_one::<String>("action").map(String::as_str);
			let pg_pool = database
				.into_postgres()
				.ok_or_else(|| Error::Internal("memory recovery requires PostgreSQL".into()))?;
			let base_store = if matches!(action, Some("init" | "init-if-missing")) {
				Store::from_pool_without_recovery_verify(pg_pool, config.deployment.clone()).await?
			} else {
				Store::from_pool(pg_pool, config.deployment.clone()).await?
			}
			.with_dashboard_policy(config.dashboard_policy())
			.with_keyless_origins(settings.keyless_endpoints.origins()?)
			.with_hosted_model_origins(settings.deployment.hosted_origins()?)
			.with_data_protection_floor(settings.deployment.floor())
			.with_capacity(settings.deployment.capacity()?);
			if matches!(action, Some("protect" | "reconstruct" | "reconcile-all" | "resume"))
				&& !matches.get_flag("writers-fenced")
			{
				return Err(Error::Invalid(
					"supervised recovery requires --writers-fenced after stopping every floor writer".into(),
				));
			}
			let gcs_bucket = matches
				.get_one::<String>("bucket")
				.cloned()
				.or_else(|| std::env::var("AIDASH_MEMORY_RECOVERY_BUCKET").ok())
				.filter(|v| !v.trim().is_empty());
			let s3_bucket = matches
				.get_one::<String>("s3-bucket")
				.cloned()
				.or_else(|| std::env::var("AIDASH_MEMORY_RECOVERY_S3_BUCKET").ok())
				.filter(|v| !v.trim().is_empty());
			let directory = matches
				.get_one::<PathBuf>("directory")
				.cloned()
				.or_else(|| {
					if gcs_bucket.is_none() && s3_bucket.is_none() {
						std::env::var_os("AIDASH_MEMORY_RECOVERY_DIR").map(PathBuf::from)
					} else {
						None
					}
				});
			if directory.is_none() && (gcs_bucket.is_some() || s3_bucket.is_some()) {
				let objects: Arc<dyn aidash_application::ports::memory::objects::RecoveryObjects> =
					if let Some(bucket) = gcs_bucket {
						Arc::new(aidash_integrations::recovery::GcsObjects::new(bucket)?)
					} else {
						Arc::new(
							aidash_integrations::recovery::ObjectStoreRecoveryObjects::s3(
								s3_bucket.as_deref().expect("s3 bucket"),
							)?,
						)
					};
				let object_recovery =
					ObjectStorageRecovery::new(base_store.deployment.to_string(), objects)?;
				match action {
					Some("init") => {
						object_recovery.initialize().await?;
						println!("initialized external memory revocation ledger");
					}
					Some("init-if-missing") => {
						object_recovery.initialize_if_missing().await?;
						println!("verified external memory revocation ledger");
					}
					Some("prepare-restore") => {
						let epoch = object_recovery.load_fresh().await?.epoch;
						object_recovery.gate(true, epoch).await?;
						println!("{epoch}");
					}
					Some("resume") => {
						let epoch = object_recovery.load_fresh().await?.epoch;
						object_recovery.gate(false, epoch).await?;
						println!("Home memory resumed on Object Storage revocation ledger");
					}
					Some("status") => {
						let ledger = object_recovery.load_fresh().await?;
						if matches.get_flag("json") {
							println!(
								"{}",
								serde_json::json!({
									"home": base_store.deployment.as_str(),
									"epoch": ledger.epoch,
									"restoring": ledger.restoring,
									"serving": object_recovery.require_serving().await.is_ok(),
									"fenced_units": ledger.units.len(),
									"protected": true,
								})
							);
						} else {
							println!(
								"epoch={} restoring={} fenced_units={}",
								ledger.epoch,
								ledger.restoring,
								ledger.units.len()
							);
						}
					}
					Some("backup-all") => {
						// Under Object Storage ledgers (ADR 0276), there are no
						// local-disk banks to archive; verify the external
						// revocation ledger and report zero banks
						// (docs/memory-recovery.md).
						let ledger = object_recovery.load_fresh().await?;
						println!(
							"{}",
							serde_json::json!({
								"action": "backup-all",
								"backend": "object_storage",
								"banks": 0,
								"epoch": ledger.epoch,
								"restoring": ledger.restoring,
								"fenced_units": ledger.units.len(),
								"protected": true,
							})
						);
					}
					Some("prune-remote") => {
						// Verify the external ledger first, then emit the same
						// `memory_recovery_prune_succeeded` receipt watched by
						// the production pruning-overdue alert (ADR 0276).
						let ledger = object_recovery.load_fresh().await?;
						let report = protection::emit_prune_succeeded();
						println!(
							"{}",
							serde_json::json!({
								"event": report.event,
								"stale_count": report.stale_count,
								"complete": report.complete,
								"deleted": report.deleted,
								"failed": report.failed,
								"stale": report.stale,
								"action": "prune-remote",
								"backend": "object_storage",
								"banks": 0,
								"epoch": ledger.epoch,
								"restoring": ledger.restoring,
								"fenced_units": ledger.units.len(),
								"protected": true,
							})
						);
					}
					_ => {
						return Err(Error::Invalid(
							"action requires --directory or is superseded by Object Storage conditional writes".into(),
						));
					}
				}
				return Ok(());
			}
			let directory = directory.as_ref().ok_or_else(|| {
				Error::Invalid(
					"specify --directory, --bucket, or --s3-bucket for memory-recovery".into(),
				)
			})?;
			let store = attach(base_store, directory.clone()).await?;
			let body_objects = || -> Result<Arc<dyn aidash_application::ports::memory::objects::RecoveryObjects>> {
				let bucket = std::env::var("AIDASH_MEMORY_RECOVERY_ARCHIVE_BUCKET")
					.map_err(|_| Error::Invalid("recovery archive bucket is required".into()))?;
				Ok(Arc::new(aidash_integrations::recovery::GcsObjects::new(bucket)?))
			};
			match action {
				Some("protect") => {
					protect(&store, directory).await?;
					println!("independent Home ledger protection verified");
				}
				Some("backup-all") => {
					let report = protection::backup_all(&store, directory, body_objects()?, protection::SpoolLimits::from_env()?).await?;
					println!("{}", serde_json::to_string(&report)?);
				}
				Some("prune-remote") => {
					let report = protection::prune_remote(&store, body_objects()?).await?;
					println!("{}", serde_json::to_string(&report)?);
				}
				Some("reconstruct") => {
					println!("{}", serde_json::to_string(&reconstruct(&store, directory).await?)?);
				}
				Some("reconcile-all") => {
					let path = matches
						.get_one::<PathBuf>("report")
						.ok_or_else(|| Error::Invalid("reconcile-all requires --report".into()))?;
					let report = protection::reconcile_all(&store, directory, body_objects()?).await?;
					recovery::atomic_write(path, &report)?;
					println!("{}", serde_json::to_string(&report)?);
				}
				Some("resume") => {
					let path = matches
						.get_one::<PathBuf>("report")
						.ok_or_else(|| Error::Invalid("resume requires --report".into()))?;
					let report: protection::HomeReport = recovery::read(path)?;
					protection::resume(&store, directory, body_objects()?, &report).await?;
					println!("Home memory resumed with verified all-bank evidence");
				}
				Some("init") => {
					initialize(&store, directory.clone()).await?;
					println!("initialized external memory revocation ledger");
				}
				Some("init-if-missing") => {
					initialize_if_missing(&store, directory.clone()).await?;
					println!("verified external memory revocation ledger");
				}
				Some("prepare-restore") => {
					println!("{}", prepare_restore(&store, directory).await?);
				}
				Some("status") => {
					let recovery = external(&store, directory)?;
					let ledger = recovery.load()?;
					if matches.get_flag("json") {
						let _ = recovery.verify().await;
						println!(
							"{}",
							serde_json::json!({
								"home": store.deployment.as_str(),
								"epoch": ledger.epoch,
								"restoring": ledger.restoring,
								"serving": recovery.require_serving().await.is_ok(),
								"fenced_units": ledger.units.len(),
								"protected": recovery.protection_requested()?,
								"head": recovery.publication_head().ok(),
							})
						);
					} else {
						println!(
							"epoch={} restoring={} fenced_units={}",
							ledger.epoch,
							ledger.restoring,
							ledger.units.len()
						);
					}
				}
				_ => return Err(Error::Invalid("unknown memory recovery action".into())),
			}
			Ok(())
		}
		.await;
		if result.is_err() {
			eprintln!(
				"{}",
				serde_json::json!({"event": "memory_recovery_command_failed", "action": matches.get_one::<String>("action")})
			);
		}
		result.map_err(|error| reinhardt::commands::CommandError::ExecutionError(error.to_string()))
	}
}
