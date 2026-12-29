//! PostgreSQL-backed Runner journal and Active-Standby leader lease (ADR 0278).
//!
//! Uses only the dedicated `runner` schema (`runner.leader_leases`,
//! `runner.journal_entries`, `runner.allocation_receipts`) as the least-privilege
//! `aidash_runner` role. Every write checks the holder's monotonic `fencing_epoch`
//! atomically against `runner.leader_leases` so a partitioned or superseded
//! leader can never corrupt journal state.
use crate::journal::write_local_only;
use serde_json::{Value, json};
use std::{
	collections::HashMap,
	env, fs, io,
	path::{Path, PathBuf},
	pin::Pin,
	sync::{Arc, Mutex, mpsc},
	task::{Context as TaskContext, Poll},
	time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio_postgres::{
	Client, NoTls,
	tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream},
};
use tokio_rustls::{
	TlsConnector,
	rustls::{
		ClientConfig, RootCertStore,
		pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject},
	},
};
use url::Url;
use uuid::Uuid;

const DEFAULT_LEASE_NAME: &str = "default";
const DEFAULT_LEASE_TTL: Duration = Duration::from_secs(15);
/// Maximum rows requested per keyset page during journal hydration (ADR 0278).
const HYDRATE_PAGE_ROWS: i64 = 16;
/// Soft byte cap per hydration page (`rn = 1` always makes forward progress so
/// a single oversized output is streamed alone without stalling recovery).
const HYDRATE_PAGE_BYTES: i64 = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DbAuthMode {
	WorkloadCertificate,
	CloudSqlIam,
	Local,
}

impl DbAuthMode {
	pub fn parse(raw: &str) -> io::Result<Self> {
		match raw.trim().to_ascii_lowercase().as_str() {
			"" | "workload_certificate" => Ok(Self::WorkloadCertificate),
			"cloud_sql_iam" => Ok(Self::CloudSqlIam),
			"local" => Ok(Self::Local),
			other => Err(io::Error::new(
				io::ErrorKind::InvalidInput,
				format!("unsupported AIDASH_DATABASE_AUTH_MODE: {other}"),
			)),
		}
	}
}

#[derive(Clone, Debug)]
pub struct PostgresJournalConfig {
	pub database_url: String,
	pub auth_mode: DbAuthMode,
	pub holder_id: String,
	pub lease_name: String,
	pub lease_ttl: Duration,
}

