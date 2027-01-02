//! Runtime configuration and protocol limits for `aidash-inspector`.
use anyhow::{Context, Result, ensure};
use std::{env, path::PathBuf, time::Duration};

pub const DEFAULT_SERVE_LISTEN: &str = "0.0.0.0:8951";
pub const DEFAULT_FEEDS_LISTEN: &str = "0.0.0.0:8952";
pub const DEFAULT_SLOTS: u32 = 3;
pub const DEFAULT_RESERVED_SLOTS: u32 = 1;
pub const DEFAULT_MAX_COMPRESSED_BYTES_PER_PLATFORM: u64 = 4 * 1024 * 1024 * 1024;
pub const DEFAULT_MAX_UNCOMPRESSED_BYTES_PER_PLATFORM: u64 = 12 * 1024 * 1024 * 1024;
pub const DEFAULT_MAX_FILE_BYTES: u64 = 2000 * 1024 * 1024;
pub const DEFAULT_MAX_REMATCH_BYTES: usize = 64 * 1024 * 1024;
pub const DEFAULT_TOOL_TIMEOUT_SECS: u64 = 30 * 60;
pub const DEFAULT_CLAMD_TIMEOUT_SECS: u64 = 10 * 60;
pub const DEFAULT_FEEDS_SYNC_INTERVAL_SECS: u64 = 3600;
pub const DEFAULT_GRYPE_UPSTREAM_URL: &str = "https://grype.anchore.io/databases/v6/latest.json";

#[derive(Clone, Debug)]
pub struct InspectorConfig {
	pub work_dir: PathBuf,
	pub clamd_socket: PathBuf,
	pub clamav_db_dir: PathBuf,
	pub grype_db_dir: Option<PathBuf>,
	pub syft_bin: PathBuf,
	pub grype_bin: PathBuf,
	pub clamd_bin: PathBuf,
	pub freshclam_bin: PathBuf,
	pub feeds_url: Option<String>,
	pub slots: u32,
	pub reserved_slots: u32,
	pub max_compressed_bytes_per_platform: u64,
	pub max_uncompressed_bytes_per_platform: u64,
	pub max_file_bytes: u64,
	pub max_rematch_bytes: usize,
	pub tool_timeout: Duration,
	pub clamd_timeout: Duration,
	pub provider_name: String,
	pub provider_version: String,
	pub manage_clamd: bool,
	pub feed_refresh_interval: Duration,
}

impl InspectorConfig {
	pub fn new(work_dir: PathBuf, clamd_socket: PathBuf) -> Self {
		let clamav_db_dir = work_dir.join("clamav-db");
		Self {
			work_dir,
			clamd_socket,
			clamav_db_dir,
			grype_db_dir: None,
			syft_bin: PathBuf::from("syft"),
			grype_bin: PathBuf::from("grype"),
			clamd_bin: PathBuf::from("clamd"),
			freshclam_bin: PathBuf::from("freshclam"),
			feeds_url: None,
			slots: DEFAULT_SLOTS,
			reserved_slots: DEFAULT_RESERVED_SLOTS,
			max_compressed_bytes_per_platform: DEFAULT_MAX_COMPRESSED_BYTES_PER_PLATFORM,
			max_uncompressed_bytes_per_platform: DEFAULT_MAX_UNCOMPRESSED_BYTES_PER_PLATFORM,
			max_file_bytes: DEFAULT_MAX_FILE_BYTES,
			max_rematch_bytes: DEFAULT_MAX_REMATCH_BYTES,
			tool_timeout: Duration::from_secs(DEFAULT_TOOL_TIMEOUT_SECS),
			clamd_timeout: Duration::from_secs(DEFAULT_CLAMD_TIMEOUT_SECS),
			provider_name: "aidash-bundled".into(),
			provider_version: env!("CARGO_PKG_VERSION").into(),
			manage_clamd: false,
			feed_refresh_interval: Duration::from_secs(DEFAULT_FEEDS_SYNC_INTERVAL_SECS),
		}
	}

