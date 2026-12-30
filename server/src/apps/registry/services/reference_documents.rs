//! Reference Documents from finished uploads (#1168 decisions 7, 16, 17).
//!
//! A person sends each original through tus (ADR 0168). Registration only
//! looks the upload up and records where the original is stored; the
//! extraction worker below then extracts it on the Runner, as Reference files
//! and Drive indexing are, so a book never holds the registration request
//! open and nothing is extracted in the browser. Runs of the Agent version
//! start once every document is extracted.
//!
//! No database transaction is open while an original is read or extracted:
//! each upload is looked up in a short transaction of its own, the worker
//! holds its claim by a lease it renews, and a result is stored in a short
//! transaction that still finds the claim.
use crate::{
	Error, Result,
	apps::{
		execution::capabilities::services::extraction,
		registry::models::extraction_records::{self, Claimed},
		uploads::service as uploads,
	},
	authorization::{access::Access, identity::SubjectIdentity},
	database::leased_settlement::{
		self, AttemptFence, AttemptState, CommitOutcome, OutcomeInquirySupport, PreDispatchProof,
		ReconciliationOutcome, ReleaseApplyOutcome, RetentionReason, RevocationDecision,
		SettlementDeadline, SettlementError, SettlementPolicy,
	},
	store::Store,
};
use aidash_application::{
	capabilities::{extraction::OriginalSource, multipart::PATCH_BYTES},
	ports::capabilities::execution_pod::ExecutionPodErrorCode,
	tenancy::TenancyScope,
};
use aidash_domain::{
	capabilities::references::lifecycle::{Readability, readability},
	registry::{
		Bookmark, DocumentOriginal, ReferenceDocument,
		knowledge::extraction::{Attempt, ExtractionDetails, Settlement, settle},
	},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};
use uuid::Uuid;

/// The key of the claim a Reference Document records on the upload it takes.
const CLAIM: &str = "reference_document";

/// The most text one Reference Document keeps. Its text is stored whole in one
/// row of `agent_knowledge_texts` and held whole in API memory while it is
/// stored. PostgreSQL allocates at most 1 GiB at once (`MaxAllocSize`), for
/// the bound parameter, the stored value and each copy made while it is read
/// back, so a value near 1 GiB fails in the database however much memory the
/// API has. A quarter of it keeps every copy clear of that (ADR 0146: a fixed
/// resource, not a setting). A longer text belongs in a Reference file or a
/// Drive file, which keep their text as an object read in parts.
const TEXT_BYTES: u64 = 256 * 1024 * 1024;

/// The largest image a Reference Document keeps. An image is decoded and
/// stored whole, in API memory and in one row of `agent_knowledge_images`.
/// Like a Thread Attachment image decoded for its dimensions (ADR 0168), one
/// larger than one upload part ([`PATCH_BYTES`], whose basis is API memory,
/// #1117) is not read whole in the API.
const IMAGE_BYTES: u64 = PATCH_BYTES as u64;

use aidash_domain::capabilities::extraction::{DOCX, PDF, PPTX, XLSX, visual_document};
const TEXT: &str = "text/plain";

/// How long a worker's claim on an extraction lasts without renewal. It is
/// renewed while the Runner works, so it bounds only how soon a crashed
/// worker's extraction is taken up again.
const LEASE_SECONDS: i64 = 600;
/// How often a held claim is renewed: well inside its lease.
const RENEW: Duration = Duration::from_secs(120);

const SETTLE_POLICY: SettlementPolicy = leased_settlement::DEFAULT_POLICY;

const MAINTENANCE: TenancyScope = TenancyScope::Deployment(
	aidash_application::tenancy::DeploymentScopeReason::CapabilityMaintenance,
);

/// The uploads a set of documents came from, by document index.
#[derive(Debug, Default)]
pub(crate) struct Uploads(Vec<(usize, Uuid, DocumentOriginal)>);

impl Uploads {
	/// Where each uploaded original is stored, by document index.
	pub(crate) fn originals(&self) -> impl Iterator<Item = (usize, DocumentOriginal)> + '_ {
		self.0
			.iter()
			.map(|(index, _, original)| (*index, original.clone()))
	}

	/// Take every upload in the registration's change transaction: its bytes
	/// become a `reference_document` object, which the document's extraction
	/// row names. Returns those objects by document index. An upload another
	/// registration already took for the same original gets an object of its
	/// own for the same bytes.
	pub(crate) async fn take(
		&self,
		store: &Store,
		access: &mut Access,
	) -> Result<BTreeMap<usize, Uuid>> {
		let mut objects = BTreeMap::new();
		for (index, upload, original) in &self.0 {
			let file = uploads::uploaded(access, *upload).await?;
			let object = match &file.claim {
				Some(claim) if claimed(claim).as_ref() == Some(original) => {
					let tenant = access.identity.tenant.clone();
					store
						.capabilities
						.adopt_blob(
							access.tx.as_mut(),
							&tenant,
							"reference_document",
							&original.digest,
							original.size,
						)
						.await?
				}
				Some(_) => return Err(Error::Conflict("UPLOAD_CLAIMED".into())),
				None => {
					uploads::adopt(
						store,
						access,
						*upload,
						"reference_document",
						&json!({ CLAIM: original }),
					)
					.await?
					.0
				}
			};
			objects.insert(*index, object);
		}
		Ok(objects)
	}
}

