//! Direct internal ACP control API service, single-Operation token verification,
//! and AES-256-GCM encrypted profile/session/manifest storage backed by
//! PostgreSQL (`external_agent_profiles.state`) and `BlobStore` (ADR 0279).
//!
//! All state is stored in PostgreSQL and `BlobStore` so trusted ACP Pods can
//! talk to any `server` Pod replica while any `worker` Pod reconciles the
//! Operation, with zero sticky routing or Pod-local state.

use std::{
	collections::{BTreeMap, HashMap},
	sync::{Arc, LazyLock, Mutex},
	time::Duration,
};

use aes_gcm::{
	Aes256Gcm, KeyInit, Nonce,
	aead::{AeadCore, AeadInPlace, OsRng},
};
use aidash_application::{
	OutsideTx,
	ports::{
		blob_store::{FencedBlobs as _, StorageGeneration},
		capabilities::reconciliation::DirectAcpPermission,
	},
	tenancy::TenancyScope,
};
use aidash_domain::{
	capabilities::Digest,
	external_agent::{
		AcpProfileKey, AcpProfileMode, Harness,
		sign_in::{Challenge, validate_callback_url, validate_challenge},
	},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::Notify;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::super::repositories::{
	external_agent_history,
	external_agent_profiles::{
		self, DirectControlJobState, EncryptedBundleRef, StoredBlobEntry, StoredControlPermission,
		StoredSessionArchive,
	},
};
use crate::{Error, Result, federation::Federation, store::Store};

pub(crate) const TOKEN_PREFIX: &str = "aidash-acp-op-v1.";
const TOKEN_HKDF_SALT: &[u8] = b"aidash-acp-control-token/v1";
const BUNDLE_HKDF_SALT: &[u8] = b"aidash-acp-external-bundle/v1";
const MAX_PROFILE_BYTES: usize = 128 << 20;
const MAX_SESSION_BYTES: usize = 256 << 20;
const MAX_OUTPUT_BYTES: u64 = 1 << 30;
const MAX_OUTPUT_CHUNK_BYTES: usize = 16 << 20;
const BUNDLE_STREAM_CHUNK_BYTES: usize = 128 * 1024;
/// Absolute lifetime for a decrypted bundle download producer task, matching
/// the ACP client's own 120 s download timeout.
const BUNDLE_STREAM_DEADLINE: Duration = Duration::from_secs(120);
const BUNDLE_MEMORY_WAIT: Duration = Duration::from_secs(5);
/// Envelope headroom on `POST /internal/acp/v1/jobs/{id}/complete` beyond the
/// 4 MiB history report budget for reply metadata and artifact receipts.
const COMPLETE_ENVELOPE_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_COMPLETE_BYTES: usize =
	crate::apps::execution::serializers::external_agent_history::MAX_REPORT_BYTES
		+ COMPLETE_ENVELOPE_BYTES;
const MAX_SESSION_ARCHIVES_PER_PROFILE: usize = 64;
/// Extra lifetime beyond `timeout_seconds` for single-Operation tokens and
/// profile checkout leases: covers 300 s startup/staging + 120 s finish grace
/// + 30 s Pod termination slack (450 s) plus 90 s scheduling/image-pull headroom.
const TOKEN_AND_LEASE_MARGIN_SECONDS: i64 = 540;
const PERMISSION_POLL_SLICE: Duration = Duration::from_secs(15);
const CALLBACK_POLL_SLICE: Duration = Duration::from_secs(10);
const DB_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Best-effort process-local wakeups so co-located server + worker replicas
/// wake immediately; cross-replica callers wake on the short DB poll slice.
static LOCAL_SIGNALS: LazyLock<Mutex<HashMap<Uuid, Arc<Notify>>>> =
	LazyLock::new(|| Mutex::new(HashMap::new()));

fn local_signal(operation_id: Uuid) -> Arc<Notify> {
	let mut guard = LOCAL_SIGNALS.lock().expect("ACP local signal map");
	Arc::clone(
		guard
			.entry(operation_id)
			.or_insert_with(|| Arc::new(Notify::new())),
	)
}

fn wake_local(operation_id: Uuid) {
	let notify = {
		let guard = LOCAL_SIGNALS.lock().expect("ACP local signal map");
		guard.get(&operation_id).cloned()
	};
	if let Some(notify) = notify {
		notify.notify_waiters();
	}
}

fn drop_local(operation_id: Uuid) {
	let mut guard = LOCAL_SIGNALS.lock().expect("ACP local signal map");
	if let Some(notify) = guard.remove(&operation_id) {
		notify.notify_waiters();
	}
}

/// Verified claims bound to exactly one External Agent Operation (ADR 0279).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AcpOperationClaims {
	pub operation_id: Uuid,
	pub run_id: Uuid,
	pub tenant: String,
	pub requester_subject: String,
	pub harness: String,
	pub credential_generation: u64,
	pub allow_profile_write: bool,
	pub allow_session_write: bool,
	pub exp: i64,
}

impl AcpOperationClaims {
	pub(crate) fn profile_key(&self) -> Result<AcpProfileKey> {
		let harness = parse_harness(&self.harness)?;
		AcpProfileKey::new(self.tenant.clone(), self.requester_subject.clone(), harness)
			.map_err(Into::into)
	}
}

pub(crate) fn parse_harness(raw: &str) -> Result<Harness> {
	match raw {
		"claude_code" => Ok(Harness::ClaudeCode),
		"codex" => Ok(Harness::Codex),
		"antigravity" => Ok(Harness::Antigravity),
		other => Err(Error::Invalid(format!("unknown harness: {other}"))),
	}
}

/// Whether a bearer token belongs to the ACP single-Operation token namespace.
pub(crate) fn recognizes(token: &str) -> bool {
	token.starts_with(TOKEN_PREFIX)
}

/// Extract the Operation UUID from `/internal/acp/v1/jobs/{id}/...`.
pub(crate) fn path_operation_id(path: &str) -> Option<Uuid> {
	let rest = path.strip_prefix("/internal/acp/v1/jobs/")?;
	let segment = rest.split('/').next()?;
	Uuid::parse_str(segment).ok()
}

fn token_mac_key(seed_key: &[u8; 32]) -> Zeroizing<[u8; 32]> {
	let hkdf = Hkdf::<Sha256>::new(Some(TOKEN_HKDF_SALT), seed_key);
	let mut key = Zeroizing::new([0u8; 32]);
	hkdf.expand(b"hmac-sha256", key.as_mut())
		.expect("fixed HKDF output");
	key
}

fn bundle_aead_key(seed_key: &[u8; 32]) -> Zeroizing<[u8; 32]> {
	let hkdf = Hkdf::<Sha256>::new(Some(BUNDLE_HKDF_SALT), seed_key);
	let mut key = Zeroizing::new([0u8; 32]);
	hkdf.expand(b"aes-256-gcm", key.as_mut())
		.expect("fixed HKDF output");
	key
}

/// Mint a short-lived, single-Operation bearer token for a trusted ACP Pod.
pub(crate) fn mint_token(seed_key: &[u8; 32], claims: &AcpOperationClaims) -> Result<String> {
	let payload = serde_json::to_vec(claims)?;
	let payload_b64 = URL_SAFE_NO_PAD.encode(payload);
	let key = token_mac_key(seed_key);
	let mut mac =
		<Hmac<Sha256> as Mac>::new_from_slice(key.as_ref()).expect("HMAC accepts any key size");
	mac.update(payload_b64.as_bytes());
	let sig_b64 = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
	Ok(format!("{TOKEN_PREFIX}{payload_b64}.{sig_b64}"))
}

