//! Resumable uploads (tus 1.0, ADR 0168) over Tenant blobs.
//!
//! Each PATCH body is stored as its own Tenant blob and named by a part row,
//! so an upload resumes on any API replica and its received bytes count
//! against Tenant storage until it is removed. When the last byte arrives the
//! parts are copied, block by block, into one object whose SHA-256 must match
//! the digest the upload was created with; the parts are then dropped. That
//! copy runs outside the request, as a multi-gigabyte file can take longer
//! than the HTTP request limit: the request waits for it a short while and
//! otherwise answers `UPLOAD_ASSEMBLING`. A consumer takes the assembled
//! upload by naming it, under its own authority.
use super::repository::{self as db, PARTS, Row, UPLOADS, col};
use crate::apps::execution::repositories::{
	capability_objects::{
		self,
		transfer::{self, Reservation, Stored},
	},
	stored_files::StoredBlob,
};
use crate::{Error, Result, authorization::access::Access, store::Store};
use aidash_application::tenancy::TenancyScope;
use aidash_application::{
	OutsideTx,
	capabilities::multipart::{self, AppendRefusal, Metadata, Span},
	ports::{
		blob_store::{FencedBlobs as _, StorageGeneration},
		uploads::{UploadBytes, UploadedFile},
	},
};
use chrono::{DateTime, Duration, Utc};
use reinhardt::query::{Expr, ExprTrait};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::time::Instant;
use uuid::Uuid;

/// The bytes copied at once while assembling. It bounds assembly memory,
/// whatever the size of the file.
const COPY_BYTES: u64 = 1024 * 1024;

/// What the protocol reports about an upload.
#[derive(Clone, Debug)]
pub(crate) struct Upload {
	pub id: Uuid,
	pub length: u64,
	pub received: u64,
	pub expires_at: DateTime<Utc>,
	/// Whether the bytes are assembled and verified.
	pub assembled: bool,
}

impl From<&Row> for Upload {
	fn from(row: &Row) -> Self {
		Self {
			id: row.id,
			length: row.length as u64,
			received: row.received as u64,
			expires_at: row.expires_at,
			// A taken upload no longer names its blob, but it was assembled.
			assembled: row.digest.is_some() || row.claim.is_some(),
		}
	}
}

/// When an upload untouched from now on is removed. A setting too large for
/// a timestamp keeps it for as long as one can say.
fn expiry(seconds: u64) -> DateTime<Utc> {
	i64::try_from(seconds)
		.ok()
		.and_then(Duration::try_seconds)
		.and_then(|kept| Utc::now().checked_add_signed(kept))
		.unwrap_or(DateTime::<Utc>::MAX_UTC)
}

fn unavailable() -> Error {
	Error::NotFound("upload unavailable".into())
}

/// The person's upload, locked until the caller's transaction ends. One that
/// expired is as gone as one that never existed: the maintenance sweep removes
/// it shortly. An upload another request or its assembly holds is not waited
/// for, as assembling a large file outlasts any request: it answers
/// `UPLOAD_BUSY`, and the client asks again.
async fn load(access: &mut Access, id: Uuid) -> Result<Row> {
	let row = lock_current(access, id).await?;
	if db::transferring(access.tx.as_mut(), &access.identity.tenant, id).await? {
		return Err(transfer::busy());
	}
	Ok(row)
}

async fn lock_current(access: &mut Access, id: Uuid) -> Result<Row> {
	let tenant = access.identity.tenant.clone();
	let owner = access.identity.subject.clone();
	let row = match db::locked(access.tx.as_mut(), &tenant, &owner, id).await? {
		Some(row) => row,
		None => {
			return Err(
				match db::peek(access.tx.as_mut(), &tenant, Some(&owner), id).await? {
					Some(row) if row.expires_at > Utc::now() => transfer::busy(),
					_ => unavailable(),
				},
			);
		}
	};
	if row.expires_at <= Utc::now() {
		return Err(unavailable());
	}
	Ok(row)
}

/// The person's upload as it is now, without locking it, so that reading it
/// never waits behind an assembly.
async fn current(access: &mut Access, id: Uuid) -> Result<Row> {
	let tenant = access.identity.tenant.clone();
	let owner = access.identity.subject.clone();
	let row = db::peek(access.tx.as_mut(), &tenant, Some(&owner), id)
		.await?
		.ok_or_else(unavailable)?;
	if row.expires_at <= Utc::now() {
		return Err(unavailable());
	}
	Ok(row)
}