/// The original a Reference Document's claim names.
fn claimed(claim: &Value) -> Option<DocumentOriginal> {
	serde_json::from_value(claim.get(CLAIM)?.clone()).ok()
}

/// Look up every document sent as an upload. An image is read now, as the
/// image path keeps its bytes; any other document records its type and waits
/// for the extraction worker. Documents sent with their text are left as they
/// are.
pub(crate) async fn resolve(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	identity: &SubjectIdentity,
	documents: &mut [ReferenceDocument],
) -> Result<Uploads> {
	let mut taken = Uploads::default();
	for (index, document) in documents.iter_mut().enumerate() {
		let Some(upload) = document.upload_id.take() else {
			continue;
		};
		if document.original.is_some()
			|| !document.text.is_empty()
			|| document.data_base64.is_some()
			|| document.pages.is_some()
			|| !document.bookmarks.is_empty()
		{
			return Err(Error::Invalid(
				"a Reference Document sent as an upload carries only its name and upload_id".into(),
			));
		}
		let file = Access::scoped(outside, store, identity, async |access| {
			uploads::uploaded(access, upload).await
		})
		.await?;
		let original = match &file.claim {
			None => DocumentOriginal {
				digest: file.digest.clone(),
				size: file.size,
			},
			// A replay of a registration that took this upload reads the
			// original it kept.
			Some(claim) => {
				claimed(claim).ok_or_else(|| Error::Conflict("UPLOAD_CLAIMED".into()))?
			}
		};
		let mut source =
			extraction::BlobSource::new(store, &identity.tenant, &original.digest, original.size);
		let head = source.read_part(outside, 0).await?;
		if let Some(media_type) = aidash_domain::provider::detect_image(&head) {
			// Refused before any more of it is read.
			if original.size > IMAGE_BYTES {
				return Err(image_too_large(document));
			}
			// An image is kept whole, as the image path stores it; the
			// provider's own limits apply when the set is validated.
			let bytes = read_all(outside, &mut source, head, original.size).await?;
			document.media_type = media_type.to_owned();
			document.data_base64 = Some(STANDARD.encode(bytes));
		} else {
			document.media_type = if head.starts_with(b"%PDF-") {
				PDF
			} else if head.starts_with(b"PK\x03\x04") {
				match document
					.name
					.rsplit_once('.')
					.map(|(_, ext)| ext.to_ascii_lowercase())
					.as_deref()
				{
					Some("docx") => DOCX,
					Some("pptx") => PPTX,
					_ => XLSX,
				}
			} else {
				TEXT
			}
			.to_owned();
		}
		taken.0.push((index, upload, original));
	}
	Ok(taken)
}