impl PostgresJournalConfig {
	pub fn from_env() -> io::Result<Option<Self>> {
		let Ok(database_url) = env::var("DATABASE_URL") else {
			return Ok(None);
		};
		let database_url = database_url.trim().to_owned();
		if database_url.is_empty() {
			return Ok(None);
		}
		let auth_mode = match env::var("AIDASH_DATABASE_AUTH_MODE") {
			Ok(raw) => DbAuthMode::parse(&raw)?,
			Err(_) => DbAuthMode::Local,
		};
		let holder_id = env::var("AIDASH_RUNNER_POD_NAME")
			.ok()
			.filter(|v| !v.trim().is_empty())
			.unwrap_or_else(|| format!("runner-{}", Uuid::new_v4()));
		Ok(Some(Self {
			database_url,
			auth_mode,
			holder_id,
			lease_name: DEFAULT_LEASE_NAME.to_owned(),
			lease_ttl: DEFAULT_LEASE_TTL,
		}))
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeaseAcquisition {
	pub acquired: bool,
	pub newly_acquired: bool,
	pub epoch: u64,
	pub runner_instance: Uuid,
}

#[derive(Clone, Debug)]
struct LeaseState {
	is_leader: bool,
	epoch: u64,
	/// Once serving starts for an epoch, this process may never adopt or write
	/// under any other epoch (ADR 0278).
	pinned_epoch: Option<u64>,
	runner_instance: Option<Uuid>,
	expires_at: Instant,
}

impl Default for LeaseState {
	fn default() -> Self {
		Self {
			is_leader: false,
			epoch: 0,
			pinned_epoch: None,
			runner_instance: None,
			expires_at: Instant::now(),
		}
	}
}

pub(crate) enum HydratePage<T> {
	Rows(Vec<T>),
	EpochLost,
}

enum DbCommand {
	AcquireLease {
		reply: mpsc::SyncSender<io::Result<Option<(u64, Uuid, Duration)>>>,
	},
	ReleaseLease {
		epoch: u64,
		reply: mpsc::SyncSender<io::Result<()>>,
	},
	HydrateEntriesPage {
		after: Option<String>,
		epoch: u64,
		reply: mpsc::SyncSender<io::Result<HydratePage<(String, Value)>>>,
	},
	HydrateAllocationsPage {
		after: Option<Uuid>,
		epoch: u64,
		reply: mpsc::SyncSender<io::Result<HydratePage<(Uuid, Value)>>>,
	},
	PutEntry {
		key: String,
		value: Value,
		epoch: u64,
		reply: mpsc::SyncSender<io::Result<bool>>,
	},
	PutAllocation {
		id: Uuid,
		runner_instance: Uuid,
		value: Value,
		epoch: u64,
		reply: mpsc::SyncSender<io::Result<bool>>,
	},
	DeleteEntry {
		key: String,
		epoch: u64,
		reply: mpsc::SyncSender<io::Result<bool>>,
	},
	ListKeys {
		prefix: String,
		reply: mpsc::SyncSender<io::Result<Vec<String>>>,
	},
}

pub struct PostgresJournal {
	tx: mpsc::Sender<DbCommand>,
	state: Arc<Mutex<LeaseState>>,
}

#[cfg(test)]
pub(crate) enum MockLeaseReply {
	Acquired {
		epoch: u64,
		runner_instance: Uuid,
		ttl: Duration,
	},
	NotAcquired,
	Error(&'static str),
}

impl PostgresJournal {
	#[cfg(test)]
	pub(crate) fn mock_for_test(
		on_acquire: impl FnMut() -> MockLeaseReply + Send + 'static,
	) -> Arc<Self> {
		Self::mock_with_hydrate_for_test(on_acquire, |_| Ok(HydratePage::Rows(Vec::new())))
	}

	#[cfg(test)]
	pub(crate) fn mock_with_hydrate_for_test(
		mut on_acquire: impl FnMut() -> MockLeaseReply + Send + 'static,
		mut on_hydrate: impl FnMut(u64) -> io::Result<HydratePage<(String, Value)>> + Send + 'static,
	) -> Arc<Self> {
		let (tx, rx) = mpsc::channel::<DbCommand>();
		std::thread::spawn(move || {
			while let Ok(cmd) = rx.recv() {
				match cmd {
					DbCommand::AcquireLease { reply } => {
						let answer = match on_acquire() {
							MockLeaseReply::Acquired {
								epoch,
								runner_instance,
								ttl,
							} => Ok(Some((epoch, runner_instance, ttl))),
							MockLeaseReply::NotAcquired => Ok(None),
							MockLeaseReply::Error(msg) => Err(io::Error::other(msg)),
						};
						let _ = reply.send(answer);
					}
					DbCommand::ReleaseLease { reply, .. } => {
						let _ = reply.send(Ok(()));
					}
					DbCommand::HydrateEntriesPage { epoch, reply, .. } => {
						let _ = reply.send(on_hydrate(epoch));
					}
					DbCommand::HydrateAllocationsPage { reply, .. } => {
						let _ = reply.send(Ok(HydratePage::Rows(Vec::new())));
					}
					DbCommand::PutEntry { reply, .. }
					| DbCommand::PutAllocation { reply, .. }
					| DbCommand::DeleteEntry { reply, .. } => {
						let _ = reply.send(Ok(true));
					}
					DbCommand::ListKeys { reply, .. } => {
						let _ = reply.send(Ok(Vec::new()));
					}
				}
			}
		});
		Arc::new(Self {
			tx,
			state: Arc::new(Mutex::new(LeaseState::default())),
		})
	}

	/// Stateful in-memory mock used by tests that exercise write/delete failure
	/// followed by hydration and garbage collection on a replacement Runner.
	#[cfg(test)]
	pub(crate) fn mock_with_entries_for_test(
		entries: Arc<Mutex<std::collections::BTreeMap<String, Value>>>,
		fail_delete: Arc<std::sync::atomic::AtomicBool>,
	) -> Arc<Self> {
		let (tx, rx) = mpsc::channel::<DbCommand>();
		std::thread::spawn(move || {
			while let Ok(cmd) = rx.recv() {
				match cmd {
					DbCommand::AcquireLease { reply } => {
						let _ = reply.send(Ok(Some((1, Uuid::nil(), Duration::from_secs(30)))));
					}
					DbCommand::ReleaseLease { reply, .. } => {
						let _ = reply.send(Ok(()));
					}
					DbCommand::HydrateEntriesPage { after, reply, .. } => {
						let map = entries.lock().unwrap();
						let rows = if after.is_some() {
							Vec::new()
						} else {
							map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
						};
						let _ = reply.send(Ok(HydratePage::Rows(rows)));
					}
					DbCommand::HydrateAllocationsPage { reply, .. } => {
						let _ = reply.send(Ok(HydratePage::Rows(Vec::new())));
					}
					DbCommand::PutEntry {
						key, value, reply, ..
					} => {
						entries.lock().unwrap().insert(key, value);
						let _ = reply.send(Ok(true));
					}
					DbCommand::PutAllocation { reply, .. } => {
						let _ = reply.send(Ok(true));
					}
					DbCommand::DeleteEntry { key, reply, .. } => {
						if fail_delete.load(std::sync::atomic::Ordering::Acquire) {
							let _ = reply.send(Err(io::Error::other("injected delete failure")));
						} else {
							entries.lock().unwrap().remove(&key);
							let _ = reply.send(Ok(true));
						}
					}
					DbCommand::ListKeys { prefix, reply } => {
						let keys = entries
							.lock()
							.unwrap()
							.keys()
							.filter(|k| k.starts_with(&prefix))
							.cloned()
							.collect();
						let _ = reply.send(Ok(keys));
					}
				}
			}
		});
		Arc::new(Self {
			tx,
			state: Arc::new(Mutex::new(LeaseState::default())),
		})
	}

	#[cfg(test)]
	pub(crate) fn set_lease_for_test(
		&self,
		is_leader: bool,
		epoch: u64,
		runner_instance: Uuid,
		ttl: Duration,
	) {
		if let Ok(mut state) = self.state.lock() {
			state.is_leader = is_leader;
			state.epoch = epoch;
			state.runner_instance = Some(runner_instance);
			state.expires_at = Instant::now() + ttl;
		}
	}

	pub fn start(config: PostgresJournalConfig) -> io::Result<Arc<Self>> {
		let (tx, rx) = mpsc::channel::<DbCommand>();
		let worker_cfg = config.clone();
		std::thread::Builder::new()
			.name("aidash-runner-pg-journal".into())
			.spawn(move || run_worker(worker_cfg, rx))
			.map_err(|err| io::Error::other(format!("failed to start runner DB worker: {err}")))?;
		Ok(Arc::new(Self {
			tx,
			state: Arc::new(Mutex::new(LeaseState::default())),
		}))
	}

	pub(crate) fn pinned_epoch(&self) -> Option<u64> {
		self.state.lock().ok()?.pinned_epoch
	}

	/// Pin this journal to `epoch` when serving begins. Returns `false` if the
	/// lease is no longer held for `epoch` or if a different epoch was already
	/// pinned.
	pub(crate) fn pin_serving_epoch(&self, epoch: u64) -> bool {
		let Ok(mut state) = self.state.lock() else {
			return false;
		};
		if let Some(existing) = state.pinned_epoch {
			return existing == epoch;
		}
		if state.is_leader && state.epoch == epoch && Instant::now() < state.expires_at {
			state.pinned_epoch = Some(epoch);
			true
		} else {
			false
		}
	}

	pub fn is_leader(&self) -> bool {
		self.state
			.lock()
			.map(|s| {
				s.is_leader
					&& Instant::now() < s.expires_at
					&& s.pinned_epoch.is_none_or(|p| s.epoch == p)
			})
			.unwrap_or(false)
	}

	pub fn fencing_epoch(&self) -> Option<u64> {
		let state = self.state.lock().ok()?;
		(state.is_leader
			&& Instant::now() < state.expires_at
			&& state.pinned_epoch.is_none_or(|p| state.epoch == p))
		.then_some(state.epoch)
	}

	/// Local expiry instant of the currently held, unpinned-mismatch lease.
	/// Does not block on in-flight database calls because `self.state` is only
	/// locked briefly before/after SQL I/O.
	pub fn lease_expires_at(&self) -> Option<Instant> {
		let state = self.state.lock().ok()?;
		(state.is_leader && state.pinned_epoch.is_none_or(|p| state.epoch == p))
			.then_some(state.expires_at)
	}

	pub fn runner_instance(&self) -> Option<Uuid> {
		self.state.lock().ok()?.runner_instance
	}

	pub(crate) fn step_down(&self) {
		if let Ok(mut state) = self.state.lock() {
			state.is_leader = false;
			state.expires_at = Instant::now();
		}
	}

	pub fn acquire_or_renew_lease(&self) -> io::Result<LeaseAcquisition> {
		// Measure round-trip start so delayed SQL replies never overestimate
		// the remaining local lease window (ADR 0278).
		let sent_at = Instant::now();
		let (reply_tx, reply_rx) = mpsc::sync_channel(1);
		self.tx
			.send(DbCommand::AcquireLease { reply: reply_tx })
			.map_err(|_| io::Error::other("runner DB worker unavailable"))?;
		let result = reply_rx
			.recv()
			.map_err(|_| io::Error::other("runner DB worker dropped reply"))??;
		let unwanted_epoch = {
			let mut state = self
				.state
				.lock()
				.map_err(|_| io::Error::other("lease state poisoned"))?;
			match result {
				Some((epoch, runner_instance, ttl)) => {
					if let Some(pinned) = state.pinned_epoch
						&& epoch != pinned
					{
						state.is_leader = false;
						state.expires_at = Instant::now();
						Some((epoch, pinned, runner_instance))
					} else {
						let expires_at = sent_at + ttl;
						if Instant::now() >= expires_at {
							state.is_leader = false;
							state.expires_at = Instant::now();
							return Ok(LeaseAcquisition {
								acquired: false,
								newly_acquired: false,
								epoch,
								runner_instance,
							});
						}
						let newly_acquired = !state.is_leader || state.epoch != epoch;
						state.is_leader = true;
						state.epoch = epoch;
						state.runner_instance = Some(runner_instance);
						state.expires_at = expires_at;
						return Ok(LeaseAcquisition {
							acquired: true,
							newly_acquired,
							epoch,
							runner_instance,
						});
					}
				}
				None => {
					state.is_leader = false;
					state.expires_at = Instant::now();
					return Ok(LeaseAcquisition {
						acquired: false,
						newly_acquired: false,
						epoch: state.epoch,
						runner_instance: state.runner_instance.unwrap_or_else(Uuid::nil),
					});
				}
			}
		};
		if let Some((epoch, pinned, runner_instance)) = unwanted_epoch {
			tracing::warn!(
				acquired_epoch = epoch,
				pinned_epoch = pinned,
				"refusing newly acquired leader epoch after serving another epoch; releasing immediately"
			);
			self.release_epoch(epoch);
			return Ok(LeaseAcquisition {
				acquired: false,
				newly_acquired: false,
				epoch: pinned,
				runner_instance,
			});
		}
		unreachable!("all lease outcomes returned above")
	}

	fn release_epoch(&self, epoch: u64) {
		if epoch == 0 {
			return;
		}
		let (reply_tx, reply_rx) = mpsc::sync_channel(1);
		if self
			.tx
			.send(DbCommand::ReleaseLease {
				epoch,
				reply: reply_tx,
			})
			.is_ok()
		{
			let _ = reply_rx.recv_timeout(Duration::from_secs(2));
		}
	}

	pub fn release_lease(&self) {
		let epoch = match self.state.lock() {
			Ok(mut s) => {
				let epoch = s.epoch;
				s.is_leader = false;
				s.expires_at = Instant::now();
				epoch
			}
			Err(_) => return,
		};
		self.release_epoch(epoch);
	}

	/// Hydrate the Runner's local ephemeral mirror directory from PostgreSQL
	/// after acquiring the leader lease (ADR 0278), paging by count and byte
	/// budget and writing each record immediately to disk so large retained
	/// outputs never exceed the Runner's memory limit. Verifies the fencing
	/// epoch on every page and leaves stale pruning skipped on any error so
	/// callers never open admission on a partial mirror.
	pub fn hydrate_into(&self, root: &Path) -> io::Result<()> {
		let epoch = self
			.fencing_epoch()
			.ok_or_else(|| io::Error::other("standby runner cannot hydrate journal"))?;
		let runner_instance = self.runner_instance();
		hydrate_mirror_paged(
			root,
			runner_instance,
			|after| {
				let (reply_tx, reply_rx) = mpsc::sync_channel(1);
				self.tx
					.send(DbCommand::HydrateEntriesPage {
						after: after.map(str::to_owned),
						epoch,
						reply: reply_tx,
					})
					.map_err(|_| io::Error::other("runner DB worker unavailable"))?;
				match reply_rx
					.recv()
					.map_err(|_| io::Error::other("runner DB worker dropped reply"))??
				{
					HydratePage::Rows(rows) => Ok(rows),
					HydratePage::EpochLost => {
						self.step_down();
						Err(io::Error::other(
							"runner leader fencing epoch lost during hydration",
						))
					}
				}
			},
			|after| {
				let (reply_tx, reply_rx) = mpsc::sync_channel(1);
				self.tx
					.send(DbCommand::HydrateAllocationsPage {
						after,
						epoch,
						reply: reply_tx,
					})
					.map_err(|_| io::Error::other("runner DB worker unavailable"))?;
				match reply_rx
					.recv()
					.map_err(|_| io::Error::other("runner DB worker dropped reply"))??
				{
					HydratePage::Rows(rows) => Ok(rows),
					HydratePage::EpochLost => {
						self.step_down();
						Err(io::Error::other(
							"runner leader fencing epoch lost during hydration",
						))
					}
				}
			},
			|| {
				if self.fencing_epoch() != Some(epoch) {
					return Err(io::Error::other(
						"runner leader fencing epoch changed during hydration",
					));
				}
				Ok(())
			},
		)
	}

	pub(crate) fn put_relative(&self, rel_key: &str, value: &Value) -> io::Result<()> {
		let epoch = self
			.fencing_epoch()
			.ok_or_else(|| io::Error::other("standby runner cannot write journal"))?;
		let (reply_tx, reply_rx) = mpsc::sync_channel(1);
		if let Some(id) = allocation_id_for_key(rel_key) {
			let runner_instance = value["runner_instance"]
				.as_str()
				.and_then(|s| Uuid::parse_str(s).ok())
				.or_else(|| self.runner_instance())
				.ok_or_else(|| {
					io::Error::other("missing runner_instance for allocation receipt")
				})?;
			self.tx
				.send(DbCommand::PutAllocation {
					id,
					runner_instance,
					value: value.clone(),
					epoch,
					reply: reply_tx,
				})
				.map_err(|_| io::Error::other("runner DB worker unavailable"))?;
		} else {
			self.tx
				.send(DbCommand::PutEntry {
					key: rel_key.to_owned(),
					value: value.clone(),
					epoch,
					reply: reply_tx,
				})
				.map_err(|_| io::Error::other("runner DB worker unavailable"))?;
		}
		let committed = reply_rx
			.recv()
			.map_err(|_| io::Error::other("runner DB worker dropped reply"))??;
		if !committed {
			self.step_down();
			return Err(io::Error::other("runner leader fencing epoch lost"));
		}
		Ok(())
	}

	pub(crate) fn delete_relative(&self, rel_key: &str) -> io::Result<()> {
		let epoch = self
			.fencing_epoch()
			.ok_or_else(|| io::Error::other("standby runner cannot delete journal entry"))?;
		let (reply_tx, reply_rx) = mpsc::sync_channel(1);
		self.tx
			.send(DbCommand::DeleteEntry {
				key: rel_key.to_owned(),
				epoch,
				reply: reply_tx,
			})
			.map_err(|_| io::Error::other("runner DB worker unavailable"))?;
		let fenced_ok = reply_rx
			.recv()
			.map_err(|_| io::Error::other("runner DB worker dropped reply"))??;
		if !fenced_ok {
			self.step_down();
			return Err(io::Error::other("runner leader fencing epoch lost"));
		}
		Ok(())
	}

	/// List persisted `runner.journal_entries` keys starting with `prefix`
	/// without loading payload bytes. Used by leader GC so retries never depend
	/// on local directories that were already removed.
	pub(crate) fn list_keys_with_prefix(&self, prefix: &str) -> io::Result<Vec<String>> {
		if self.fencing_epoch().is_none() {
			return Err(io::Error::other("standby runner cannot list journal keys"));
		}
		let (reply_tx, reply_rx) = mpsc::sync_channel(1);
		self.tx
			.send(DbCommand::ListKeys {
				prefix: prefix.to_owned(),
				reply: reply_tx,
			})
			.map_err(|_| io::Error::other("runner DB worker unavailable"))?;
		reply_rx
			.recv()
			.map_err(|_| io::Error::other("runner DB worker dropped reply"))?
	}
}

fn safe_join(root: &Path, rel: &str) -> Option<PathBuf> {
	let path = Path::new(rel);
	if path.is_absolute()
		|| path
			.components()
			.any(|c| matches!(c, std::path::Component::ParentDir))
	{
		return None;
	}
	Some(root.join(path))
}

fn prune_stale_mirror(
	root: &Path,
	dir: &Path,
	keep: &std::collections::HashSet<PathBuf>,
) -> io::Result<()> {
	let entries = match std::fs::read_dir(dir) {
		Ok(entries) => entries,
		Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
		Err(err) => return Err(err),
	};
	for entry in entries {
		let entry = entry?;
		let path = entry.path();
		let file_type = entry.file_type()?;
		if file_type.is_dir() {
			// Preserve non-journal transfer staging directly beneath the root.
			if dir == root && entry.file_name() == "staging" {
				continue;
			}
			prune_stale_mirror(root, &path, keep)?;
			if std::fs::read_dir(&path)?.next().is_none() {
				let _ = std::fs::remove_dir(&path);
			}
		} else if !keep.contains(&path) {
			std::fs::remove_file(&path)?;
		}
	}
	Ok(())
}

fn allocation_id_for_key(rel_key: &str) -> Option<Uuid> {
	let rest = rel_key.strip_prefix("allocations/")?;
	let stem = rest.strip_suffix(".json")?;
	Uuid::parse_str(stem).ok()
}

fn run_worker(config: PostgresJournalConfig, rx: mpsc::Receiver<DbCommand>) {
	let runtime = match tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
	{
		Ok(rt) => rt,
		Err(err) => {
			tracing::error!(%err, "failed to create runner PostgreSQL journal runtime");
			return;
		}
	};
	runtime.block_on(async move {
		let mut client: Option<Client> = None;
		while let Ok(command) = rx.recv() {
			if client.as_ref().is_none_or(Client::is_closed) {
				client = match connect_postgres(&config).await {
					Ok(c) => Some(c),
					Err(err) => {
						tracing::warn!(%err, "runner PostgreSQL journal connection unavailable");
						reply_error(command, io::Error::other(err.to_string()));
						continue;
					}
				};
			}
			let Some(active) = client.as_ref() else {
				continue;
			};
			let broken = handle_command(active, &config, command).await;
			if broken {
				client = None;
			}
		}
	});
}

fn reply_error(command: DbCommand, err: io::Error) {
	match command {
		DbCommand::AcquireLease { reply } => {
			let _ = reply.send(Err(err));
		}
		DbCommand::ReleaseLease { reply, .. } => {
			let _ = reply.send(Err(err));
		}
		DbCommand::HydrateEntriesPage { reply, .. } => {
			let _ = reply.send(Err(err));
		}
		DbCommand::HydrateAllocationsPage { reply, .. } => {
			let _ = reply.send(Err(err));
		}
		DbCommand::PutEntry { reply, .. }
		| DbCommand::PutAllocation { reply, .. }
		| DbCommand::DeleteEntry { reply, .. } => {
			let _ = reply.send(Err(err));
		}
		DbCommand::ListKeys { reply, .. } => {
			let _ = reply.send(Err(err));
		}
	}
}

// Note: `runner` is an independent Cargo workspace without `reinhardt` (see
// `runner/Cargo.toml`), so these lease and journal statements use parameterized
// `tokio_postgres` queries inside explicit `FOR UPDATE` transactions.
async fn handle_command(
	client: &Client,
	config: &PostgresJournalConfig,
	command: DbCommand,
) -> bool {
	match command {
		DbCommand::AcquireLease { reply } => {
			let ttl_secs = config.lease_ttl.as_secs_f64();
			let default_instance = Uuid::new_v4();
			let sql = "INSERT INTO runner.leader_leases \
				(lease_name, holder_id, runner_instance, fencing_epoch, acquired_at, expires_at) \
				VALUES ($1, $2, $3, 1, now(), now() + make_interval(secs => $4)) \
				ON CONFLICT (lease_name) DO UPDATE \
				SET holder_id = EXCLUDED.holder_id, \
				    fencing_epoch = CASE \
				        WHEN runner.leader_leases.holder_id = EXCLUDED.holder_id \
				             AND runner.leader_leases.expires_at > now() \
				        THEN runner.leader_leases.fencing_epoch \
				        ELSE runner.leader_leases.fencing_epoch + 1 \
				    END, \
				    acquired_at = CASE \
				        WHEN runner.leader_leases.holder_id = EXCLUDED.holder_id \
				             AND runner.leader_leases.expires_at > now() \
				        THEN runner.leader_leases.acquired_at \
				        ELSE now() \
				    END, \
				    expires_at = EXCLUDED.expires_at \
				WHERE runner.leader_leases.holder_id = EXCLUDED.holder_id \
				   OR runner.leader_leases.expires_at <= now() \
				RETURNING fencing_epoch, runner_instance";
			match client
				.query_opt(
					sql,
					&[
						&config.lease_name,
						&config.holder_id,
						&default_instance,
						&ttl_secs,
					],
				)
				.await
			{
				Ok(Some(row)) => {
					let epoch: i64 = row.get(0);
					let instance: Uuid = row.get(1);
					let _ = reply.send(Ok(Some((epoch as u64, instance, config.lease_ttl))));
					false
				}
				Ok(None) => {
					let _ = reply.send(Ok(None));
					false
				}
				Err(err) => {
					let closed = err.is_closed();
					let _ = reply.send(Err(io::Error::other(err.to_string())));
					closed
				}
			}
		}
		DbCommand::ReleaseLease { epoch, reply } => {
			let epoch = epoch as i64;
			let sql = "UPDATE runner.leader_leases \
				SET expires_at = now() - interval '1 second' \
				WHERE lease_name = $1 AND holder_id = $2 AND fencing_epoch = $3";
			match client
				.execute(sql, &[&config.lease_name, &config.holder_id, &epoch])
				.await
			{
				Ok(_) => {
					let _ = reply.send(Ok(()));
					false
				}
				Err(err) => {
					let closed = err.is_closed();
					let _ = reply.send(Err(io::Error::other(err.to_string())));
					closed
				}
			}
		}
		DbCommand::HydrateEntriesPage {
			after,
			epoch,
			reply,
		} => {
			let epoch = epoch as i64;
			let fence_sql = "SELECT 1 FROM runner.leader_leases \
				WHERE lease_name = $1 AND holder_id = $2 \
				  AND fencing_epoch = $3 AND expires_at > clock_timestamp()";
			match client
				.query_opt(fence_sql, &[&config.lease_name, &config.holder_id, &epoch])
				.await
			{
				Ok(Some(_)) => {}
				Ok(None) => {
					let _ = reply.send(Ok(HydratePage::EpochLost));
					return false;
				}
				Err(err) => {
					let closed = err.is_closed();
					let _ = reply.send(Err(io::Error::other(err.to_string())));
					return closed;
				}
			}
			let sql = "WITH page AS ( \
				SELECT entry_key, \
				       row_number() OVER (ORDER BY entry_key ASC) AS rn, \
				       sum(octet_length(entry_key)::bigint + octet_length(payload::text)::bigint) \
				           OVER (ORDER BY entry_key ASC) AS cum_bytes \
				FROM runner.journal_entries \
				WHERE ($1::text IS NULL OR entry_key > $1) \
				ORDER BY entry_key ASC \
				LIMIT $2 \
			) \
			SELECT e.entry_key, e.payload \
			FROM page p \
			JOIN runner.journal_entries e ON e.entry_key = p.entry_key \
			WHERE p.rn = 1 OR p.cum_bytes <= $3 \
			ORDER BY e.entry_key ASC";
			match client
				.query(sql, &[&after, &HYDRATE_PAGE_ROWS, &HYDRATE_PAGE_BYTES])
				.await
			{
				Ok(rows) => {
					let entries = rows
						.into_iter()
						.map(|row| (row.get::<_, String>(0), row.get::<_, Value>(1)))
						.collect();
					let _ = reply.send(Ok(HydratePage::Rows(entries)));
					false
				}
				Err(err) => {
					let closed = err.is_closed();
					let _ = reply.send(Err(io::Error::other(err.to_string())));
					closed
				}
			}
		}
		DbCommand::HydrateAllocationsPage {
			after,
			epoch,
			reply,
		} => {
			let epoch = epoch as i64;
			let fence_sql = "SELECT 1 FROM runner.leader_leases \
				WHERE lease_name = $1 AND holder_id = $2 \
				  AND fencing_epoch = $3 AND expires_at > clock_timestamp()";
			match client
				.query_opt(fence_sql, &[&config.lease_name, &config.holder_id, &epoch])
				.await
			{
				Ok(Some(_)) => {}
				Ok(None) => {
					let _ = reply.send(Ok(HydratePage::EpochLost));
					return false;
				}
				Err(err) => {
					let closed = err.is_closed();
					let _ = reply.send(Err(io::Error::other(err.to_string())));
					return closed;
				}
			}
			let sql = "WITH page AS ( \
				SELECT allocation_id, \
				       row_number() OVER (ORDER BY allocation_id ASC) AS rn, \
				       sum(16::bigint + octet_length(payload::text)::bigint) \
				           OVER (ORDER BY allocation_id ASC) AS cum_bytes \
				FROM runner.allocation_receipts \
				WHERE ($1::uuid IS NULL OR allocation_id > $1) \
				ORDER BY allocation_id ASC \
				LIMIT $2 \
			) \
			SELECT a.allocation_id, a.payload \
			FROM page p \
			JOIN runner.allocation_receipts a ON a.allocation_id = p.allocation_id \
			WHERE p.rn = 1 OR p.cum_bytes <= $3 \
			ORDER BY a.allocation_id ASC";
			match client
				.query(sql, &[&after, &HYDRATE_PAGE_ROWS, &HYDRATE_PAGE_BYTES])
				.await
			{
				Ok(rows) => {
					let allocs = rows
						.into_iter()
						.map(|row| (row.get::<_, Uuid>(0), row.get::<_, Value>(1)))
						.collect();
					let _ = reply.send(Ok(HydratePage::Rows(allocs)));
					false
				}
				Err(err) => {
					let closed = err.is_closed();
					let _ = reply.send(Err(io::Error::other(err.to_string())));
					closed
				}
			}
		}
		DbCommand::PutEntry {
			key,
			value,
			epoch,
			reply,
		} => {
			let epoch = epoch as i64;
			if let Err(err) = client.batch_execute("BEGIN").await {
				let closed = err.is_closed();
				let _ = reply.send(Err(io::Error::other(err.to_string())));
				return closed;
			}
			let lock_sql = "SELECT 1 FROM runner.leader_leases \
				WHERE lease_name = $1 AND holder_id = $2 \
				  AND fencing_epoch = $3 AND expires_at > clock_timestamp() \
				FOR UPDATE";
			let held = match client
				.query_opt(lock_sql, &[&config.lease_name, &config.holder_id, &epoch])
				.await
			{
				Ok(row) => row.is_some(),
				Err(err) => {
					let _ = client.batch_execute("ROLLBACK").await;
					let closed = err.is_closed();
					let _ = reply.send(Err(io::Error::other(err.to_string())));
					return closed;
				}
			};
			if !held {
				let _ = client.batch_execute("ROLLBACK").await;
				let _ = reply.send(Ok(false));
				return false;
			}
			let sql = "INSERT INTO runner.journal_entries (entry_key, payload, fencing_epoch, updated_at) \
				VALUES ($1, $2, $3, clock_timestamp()) \
				ON CONFLICT (entry_key) DO UPDATE \
				SET payload = EXCLUDED.payload, \
				    fencing_epoch = EXCLUDED.fencing_epoch, \
				    updated_at = clock_timestamp() \
				WHERE runner.journal_entries.fencing_epoch <= EXCLUDED.fencing_epoch";
			match client.execute(sql, &[&key, &value, &epoch]).await {
				Ok(count) => match client.batch_execute("COMMIT").await {
					Ok(()) => {
						let _ = reply.send(Ok(count > 0));
						false
					}
					Err(err) => {
						let closed = err.is_closed();
						let _ = reply.send(Err(io::Error::other(err.to_string())));
						closed
					}
				},
				Err(err) => {
					let _ = client.batch_execute("ROLLBACK").await;
					let closed = err.is_closed();
					let _ = reply.send(Err(io::Error::other(err.to_string())));
					closed
				}
			}
		}
		DbCommand::PutAllocation {
			id,
			runner_instance,
			value,
			epoch,
			reply,
		} => {
			let epoch = epoch as i64;
			let acknowledged = value["acknowledged"] == true;
			let released = value["released"] == true;
			let quarantined = value["quarantined"] == true;
			if let Err(err) = client.batch_execute("BEGIN").await {
				let closed = err.is_closed();
				let _ = reply.send(Err(io::Error::other(err.to_string())));
				return closed;
			}
			let lock_sql = "SELECT 1 FROM runner.leader_leases \
				WHERE lease_name = $1 AND holder_id = $2 \
				  AND fencing_epoch = $3 AND expires_at > clock_timestamp() \
				FOR UPDATE";
			let held = match client
				.query_opt(lock_sql, &[&config.lease_name, &config.holder_id, &epoch])
				.await
			{
				Ok(row) => row.is_some(),
				Err(err) => {
					let _ = client.batch_execute("ROLLBACK").await;
					let closed = err.is_closed();
					let _ = reply.send(Err(io::Error::other(err.to_string())));
					return closed;
				}
			};
			if !held {
				let _ = client.batch_execute("ROLLBACK").await;
				let _ = reply.send(Ok(false));
				return false;
			}
			let sql = "INSERT INTO runner.allocation_receipts \
				(allocation_id, runner_instance, payload, acknowledged, released, quarantined, fencing_epoch, updated_at) \
				VALUES ($1, $2, $3, $4, $5, $6, $7, clock_timestamp()) \
				ON CONFLICT (allocation_id) DO UPDATE \
				SET runner_instance = EXCLUDED.runner_instance, \
				    payload = EXCLUDED.payload, \
				    acknowledged = EXCLUDED.acknowledged, \
				    released = EXCLUDED.released, \
				    quarantined = EXCLUDED.quarantined, \
				    fencing_epoch = EXCLUDED.fencing_epoch, \
				    updated_at = clock_timestamp() \
				WHERE runner.allocation_receipts.fencing_epoch <= EXCLUDED.fencing_epoch";
			match client
				.execute(
					sql,
					&[
						&id,
						&runner_instance,
						&value,
						&acknowledged,
						&released,
						&quarantined,
						&epoch,
					],
				)
				.await
			{
				Ok(count) => match client.batch_execute("COMMIT").await {
					Ok(()) => {
						let _ = reply.send(Ok(count > 0));
						false
					}
					Err(err) => {
						let closed = err.is_closed();
						let _ = reply.send(Err(io::Error::other(err.to_string())));
						closed
					}
				},
				Err(err) => {
					let _ = client.batch_execute("ROLLBACK").await;
					let closed = err.is_closed();
					let _ = reply.send(Err(io::Error::other(err.to_string())));
					closed
				}
			}
		}
		DbCommand::DeleteEntry { key, epoch, reply } => {
			let epoch = epoch as i64;
			if let Err(err) = client.batch_execute("BEGIN").await {
				let closed = err.is_closed();
				let _ = reply.send(Err(io::Error::other(err.to_string())));
				return closed;
			}
			let lock_sql = "SELECT 1 FROM runner.leader_leases \
				WHERE lease_name = $1 AND holder_id = $2 \
				  AND fencing_epoch = $3 AND expires_at > clock_timestamp() \
				FOR UPDATE";
			let still_leader = match client
				.query_opt(lock_sql, &[&config.lease_name, &config.holder_id, &epoch])
				.await
			{
				Ok(row) => row.is_some(),
				Err(err) => {
					let _ = client.batch_execute("ROLLBACK").await;
					let closed = err.is_closed();
					let _ = reply.send(Err(io::Error::other(err.to_string())));
					return closed;
				}
			};
			if !still_leader {
				let _ = client.batch_execute("ROLLBACK").await;
				let _ = reply.send(Ok(false));
				return false;
			}
			let del_sql = "DELETE FROM runner.journal_entries \
				WHERE entry_key = $1 AND fencing_epoch <= $2";
			match client.execute(del_sql, &[&key, &epoch]).await {
				Ok(_) => match client.batch_execute("COMMIT").await {
					Ok(()) => {
						let _ = reply.send(Ok(true));
						false
					}
					Err(err) => {
						let closed = err.is_closed();
						let _ = reply.send(Err(io::Error::other(err.to_string())));
						closed
					}
				},
				Err(err) => {
					let _ = client.batch_execute("ROLLBACK").await;
					let closed = err.is_closed();
					let _ = reply.send(Err(io::Error::other(err.to_string())));
					closed
				}
			}
		}
		DbCommand::ListKeys { prefix, reply } => {
			let sql = "SELECT entry_key FROM runner.journal_entries \
				WHERE left(entry_key, length($1)) = $1 \
				ORDER BY entry_key ASC";
			match client.query(sql, &[&prefix]).await {
				Ok(rows) => {
					let keys = rows
						.into_iter()
						.map(|row| row.get::<_, String>(0))
						.collect();
					let _ = reply.send(Ok(keys));
					false
				}
				Err(err) => {
					let closed = err.is_closed();
					let _ = reply.send(Err(io::Error::other(err.to_string())));
					closed
				}
			}
		}
	}
}

async fn connect_postgres(config: &PostgresJournalConfig) -> anyhow::Result<Client> {
	let parsed = Url::parse(&config.database_url)?;
	let params: HashMap<String, String> = parsed
		.query_pairs()
		.map(|(k, v)| (k.into_owned(), v.into_owned()))
		.collect();
	let mut pg = tokio_postgres::Config::new();
	if let Some(host) = parsed.host_str() {
		pg.host(host);
	}
	if let Some(port) = parsed.port() {
		pg.port(port);
	}
	if !parsed.username().is_empty() {
		let user = urlencoding_decode(parsed.username());
		pg.user(&user);
	}
	if let Some(password) = parsed.password() {
		pg.password(urlencoding_decode(password));
	}
	let dbname = parsed.path().trim_start_matches('/');
	if !dbname.is_empty() {
		pg.dbname(dbname);
	}
	if config.auth_mode == DbAuthMode::CloudSqlIam {
		let token = fetch_gcp_access_token().await?;
		pg.password(token);
	}
	let sslmode = params
		.get("sslmode")
		.map(String::as_str)
		.unwrap_or(match config.auth_mode {
			DbAuthMode::WorkloadCertificate => "verify-full",
			DbAuthMode::CloudSqlIam => "require",
			DbAuthMode::Local => "disable",
		});
	if sslmode == "disable" {
		let (client, connection) = pg.connect(NoTls).await?;
		tokio::spawn(async move {
			if let Err(err) = connection.await {
				tracing::warn!(%err, "runner PostgreSQL connection ended");
			}
		});
		return Ok(client);
	}
	let tls = build_rustls_connector(sslmode, &params)?;
	let (client, connection) = pg.connect(tls).await?;
	tokio::spawn(async move {
		if let Err(err) = connection.await {
			tracing::warn!(%err, "runner PostgreSQL TLS connection ended");
		}
	});
	Ok(client)
}

fn urlencoding_decode(raw: &str) -> String {
	let mut out = Vec::with_capacity(raw.len());
	let bytes = raw.as_bytes();
	let mut i = 0;
	while i < bytes.len() {
		if bytes[i] == b'%'
			&& i + 2 < bytes.len()
			&& let Ok(hex_val) = u8::from_str_radix(&raw[i + 1..i + 3], 16)
		{
			out.push(hex_val);
			i += 3;
			continue;
		}
		out.push(bytes[i]);
		i += 1;
	}
	String::from_utf8_lossy(&out).into_owned()
}

async fn fetch_gcp_access_token() -> anyhow::Result<String> {
	let host = env::var("GCE_METADATA_HOST").unwrap_or_else(|_| "metadata.google.internal".into());
	let addr = if host.contains(':') {
		host.clone()
	} else {
		format!("{host}:80")
	};
	let mut stream = tokio::time::timeout(
		Duration::from_secs(5),
		tokio::net::TcpStream::connect(&addr),
	)
	.await??;
	let request = format!(
		"GET /computeMetadata/v1/instance/service-accounts/default/token HTTP/1.1\r\nHost: {host}\r\nMetadata-Flavor: Google\r\nConnection: close\r\n\r\n"
	);
	stream.write_all(request.as_bytes()).await?;
	let mut response = Vec::new();
	tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response)).await??;
	let split = response
		.windows(4)
		.position(|w| w == b"\r\n\r\n")
		.ok_or_else(|| anyhow::anyhow!("malformed GCP metadata server response"))?;
	let head = std::str::from_utf8(&response[..split])?;
	if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
		anyhow::bail!("GCP metadata server refused token request: {head}");
	}
	let body: Value = serde_json::from_slice(&response[split + 4..])?;
	body["access_token"]
		.as_str()
		.map(str::to_owned)
		.ok_or_else(|| anyhow::anyhow!("GCP metadata token missing access_token"))
}

