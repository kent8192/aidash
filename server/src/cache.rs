//! Cross-request caching for committed Subnode Journal states and admitted
//! Binding snapshots (ADR 0116).
//!
//! Neither layer stores authorization verdicts or completed Task Plan
//! responses. Only PostgreSQL establishes the target sequence and verifies
//! Run identity before any cached entry is reused.

use crate::{Error, Result};
use aidash_domain::topology::journal::{Event, State};
use async_trait::async_trait;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reinhardt::conf::settings::cache::CacheSettings;
use reinhardt::utils::cache::{Cache, HybridCache, InMemoryCache, RedisCache};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::{
	Arc,
	atomic::{AtomicU64, Ordering},
};
use std::time::Duration;
use uuid::Uuid;

// v3 reductions predate the Passed sender's returned marker. v4 entries do not
// name their history, so an erased text could be read from one. Isolate both
// exact snapshots and delta anchors while older writers are still running.
pub const SUBNODE_JOURNAL_FORMAT_VERSION: u32 = 5;
pub const BINDING_SNAPSHOT_FORMAT_VERSION: u32 = 2;

const KEY_ESCAPE_SET: &AsciiSet = &NON_ALPHANUMERIC
	.remove(b'-')
	.remove(b'_')
	.remove(b'.')
	.remove(b'~');

fn encode_part(value: &str) -> String {
	utf8_percent_encode(value, KEY_ESCAPE_SET).to_string()
}

/// Configuration for the cross-request journal and binding cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheConfig {
	pub redis_url: Option<String>,
	pub ttl: Option<Duration>,
	pub history_generation: u64,
}

impl Default for CacheConfig {
	fn default() -> Self {
		Self {
			redis_url: None,
			ttl: Some(Duration::from_secs(300)),
			history_generation: 1,
		}
	}
}

impl CacheConfig {
	/// Build and validate cache configuration from Reinhardt `[cache]` and
	/// `[journal_cache]` settings.
	pub fn from_settings(
		cache: &CacheSettings,
		journal_cache: &crate::config::settings::JournalCacheSettings,
	) -> Result<Self> {
		if journal_cache.history_generation == 0 {
			return Err(Error::Invalid(
				"journal_cache.history_generation must be at least 1".into(),
			));
		}
		let backend = cache.backend.trim().to_ascii_lowercase();
		let location = cache
			.location
			.as_deref()
			.map(str::trim)
			.filter(|value| !value.is_empty())
			.map(str::to_owned);
		let redis_url = match backend.as_str() {
			"memory" => match location {
				None => None,
				Some(url) if is_redis_url(&url) => Some(url),
				Some(_) => {
					return Err(Error::Invalid(
						"cache.location must be a redis:// or rediss:// URL".into(),
					));
				}
			},
			"redis" | "hybrid" => {
				let Some(url) = location else {
					return Err(Error::Invalid(
						"cache.location is required when cache.backend is redis".into(),
					));
				};
				if !is_redis_url(&url) {
					return Err(Error::Invalid(
						"cache.location must be a redis:// or rediss:// URL".into(),
					));
				}
				Some(url)
			}
			other => {
				return Err(Error::Invalid(format!(
					"unsupported cache.backend '{other}'; expected 'memory' or 'redis'"
				)));
			}
		};
		if cache.timeout == 0 {
			return Err(Error::Invalid(
				"cache.timeout must be positive to expire old Journal versions".into(),
			));
		}
		let ttl = Some(Duration::from_secs(cache.timeout));
		Ok(Self {
			redis_url,
			ttl,
			history_generation: journal_cache.history_generation,
		})
	}
}

fn is_redis_url(url: &str) -> bool {
	url.starts_with("redis://") || url.starts_with("rediss://")
}

/// Exact storage identity of a Subnode Journal stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalIdentity {
	pub deployment: String,
	/// Tenant, Node, Cell and generation digest from PostgreSQL.
	pub placement: String,
	pub tenant: String,
	pub node: String,
	pub card_trace: Uuid,
	pub subnode: Uuid,
	/// The history that PostgreSQL holds, by its server and the `xmin` of the
	/// first event. An erasure or a restore gives the Journal another one. Empty
	/// if no event is committed, and then nothing is cached.
	pub origin: String,
}

/// Committed Subnode Journal state stored in L1/L2 caches.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CachedSubnodeJournal {
	pub identity: JournalIdentity,
	pub history_generation: u64,
	pub format_version: u32,
	pub sequence: u64,
	pub head_dedup_key: String,
	pub head_event_digest: String,
	pub management_subnode: Option<Uuid>,
	pub state: State,
}

/// Monotonic hint pointing to the highest sequence stored for a stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LatestJournalPointer {
	pub identity: JournalIdentity,
	pub history_generation: u64,
	pub format_version: u32,
	pub sequence: u64,
}