	pub fn from_env() -> Result<Self> {
		let work_dir = env::var_os("AIDASH_INSPECTOR_WORK_DIR")
			.map(PathBuf::from)
			.unwrap_or_else(|| PathBuf::from("/work"));
		let clamd_socket = env::var_os("AIDASH_CLAMD_SOCKET")
			.map(PathBuf::from)
			.unwrap_or_else(|| work_dir.join("clamd.sock"));
		let mut cfg = Self::new(work_dir.clone(), clamd_socket);
		if let Some(dir) = env::var_os("AIDASH_CLAMAV_DB_DIR") {
			cfg.clamav_db_dir = PathBuf::from(dir);
		}
		if let Some(dir) = env::var_os("GRYPE_DB_CACHE_DIR") {
			cfg.grype_db_dir = Some(PathBuf::from(dir));
		}
		if let Some(bin) = env::var_os("AIDASH_SYFT_BIN") {
			cfg.syft_bin = PathBuf::from(bin);
		}
		if let Some(bin) = env::var_os("AIDASH_GRYPE_BIN") {
			cfg.grype_bin = PathBuf::from(bin);
		}
		if let Some(bin) = env::var_os("AIDASH_CLAMD_BIN") {
			cfg.clamd_bin = PathBuf::from(bin);
		}
		if let Some(bin) = env::var_os("AIDASH_FRESHCLAM_BIN") {
			cfg.freshclam_bin = PathBuf::from(bin);
		}
		cfg.feeds_url = env::var("AIDASH_FEEDS_URL")
			.ok()
			.map(|s| s.trim().trim_end_matches('/').to_owned())
			.filter(|s| !s.is_empty());
		if let Ok(raw) = env::var("AIDASH_INSPECTOR_SLOTS") {
			cfg.slots = raw.parse().context("invalid AIDASH_INSPECTOR_SLOTS")?;
		}
		if let Ok(raw) = env::var("AIDASH_INSPECTOR_RESERVED_SLOTS") {
			cfg.reserved_slots = raw
				.parse()
				.context("invalid AIDASH_INSPECTOR_RESERVED_SLOTS")?;
		}
		if let Ok(raw) = env::var("AIDASH_INSPECTOR_MAX_COMPRESSED_BYTES") {
			cfg.max_compressed_bytes_per_platform = raw
				.parse()
				.context("invalid AIDASH_INSPECTOR_MAX_COMPRESSED_BYTES")?;
		}
		if let Ok(raw) = env::var("AIDASH_INSPECTOR_MAX_UNCOMPRESSED_BYTES") {
			cfg.max_uncompressed_bytes_per_platform = raw
				.parse()
				.context("invalid AIDASH_INSPECTOR_MAX_UNCOMPRESSED_BYTES")?;
		}
		if let Ok(raw) = env::var("AIDASH_INSPECTOR_MAX_FILE_BYTES") {
			cfg.max_file_bytes = raw
				.parse()
				.context("invalid AIDASH_INSPECTOR_MAX_FILE_BYTES")?;
		}
		if let Ok(raw) = env::var("AIDASH_INSPECTOR_TOOL_TIMEOUT_SECONDS") {
			let secs: u64 = raw
				.parse()
				.context("invalid AIDASH_INSPECTOR_TOOL_TIMEOUT_SECONDS")?;
			cfg.tool_timeout = Duration::from_secs(secs);
		}
		if let Ok(raw) = env::var("AIDASH_INSPECTOR_CLAMD_TIMEOUT_SECONDS") {
			let secs: u64 = raw
				.parse()
				.context("invalid AIDASH_INSPECTOR_CLAMD_TIMEOUT_SECONDS")?;
			cfg.clamd_timeout = Duration::from_secs(secs);
		}
		cfg.manage_clamd = env::var("AIDASH_INSPECTOR_MANAGE_CLAMD")
			.map(|v| !matches!(v.as_str(), "0" | "false" | "FALSE"))
			.unwrap_or(true);
		if let Ok(raw) = env::var("AIDASH_INSPECTOR_FEED_REFRESH_SECONDS") {
			let secs: u64 = raw
				.parse()
				.context("invalid AIDASH_INSPECTOR_FEED_REFRESH_SECONDS")?;
			cfg.feed_refresh_interval = Duration::from_secs(secs.max(60));
		}
		cfg.validate()?;
		Ok(cfg)
	}