fn build_rustls_connector(
	sslmode: &str,
	params: &HashMap<String, String>,
) -> anyhow::Result<MakeRustlsConnect> {
	let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
	let env_root = env::var("AIDASH_DATABASE_SSLROOTCERT")
		.ok()
		.filter(|p| !p.trim().is_empty());
	let root_cert_path = params
		.get("sslrootcert")
		.map(String::as_str)
		.or(env_root.as_deref());
	let requires_ca = matches!(sslmode, "verify-ca" | "verify-full") || root_cert_path.is_some();
	let config = if requires_ca {
		let mut roots = RootCertStore::empty();
		if let Some(root_cert_path) = root_cert_path {
			let pem = fs::read(root_cert_path)?;
			for cert in CertificateDer::pem_slice_iter(&pem) {
				roots.add(cert?)?;
			}
		} else {
			let native = rustls_native_certs::load_native_certs();
			for cert in native.certs {
				let _ = roots.add(cert);
			}
		}
		let builder = ClientConfig::builder_with_provider(provider)
			.with_safe_default_protocol_versions()?
			.with_root_certificates(roots);
		match (params.get("sslcert"), params.get("sslkey")) {
			(Some(cert_path), Some(key_path)) => {
				let certs = CertificateDer::pem_slice_iter(&fs::read(cert_path)?)
					.collect::<Result<Vec<_>, _>>()?;
				let key = PrivateKeyDer::from_pem_slice(&fs::read(key_path)?)?;
				builder.with_client_auth_cert(certs, key)?
			}
			_ => builder.with_no_client_auth(),
		}
	} else {
		// Match libpq/sqlx semantics for `sslmode=require` without `sslrootcert`:
		// require TLS encryption without rejecting instance-specific Cloud SQL CAs
		// when no CA bundle is mounted. Supply `sslrootcert` or
		// `AIDASH_DATABASE_SSLROOTCERT` to enforce full CA/hostname verification.
		let verifier = Arc::new(RequireTlsOnlyVerifier(
			provider.signature_verification_algorithms,
		));
		ClientConfig::builder_with_provider(provider)
			.with_safe_default_protocol_versions()?
			.dangerous()
			.with_custom_certificate_verifier(verifier)
			.with_no_client_auth()
	};
	Ok(MakeRustlsConnect {
		config: Arc::new(config),
	})
}