/// Verify a single-Operation bearer token against its HMAC signature, expiry,
/// and the Operation ID in the request path.
pub(crate) fn verify_token(
	seed_key: &[u8; 32],
	token: &str,
	expected_operation: Uuid,
	now_unix: i64,
) -> Result<AcpOperationClaims> {
	let body = token
		.strip_prefix(TOKEN_PREFIX)
		.ok_or(Error::Unauthorized)?;
	let (payload_b64, sig_b64) = body.split_once('.').ok_or(Error::Unauthorized)?;
	let sig = URL_SAFE_NO_PAD
		.decode(sig_b64)
		.map_err(|_| Error::Unauthorized)?;
	let key = token_mac_key(seed_key);
	let mut mac =
		<Hmac<Sha256> as Mac>::new_from_slice(key.as_ref()).expect("HMAC accepts any key size");
	mac.update(payload_b64.as_bytes());
	mac.verify_slice(&sig).map_err(|_| Error::Unauthorized)?;
	let payload = URL_SAFE_NO_PAD
		.decode(payload_b64)
		.map_err(|_| Error::Unauthorized)?;
	let claims: AcpOperationClaims =
		serde_json::from_slice(&payload).map_err(|_| Error::Unauthorized)?;
	if claims.exp <= now_unix {
		return Err(Error::Unauthorized);
	}
	if claims.operation_id != expected_operation {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	Ok(claims)
}

fn bundle_aad(tenant: &str, kind: &str, owner: &str, generation: u64) -> Vec<u8> {
	let mut aad = b"aidash-acp-bundle/v1".to_vec();
	for part in [
		tenant.as_bytes(),
		kind.as_bytes(),
		owner.as_bytes(),
		&generation.to_be_bytes(),
	] {
		aad.extend_from_slice(&(part.len() as u64).to_be_bytes());
		aad.extend_from_slice(part);
	}
	aad
}

/// Encrypt `buffer` in place with AES-256-GCM bound to `(tenant, kind, owner,
/// generation)`, avoiding a full second allocation for large profile/session
/// archives (only the 16-byte authentication tag is appended).
pub(crate) fn seal_bundle_in_place(
	seed_key: &[u8; 32],
	tenant: &str,
	kind: &str,
	owner: &str,
	generation: u64,
	buffer: &mut Vec<u8>,
) -> Result<String> {
	let key = bundle_aead_key(seed_key);
	let cipher = Aes256Gcm::new_from_slice(key.as_ref()).expect("256-bit key");
	let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
	let aad = bundle_aad(tenant, kind, owner, generation);
	buffer.reserve(16);
	cipher
		.encrypt_in_place(&nonce, &aad, buffer)
		.map_err(|_| Error::Invalid("ACP bundle encryption failed".into()))?;
	Ok(URL_SAFE_NO_PAD.encode(nonce.as_slice()))
}

/// Encrypt a `/profile` bundle, `/session` archive, or job manifest with
/// AES-256-GCM bound to `(tenant, kind, owner, generation)`.
pub(crate) fn seal_bundle(
	seed_key: &[u8; 32],
	tenant: &str,
	kind: &str,
	owner: &str,
	generation: u64,
	plaintext: &[u8],
) -> Result<(String, Vec<u8>)> {
	let mut buffer = Vec::with_capacity(plaintext.len().saturating_add(16));
	buffer.extend_from_slice(plaintext);
	let nonce_b64 = seal_bundle_in_place(seed_key, tenant, kind, owner, generation, &mut buffer)?;
	Ok((nonce_b64, buffer))
}

/// Decrypt an AES-256-GCM bundle in place after verifying its AAD. Wrapping
/// `ciphertext` in `Zeroizing` guarantees plaintext secrets are wiped on error
/// or drop without allocating a second full buffer.
pub(crate) fn open_bundle_in_place(
	seed_key: &[u8; 32],
	tenant: &str,
	kind: &str,
	owner: &str,
	generation: u64,
	nonce_b64: &str,
	ciphertext: Vec<u8>,
) -> Result<Zeroizing<Vec<u8>>> {
	let nonce = URL_SAFE_NO_PAD
		.decode(nonce_b64)
		.map_err(|_| Error::Invalid("invalid ACP bundle nonce".into()))?;
	if nonce.len() != 12 {
		return Err(Error::Invalid("invalid ACP bundle nonce length".into()));
	}
	let key = bundle_aead_key(seed_key);
	let cipher = Aes256Gcm::new_from_slice(key.as_ref()).expect("256-bit key");
	let aad = bundle_aad(tenant, kind, owner, generation);
	let mut buffer = Zeroizing::new(ciphertext);
	cipher
		.decrypt_in_place(Nonce::from_slice(&nonce), &aad, &mut *buffer)
		.map_err(|_| Error::Invalid("ACP bundle decryption failed".into()))?;
	Ok(buffer)
}

/// Decrypt an AES-256-GCM bundle after verifying its AAD.
#[cfg(test)]
pub(crate) fn open_bundle(
	seed_key: &[u8; 32],
	tenant: &str,
	kind: &str,
	owner: &str,
	generation: u64,
	nonce_b64: &str,
	ciphertext: &[u8],
) -> Result<Zeroizing<Vec<u8>>> {
	open_bundle_in_place(
		seed_key,
		tenant,
		kind,
		owner,
		generation,
		nonce_b64,
		ciphertext.to_vec(),
	)
}

struct OwnedBundle {
	// Declared before `_permits` so Rust drops (zeroizes and frees) plaintext
	// secrets before returning the memory permits.
	data: Zeroizing<Vec<u8>>,
	_permits: crate::database::admission::HttpMemoryPermit,
}

/// Streams decrypted bundle bytes in bounded 128 KiB chunks from a detached
/// producer task that owns both `Zeroizing<Vec<u8>>` and the
/// [`crate::database::admission::HttpMemoryPermit`].
///
/// The bounded channel (capacity 1) and absolute deadline
/// (`BUNDLE_STREAM_DEADLINE`) guarantee that a stalled client cannot hold
/// plaintext secrets or memory permits indefinitely. If the receiver drops
/// early or the deadline fires, the producer exits and zeroizes/frees the
/// plaintext before releasing the permits. If the channel closes before all
/// bytes were delivered, the stream yields `Err` so a truncated download never
/// appears complete.
pub(crate) struct ZeroizingBodyStream {
	receiver: tokio::sync::mpsc::Receiver<bytes::Bytes>,
	remaining: u64,
}

impl ZeroizingBodyStream {
	fn spawn(
		drain_slot: Arc<tokio::sync::Mutex<aidash_application::task_group::DrainSupervisor>>,
		data: Zeroizing<Vec<u8>>,
		permits: crate::database::admission::HttpMemoryPermit,
		timeout: Duration,
	) -> Result<Self> {
		let total = data.len() as u64;
		let (sender, receiver) = tokio::sync::mpsc::channel(1);
		let deadline = tokio::time::Instant::now() + timeout;
		crate::database::provider_io::spawn_detached_under(drain_slot, async move {
			let mut owned = OwnedBundle {
				data,
				_permits: permits,
			};
			let mut offset = 0usize;
			while offset < owned.data.len() {
				let end = offset
					.saturating_add(BUNDLE_STREAM_CHUNK_BYTES)
					.min(owned.data.len());
				let chunk = bytes::Bytes::copy_from_slice(&owned.data[offset..end]);
				zeroize::Zeroize::zeroize(&mut owned.data[offset..end]);
				offset = end;
				match tokio::time::timeout_at(deadline, sender.send(chunk)).await {
					Ok(Ok(())) => {}
					Ok(Err(_)) | Err(_) => break,
				}
			}
			drop(owned);
		})
		.map_err(|error| Error::Unavailable(error.to_string()))?;
		Ok(Self {
			receiver,
			remaining: total,
		})
	}
}

impl futures_util::Stream for ZeroizingBodyStream {
	type Item = std::result::Result<bytes::Bytes, Box<dyn std::error::Error + Send + Sync>>;

	fn poll_next(
		mut self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
	) -> std::task::Poll<Option<Self::Item>> {
		if self.remaining == 0 {
			return std::task::Poll::Ready(None);
		}
		match self.receiver.poll_recv(cx) {
			std::task::Poll::Ready(Some(chunk)) => {
				self.remaining = self.remaining.saturating_sub(chunk.len() as u64);
				std::task::Poll::Ready(Some(Ok(chunk)))
			}
			std::task::Poll::Ready(None) => {
				let remaining = self.remaining;
				self.remaining = 0;
				std::task::Poll::Ready(Some(Err(Box::new(std::io::Error::new(
					std::io::ErrorKind::UnexpectedEof,
					format!(
						"ACP bundle stream closed before completion ({remaining} bytes remaining)"
					),
				)))))
			}
			std::task::Poll::Pending => std::task::Poll::Pending,
		}
	}
}

#[allow(clippy::too_many_arguments)]
async fn put_encrypted_blob(
	outside: &mut OutsideTx,
	store: &Store,
	seed_key: &[u8; 32],
	tenant: &str,
	kind: &str,
	owner: &str,
	generation: u64,
	plaintext: &[u8],
	now: DateTime<Utc>,
) -> Result<EncryptedBundleRef> {
	let (nonce_b64, ciphertext) =
		seal_bundle(seed_key, tenant, kind, owner, generation, plaintext)?;
	let holder_kind = format!("acp_{kind}");
	let entry = put_raw_blob(outside, store, tenant, &holder_kind, owner, ciphertext).await?;
	Ok(EncryptedBundleRef {
		digest: entry.digest,
		bytes: entry.size,
		nonce_b64,
		generation,
		storage_generation: entry.storage_generation,
		saved_by_operation_id: None,
		updated_at: now,
	})
}

async fn get_encrypted_blob(
	outside: &mut OutsideTx,
	store: &Store,
	seed_key: &[u8; 32],
	tenant: &str,
	kind: &str,
	owner: &str,
	reference: &EncryptedBundleRef,
) -> Result<Option<Zeroizing<Vec<u8>>>> {
	let entry = StoredBlobEntry {
		digest: reference.digest.clone(),
		size: reference.bytes,
		storage_generation: reference.storage_generation,
	};
	let Some(ciphertext) = read_blob_optional(outside, store, tenant, &entry).await? else {
		return Ok(None);
	};
	let plaintext = open_bundle_in_place(
		seed_key,
		tenant,
		kind,
		owner,
		reference.generation,
		&reference.nonce_b64,
		ciphertext,
	)?;
	Ok(Some(plaintext))
}

#[allow(clippy::too_many_arguments)]
async fn open_encrypted_blob_stream(
	outside: &mut OutsideTx,
	store: &Store,
	seed_key: &[u8; 32],
	tenant: &str,
	kind: &str,
	owner: &str,
	reference: &EncryptedBundleRef,
	wait: Duration,
) -> Result<Option<(u64, ZeroizingBodyStream)>> {
	// Peak memory is 1x the ciphertext decrypted in place into `Zeroizing<Vec<u8>>`
	// plus the 128 KiB streaming chunk. Acquire from the shared HTTP half-ceiling
	// budget first and then the shared process-wide budget so large HTTP bodies
	// and bundle downloads together leave the other half for Steps. Cap at the
	// HTTP half ceiling so a single max-size download runs alone rather than
	// returning 503 forever.
	let permits = match crate::database::admission::acquire_http_memory(
		store.step_admission.http_memory(),
		store.step_admission.memory(),
		tenant,
		reference.bytes,
		wait,
		"acp_bundle_get",
	)
	.await
	{
		Ok(permits) => permits,
		Err(crate::database::admission::HttpMemoryRefusal::Refused(refusal)) => {
			return Err(Error::from(aidash_application::Error::from(refusal)));
		}
		Err(crate::database::admission::HttpMemoryRefusal::TimedOut) => {
			return Err(Error::Unavailable(format!(
				"ACP {kind} download busy: memory budget exhausted for {} bytes",
				reference.bytes
			)));
		}
	};
	let Some(plaintext) =
		get_encrypted_blob(outside, store, seed_key, tenant, kind, owner, reference).await?
	else {
		return Ok(None);
	};
	let len = plaintext.len() as u64;
	let stream = ZeroizingBodyStream::spawn(
		store.run_drains.service_slot("acp_bundle_stream"),
		plaintext,
		permits,
		BUNDLE_STREAM_DEADLINE,
	)?;
	Ok(Some((len, stream)))
}

async fn put_raw_blob(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	holder_kind: &str,
	holder_id: &str,
	bytes: Vec<u8>,
) -> Result<StoredBlobEntry> {
	let digest = Digest::from_bytes(Sha256::digest(&bytes).into());
	let size = bytes.len() as u64;
	put_raw_blob_from_reader(
		outside,
		store,
		tenant,
		holder_kind,
		holder_id,
		digest,
		size,
		Box::pin(std::io::Cursor::new(bytes)),
	)
	.await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn put_raw_blob_from_reader(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	holder_kind: &str,
	holder_id: &str,
	digest: Digest,
	size: u64,
	reader: aidash_application::ports::blob_store::BlobReader,
) -> Result<StoredBlobEntry> {
	put_raw_blob_from_reader_inner(
		outside,
		store,
		tenant,
		holder_kind,
		holder_id,
		digest,
		size,
		reader,
		None,
	)
	.await
}

/// Delete superseded `core_blob_references` matching `ref_targets` (restricted
/// to `locked_digests`, never removing `keep_digest` for exact replacement
/// holders), mark newly unreferenced `core_blobs` rows in `core_blob_deletions`
/// with `catalogued = false`, remove their `core_blobs` rows, and return the
/// total quota credit to offset the replacement charge in the same transaction.
async fn reclaim_superseded_refs_tx(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	keep_digest: &str,
	ref_targets: &[(&str, &str, bool)],
	locked_digests: &std::collections::BTreeSet<String>,
) -> Result<i64> {
	use crate::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking};
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};

	let mut removed_digests = std::collections::BTreeSet::new();
	for &(target_kind, target_holder, is_like) in ref_targets {
		let mut del = Query::delete();
		del.from_table(Alias::new("core_blob_references"))
			.and_where(Expr::col(Alias::new("tenant")).eq(tenant))
			.and_where(Expr::col(Alias::new("holder_kind")).eq(target_kind))
			.and_where(if is_like {
				Expr::col(Alias::new("holder_id")).like(target_holder)
			} else {
				Expr::col(Alias::new("holder_id")).eq(target_holder)
			})
			.and_where(
				Expr::col(Alias::new("digest")).is_in(locked_digests.iter().map(String::as_str)),
			);
		if !is_like {
			del.and_where(Expr::col(Alias::new("digest")).ne(keep_digest));
		}
		// orm-query-exception: consumes superseded ACP holder references atomically with quota conversion.
		let delete_sql = format!("{} RETURNING digest", del.to_string(PostgresQueryBuilder));
		let batch: Vec<String> = crate::database::native::query_scalar(&delete_sql)
			.scalar_all(&mut **tx)
			.await?;
		removed_digests.extend(batch);
	}
	let mut credit: i64 = 0;
	for old_digest in removed_digests {
		if old_digest == keep_digest {
			continue;
		}
		if super::super::repositories::blob_fencing::deleting(tx, tenant, &old_digest).await? {
			continue;
		}
		let blob_row = Query::select()
			.columns([Alias::new("size"), Alias::new("storage_generation")])
			.from(Alias::new("core_blobs"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(old_digest.as_str())))
			.to_owned();
		let locked = lock_order::query_optional(
			tx.as_mut(),
			LockResource::CoreBlobs,
			vec![LockKey::Text(format!("{tenant}:{old_digest}"))],
			LockMode::Update,
			Some(NonBlocking::SkipLocked),
			blob_row,
			None,
		)
		.await?;
		let Some(locked) = locked else {
			continue;
		};
		let unowned: Option<String> = crate::database::native::query_scalar(
			&super::super::repositories::reclamation::unreferenced_blobs_query()
				.column(Alias::new("digest"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(old_digest.as_str())))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?;
		if unowned.is_none() {
			continue;
		}
		let old_size: i64 = locked.try_get("size")?;
		let old_gen: i64 = locked.try_get("storage_generation")?;
		let parsed_old: Digest = old_digest
			.parse()
			.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
		// Mark `catalogued = false` because its quota credit is applied
		// immediately in the caller's net delta; background deletion removes
		// only the physical object bytes.
		super::super::repositories::blob_fencing::deletion::mark(
			tx,
			tenant,
			parsed_old,
			StorageGeneration::from_column(old_gen)?,
			old_size,
			false,
		)
		.await?;
		// orm-query-exception: removes the unreferenced superseded blob catalogue row in the same conversion transaction.
		let drop_blob_sql = Query::delete()
			.from_table(Alias::new("core_blobs"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(old_digest.as_str())))
			.to_string(PostgresQueryBuilder);
		crate::database::native::query(&drop_blob_sql)
			.execute(&mut **tx)
			.await?;
		credit = credit
			.checked_add(old_size)
			.ok_or_else(|| Error::Invalid("ACP quota credit overflow".into()))?;
	}
	Ok(credit)
}

/// Reservation outcome from [`reserve_and_upload_acp_blob`]. Making this an
/// enum prevents [`publish_acp_blob_tx`] from ever registering an un-uploaded
/// generation when reusing a catalogued digest.
#[derive(Clone, Copy, Debug)]
enum AcpBlobReservation {
	/// A fresh `target_generation` was reserved in `core_blob_uploads` and
	/// uploaded to `BlobStore`; publication may insert `core_blobs` with it.
	Uploaded {
		target_generation: StorageGeneration,
		reservation_id: Uuid,
	},
	/// An existing catalogued `pinned_generation` was pinned in
	/// `core_blob_uploads` without uploading; publication must reuse the
	/// catalogued row and must never register a new generation.
	Reused {
		#[allow(dead_code)]
		pinned_generation: StorageGeneration,
		reservation_id: Uuid,
	},
}

impl AcpBlobReservation {
	fn reservation_id(self) -> Uuid {
		match self {
			Self::Uploaded { reservation_id, .. } | Self::Reused { reservation_id, .. } => {
				reservation_id
			}
		}
	}

	fn is_uploaded(self) -> bool {
		matches!(self, Self::Uploaded { .. })
	}
}

async fn insert_acp_reservation_tx(
	tx: &mut crate::database::native::Transaction,
	reservation_id: Uuid,
	tenant: &str,
	size_i64: i64,
	digest_str: &str,
	generation: StorageGeneration,
) -> Result<()> {
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
	// orm-query-exception: registers a leased staging or reuse-pin row in core_blob_uploads before external I/O or publication.
	let reserve_sql = Query::insert()
		.into_table(Alias::new("core_blob_uploads"))
		.columns(
			[
				"id",
				"tenant",
				"size",
				"digest",
				"purpose",
				"storage_generation",
				"lease_until",
			]
			.map(Alias::new),
		)
		.values_expr(vec![
			Expr::value(reservation_id).into(),
			Expr::value(tenant).into(),
			Expr::value(size_i64).into(),
			Expr::value(digest_str).into(),
			Expr::value("object").into(),
			Expr::value(generation.get()).into(),
			reinhardt::query::SimpleExpr::Custom(
				"clock_timestamp() + interval '30 minutes'".into(),
			),
		])
		.map_err(Error::Invalid)?
		.to_string(PostgresQueryBuilder);
	crate::database::native::query(&reserve_sql)
		.execute(&mut **tx)
		.await?;
	Ok(())
}

/// Returns whether the reservation still existed.
async fn delete_acp_reservation_tx(
	tx: &mut crate::database::native::Transaction,
	reservation_id: Uuid,
) -> Result<bool> {
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	// orm-query-exception: consumes or releases a settled ACP upload reservation/pin row by ID.
	let drop_res = Query::delete()
		.from_table(Alias::new("core_blob_uploads"))
		.and_where(Expr::col(Alias::new("id")).eq(Expr::value(reservation_id)))
		.to_string(PostgresQueryBuilder);
	let dropped = crate::database::native::query(&drop_res)
		.execute(&mut **tx)
		.await?;
	Ok(dropped.rows_affected() == 1)
}

/// Publish a new ACP blob reference inside `tx`, locking sorted `AdvisoryBlob`
/// digests (rank 2060), crediting unreferenced superseded references, and
/// applying only the net retained-byte delta to `core_quotas.used_bytes`.
#[allow(clippy::too_many_arguments)]
async fn publish_acp_blob_tx(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	holder_kind: &str,
	holder_id: &str,
	digest_str: &str,
	size_i64: i64,
	reservation: AcpBlobReservation,
	ref_id: Uuid,
	ref_targets: &[(&str, &str, bool)],
	candidate_digests: &std::collections::BTreeSet<String>,
) -> Result<(StorageGeneration, bool)> {
	use reinhardt::query::{
		Alias, Expr, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	let mut lock_digests = std::collections::BTreeSet::new();
	lock_digests.insert(digest_str.to_owned());
	lock_digests.extend(candidate_digests.iter().cloned());
	for lock_target in &lock_digests {
		super::super::repositories::blob_fencing::lock_digest(tx, tenant, lock_target).await?;
	}
	super::super::repositories::blob_fencing::refuse_deleting(tx, tenant, digest_str).await?;
	let credit = if !ref_targets.is_empty() && !candidate_digests.is_empty() {
		reclaim_superseded_refs_tx(tx, tenant, digest_str, ref_targets, &lock_digests).await?
	} else {
		0
	};
	let (chosen_generation, redundant) = match super::super::repositories::blob_fencing::catalogued(
		tx, tenant, digest_str,
	)
	.await?
	{
		Some((stored_size, generation)) if stored_size == size_i64 => {
			if credit > 0 {
				crate::apps::execution::capabilities::services::core::Runtime::adjust_quota_with_deployment_tx(
						tx,
						tenant,
						-credit,
						"used_bytes",
						false,
						0,
					)
					.await?;
			}
			if !reservation.is_uploaded() {
				// Consume the reuse pin in the same transaction that adds the holder reference.
				delete_acp_reservation_tx(tx, reservation.reservation_id()).await?;
			}
			(generation, true)
		}
		Some(_) => return Err(Error::Conflict("OBJECT_INTEGRITY".into())),
		None => match reservation {
			AcpBlobReservation::Uploaded {
				target_generation,
				reservation_id,
			} => {
				let net_delta = size_i64
					.checked_sub(credit)
					.ok_or_else(|| Error::Invalid("ACP quota delta overflow".into()))?;
				if net_delta != 0 {
					crate::apps::execution::capabilities::services::core::Runtime::adjust_quota_with_deployment_tx(
							tx,
							tenant,
							net_delta,
							"used_bytes",
							false,
							0,
						)
						.await?;
				}
				// orm-query-exception: registers the newly charged content-addressed blob row under the digest lock.
				let blob_sql = Query::insert()
					.into_table(Alias::new("core_blobs"))
					.columns(["tenant", "digest", "size", "storage_generation"].map(Alias::new))
					.values_expr(vec![
						Expr::value(tenant).into(),
						Expr::value(digest_str).into(),
						Expr::value(size_i64).into(),
						Expr::value(target_generation.get()).into(),
					])
					.map_err(Error::Invalid)?
					.to_string(PostgresQueryBuilder);
				crate::database::native::query(&blob_sql)
					.execute(&mut **tx)
					.await?;
				// The reaper deletes the object of a reservation whose lease
				// ran out during the upload, so only a live row may publish it.
				if !delete_acp_reservation_tx(tx, reservation_id).await? {
					return Err(Error::Conflict("UPLOAD_RESERVATION_CHANGED".into()));
				}
				(target_generation, false)
			}
			AcpBlobReservation::Reused { .. } => {
				// Never register an un-uploaded generation for a reuse reservation.
				return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
			}
		},
	};
	// orm-query-exception: ON CONFLICT DO NOTHING registers holder references idempotently before state publication.
	let ref_sql = Query::insert()
		.into_table(Alias::new("core_blob_references"))
		.columns(["id", "tenant", "digest", "holder_kind", "holder_id"].map(Alias::new))
		.values_expr(vec![
			Expr::value(ref_id).into(),
			Expr::value(tenant).into(),
			Expr::value(digest_str).into(),
			Expr::value(holder_kind).into(),
			Expr::value(holder_id).into(),
		])
		.map_err(Error::Invalid)?
		.on_conflict(
			OnConflict::columns(["tenant", "digest", "holder_kind", "holder_id"].map(Alias::new))
				.do_nothing()
				.to_owned(),
		)
		.to_string(PostgresQueryBuilder);
	crate::database::native::query(&ref_sql)
		.execute(&mut **tx)
		.await?;
	Ok((chosen_generation, redundant))
}

/// Reserve either a fresh upload generation or a pin on an already-catalogued
/// generation in `core_blob_uploads`, uploading `reader` outside any database
/// transaction when a fresh generation is required.
#[allow(clippy::too_many_arguments)]
async fn reserve_and_upload_acp_blob(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	digest: Digest,
	digest_str: &str,
	size: u64,
	size_i64: i64,
	target_generation: StorageGeneration,
	reservation_id: Uuid,
	reader: aidash_application::ports::blob_store::BlobReader,
) -> Result<AcpBlobReservation> {
	let scope = TenancyScope::tenant(tenant)?;
	let reservation = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			super::super::repositories::blob_fencing::lock_digest(tx, tenant, digest_str).await?;
			super::super::repositories::blob_fencing::refuse_deleting(tx, tenant, digest_str)
				.await?;
			match super::super::repositories::blob_fencing::catalogued(tx, tenant, digest_str)
				.await?
			{
				Some((stored_size, generation)) if stored_size == size_i64 => {
					// Pin the catalogued blob in `core_blob_uploads` so collection
					// cannot delete it before `publish_acp_blob_tx` creates the holder ref.
					insert_acp_reservation_tx(
						tx,
						reservation_id,
						tenant,
						size_i64,
						digest_str,
						generation,
					)
					.await?;
					Ok(AcpBlobReservation::Reused {
						pinned_generation: generation,
						reservation_id,
					})
				}
				Some(_) => Err(Error::Conflict("OBJECT_INTEGRITY".into())),
				None => {
					insert_acp_reservation_tx(
						tx,
						reservation_id,
						tenant,
						size_i64,
						digest_str,
						target_generation,
					)
					.await?;
					Ok(AcpBlobReservation::Uploaded {
						target_generation,
						reservation_id,
					})
				}
			}
		})
		.await?;
	if let AcpBlobReservation::Uploaded { .. } = reservation {
		let blobs = store.capabilities.blob_store().await?;
		if let Err(err) = blobs
			.put_generation(outside, tenant, digest, size, target_generation, reader)
			.await
		{
			cleanup_acp_upload(outside, store, tenant, digest, reservation).await;
			return Err(err.into());
		}
	}
	Ok(reservation)
}

/// Give up a reservation that this caller will not publish. A failed
/// publication may have committed although its reply was lost, so nothing here
/// deletes bytes: the expiry reaper does, after proving under the digest lock
/// that neither the catalogue nor another writer uses the generation. If this
/// fails too, the lease runs out by itself.
async fn cleanup_acp_upload(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	digest: Digest,
	reservation: AcpBlobReservation,
) {
	use super::super::repositories::blob_fencing::{self, staging};
	let Ok(scope) = TenancyScope::tenant(tenant) else {
		return;
	};
	let digest_str = digest.to_string();
	let released = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let AcpBlobReservation::Uploaded {
				target_generation,
				reservation_id,
			} = reservation
			else {
				// A reuse pin owns no bytes; only its row goes.
				delete_acp_reservation_tx(tx, reservation.reservation_id()).await?;
				return Ok(());
			};
			// Waits for a publication whose outcome this caller did not learn.
			blob_fencing::lock_digest(tx, tenant, &digest_str).await?;
			if staging::expire(tx, tenant, vec![reservation_id]).await? == 0
				&& blob_fencing::catalogued(tx, tenant, &digest_str)
					.await?
					.is_none_or(|(_, generation)| generation != target_generation)
			{
				// The reaper released the row while the upload still ran. Record
				// it again, already expired, so the late object is deleted.
				insert_acp_reservation_tx(
					tx,
					reservation_id,
					tenant,
					0,
					&digest_str,
					target_generation,
				)
				.await?;
				staging::expire(tx, tenant, vec![reservation_id]).await?;
			}
			Ok(())
		})
		.await;
	if let Err(error) = released {
		tracing::warn!(%error, digest = %digest_str, "ACP upload cleanup waits for its lease to expire");
	}
}

#[allow(clippy::too_many_arguments)]
async fn put_raw_blob_from_reader_inner(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	holder_kind: &str,
	holder_id: &str,
	digest: Digest,
	size: u64,
	reader: aidash_application::ports::blob_store::BlobReader,
	chunk_conversion: Option<(&str, &std::collections::BTreeSet<String>)>,
) -> Result<StoredBlobEntry> {
	// Register both the object and its live `core_blob_references` row in the
	// same transaction so `reclamation::unreferenced_blobs_query` and
	// `blob_fencing::deletion::mark_unreferenced` retain active ACP manifests,
	// inputs, outputs, credentials, and session archives (ADR 0279).
	let digest_str = digest.to_string();
	let size_i64 = i64::try_from(size)
		.map_err(|_| Error::Invalid("ACP blob exceeds maximum supported size".into()))?;
	let ref_id = Uuid::new_v4();
	let reservation_id = Uuid::new_v4();
	let target_generation = super::super::repositories::blob_fencing::fresh_generation();
	let scope = TenancyScope::tenant(tenant)?;
	let reservation = reserve_and_upload_acp_blob(
		outside,
		store,
		tenant,
		digest,
		&digest_str,
		size,
		size_i64,
		target_generation,
		reservation_id,
		reader,
	)
	.await?;
	let ref_targets: Vec<(&str, &str, bool)> = chunk_conversion
		.map(|(prefix, _)| vec![("acp_output_chunk", prefix, true)])
		.unwrap_or_default();
	let empty_candidates = std::collections::BTreeSet::new();
	let candidate_digests = chunk_conversion
		.map(|(_, digests)| digests)
		.unwrap_or(&empty_candidates);
	let publish_result = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			publish_acp_blob_tx(
				tx,
				tenant,
				holder_kind,
				holder_id,
				&digest_str,
				size_i64,
				reservation,
				ref_id,
				&ref_targets,
				candidate_digests,
			)
			.await
		})
		.await;
	let (chosen_generation, redundant) = match publish_result {
		Ok(outcome) => outcome,
		Err(err) => {
			cleanup_acp_upload(outside, store, tenant, digest, reservation).await;
			return Err(err);
		}
	};
	if reservation.is_uploaded() && redundant {
		cleanup_acp_upload(outside, store, tenant, digest, reservation).await;
	}
	Ok(StoredBlobEntry {
		digest: digest_str,
		size,
		storage_generation: Some(chosen_generation.get()),
	})
}

async fn release_acp_blob_refs(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	holder_kind: &str,
	holder_id: &str,
	keep_digest: Option<&str>,
) -> Result<()> {
	let scope = TenancyScope::tenant(tenant)?;
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			use reinhardt::query::{
				Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
			};
			let mut stmt = Query::delete();
			stmt.from_table(Alias::new("core_blob_references"))
				.and_where(Expr::col(Alias::new("tenant")).eq(tenant))
				.and_where(Expr::col(Alias::new("holder_kind")).eq(holder_kind))
				.and_where(Expr::col(Alias::new("holder_id")).eq(holder_id));
			if let Some(keep) = keep_digest {
				stmt.and_where(Expr::col(Alias::new("digest")).ne(keep));
			}
			// orm-query-exception: Deletes superseded ACP blob reference rows under explicit tenant scope.
			let sql = stmt.to_string(PostgresQueryBuilder);
			crate::database::native::query(&sql)
				.execute(&mut **tx)
				.await?;
			Ok(())
		})
		.await
}