/// Starts an upload of `length` bytes. Tenant storage is checked for each part
/// as it arrives, where identical content already stored counts once; a check
/// of the declared length here could not know that.
pub(crate) async fn create(
	access: &mut Access,
	length: u64,
	metadata: Metadata,
	expiry_seconds: u64,
) -> Result<Upload> {
	let tenant = access.identity.tenant.clone();
	let id = Uuid::new_v4();
	let now = Utc::now();
	let expires_at = expiry(expiry_seconds);
	db::insert(
		access.tx.as_mut(),
		UPLOADS,
		[
			"id",
			"tenant",
			"owner",
			"length",
			"received",
			"filename",
			"media_type",
			"sha256",
			"created_at",
			"expires_at",
		],
		[
			id.into(),
			tenant.into(),
			access.identity.subject.clone().into(),
			(length as i64).into(),
			0_i64.into(),
			metadata.filename.into(),
			metadata.media_type.into(),
			metadata.sha256.into(),
			now.into(),
			expires_at.into(),
		],
	)
	.await?;
	Ok(Upload {
		id,
		length,
		received: 0,
		expires_at,
		assembled: false,
	})
}

/// What the protocol reports about the person's upload. It never waits for
/// the upload's assembly.
pub(crate) async fn status(access: &mut Access, id: Uuid) -> Result<Upload> {
	Ok(Upload::from(&current(access, id).await?))
}

pub(super) struct PartPlan {
	row: Row,
	body: bytes::Bytes,
	end: u64,
	hold: Reservation,
}

/// Admit one offset and reserve its computed digest. An empty PATCH is
/// also the tus status/restart operation and never needs a reservation.
pub(super) async fn begin_append(
	store: &Store,
	access: &mut Access,
	id: Uuid,
	offset: u64,
	body: bytes::Bytes,
) -> Result<(Upload, Option<PartPlan>)> {
	if body.len() > multipart::PATCH_BYTES {
		return Err(Error::Invalid("UPLOAD_PART_LIMIT".into()));
	}
	let hash = capability_objects::digest(&body);
	let row = load(access, id).await?;
	let end = multipart::append(row.received as u64, row.length as u64, offset, body.len())
		.map_err(|refusal| match refusal {
			AppendRefusal::OffsetMismatch { expected } => {
				Error::Conflict(format!("UPLOAD_OFFSET_MISMATCH: expected {expected}"))
			}
			AppendRefusal::PastLength { length } => {
				Error::Invalid(format!("UPLOAD_PAST_LENGTH: the upload is {length} bytes"))
			}
		})?;
	let upload = Upload::from(&row);
	if body.is_empty() {
		return Ok((upload, None));
	}
	let mut hold = store
		.capabilities
		.reserve_tus(
			access.tx.native_mut(),
			&access.identity.tenant,
			id,
			body.len() as i64,
			false,
		)
		.await?;
	hold.bind(access.tx.native_mut(), &hash).await?;
	Ok((
		upload,
		Some(PartPlan {
			row,
			body,
			end,
			hold,
		}),
	))
}

impl PartPlan {
	pub(super) fn committed(self) {
		self.hold.committed();
	}

	/// Only the issuer's authority lease spans this I/O. No upload,
	/// catalogue or quota lock and no pending publication cross it.
	pub(super) async fn transfer(
		&self,
		store: &Store,
		access: &mut Access,
	) -> Result<(Stored, std::time::Duration)> {
		if current(access, self.row.id).await? != self.row {
			return Err(transfer::busy());
		}
		store
			.capabilities
			.check_part_volume(self.body.len() as i64)
			.await?;
		self.hold.require_live(access.tx.as_mut()).await?;
		// The bounded HTTP body is already immutable. A retry after process
		// loss uses the previous offset until the part reference commits.
		let started = Instant::now();
		let stored = self
			.hold
			.put_held(Box::pin(std::io::Cursor::new(self.body.clone())))
			.await?;
		Ok((stored, started.elapsed()))
	}