#[derive(Debug)]
struct RequireTlsOnlyVerifier(tokio_rustls::rustls::crypto::WebPkiSupportedAlgorithms);

impl tokio_rustls::rustls::client::danger::ServerCertVerifier for RequireTlsOnlyVerifier {
	fn verify_server_cert(
		&self,
		_end_entity: &CertificateDer<'_>,
		_intermediates: &[CertificateDer<'_>],
		_server_name: &ServerName<'_>,
		_ocsp_response: &[u8],
		_now: tokio_rustls::rustls::pki_types::UnixTime,
	) -> Result<tokio_rustls::rustls::client::danger::ServerCertVerified, tokio_rustls::rustls::Error>
	{
		Ok(tokio_rustls::rustls::client::danger::ServerCertVerified::assertion())
	}

	fn verify_tls12_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		dss: &tokio_rustls::rustls::DigitallySignedStruct,
	) -> Result<
		tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
		tokio_rustls::rustls::Error,
	> {
		tokio_rustls::rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0)
	}

	fn verify_tls13_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		dss: &tokio_rustls::rustls::DigitallySignedStruct,
	) -> Result<
		tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
		tokio_rustls::rustls::Error,
	> {
		tokio_rustls::rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0)
	}

	fn supported_verify_schemes(&self) -> Vec<tokio_rustls::rustls::SignatureScheme> {
		self.0.supported_schemes()
	}
}