/// Exact storage identity of an admitted Run's Binding snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindingIdentity {
	pub deployment: String,
	/// Tenant, Node, Cell and generation digest from PostgreSQL.
	pub placement: String,
	pub tenant: String,
	pub node: String,
	pub thread_id: Uuid,
	pub run_id: Uuid,
}

/// Immutable Binding snapshot stored in L1/L2 caches.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CachedBindingSnapshot {
	pub identity: BindingIdentity,
	pub history_generation: u64,
	pub format_version: u32,
	pub snapshot: serde_json::Value,
}

/// Deterministic SHA-256 hex digest of a committed Journal event.
pub fn event_digest(event: &Event) -> Result<String> {
	let encoded = serde_json::to_vec(event)?;
	Ok(format!("{:x}", Sha256::digest(encoded)))
}

/// Build the versioned cache key for a committed Subnode Journal state.
pub fn journal_versioned_key(
	identity: &JournalIdentity,
	history_generation: u64,
	format_version: u32,
	sequence: u64,
) -> String {
	format!(
		"aidash:sj:v{}:d={}:placement={}:t={}:n={}:card={}:sub={}:origin={}:hg={}:seq={}",
		format_version,
		encode_part(&identity.deployment),
		encode_part(&identity.placement),
		encode_part(&identity.tenant),
		encode_part(&identity.node),
		identity.card_trace,
		identity.subnode,
		encode_part(&identity.origin),
		history_generation,
		sequence,
	)
}

/// Build the latest-sequence pointer key for a Subnode Journal stream.
pub fn journal_latest_key(
	identity: &JournalIdentity,
	history_generation: u64,
	format_version: u32,
) -> String {
	format!(
		"aidash:sj:v{}:d={}:placement={}:t={}:n={}:card={}:sub={}:origin={}:hg={}:latest",
		format_version,
		encode_part(&identity.deployment),
		encode_part(&identity.placement),
		encode_part(&identity.tenant),
		encode_part(&identity.node),
		identity.card_trace,
		identity.subnode,
		encode_part(&identity.origin),
		history_generation,
	)
}

/// Build the cache key for an admitted Run's immutable Binding snapshot.
pub fn binding_snapshot_key(
	identity: &BindingIdentity,
	history_generation: u64,
	format_version: u32,
) -> String {
	format!(
		"aidash:bs:v{}:d={}:placement={}:t={}:n={}:th={}:run={}:hg={}",
		format_version,
		encode_part(&identity.deployment),
		encode_part(&identity.placement),
		encode_part(&identity.tenant),
		encode_part(&identity.node),
		identity.thread_id,
		identity.run_id,
		history_generation,
	)
}

/// Observable counters for cache hits, misses, delta replays, and fallbacks.
#[derive(Default)]
pub struct CacheStats {
	pub journal_exact_hits: AtomicU64,
	pub journal_delta_hits: AtomicU64,
	pub journal_misses: AtomicU64,
	pub journal_full_rebuilds: AtomicU64,
	pub journal_anomalies_discarded: AtomicU64,
	pub journal_late_writes_skipped: AtomicU64,
	pub binding_hits: AtomicU64,
	pub binding_misses: AtomicU64,
	pub cache_errors_fallback: AtomicU64,
}

/// Snapshot of [`CacheStats`] counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStatsSnapshot {
	pub journal_exact_hits: u64,
	pub journal_delta_hits: u64,
	pub journal_misses: u64,
	pub journal_full_rebuilds: u64,
	pub journal_anomalies_discarded: u64,
	pub journal_late_writes_skipped: u64,
	pub binding_hits: u64,
	pub binding_misses: u64,
	pub cache_errors_fallback: u64,
}

impl CacheStats {
	pub fn snapshot(&self) -> CacheStatsSnapshot {
		CacheStatsSnapshot {
			journal_exact_hits: self.journal_exact_hits.load(Ordering::Relaxed),
			journal_delta_hits: self.journal_delta_hits.load(Ordering::Relaxed),
			journal_misses: self.journal_misses.load(Ordering::Relaxed),
			journal_full_rebuilds: self.journal_full_rebuilds.load(Ordering::Relaxed),
			journal_anomalies_discarded: self.journal_anomalies_discarded.load(Ordering::Relaxed),
			journal_late_writes_skipped: self.journal_late_writes_skipped.load(Ordering::Relaxed),
			binding_hits: self.binding_hits.load(Ordering::Relaxed),
			binding_misses: self.binding_misses.load(Ordering::Relaxed),
			cache_errors_fallback: self.cache_errors_fallback.load(Ordering::Relaxed),
		}
	}
}

/// Dynamic cache backend for custom or fault-injecting L2 tiers inside `HybridCache`.
#[async_trait]
pub trait DynamicL2Cache: Send + Sync {
	async fn get_raw(&self, key: &str) -> reinhardt::core::exception::Result<Option<Vec<u8>>>;
	async fn set_raw(
		&self,
		key: &str,
		value: Vec<u8>,
		ttl: Option<Duration>,
	) -> reinhardt::core::exception::Result<()>;
	async fn delete_raw(&self, key: &str) -> reinhardt::core::exception::Result<()>;
	async fn has_key_raw(&self, key: &str) -> reinhardt::core::exception::Result<bool>;
	async fn clear_raw(&self) -> reinhardt::core::exception::Result<()>;
}