/// The rest of an original after `head`, read in parts. A text or image is
/// stored whole, so it is held whole here once; the caller bounds its size
/// first.
async fn read_all(
	outside: &mut aidash_application::OutsideTx,
	source: &mut extraction::BlobSource,
	head: Vec<u8>,
	size: u64,
) -> Result<Vec<u8>> {
	let mut bytes = head;
	while (bytes.len() as u64) < size {
		let part = source.read_part(outside, bytes.len() as u64).await?;
		if part.is_empty() {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		bytes.extend_from_slice(&part);
	}
	Ok(bytes)
}

fn image_too_large(document: &ReferenceDocument) -> Error {
	Error::Invalid(format!(
		"REFERENCE_DOCUMENT_TOO_LARGE: {}: an image is decoded and stored whole, so one past {IMAGE_BYTES} bytes (one upload part, which API memory bounds) is not kept as a Reference Document; add it as a Reference file or a Drive file instead",
		document.name
	))
}

/// Why a text past [`TEXT_BYTES`] is not kept.
fn text_too_large() -> Attempt {
	Attempt::Unreadable(format!(
		"REFERENCE_DOCUMENT_TOO_LARGE: its text passes the {TEXT_BYTES} bytes one Reference Document keeps in one database field; add it as a Reference file or a Drive file instead"
	))
}

/// Spawn one claimed extraction on an isolated task root registered with the
/// enclosing [`DrainSupervisor`] when present (or a local one otherwise), so
/// claim loss can abort, join, and drain it explicitly while external parent
/// cancellation still holds the generation fence.
pub(crate) fn spawn_extract(
	store: &Store,
	claimed: &Claimed,
) -> std::result::Result<
	aidash_application::task_group::IsolatedHandle<Attempt>,
	aidash_application::task_group::DrainError,
> {
	let supervisor = aidash_application::task_group::current_drain_supervisor()
		.unwrap_or_else(|| aidash_application::task_group::DrainSupervisor::new(1));
	let (store, claimed) = (store.clone(), claimed.clone());
	crate::database::provider_io::spawn_isolated_root_under(&supervisor, move |outside| {
		Box::pin(async move { extract_in(outside, &store, &claimed).await })
	})
}

/// Extract one claimed original. Only what the document itself causes makes
/// it unreadable; anything else leaves it to be tried again.
pub async fn extract(store: &Store, claimed: &Claimed) -> Attempt {
	// The worker renews its claim while this runs, so the extraction works on a
	// task and a root of its own.
	let (store, claimed) = (store.clone(), claimed.clone());
	let extracted = crate::database::provider_io::try_isolated_root(move |outside| {
		Box::pin(async move { extract_in(outside, &store, &claimed).await })
	})
	.await;
	extracted.unwrap_or_else(|error| unavailable(&Error::Conflict(error.to_string())))
}

async fn extract_in(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	claimed: &Claimed,
) -> Attempt {
	let mut source = extraction::BlobSource::new(
		store,
		&claimed.tenant,
		&claimed.original.digest,
		claimed.original.size,
	);
	if visual_document(&claimed.media_type) {
		let result =
			extraction::extract_text(store, outside, &claimed.tenant, &mut source, TEXT_BYTES)
				.await;
		return match result {
			Ok((extracted, text)) => attempt(extracted, text.bytes),
			Err(Error::Conflict(code)) if code == "EXTRACTION_FAILED" => {
				Attempt::Unreadable("extraction_failed".into())
			}
			Err(Error::Invalid(code)) if code == "TEXT_TOO_LARGE" => text_too_large(),
			Err(Error::NotFound(_)) => Attempt::Unreadable("the original is unavailable".into()),
			Err(error) => unavailable(&error),
		};
	}
	if claimed.original.size > TEXT_BYTES {
		return text_too_large();
	}
	let read = async {
		let head = source.read_part(outside, 0).await?;
		read_all(outside, &mut source, head, claimed.original.size).await
	}
	.await;
	match read {
		Ok(bytes) if readability(&bytes) == Readability::Text => Attempt::Extracted {
			text: String::from_utf8(bytes).unwrap_or_default(),
			details: ExtractionDetails::default(),
		},
		Ok(_) => Attempt::Unreadable("not UTF-8 text".into()),
		Err(error) => unavailable(&error),
	}
}

/// Why an extraction waits, as a fixed code a person and the model may see;
/// the error itself goes to the server log only.
fn unavailable(error: &Error) -> Attempt {
	tracing::warn!(%error, "Reference Document extraction waits");
	let text = error.to_string();
	let code = if matches!(error, Error::Runner(refusal) if refusal.code == ExecutionPodErrorCode::RunnerDiskFull)
	{
		"runner_disk_full"
	} else if text.contains("CAPABILITIES_DISABLED") {
		"capabilities_disabled"
	} else if matches!(error, Error::Runner(_)) {
		// Only its code says what a refusal means; its message is for people.
		"runner_unavailable"
	} else if text.contains("STORAGE_QUOTA") || text.contains("object_storage_full") {
		"storage_full"
	} else {
		"runner_unavailable"
	};
	Attempt::Unavailable(code.into())
}

/// What a finished Runner extraction means for a Reference Document. A PDF
/// without a text layer is kept: its pages are read as images.
fn attempt(
	extracted: aidash_application::capabilities::extraction::Extracted,
	text: Vec<u8>,
) -> Attempt {
	let summary = extracted.summary;
	if !matches!(summary.state.as_str(), "ready" | "non_extractable") {
		return Attempt::Unreadable(summary.state);
	}
	if text.len() as u64 > TEXT_BYTES {
		return text_too_large();
	}
	let text = if extracted.text {
		match String::from_utf8(text) {
			Ok(text) => text,
			Err(_) => return Attempt::Unreadable("text is not UTF-8".into()),
		}
	} else {
		String::new()
	};
	let bookmarks = extracted
		.bookmarks
		.into_iter()
		.filter_map(|bookmark| {
			let page = bookmark.page.filter(|page| {
				*page >= 1 && summary.page_count.is_none_or(|pages| *page <= pages)
			})?;
			Some(Bookmark {
				title: bookmark.title.replace('\0', ""),
				page,
				level: 0,
			})
		})
		.collect();
	Attempt::Extracted {
		text,
		details: ExtractionDetails {
			pages: summary.page_count,
			pages_without_text: summary.pages_without_text,
			skipped_pages: summary.skipped_pages,
			bookmarks,
			bookmarks_omitted: extracted.bookmarks_omitted,
		},
	}
}

enum PreparedSettlement {
	Ready {
		size: i64,
		sha256: String,
		bytes: Vec<u8>,
		details: ExtractionDetails,
	},
	Failed(String),
	Retry(String),
}

fn prepare_settlement(settled: Settlement) -> Result<PreparedSettlement> {
	match settled {
		Settlement::Ready { text, details } => {
			let bytes = text.into_bytes();
			let sha256 = aidash_domain::semantic::indexing::content_digest_bytes(&bytes);
			let size = i64::try_from(bytes.len())
				.map_err(|_| Error::Invalid("REFERENCE_DOCUMENT_TOO_LARGE".into()))?;
			Ok(PreparedSettlement::Ready {
				size,
				sha256,
				bytes,
				details,
			})
		}
		Settlement::Failed(reason) => Ok(PreparedSettlement::Failed(reason)),
		Settlement::Retry(reason) => Ok(PreparedSettlement::Retry(reason)),
	}
}

#[derive(Debug)]
enum RenewAction {
	Continue(Option<chrono::DateTime<chrono::Utc>>),
	StopClaimLost,
	StopError(Error),
}

async fn renew_claim_with<F, Fut>(
	stage: &'static str,
	policy: SettlementPolicy,
	attempt: F,
) -> RenewAction
where
	F: FnMut(SettlementDeadline) -> Fut,
	Fut: Future<Output = Result<Option<chrono::DateTime<chrono::Utc>>>>,
{
	match leased_settlement::retry_settlement(stage, policy, attempt).await {
		Ok(Some(until)) => RenewAction::Continue(Some(until)),
		Ok(None) => RenewAction::StopClaimLost,
		// The extraction goes on without a confirmed renewal. Only another worker's
		// claim ends it, and that is what the next answer tells.
		Err(
			SettlementError::RetryExhausted { error, .. }
			| SettlementError::AmbiguousCommit { error, .. },
		) => {
			tracing::warn!(stage, %error, "Reference Document claim renewal is not confirmed");
			RenewAction::Continue(None)
		}
		Err(error) => RenewAction::StopError(error.into_error()),
	}
}

#[derive(Debug)]
enum StorageOutcome {
	Stored,
	FenceLost,
	/// Transient contention or ambiguous commit reply prevented confirming the
	/// write. Retain the lease without consuming business `waits`.
	DeferredRetainLease {
		error: Error,
		outcome: CommitOutcome,
		reason: RetentionReason,
	},
	/// A non-transient storage failure was recorded as `storage_unavailable`.
	RecordedStorageUnavailable,
}

async fn store_settlement_with<StoreFn, StoreFut, FallbackFn, FallbackFut>(
	dispatch_state: AttemptState,
	policy: SettlementPolicy,
	store_attempt: StoreFn,
	record_unavailable: FallbackFn,
) -> Result<StorageOutcome>
where
	StoreFn: FnMut(SettlementDeadline) -> StoreFut,
	StoreFut: Future<Output = Result<bool>>,
	FallbackFn: FnMut(SettlementDeadline) -> FallbackFut,
	FallbackFut: Future<Output = Result<bool>>,
{
	match leased_settlement::retry_settlement("refdoc_extract_store", policy, store_attempt).await {
		Ok(true) => Ok(StorageOutcome::Stored),
		Ok(false) => Ok(StorageOutcome::FenceLost),
		Err(SettlementError::RetryExhausted {
			error,
			outcome,
			attempts,
		}) => {
			let reason = RetentionReason::from_state_without_revocation(dispatch_state);
			tracing::debug!(
				stage = "refdoc_extract_store",
				attempts,
				commit_outcome = ?outcome,
				retention_reason = reason.as_str(),
				%error,
				"retaining Reference Document lease after transient contention without consuming waits"
			);
			Ok(StorageOutcome::DeferredRetainLease {
				error,
				outcome,
				reason,
			})
		}
		Err(SettlementError::AmbiguousCommit {
			error,
			outcome,
			attempts,
		}) => {
			let reason = RetentionReason::OutcomeUnknownAfterCrash;
			tracing::debug!(
				stage = "refdoc_extract_store",
				attempts,
				commit_outcome = ?outcome,
				retention_reason = reason.as_str(),
				%error,
				"retaining Reference Document lease after ambiguous commit without consuming waits"
			);
			Ok(StorageOutcome::DeferredRetainLease {
				error,
				outcome,
				reason,
			})
		}
		Err(SettlementError::NonRetryable { error, .. }) => {
			// What was extracted could not be stored for a non-transient reason.
			// Count it as a wait so it is retried after backoff rather than
			// looping immediately when the lease lapses.
			tracing::warn!(%error, "a Reference Document extraction could not be stored");
			leased_settlement::retry_settlement(
				"refdoc_extract_storage_unavailable",
				policy,
				record_unavailable,
			)
			.await
			.map_err(SettlementError::into_error)?;
			Ok(StorageOutcome::RecordedStorageUnavailable)
		}
	}
}

/// How long a deferred result waits before it is saved again: at first, and at
/// most. Even the longest is shorter than the wait before a lapsed extraction is
/// taken up again, so a result that can be saved is saved first.
const STORE_PAUSE: Duration = Duration::from_secs(1);
const STORE_PAUSE_MAX: Duration = Duration::from_secs(10);

/// Try to extend `claimed`'s claim by a whole lease.
async fn try_renew(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	claimed: &Claimed,
) -> RenewAction {
	let until = chrono::Utc::now() + chrono::Duration::seconds(LEASE_SECONDS);
	// One attempt runs at a time, and each borrows the root alone.
	let root = tokio::sync::Mutex::new(outside);
	let root = &root;
	renew_claim_with(
		"refdoc_extract_renew",
		SETTLE_POLICY,
		|deadline| async move {
			let mut held = root.lock().await;
			store
				.pool
				.atomic_with(&mut held, &MAINTENANCE, async |tx| {
					extraction_records::renew_with_deadline(tx, &deadline, claimed, until).await
				})
				.await
		},
	)
	.await
}

/// Run `work` on a root of its own. The caller's root refuses all further work
/// once one of its database sessions ended without a confirmed cleanup, while the
/// extraction this worker holds must still be renewed and saved (#2016).
async fn on_new_root<T: Send + 'static>(
	work: impl for<'a> FnOnce(
		&'a mut aidash_application::OutsideTx,
	) -> std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>
	+ Send
	+ 'static,
) -> Result<T> {
	crate::database::provider_io::try_isolated_root(work)
		.await
		.map_err(|error| Error::Conflict(error.to_string()))
}