#[derive(Clone)]
struct MakeRustlsConnect {
	config: Arc<ClientConfig>,
}

impl<S> MakeTlsConnect<S> for MakeRustlsConnect
where
	S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
	type Stream = RustlsPgStream<S>;
	type TlsConnect = RustlsConnect;
	type Error = io::Error;

	fn make_tls_connect(&mut self, hostname: &str) -> Result<Self::TlsConnect, Self::Error> {
		let server_name = ServerName::try_from(hostname.to_owned())
			.map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
		Ok(RustlsConnect {
			hostname: server_name,
			connector: TlsConnector::from(self.config.clone()),
		})
	}
}

struct RustlsConnect {
	hostname: ServerName<'static>,
	connector: TlsConnector,
}

impl<S> TlsConnect<S> for RustlsConnect
where
	S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
	type Stream = RustlsPgStream<S>;
	type Error = io::Error;
	type Future =
		Pin<Box<dyn std::future::Future<Output = Result<Self::Stream, io::Error>> + Send>>;

	fn connect(self, stream: S) -> Self::Future {
		Box::pin(async move {
			let tls = self.connector.connect(self.hostname, stream).await?;
			Ok(RustlsPgStream(tls))
		})
	}
}

struct RustlsPgStream<S>(tokio_rustls::client::TlsStream<S>);

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for RustlsPgStream<S> {
	fn poll_read(
		mut self: Pin<&mut Self>,
		cx: &mut TaskContext<'_>,
		buf: &mut ReadBuf<'_>,
	) -> Poll<io::Result<()>> {
		Pin::new(&mut self.0).poll_read(cx, buf)
	}
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for RustlsPgStream<S> {
	fn poll_write(
		mut self: Pin<&mut Self>,
		cx: &mut TaskContext<'_>,
		buf: &[u8],
	) -> Poll<io::Result<usize>> {
		Pin::new(&mut self.0).poll_write(cx, buf)
	}

	fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
		Pin::new(&mut self.0).poll_flush(cx)
	}

	fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
		Pin::new(&mut self.0).poll_shutdown(cx)
	}
}