#[derive(Clone)]
struct DynL2Adapter(Arc<dyn DynamicL2Cache>);

#[async_trait]
impl Cache for DynL2Adapter {
	async fn get<T>(&self, key: &str) -> reinhardt::core::exception::Result<Option<T>>
	where
		T: for<'de> Deserialize<'de> + Serialize + Send + Sync,
	{
		match self.0.get_raw(key).await? {
			Some(bytes) => serde_json::from_slice(&bytes)
				.map(Some)
				.map_err(|e| reinhardt::core::exception::Error::Serialization(e.to_string())),
			None => Ok(None),
		}
	}

	async fn set<T>(
		&self,
		key: &str,
		value: &T,
		ttl: Option<Duration>,
	) -> reinhardt::core::exception::Result<()>
	where
		T: Serialize + Send + Sync,
	{
		let bytes = serde_json::to_vec(value)
			.map_err(|e| reinhardt::core::exception::Error::Serialization(e.to_string()))?;
		self.0.set_raw(key, bytes, ttl).await
	}

	async fn delete(&self, key: &str) -> reinhardt::core::exception::Result<()> {
		self.0.delete_raw(key).await
	}

	async fn has_key(&self, key: &str) -> reinhardt::core::exception::Result<bool> {
		self.0.has_key_raw(key).await
	}

	async fn clear(&self) -> reinhardt::core::exception::Result<()> {
		self.0.clear_raw().await
	}
}

#[derive(Clone)]
enum Backend {
	Memory(InMemoryCache),
	Hybrid(HybridCache<InMemoryCache, RedisCache>),
	CustomHybrid(HybridCache<InMemoryCache, DynL2Adapter>),
}

impl Backend {
	fn l1(&self) -> &InMemoryCache {
		match self {
			Self::Memory(memory) => memory,
			Self::Hybrid(hybrid) => hybrid.l1(),
			Self::CustomHybrid(hybrid) => hybrid.l1(),
		}
	}

	async fn get<T>(&self, key: &str) -> reinhardt::core::exception::Result<Option<T>>
	where
		T: for<'de> Deserialize<'de> + Serialize + Send + Sync,
	{
		match self {
			Self::Memory(memory) => memory.get(key).await,
			// Mutable pointers must not be served from another publisher's stale L1.
			Self::Hybrid(hybrid) if key.ends_with(":latest") => hybrid.l2().get(key).await,
			Self::Hybrid(hybrid) => hybrid.get(key).await,
			Self::CustomHybrid(hybrid) => hybrid.get(key).await,
		}
	}

	async fn set<T>(
		&self,
		key: &str,
		value: &T,
		ttl: Option<Duration>,
	) -> reinhardt::core::exception::Result<()>
	where
		T: Serialize + Send + Sync,
	{
		match self {
			Self::Memory(memory) => memory.set(key, value, ttl).await,
			Self::Hybrid(hybrid) => hybrid.set(key, value, ttl).await,
			Self::CustomHybrid(hybrid) => hybrid.set(key, value, ttl).await,
		}
	}

	async fn delete(&self, key: &str) -> reinhardt::core::exception::Result<()> {
		match self {
			Self::Memory(memory) => memory.delete(key).await,
			Self::Hybrid(hybrid) => hybrid.delete(key).await,
			Self::CustomHybrid(hybrid) => hybrid.delete(key).await,
		}
	}
}

// Compare the exact bytes read from Redis so all u64 sequences retain
// precision. A concurrent replacement invalidates the comparison and retries.
async fn advance_redis(
	cache: &RedisCache,
	key: &str,
	pointer: &LatestJournalPointer,
	ttl: Option<Duration>,
) -> std::result::Result<bool, Box<dyn std::error::Error + Send + Sync>> {
	const CAS: &str = r#"
        local old = redis.call('GET', KEYS[1])
        if (old and (ARGV[1] == '0' or old ~= ARGV[2])) or (not old and ARGV[1] == '1') then
            return 0
        end
        if ARGV[4] == '0' then
            redis.call('SET', KEYS[1], ARGV[3])
        else
            redis.call('SET', KEYS[1], ARGV[3], 'PX', ARGV[4])
        end
        return 1
    "#;
	let mut conn = cache.pool().get().await?;
	let bytes = serde_json::to_vec(pointer)?;
	let millis = ttl.map_or(0, |t| t.as_millis().max(1)).to_string();
	loop {
		let old: Option<Vec<u8>> = redis::cmd("GET").arg(key).query_async(&mut *conn).await?;
		if let Some(value) = &old
			&& let Ok(previous) = serde_json::from_slice::<LatestJournalPointer>(value)
			&& previous.identity == pointer.identity
			&& previous.history_generation == pointer.history_generation
			&& previous.format_version == pointer.format_version
			&& previous.sequence >= pointer.sequence
		{
			return Ok(false);
		}
		let updated: bool = redis::cmd("EVAL")
			.arg(CAS)
			.arg(1)
			.arg(key)
			.arg(u8::from(old.is_some()))
			.arg(old.as_deref().unwrap_or_default())
			.arg(&bytes)
			.arg(&millis)
			.query_async(&mut *conn)
			.await?;
		if updated {
			return Ok(true);
		}
	}
}