	pub(super) async fn publish(
		&self,
		access: &mut Access,
		stored: Stored,
		expiry_seconds: u64,
	) -> Result<(Upload, Instant)> {
		let row = lock_current(access, self.row.id).await?;
		let locked = Instant::now();
		if row != self.row {
			return Err(transfer::busy());
		}
		let tenant = access.identity.tenant.clone();
		let hash = self.hold.publish(access.tx.native_mut(), stored, 0).await?;
		db::insert(
			access.tx.as_mut(),
			PARTS,
			["id", "tenant", "upload_id", "offset", "size", "digest"],
			[
				Uuid::new_v4().into(),
				tenant.clone().into(),
				row.id.into(),
				row.received.into(),
				(self.body.len() as i64).into(),
				hash.into(),
			],
		)
		.await?;
		let expires_at = expiry(expiry_seconds);
		db::update(
			access.tx.as_mut(),
			&tenant,
			row.id,
			[
				("received", Expr::value(self.end as i64).into()),
				("expires_at", Expr::value(expires_at).into()),
			],
		)
		.await?;
		Ok((
			Upload {
				received: self.end,
				expires_at,
				..Upload::from(&row)
			},
			locked,
		))
	}
}

/// Removes an upload and its parts (tus termination). Their blobs are
/// collected once nothing else names them.
pub(crate) async fn terminate(access: &mut Access, id: Uuid) -> Result<()> {
	load(access, id).await?;
	let tenant = access.identity.tenant.clone();
	db::delete(
		access.tx.as_mut(),
		UPLOADS,
		&tenant,
		col("id").eq(Expr::value(id)),
	)
	.await
}

struct PartCopy<'a> {
	store: &'a Store,
	outside: &'a mut OutsideTx,
	file: &'a mut transfer::UploadSpool,
	hash: Sha256,
	remaining: u64,
}

/// One stored part and the digest its bytes must have.
struct StoredPart {
	blob: StoredBlob,
	digest: String,
}

#[async_trait::async_trait]
impl multipart::Assembly for PartCopy<'_> {
	type Part = StoredPart;

	async fn copy(&mut self, mut part: StoredPart) -> aidash_application::Result<u64> {
		let unavailable = || aidash_application::Error::Conflict("UPLOAD_PART_UNAVAILABLE".into());
		let size = part.blob.size();
		let mut part_hash = Sha256::new();
		let mut copied = 0_u64;
		while copied < size {
			let bytes = part
				.blob
				.read_from(self.store, self.outside, copied, COPY_BYTES)
				.await?
				.filter(|bytes| !bytes.is_empty())
				.ok_or_else(unavailable)?;
			part_hash.update(&bytes);
			self.remaining = self
				.remaining
				.checked_sub(bytes.len() as u64)
				.ok_or_else(unavailable)?;
			self.file.write_all(&bytes).await?;
			self.hash.update(&bytes);
			copied += bytes.len() as u64;
		}
		if format!("{:x}", part_hash.finalize()) != part.digest {
			return Err(unavailable());
		}
		Ok(copied)
	}
}

/// How one assembly attempt ended.
enum Step {
	/// The upload is assembled and verified.
	Verified(Row),
	/// The bytes do not have the digest the upload was created with. The
	/// upload is removed: sending the same parts again cannot fix it.
	DigestMismatch,
	/// Another assembly holds the upload or the Tenant's turn; try again.
	Busy,
	/// The upload is gone or expired.
	Gone,
}

/// Bound concurrent local spools and reads. Copying does not pin a connection.
static ASSEMBLIES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
/// How long an assembly waiting its turn sleeps before it asks again.
const TURN: std::time::Duration = std::time::Duration::from_secs(2);
/// How long a request waits for an assembly it started before it answers
/// `UPLOAD_ASSEMBLING`. The assembly goes on without the request: a large
/// file can take longer than the HTTP request limit.
const WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// What an assembly task ended with, shared with every request waiting on it.
type Outcome = std::sync::Arc<std::result::Result<Step, Refusal>>;
type Waiting = tokio::sync::watch::Receiver<Option<Outcome>>;

/// The assembly task running on this replica for each upload. A second
/// request for the same upload waits on that task instead of starting one.
static TASKS: std::sync::Mutex<std::collections::BTreeMap<Uuid, (String, Waiting)>> =
	std::sync::Mutex::new(std::collections::BTreeMap::new());