async fn release_acp_job_refs(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	profile_scope: &str,
	job_id: Uuid,
) -> Result<()> {
	let manifest_owner = format!("{profile_scope}:{job_id}");
	release_acp_blob_refs(
		outside,
		store,
		tenant,
		"acp_manifest",
		&manifest_owner,
		None,
	)
	.await?;
	let scope = TenancyScope::tenant(tenant)?;
	let job_prefix = format!("{job_id}/%");
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			use reinhardt::query::{
				Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
			};
			// orm-query-exception: Deletes all staged input/output blob references owned by a completed ACP job.
			let sql = Query::delete()
				.from_table(Alias::new("core_blob_references"))
				.and_where(Expr::col(Alias::new("tenant")).eq(tenant))
				.and_where(Expr::col(Alias::new("holder_kind")).is_in([
					"acp_input",
					"acp_output",
					"acp_output_chunk",
				]))
				.and_where(Expr::col(Alias::new("holder_id")).like(job_prefix.as_str()))
				.to_string(PostgresQueryBuilder);
			crate::database::native::query(&sql)
				.execute(&mut **tx)
				.await?;
			Ok(())
		})
		.await
}

async fn read_blob_optional(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	entry: &StoredBlobEntry,
) -> Result<Option<Vec<u8>>> {
	let digest: Digest = entry
		.digest
		.parse()
		.map_err(|_| Error::Invalid("invalid blob digest".into()))?;
	let generation = entry
		.storage_generation
		.map(StorageGeneration::from_column)
		.transpose()?
		.unwrap_or(StorageGeneration::UNFENCED);
	let blobs = store.capabilities.blob_store().await?;
	let mut bytes = Vec::with_capacity(entry.size as usize);
	let Some(_) = blobs
		.read_generation(outside, tenant, digest, generation, None, &mut bytes)
		.await?
	else {
		return Ok(None);
	};
	Ok(Some(bytes))
}

/// Encrypted manifest persisted in `BlobStore` for one in-flight ACP job.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredJobManifest {
	job: Value,
	files: Vec<Value>,
	prior_session: Option<StoredSessionArchive>,
	has_profile: bool,
	profile_writable: bool,
	session_writable: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct PermissionAskInput {
	pub kind: Option<String>,
	pub title: Option<String>,
	#[serde(default)]
	pub locations: Vec<String>,
	pub wait_seconds: u64,
}

/// Prepare a direct-control ACP job in PostgreSQL + `BlobStore` and mint its
/// short-lived single-Operation bearer token.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare_job(
	outside: &mut OutsideTx,
	store: &Store,
	seed_key: &[u8; 32],
	profile: &AcpProfileKey,
	run_id: Uuid,
	job_id: Uuid,
	profile_mode: AcpProfileMode,
	job: Value,
	files: Vec<Value>,
	input_blobs: BTreeMap<Uuid, StoredBlobEntry>,
	prior_exchange: Option<Uuid>,
) -> Result<String> {
	let now = Utc::now();
	let op_name = job["request"]["operation"].as_str().unwrap_or("prompt");
	let is_auth = op_name == "authenticate";
	let is_gateway = !job["gateway"].is_null();
	let needs_exclusive_lease =
		(profile_mode == AcpProfileMode::MasterSerialized || is_auth) && !is_gateway;
	let allow_profile_write = needs_exclusive_lease;
	let allow_session_write = op_name == "prompt";
	let timeout_seconds = job["timeout_seconds"]
		.as_u64()
		.unwrap_or(600)
		.clamp(1, 3600);

	let scope = TenancyScope::tenant(&profile.tenant)?;
	// Inspect existing profile state, verify/acquire checkout lease if needed,
	// and resolve any prior encrypted `/session` archive.
	let (credential_generation, has_profile, prior_session) = store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			if needs_exclusive_lease {
				let ttl_seconds =
					i64::try_from(timeout_seconds).unwrap_or(600) + TOKEN_AND_LEASE_MARGIN_SECONDS;
				let _ = external_agent_profiles::acquire_profile_checkout_lease(
					tx.as_mut(),
					profile,
					job_id,
					ttl_seconds,
					now,
				)
				.await?;
			}
			Ok(external_agent_profiles::read_profile_state(
				tx.as_mut(),
				profile,
				|state, generation| {
					let prior =
						prior_exchange.and_then(|id| state.session_archives.get(&id).cloned());
					Ok((
						generation,
						!is_gateway && state.profile_bundle.is_some(),
						prior,
					))
				},
			)
			.await?
			.unwrap_or((0, false, None)))
		})
		.await?;

	let (prior_session, expected_prior_session) = match (prior_exchange, prior_session) {
		(Some(exchange_id), Some(archive)) => {
			let digest = archive.bundle.digest.clone();
			(Some(archive), Some((exchange_id, digest)))
		}
		_ => (None, None),
	};

	let manifest = StoredJobManifest {
		job,
		files,
		prior_session,
		has_profile,
		profile_writable: allow_profile_write,
		session_writable: allow_session_write,
	};
	let manifest_bytes = serde_json::to_vec(&manifest)?;
	let manifest_owner = format!("{}:{job_id}", profile.scope_key());
	let manifest_ref = put_encrypted_blob(
		outside,
		store,
		seed_key,
		&profile.tenant,
		"manifest",
		&manifest_owner,
		1,
		&manifest_bytes,
		now,
	)
	.await?;

	register_direct_control_job(
		outside,
		store,
		profile,
		job_id,
		manifest_ref,
		input_blobs,
		expected_prior_session
			.as_ref()
			.map(|(id, digest)| (*id, digest.as_str())),
		now,
	)
	.await?;

	let _ = flush_pending_cleanup(outside, store, profile).await;

	let claims = AcpOperationClaims {
		operation_id: job_id,
		run_id,
		tenant: profile.tenant.clone(),
		requester_subject: profile.requester_subject.clone(),
		harness: profile.harness.as_str().to_owned(),
		credential_generation,
		allow_profile_write,
		allow_session_write,
		exp: now.timestamp()
			+ i64::try_from(timeout_seconds).unwrap_or(600)
			+ TOKEN_AND_LEASE_MARGIN_SECONDS,
	};
	mint_token(seed_key, &claims)
}

#[allow(clippy::too_many_arguments)]
async fn register_direct_control_job(
	outside: &mut OutsideTx,
	store: &Store,
	profile: &AcpProfileKey,
	job_id: Uuid,
	manifest_ref: EncryptedBundleRef,
	input_blobs: BTreeMap<Uuid, StoredBlobEntry>,
	expected_prior_session: Option<(Uuid, &str)>,
	now: DateTime<Utc>,
) -> Result<()> {
	let scope = TenancyScope::tenant(&profile.tenant)?;
	let pinned_exchange = expected_prior_session.map(|(id, _)| id);
	let register_result = store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::mutate_profile_state(tx.as_mut(), profile, now, |state, _| {
				if let Some((exchange_id, expected_digest)) = expected_prior_session {
					let still_present = state
						.session_archives
						.get(&exchange_id)
						.is_some_and(|archive| archive.bundle.digest == expected_digest);
					if !still_present {
						return Err(Error::Conflict("ACP_SESSION_ARCHIVE_MISSING".into()));
					}
				}
				// Reap stale direct-control entries older than 24 hours and queue
				// their blob references for durable cleanup.
				let cutoff = now - chrono::Duration::hours(24);
				let mut reaped = Vec::new();
				state.direct_control_jobs.retain(|existing_id, entry| {
					let keep = *existing_id == job_id || entry.updated_at >= cutoff;
					if !keep {
						reaped.push(*existing_id);
					}
					keep
				});
				state.pending_cleanup_jobs.extend(reaped);
				state
					.direct_control_jobs
					.entry(job_id)
					.and_modify(|entry| {
						entry.manifest = manifest_ref.clone();
						entry.input_blobs = input_blobs.clone();
						entry.prior_session_exchange = pinned_exchange;
						entry.updated_at = now;
					})
					.or_insert_with(|| DirectControlJobState {
						manifest: manifest_ref,
						input_blobs,
						staged_outputs: BTreeMap::new(),
						staged_output_chunks: BTreeMap::new(),
						permissions: BTreeMap::new(),
						sign_in_challenge: None,
						sign_in_callback: None,
						sign_in_callback_delivered: false,
						completion: None,
						prior_session_exchange: pinned_exchange,
						updated_at: now,
					});
				Ok(())
			})
			.await
		})
		.await;
	if let Err(err) = register_result {
		// Preparation repeats under the same job ID after a failed dispatch, and
		// a commit can succeed although its reply was lost. A registered job may
		// already be running, so it keeps its lease and references.
		let unregistered = store
			.control_pool
			.scoped_with(outside, &scope, async |tx| {
				external_agent_profiles::mutate_profile_state(
					tx.as_mut(),
					profile,
					now,
					|state, _| {
						if state.direct_control_jobs.contains_key(&job_id) {
							return Ok(false);
						}
						if state
							.checkout_lease
							.as_ref()
							.is_some_and(|lease| lease.operation_id == job_id)
						{
							state.checkout_lease = None;
						}
						Ok(true)
					},
				)
				.await
			})
			.await;
		if matches!(unregistered, Ok(true)) {
			let _ = release_acp_job_refs(
				outside,
				store,
				&profile.tenant,
				&profile.scope_key(),
				job_id,
			)
			.await;
		}
		return Err(err);
	}
	Ok(())
}

/// Mint a fresh single-Operation bearer token for an already-registered
/// direct-control ACP job (for example, when Runner leadership fails over
/// while the job is still `accepted`). Does not re-stage inputs.
pub(crate) async fn refresh_job_token(
	outside: &mut OutsideTx,
	store: &Store,
	seed_key: &[u8; 32],
	profile: &AcpProfileKey,
	run_id: Uuid,
	job_id: Uuid,
) -> Result<Option<String>> {
	let now = Utc::now();
	let scope = TenancyScope::tenant(&profile.tenant)?;
	let found = store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::read_profile_state(
				tx.as_mut(),
				profile,
				|state, generation| {
					Ok(state
						.direct_control_jobs
						.get(&job_id)
						.map(|job| (job.manifest.clone(), generation)))
				},
			)
			.await
		})
		.await?
		.flatten();
	let Some((manifest_ref, credential_generation)) = found else {
		return Ok(None);
	};
	let owner = format!("{}:{job_id}", profile.scope_key());
	let Some(bytes) = get_encrypted_blob(
		outside,
		store,
		seed_key,
		&profile.tenant,
		"manifest",
		&owner,
		&manifest_ref,
	)
	.await?
	else {
		return Ok(None);
	};
	let stored: StoredJobManifest = serde_json::from_slice(&bytes)?;
	let timeout_seconds = stored.job["timeout_seconds"]
		.as_u64()
		.unwrap_or(600)
		.clamp(1, 3600);

	let claims = AcpOperationClaims {
		operation_id: job_id,
		run_id,
		tenant: profile.tenant.clone(),
		requester_subject: profile.requester_subject.clone(),
		harness: profile.harness.as_str().to_owned(),
		credential_generation,
		allow_profile_write: stored.profile_writable,
		allow_session_write: stored.session_writable,
		exp: now.timestamp()
			+ i64::try_from(timeout_seconds).unwrap_or(600)
			+ TOKEN_AND_LEASE_MARGIN_SECONDS,
	};
	mint_token(seed_key, &claims).map(Some)
}

/// Remove a settled or cancelled direct-control job from PostgreSQL, release
/// any remaining profile checkout lease it held, and durably queue/drain
/// `core_blob_references` cleanup so transient failures are retried.
pub(crate) async fn finish_job(
	outside: &mut OutsideTx,
	store: &Store,
	profile: &AcpProfileKey,
	job_id: Uuid,
) -> Result<()> {
	let now = Utc::now();
	let scope = TenancyScope::tenant(&profile.tenant)?;
	store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::mutate_profile_state(tx.as_mut(), profile, now, |state, _| {
				state.direct_control_jobs.remove(&job_id);
				state.pending_cleanup_jobs.insert(job_id);
				if state
					.checkout_lease
					.as_ref()
					.is_some_and(|lease| lease.operation_id == job_id)
				{
					state.checkout_lease = None;
				}
				Ok(())
			})
			.await
		})
		.await?;
	drop_local(job_id);
	flush_pending_cleanup(outside, store, profile).await
}

/// Release `core_blob_references` for every job in `pending_cleanup_jobs`,
/// removing each ID only after its reference deletion commits.
pub(crate) async fn flush_pending_cleanup(
	outside: &mut OutsideTx,
	store: &Store,
	profile: &AcpProfileKey,
) -> Result<()> {
	let scope = TenancyScope::tenant(&profile.tenant)?;
	let pending = store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::read_profile_state(tx.as_mut(), profile, |state, _| {
				Ok(state
					.pending_cleanup_jobs
					.iter()
					.copied()
					.collect::<Vec<_>>())
			})
			.await
		})
		.await?
		.unwrap_or_default();
	if pending.is_empty() {
		return Ok(());
	}
	let profile_scope = profile.scope_key();
	let mut released = Vec::with_capacity(pending.len());
	let mut first_error = None;
	for job_id in pending {
		match release_acp_job_refs(outside, store, &profile.tenant, &profile_scope, job_id).await {
			Ok(()) => released.push(job_id),
			Err(error) => {
				if first_error.is_none() {
					first_error = Some(error);
				}
			}
		}
	}
	if !released.is_empty() {
		let now = Utc::now();
		store
			.control_pool
			.scoped_with(outside, &scope, async |tx| {
				external_agent_profiles::mutate_profile_state(
					tx.as_mut(),
					profile,
					now,
					|state, _| {
						for job_id in &released {
							state.pending_cleanup_jobs.remove(job_id);
						}
						Ok(())
					},
				)
				.await
			})
			.await?;
	}
	if let Some(error) = first_error {
		return Err(error);
	}
	Ok(())
}

async fn load_manifest(
	outside: &mut OutsideTx,
	store: &Store,
	seed_key: &[u8; 32],
	profile: &AcpProfileKey,
	job_id: Uuid,
) -> Result<StoredJobManifest> {
	let scope = TenancyScope::tenant(&profile.tenant)?;
	let manifest_ref = store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::read_profile_state(tx.as_mut(), profile, |state, _| {
				Ok(state
					.direct_control_jobs
					.get(&job_id)
					.map(|job| job.manifest.clone()))
			})
			.await
		})
		.await?
		.flatten()
		.ok_or_else(|| Error::NotFound("ACP control job not registered".into()))?;
	let owner = format!("{}:{job_id}", profile.scope_key());
	let bytes = get_encrypted_blob(
		outside,
		store,
		seed_key,
		&profile.tenant,
		"manifest",
		&owner,
		&manifest_ref,
	)
	.await?
	.ok_or_else(|| Error::NotFound("ACP control manifest unavailable".into()))?;
	serde_json::from_slice(&bytes).map_err(Into::into)
}

pub(crate) async fn manifest(
	outside: &mut OutsideTx,
	runtime: &Federation,
	claims: &AcpOperationClaims,
) -> Result<Value> {
	let profile = claims.profile_key()?;
	let stored = load_manifest(
		outside,
		&runtime.store,
		&runtime.config.transaction_seed_key,
		&profile,
		claims.operation_id,
	)
	.await?;
	Ok(json!({
		"job": stored.job,
		"files": stored.files,
		"has_profile": stored.has_profile && stored.job["gateway"].is_null(),
		"has_session": stored.prior_session.is_some(),
		"profile_writable": claims.allow_profile_write && stored.profile_writable,
		"session_writable": claims.allow_session_write && stored.session_writable,
	}))
}

pub(crate) async fn get_profile_stream(
	outside: &mut OutsideTx,
	runtime: &Federation,
	claims: &AcpOperationClaims,
) -> Result<Option<(u64, ZeroizingBodyStream)>> {
	let profile = claims.profile_key()?;
	let stored = load_manifest(
		outside,
		&runtime.store,
		&runtime.config.transaction_seed_key,
		&profile,
		claims.operation_id,
	)
	.await?;
	if !stored.job["gateway"].is_null() {
		// Subscription OAuth bundles must never be handed to API-key Gateway jobs.
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let scope = TenancyScope::tenant(&claims.tenant)?;
	let mut last_ref: Option<EncryptedBundleRef> = None;
	for attempt in 0..2 {
		let loaded = runtime
			.store
			.control_pool
			.scoped_with(outside, &scope, async |tx| {
				external_agent_profiles::load_profile_bundle(tx.as_mut(), &profile).await
			})
			.await?;
		let Some((_, bundle_ref)) = loaded else {
			return Ok(None);
		};
		if attempt > 0 && last_ref.as_ref() == Some(&bundle_ref) {
			return Ok(None);
		}
		if let Some(stream) = open_encrypted_blob_stream(
			outside,
			&runtime.store,
			&runtime.config.transaction_seed_key,
			&claims.tenant,
			"profile",
			&profile.scope_key(),
			&bundle_ref,
			BUNDLE_MEMORY_WAIT,
		)
		.await?
		{
			return Ok(Some(stream));
		}
		// Retry once if a concurrent sign-in replaced the profile bundle
		// between reading the reference and reading BlobStore.
		last_ref = Some(bundle_ref);
	}
	Ok(None)
}

#[cfg(test)]
async fn get_profile_for_store(
	outside: &mut OutsideTx,
	store: &Store,
	seed_key: &[u8; 32],
	claims: &AcpOperationClaims,
) -> Result<Option<Zeroizing<Vec<u8>>>> {
	let profile = claims.profile_key()?;
	let stored = load_manifest(outside, store, seed_key, &profile, claims.operation_id).await?;
	if !stored.job["gateway"].is_null() {
		// Subscription OAuth bundles must never be handed to API-key Gateway jobs.
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let scope = TenancyScope::tenant(&claims.tenant)?;
	let loaded = store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::load_profile_bundle(tx.as_mut(), &profile).await
		})
		.await?;
	let Some((_, bundle_ref)) = loaded else {
		return Ok(None);
	};
	get_encrypted_blob(
		outside,
		store,
		seed_key,
		&claims.tenant,
		"profile",
		&profile.scope_key(),
		&bundle_ref,
	)
	.await
}