/// Renew `claimed`'s claim. `false` once the row no longer waits for it.
async fn renew_claim(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	claimed: &mut Claimed,
) -> Result<bool> {
	let action = if outside.is_usable() {
		try_renew(outside, store, claimed).await
	} else {
		let (store, held) = (store.clone(), claimed.clone());
		on_new_root(move |outside| Box::pin(async move { try_renew(outside, &store, &held).await }))
			.await?
	};
	match action {
		RenewAction::Continue(Some(until)) => {
			claimed.claimed_until = until;
			Ok(true)
		}
		RenewAction::Continue(None) => Ok(true),
		RenewAction::StopClaimLost => Ok(false),
		RenewAction::StopError(error) => Err(error),
	}
}

/// Try once to save what the extraction settled to.
async fn save_settlement(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &TenancyScope,
	claimed: &Claimed,
	prepared: &PreparedSettlement,
) -> Result<StorageOutcome> {
	// External extraction returned a result; never release the claim as
	// unexecuted if saving the result hits contention or an ambiguous commit.
	// The save and its fallback run one after the other. Each borrows the root
	// alone.
	let root = tokio::sync::Mutex::new(outside);
	let root = &root;
	store_settlement_with(
		AttemptState::ResponseObtainedReceiptPending,
		SETTLE_POLICY,
		move |deadline| async move {
			let mut held = root.lock().await;
			store
				.pool
				.atomic_with(&mut held, tenant, async |tx| match prepared {
					PreparedSettlement::Ready {
						size,
						sha256,
						bytes,
						details,
					} => {
						extraction_records::ready_with_deadline(
							tx, &deadline, claimed, *size, sha256, bytes, details,
						)
						.await
					}
					PreparedSettlement::Failed(reason) => {
						extraction_records::unfinished_with_deadline(
							tx, &deadline, claimed, reason, false,
						)
						.await
					}
					PreparedSettlement::Retry(reason) => {
						extraction_records::unfinished_with_deadline(
							tx, &deadline, claimed, reason, true,
						)
						.await
					}
				})
				.await
		},
		move |deadline| async move {
			let mut held = root.lock().await;
			store
				.pool
				.atomic_with(&mut held, tenant, async |tx| {
					extraction_records::unfinished_with_deadline(
						tx,
						&deadline,
						claimed,
						"storage_unavailable",
						true,
					)
					.await
				})
				.await
		},
	)
	.await
}