/// The most assembly tasks one replica keeps, running or waiting their turn.
/// A request past it is answered `UPLOAD_ASSEMBLING` and asks again, rather
/// than adding a task; [`ASSEMBLIES`] bounds how many copy at once.
const TASK_LIMIT: usize = 64;
/// The most of those tasks one Tenant holds. A Tenant's assemblies run one at
/// a time, so more would only wait; without this cap one Tenant's waiting
/// tasks could fill [`TASK_LIMIT`] and refuse every other Tenant.
const TENANT_TASK_LIMIT: usize = 4;

fn tasks() -> std::sync::MutexGuard<'static, std::collections::BTreeMap<Uuid, (String, Waiting)>> {
	TASKS
		.lock()
		.unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Removes a task's entry when it ends, however it ends.
struct Registered(Uuid);

impl Drop for Registered {
	fn drop(&mut self) {
		tasks().remove(&self.0);
	}
}

/// The assembly task of `id`: the one already running here, or a new one.
fn start(store: &Store, tenant: &str, id: Uuid) -> Result<Waiting> {
	let mut running = tasks();
	if let Some((_, waiting)) = running.get(&id) {
		return Ok(waiting.clone());
	}
	let held = running
		.values()
		.filter(|(owner, _)| owner == tenant)
		.count();
	if held >= TENANT_TASK_LIMIT || running.len() >= TASK_LIMIT {
		return Err(assembling());
	}
	let (done, waiting) = tokio::sync::watch::channel(None);
	running.insert(id, (tenant.to_owned(), waiting.clone()));
	drop(running);
	// Owned by the task's closure from here, so a task that is refused or
	// aborted before it starts leaves no entry behind for later requests.
	let registered = Registered(id);
	let store = store.clone();
	let tenant = tenant.to_owned();
	let _ = crate::database::provider_io::spawn_detached_root_under(
		store.run_drains.service_slot("upload_assembly"),
		move |outside| {
			Box::pin(async move {
				let _registered = registered;
				let outcome = assemble_until_done(outside, store, tenant, id)
					.await
					.map_err(|error| {
						tracing::warn!(%id, %error, "an upload's assembly will be tried again");
						Refusal::from(&error)
					});
				let _ = done.send(Some(std::sync::Arc::new(outcome)));
			})
		},
	);
	Ok(waiting)
}

/// An assembly's refusal, kept so every request waiting on it can answer it.
#[derive(Debug)]
enum Refusal {
	Conflict(String),
	Invalid(String),
	Unprocessable(String),
	NotFound(String),
	Other(String),
}

impl From<&Error> for Refusal {
	fn from(error: &Error) -> Self {
		match error {
			Error::Conflict(message) => Self::Conflict(message.clone()),
			Error::Invalid(message) => Self::Invalid(message.clone()),
			Error::Unprocessable(message) => Self::Unprocessable(message.clone()),
			Error::NotFound(message) => Self::NotFound(message.clone()),
			other => Self::Other(other.to_string()),
		}
	}
}

impl Refusal {
	fn error(&self) -> Error {
		match self {
			Self::Conflict(message) => Error::Conflict(message.clone()),
			Self::Invalid(message) => Error::Invalid(message.clone()),
			Self::Unprocessable(message) => Error::Unprocessable(message.clone()),
			Self::NotFound(message) => Error::NotFound(message.clone()),
			Self::Other(message) => Error::Internal(message.clone()),
		}
	}
}

/// Only distinct digests whose last owner is this upload count as credit.
async fn credit(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	id: Uuid,
) -> Result<i64> {
	db::freed_by_parts(tx.as_mut(), tenant, id)
		.await?
		.into_iter()
		.map(|part| (part.digest, part.size))
		.collect::<std::collections::BTreeMap<_, _>>()
		.values()
		.try_fold(0_i64, |sum, size| {
			sum.checked_add(*size)
				.ok_or_else(|| Error::Conflict("STORAGE_QUOTA".into()))
		})
}

/// Serialize each short decision with Tenant deletion on the upload
/// database. No user credentials are delegated to the maintenance task.
async fn with_assembly_transaction<T>(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	work: impl for<'t> AsyncFnOnce(&'t mut crate::database::native::Transaction) -> Result<T>,
) -> Result<T> {
	store
		.pool
		.scoped_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
			crate::apps::identity::models::AuthorizationBundle::lock_snapshot(
				tx.as_mut(),
				tenant,
				false,
			)
			.await?;
			work(tx).await
		})
		.await
}