pub(crate) async fn put_profile(
	outside: &mut OutsideTx,
	runtime: &Federation,
	claims: &AcpOperationClaims,
	plaintext: Zeroizing<Vec<u8>>,
) -> Result<Value> {
	if !claims.allow_profile_write {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	if plaintext.len() > MAX_PROFILE_BYTES {
		return Err(Error::Invalid("ACP profile bundle exceeds limit".into()));
	}
	let profile = claims.profile_key()?;
	let now = Utc::now();
	let stored = load_manifest(
		outside,
		&runtime.store,
		&runtime.config.transaction_seed_key,
		&profile,
		claims.operation_id,
	)
	.await?;
	let is_sign_in = stored.job["request"]["operation"] == "authenticate";
	let target_generation = if is_sign_in {
		claims.credential_generation.saturating_add(1)
	} else {
		claims.credential_generation
	};
	let bundle_owner = profile.scope_key();
	let generation = save_profile_bundle_in_place_atomically(
		outside,
		&runtime.store,
		&runtime.config.transaction_seed_key,
		&profile,
		&bundle_owner,
		claims.operation_id,
		claims.credential_generation,
		target_generation,
		is_sign_in,
		plaintext,
		now,
	)
	.await?;
	Ok(json!({ "saved": true, "credential_generation": generation }))
}

/// Encrypt and atomically replace a profile bundle inside one transaction
/// (`ExternalAgentProfiles` -> sorted `AdvisoryBlob` -> `CoreBlobs` ->
/// `core_quotas`), converting unreferenced superseded bundle bytes before
/// checking the net quota delta while preserving checkout-lease and
/// `credential_generation` checks (ADR 0279).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn save_profile_bundle_atomically(
	outside: &mut OutsideTx,
	store: &Store,
	seed_key: &[u8; 32],
	profile: &AcpProfileKey,
	owner: &str,
	operation_id: Uuid,
	expected_generation: u64,
	seal_generation: u64,
	is_sign_in: bool,
	plaintext: &[u8],
	now: DateTime<Utc>,
) -> Result<u64> {
	let mut buffer = Zeroizing::new(Vec::with_capacity(plaintext.len().saturating_add(16)));
	buffer.extend_from_slice(plaintext);
	save_profile_bundle_in_place_atomically(
		outside,
		store,
		seed_key,
		profile,
		owner,
		operation_id,
		expected_generation,
		seal_generation,
		is_sign_in,
		buffer,
		now,
	)
	.await
}

#[allow(clippy::too_many_arguments)]
async fn save_profile_bundle_in_place_atomically(
	outside: &mut OutsideTx,
	store: &Store,
	seed_key: &[u8; 32],
	profile: &AcpProfileKey,
	owner: &str,
	operation_id: Uuid,
	expected_generation: u64,
	seal_generation: u64,
	is_sign_in: bool,
	mut plaintext: Zeroizing<Vec<u8>>,
	now: DateTime<Utc>,
) -> Result<u64> {
	let tenant = profile.tenant.as_str();
	let nonce_b64 = seal_bundle_in_place(
		seed_key,
		tenant,
		"profile",
		owner,
		seal_generation,
		&mut plaintext,
	)?;
	// Every byte in `plaintext` was overwritten with ciphertext in place; move
	// it out without copying. On any error before this line, `Zeroizing` wipes it.
	let ciphertext = std::mem::take(&mut *plaintext);
	let digest = Digest::from_bytes(Sha256::digest(&ciphertext).into());
	let digest_str = digest.to_string();
	let size = ciphertext.len() as u64;
	let size_i64 = i64::try_from(size)
		.map_err(|_| Error::Invalid("ACP profile bundle exceeds limit".into()))?;
	let ref_id = Uuid::new_v4();
	let reservation_id = Uuid::new_v4();
	let target_storage_gen = super::super::repositories::blob_fencing::fresh_generation();
	let reservation = reserve_and_upload_acp_blob(
		outside,
		store,
		tenant,
		digest,
		&digest_str,
		size,
		size_i64,
		target_storage_gen,
		reservation_id,
		Box::pin(std::io::Cursor::new(ciphertext)),
	)
	.await?;
	let bundle_ref = EncryptedBundleRef {
		digest: digest_str.clone(),
		bytes: size,
		nonce_b64,
		generation: seal_generation,
		storage_generation: Some(target_storage_gen.get()),
		saved_by_operation_id: Some(operation_id),
		updated_at: now,
	};
	let scope = TenancyScope::tenant(tenant)?;
	let redundant = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
	let redundant_flag = redundant.clone();
	let owner_owned = owner.to_owned();
	let tenant_owned = tenant.to_owned();
	let publish_result = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::save_profile_bundle_with(
				tx,
				profile,
				operation_id,
				bundle_ref,
				expected_generation,
				is_sign_in,
				now,
				move |tx, previous_digest| {
					Box::pin(async move {
						let mut candidates = std::collections::BTreeSet::new();
						if let Some(prev) = previous_digest {
							candidates.insert(prev);
						}
						let targets = [("acp_profile", owner_owned.as_str(), false)];
						let (chosen, was_redundant) = publish_acp_blob_tx(
							tx,
							&tenant_owned,
							"acp_profile",
							&owner_owned,
							&digest_str,
							size_i64,
							reservation,
							ref_id,
							&targets,
							&candidates,
						)
						.await?;
						redundant_flag.store(was_redundant, std::sync::atomic::Ordering::Release);
						Ok(Some(chosen.get()))
					})
				},
			)
			.await
		})
		.await;
	let (generation, already_saved) = match publish_result {
		Ok(external_agent_profiles::ProfileBundleSaveResult::Saved(generation)) => {
			(generation, false)
		}
		Ok(external_agent_profiles::ProfileBundleSaveResult::AlreadySaved(generation)) => {
			(generation, true)
		}
		Err(err) => {
			cleanup_acp_upload(outside, store, tenant, digest, reservation).await;
			return Err(err);
		}
	};
	if already_saved
		|| (reservation.is_uploaded() && redundant.load(std::sync::atomic::Ordering::Acquire))
	{
		cleanup_acp_upload(outside, store, tenant, digest, reservation).await;
	}
	Ok(generation)
}

pub(crate) async fn get_session_stream(
	outside: &mut OutsideTx,
	runtime: &Federation,
	claims: &AcpOperationClaims,
) -> Result<Option<(u64, ZeroizingBodyStream)>> {
	let profile = claims.profile_key()?;
	let stored = load_manifest(
		outside,
		&runtime.store,
		&runtime.config.transaction_seed_key,
		&profile,
		claims.operation_id,
	)
	.await?;
	let Some(prior) = stored.prior_session else {
		return Ok(None);
	};
	open_encrypted_blob_stream(
		outside,
		&runtime.store,
		&runtime.config.transaction_seed_key,
		&claims.tenant,
		"session",
		&prior.owner,
		&prior.bundle,
		BUNDLE_MEMORY_WAIT,
	)
	.await
}

pub(crate) async fn put_session(
	outside: &mut OutsideTx,
	runtime: &Federation,
	claims: &AcpOperationClaims,
	mut plaintext: Vec<u8>,
) -> Result<Value> {
	if !claims.allow_session_write {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	if plaintext.len() > MAX_SESSION_BYTES {
		return Err(Error::Invalid("ACP session archive exceeds limit".into()));
	}
	let profile = claims.profile_key()?;
	let owner = format!("{}:{}", claims.run_id, claims.operation_id);
	let now = Utc::now();
	let nonce_b64 = seal_bundle_in_place(
		&runtime.config.transaction_seed_key,
		&claims.tenant,
		"session",
		&owner,
		1,
		&mut plaintext,
	)?;
	let ciphertext = plaintext;
	let digest = Digest::from_bytes(Sha256::digest(&ciphertext).into());
	let saved_digest = digest.to_string();
	let saved_bytes = ciphertext.len() as u64;
	let size_i64 = i64::try_from(saved_bytes)
		.map_err(|_| Error::Invalid("ACP session archive exceeds limit".into()))?;
	let ref_id = Uuid::new_v4();
	let reservation_id = Uuid::new_v4();
	let target_storage_gen = super::super::repositories::blob_fencing::fresh_generation();
	let reservation = reserve_and_upload_acp_blob(
		outside,
		&runtime.store,
		&claims.tenant,
		digest,
		&saved_digest,
		saved_bytes,
		size_i64,
		target_storage_gen,
		reservation_id,
		Box::pin(std::io::Cursor::new(ciphertext)),
	)
	.await?;
	let bundle_ref = EncryptedBundleRef {
		digest: saved_digest.clone(),
		bytes: saved_bytes,
		nonce_b64,
		generation: 1,
		storage_generation: Some(target_storage_gen.get()),
		saved_by_operation_id: Some(claims.operation_id),
		updated_at: now,
	};
	let scope = TenancyScope::tenant(&claims.tenant)?;
	let redundant = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
	let redundant_flag = redundant.clone();
	let owner_owned = owner.clone();
	let tenant_owned = claims.tenant.clone();
	let saved_digest_for_tx = saved_digest.clone();
	let publish_result = runtime
		.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::save_session_archive_with(
				tx,
				&profile,
				claims.operation_id,
				owner_owned.clone(),
				bundle_ref,
				MAX_SESSION_ARCHIVES_PER_PROFILE,
				now,
				move |tx, previous_digest, evicted| {
					Box::pin(async move {
						let mut candidates = std::collections::BTreeSet::new();
						if let Some(prev) = previous_digest {
							candidates.insert(prev);
						}
						let mut target_owners = Vec::with_capacity(1 + evicted.len());
						target_owners.push(owner_owned.clone());
						for (evicted_owner, evicted_digest) in evicted {
							candidates.insert(evicted_digest);
							target_owners.push(evicted_owner);
						}
						let targets: Vec<(&str, &str, bool)> = target_owners
							.iter()
							.map(|h| ("acp_session", h.as_str(), false))
							.collect();
						let (chosen, was_redundant) = publish_acp_blob_tx(
							tx,
							&tenant_owned,
							"acp_session",
							&owner_owned,
							&saved_digest_for_tx,
							size_i64,
							reservation,
							ref_id,
							&targets,
							&candidates,
						)
						.await?;
						redundant_flag.store(was_redundant, std::sync::atomic::Ordering::Release);
						Ok(Some(chosen.get()))
					})
				},
			)
			.await
		})
		.await;
	if let Err(err) = publish_result {
		cleanup_acp_upload(outside, &runtime.store, &claims.tenant, digest, reservation).await;
		return Err(err);
	}
	if reservation.is_uploaded() && redundant.load(std::sync::atomic::Ordering::Acquire) {
		cleanup_acp_upload(outside, &runtime.store, &claims.tenant, digest, reservation).await;
	}
	Ok(json!({ "saved": true, "digest": saved_digest, "bytes": saved_bytes }))
}

pub(crate) async fn resolve_input_blob(
	outside: &mut OutsideTx,
	runtime: &Federation,
	claims: &AcpOperationClaims,
	file_id: Uuid,
) -> Result<(u64, StoredBlobEntry)> {
	let profile = claims.profile_key()?;
	let scope = TenancyScope::tenant(&claims.tenant)?;
	let entry = runtime
		.store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::read_profile_state(tx.as_mut(), &profile, |state, _| {
				Ok(state
					.direct_control_jobs
					.get(&claims.operation_id)
					.and_then(|job| job.input_blobs.get(&file_id).cloned()))
			})
			.await
		})
		.await?
		.flatten()
		.ok_or_else(|| Error::NotFound("unknown admitted input file".into()))?;
	let digest: Digest = entry
		.digest
		.parse()
		.map_err(|_| Error::Invalid("invalid blob digest".into()))?;
	let generation = entry
		.storage_generation
		.map(StorageGeneration::from_column)
		.transpose()?
		.unwrap_or(StorageGeneration::UNFENCED);
	let blobs = runtime.store.capabilities.blob_store().await?;
	if !blobs
		.exists_generation(outside, &claims.tenant, digest, generation)
		.await?
	{
		return Err(Error::NotFound("staged ACP blob unavailable".into()));
	}
	Ok((entry.size, entry))
}

pub(crate) async fn stream_blob_entry(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	entry: &StoredBlobEntry,
	sink: &mut (dyn tokio::io::AsyncWrite + Send + Unpin),
) -> Result<u64> {
	let digest: Digest = entry
		.digest
		.parse()
		.map_err(|_| Error::Invalid("invalid blob digest".into()))?;
	let generation = entry
		.storage_generation
		.map(StorageGeneration::from_column)
		.transpose()?
		.unwrap_or(StorageGeneration::UNFENCED);
	let blobs = store.capabilities.blob_store().await?;
	blobs
		.read_generation(outside, tenant, digest, generation, None, sink)
		.await?
		.ok_or_else(|| Error::NotFound("staged ACP blob unavailable".into()))
}

pub(crate) async fn put_output(
	outside: &mut OutsideTx,
	runtime: &Federation,
	claims: &AcpOperationClaims,
	file_id: Uuid,
	bytes: Vec<u8>,
) -> Result<Value> {
	if bytes.len() as u64 > MAX_OUTPUT_BYTES {
		return Err(Error::Invalid("ACP output file exceeds limit".into()));
	}
	let profile = claims.profile_key()?;
	let holder_id = format!("{}/{file_id}", claims.operation_id);
	let entry = put_raw_blob(
		outside,
		&runtime.store,
		&claims.tenant,
		"acp_output",
		&holder_id,
		bytes,
	)
	.await?;
	let now = Utc::now();
	let scope = TenancyScope::tenant(&claims.tenant)?;
	let digest = entry.digest.clone();
	let size = entry.size;
	runtime
		.store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::mutate_profile_state(tx.as_mut(), &profile, now, |state, _| {
				let job = state
					.direct_control_jobs
					.get_mut(&claims.operation_id)
					.ok_or_else(|| Error::NotFound("ACP control job not registered".into()))?;
				job.staged_outputs.insert(file_id, entry);
				job.staged_output_chunks.remove(&file_id);
				job.updated_at = now;
				Ok(())
			})
			.await
		})
		.await?;
	Ok(json!({ "stored": true, "digest": digest, "size": size }))
}

/// Stage one bounded chunk of a large ACP output file in `BlobStore` and
/// record its metadata in PostgreSQL so chunked uploads remain stateless across
/// server replicas and support the full 1 GiB workspace budget (ADR 0279).
pub(crate) async fn put_output_chunk(
	outside: &mut OutsideTx,
	runtime: &Federation,
	claims: &AcpOperationClaims,
	file_id: Uuid,
	offset: u64,
	bytes: Vec<u8>,
) -> Result<Value> {
	if bytes.is_empty() || bytes.len() > MAX_OUTPUT_CHUNK_BYTES {
		return Err(Error::Invalid("ACP output chunk size out of bounds".into()));
	}
	let end = offset
		.checked_add(bytes.len() as u64)
		.ok_or_else(|| Error::Invalid("ACP output chunk offset overflow".into()))?;
	if end > MAX_OUTPUT_BYTES {
		return Err(Error::Invalid("ACP output file exceeds limit".into()));
	}
	let profile = claims.profile_key()?;
	let holder_id = format!("{}/{file_id}/{offset}", claims.operation_id);
	let entry = put_raw_blob(
		outside,
		&runtime.store,
		&claims.tenant,
		"acp_output_chunk",
		&holder_id,
		bytes,
	)
	.await?;
	let now = Utc::now();
	let scope = TenancyScope::tenant(&claims.tenant)?;
	let chunk_size = entry.size;
	runtime
		.store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::mutate_profile_state(tx.as_mut(), &profile, now, |state, _| {
				let job = state
					.direct_control_jobs
					.get_mut(&claims.operation_id)
					.ok_or_else(|| Error::NotFound("ACP control job not registered".into()))?;
				job.staged_output_chunks
					.entry(file_id)
					.or_default()
					.insert(offset, entry);
				job.updated_at = now;
				Ok(())
			})
			.await
		})
		.await?;
	Ok(json!({ "stored": true, "offset": offset, "size": chunk_size }))
}

/// Reserve `expected_bytes` from `spool` and open its backing temporary file.
/// When `WorkerSpool` is enabled (`AIDASH_WORKER_SPOOL_DIR` configured), bytes
/// are reserved before any disk write and released automatically when the
/// returned `SpoolFile` drops (including on error or cancellation). When the
/// spool stays full beyond the wait window, returns `Error::Unavailable` (503)
/// so callers retry instead of evicting the Pod.
pub(crate) async fn open_acp_spool_file(
	spool: &Arc<aidash_application::worker_budget::WorkerSpool>,
	tenant: &str,
	expected_bytes: u64,
	purpose: &'static str,
) -> Result<(
	Option<aidash_application::worker_budget::SpoolFile>,
	tokio::fs::File,
)> {
	if spool.directory().is_some() {
		let spool_file = match tokio::time::timeout(
			std::time::Duration::from_secs(30),
			spool.create(tenant, expected_bytes, purpose),
		)
		.await
		{
			Ok(Ok(file)) => file,
			Ok(Err(refusal)) => return Err(aidash_application::Error::from(refusal).into()),
			Err(_) => {
				return Err(Error::Unavailable(format!(
					"{purpose}: worker spool busy for {expected_bytes} bytes"
				)));
			}
		};
		let path = spool_file.path().to_owned();
		let file = tokio::fs::OpenOptions::new()
			.read(true)
			.write(true)
			.create_new(true)
			.open(&path)
			.await
			.map_err(|err| Error::from(spool_file.map_io_error(err)))?;
		Ok((Some(spool_file), file))
	} else {
		// Unconfigured spool (local dev / non-Helm runs without AIDASH_WORKER_SPOOL_DIR).
		let temp = tokio::task::spawn_blocking(tempfile::tempfile)
			.await
			.map_err(|err| Error::Internal(format!("{purpose} spool task failed: {err}")))??;
		Ok((None, tokio::fs::File::from_std(temp)))
	}
}

/// Assemble staged ACP output chunks into one verified `BlobStore` object via
/// the shared `WorkerSpool` (keeping server RAM bounded to one chunk and spool
/// usage within `AIDASH_WORKER_SPOOL_MAX_BYTES`), then release the temporary
/// chunk references.
pub(crate) async fn commit_output(
	outside: &mut OutsideTx,
	runtime: &Federation,
	claims: &AcpOperationClaims,
	file_id: Uuid,
	expected_size: u64,
	expected_digest: &str,
) -> Result<Value> {
	if expected_size > MAX_OUTPUT_BYTES {
		return Err(Error::Invalid("ACP output file exceeds limit".into()));
	}
	let parsed_digest: Digest = expected_digest
		.parse()
		.map_err(|_| Error::Invalid("invalid ACP output digest".into()))?;
	let profile = claims.profile_key()?;
	let scope = TenancyScope::tenant(&claims.tenant)?;
	let (chunks, already_committed) = runtime
		.store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::read_profile_state(tx.as_mut(), &profile, |state, _| {
				let job = state.direct_control_jobs.get(&claims.operation_id);
				Ok((
					job.and_then(|j| j.staged_output_chunks.get(&file_id).cloned()),
					job.and_then(|j| j.staged_outputs.get(&file_id).cloned()),
				))
			})
			.await
		})
		.await?
		.unwrap_or((None, None));
	let Some(chunks) = chunks else {
		if let Some(entry) = already_committed
			&& entry.size == expected_size
			&& entry.digest == expected_digest
		{
			return Ok(json!({ "stored": true, "digest": entry.digest, "size": entry.size }));
		}
		return Err(Error::NotFound("no staged chunks for ACP output".into()));
	};

	// Keep `_spool_guard` declared before `temp_file` so `temp_file` closes
	// before `SpoolFile::drop` unlinks the file and releases the budget.
	let (_spool_guard, mut temp_file) = open_acp_spool_file(
		runtime.store.step_admission.spool(),
		&claims.tenant,
		expected_size,
		"acp_output_assembly",
	)
	.await?;
	let map_spool_io = |err: std::io::Error| match &_spool_guard {
		Some(guard) => Error::from(guard.map_io_error(err)),
		None => Error::from(err),
	};
	let mut hasher = Sha256::new();
	let mut cursor = 0u64;
	use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _};
	for (offset, chunk_entry) in &chunks {
		if *offset != cursor {
			return Err(Error::Conflict("ACP_OUTPUT_CHUNK_GAP".into()));
		}
		let next_cursor = cursor
			.checked_add(chunk_entry.size)
			.ok_or_else(|| Error::Invalid("ACP output size overflow".into()))?;
		if next_cursor > expected_size {
			return Err(Error::Conflict("ACP_OUTPUT_SIZE_MISMATCH".into()));
		}
		let chunk_bytes = read_blob(outside, &runtime.store, &claims.tenant, chunk_entry).await?;
		if chunk_bytes.len() as u64 != chunk_entry.size {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		hasher.update(&chunk_bytes);
		temp_file
			.write_all(&chunk_bytes)
			.await
			.map_err(map_spool_io)?;
		cursor = next_cursor;
	}
	if cursor != expected_size {
		return Err(Error::Conflict("ACP_OUTPUT_SIZE_MISMATCH".into()));
	}
	let actual_digest = Digest::from_bytes(hasher.finalize().into());
	if actual_digest != parsed_digest {
		return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
	}
	temp_file
		.seek(std::io::SeekFrom::Start(0))
		.await
		.map_err(map_spool_io)?;
	let entry = commit_assembled_output_atomically(
		outside,
		&runtime.store,
		&profile,
		claims.operation_id,
		file_id,
		&chunks,
		actual_digest,
		expected_size,
		Box::pin(temp_file),
		Utc::now(),
		|| Ok(()),
	)
	.await?;
	Ok(json!({ "stored": true, "digest": entry.digest, "size": entry.size }))
}