fn build_in_memory(ttl: Option<Duration>) -> InMemoryCache {
	let cache = InMemoryCache::with_layered_cleanup();
	match ttl {
		Some(ttl) => cache.with_default_ttl(ttl),
		None => cache,
	}
}

// Reinhardt's cleanup task owns a clone of L1. Stop it with the last
// generation sharing the backend, even if the cache outlives its creator.
struct Cleanup(InMemoryCache);

impl Drop for Cleanup {
	fn drop(&mut self) {
		self.0.stop_auto_cleanup();
	}
}

/// Process-wide cache handle backed by Reinhardt `InMemoryCache` or
/// `HybridCache<InMemoryCache, RedisCache>`.
pub struct JournalCache {
	backend: Backend,
	pointer_lock: Arc<tokio::sync::Mutex<()>>,
	cleanup: Arc<std::sync::OnceLock<Cleanup>>,
	ttl: Option<Duration>,
	history_generation: u64,
	stats: Arc<CacheStats>,
}

impl Default for JournalCache {
	fn default() -> Self {
		Self::in_memory_default()
	}
}

impl JournalCache {
	/// Create a local-only cache with the default 300-second TTL and generation 1.
	pub fn in_memory_default() -> Self {
		let config = CacheConfig::default();
		Self::in_memory(config.ttl, config.history_generation)
	}

	/// Create a local-only `InMemoryCache`.
	pub fn in_memory(ttl: Option<Duration>, history_generation: u64) -> Self {
		Self {
			backend: Backend::Memory(build_in_memory(ttl)),
			ttl,
			history_generation,
			stats: Arc::new(CacheStats::default()),
			cleanup: Arc::default(),
			pointer_lock: Arc::default(),
		}
	}

	/// Create a two-tier `HybridCache<InMemoryCache, RedisCache>`.
	pub async fn with_redis(
		redis_url: &str,
		ttl: Option<Duration>,
		history_generation: u64,
	) -> Result<Self> {
		let l1 = build_in_memory(ttl);
		let mut l2 = RedisCache::new(redis_url).await?;
		if let Some(ttl) = ttl {
			l2 = l2.with_default_ttl(ttl);
		}
		Ok(Self {
			backend: Backend::Hybrid(HybridCache::new(l1, l2)),
			ttl,
			history_generation,
			stats: Arc::new(CacheStats::default()),
			cleanup: Arc::default(),
			pointer_lock: Arc::default(),
		})
	}

	/// Construct from [`CacheConfig`]. Falls back to `InMemoryCache` if Redis
	/// pool creation fails so PostgreSQL remains authoritative.
	pub async fn from_config(config: &CacheConfig) -> Self {
		let Some(url) = config.redis_url.as_deref() else {
			return Self::in_memory(config.ttl, config.history_generation);
		};
		match Self::with_redis(url, config.ttl, config.history_generation).await {
			Ok(cache) => cache,
			Err(error) => {
				tracing::warn!(%error, "failed to initialize Redis cache backend; falling back to InMemoryCache");
				let cache = Self::in_memory(config.ttl, config.history_generation);
				cache
					.stats
					.cache_errors_fallback
					.fetch_add(1, Ordering::Relaxed);
				cache
			}
		}
	}

	/// Construct a `HybridCache<InMemoryCache, L2>` using a custom L2 backend.
	pub fn with_custom_l2(
		l2: Arc<dyn DynamicL2Cache>,
		ttl: Option<Duration>,
		history_generation: u64,
	) -> Self {
		let l1 = build_in_memory(ttl);
		Self {
			backend: Backend::CustomHybrid(HybridCache::new(l1, DynL2Adapter(l2))),
			ttl,
			history_generation,
			stats: Arc::new(CacheStats::default()),
			cleanup: Arc::default(),
			pointer_lock: Arc::default(),
		}
	}

	/// Return a handle sharing the same cache backend with a different `history_generation`.
	pub fn with_history_generation(&self, history_generation: u64) -> Self {
		Self {
			backend: self.backend.clone(),
			cleanup: self.cleanup.clone(),
			pointer_lock: self.pointer_lock.clone(),
			ttl: self.ttl,
			history_generation,
			stats: self.stats.clone(),
		}
	}

	pub fn history_generation(&self) -> u64 {
		self.history_generation
	}