use aidash_domain::uploads::{Action, Assembly};
fn assembly(row: &Row) -> Assembly {
	Assembly::observe(
		row.received == row.length,
		row.digest.is_some() || row.claim.is_some(),
		row.expires_at,
		Utc::now(),
	)
}
/// A fully received upload is durable work, independent of the request.
/// Admission leaves its original parts in place across a replica failure.
async fn assemble_once(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	id: Uuid,
) -> Result<Step> {
	#[allow(clippy::large_enum_variant)]
	enum Admission {
		Done(Step),
		Reserved {
			row: Row,
			parts: Vec<db::Part>,
			hold: Reservation,
		},
	}
	let (row, parts, mut hold) =
		match with_assembly_transaction(outside, store, tenant, async |tx| {
			if !db::assembly_turn(tx.as_mut(), tenant).await? {
				return Ok(Admission::Done(Step::Busy));
			}
			let Some(row) = db::assembling(tx.as_mut(), tenant, id).await? else {
				let exists = db::peek(tx.as_mut(), tenant, None, id).await?;
				return Ok(Admission::Done(match exists {
					Some(row) if row.expires_at > Utc::now() => Step::Busy,
					_ => Step::Gone,
				}));
			};
			let state = assembly(&row);
			match state {
				Assembly::Expired => return Ok(Admission::Done(Step::Gone)),
				Assembly::Verified => return Ok(Admission::Done(Step::Verified(row))),
				Assembly::Receiving => return Err(Error::Conflict("UPLOAD_INCOMPLETE".into())),
				Assembly::Ready => {}
			}
			if state.resume(db::transferring(tx.as_mut(), tenant, id).await?) != Action::Copy {
				return Ok(Admission::Done(Step::Busy));
			}
			let parts = db::parts(tx.as_mut(), tenant, id).await?;
			let additional = if db::blob_exists(tx.as_mut(), tenant, &row.sha256).await? {
				0
			} else {
				(row.length - credit(tx, tenant, id).await?).max(0)
			};
			store
				.capabilities
				.check_assembly_quota(tx, tenant, additional)
				.await?;
			let hold = store
				.capabilities
				.reserve_tus(tx, tenant, id, row.length, true)
				.await?;
			Ok(Admission::Reserved { row, parts, hold })
		})
		.await?
		{
			Admission::Done(step) => return Ok(step),
			Admission::Reserved { row, parts, hold } => (row, parts, hold),
		};

	let started = Instant::now();
	let spool = hold
		.during(copy_parts(store, outside, tenant, &row, &parts))
		.await?;
	let copy = started.elapsed();
	let (stored, transport) = if let Some(mut file) = spool {
		let sha256 = row.sha256.clone();
		with_assembly_transaction(outside, store, tenant, async |tx| {
			hold.bind(tx, &sha256).await
		})
		.await?;
		let started = Instant::now();
		let stored = hold
			.during(async {
				file.sync_all().await?;
				file.rewind().await?;
				hold.put(outside, Box::pin(file)).await
			})
			.await?;
		(Some(stored), started.elapsed())
	} else {
		(None, std::time::Duration::ZERO)
	};
	let publication = Instant::now();
	let mut locked = publication;
	let step = with_assembly_transaction(outside, store, tenant, async |tx| {
		let Some(current) = db::assembling(tx.as_mut(), tenant, id).await? else {
			return Ok(Step::Busy);
		};
		locked = Instant::now();
		let state = assembly(&current);
		if state == Assembly::Expired {
			return Ok(Step::Gone);
		}
		if state.copied(current == row && db::parts(tx.as_mut(), tenant, id).await? == parts)
			!= Action::Publish
		{
			return Err(transfer::busy());
		}
		if let Some(stored) = stored {
			// Recalculate credit under the quota lock. Another owner may have
			// appeared while copying. A repeated digest frees space just once.
			capability_objects::lock_tenant_quota(tx, tenant).await?;
			let freed = credit(tx, tenant, id).await?;
			let digest = hold.publish(tx, stored, freed).await?;
			db::update(
				tx.as_mut(),
				tenant,
				id,
				[("digest", Expr::value(digest.clone()).into())],
			)
			.await?;
			db::delete(
				tx.as_mut(),
				PARTS,
				tenant,
				col("upload_id").eq(Expr::value(id)),
			)
			.await?;
			Ok(Step::Verified(Row {
				digest: Some(digest),
				..row.clone()
			}))
		} else {
			// Only a verified mismatch of this exact source can destroy parts.
			// A failed put, corrupt part or expired attempt must leave them intact.
			hold.reject_mismatch(tx).await?;
			db::delete(tx.as_mut(), UPLOADS, tenant, col("id").eq(Expr::value(id))).await?;
			Ok(Step::DigestMismatch)
		}
	})
	.await?;
	// Only a commit that consumed the reservation ends it. An upload that was
	// locked or expired publishes nothing, so its reservation, which holds the
	// Tenant's assembly turn, is released as the hold drops.
	if matches!(step, Step::Verified(_) | Step::DigestMismatch) {
		hold.committed();
	}
	tracing::debug!(
		%id, ?copy, ?transport, publication = ?publication.elapsed(),
		row_held = ?locked.elapsed(), "upload assembly committed"
	);
	Ok(step)
}