/// Upload an assembled ACP output object and publish its blob, chunk-reference
/// conversion, and `direct_control_jobs` metadata inside one transaction
/// (`ExternalAgentProfiles` -> sorted `AdvisoryBlob` -> `CoreBlobs` ->
/// `core_quotas`). Any failure rolls back the entire transaction and cleans up
/// the uploaded blob and reservation (ADR 0279).
#[allow(clippy::too_many_arguments)]
async fn commit_assembled_output_atomically(
	outside: &mut OutsideTx,
	store: &Store,
	profile: &AcpProfileKey,
	operation_id: Uuid,
	file_id: Uuid,
	expected_chunks: &std::collections::BTreeMap<u64, StoredBlobEntry>,
	actual_digest: Digest,
	expected_size: u64,
	reader: aidash_application::ports::blob_store::BlobReader,
	now: DateTime<Utc>,
	before_save: impl FnOnce() -> Result<()> + Send + 'static,
) -> Result<StoredBlobEntry> {
	let tenant = profile.tenant.as_str();
	let digest_str = actual_digest.to_string();
	let size_i64 = i64::try_from(expected_size)
		.map_err(|_| Error::Invalid("ACP output file exceeds limit".into()))?;
	let ref_id = Uuid::new_v4();
	let reservation_id = Uuid::new_v4();
	let target_storage_gen = super::super::repositories::blob_fencing::fresh_generation();
	let reservation = reserve_and_upload_acp_blob(
		outside,
		store,
		tenant,
		actual_digest,
		&digest_str,
		expected_size,
		size_i64,
		target_storage_gen,
		reservation_id,
		reader,
	)
	.await?;
	let candidate = StoredBlobEntry {
		digest: digest_str.clone(),
		size: expected_size,
		storage_generation: Some(target_storage_gen.get()),
	};
	let scope = TenancyScope::tenant(tenant)?;
	let redundant = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
	let redundant_flag = redundant.clone();
	let holder_id = format!("{operation_id}/{file_id}");
	let tenant_owned = tenant.to_owned();
	let publish_result = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::commit_staged_output_with(
				tx,
				profile,
				operation_id,
				file_id,
				expected_chunks,
				candidate,
				now,
				move |tx, chunk_prefix, chunk_digests| {
					Box::pin(async move {
						let targets = [("acp_output_chunk", chunk_prefix.as_str(), true)];
						let (chosen, was_redundant) = publish_acp_blob_tx(
							tx,
							&tenant_owned,
							"acp_output",
							&holder_id,
							&digest_str,
							size_i64,
							reservation,
							ref_id,
							&targets,
							&chunk_digests,
						)
						.await?;
						before_save()?;
						redundant_flag.store(was_redundant, std::sync::atomic::Ordering::Release);
						Ok(Some(chosen.get()))
					})
				},
			)
			.await
		})
		.await;
	let (saved, already_committed) = match publish_result {
		Ok(external_agent_profiles::CommitStagedOutputResult::Committed(entry)) => (entry, false),
		Ok(external_agent_profiles::CommitStagedOutputResult::AlreadyCommitted(entry)) => {
			(entry, true)
		}
		Err(err) => {
			cleanup_acp_upload(outside, store, tenant, actual_digest, reservation).await;
			return Err(err);
		}
	};
	if already_committed
		|| (reservation.is_uploaded() && redundant.load(std::sync::atomic::Ordering::Acquire))
	{
		cleanup_acp_upload(outside, store, tenant, actual_digest, reservation).await;
	}
	Ok(saved)
}

/// Stream an output file previously uploaded by `aidash-acp control` directly
/// from `BlobStore` into `sink` without buffering the full object in memory.
pub(crate) async fn stream_staged_output(
	outside: &mut OutsideTx,
	store: &Store,
	profile: &AcpProfileKey,
	job_id: Uuid,
	file_id: Uuid,
	sink: &mut (dyn tokio::io::AsyncWrite + Send + Unpin),
) -> Result<Option<u64>> {
	let scope = TenancyScope::tenant(&profile.tenant)?;
	let entry = store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::read_profile_state(tx.as_mut(), profile, |state, _| {
				Ok(state
					.direct_control_jobs
					.get(&job_id)
					.and_then(|job| job.staged_outputs.get(&file_id).cloned()))
			})
			.await
		})
		.await?
		.flatten();
	let Some(entry) = entry else {
		return Ok(None);
	};
	let digest: Digest = entry
		.digest
		.parse()
		.map_err(|_| Error::Invalid("invalid blob digest".into()))?;
	let generation = entry
		.storage_generation
		.map(StorageGeneration::from_column)
		.transpose()?
		.unwrap_or(StorageGeneration::UNFENCED);
	let blobs = store.capabilities.blob_store().await?;
	let copied = blobs
		.read_generation(outside, &profile.tenant, digest, generation, None, sink)
		.await?
		.ok_or_else(|| Error::NotFound("staged ACP blob unavailable".into()))?;
	Ok(Some(copied))
}

async fn read_blob(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	entry: &StoredBlobEntry,
) -> Result<Vec<u8>> {
	read_blob_optional(outside, store, tenant, entry)
		.await?
		.ok_or_else(|| Error::NotFound("staged ACP blob unavailable".into()))
}

pub(crate) async fn append_history(
	outside: &mut OutsideTx,
	runtime: &Federation,
	claims: &AcpOperationClaims,
	payload: Value,
) -> Result<Value> {
	let records = payload["records"]
		.as_array()
		.ok_or_else(|| Error::Invalid("records array is required".into()))?
		.clone();
	let count = records.len();
	if !records.is_empty() {
		let scope = TenancyScope::tenant(&claims.tenant)?;
		runtime
			.store
			.control_pool
			.scoped_with(outside, &scope, async |tx| {
				external_agent_history::append_streamed(
					tx,
					&claims.tenant,
					claims.run_id,
					claims.operation_id,
					records,
				)
				.await
			})
			.await?;
	}
	Ok(json!({ "accepted": count }))
}

/// Register or poll a permission request from an ACP Pod. Returns `Some(answer)`
/// once answered, or `None` after a bounded poll slice so callers re-poll
/// without holding long-lived HTTP connections open across proxies.
pub(crate) async fn request_permission(
	outside: &mut OutsideTx,
	runtime: &Federation,
	claims: &AcpOperationClaims,
	permission_id: String,
	input: PermissionAskInput,
) -> Result<Option<String>> {
	if permission_id.is_empty() || permission_id.len() > 64 {
		return Err(Error::Invalid("invalid permission id".into()));
	}
	let profile = claims.profile_key()?;
	let scope = TenancyScope::tenant(&claims.tenant)?;
	let now = Utc::now();
	let existing = runtime
		.store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::mutate_profile_state(tx.as_mut(), &profile, now, |state, _| {
				let job = state
					.direct_control_jobs
					.get_mut(&claims.operation_id)
					.ok_or_else(|| Error::NotFound("ACP control job not registered".into()))?;
				let slot = job
					.permissions
					.entry(permission_id.clone())
					.or_insert_with(|| StoredControlPermission {
						id: permission_id.clone(),
						kind: input.kind,
						title: input.title,
						locations: input.locations,
						wait_seconds: input.wait_seconds.clamp(1, 3600),
						answer: None,
					});
				job.updated_at = now;
				Ok(slot.answer.clone())
			})
			.await
		})
		.await?;
	if let Some(answer) = existing {
		return Ok(Some(answer));
	}

	let notify = local_signal(claims.operation_id);
	let slice = Duration::from_secs(input.wait_seconds.clamp(1, 3600)).min(PERMISSION_POLL_SLICE);
	let deadline = tokio::time::Instant::now() + slice;
	loop {
		let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
		if remaining.is_zero() {
			return Ok(None);
		}
		let step = remaining.min(DB_POLL_INTERVAL);
		let _ = tokio::time::timeout(step, notify.notified()).await;
		let answer = runtime
			.store
			.control_pool
			.scoped_with(outside, &scope, async |tx| {
				external_agent_profiles::read_profile_state(tx.as_mut(), &profile, |state, _| {
					Ok(state
						.direct_control_jobs
						.get(&claims.operation_id)
						.and_then(|job| job.permissions.get(&permission_id))
						.and_then(|slot| slot.answer.clone()))
				})
				.await
			})
			.await?
			.flatten();
		if let Some(answer) = answer {
			return Ok(Some(answer));
		}
	}
}

/// List unanswered permission requests raised directly by an ACP Pod.
pub(crate) async fn pending_permissions(
	outside: &mut OutsideTx,
	store: &Store,
	profile: &AcpProfileKey,
	job_id: Uuid,
) -> Result<Vec<DirectAcpPermission>> {
	let scope = TenancyScope::tenant(&profile.tenant)?;
	let list = store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::read_profile_state(tx.as_mut(), profile, |state, _| {
				Ok(state
					.direct_control_jobs
					.get(&job_id)
					.map(|job| {
						job.permissions
							.values()
							.filter(|slot| slot.answer.is_none())
							.map(|slot| DirectAcpPermission {
								id: slot.id.clone(),
								kind: slot.kind.clone(),
								title: slot.title.clone(),
								locations: slot.locations.clone(),
							})
							.collect()
					})
					.unwrap_or_default())
			})
			.await
		})
		.await?
		.unwrap_or_default();
	Ok(list)
}

/// Answer a pending permission request raised directly by an ACP Pod. Returns
/// `Ok(true)` if the job was registered for direct control, `Ok(false)` if not.
pub(crate) async fn answer_permission(
	outside: &mut OutsideTx,
	store: &Store,
	profile: &AcpProfileKey,
	job_id: Uuid,
	permission_id: &str,
	answer: &str,
) -> Result<bool> {
	if !matches!(answer, "allow_once" | "reject_once") {
		return Err(Error::Invalid("invalid permission answer".into()));
	}
	let now = Utc::now();
	let scope = TenancyScope::tenant(&profile.tenant)?;
	let handled = store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::mutate_profile_state(tx.as_mut(), profile, now, |state, _| {
				let Some(job) = state.direct_control_jobs.get_mut(&job_id) else {
					return Ok(false);
				};
				let Some(slot) = job.permissions.get_mut(permission_id) else {
					return Ok(true);
				};
				if slot.answer.is_none() {
					slot.answer = Some(answer.to_owned());
					job.updated_at = now;
				}
				Ok(true)
			})
			.await
		})
		.await?;
	if handled {
		wake_local(job_id);
	}
	Ok(handled)
}

pub(crate) async fn publish_sign_in_challenge(
	outside: &mut OutsideTx,
	runtime: &Federation,
	claims: &AcpOperationClaims,
	challenge: Challenge,
) -> Result<Value> {
	let profile = claims.profile_key()?;
	validate_challenge(profile.harness, &challenge)?;
	let now = Utc::now();
	let scope = TenancyScope::tenant(&claims.tenant)?;
	runtime
		.store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::mutate_profile_state(tx.as_mut(), &profile, now, |state, _| {
				let job = state
					.direct_control_jobs
					.get_mut(&claims.operation_id)
					.ok_or_else(|| Error::NotFound("ACP control job not registered".into()))?;
				job.sign_in_challenge = Some(challenge);
				job.updated_at = now;
				Ok(())
			})
			.await
		})
		.await?;
	Ok(json!({ "published": true }))
}

/// Read the latest sign-in OAuth challenge published directly by `aidash-acp`,
/// if this job is registered for direct control.
pub(crate) async fn sign_in_challenge(
	outside: &mut OutsideTx,
	store: &Store,
	profile: &AcpProfileKey,
	job_id: Uuid,
) -> Result<Option<Result<Challenge>>> {
	let scope = TenancyScope::tenant(&profile.tenant)?;
	let outcome = store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::read_profile_state(tx.as_mut(), profile, |state, _| {
				let Some(job) = state.direct_control_jobs.get(&job_id) else {
					return Ok(None);
				};
				if job.sign_in_callback_delivered {
					return Ok(Some(Err(Error::Conflict(
						"EXTERNAL_AGENT_SIGN_IN_ALREADY_DELIVERED".into(),
					))));
				}
				Ok(Some(match &job.sign_in_challenge {
					Some(challenge) => Ok(challenge.clone()),
					None => Err(Error::Conflict("EXTERNAL_AGENT_SIGN_IN_UNAVAILABLE".into())),
				}))
			})
			.await
		})
		.await?
		.flatten();
	Ok(outcome)
}

/// Deliver a validated OAuth loopback callback URL directly to the waiting ACP
/// Pod if this job is registered for direct control.
pub(crate) async fn deliver_sign_in_callback(
	outside: &mut OutsideTx,
	store: &Store,
	profile: &AcpProfileKey,
	job_id: Uuid,
	callback_url: &str,
) -> Result<Option<Result<()>>> {
	let now = Utc::now();
	let scope = TenancyScope::tenant(&profile.tenant)?;
	let outcome = store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::mutate_profile_state(tx.as_mut(), profile, now, |state, _| {
				let Some(job) = state.direct_control_jobs.get_mut(&job_id) else {
					return Ok(None);
				};
				if job.sign_in_callback_delivered || job.sign_in_callback.is_some() {
					return Ok(Some(Err(Error::Conflict(
						"EXTERNAL_AGENT_SIGN_IN_ALREADY_DELIVERED".into(),
					))));
				}
				let Some(challenge) = &job.sign_in_challenge else {
					return Ok(Some(Err(Error::Conflict(
						"EXTERNAL_AGENT_SIGN_IN_UNAVAILABLE".into(),
					))));
				};
				if let Err(err) = validate_callback_url(challenge, callback_url) {
					return Ok(Some(Err(err.into())));
				}
				job.sign_in_callback = Some(callback_url.to_owned());
				job.updated_at = now;
				Ok(Some(Ok(())))
			})
			.await
		})
		.await?;
	if matches!(outcome, Some(Ok(()))) {
		wake_local(job_id);
	}
	Ok(outcome)
}

pub(crate) async fn poll_sign_in_callback(
	outside: &mut OutsideTx,
	runtime: &Federation,
	claims: &AcpOperationClaims,
) -> Result<Option<String>> {
	let profile = claims.profile_key()?;
	let scope = TenancyScope::tenant(&claims.tenant)?;
	let notify = local_signal(claims.operation_id);
	let deadline = tokio::time::Instant::now() + CALLBACK_POLL_SLICE;
	loop {
		let pending = runtime
			.store
			.control_pool
			.scoped_with(outside, &scope, async |tx| {
				external_agent_profiles::read_profile_state(tx.as_mut(), &profile, |state, _| {
					let job = state
						.direct_control_jobs
						.get(&claims.operation_id)
						.ok_or_else(|| Error::NotFound("ACP control job not registered".into()))?;
					if job.sign_in_callback_delivered {
						return Ok(None);
					}
					Ok(job.sign_in_callback.clone())
				})
				.await
			})
			.await?
			.flatten();
		if let Some(url) = pending {
			return Ok(Some(url));
		}
		let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
		if remaining.is_zero() {
			return Ok(None);
		}
		let _ = tokio::time::timeout(remaining.min(DB_POLL_INTERVAL), notify.notified()).await;
	}
}

/// Mark a sign-in callback delivered only after the ACP Pod confirms loopback
/// forwarding to the harness succeeded. Idempotent across retries.
pub(crate) async fn ack_sign_in_callback(
	outside: &mut OutsideTx,
	runtime: &Federation,
	claims: &AcpOperationClaims,
) -> Result<Value> {
	let profile = claims.profile_key()?;
	let now = Utc::now();
	let scope = TenancyScope::tenant(&claims.tenant)?;
	runtime
		.store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::mutate_profile_state(tx.as_mut(), &profile, now, |state, _| {
				let job = state
					.direct_control_jobs
					.get_mut(&claims.operation_id)
					.ok_or_else(|| Error::NotFound("ACP control job not registered".into()))?;
				job.sign_in_callback = None;
				job.sign_in_callback_delivered = true;
				job.updated_at = now;
				Ok(())
			})
			.await
		})
		.await?;
	Ok(json!({ "acknowledged": true }))
}

pub(crate) async fn complete_job(
	outside: &mut OutsideTx,
	runtime: &Federation,
	claims: &AcpOperationClaims,
	payload: Value,
) -> Result<Value> {
	if !payload["reply"].is_object() {
		return Err(Error::Invalid("missing reply in ACP completion".into()));
	}
	let profile = claims.profile_key()?;
	let now = Utc::now();
	let scope = TenancyScope::tenant(&claims.tenant)?;
	runtime
		.store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::mutate_profile_state(tx.as_mut(), &profile, now, |state, _| {
				let job = state
					.direct_control_jobs
					.get_mut(&claims.operation_id)
					.ok_or_else(|| Error::NotFound("ACP control job not registered".into()))?;
				job.completion = Some(payload);
				job.updated_at = now;
				if claims.allow_profile_write
					&& state
						.checkout_lease
						.as_ref()
						.is_some_and(|lease| lease.operation_id == claims.operation_id)
				{
					state.checkout_lease = None;
				}
				Ok(())
			})
			.await
		})
		.await?;
	Ok(json!({ "committed": true }))
}

