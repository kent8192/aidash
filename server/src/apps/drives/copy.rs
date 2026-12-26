//! `drive_copy`: a Drive file into the Run's Scratch Space (#1168 decision
//! 21). The copy is refused when someone who can read the Scratch Space could
//! not read the Drive file, and it streams in parts, so neither side holds the
//! whole file.
//!
//! The copy holds no database transaction while it streams: one short
//! transaction admits it and records the read, the bytes move with no lease
//! held, and a second short transaction checks the Run and the disclosure
//! again and records the result under the call's idempotency key.
use super::{repository as db, transfer};
use crate::apps::execution::repositories::operations::pods::{self, OutsideDone};
use crate::{Error, Result, authorization::access::Access, store::Store};
use aidash_application::{
	capabilities::pod::files, ports::capabilities::pod_operations::PodContext,
	tenancy::TenancyScope,
};
use aidash_domain::{
	Run,
	drive::refusal::{DataRefusal, DriveReason, DriveRefusal},
	tool::ReceiptRefusal,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

/// The Scratch Space directory Drive copies land in, below its root.
pub(crate) const DESTINATION: &str = "shared/drive";

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Copy {
	/// Repeating a call with the same key returns its first result.
	pub idempotency_key: Uuid,
	/// The Drive file to copy. It lands at `/work/shared/drive/<path>`.
	pub drive: aidash_domain::drive::FileLocation,
}

/// Where a Drive file is copied to, relative to the Scratch Space root.
pub(crate) fn destination(path: &str) -> Result<String> {
	let path = format!("{DESTINATION}/{}", aidash_domain::drive::path(path)?);
	aidash_domain::registry::rules::validate_path(&path)?;
	Ok(path)
}

/// The answer when someone who reads the Scratch Space could not read the file.
fn would_disclose() -> Value {
	DataRefusal::Drive(DriveRefusal::CopyWouldDisclose).receipt()
}

/// Why the second admission of a copy did not complete it.
fn cause_of(answer: &Value) -> DriveRefusal {
	match ReceiptRefusal::deserialize(&answer["refusal"]) {
		Ok(ReceiptRefusal::Data(DataRefusal::Drive(refusal))) => refusal,
		// The only other answer is that the file is no longer there.
		_ => DriveRefusal::Reason(DriveReason::CopiedFileChanged),
	}
}

/// A copy the caller may make now.
struct Admitted {
	node: String,
	grant: db::Grant,
	entry: db::Entry,
	pod: PodContext,
	path: String,
	digest: String,
}

/// What admission decided.
enum Admission {
	Copy(Box<Admitted>),
	/// The answer without copying: an earlier result under the same key, or a
	/// refusal such as `copy_would_disclose`.
	Answer(Value),
}

/// `access` ends with the admission and lends its token back for the bytes.
pub(super) async fn copy(
	store: &Store,
	mut access: crate::database::native::Open<'_, Access>,
	run: &Run,
	input: Copy,
	placed: Option<OutsideDone>,
) -> Result<Value> {
	let tenant = access.identity.tenant.clone();
	let mut subnode_hold = None;
	let checked = check(
		store,
		&mut access,
		run,
		&input,
		placed.as_ref(),
		&mut subnode_hold,
	)
	.await;
	let (checked, outside) = access.finish_with(checked).await;
	if checked.is_err()
		&& let Some(hold) = subnode_hold.take()
	{
		hold.release().await;
	}
	let mut phases = Phases {
		store,
		checked: Some(checked),
		run,
		input,
		placed,
		tenant,
		subnode_hold,
	};
	let result = three_phases(outside, &mut phases).await;
	if let Some(hold) = phases.subnode_hold.take() {
		hold.release().await;
	}
	result
}

/// What phase 1 decided in the caller's transaction.
enum Checked {
	Admission(Admission),
	/// Writes to the Task Layer are on hold, so the copy is deferred.
	Held(aidash_application::CapacityPending),
}

async fn check(
	store: &Store,
	access: &mut Access,
	run: &Run,
	input: &Copy,
	placed: Option<&OutsideDone>,
	subnode_hold: &mut Option<crate::database::authority_change::InFlightHoldGuard>,
) -> Result<Checked> {
	let (admitted, subnode) = match admit(store, access, run, input, placed, false).await? {
		(Admission::Copy(admitted), subnode) => (admitted, subnode),
		(answer, _) => return Ok(Checked::Admission(answer)),
	};
	let tenant = access.identity.tenant.clone();
	if let Some(pending) = pods::run_storage_write_hold(store, &tenant, &run.metadata()).await? {
		return Ok(Checked::Held(pending));
	}
	// A copy is a read of the Drive file; the read is recorded before a
	// byte moves.
	db::record_reads(access, run, [admitted.entry.id]).await?;
	if let Some(subnode) = subnode {
		*subnode_hold = Some(store.pool.in_flight().acquire_subnode(subnode).await?);
	}
	Ok(Checked::Admission(Admission::Copy(admitted)))
}

/// The three phases of a copy, apart so their order can be checked without a
/// database or an Execution Pod.
#[async_trait::async_trait]
trait CopyPhases: Send {
	type Admitted: Send + Sync;
	type Reader: Send;
	/// Phase 1, in one short transaction: admit the copy and record the read,
	/// or answer at once (an earlier result, or a refusal).
	async fn admit(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<std::result::Result<Self::Admitted, Value>>;
	/// Open the Drive file. Nothing has reached the destination yet.
	async fn open(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		admitted: &Self::Admitted,
	) -> Result<Self::Reader>;
	/// Phase 2, with no transaction open: stream the bytes.
	async fn stream(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		admitted: &Self::Admitted,
		reader: Self::Reader,
	) -> Result<u64>;
	/// Phase 3, in a second short transaction: admit the copy again and record
	/// its result.
	async fn complete(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		admitted: &Self::Admitted,
		written: u64,
	) -> Result<Value>;
	/// Where the copy lands.
	fn destination(&self, admitted: &Self::Admitted) -> String;
	/// Leave the destination empty.
	async fn empty(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		admitted: &Self::Admitted,
	) -> Result<()>;
}

async fn three_phases<P: CopyPhases>(
	outside: &mut aidash_application::OutsideTx,
	phases: &mut P,
) -> Result<Value> {
	let admitted = match phases.admit(outside).await? {
		Ok(admitted) => admitted,
		Err(answer) => return Ok(answer),
	};
	// Set once bytes may have reached the destination: a copy refused or
	// failed before that leaves an earlier file there untouched.
	let mut began = false;
	let copied = match phases.open(outside, &admitted).await {
		Ok(reader) => {
			began = true;
			phases.stream(outside, &admitted, reader).await
		}
		Err(error) => Err(error),
	};
	let completed = match copied {
		Ok(written) => phases.complete(outside, &admitted, written).await,
		Err(error) => Err(error),
	};
	// Bytes that were not admitted a second time must not stay readable.
	match completed {
		Ok(value)
			if value
				.get("status")
				.is_some_and(|status| status == "completed") =>
		{
			Ok(value)
		}
		other if began => {
			let emptied = match phases.empty(outside, &admitted).await {
				Ok(()) => true,
				Err(error) => {
					tracing::warn!(%error, "a refused Drive copy could not be emptied");
					false
				}
			};
			// The destination lost what it held, so the call is not one that did nothing.
			let cause = match other {
				Ok(answer) => cause_of(&answer),
				Err(error) => match super::tools::refusal_of(&error) {
					Some(refusal) => refusal,
					None => match error {
						// Another family's refusal says that nothing ran, which is not so.
						Error::ToolRefused(refusal) => DriveRefusal::Conflict {
							detail: refusal.words(),
						},
						error => return Err(error),
					},
				},
			};
			Ok(DataRefusal::Drive(DriveRefusal::CopyUndone {
				path: phases.destination(&admitted),
				emptied,
				cause: Box::new(cause),
			})
			.receipt())
		}
		other => other,
	}
}

struct Phases<'a> {
	store: &'a Store,
	/// What the caller's transaction decided, taken by phase 1.
	checked: Option<Result<Checked>>,
	run: &'a Run,
	input: Copy,
	/// The Task Pod the lease's owner placed for this copy, if it has.
	placed: Option<OutsideDone>,
	tenant: String,
	/// Shared Subnode in-flight lock held from phase 1 through phase 3 so a
	/// concurrent Subnode end waits for the Runner write and its settlement.
	subnode_hold: Option<crate::database::authority_change::InFlightHoldGuard>,
}

#[async_trait::async_trait]
impl CopyPhases for Phases<'_> {
	type Admitted = Box<Admitted>;
	type Reader = aidash_application::ports::blob_store::BlobReader;
	async fn admit(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<std::result::Result<Box<Admitted>, Value>> {
		let checked = self.checked.take().ok_or(Error::Internal(
			"the copy admission was already taken".into(),
		))??;
		match checked {
			Checked::Admission(Admission::Copy(admitted)) => Ok(Ok(admitted)),
			Checked::Admission(Admission::Answer(value)) => Ok(Err(value)),
			Checked::Held(pending) => {
				// The wait is reported in transactions of its own. A hold lifted
				// meanwhile still defers this call.
				pods::require_writable_storage(outside, self.store, &self.tenant, self.run.task_id)
					.await?;
				Err(Error::TaskPodCapacityPending(pending))
			}
		}
	}
	async fn open(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		admitted: &Box<Admitted>,
	) -> Result<aidash_application::ports::blob_store::BlobReader> {
		transfer::open(
			self.store,
			outside,
			&admitted.grant.tenant,
			&admitted.entry,
			None,
		)
		.await
	}
	async fn stream(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		admitted: &Box<Admitted>,
		reader: aidash_application::ports::blob_store::BlobReader,
	) -> Result<u64> {
		let size = u64::try_from(admitted.entry.file.size)
			.map_err(|_| super::tools::because(DriveReason::ObjectIntegrity))?;
		let written = files::write_stream(
			outside,
			&admitted.pod,
			&self.run.id.to_string(),
			&admitted.path,
			reader,
			size,
			None,
		)
		.await?;
		whole(written)
	}
	async fn complete(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		admitted: &Box<Admitted>,
		written: u64,
	) -> Result<Value> {
		finish(
			outside,
			self.store,
			&self.tenant,
			self.run,
			&self.input,
			self.placed.as_ref(),
			admitted,
			written,
			self.subnode_hold.is_some(),
		)
		.await
	}
	fn destination(&self, admitted: &Box<Admitted>) -> String {
		admitted.path.clone()
	}
	async fn empty(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		admitted: &Box<Admitted>,
	) -> Result<()> {
		empty(outside, admitted, self.run).await.map(|_| ())
	}
}

/// Admit the finished copy again in a new transaction, on the Run as it is
/// now rather than as it was when the copy began.
#[allow(clippy::too_many_arguments)]
async fn finish(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	run: &Run,
	input: &Copy,
	placed: Option<&OutsideDone>,
	copied: &Admitted,
	written: u64,
	subnode_fenced: bool,
) -> Result<Value> {
	let current = store
		.run(outside, &TenancyScope::tenant(tenant)?, run.id)
		.await?;
	let mut access = crate::apps::identity::services::execution::required_access_for_run(
		outside,
		store,
		&current.metadata(),
		false,
	)
	.await?;
	let result = complete(
		store,
		&mut access,
		&current,
		input,
		placed,
		copied,
		written,
		subnode_fenced,
	)
	.await;
	access.finish(result).await
}

/// Leave the destination empty, so a copy that was refused or failed after
/// its bytes moved discloses nothing.
async fn empty(
	outside: &mut aidash_application::OutsideTx,
	copied: &Admitted,
	run: &Run,
) -> Result<u64> {
	let written = files::write_stream(
		outside,
		&copied.pod,
		&run.id.to_string(),
		&copied.path,
		tokio::io::empty(),
		0,
		None,
	)
	.await?;
	whole(written)
}

/// The size of a finished write. One that stopped midway is a conflict, which
/// [`three_phases`] answers as a copy that was undone.
fn whole(written: files::Written) -> Result<u64> {
	match written {
		files::Written::Whole(size) => Ok(size),
		files::Written::Unfinished(end) => Err(Error::Conflict(end.to_string())),
	}
}

/// Check the Run, the Drive read authority and the disclosure, and find an
/// earlier result of the same call.
async fn admit(
	store: &Store,
	access: &mut Access,
	run: &Run,
	input: &Copy,
	placed: Option<&OutsideDone>,
	subnode_fenced: bool,
) -> Result<(Admission, Option<Uuid>)> {
	use crate::apps::{
		execution::{capabilities::sessions, repositories::subnodes},
		workspaces::repositories::scratch,
	};

	// Repeating a call with the same key returns its first result, so that record answers
	// before any check can refuse. The record describes the Drive file, so a call that may no
	// longer read it learns only that a copy ran: an outcome it cannot call nothing (ADR 0258).
	if let Some(first) =
		sessions::completed_copy(access, input.idempotency_key, &copy_call(run, input)).await?
	{
		let answer = if source_readable(store, access, &input.drive, &first).await? {
			first
		} else {
			DataRefusal::Drive(DriveRefusal::CopyWithheld).receipt()
		};
		return Ok((Admission::Answer(answer), None));
	}
	let metadata = run.metadata();
	if metadata.phase.is_terminal() || run.control != aidash_domain::RunControl::Active {
		return Err(super::tools::because(DriveReason::RunNotActive));
	}
	let subnode = if subnode_fenced {
		None
	} else {
		subnodes::require_writable_subnode(access.tx.native_mut(), run.thread_id).await?
	};
	let node = store.deployment.parse_tool_node(&input.drive.node)?;
	let (drive, grant) = db::drive(access, &node, false).await?;
	let (version, pinned) = super::dependencies::version(
		access,
		run,
		&drive,
		&grant,
		input.drive.version,
		false,
		None,
	)
	.await?;
	let managed = pinned || input.drive.version.is_some();
	let path = aidash_domain::drive::path(&input.drive.path)?;
	let entry = match db::named_file(access, &drive, &grant, path, Some(version)).await? {
		db::Named::Found(entry) => *entry,
		named @ (db::Named::Absent | db::Named::Hidden) => {
			if managed {
				// See `file_read`: only an absent file becomes a dependency.
				if matches!(named, db::Named::Absent) {
					super::dependencies::record(access, run, &drive, path, version, false, &[])
						.await?;
				}
				return Ok((
					Admission::Answer(json!({"status":"absent","path":path,"version":version})),
					None,
				));
			}
			return Err(super::tools::raise(DriveRefusal::NotFound));
		}
	};
	// A copy can be the Task's first Pod use, so it places the Task Pod, with
	// no transaction open: the first pass hands the placement to the lease's
	// owner and the next checks what it placed.
	let pod = pods::context_under_lease(store, access, &metadata, placed, pods::space_refused)
		.await?
		.ok_or_else(|| super::tools::because(DriveReason::RuntimeUnavailable))?;
	let space_id = Uuid::parse_str(pod.scratch_space_id())
		.map_err(|_| Error::Internal("a Task Pod has an unreadable Scratch Space id".into()))?;
	let tenant = access.identity.tenant.clone();
	let space = scratch::read(&mut **access.tx, &tenant, space_id)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	// Everyone who can read the Scratch Space must be able to read the file.
	let Some(readers) = scratch::copy_audience(access, &space).await? else {
		return Ok((Admission::Answer(would_disclose()), None));
	};
	for subject in readers {
		if !access
			.snapshot
			.bundle
			.subjects
			.get(&subject)
			.is_some_and(|value| value.enabled)
		{
			continue;
		}
		let audit = access.audit;
		let mut reader = access.scratch_reader_view(subject).await?;
		reader.audit = false;
		let visible = db::source_visible(&mut reader, entry.id).await;
		drop(reader);
		access.audit = audit;
		match visible {
			Ok(true) => {}
			Ok(false) | Err(Error::NotFound(_) | Error::ForbiddenBecause(_)) => {
				return Ok((Admission::Answer(would_disclose()), None));
			}
			Err(error) => return Err(error),
		}
	}
	if managed {
		super::dependencies::record(
			access,
			run,
			&drive,
			&entry.file.path,
			version,
			false,
			std::slice::from_ref(&entry),
		)
		.await?;
	}
	let path = destination(&entry.file.path)?;
	let digest = crate::registry::digest(&json!([
		"drive_copy",
		run.id,
		entry.id,
		path,
		entry.file.digest
	]));
	if let Some(cached) = sessions::cached_copy(access, input.idempotency_key, &digest).await? {
		return Ok((Admission::Answer(cached), None));
	}
	Ok((
		Admission::Copy(Box::new(Admitted {
			node: drive.node.to_string(),
			grant,
			entry,
			pod,
			path,
			digest,
		})),
		subnode,
	))
}

/// Whether this call may read the Drive file that a recorded copy describes, at the version
/// that was copied. A hidden file and a missing one answer alike.
async fn source_readable(
	store: &Store,
	access: &mut Access,
	asked: &aidash_domain::drive::FileLocation,
	record: &Value,
) -> Result<bool> {
	let node = store.deployment.parse_tool_node(&asked.node)?;
	let version = record["source"]["drive"]["version"].as_i64();
	match db::authorize_drive_file_digest(access, &node, &asked.path, version).await {
		Ok(digest) => Ok(digest.is_some()),
		Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => Ok(false),
		Err(error) => Err(error),
	}
}

pub(super) fn copy_call(
	run: &Run,
	input: &Copy,
) -> crate::apps::execution::capabilities::sessions::CopyCall {
	crate::apps::execution::capabilities::sessions::CopyCall {
		run: run.id,
		arguments: crate::registry::digest(&json!([
			input.drive.node,
			input.drive.path,
			input.drive.version
		])),
	}
}

/// Admit the copy again now that its bytes are in place, and record its result.
/// A copy that would now disclose the file is refused; a Drive file that
/// changed meanwhile is reported, since the copy holds the old bytes.
#[allow(clippy::too_many_arguments)]
async fn complete(
	store: &Store,
	access: &mut Access,
	run: &Run,
	input: &Copy,
	placed: Option<&OutsideDone>,
	copied: &Admitted,
	written: u64,
	subnode_fenced: bool,
) -> Result<Value> {
	use crate::apps::execution::capabilities::sessions;
	let now = match admit(store, access, run, input, placed, subnode_fenced).await? {
		(Admission::Copy(now), _) => now,
		// Another call with the same key finished first, or the copy would now
		// disclose the file; the caller empties a refused copy.
		(Admission::Answer(value), _) => return Ok(value),
	};
	if now.entry.id != copied.entry.id || now.digest != copied.digest {
		return Err(super::tools::because(DriveReason::CopiedFileChanged));
	}
	let value = json!({
		"status": "completed",
		"location": "scratch",
		"path": copied.path,
		"size": written,
		"digest": copied.entry.file.digest,
		"media_type": copied.entry.file.media_type,
		"source": {"drive": {"node": copied.node, "path": copied.entry.file.path, "version": copied.entry.file.added_in_version}},
	});
	sessions::cache_copy(
		access,
		input.idempotency_key,
		&copied.digest,
		&copy_call(run, input),
		&value,
	)
	.await?;
	Ok(value)
}

#[cfg(test)]
mod tests;