async fn release_claim_with<RevokeFn, RevokeFut, ReleaseFn, ReleaseFut>(
	fence: AttemptFence,
	revocation_key: String,
	dispatch_state: AttemptState,
	policy: SettlementPolicy,
	atomic_revoke: RevokeFn,
	apply_release: ReleaseFn,
) -> Result<ReconciliationOutcome>
where
	RevokeFn: FnMut(SettlementDeadline) -> RevokeFut,
	RevokeFut: Future<Output = Result<RevocationDecision>>,
	ReleaseFn: FnMut(PreDispatchProof, SettlementDeadline) -> ReleaseFut,
	ReleaseFut: Future<Output = Result<ReleaseApplyOutcome>>,
{
	leased_settlement::reconcile_unpaid_release(
		"refdoc_extract_release",
		fence,
		revocation_key,
		dispatch_state,
		OutcomeInquirySupport::Unsupported,
		policy,
		atomic_revoke,
		apply_release,
	)
	.await
}

async fn release_unexecuted_claim(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	claimed: &Claimed,
	dispatch_state: AttemptState,
) {
	let fence = extraction_records::attempt_fence(claimed);
	let revocation_key = extraction_records::revocation_key(claimed);
	let lease = Duration::from_secs(LEASE_SECONDS.unsigned_abs());
	// The revocation and the release run one after the other. Each borrows the
	// root alone.
	let root = tokio::sync::Mutex::new(outside);
	let root = &root;
	let outcome = leased_settlement::reconcile_until_expiry(lease, || {
		release_claim_with(
			fence.clone(),
			revocation_key.clone(),
			dispatch_state,
			SETTLE_POLICY,
			move |deadline| async move {
				let mut held = root.lock().await;
				store
					.pool
					.atomic_with(&mut held, &MAINTENANCE, async |tx| {
						extraction_records::revoke_never_dispatched(tx, &deadline, claimed).await
					})
					.await
			},
			move |proof, deadline| async move {
				let mut held = root.lock().await;
				store
					.pool
					.atomic_with(&mut held, &MAINTENANCE, async |tx| {
						extraction_records::release_fenced(tx, &deadline, claimed, &proof).await
					})
					.await
			},
		)
	})
	.await;
	match outcome {
		Ok(
			ReconciliationOutcome::Released { .. } | ReconciliationOutcome::AlreadyReleased { .. },
		) => {}
		Ok(other) => {
			tracing::warn!(
				agent = %claimed.agent_id,
				version = %claimed.agent_version,
				document_index = claimed.document_index,
				reconciliation = ?other,
				"Reference Document unexecuted claim release did not clear lease immediately"
			);
		}
		Err(error) => {
			tracing::warn!(
				agent = %claimed.agent_id,
				version = %claimed.agent_version,
				document_index = claimed.document_index,
				%error,
				"Reference Document unexecuted claim release failed"
			);
		}
	}
}