async fn copy_parts(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: &str,
	row: &Row,
	parts: &[db::Part],
) -> Result<Option<transfer::UploadSpool>> {
	let mut file = store
		.capabilities
		.upload_spool(
			tenant,
			row.length as u64,
			"tus_assembly",
			transfer::SpoolWait::Wait,
		)
		.await?;
	let mut copy = PartCopy {
		store,
		outside,
		file: &mut file,
		hash: Sha256::new(),
		remaining: row.length as u64,
	};
	multipart::assemble(
		&mut copy,
		parts
			.iter()
			.map(|part| {
				(
					Span {
						offset: part.offset as u64,
						size: part.size as u64,
					},
					StoredPart {
						blob: StoredBlob::new(tenant, &part.digest, part.size as u64),
						digest: part.digest.clone(),
					},
				)
			})
			.collect(),
	)
	.await?;
	if copy.remaining != 0 {
		return Err(Error::Conflict("UPLOAD_PART_UNAVAILABLE".into()));
	}
	let hash = format!("{:x}", copy.hash.finalize());
	if hash != row.sha256 {
		return Ok(None);
	}
	Ok(Some(file))
}

/// Assembles an upload until it is assembled, removed or refused, taking a
/// turn when another assembly holds it or its Tenant.
async fn assemble_until_done(
	outside: &mut aidash_application::OutsideTx,
	store: Store,
	tenant: String,
	id: Uuid,
) -> Result<Step> {
	loop {
		let step = {
			let _permit = ASSEMBLIES
				.acquire()
				.await
				.map_err(|_| Error::Conflict("UPLOAD_ASSEMBLING".into()))?;
			assemble_once(outside, &store, &tenant, id).await?
		};
		match step {
			Step::Busy => tokio::time::sleep(TURN).await,
			done => return Ok(done),
		}
	}
}

/// Starts assembling a fully received upload outside the request, so the
/// HTTP request limit never interrupts it, and waits a short while for it.
/// The caller has checked that the upload is the person's own. A request that
/// stops waiting is answered with `UPLOAD_ASSEMBLING` and asks again; the
/// assembly goes on, and the next request waits on the same task.
pub(crate) async fn assemble(store: &Store, tenant: &str, id: Uuid) -> Result<Upload> {
	let mut waiting = start(store, tenant, id)?;
	let outcome = tokio::time::timeout(WAIT, async {
		loop {
			if let Some(outcome) = waiting.borrow().clone() {
				return Some(outcome);
			}
			if waiting.changed().await.is_err() {
				return waiting.borrow().clone();
			}
		}
	})
	.await;
	let outcome = match outcome {
		Err(_) => return Err(assembling()),
		// The task stopped without a result; the next request starts another.
		Ok(None) => return Err(assembling()),
		Ok(Some(outcome)) => outcome,
	};
	match outcome.as_ref() {
		Ok(Step::Verified(row)) => Ok(Upload::from(row)),
		Ok(Step::DigestMismatch) => Err(Error::Unprocessable(
			"UPLOAD_DIGEST_MISMATCH: the received bytes do not have the sha256 the upload was \
			 created with; start the upload again"
				.into(),
		)),
		Ok(Step::Busy) => Err(assembling()),
		Ok(Step::Gone) => Err(unavailable()),
		Err(refusal) => Err(refusal.error()),
	}
}