	pub fn is_hybrid(&self) -> bool {
		!matches!(self.backend, Backend::Memory(_))
	}

	pub fn l1(&self) -> &InMemoryCache {
		self.backend.l1()
	}

	pub fn stats(&self) -> CacheStatsSnapshot {
		self.stats.snapshot()
	}

	pub(crate) fn record_full_rebuild(&self) {
		self.stats.journal_misses.fetch_add(1, Ordering::Relaxed);
		self.stats
			.journal_full_rebuilds
			.fetch_add(1, Ordering::Relaxed);
	}

	pub(crate) fn record_delta_hit(&self) {
		self.stats
			.journal_delta_hits
			.fetch_add(1, Ordering::Relaxed);
	}

	pub(crate) fn record_anomaly(&self) {
		self.stats
			.journal_anomalies_discarded
			.fetch_add(1, Ordering::Relaxed);
	}

	// Cache handles may be constructed outside a Tokio runtime.
	fn ensure_cleanup(&self) {
		if let Some(ttl) = self.ttl {
			self.cleanup.get_or_init(|| {
				let l1 = self.l1().clone();
				l1.start_auto_cleanup(
					ttl.clamp(Duration::from_millis(50), Duration::from_secs(30)),
				);
				Cleanup(l1)
			});
		}
	}

	async fn safe_get<T>(&self, key: &str) -> Option<T>
	where
		T: for<'de> Deserialize<'de> + Serialize + Send + Sync,
	{
		self.ensure_cleanup();
		match self.backend.get::<T>(key).await {
			Ok(value) => value,
			Err(error) => {
				self.stats
					.cache_errors_fallback
					.fetch_add(1, Ordering::Relaxed);
				tracing::warn!(%error, key, "cache read failed; falling back to PostgreSQL");
				None
			}
		}
	}

	async fn safe_set<T>(&self, key: &str, value: &T)
	where
		T: Serialize + Send + Sync,
	{
		self.ensure_cleanup();
		if let Err(error) = self.backend.set(key, value, self.ttl).await {
			self.stats
				.cache_errors_fallback
				.fetch_add(1, Ordering::Relaxed);
			tracing::warn!(%error, key, "cache write failed; continuing without caching");
		}
	}

	pub async fn safe_delete(&self, key: &str) {
		if let Err(error) = self.backend.delete(key).await {
			self.stats
				.cache_errors_fallback
				.fetch_add(1, Ordering::Relaxed);
			tracing::warn!(%error, key, "cache delete failed");
		}
	}

	/// Direct raw write for fault-injection and anomaly tests.
	pub async fn seed_raw<T>(&self, key: &str, value: &T)
	where
		T: Serialize + Send + Sync,
	{
		self.safe_set(key, value).await;
	}

	/// Direct raw read for rollback and isolation verification.
	pub async fn inspect_raw<T>(&self, key: &str) -> Option<T>
	where
		T: for<'de> Deserialize<'de> + Serialize + Send + Sync,
	{
		self.safe_get(key).await
	}

	/// Look up an exact committed Subnode Journal hit matching identity,
	/// format, history generation, target sequence, and head `dedup_key`.
	pub(crate) async fn get_exact_journal(
		&self,
		identity: &JournalIdentity,
		target_sequence: u64,
		target_head_dedup_key: Option<&str>,
	) -> Option<CachedSubnodeJournal> {
		if target_sequence == 0 {
			return None;
		}
		let key = journal_versioned_key(
			identity,
			self.history_generation,
			SUBNODE_JOURNAL_FORMAT_VERSION,
			target_sequence,
		);
		let entry = self.safe_get::<CachedSubnodeJournal>(&key).await?;
		if !self.validate_journal_entry(&entry, identity, target_sequence)
			|| target_head_dedup_key != Some(entry.head_dedup_key.as_str())
		{
			self.record_anomaly();
			return None;
		}
		self.stats
			.journal_exact_hits
			.fetch_add(1, Ordering::Relaxed);
		Some(entry)
	}

	/// Look up an earlier committed state candidate for delta replay when exact
	/// hit missed. Rejects ahead-of-DB candidates and mismatched identities.
	pub(crate) async fn get_delta_candidate(
		&self,
		identity: &JournalIdentity,
		target_sequence: u64,
	) -> Option<CachedSubnodeJournal> {
		if target_sequence == 0 {
			return None;
		}
		let latest_key = journal_latest_key(
			identity,
			self.history_generation,
			SUBNODE_JOURNAL_FORMAT_VERSION,
		);
		let ptr = self.safe_get::<LatestJournalPointer>(&latest_key).await?;
		if ptr.identity != *identity
			|| ptr.history_generation != self.history_generation
			|| ptr.format_version != SUBNODE_JOURNAL_FORMAT_VERSION
		{
			self.record_anomaly();
			return None;
		}
		if ptr.sequence == 0 {
			return None;
		}
		if ptr.sequence > target_sequence {
			// Cache is ahead of PostgreSQL's committed sequence; discard candidate.
			self.record_anomaly();
			tracing::warn!(
				subnode = %identity.subnode,
				cached_sequence = ptr.sequence,
				target_sequence,
				"discarding ahead-of-database journal cache candidate"
			);
			return None;
		}
		let versioned_key = journal_versioned_key(
			identity,
			self.history_generation,
			SUBNODE_JOURNAL_FORMAT_VERSION,
			ptr.sequence,
		);
		let entry = self
			.safe_get::<CachedSubnodeJournal>(&versioned_key)
			.await?;
		if !self.validate_journal_entry(&entry, identity, ptr.sequence) {
			self.record_anomaly();
			return None;
		}
		Some(entry)
	}