/// Claim one waiting extraction, or `None` when nothing waits.
///
/// The claim's ID and row are known before its COMMIT is sent. When the reply is
/// lost, renewing that claim tells whether it took effect: the renewal waits for a
/// COMMIT that is still running, and matches only the same ID. So a slow COMMIT
/// never leaves a claim behind that would lapse as a failed extraction.
async fn claim_next(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<Option<Claimed>> {
	let lease = chrono::Duration::seconds(LEASE_SECONDS);
	loop {
		// Keep an empty poll outside the short settlement deadline. The locked
		// claim checks eligibility again, including after a competing claim.
		let due = store
			.pool
			.read_only_with(outside, &MAINTENANCE, async |tx| {
				extraction_records::has_due_extraction(tx).await
			})
			.await?;
		outside
			.require_disposed("claiming a Reference Document")
			.map_err(aidash_application::Error::from)?;
		if !due {
			return Ok(None);
		}
		let claim_id = uuid::Uuid::now_v7();
		let asked = std::sync::Mutex::new(None::<Claimed>);
		let asked_ref = &asked;
		let next =
			leased_settlement::settle!("refdoc_extract_claim", SETTLE_POLICY, |deadline| async {
				store
					.pool
					.atomic_with(outside, &MAINTENANCE, async |tx| {
						let next =
							extraction_records::claim_with_deadline(tx, &deadline, claim_id, lease)
								.await?;
						*asked_ref
							.lock()
							.unwrap_or_else(std::sync::PoisonError::into_inner) = match &next {
							extraction_records::Next::Claimed(claimed) => Some(claimed.clone()),
							_ => None,
						};
						Ok(next)
					})
					.await
			},);
		match next {
			Ok(extraction_records::Next::Claimed(claimed)) => return Ok(Some(claimed)),
			Ok(extraction_records::Next::Lapsed) => {}
			Ok(extraction_records::Next::None) => return Ok(None),
			Err(SettlementError::AmbiguousCommit { error, .. }) => {
				if !outside.is_usable() {
					return Err(error);
				}
				let asked = asked
					.into_inner()
					.unwrap_or_else(std::sync::PoisonError::into_inner);
				// The count of a lapsed claim is complete by itself.
				let Some(mut claimed) = asked else {
					return Err(error);
				};
				let root = tokio::sync::Mutex::new(&mut *outside);
				let confirmed = confirm_claim(|| async {
					let mut held = root.lock().await;
					let action = try_renew(&mut held, store, &claimed).await;
					match held.require_disposed("confirming a Reference Document claim") {
						Ok(()) => action,
						Err(error) => {
							RenewAction::StopError(aidash_application::Error::from(error).into())
						}
					}
				})
				.await?;
				if let Some(until) = confirmed {
					claimed.claimed_until = until;
					return Ok(Some(claimed));
				}
			}
			Err(error) => return Err(error.into_error()),
		}
	}
}

/// Ask with `renew` until the database says whether a claim took effect, and
/// return its new end if it did.
async fn confirm_claim<Renewed>(
	mut renew: impl FnMut() -> Renewed,
) -> Result<Option<chrono::DateTime<chrono::Utc>>>
where
	Renewed: Future<Output = RenewAction>,
{
	let mut pause = STORE_PAUSE;
	loop {
		// Even the first inquiry follows a failed settlement.
		tokio::time::sleep(pause).await;
		match renew().await {
			RenewAction::Continue(Some(until)) => return Ok(Some(until)),
			RenewAction::StopClaimLost => return Ok(None),
			RenewAction::StopError(error) => return Err(error),
			RenewAction::Continue(None) => {}
		}
		pause = pause.saturating_mul(2).min(STORE_PAUSE_MAX);
	}
}

/// Claim one waiting extraction, run it holding the claim, and store what it
/// settled to. `false` when nothing waits.
pub async fn work_once(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	extract: impl AsyncFnOnce(&Claimed) -> Attempt,
) -> Result<bool> {
	let Some(mut claimed) = claim_next(outside, store).await? else {
		return Ok(false);
	};
	let tenant = match validate_claim_tenant(outside, store, &claimed) {
		Ok(scope) => scope,
		Err(error) => return Err(error),
	};
	let held = claimed.clone();
	// Scope a drain supervisor around the extraction closure so any nested
	// `try_isolated_root` spawned inside it is aborted and drained before
	// returning on claim loss or renewal failure (ADR 0234).
	let child_supervisor = aidash_application::task_group::DrainSupervisor::new(1);
	let mut running = Box::pin(
		aidash_application::task_group::drain::scope_drain_supervisor(
			child_supervisor.clone(),
			extract(&held),
		),
	);
	let attempt = loop {
		match tokio::time::timeout(RENEW, &mut running).await {
			Ok(attempt) => {
				drop(running);
				child_supervisor.abort_and_drain().await;
				break attempt;
			}
			Err(_) => match renew_claim(outside, store, &mut claimed).await {
				Ok(true) => {}
				Ok(false) => {
					// Another worker claimed it, or it was cancelled.
					drop(running);
					child_supervisor.abort_and_drain().await;
					return Ok(true);
				}
				Err(error) => {
					drop(running);
					child_supervisor.abort_and_drain().await;
					return Err(error);
				}
			},
		}
	};
	finish_claimed(outside, store, &mut claimed, &tenant, attempt).await
}

/// Claim one waiting extraction and run [`extract_in`] on an explicit
/// registered child handle so claim loss aborts, joins, and drains the child
/// before returning while external parent cancellation retains the enclosing
/// supervisor's generation fence (ADR 0234).
async fn work_once_extracted(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<bool> {
	let Some(mut claimed) = claim_next(outside, store).await? else {
		return Ok(false);
	};
	let tenant = validate_claim_tenant(outside, store, &claimed)?;
	let outer_supervisor = aidash_application::task_group::current_drain_supervisor();
	let mut handle = match spawn_extract(store, &claimed) {
		Ok(handle) => handle,
		Err(error) => {
			let attempt = unavailable(&Error::Conflict(error.to_string()));
			return finish_claimed(outside, store, &mut claimed, &tenant, attempt).await;
		}
	};
	let attempt = loop {
		match tokio::time::timeout(RENEW, handle.try_wait()).await {
			Ok(Ok(output)) => {
				if output.visibility_stale {
					crate::database::visibility::adopt_stale_child();
				}
				output.apply_refusal_note();
				break output.value;
			}
			Ok(Err(_))
				if outer_supervisor
					.as_ref()
					.is_some_and(aidash_application::task_group::DrainSupervisor::is_draining) =>
			{
				return Err(Error::Conflict("node is draining".into()));
			}
			Ok(Err(cancelled)) => {
				return Err(Error::Internal(format!(
					"reference document extraction cancelled unexpectedly: {cancelled}"
				)));
			}
			Err(_) => match renew_claim(outside, store, &mut claimed).await {
				Ok(true) => {}
				Ok(false) => {
					// Another worker claimed it, or it was cancelled.
					handle.abort_and_join().await;
					return Ok(true);
				}
				Err(error) => {
					handle.abort_and_join().await;
					return Err(error);
				}
			},
		}
	};
	finish_claimed(outside, store, &mut claimed, &tenant, attempt).await
}

fn validate_claim_tenant(
	_outside: &mut aidash_application::OutsideTx,
	store: &Store,
	claimed: &Claimed,
) -> Result<TenancyScope> {
	let dispatch_state = AttemptState::ReservedNeverDispatched;
	// Validate the Tenant scope before dispatching external extraction work so
	// an invalid row can release cleanly with a PreDispatchProof.
	match TenancyScope::tenant(&claimed.tenant) {
		Ok(scope) => Ok(scope),
		Err(error) => {
			let store = store.clone();
			let claimed = claimed.clone();
			tokio::spawn(async move {
				// A spawned task has no owner of its caller's to lend the root from.
				crate::database::run_owner(crate::database::run_root(async |outside| {
					release_unexecuted_claim(outside, &store, &claimed, dispatch_state).await
				}))
				.await;
			});
			Err(error.into())
		}
	}
}

async fn finish_claimed(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	claimed: &mut Claimed,
	tenant: &TenancyScope,
	attempt: Attempt,
) -> Result<bool> {
	let settled = settle(attempt);
	let prepared = match prepare_settlement(settled) {
		Ok(prepared) => prepared,
		Err(error) => {
			tracing::warn!(%error, "a Reference Document extraction could not be stored");
			let claimed_ref = &*claimed;
			let tenant_ref = tenant;
			leased_settlement::settle!(
				"refdoc_extract_storage_unavailable",
				SETTLE_POLICY,
				|deadline| async {
					store
						.pool
						.atomic_with(outside, tenant_ref, async |tx| {
							extraction_records::unfinished_with_deadline(
								tx,
								&deadline,
								claimed_ref,
								"storage_unavailable",
								true,
							)
							.await
						})
						.await
				},
			)
			.map_err(SettlementError::into_error)?;
			return Ok(true);
		}
	};
	// The result is kept, and saving it is tried again, until the row no longer
	// waits for it: only a worker that stopped leaves its claim to lapse as a
	// failed extraction (#2016). The claim is renewed meanwhile, so nobody else
	// repeats an extraction that is only waiting to be saved.
	let prepared = std::sync::Arc::new(prepared);
	let deferred = std::time::Instant::now();
	let mut reported = None::<std::time::Instant>;
	let mut pause = STORE_PAUSE;
	loop {
		let saved = if outside.is_usable() {
			save_settlement(outside, store, tenant, claimed, &prepared).await?
		} else {
			let (store, tenant) = (store.clone(), tenant.clone());
			let (held, prepared) = (claimed.clone(), std::sync::Arc::clone(&prepared));
			on_new_root(move |outside| {
				Box::pin(async move {
					save_settlement(outside, &store, &tenant, &held, &prepared).await
				})
			})
			.await??
		};
		let StorageOutcome::DeferredRetainLease {
			error,
			outcome,
			reason,
		} = saved
		else {
			return Ok(true);
		};
		if reported.is_none_or(|last| last.elapsed() >= Duration::from_secs(60)) {
			reported = Some(std::time::Instant::now());
			tracing::warn!(
				agent = %claimed.agent_id,
				version = %claimed.agent_version,
				document_index = claimed.document_index,
				waited_seconds = deferred.elapsed().as_secs(),
				commit_outcome = ?outcome,
				retention_reason = reason.as_str(),
				%error,
				"a Reference Document extraction waits to be saved"
			);
		}
		tokio::time::sleep(pause).await;
		pause = pause.saturating_mul(2).min(STORE_PAUSE_MAX);
		let ends = claimed.claimed_until - chrono::Utc::now();
		if ends < chrono::Duration::seconds(LEASE_SECONDS / 2)
			&& !renew_claim(outside, store, claimed).await?
		{
			return Ok(true);
		}
	}
}

/// The extraction worker: it shares the capability worker's lifetime and
/// resumes from the stored rows after a restart.
pub(crate) async fn run(
	outside: &mut aidash_application::OutsideTx,
	store: Store,
	mut stopping: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
	const POLL: Duration = Duration::from_secs(2);
	let mut retry = POLL;
	while !*stopping.borrow() {
		let delay = match work_once_extracted(outside, &store).await {
			Ok(worked) => {
				retry = POLL;
				if worked && outside.is_usable() {
					continue;
				}
				POLL
			}
			Err(error) => {
				tracing::warn!(%error, ?retry, "Reference Document extraction will retry");
				let delay = retry;
				retry = retry.saturating_mul(2).min(STORE_PAUSE_MAX);
				delay
			}
		};
		// A poisoned root returns to the supervisor only after the retry pause.
		let stopped = tokio::time::timeout(delay, stopping.wait_for(|stop| *stop))
			.await
			.is_ok();
		outside
			.require_disposed("the next pass")
			.map_err(aidash_application::Error::from)?;
		if stopped {
			break;
		}
	}
	Ok(())
}

#[cfg(test)]
#[path = "reference_documents/tests.rs"]
mod tests;

#[cfg(test)]
mod claim_tests {
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use crate::database::test_root;
	use crate::egress_tests::statements::recorded;
	use rstest::rstest;

	async fn store(database: &DatabaseFixture) -> Store {
		Store::from_pool(
			database.connection.clone().into_postgres().unwrap(),
			aidash_domain::nodes::DeploymentId::parse("aidash://extractions").unwrap(),
		)
		.await
		.unwrap()
	}

	#[rstest]
	#[tokio::test]
	async fn empty_extraction_queue_takes_no_write_locks(#[future] database: DatabaseFixture) {
		let database = database.await;
		let store = store(&database).await;
		let (worked, statements) = test_root(async |outside| {
			recorded(work_once(outside, &store, async |_| panic!("empty queue"))).await
		})
		.await;
		assert!(!worked.unwrap());
		let reads = statements
			.iter()
			.filter(|sql| sql.contains("agent_knowledge_extractions"))
			.count();
		assert_eq!(reads, 1, "{statements:#?}");
		assert!(
			statements.iter().any(|sql| sql.contains("READ ONLY")),
			"{statements:#?}"
		);
	}

	#[rstest]
	#[tokio::test]
	async fn unconfirmed_extraction_cleanup_delays_restart_and_retires_the_root(
		#[future] database: DatabaseFixture,
	) {
		let database = database.await;
		let store = store(&database).await;
		let (_stop, stopping) = tokio::sync::watch::channel(false);
		tokio::time::pause();
		test_root(async |outside| {
			outside
				.exclusive_disposing("lost rollback", async || ((), false))
				.await;
			let started = tokio::time::Instant::now();
			run(outside, store, stopping).await.unwrap_err();
			assert!(!outside.is_usable());
			assert!(
				(Duration::from_secs(2)..=Duration::from_secs(10)).contains(&started.elapsed())
			);
		})
		.await;
	}

	#[rstest]
	#[tokio::test]
	async fn a_result_is_saved_after_the_root_was_retired(#[future] database: DatabaseFixture) {
		let database = database.await;
		let store = store(&database).await;
		// No row waits for this claim, which only the database can say.
		let mut claimed = Claimed {
			tenant: "acme".into(),
			agent_id: "reader".into(),
			agent_version: "1.0.0".into(),
			document_index: 0,
			original: DocumentOriginal {
				digest: "a".repeat(64),
				size: 12,
			},
			media_type: TEXT.into(),
			waits: 0,
			claim_id: Uuid::now_v7(),
			claimed_until: chrono::Utc::now(),
		};
		let tenant = TenancyScope::tenant("acme").unwrap();
		test_root(async |outside| {
			outside
				.exclusive_disposing("lost rollback", async || ((), false))
				.await;
			assert!(!outside.is_usable());
			assert!(!renew_claim(outside, &store, &mut claimed).await.unwrap());
			let extracted = Attempt::Extracted {
				text: "one".into(),
				details: ExtractionDetails::default(),
			};
			let settled = tokio::time::timeout(
				Duration::from_secs(30),
				finish_claimed(outside, &store, &mut claimed, &tenant, extracted),
			)
			.await
			.expect("the save must reach the database on a new root");
			assert!(settled.unwrap());
		})
		.await;
	}
}