fn assembling() -> Error {
	Error::Conflict(
		"UPLOAD_ASSEMBLING: every byte arrived and the upload is being assembled; ask again shortly"
			.into(),
	)
}

/// Starts the assembly of a received upload that no assembly on this replica
/// is running, for the maintenance sweep: the replica that received its last
/// byte may have stopped. Its result is the upload's own state.
pub(crate) fn resume(store: &Store, tenant: String, id: Uuid) {
	if let Err(error) = start(store, &tenant, id) {
		tracing::debug!(%id, %error, "an upload's assembly waits for the next sweep");
	}
}

/// The person's assembled upload metadata, locked until the caller's
/// transaction ends, without reading BlobStore bytes.
pub(crate) async fn uploaded(access: &mut Access, id: Uuid) -> Result<UploadedFile> {
	let row = load(access, id).await?;
	let claim = row
		.claim
		.as_deref()
		.map(serde_json::from_str::<Value>)
		.transpose()?;
	if claim.is_some() {
		// A taken upload answers a replay from its claim; its bytes now
		// belong to what took them.
		return Ok(UploadedFile {
			id: row.id,
			filename: row.filename,
			media_type: row.media_type,
			size: row.length as u64,
			digest: String::new(),
			claim,
		});
	}
	let Some(digest) = row.digest.clone() else {
		return Err(if row.received == row.length {
			assembling()
		} else {
			Error::Conflict("UPLOAD_INCOMPLETE".into())
		});
	};
	Ok(UploadedFile {
		id: row.id,
		filename: row.filename,
		media_type: row.media_type,
		size: row.length as u64,
		digest,
		claim,
	})
}

/// A finished upload's bytes, read between the transactions that take it.
pub(crate) struct Bytes<'a> {
	store: &'a Store,
	outside: &'a mut OutsideTx,
	blob: StoredBlob,
}

impl<'a> Bytes<'a> {
	pub(crate) fn new(
		store: &'a Store,
		outside: &'a mut OutsideTx,
		tenant: &str,
		file: &UploadedFile,
	) -> Self {
		Self {
			store,
			outside,
			blob: StoredBlob::new(tenant, &file.digest, file.size),
		}
	}
}

#[async_trait::async_trait]
impl UploadBytes for Bytes<'_> {
	async fn read(&mut self, offset: u64, limit: u64) -> aidash_application::Result<Vec<u8>> {
		self.blob
			.read_from(self.store, self.outside, offset, limit)
			.await?
			.ok_or_else(|| aidash_application::Error::NotFound("upload unavailable".into()))
	}
}

/// Re-lock the same unexpired upload for publication after private PNG
/// decoding. A competing claim supersedes the calculation. No second blob
/// fetch is needed because the assembled bytes are content-addressed.
pub(crate) async fn recheck_attachment(
	access: &mut Access,
	file: &UploadedFile,
) -> Result<Option<Value>> {
	let row = load(access, file.id).await?;
	if let Some(claim) = row.claim {
		return Ok(Some(serde_json::from_str(&claim)?));
	}
	if row.digest.as_deref() != Some(file.digest.as_str())
		|| row.sha256 != file.digest
		|| row.received != row.length
		|| row.length as u64 != file.size
		|| row.media_type != file.media_type
		|| row.filename != file.filename
	{
		return Err(Error::Conflict("attachment upload changed".into()));
	}
	Ok(None)
}

/// Records that a consumer took the upload. A second consumer is refused.
/// The row stops naming its blob, so the blob lives exactly as long as what
/// took it does; the row stays until it expires to answer replays.
pub(crate) async fn claim(access: &mut Access, id: Uuid, claim: &Value) -> Result<()> {
	let row = load(access, id).await?;
	if row.digest.is_none() {
		return Err(Error::Conflict("UPLOAD_INCOMPLETE".into()));
	}
	if row.claim.is_some() {
		return Err(Error::Conflict("UPLOAD_CLAIMED".into()));
	}
	let tenant = access.identity.tenant.clone();
	db::update(
		access.tx.as_mut(),
		&tenant,
		id,
		[
			("claim", Expr::value(claim.to_string()).into()),
			("digest", Expr::value(Option::<String>::None).into()),
		],
	)
	.await
}