	fn validate_journal_entry(
		&self,
		entry: &CachedSubnodeJournal,
		identity: &JournalIdentity,
		expected_sequence: u64,
	) -> bool {
		entry.identity == *identity
			&& entry.history_generation == self.history_generation
			&& entry.format_version == SUBNODE_JOURNAL_FORMAT_VERSION
			&& entry.sequence == expected_sequence
			&& entry.state.sequence == expected_sequence
	}

	/// Publish a committed Subnode Journal state at its exact sequence key, and
	/// advance the `:latest` pointer only monotonically so a late older writer
	/// never overwrites a newer cached version.
	pub(crate) async fn publish_journal_state(&self, entry: &CachedSubnodeJournal) {
		if entry.sequence == 0
			|| entry.history_generation != self.history_generation
			|| entry.format_version != SUBNODE_JOURNAL_FORMAT_VERSION
			|| entry.state.sequence != entry.sequence
		{
			return;
		}
		let versioned_key = journal_versioned_key(
			&entry.identity,
			self.history_generation,
			SUBNODE_JOURNAL_FORMAT_VERSION,
			entry.sequence,
		);
		self.safe_set(&versioned_key, entry).await;

		let latest_key = journal_latest_key(
			&entry.identity,
			self.history_generation,
			SUBNODE_JOURNAL_FORMAT_VERSION,
		);
		let ptr = LatestJournalPointer {
			identity: entry.identity.clone(),
			history_generation: self.history_generation,
			format_version: SUBNODE_JOURNAL_FORMAT_VERSION,
			sequence: entry.sequence,
		};
		if let Backend::Hybrid(hybrid) = &self.backend {
			match advance_redis(hybrid.l2(), &latest_key, &ptr, self.ttl).await {
				Ok(true) => (),
				Ok(false) => {
					self.stats
						.journal_late_writes_skipped
						.fetch_add(1, Ordering::Relaxed);
				}
				Err(error) => {
					self.stats
						.cache_errors_fallback
						.fetch_add(1, Ordering::Relaxed);
					tracing::warn!(%error, "journal pointer update failed");
				}
			}
			return;
		}
		let _guard = self.pointer_lock.lock().await;
		if let Some(existing) = self.safe_get::<LatestJournalPointer>(&latest_key).await
			&& existing.identity == entry.identity
			&& existing.history_generation == self.history_generation
			&& existing.format_version == SUBNODE_JOURNAL_FORMAT_VERSION
			&& existing.sequence >= entry.sequence
		{
			self.stats
				.journal_late_writes_skipped
				.fetch_add(1, Ordering::Relaxed);
			return;
		}
		self.safe_set(&latest_key, &ptr).await;
	}

	/// Look up an admitted Run's immutable Binding snapshot after PostgreSQL
	/// has verified the Run's existence and Tenant/Node/Thread identity.
	pub(crate) async fn get_binding_snapshot(
		&self,
		identity: &BindingIdentity,
	) -> Option<serde_json::Value> {
		let key = binding_snapshot_key(
			identity,
			self.history_generation,
			BINDING_SNAPSHOT_FORMAT_VERSION,
		);
		let Some(entry) = self.safe_get::<CachedBindingSnapshot>(&key).await else {
			self.stats.binding_misses.fetch_add(1, Ordering::Relaxed);
			return None;
		};
		if entry.identity != *identity
			|| entry.history_generation != self.history_generation
			|| entry.format_version != BINDING_SNAPSHOT_FORMAT_VERSION
		{
			self.record_anomaly();
			self.stats.binding_misses.fetch_add(1, Ordering::Relaxed);
			return None;
		}
		self.stats.binding_hits.fetch_add(1, Ordering::Relaxed);
		Some(entry.snapshot)
	}