	pub fn validate(&self) -> Result<()> {
		ensure!(self.slots >= 1, "inspector slots must be at least 1");
		ensure!(
			self.reserved_slots < self.slots,
			"reserved_slots ({}) must be strictly less than total slots ({})",
			self.reserved_slots,
			self.slots
		);
		ensure!(
			self.max_compressed_bytes_per_platform > 0,
			"max_compressed_bytes_per_platform must be positive"
		);
		ensure!(
			self.max_uncompressed_bytes_per_platform > 0,
			"max_uncompressed_bytes_per_platform must be positive"
		);
		ensure!(self.max_file_bytes > 0, "max_file_bytes must be positive");
		Ok(())
	}
}

#[derive(Clone, Debug)]
pub struct FeedsConfig {
	pub data_dir: PathBuf,
	pub grype_upstream_url: String,
	pub clamav_mirror: Option<String>,
	pub freshclam_bin: PathBuf,
	pub sync_interval: Duration,
	pub request_timeout: Duration,
	pub enable_clamav: bool,
	pub enable_grype: bool,
}

impl FeedsConfig {
	pub fn new(data_dir: PathBuf, grype_upstream_url: String) -> Self {
		Self {
			data_dir,
			grype_upstream_url,
			clamav_mirror: None,
			freshclam_bin: PathBuf::from("freshclam"),
			sync_interval: Duration::from_secs(DEFAULT_FEEDS_SYNC_INTERVAL_SECS),
			request_timeout: Duration::from_secs(300),
			enable_clamav: true,
			enable_grype: true,
		}
	}

	pub fn from_env() -> Result<Self> {
		let data_dir = env::var_os("AIDASH_FEEDS_DIR")
			.map(PathBuf::from)
			.unwrap_or_else(|| PathBuf::from("/feeds"));
		let grype_upstream_url = env::var("AIDASH_GRYPE_UPSTREAM_URL")
			.ok()
			.filter(|s| !s.trim().is_empty())
			.unwrap_or_else(|| DEFAULT_GRYPE_UPSTREAM_URL.to_owned());
		let mut cfg = Self::new(data_dir, grype_upstream_url);
		cfg.clamav_mirror = env::var("AIDASH_CLAMAV_MIRROR")
			.ok()
			.map(|s| s.trim().to_owned())
			.filter(|s| !s.is_empty());
		if let Some(bin) = env::var_os("AIDASH_FRESHCLAM_BIN") {
			cfg.freshclam_bin = PathBuf::from(bin);
		}
		if let Ok(raw) = env::var("AIDASH_FEEDS_SYNC_INTERVAL_SECONDS") {
			let secs: u64 = raw
				.parse()
				.context("invalid AIDASH_FEEDS_SYNC_INTERVAL_SECONDS")?;
			cfg.sync_interval = Duration::from_secs(secs.max(60));
		}
		if let Ok(raw) = env::var("AIDASH_FEEDS_ENABLE_CLAMAV") {
			cfg.enable_clamav = !matches!(raw.as_str(), "0" | "false" | "FALSE");
		}
		if let Ok(raw) = env::var("AIDASH_FEEDS_ENABLE_GRYPE") {
			cfg.enable_grype = !matches!(raw.as_str(), "0" | "false" | "FALSE");
		}
		Ok(cfg)
	}
}