/// Takes the upload's bytes as a new object of `kind` and records the claim,
/// in the caller's transaction. Returns the object id and digest.
pub(crate) async fn adopt(
	store: &Store,
	access: &mut Access,
	id: Uuid,
	kind: &str,
	claim_value: &Value,
) -> Result<(Uuid, String)> {
	let row = load(access, id).await?;
	if row.claim.is_some() {
		return Err(Error::Conflict("UPLOAD_CLAIMED".into()));
	}
	let digest = row
		.digest
		.ok_or_else(|| Error::Conflict("UPLOAD_INCOMPLETE".into()))?;
	let tenant = access.identity.tenant.clone();
	// The object names the blob before the claim lets go of it.
	let object = store
		.capabilities
		.adopt_blob(
			access.tx.as_mut(),
			&tenant,
			kind,
			&digest,
			row.length as u64,
		)
		.await?;
	claim(access, id, claim_value).await?;
	Ok((object, digest))
}

/// Transfer the verified upload's hold on the shared Tenant blob before
/// publishing an attachment in another Cell. The home collector cannot see a
/// foreign core_object. Its reference must survive TUS termination or expiry.
pub(crate) async fn claim_attachment(
	home: &mut Access,
	file: &UploadedFile,
	thread: Uuid,
) -> Result<()> {
	let tenant = home.identity.tenant.clone();
	db::retain_shared(home.tx.as_mut(), &tenant, &file.digest).await?;
	claim(
		home,
		file.id,
		&serde_json::json!({"thread_id": thread, "cell_blob": file.digest}),
	)
	.await
}

/// The generation the home Cell's catalogue names for a digest it shares.
pub(crate) async fn shared_generation(
	home: &mut Access,
	digest: &str,
) -> Result<StorageGeneration> {
	let tenant = home.identity.tenant.clone();
	crate::apps::execution::repositories::blob_fencing::catalogued(
		home.tx.native_mut(),
		&tenant,
		digest,
	)
	.await?
	.map(|(_, generation)| generation)
	.ok_or_else(unavailable)
}

/// Receive a verified upload on the Thread's transaction. The Federation
/// shares one content-addressed store across Cells. A fresh upload would
/// discard the existing physical bytes when the local catalog is empty, so
/// this Cell's row names `shared`, the home Cell's object. Without a home Cell
/// the digest is already catalogued here.
pub(crate) async fn receive_attachment(
	store: &Store,
	access: &mut Access,
	file: &UploadedFile,
	shared: Option<StorageGeneration>,
) -> Result<Uuid> {
	let tenant = access.identity.tenant.clone();
	let size = i64::try_from(file.size).map_err(|_| Error::Invalid("OBJECT_LIMIT".into()))?;
	let prior = crate::apps::execution::repositories::capability_objects::lock_blob(
		access.tx.native_mut(),
		&tenant,
		&file.digest,
	)
	.await?;
	if prior.is_some_and(|(stored, _)| stored != size) {
		return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
	}
	let generation = match prior {
		Some((_, generation)) => generation,
		None => shared.ok_or_else(unavailable)?,
	};
	if prior.is_none() {
		store
			.capabilities
			.adjust_quota_tx(
				access.tx.native_mut(),
				&tenant,
				size,
				"used_bytes",
				false,
				0,
			)
			.await?;
		db::insert(
			access.tx.as_mut(),
			"core_blobs",
			["tenant", "digest", "size", "storage_generation"],
			[
				tenant.clone().into(),
				file.digest.clone().into(),
				size.into(),
				generation.get().into(),
			],
		)
		.await?;
	}
	db::retain_shared(access.tx.as_mut(), &tenant, &file.digest).await?;
	let object = store
		.capabilities
		.adopt_blob(
			access.tx.as_mut(),
			&tenant,
			"thread_attachment",
			&file.digest,
			file.size,
		)
		.await?;
	let digest = file
		.digest
		.parse()
		.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
	let blobs = store.capabilities.blob_store().await?;
	let stored = crate::database::provider_io::blob_io_beside_siblings(move |outside| {
		Box::pin(async move {
			blobs
				.exists_generation(outside, &tenant, digest, generation)
				.await
		})
	})
	.await?;
	if !stored {
		return Err(unavailable());
	}
	Ok(object)
}