	/// Publish a committed Run's immutable Binding snapshot.
	pub(crate) async fn publish_binding_snapshot(
		&self,
		identity: &BindingIdentity,
		snapshot: serde_json::Value,
	) {
		if snapshot.is_null() {
			return;
		}
		let key = binding_snapshot_key(
			identity,
			self.history_generation,
			BINDING_SNAPSHOT_FORMAT_VERSION,
		);
		let entry = CachedBindingSnapshot {
			identity: identity.clone(),
			history_generation: self.history_generation,
			format_version: BINDING_SNAPSHOT_FORMAT_VERSION,
			snapshot,
		};
		self.safe_set(&key, &entry).await;
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn sample_identity(subnode: Uuid) -> JournalIdentity {
		JournalIdentity {
			deployment: "aidash://node-a".into(),
			placement: "placement-a".into(),
			tenant: "acme".into(),
			node: "node-1".into(),
			card_trace: Uuid::from_u128(10),
			subnode,
			origin: "aidash/1766966400/700".into(),
		}
	}

	fn sample_entry(
		identity: &JournalIdentity,
		sequence: u64,
		dedup: &str,
	) -> CachedSubnodeJournal {
		let mut state = State::default();
		state.sequence = sequence;
		CachedSubnodeJournal {
			identity: identity.clone(),
			history_generation: 1,
			format_version: SUBNODE_JOURNAL_FORMAT_VERSION,
			sequence,
			head_dedup_key: dedup.into(),
			head_event_digest: format!("digest-{sequence}"),
			management_subnode: None,
			state,
		}
	}

	#[tokio::test]
	async fn concurrent_publishers_cannot_regress_the_redis_pointer() {
		use reinhardt::test::testcontainers::{
			GenericImage,
			core::{IntoContainerPort, WaitFor},
			runners::AsyncRunner,
		};
		let redis = GenericImage::new("redis", "8.0.0")
			.with_exposed_port(6379.tcp())
			.with_wait_for(WaitFor::message_on_stdout("Ready to accept connections"))
			.start()
			.await
			.unwrap();
		let port = redis.get_host_port_ipv4(6379).await.unwrap();
		let url = format!("redis://127.0.0.1:{port}");
		let first = JournalCache::with_redis(&url, Some(Duration::from_secs(60)), 1)
			.await
			.unwrap();
		let second = JournalCache::with_redis(&url, Some(Duration::from_secs(60)), 1)
			.await
			.unwrap();
		let id = sample_identity(Uuid::new_v4());
		first
			.publish_journal_state(&sample_entry(&id, 1, "one"))
			.await;
		let older = sample_entry(&id, 2, "two");
		let newer = sample_entry(&id, 3, "three");
		tokio::join!(
			first.publish_journal_state(&older),
			second.publish_journal_state(&newer)
		);
		first.publish_journal_state(&older).await;
		let observer = JournalCache::with_redis(&url, None, 1).await.unwrap();
		for reader in [&first, &second, &observer] {
			assert_eq!(
				reader.get_delta_candidate(&id, 4).await.unwrap().sequence,
				3
			);
		}
	}

	struct FailingL2;

	#[async_trait]
	impl DynamicL2Cache for FailingL2 {
		async fn get_raw(&self, _: &str) -> reinhardt::core::exception::Result<Option<Vec<u8>>> {
			Err(reinhardt::core::exception::Error::Http(
				"simulated redis outage".into(),
			))
		}
		async fn set_raw(
			&self,
			_: &str,
			_: Vec<u8>,
			_: Option<Duration>,
		) -> reinhardt::core::exception::Result<()> {
			Err(reinhardt::core::exception::Error::Http(
				"simulated redis outage".into(),
			))
		}
		async fn delete_raw(&self, _: &str) -> reinhardt::core::exception::Result<()> {
			Err(reinhardt::core::exception::Error::Http(
				"simulated redis outage".into(),
			))
		}
		async fn has_key_raw(&self, _: &str) -> reinhardt::core::exception::Result<bool> {
			Err(reinhardt::core::exception::Error::Http(
				"simulated redis outage".into(),
			))
		}
		async fn clear_raw(&self) -> reinhardt::core::exception::Result<()> {
			Err(reinhardt::core::exception::Error::Http(
				"simulated redis outage".into(),
			))
		}
	}

	#[tokio::test]
	async fn expired_versions_are_reclaimed_without_reading_the_old_key() {
		let cache = JournalCache::in_memory(Some(Duration::from_millis(50)), 1);
		cache.safe_set("old", &1_u64).await;
		assert_eq!(cache.l1().get_statistics().await.entry_count, 1);
		let next = cache.with_history_generation(2);
		drop(cache);
		tokio::time::timeout(Duration::from_secs(3), async {
			while next.l1().get_statistics().await.entry_count != 0 {
				tokio::time::sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("unread expired keys must be reclaimed");
	}

	#[rstest::rstest]
	fn cache_config_validates_memory_and_redis_settings() {
		let memory = CacheConfig::from_settings(
			&CacheSettings::default(),
			&crate::config::settings::JournalCacheSettings {
				history_generation: 1,
			},
		)
		.unwrap();
		assert_eq!(memory.redis_url, None);
		assert_eq!(memory.ttl, Some(Duration::from_secs(300)));
		assert_eq!(memory.history_generation, 1);

		let redis_settings: CacheSettings = serde_json::from_value(serde_json::json!({
			"backend": "redis",
			"location": "redis://127.0.0.1:6379",
			"timeout": 120
		}))
		.unwrap();
		let redis = CacheConfig::from_settings(
			&redis_settings,
			&crate::config::settings::JournalCacheSettings {
				history_generation: 3,
			},
		)
		.unwrap();
		assert_eq!(redis.redis_url.as_deref(), Some("redis://127.0.0.1:6379"));
		assert_eq!(redis.ttl, Some(Duration::from_secs(120)));
		assert_eq!(redis.history_generation, 3);

		let no_expiry: CacheSettings =
			serde_json::from_value(serde_json::json!({"backend":"memory","timeout":0})).unwrap();
		assert!(
			CacheConfig::from_settings(
				&no_expiry,
				&crate::config::settings::JournalCacheSettings {
					history_generation: 1
				}
			)
			.is_err()
		);

		let missing_location: CacheSettings =
			serde_json::from_value(serde_json::json!({"backend": "redis"})).unwrap();
		assert!(
			CacheConfig::from_settings(
				&missing_location,
				&crate::config::settings::JournalCacheSettings {
					history_generation: 1,
				},
			)
			.is_err()
		);
	}

	#[rstest::rstest]
	fn cache_keys_scope_every_required_dimension_without_collisions() {
		let subnode = Uuid::from_u128(42);
		let a = sample_identity(subnode);
		let mut b = a.clone();
		b.tenant = "acme:n=other".into();
		assert_ne!(
			journal_versioned_key(&a, 1, SUBNODE_JOURNAL_FORMAT_VERSION, 7),
			journal_versioned_key(&b, 1, SUBNODE_JOURNAL_FORMAT_VERSION, 7),
		);
		let mut erased = a.clone();
		erased.origin = "aidash/1766966400/701".into();
		assert_ne!(
			journal_versioned_key(&a, 1, SUBNODE_JOURNAL_FORMAT_VERSION, 7),
			journal_versioned_key(&erased, 1, SUBNODE_JOURNAL_FORMAT_VERSION, 7),
		);
		assert_ne!(
			journal_latest_key(&a, 1, SUBNODE_JOURNAL_FORMAT_VERSION),
			journal_latest_key(&erased, 1, SUBNODE_JOURNAL_FORMAT_VERSION),
		);
		let key = journal_versioned_key(&a, 2, SUBNODE_JOURNAL_FORMAT_VERSION, 99);
		assert!(key.contains("d=aidash%3A%2F%2Fnode-a"));
		assert!(key.contains("placement=placement-a"));
		assert!(key.contains("t=acme"));
		assert!(key.contains("n=node-1"));
		assert!(key.contains(&format!("card={}", a.card_trace)));
		assert!(key.contains(&format!("sub={subnode}")));
		assert!(key.contains("origin=aidash%2F1766966400%2F700"));
		assert!(key.contains("hg=2"));
		assert!(key.contains("seq=99"));
	}

	#[tokio::test]
	async fn late_older_write_and_ahead_or_mismatched_entries_are_rejected() {
		let cache = JournalCache::in_memory(Some(Duration::from_secs(60)), 1);
		let id = sample_identity(Uuid::from_u128(100));

		let v105 = sample_entry(&id, 105, "k-105");
		let v100 = sample_entry(&id, 100, "k-100");
		cache.publish_journal_state(&v105).await;
		cache.publish_journal_state(&v100).await;

		let latest_key = journal_latest_key(&id, 1, SUBNODE_JOURNAL_FORMAT_VERSION);
		let ptr: LatestJournalPointer = cache.inspect_raw(&latest_key).await.unwrap();
		assert_eq!(ptr.sequence, 105);
		assert_eq!(cache.stats().journal_late_writes_skipped, 1);

		assert!(
			cache
				.get_exact_journal(&id, 105, Some("k-105"))
				.await
				.is_some()
		);
		// Mismatched dedup_key is discarded as an anomaly.
		assert!(
			cache
				.get_exact_journal(&id, 105, Some("k-other"))
				.await
				.is_none()
		);
		// Cache ahead (latest=105 when target=102) is discarded.
		assert!(cache.get_delta_candidate(&id, 102).await.is_none());
		assert!(cache.stats().journal_anomalies_discarded >= 2);
	}

	#[tokio::test]
	async fn hybrid_l2_errors_fall_back_gracefully_without_failing() {
		let cache =
			JournalCache::with_custom_l2(Arc::new(FailingL2), Some(Duration::from_secs(60)), 1);
		let id = sample_identity(Uuid::from_u128(200));
		let entry = sample_entry(&id, 3, "k-3");
		cache.publish_journal_state(&entry).await;
		// L1 succeeded before L2 failed on write; clearing L1 forces L2 read error fallback.
		cache.l1().clear().await.unwrap();
		assert!(cache.get_exact_journal(&id, 3, Some("k-3")).await.is_none());
		assert!(cache.stats().cache_errors_fallback >= 2);
	}
}