/// Read the committed completion payload of a direct-control ACP job from
/// PostgreSQL.
pub(crate) async fn completion(
	outside: &mut OutsideTx,
	store: &Store,
	profile: &AcpProfileKey,
	job_id: Uuid,
) -> Result<Option<Value>> {
	let scope = TenancyScope::tenant(&profile.tenant)?;
	let payload = store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			external_agent_profiles::read_profile_state(tx.as_mut(), profile, |state, _| {
				Ok(state
					.direct_control_jobs
					.get(&job_id)
					.and_then(|job| job.completion.clone()))
			})
			.await
		})
		.await?
		.flatten();
	Ok(payload)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::execution::test_database::database;
	use aidash_domain::external_agent::sign_in::SignInFlow;

	fn sample_claims(op: Uuid, exp: i64) -> AcpOperationClaims {
		AcpOperationClaims {
			operation_id: op,
			run_id: Uuid::from_u128(2),
			tenant: "acme".into(),
			requester_subject: "alice".into(),
			harness: "codex".into(),
			credential_generation: 3,
			allow_profile_write: true,
			allow_session_write: true,
			exp,
		}
	}

	#[test]
	fn single_operation_token_enforces_signature_expiry_and_operation_scope() {
		let seed = [7u8; 32];
		let op = Uuid::from_u128(11);
		let other = Uuid::from_u128(12);
		let claims = sample_claims(op, 2_000);
		let token = mint_token(&seed, &claims).unwrap();
		assert!(recognizes(&token));

		assert_eq!(verify_token(&seed, &token, op, 1_999).unwrap(), claims);
		// Expired token is refused.
		assert!(matches!(
			verify_token(&seed, &token, op, 2_000),
			Err(Error::Unauthorized)
		));
		// Token bound to another Operation is refused with WrongScope.
		assert!(matches!(
			verify_token(&seed, &token, other, 1_999),
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope
			))
		));
		// Different key or tampered token is refused.
		assert!(matches!(
			verify_token(&[8u8; 32], &token, op, 1_999),
			Err(Error::Unauthorized)
		));
		let mut tampered = token.clone();
		tampered.push('x');
		assert!(matches!(
			verify_token(&seed, &tampered, op, 1_999),
			Err(Error::Unauthorized)
		));
		assert_eq!(
			path_operation_id(&format!("/internal/acp/v1/jobs/{op}/manifest")),
			Some(op)
		);
	}

	#[test]
	fn encrypted_bundle_aead_isolates_tenant_kind_owner_and_generation() {
		let seed = [9u8; 32];
		let plaintext = b"oauth-refresh-bundle-bytes";
		let (nonce, ciphertext) =
			seal_bundle(&seed, "acme", "profile", "alice:codex", 2, plaintext).unwrap();
		assert_ne!(ciphertext, plaintext);

		let opened = open_bundle(
			&seed,
			"acme",
			"profile",
			"alice:codex",
			2,
			&nonce,
			&ciphertext,
		)
		.unwrap();
		assert_eq!(opened.as_slice(), plaintext);

		// Cross-tenant, cross-kind, cross-owner, and cross-generation decryption must fail.
		assert!(
			open_bundle(
				&seed,
				"other",
				"profile",
				"alice:codex",
				2,
				&nonce,
				&ciphertext
			)
			.is_err()
		);
		assert!(
			open_bundle(
				&seed,
				"acme",
				"session",
				"alice:codex",
				2,
				&nonce,
				&ciphertext
			)
			.is_err()
		);
		assert!(
			open_bundle(
				&seed,
				"acme",
				"profile",
				"bob:codex",
				2,
				&nonce,
				&ciphertext
			)
			.is_err()
		);
		assert!(
			open_bundle(
				&seed,
				"acme",
				"profile",
				"alice:codex",
				3,
				&nonce,
				&ciphertext
			)
			.is_err()
		);
	}

	#[test]
	fn direct_control_job_state_serializes_sign_in_permissions_and_outputs() {
		let now = Utc::now();
		let challenge = Challenge {
			flow: SignInFlow::LoopbackRedirect,
			harness: Harness::Codex,
			authorization_url: "https://auth.openai.com/oauth/authorize?state=abc".into(),
			callback_host: "localhost".into(),
			callback_port: 1455,
			callback_path: "/auth/callback".into(),
		};
		let state = DirectControlJobState {
			manifest: EncryptedBundleRef {
				digest: "b".repeat(64),
				bytes: 256,
				nonce_b64: "AAAAAAAAAAAAAAAA".into(),
				generation: 1,
				storage_generation: None,
				saved_by_operation_id: None,
				updated_at: now,
			},
			input_blobs: BTreeMap::from([(
				Uuid::from_u128(1),
				StoredBlobEntry {
					digest: "c".repeat(64),
					size: 12,
					storage_generation: None,
				},
			)]),
			staged_outputs: BTreeMap::from([(
				Uuid::from_u128(2),
				StoredBlobEntry {
					digest: "d".repeat(64),
					size: 34,
					storage_generation: None,
				},
			)]),
			staged_output_chunks: BTreeMap::new(),
			permissions: BTreeMap::from([(
				"p1".into(),
				StoredControlPermission {
					id: "p1".into(),
					kind: Some("edit".into()),
					title: Some("Edit file".into()),
					locations: vec!["a.txt".into()],
					wait_seconds: 60,
					answer: Some("allow_once".into()),
				},
			)]),
			sign_in_challenge: Some(challenge),
			sign_in_callback: None,
			sign_in_callback_delivered: false,
			completion: Some(json!({"reply": {"status": "stopped"}})),
			prior_session_exchange: Some(Uuid::from_u128(3)),
			updated_at: now,
		};
		let encoded = serde_json::to_value(&state).unwrap();
		let decoded: DirectControlJobState = serde_json::from_value(encoded).unwrap();
		assert_eq!(decoded, state);
	}

	async fn set_retained_limit(store: &Store, tenant: &str, limit: i64) {
		use reinhardt::query::{
			Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
		};
		let scope = TenancyScope::tenant(tenant).unwrap();
		crate::database::test_root(async |outside| {
			store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					let revision: Option<i64> = crate::database::native::query_scalar(
						&Query::select()
							.column(Alias::new("revision"))
							.from(Alias::new("core_capacity_limits"))
							.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
							.to_string(PostgresQueryBuilder),
					)
					.scalar_optional(&mut **tx)
					.await?;
					let write = match revision {
						None => Query::insert()
							.into_table(Alias::new("core_capacity_limits"))
							.columns(["tenant", "retained_bytes", "revision"].map(Alias::new))
							.values_expr(vec![
								Expr::value(tenant).into(),
								Expr::value(limit).into(),
								Expr::value(1_i64).into(),
							])
							.unwrap()
							.to_string(PostgresQueryBuilder),
						Some(revision) => Query::update()
							.table(Alias::new("core_capacity_limits"))
							.value(Alias::new("retained_bytes"), limit)
							.value(Alias::new("revision"), revision + 1)
							.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
							.to_string(PostgresQueryBuilder),
					};
					crate::database::native::query(&write)
						.execute(&mut **tx)
						.await?;
					Ok(())
				})
				.await
		})
		.await
		.unwrap();
	}

	async fn used_bytes(store: &Store, tenant: &str) -> i64 {
		use reinhardt::query::{
			Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
		};
		let scope = TenancyScope::tenant(tenant).unwrap();
		crate::database::test_root(async |outside| {
			store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					let bytes: i64 = crate::database::native::query_scalar(
						&Query::select()
							.column(Alias::new("used_bytes"))
							.from(Alias::new("core_quotas"))
							.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
							.to_string(PostgresQueryBuilder),
					)
					.scalar_one(&mut **tx)
					.await?;
					Ok(bytes)
				})
				.await
		})
		.await
		.unwrap()
	}

	async fn count_chunk_refs(store: &Store, tenant: &str, chunk_prefix: &str) -> i64 {
		use reinhardt::query::{
			Alias, Expr, ExprTrait, Func, PostgresQueryBuilder, Query, QueryStatementBuilder,
		};
		let scope = TenancyScope::tenant(tenant).unwrap();
		crate::database::test_root(async |outside| {
			store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					let count: i64 = crate::database::native::query_scalar(
						&Query::select()
							.expr(Func::count(Expr::col(Alias::new("id")).into()))
							.from(Alias::new("core_blob_references"))
							.and_where(Expr::col(Alias::new("tenant")).eq(tenant))
							.and_where(Expr::col(Alias::new("holder_kind")).eq("acp_output_chunk"))
							.and_where(Expr::col(Alias::new("holder_id")).like(chunk_prefix))
							.to_string(PostgresQueryBuilder),
					)
					.scalar_one(&mut **tx)
					.await?;
					Ok(count)
				})
				.await
		})
		.await
		.unwrap()
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn chunk_assembly_converts_quota_atomically_within_1_5x_remaining_limit(
		#[future] database: crate::apps::execution::test_database::DatabaseFixture,
	) {
		use crate::apps::execution::capabilities::services::core::Runtime;
		use aidash_application::ports::blob_store::memory::MemoryBlobStore;
		use aidash_domain::nodes::DeploymentId;

		let db = database.await;
		let tenant = "acp-quota-tenant";
		let _scope = db.tenant(tenant).await;
		let mut store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://acp-quota").unwrap(),
		)
		.await
		.unwrap();
		let root = tempfile::tempdir().unwrap();
		let mut profile = (*store.capabilities.0).clone();
		profile.storage = root.path().to_owned();
		let blobs = Arc::new(MemoryBlobStore::default());
		store.capabilities = Runtime::new(profile).unwrap().with_blob_store(blobs);
		set_retained_limit(&store, tenant, 150).await;

		let op_id = Uuid::new_v4();
		let file_id = Uuid::new_v4();
		let chunk1 = vec![b'a'; 60];
		let chunk2 = vec![b'b'; 40];
		let mut assembled = Vec::with_capacity(100);
		assembled.extend_from_slice(&chunk1);
		assembled.extend_from_slice(&chunk2);
		let assembled_digest = Digest::from_bytes(Sha256::digest(&assembled).into());
		let chunk_prefix = format!("{op_id}/{file_id}/%");
		let holder_id = format!("{op_id}/{file_id}");

		let c1 = crate::database::test_root(async |outside| {
			put_raw_blob(
				outside,
				&store,
				tenant,
				"acp_output_chunk",
				&format!("{op_id}/{file_id}/0"),
				chunk1.clone(),
			)
			.await
		})
		.await
		.unwrap();
		let c2 = crate::database::test_root(async |outside| {
			put_raw_blob(
				outside,
				&store,
				tenant,
				"acp_output_chunk",
				&format!("{op_id}/{file_id}/60"),
				chunk2.clone(),
			)
			.await
		})
		.await
		.unwrap();
		assert_eq!(used_bytes(&store, tenant).await, 100);

		let chunk_digests: std::collections::BTreeSet<String> =
			[c1.digest.clone(), c2.digest.clone()].into_iter().collect();

		// Assembling a 100-byte output under a 150-byte limit must convert the
		// 100 bytes already charged for the chunks rather than charging 200.
		let entry = crate::database::test_root(async |outside| {
			put_raw_blob_from_reader_inner(
				outside,
				&store,
				tenant,
				"acp_output",
				&holder_id,
				assembled_digest,
				100,
				Box::pin(std::io::Cursor::new(assembled.clone())),
				Some((&chunk_prefix, &chunk_digests)),
			)
			.await
		})
		.await
		.unwrap();
		assert_eq!(entry.size, 100);
		assert_eq!(used_bytes(&store, tenant).await, 100);
		assert_eq!(count_chunk_refs(&store, tenant, &chunk_prefix).await, 0);

		// Retrying assembly must neither double-charge nor double-credit.
		let retry = crate::database::test_root(async |outside| {
			put_raw_blob_from_reader_inner(
				outside,
				&store,
				tenant,
				"acp_output",
				&holder_id,
				assembled_digest,
				100,
				Box::pin(std::io::Cursor::new(assembled.clone())),
				Some((&chunk_prefix, &chunk_digests)),
			)
			.await
		})
		.await
		.unwrap();
		assert_eq!(retry.digest, entry.digest);
		assert_eq!(used_bytes(&store, tenant).await, 100);

		// Shared chunks must not be reclaimed or credited; if the net delta
		// exceeds remaining quota, assembly fails and rolls back cleanly.
		set_retained_limit(&store, tenant, 160).await;
		let op2 = Uuid::new_v4();
		let file2 = Uuid::new_v4();
		let shared = vec![b'x'; 40];
		let unique = vec![b'y'; 20];
		let mut assembled2 = Vec::with_capacity(60);
		assembled2.extend_from_slice(&shared);
		assembled2.extend_from_slice(&unique);
		let assembled2_digest = Digest::from_bytes(Sha256::digest(&assembled2).into());
		let chunk_prefix2 = format!("{op2}/{file2}/%");
		let holder_id2 = format!("{op2}/{file2}");
		let _shared_owner = crate::database::test_root(async |outside| {
			put_raw_blob(
				outside,
				&store,
				tenant,
				"acp_input",
				"shared-holder",
				shared.clone(),
			)
			.await
		})
		.await
		.unwrap();
		let s_chunk = crate::database::test_root(async |outside| {
			put_raw_blob(
				outside,
				&store,
				tenant,
				"acp_output_chunk",
				&format!("{op2}/{file2}/0"),
				shared,
			)
			.await
		})
		.await
		.unwrap();
		let u_chunk = crate::database::test_root(async |outside| {
			put_raw_blob(
				outside,
				&store,
				tenant,
				"acp_output_chunk",
				&format!("{op2}/{file2}/40"),
				unique,
			)
			.await
		})
		.await
		.unwrap();
		assert_eq!(used_bytes(&store, tenant).await, 160);
		let chunk_digests2: std::collections::BTreeSet<String> =
			[s_chunk.digest, u_chunk.digest].into_iter().collect();
		// Net delta is +40 (60 assembled - 20 unreferenced unique chunk; 40 shared
		// chunk stays retained), which exceeds remaining quota 0 under limit 160.
		let failed = crate::database::test_root(async |outside| {
			put_raw_blob_from_reader_inner(
				outside,
				&store,
				tenant,
				"acp_output",
				&holder_id2,
				assembled2_digest,
				60,
				Box::pin(std::io::Cursor::new(assembled2)),
				Some((&chunk_prefix2, &chunk_digests2)),
			)
			.await
		})
		.await;
		assert!(failed.is_err());
		assert_eq!(used_bytes(&store, tenant).await, 160);
		assert_eq!(count_chunk_refs(&store, tenant, &chunk_prefix2).await, 2);
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn profile_bundle_replacement_converts_quota_atomically_within_tight_limit(
		#[future] database: crate::apps::execution::test_database::DatabaseFixture,
	) {
		use crate::apps::execution::capabilities::services::core::Runtime;
		use aidash_application::ports::blob_store::memory::MemoryBlobStore;
		use aidash_domain::nodes::DeploymentId;
		use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};

		let db = database.await;
		let tenant = "acp-profile-quota";
		let _scope = db.tenant(tenant).await;
		let mut store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://acp-profile-quota").unwrap(),
		)
		.await
		.unwrap();
		let root = tempfile::tempdir().unwrap();
		let mut profile_cfg = (*store.capabilities.0).clone();
		profile_cfg.storage = root.path().to_owned();
		let blobs = Arc::new(MemoryBlobStore::default());
		store.capabilities = Runtime::new(profile_cfg).unwrap().with_blob_store(blobs);
		// 80-byte plaintext -> 96-byte AES-256-GCM ciphertext (+16-byte tag).
		// Limit 100 leaves only 4 bytes free after the initial save (< 96).
		set_retained_limit(&store, tenant, 100).await;

		let seed = [7u8; 32];
		let profile = AcpProfileKey::new(tenant, "alice", Harness::Codex).unwrap();
		let owner = profile.scope_key();
		let op1 = Uuid::new_v4();
		let op2 = Uuid::new_v4();
		let now = Utc::now();
		let payload1 = vec![b'p'; 80];
		let payload2 = vec![b'q'; 80];

		// A new profile has generation 1, and a sign-in moves it to the next.
		let gen1 = crate::database::test_root(async |outside| {
			save_profile_bundle_atomically(
				outside, &store, &seed, &profile, &owner, op1, 1, 2, true, &payload1, now,
			)
			.await
		})
		.await
		.unwrap();
		assert_eq!(gen1, 2);
		assert_eq!(used_bytes(&store, tenant).await, 96);

		// Replacing an 80-byte profile when only 4 bytes remain must convert the
		// old ciphertext quota atomically instead of charging 192 bytes.
		let gen2 = crate::database::test_root(async |outside| {
			save_profile_bundle_atomically(
				outside, &store, &seed, &profile, &owner, op2, 2, 2, false, &payload2, now,
			)
			.await
		})
		.await
		.unwrap();
		assert_eq!(gen2, 2);
		assert_eq!(used_bytes(&store, tenant).await, 96);

		// Retry with another same-sized payload stays idempotent at 96 bytes.
		let gen3 = crate::database::test_root(async |outside| {
			save_profile_bundle_atomically(
				outside, &store, &seed, &profile, &owner, op2, 2, 2, false, &payload2, now,
			)
			.await
		})
		.await
		.unwrap();
		assert_eq!(gen3, 2);
		assert_eq!(used_bytes(&store, tenant).await, 96);

		// Acquire a checkout lease owned by op_owner; another op must be refused
		// without changing the stored bundle, generation, or quota.
		let op_owner = Uuid::new_v4();
		let op_stale = Uuid::new_v4();
		let scope = TenancyScope::tenant(tenant).unwrap();
		crate::database::test_root(async |outside| {
			store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					external_agent_profiles::acquire_profile_checkout_lease(
						tx.as_mut(),
						&profile,
						op_owner,
						300,
						now,
					)
					.await
				})
				.await
		})
		.await
		.unwrap();
		let stale_err = crate::database::test_root(async |outside| {
			save_profile_bundle_atomically(
				outside, &store, &seed, &profile, &owner, op_stale, 2, 2, false, &payload1, now,
			)
			.await
		})
		.await;
		assert!(stale_err.is_err());
		assert_eq!(used_bytes(&store, tenant).await, 96);

		// If the existing bundle digest is also referenced by another holder,
		// it must not be reclaimed or credited, so replacing under limit 100
		// fails and leaves the old bundle and quota intact.
		let current_digest: String = crate::database::test_root(async |outside| {
			store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					let loaded =
						external_agent_profiles::load_profile_bundle(tx.as_mut(), &profile)
							.await?
							.unwrap();
					let extra_ref_id = Uuid::new_v4();
					let ref_sql = Query::insert()
						.into_table(Alias::new("core_blob_references"))
						.columns(
							["id", "tenant", "digest", "holder_kind", "holder_id"].map(Alias::new),
						)
						.values_expr(vec![
							Expr::value(extra_ref_id).into(),
							Expr::value(tenant).into(),
							Expr::value(loaded.1.digest.as_str()).into(),
							Expr::value("acp_input").into(),
							Expr::value("shared-profile-holder").into(),
						])
						.unwrap()
						.to_string(PostgresQueryBuilder);
					crate::database::native::query(&ref_sql)
						.execute(&mut **tx)
						.await?;
					Ok(loaded.1.digest)
				})
				.await
		})
		.await
		.unwrap();
		let shared_err = crate::database::test_root(async |outside| {
			save_profile_bundle_atomically(
				outside, &store, &seed, &profile, &owner, op_owner, 2, 3, true, &payload1, now,
			)
			.await
		})
		.await;
		assert!(shared_err.is_err());
		assert_eq!(used_bytes(&store, tenant).await, 96);
		let retained_digest = crate::database::test_root(async |outside| {
			store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					Ok(
						external_agent_profiles::load_profile_bundle(tx.as_mut(), &profile)
							.await?
							.unwrap()
							.1
							.digest,
					)
				})
				.await
		})
		.await
		.unwrap();
		assert_eq!(retained_digest, current_digest);
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn deduplicated_blob_pin_survives_collection_and_refuses_missing_catalogue_row(
		#[future] database: crate::apps::execution::test_database::DatabaseFixture,
	) {
		use crate::apps::execution::capabilities::services::core::Runtime;
		use aidash_application::ports::blob_store::{FencedBlobs as _, memory::MemoryBlobStore};
		use aidash_domain::nodes::DeploymentId;
		use reinhardt::query::{
			Alias, Expr, ExprTrait, Func, PostgresQueryBuilder, Query, QueryStatementBuilder,
		};

		let db = database.await;
		let tenant = "acp-dedup-pin";
		let _scope = db.tenant(tenant).await;
		let mut store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://acp-dedup-pin").unwrap(),
		)
		.await
		.unwrap();
		let root = tempfile::tempdir().unwrap();
		let mut profile_cfg = (*store.capabilities.0).clone();
		profile_cfg.storage = root.path().to_owned();
		let blobs = Arc::new(MemoryBlobStore::default());
		store.capabilities = Runtime::new(profile_cfg)
			.unwrap()
			.with_blob_store(blobs.clone());
		set_retained_limit(&store, tenant, 1024).await;

		let bytes = b"unreferenced-but-catalogued".to_vec();
		let digest = Digest::from_bytes(Sha256::digest(&bytes).into());
		let digest_str = digest.to_string();
		let size = bytes.len() as u64;
		let size_i64 = size as i64;
		let initial_gen = crate::apps::execution::repositories::blob_fencing::fresh_generation();
		let scope = TenancyScope::tenant(tenant).unwrap();

		// Seed a catalogued blob with zero holder references (collection candidate).
		crate::database::test_root(async |outside| {
			blobs
				.put_generation(
					outside,
					tenant,
					digest,
					size,
					initial_gen,
					Box::pin(std::io::Cursor::new(bytes.clone())),
				)
				.await
				.unwrap();
			store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					let sql = Query::insert()
						.into_table(Alias::new("core_blobs"))
						.columns(["tenant", "digest", "size", "storage_generation"].map(Alias::new))
						.values_expr(vec![
							Expr::value(tenant).into(),
							Expr::value(digest_str.as_str()).into(),
							Expr::value(size_i64).into(),
							Expr::value(initial_gen.get()).into(),
						])
						.unwrap()
						.to_string(PostgresQueryBuilder);
					crate::database::native::query(&sql)
						.execute(&mut **tx)
						.await?;
					Ok(())
				})
				.await
		})
		.await
		.unwrap();

		// Reserve/reuse pins the existing generation in `core_blob_uploads`.
		let res_id = Uuid::new_v4();
		let unused_gen = crate::apps::execution::repositories::blob_fencing::fresh_generation();
		let reservation = crate::database::test_root(async |outside| {
			reserve_and_upload_acp_blob(
				outside,
				&store,
				tenant,
				digest,
				&digest_str,
				size,
				size_i64,
				unused_gen,
				res_id,
				Box::pin(std::io::Cursor::new(bytes.clone())),
			)
			.await
		})
		.await
		.unwrap();
		assert!(matches!(reservation, AcpBlobReservation::Reused { .. }));

		// Intervening collection must retain the pinned digest.
		let collection = crate::database::test_root(async |outside| {
			store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					crate::apps::execution::repositories::blob_fencing::deletion::mark_unreferenced(
						tx,
						tenant,
						&digest_str,
					)
					.await
				})
				.await
		})
		.await
		.unwrap();
		assert_eq!(
			collection,
			crate::apps::execution::repositories::blob_fencing::deletion::Collection::Retained
		);

		// Publication attaches the holder reference and consumes the pin atomically.
		let ref_id = Uuid::new_v4();
		let (chosen, redundant) = crate::database::test_root(async |outside| {
			store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					publish_acp_blob_tx(
						tx,
						tenant,
						"acp_output",
						"job-pin/file-1",
						&digest_str,
						size_i64,
						reservation,
						ref_id,
						&[],
						&std::collections::BTreeSet::new(),
					)
					.await
				})
				.await
		})
		.await
		.unwrap();
		assert_eq!(chosen, initial_gen);
		assert!(redundant);
		let pin_count: i64 = crate::database::test_root(async |outside| {
			store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					let sql = Query::select()
						.expr(Func::count(Expr::col(Alias::new("id")).into()))
						.from(Alias::new("core_blob_uploads"))
						.and_where(Expr::col(Alias::new("id")).eq(Expr::value(res_id)))
						.to_string(PostgresQueryBuilder);
					crate::database::native::query_scalar(&sql)
						.scalar_one(&mut **tx)
						.await
				})
				.await
		})
		.await
		.unwrap();
		assert_eq!(pin_count, 0);

		// Even if the catalogue row were forcibly removed before publication,
		// a `Reused` reservation must refuse instead of registering an un-uploaded generation.
		let res_id2 = Uuid::new_v4();
		let missing_reused = AcpBlobReservation::Reused {
			pinned_generation: initial_gen,
			reservation_id: res_id2,
		};
		let missing_digest = Digest::from_bytes(Sha256::digest(b"missing-catalogue-row").into());
		let missing_str = missing_digest.to_string();
		let err = crate::database::test_root(async |outside| {
			store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					publish_acp_blob_tx(
						tx,
						tenant,
						"acp_output",
						"job-pin/file-2",
						&missing_str,
						21,
						missing_reused,
						Uuid::new_v4(),
						&[],
						&std::collections::BTreeSet::new(),
					)
					.await
				})
				.await
		})
		.await;
		assert!(err.is_err());
	}

	#[tokio::test]
	async fn open_acp_spool_file_reserves_budget_and_releases_on_drop() {
		let dir = tempfile::tempdir().unwrap();
		let spool =
			aidash_application::worker_budget::WorkerSpool::new(dir.path().to_path_buf(), 100)
				.unwrap();

		let (guard, mut file) = open_acp_spool_file(&spool, "tenant-a", 60, "acp_output_assembly")
			.await
			.unwrap();
		let guard = guard.expect("configured spool must return a SpoolFile guard");
		assert_eq!(spool.snapshot().used_bytes, 60);
		use tokio::io::AsyncWriteExt as _;
		file.write_all(&[1u8; 60]).await.unwrap();

		// A request larger than the entire ceiling fails immediately without consuming capacity.
		let err = open_acp_spool_file(&spool, "tenant-b", 120, "acp_output_assembly")
			.await
			.unwrap_err();
		assert!(matches!(err, Error::Invalid(_)));
		assert_eq!(spool.snapshot().used_bytes, 60);

		// Dropping the file and guard releases the reserved bytes back to the shared spool.
		let path = guard.path().to_owned();
		drop(file);
		drop(guard);
		assert_eq!(spool.snapshot().used_bytes, 0);
		assert!(!path.exists());
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn gateway_job_manifest_and_profile_download_exclude_subscription_bundle(
		#[future] database: crate::apps::execution::test_database::DatabaseFixture,
	) {
		use crate::apps::execution::capabilities::services::core::Runtime;
		use aidash_application::ports::blob_store::memory::MemoryBlobStore;
		use aidash_domain::nodes::DeploymentId;

		let db = database.await;
		let tenant = "acp-gateway-no-profile";
		let _scope = db.tenant(tenant).await;
		let mut store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://acp-gateway-no-profile").unwrap(),
		)
		.await
		.unwrap();
		let root = tempfile::tempdir().unwrap();
		let mut profile_cfg = (*store.capabilities.0).clone();
		profile_cfg.storage = root.path().to_owned();
		let blobs = Arc::new(MemoryBlobStore::default());
		store.capabilities = Runtime::new(profile_cfg).unwrap().with_blob_store(blobs);
		set_retained_limit(&store, tenant, 4096).await;

		let seed = [9u8; 32];
		let profile = AcpProfileKey::new(tenant, "alice", Harness::ClaudeCode).unwrap();
		let owner = profile.scope_key();
		let now = Utc::now();
		crate::database::test_root(async |outside| {
			save_profile_bundle_atomically(
				outside,
				&store,
				&seed,
				&profile,
				&owner,
				Uuid::new_v4(),
				1,
				2,
				true,
				b"oauth-subscription-secret",
				now,
			)
			.await
		})
		.await
		.unwrap();

		let gateway_job_id = Uuid::new_v4();
		let run_id = Uuid::new_v4();
		let token = crate::database::test_root(async |outside| {
			prepare_job(
				outside,
				&store,
				&seed,
				&profile,
				run_id,
				gateway_job_id,
				AcpProfileMode::EphemeralSnapshot,
				json!({
					"harness": "claude_code",
					"request": { "operation": "prompt" },
					"gateway": { "url": "https://gateway.example", "token": "gw-tok" },
					"timeout_seconds": 60
				}),
				Vec::new(),
				BTreeMap::new(),
				None,
			)
			.await
		})
		.await
		.unwrap();
		let claims = verify_token(&seed, &token, gateway_job_id, now.timestamp()).unwrap();
		let loaded = crate::database::test_root(async |outside| {
			load_manifest(outside, &store, &seed, &profile, claims.operation_id).await
		})
		.await
		.unwrap();
		assert!(
			!loaded.has_profile,
			"Gateway job manifest must never expose stored subscription bundle"
		);

		let err = crate::database::test_root(async |outside| {
			get_profile_for_store(outside, &store, &seed, &claims).await
		})
		.await
		.unwrap_err();
		assert!(matches!(
			err,
			Error::ForbiddenBecause(aidash_domain::ForbiddenReason::WrongScope)
		));
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn stale_profile_generation_is_refused_and_sign_in_retry_stays_idempotent(
		#[future] database: crate::apps::execution::test_database::DatabaseFixture,
	) {
		use crate::apps::execution::capabilities::services::core::Runtime;
		use aidash_application::ports::blob_store::memory::MemoryBlobStore;
		use aidash_domain::nodes::DeploymentId;

		let db = database.await;
		let tenant = "acp-profile-gen-fence";
		let _scope = db.tenant(tenant).await;
		let mut store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://acp-profile-gen-fence").unwrap(),
		)
		.await
		.unwrap();
		let root = tempfile::tempdir().unwrap();
		let mut profile_cfg = (*store.capabilities.0).clone();
		profile_cfg.storage = root.path().to_owned();
		let blobs = Arc::new(MemoryBlobStore::default());
		store.capabilities = Runtime::new(profile_cfg).unwrap().with_blob_store(blobs);
		set_retained_limit(&store, tenant, 4096).await;

		let seed = [11u8; 32];
		let profile = AcpProfileKey::new(tenant, "alice", Harness::Codex).unwrap();
		let owner = profile.scope_key();
		let scope = TenancyScope::tenant(tenant).unwrap();
		let now = Utc::now();
		let login_op = Uuid::new_v4();

		// A new profile has generation 1. A sign-in moves it to 2 and seals with that.
		let gen1 = crate::database::test_root(async |outside| {
			save_profile_bundle_atomically(
				outside,
				&store,
				&seed,
				&profile,
				&owner,
				login_op,
				1,
				2,
				true,
				b"login-v1",
				now,
			)
			.await
		})
		.await
		.unwrap();
		assert_eq!(gen1, 2);
		let used_after_login = used_bytes(&store, tenant).await;

		// Repeating the same sign-in operation_id with expected_generation=1
		// succeeds idempotently without overwriting or leaking quota.
		let retried = crate::database::test_root(async |outside| {
			save_profile_bundle_atomically(
				outside,
				&store,
				&seed,
				&profile,
				&owner,
				login_op,
				1,
				2,
				true,
				b"login-v1",
				now,
			)
			.await
		})
		.await
		.unwrap();
		assert_eq!(retried, 2);
		assert_eq!(used_bytes(&store, tenant).await, used_after_login);

		// A newer sign-in bumps generation 2 -> 3.
		let login2_op = Uuid::new_v4();
		let gen2 = crate::database::test_root(async |outside| {
			save_profile_bundle_atomically(
				outside,
				&store,
				&seed,
				&profile,
				&owner,
				login2_op,
				2,
				3,
				true,
				b"login-v2",
				now,
			)
			.await
		})
		.await
		.unwrap();
		assert_eq!(gen2, 3);
		let used_after_login2 = used_bytes(&store, tenant).await;

		// A stale prompt write-back sealed at generation 2 must be refused
		// with PROFILE_GENERATION_STALE and leave the generation-3 bundle
		// decryptable and quota unchanged.
		let stale_err = crate::database::test_root(async |outside| {
			save_profile_bundle_atomically(
				outside,
				&store,
				&seed,
				&profile,
				&owner,
				Uuid::new_v4(),
				2,
				2,
				false,
				b"stale-prompt-creds",
				now,
			)
			.await
		})
		.await
		.unwrap_err();
		assert!(
			matches!(&stale_err, Error::Conflict(code) if code == "PROFILE_GENERATION_STALE"),
			"unexpected error: {stale_err:?}"
		);
		assert_eq!(used_bytes(&store, tenant).await, used_after_login2);

		let loaded = crate::database::test_root(async |outside| {
			store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					external_agent_profiles::load_profile_bundle(tx.as_mut(), &profile).await
				})
				.await
		})
		.await
		.unwrap()
		.unwrap();
		assert_eq!(loaded.0, 3);
		assert_eq!(loaded.1.generation, 3);
		let decrypted = crate::database::test_root(async |outside| {
			get_encrypted_blob(outside, &store, &seed, tenant, "profile", &owner, &loaded.1).await
		})
		.await
		.unwrap()
		.unwrap();
		assert_eq!(decrypted.as_slice(), b"login-v2");
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn get_encrypted_blob_stream_holds_memory_permit_until_consumed_or_dropped(
		#[future] database: crate::apps::execution::test_database::DatabaseFixture,
	) {
		use crate::apps::execution::capabilities::services::core::Runtime;
		use aidash_application::ports::blob_store::memory::MemoryBlobStore;
		use aidash_domain::nodes::DeploymentId;
		use futures_util::StreamExt as _;

		let db = database.await;
		let _scope = db.tenant("acme").await;
		let mut store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://acp-stream-permit").unwrap(),
		)
		.await
		.unwrap();
		let root = tempfile::tempdir().unwrap();
		let mut cfg = (*store.capabilities.0).clone();
		cfg.storage = root.path().to_owned();
		let blobs = Arc::new(MemoryBlobStore::default());
		store.capabilities = Runtime::new(cfg).unwrap().with_blob_store(blobs);
		let budget = aidash_application::worker_budget::WorkingMemoryBudget::new(200_000);
		store.step_admission = Arc::new(crate::database::admission::StepAdmission::with_budgets(
			8,
			1,
			budget.clone(),
			aidash_application::worker_budget::WorkerSpool::disabled(),
		));
		let http_budget = store.step_admission.http_memory().clone();
		let expected_cost = http_budget.ceiling_bytes();
		let seed = [3u8; 32];
		// Three chunks (128 + 128 + 44 KiB) keep the producer blocked on the
		// bounded capacity-1 channel after the first chunk is read.
		let payload = vec![0x42u8; 300_000];
		let bundle_ref = crate::database::test_root(async |outside| {
			put_encrypted_blob(
				outside,
				&store,
				&seed,
				"acme",
				"session",
				"owner-1",
				1,
				&payload,
				Utc::now(),
			)
			.await
		})
		.await
		.unwrap();

		// Stream holds the permits across partial reads until EOF.
		let (len, mut stream) = crate::database::test_root(async |outside| {
			open_encrypted_blob_stream(
				outside,
				&store,
				&seed,
				"acme",
				"session",
				"owner-1",
				&bundle_ref,
				Duration::from_millis(50),
			)
			.await
		})
		.await
		.unwrap()
		.unwrap();
		assert_eq!(len, payload.len() as u64);
		assert_eq!(budget.snapshot().used_bytes, expected_cost);
		assert_eq!(http_budget.snapshot().used_bytes, expected_cost);

		let mut collected = Vec::new();
		let first = stream.next().await.unwrap().unwrap();
		collected.extend_from_slice(&first);
		assert_eq!(budget.snapshot().used_bytes, expected_cost);
		assert_eq!(http_budget.snapshot().used_bytes, expected_cost);
		while let Some(chunk) = stream.next().await {
			collected.extend_from_slice(&chunk.unwrap());
		}
		assert_eq!(collected, payload);
		drop(stream);
		wait_budget_zero(&budget).await;
		wait_budget_zero(&http_budget).await;

		// Permits also return when dropped mid-stream (client disconnect).
		let (_, mut stream2) = crate::database::test_root(async |outside| {
			open_encrypted_blob_stream(
				outside,
				&store,
				&seed,
				"acme",
				"session",
				"owner-1",
				&bundle_ref,
				Duration::from_millis(50),
			)
			.await
		})
		.await
		.unwrap()
		.unwrap();
		let _ = stream2.next().await.unwrap().unwrap();
		assert_eq!(budget.snapshot().used_bytes, expected_cost);
		assert_eq!(http_budget.snapshot().used_bytes, expected_cost);
		drop(stream2);
		wait_budget_zero(&budget).await;
		wait_budget_zero(&http_budget).await;

		// Missing blob returns Ok(None) and immediately releases the permits.
		let missing = EncryptedBundleRef {
			digest: "0".repeat(64),
			..bundle_ref
		};
		let result = crate::database::test_root(async |outside| {
			open_encrypted_blob_stream(
				outside,
				&store,
				&seed,
				"acme",
				"session",
				"owner-1",
				&missing,
				Duration::from_millis(50),
			)
			.await
		})
		.await
		.unwrap();
		assert!(result.is_none());
		assert_eq!(budget.snapshot().used_bytes, 0);
		assert_eq!(http_budget.snapshot().used_bytes, 0);
	}

	async fn wait_budget_zero(
		budget: &Arc<aidash_application::worker_budget::WorkingMemoryBudget>,
	) {
		for _ in 0..100 {
			if budget.snapshot().used_bytes == 0 {
				return;
			}
			tokio::time::sleep(Duration::from_millis(5)).await;
		}
		assert_eq!(budget.snapshot().used_bytes, 0);
	}

	#[tokio::test(start_paused = true)]
	async fn zeroizing_body_stream_frees_permits_and_errors_on_deadline() {
		use futures_util::StreamExt as _;

		let shared = aidash_application::worker_budget::WorkingMemoryBudget::new(400_000);
		let http_budget =
			aidash_application::worker_budget::WorkingMemoryBudget::new_sub_budget(200_000);
		let permits = crate::database::admission::acquire_http_memory(
			&http_budget,
			&shared,
			"acme",
			300_000,
			Duration::from_secs(5),
			"acp_bundle_get",
		)
		.await
		.unwrap();
		let drains = aidash_application::task_group::RunDrains::new();
		let mut stream = ZeroizingBodyStream::spawn(
			drains.service_slot("acp_bundle_stream"),
			Zeroizing::new(vec![0xAB; 300_000]),
			permits,
			BUNDLE_STREAM_DEADLINE,
		)
		.unwrap();
		// Let the producer enqueue chunk 1 and block on chunk 2 without polling.
		for _ in 0..16 {
			tokio::task::yield_now().await;
		}
		assert_eq!(http_budget.snapshot().used_bytes, 200_000);
		assert_eq!(shared.snapshot().used_bytes, 200_000);

		tokio::time::advance(BUNDLE_STREAM_DEADLINE).await;
		for _ in 0..64 {
			if shared.snapshot().used_bytes == 0 && http_budget.snapshot().used_bytes == 0 {
				break;
			}
			tokio::task::yield_now().await;
		}
		assert_eq!(http_budget.snapshot().used_bytes, 0);
		assert_eq!(shared.snapshot().used_bytes, 0);

		// Reading after the deadline receives chunk 1 followed by an error,
		// never a clean EOF that looks like a complete download.
		let first = stream.next().await.unwrap().unwrap();
		assert_eq!(first.len(), BUNDLE_STREAM_CHUNK_BYTES);
		let err = stream
			.next()
			.await
			.expect("truncated stream must yield an error")
			.expect_err("truncated stream must not succeed");
		assert!(
			err.to_string().contains("closed before completion"),
			"unexpected error: {err}"
		);
		assert!(stream.next().await.is_none());
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn commit_output_rolls_back_chunks_and_quota_on_metadata_failure_and_retries_idempotently(
		#[future] database: crate::apps::execution::test_database::DatabaseFixture,
	) {
		use crate::apps::execution::capabilities::services::core::Runtime;
		use aidash_application::ports::blob_store::memory::MemoryBlobStore;
		use aidash_domain::nodes::DeploymentId;

		let db = database.await;
		let tenant = "acp-atomic-commit-output";
		let _scope = db.tenant(tenant).await;
		let mut store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://acp-atomic-commit-output").unwrap(),
		)
		.await
		.unwrap();
		let root = tempfile::tempdir().unwrap();
		let mut cfg = (*store.capabilities.0).clone();
		cfg.storage = root.path().to_owned();
		let blobs = Arc::new(MemoryBlobStore::default());
		store.capabilities = Runtime::new(cfg).unwrap().with_blob_store(blobs);
		set_retained_limit(&store, tenant, 4096).await;

		let profile = AcpProfileKey::new(tenant, "alice", Harness::Codex).unwrap();
		let scope = TenancyScope::tenant(tenant).unwrap();
		let now = Utc::now();
		let job_id = Uuid::new_v4();
		let file_id = Uuid::new_v4();
		let chunk0 = vec![b'a'; 30];
		let chunk1 = vec![b'b'; 30];
		let mut assembled = Vec::with_capacity(60);
		assembled.extend_from_slice(&chunk0);
		assembled.extend_from_slice(&chunk1);
		let assembled_digest = Digest::from_bytes(Sha256::digest(&assembled).into());
		let chunk_prefix = format!("{job_id}/{file_id}/%");

		let c0 = crate::database::test_root(async |outside| {
			put_raw_blob(
				outside,
				&store,
				tenant,
				"acp_output_chunk",
				&format!("{job_id}/{file_id}/0"),
				chunk0,
			)
			.await
		})
		.await
		.unwrap();
		let c1 = crate::database::test_root(async |outside| {
			put_raw_blob(
				outside,
				&store,
				tenant,
				"acp_output_chunk",
				&format!("{job_id}/{file_id}/30"),
				chunk1,
			)
			.await
		})
		.await
		.unwrap();
		let mut chunks = BTreeMap::new();
		chunks.insert(0, c0);
		chunks.insert(30, c1);
		let job_state = DirectControlJobState {
			manifest: EncryptedBundleRef {
				digest: "m".repeat(64),
				bytes: 16,
				nonce_b64: "AAAAAAAAAAAAAAAA".into(),
				generation: 1,
				storage_generation: None,
				saved_by_operation_id: None,
				updated_at: now,
			},
			input_blobs: BTreeMap::new(),
			staged_outputs: BTreeMap::new(),
			staged_output_chunks: BTreeMap::from([(file_id, chunks.clone())]),
			permissions: BTreeMap::new(),
			sign_in_challenge: None,
			sign_in_callback: None,
			sign_in_callback_delivered: false,
			completion: None,
			prior_session_exchange: None,
			updated_at: now,
		};
		crate::database::test_root(async |outside| {
			store
				.control_pool
				.scoped_with(outside, &scope, async |tx| {
					external_agent_profiles::mutate_profile_state(
						tx.as_mut(),
						&profile,
						now,
						|state, _| {
							state.direct_control_jobs.insert(job_id, job_state);
							Ok(())
						},
					)
					.await
				})
				.await
		})
		.await
		.unwrap();
		let used_before = used_bytes(&store, tenant).await;
		assert_eq!(used_before, 60);
		assert_eq!(count_chunk_refs(&store, tenant, &chunk_prefix).await, 2);

		// A failure injected after publish_acp_blob_tx must roll back chunk
		// reference conversion, quota, and metadata together.
		let err = crate::database::test_root(async |outside| {
			commit_assembled_output_atomically(
				outside,
				&store,
				&profile,
				job_id,
				file_id,
				&chunks,
				assembled_digest,
				60,
				Box::pin(std::io::Cursor::new(assembled.clone())),
				now,
				|| Err(Error::Internal("injected metadata failure".into())),
			)
			.await
		})
		.await
		.unwrap_err();
		assert!(err.to_string().contains("injected metadata failure"));
		assert_eq!(used_bytes(&store, tenant).await, 60);
		assert_eq!(count_chunk_refs(&store, tenant, &chunk_prefix).await, 2);

		// Retry succeeds cleanly and releases both chunk references.
		let committed = crate::database::test_root(async |outside| {
			commit_assembled_output_atomically(
				outside,
				&store,
				&profile,
				job_id,
				file_id,
				&chunks,
				assembled_digest,
				60,
				Box::pin(std::io::Cursor::new(assembled.clone())),
				now,
				|| Ok(()),
			)
			.await
		})
		.await
		.unwrap();
		assert_eq!(committed.digest, assembled_digest.to_string());
		assert_eq!(committed.size, 60);
		assert_eq!(count_chunk_refs(&store, tenant, &chunk_prefix).await, 0);
		assert_eq!(used_bytes(&store, tenant).await, 60);

		// Repeating the commit after success returns the same entry with quota unchanged.
		let repeated = crate::database::test_root(async |outside| {
			commit_assembled_output_atomically(
				outside,
				&store,
				&profile,
				job_id,
				file_id,
				&chunks,
				assembled_digest,
				60,
				Box::pin(std::io::Cursor::new(assembled)),
				now,
				|| Ok(()),
			)
			.await
		})
		.await
		.unwrap();
		assert_eq!(repeated, committed);
		assert_eq!(used_bytes(&store, tenant).await, 60);
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn pinned_session_archive_survives_eviction_and_evicts_after_completion_or_cleanup(
		#[future] database: crate::apps::execution::test_database::DatabaseFixture,
	) {
		use aidash_domain::nodes::DeploymentId;

		let db = database.await;
		let tenant = "acp-session-pin-eviction";
		let _scope = db.tenant(tenant).await;
		let store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://acp-session-pin-eviction").unwrap(),
		)
		.await
		.unwrap();
		let profile = AcpProfileKey::new(tenant, "user-1", Harness::ClaudeCode).unwrap();
		let scope = TenancyScope::tenant(tenant).unwrap();
		let base = Utc::now();
		let make_ref = |ch: char, at: DateTime<Utc>| EncryptedBundleRef {
			digest: ch.to_string().repeat(64),
			bytes: 16,
			nonce_b64: "AAAAAAAAAAAAAAAA".into(),
			generation: 1,
			storage_generation: None,
			saved_by_operation_id: None,
			updated_at: at,
		};
		let ex_pinned = Uuid::new_v4();
		let ex_unpinned = Uuid::new_v4();
		let ex_new = Uuid::new_v4();
		let ex_extra = Uuid::new_v4();
		let ex_after = Uuid::new_v4();
		let job1 = Uuid::new_v4();
		let job2 = Uuid::new_v4();
		let save = |op: Uuid, b: EncryptedBundleRef, at: DateTime<Utc>| {
			let store = &store;
			let profile = &profile;
			let scope = &scope;
			async move {
				crate::database::test_root(async |outside| {
					store
						.pool
						.scoped_with(outside, scope, async |tx| {
							external_agent_profiles::save_session_archive_with(
								tx,
								profile,
								op,
								format!("run:{op}"),
								b,
								2,
								at,
								|_, _, _| Box::pin(async { Ok(None) }),
							)
							.await
						})
						.await
				})
				.await
				.unwrap()
			}
		};

		let digest_a = "a".repeat(64);
		let digest_c = "c".repeat(64);
		save(ex_pinned, make_ref('a', base), base).await;
		save(
			ex_unpinned,
			make_ref('b', base + chrono::Duration::seconds(1)),
			base + chrono::Duration::seconds(1),
		)
		.await;
		// Pin ex_pinned with an active job (no completion yet).
		crate::database::test_root(async |outside| {
			register_direct_control_job(
				outside,
				&store,
				&profile,
				job1,
				make_ref('m', base),
				BTreeMap::new(),
				Some((ex_pinned, digest_a.as_str())),
				base,
			)
			.await
		})
		.await
		.unwrap();

		// Saving ex_new must skip the older pinned archive and evict ex_unpinned.
		save(
			ex_new,
			make_ref('c', base + chrono::Duration::seconds(2)),
			base + chrono::Duration::seconds(2),
		)
		.await;
		let keys: Vec<Uuid> = crate::database::test_root(async |outside| {
			store
				.control_pool
				.scoped_with(outside, &scope, async |tx| {
					external_agent_profiles::read_profile_state(
						tx.as_mut(),
						&profile,
						|state, _| Ok(state.session_archives.keys().copied().collect::<Vec<_>>()),
					)
					.await
				})
				.await
		})
		.await
		.unwrap()
		.unwrap();
		assert!(keys.contains(&ex_pinned));
		assert!(keys.contains(&ex_new));
		assert!(!keys.contains(&ex_unpinned));

		// Pin ex_new too so all existing archives are pinned; cap is temporarily exceeded.
		crate::database::test_root(async |outside| {
			register_direct_control_job(
				outside,
				&store,
				&profile,
				job2,
				make_ref('n', base),
				BTreeMap::new(),
				Some((ex_new, digest_c.as_str())),
				base,
			)
			.await
		})
		.await
		.unwrap();
		save(
			ex_extra,
			make_ref('d', base + chrono::Duration::seconds(3)),
			base + chrono::Duration::seconds(3),
		)
		.await;
		let len_pinned = crate::database::test_root(async |outside| {
			store
				.control_pool
				.scoped_with(outside, &scope, async |tx| {
					external_agent_profiles::read_profile_state(
						tx.as_mut(),
						&profile,
						|state, _| Ok(state.session_archives.len()),
					)
					.await
				})
				.await
		})
		.await
		.unwrap()
		.unwrap();
		assert_eq!(len_pinned, 3);

		// Completing job1 releases ex_pinned; finishing job2 releases ex_new;
		// the next save brings the archive count back down to max_archives (2).
		crate::database::test_root(async |outside| {
			store
				.control_pool
				.scoped_with(outside, &scope, async |tx| {
					external_agent_profiles::mutate_profile_state(
						tx.as_mut(),
						&profile,
						base,
						|state, _| {
							state.direct_control_jobs.get_mut(&job1).unwrap().completion =
								Some(json!({"reply": {}}));
							Ok(())
						},
					)
					.await
				})
				.await
		})
		.await
		.unwrap();
		crate::database::test_root(async |outside| {
			finish_job(outside, &store, &profile, job2).await
		})
		.await
		.unwrap();
		save(
			ex_after,
			make_ref('e', base + chrono::Duration::seconds(4)),
			base + chrono::Duration::seconds(4),
		)
		.await;
		let remaining: Vec<Uuid> = crate::database::test_root(async |outside| {
			store
				.control_pool
				.scoped_with(outside, &scope, async |tx| {
					external_agent_profiles::read_profile_state(
						tx.as_mut(),
						&profile,
						|state, _| Ok(state.session_archives.keys().copied().collect::<Vec<_>>()),
					)
					.await
				})
				.await
		})
		.await
		.unwrap()
		.unwrap();
		assert_eq!(remaining.len(), 2);
		assert!(!remaining.contains(&ex_pinned));
		assert!(!remaining.contains(&ex_new));
		assert!(remaining.contains(&ex_extra));
		assert!(remaining.contains(&ex_after));
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn register_direct_control_job_refuses_missing_prior_session_and_cleans_up(
		#[future] database: crate::apps::execution::test_database::DatabaseFixture,
	) {
		use crate::apps::execution::capabilities::services::core::Runtime;
		use aidash_application::ports::blob_store::memory::MemoryBlobStore;
		use aidash_domain::nodes::DeploymentId;

		let db = database.await;
		let tenant = "acp-missing-prior-session";
		let _scope = db.tenant(tenant).await;
		let mut store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://acp-missing-prior-session").unwrap(),
		)
		.await
		.unwrap();
		let root = tempfile::tempdir().unwrap();
		let mut cfg = (*store.capabilities.0).clone();
		cfg.storage = root.path().to_owned();
		store.capabilities = Runtime::new(cfg)
			.unwrap()
			.with_blob_store(Arc::new(MemoryBlobStore::default()));
		let profile = AcpProfileKey::new(tenant, "user-1", Harness::ClaudeCode).unwrap();
		let scope = TenancyScope::tenant(tenant).unwrap();
		let now = Utc::now();
		let job_id = Uuid::new_v4();
		let file_id = Uuid::new_v4();
		let missing_exchange = Uuid::new_v4();
		let manifest_owner = format!("{}:{job_id}", profile.scope_key());
		let manifest_ref = crate::database::test_root(async |outside| {
			put_encrypted_blob(
				outside,
				&store,
				&[5u8; 32],
				tenant,
				"manifest",
				&manifest_owner,
				1,
				b"{}",
				now,
			)
			.await
		})
		.await
		.unwrap();
		let input_entry = crate::database::test_root(async |outside| {
			put_raw_blob(
				outside,
				&store,
				tenant,
				"acp_input",
				&format!("{job_id}/{file_id}"),
				b"input".to_vec(),
			)
			.await
		})
		.await
		.unwrap();
		crate::database::test_root(async |outside| {
			store
				.control_pool
				.scoped_with(outside, &scope, async |tx| {
					external_agent_profiles::acquire_profile_checkout_lease(
						tx.as_mut(),
						&profile,
						job_id,
						300,
						now,
					)
					.await
				})
				.await
		})
		.await
		.unwrap();

		let repeated_manifest = manifest_ref.clone();
		let missing_digest = "f".repeat(64);
		let err = crate::database::test_root(async |outside| {
			register_direct_control_job(
				outside,
				&store,
				&profile,
				job_id,
				manifest_ref,
				BTreeMap::from([(file_id, input_entry)]),
				Some((missing_exchange, missing_digest.as_str())),
				now,
			)
			.await
		})
		.await
		.unwrap_err();
		assert!(matches!(err, Error::Conflict(ref code) if code == "ACP_SESSION_ARCHIVE_MISSING"));

		// Job is not registered and checkout lease is released.
		let (registered, lease_present) = crate::database::test_root(async |outside| {
			store
				.control_pool
				.scoped_with(outside, &scope, async |tx| {
					external_agent_profiles::read_profile_state(
						tx.as_mut(),
						&profile,
						|state, _| {
							Ok((
								state.direct_control_jobs.contains_key(&job_id),
								state.checkout_lease.is_some(),
							))
						},
					)
					.await
				})
				.await
		})
		.await
		.unwrap()
		.unwrap();
		assert!(!registered);
		assert!(!lease_present);

		// Uploaded manifest and input blob references are cleaned up.
		let count_refs = || async {
			use reinhardt::query::{
				Alias, Expr, ExprTrait, Func, PostgresQueryBuilder, Query, QueryStatementBuilder,
			};
			crate::database::test_root(async |outside| {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						// orm-query-exception: aggregate count of remaining ACP manifest/input blob references in test.
						let sql = Query::select()
							.expr(Func::count(Expr::col(Alias::new("id")).into()))
							.from(Alias::new("core_blob_references"))
							.and_where(Expr::col(Alias::new("tenant")).eq(tenant))
							.and_where(
								Expr::col(Alias::new("holder_kind"))
									.is_in(["acp_manifest", "acp_input"]),
							)
							.to_string(PostgresQueryBuilder);
						let count: i64 = crate::database::native::query_scalar(&sql)
							.scalar_one(&mut **tx)
							.await?;
						Ok(count)
					})
					.await
			})
			.await
			.unwrap()
		};
		assert_eq!(count_refs().await, 0);

		// A failed repeat of an already registered job leaves the job intact.
		let running = Uuid::new_v4();
		let running_input = crate::database::test_root(async |outside| {
			put_raw_blob(
				outside,
				&store,
				tenant,
				"acp_input",
				&format!("{running}/{file_id}"),
				b"running".to_vec(),
			)
			.await
		})
		.await
		.unwrap();
		for (prior, succeeds) in [
			(None, true),
			(Some((missing_exchange, missing_digest.as_str())), false),
		] {
			let outcome = crate::database::test_root(async |outside| {
				register_direct_control_job(
					outside,
					&store,
					&profile,
					running,
					repeated_manifest.clone(),
					BTreeMap::from([(file_id, running_input.clone())]),
					prior,
					now,
				)
				.await
			})
			.await;
			assert_eq!(outcome.is_ok(), succeeds);
		}
		let still_registered = crate::database::test_root(async |outside| {
			store
				.control_pool
				.scoped_with(outside, &scope, async |tx| {
					external_agent_profiles::read_profile_state(
						tx.as_mut(),
						&profile,
						|state, _| Ok(state.direct_control_jobs.contains_key(&running)),
					)
					.await
				})
				.await
		})
		.await
		.unwrap()
		.unwrap();
		assert!(still_registered);
		assert_eq!(count_refs().await, 1);
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn giving_up_an_upload_never_deletes_a_published_generation(
		#[future] database: crate::apps::execution::test_database::DatabaseFixture,
	) {
		use crate::apps::execution::capabilities::services::core::Runtime;
		use aidash_application::ports::blob_store::memory::MemoryBlobStore;
		use aidash_domain::nodes::DeploymentId;

		let db = database.await;
		let tenant = "acp-lost-publication-reply";
		let _scope = db.tenant(tenant).await;
		let mut store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://acp-lost-publication-reply").unwrap(),
		)
		.await
		.unwrap();
		let root = tempfile::tempdir().unwrap();
		let mut cfg = (*store.capabilities.0).clone();
		cfg.storage = root.path().to_owned();
		store.capabilities = Runtime::new(cfg)
			.unwrap()
			.with_blob_store(Arc::new(MemoryBlobStore::default()));
		set_retained_limit(&store, tenant, 1024).await;
		let scope = TenancyScope::tenant(tenant).unwrap();

		for (bytes, published) in [
			(b"published".to_vec(), true),
			(b"abandoned".to_vec(), false),
		] {
			let digest = Digest::from_bytes(Sha256::digest(&bytes).into());
			let digest_str = digest.to_string();
			let size = bytes.len() as u64;
			let generation = crate::apps::execution::repositories::blob_fencing::fresh_generation();
			let publish = async |outside: &mut OutsideTx, reservation: AcpBlobReservation| {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						publish_acp_blob_tx(
							tx,
							tenant,
							"acp_output",
							&format!("job/{digest_str}"),
							&digest_str,
							size as i64,
							reservation,
							Uuid::new_v4(),
							&[],
							&std::collections::BTreeSet::new(),
						)
						.await
					})
					.await
			};
			let (stored, late) = crate::database::test_root(async |outside| {
				let reservation = reserve_and_upload_acp_blob(
					outside,
					&store,
					tenant,
					digest,
					&digest_str,
					size,
					size as i64,
					generation,
					Uuid::new_v4(),
					Box::pin(std::io::Cursor::new(bytes.clone())),
				)
				.await
				.unwrap();
				if published {
					publish(outside, reservation).await.unwrap();
				}
				// The caller saw an error, whether or not the commit happened.
				cleanup_acp_upload(outside, &store, tenant, digest, reservation).await;
				store
					.capabilities
					.reap_transfers(
						outside,
						&store.pool,
						None,
						std::time::Duration::from_secs(10),
					)
					.await
					.unwrap();
				let entry = StoredBlobEntry {
					digest: digest_str.clone(),
					size,
					storage_generation: Some(generation.get()),
				};
				let stored = read_blob_optional(outside, &store, tenant, &entry)
					.await
					.unwrap();
				// A reservation the reaper released can no longer publish.
				let late = (!published).then_some(publish(outside, reservation).await);
				(stored, late)
			})
			.await;
			assert_eq!(stored, published.then_some(bytes));
			assert!(late.is_none_or(|outcome| outcome.is_err()));
		}
	}
}