impl<S: AsyncRead + AsyncWrite + Unpin> TlsStream for RustlsPgStream<S> {
	fn channel_binding(&self) -> ChannelBinding {
		ChannelBinding::none()
	}
}

/// Stream journal entries and allocation receipts into `root` one bounded
/// page at a time, writing each record immediately before requesting the next
/// page so peak memory stays bounded by a single page. Fails closed without
/// pruning stale mirror files if any page fails or the fencing epoch changes.
fn hydrate_mirror_paged<FE, FA, FC>(
	root: &Path,
	runner_instance: Option<Uuid>,
	mut fetch_entries: FE,
	mut fetch_allocations: FA,
	mut check_epoch: FC,
) -> io::Result<()>
where
	FE: FnMut(Option<&str>) -> io::Result<Vec<(String, Value)>>,
	FA: FnMut(Option<Uuid>) -> io::Result<Vec<(Uuid, Value)>>,
	FC: FnMut() -> io::Result<()>,
{
	check_epoch()?;
	crate::journal::mkdir(root)?;
	let mut keep = std::collections::HashSet::new();
	if let Some(instance) = runner_instance {
		let value = json!(instance);
		for name in ["instance", "allocation-journal", "allocations/instance"] {
			check_epoch()?;
			let target = root.join(name);
			write_local_only(&target, &value)?;
			keep.insert(target);
		}
	}
	let mut entry_cursor: Option<String> = None;
	loop {
		check_epoch()?;
		let page = fetch_entries(entry_cursor.as_deref())?;
		if page.is_empty() {
			break;
		}
		for (key, value) in page {
			check_epoch()?;
			if let Some(target) = safe_join(root, &key) {
				write_local_only(&target, &value)?;
				keep.insert(target);
			}
			entry_cursor = Some(key);
		}
	}
	let mut alloc_cursor: Option<Uuid> = None;
	loop {
		check_epoch()?;
		let page = fetch_allocations(alloc_cursor)?;
		if page.is_empty() {
			break;
		}
		for (id, value) in page {
			check_epoch()?;
			let target = root.join("allocations").join(format!("{id}.json"));
			write_local_only(&target, &value)?;
			keep.insert(target);
			alloc_cursor = Some(id);
		}
	}
	check_epoch()?;
	prune_stale_mirror(root, root, &keep)?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn hydrate_mirror_paged_writes_each_row_before_fetching_next_page() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path();
		let stale = root.join("stale.json");
		write_local_only(&stale, &json!({ "stale": true })).unwrap();
		let alloc_a = Uuid::from_u128(1);
		let alloc_b = Uuid::from_u128(2);
		let mut entry_calls = 0usize;
		let mut alloc_calls = 0usize;
		hydrate_mirror_paged(
			root,
			Some(Uuid::from_u128(99)),
			|after| {
				entry_calls += 1;
				match after {
					None => Ok(vec![("a.json".into(), json!({ "n": 1 }))]),
					Some("a.json") => {
						// Previous row must already be written to disk before the next page is fetched.
						assert!(root.join("a.json").exists());
						Ok(vec![("b.json".into(), json!({ "n": 2 }))])
					}
					Some("b.json") => {
						assert!(root.join("b.json").exists());
						Ok(Vec::new())
					}
					Some(other) => panic!("unexpected entry cursor {other}"),
				}
			},
			|after| {
				alloc_calls += 1;
				match after {
					None => Ok(vec![(alloc_a, json!({ "id": alloc_a }))]),
					Some(id) if id == alloc_a => {
						assert!(
							root.join("allocations")
								.join(format!("{alloc_a}.json"))
								.exists()
						);
						Ok(vec![(alloc_b, json!({ "id": alloc_b }))])
					}
					Some(id) if id == alloc_b => {
						assert!(
							root.join("allocations")
								.join(format!("{alloc_b}.json"))
								.exists()
						);
						Ok(Vec::new())
					}
					Some(other) => panic!("unexpected alloc cursor {other}"),
				}
			},
			|| Ok(()),
		)
		.unwrap();
		assert_eq!(entry_calls, 3);
		assert_eq!(alloc_calls, 3);
		assert!(root.join("a.json").exists());
		assert!(root.join("b.json").exists());
		assert!(
			root.join("allocations")
				.join(format!("{alloc_a}.json"))
				.exists()
		);
		assert!(
			root.join("allocations")
				.join(format!("{alloc_b}.json"))
				.exists()
		);
		assert!(!stale.exists());
	}

	#[test]
	fn hydrate_mirror_paged_stops_on_mid_stream_error_without_pruning() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path();
		let stale = root.join("stale.json");
		write_local_only(&stale, &json!({ "stale": true })).unwrap();
		let err = hydrate_mirror_paged(
			root,
			None,
			|after| match after {
				None => Ok(vec![("a.json".into(), json!({ "n": 1 }))]),
				Some(_) => Err(io::Error::other("injected read failure")),
			},
			|_| panic!("allocations must not run after entry failure"),
			|| Ok(()),
		)
		.unwrap_err();
		assert!(err.to_string().contains("injected read failure"));
		assert!(root.join("a.json").exists());
		// Pruning must not run on an incomplete hydration.
		assert!(stale.exists());
	}

	#[test]
	fn hydrate_mirror_paged_aborts_when_fencing_epoch_changes() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path();
		let stale = root.join("stale.json");
		write_local_only(&stale, &json!({ "stale": true })).unwrap();
		let mut checks = 0usize;
		let err = hydrate_mirror_paged(
			root,
			None,
			|after| match after {
				None => Ok(vec![("a.json".into(), json!({ "n": 1 }))]),
				Some(_) => panic!("must stop before fetching second page after epoch loss"),
			},
			|_| panic!("allocations must not run after epoch loss"),
			|| {
				checks += 1;
				if checks >= 3 {
					Err(io::Error::other("fencing epoch changed"))
				} else {
					Ok(())
				}
			},
		)
		.unwrap_err();
		assert!(err.to_string().contains("fencing epoch changed"));
		assert!(stale.exists());
	}

	#[test]
	fn allocation_key_classifier_matches_only_uuid_allocation_records() {
		let id = Uuid::new_v4();
		assert_eq!(
			allocation_id_for_key(&format!("allocations/{id}.json")),
			Some(id)
		);
		assert_eq!(allocation_id_for_key("allocations/instance"), None);
		assert_eq!(
			allocation_id_for_key("task-pods/abc/execution-v2/op.json"),
			None
		);
	}

	#[test]
	fn auth_mode_parses_all_adr_0277_modes() {
		assert_eq!(
			DbAuthMode::parse("cloud_sql_iam").unwrap(),
			DbAuthMode::CloudSqlIam
		);
		assert_eq!(
			DbAuthMode::parse("workload_certificate").unwrap(),
			DbAuthMode::WorkloadCertificate
		);
		assert_eq!(DbAuthMode::parse("local").unwrap(), DbAuthMode::Local);
		assert!(DbAuthMode::parse("password").is_err());
	}

	#[test]
	fn urlencoding_decodes_iam_principal_at_sign() {
		assert_eq!(
			urlencoding_decode("aidash-runner%40my-proj.iam"),
			"aidash-runner@my-proj.iam"
		);
	}
}
