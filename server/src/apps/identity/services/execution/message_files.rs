//! `thread_message` with Scratch Space files on this Node (#1168), in the
//! same three phases as `drive_copy`, so no database transaction stays open
//! while the files move from the Execution Pod:
//!
//! 1. One short transaction admits the message: the Subnode is writable, the
//!    Run may post in its Thread, the call was not sent already, and each
//!    file is named by its size and digest.
//! 2. With no transaction open, each file streams part by part from the Pod
//!    into a staged file beside the object store, checked against its digest.
//! 3. A second short transaction admits the message again on the Run as it is
//!    now, turns each staged file into an attachment and posts the message,
//!    all under the call's idempotency keys.
//!
//! Nothing durable exists before phase 3 commits: a staged file is removed
//! when it drops, so a message refused or failed at any phase leaves none.
use super::WorkerAuthority;
use crate::{
	Error, Result,
	apps::{execution::repositories::task_pods, workspaces::repositories::lineage},
	authorization::access::Access,
	store::Store,
};
use aidash_application::{capabilities::files::MessageFiles, tenancy::TenancyScope};
use aidash_domain::Run;
use serde_json::json;
use std::collections::BTreeMap;
use uuid::Uuid;

/// The id of one effect of a call: its attachments, message and receipt.
pub(super) fn operation_id(run: Uuid, key: &str, position: usize) -> Uuid {
	use sha2::{Digest, Sha256};
	let mut hash = Sha256::new();
	hash.update(run.as_bytes());
	hash.update(key.as_bytes());
	hash.update((position as u64).to_be_bytes());
	let digest = hash.finalize();
	Uuid::from_bytes(digest[..16].try_into().expect("digest has 16 bytes"))
}

/// The phases of a send, apart so their order and cleanup can be checked
/// without a database or an Execution Pod.
#[async_trait::async_trait]
pub(super) trait SendPhases: Send {
	type Admitted: Send + Sync;
	/// A file that streamed; removing it is its owner's drop.
	type Staged: Send;
	/// Phase 1, in one short transaction. `None` when the call was sent.
	async fn admit(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Option<Self::Admitted>>;
	fn files(&self, admitted: &Self::Admitted) -> usize;
	/// Phase 2, with no transaction open.
	async fn stage(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		admitted: &Self::Admitted,
		index: usize,
	) -> Result<Self::Staged>;
	/// Phase 3, in a second short transaction.
	async fn complete(
		&mut self,
		admitted: &Self::Admitted,
		staged: Vec<Self::Staged>,
	) -> Result<()>;
}

pub(super) async fn three_phases<P: SendPhases>(
	outside: &mut aidash_application::OutsideTx,
	phases: &mut P,
) -> Result<()> {
	let Some(admitted) = phases.admit(outside).await? else {
		return Ok(());
	};
	let mut staged = Vec::with_capacity(phases.files(&admitted));
	for index in 0..phases.files(&admitted) {
		// A failure drops what already streamed.
		staged.push(phases.stage(outside, &admitted, index).await?);
	}
	// Completion takes the staged files; they are removed when it is done,
	// whether it attached them or was refused.
	phases.complete(&admitted, staged).await
}

/// A local `thread_message` with files.
pub(super) struct Local<'a> {
	pub(super) worker: &'a WorkerAuthority,
	pub(super) store: &'a Store,
	pub(super) run: &'a Run,
	pub(super) key: &'a str,
	pub(super) content: &'a str,
	pub(super) paths: &'a [String],
	pub(super) descriptions: &'a BTreeMap<String, String>,
	pub(super) receipt_key: Uuid,
	pub(super) receipt_digest: String,
	pub(super) agent: String,
}

/// What phase 1 admitted.
pub(super) struct Admitted {
	tenant: String,
	files: MessageFiles,
}

/// The message's idempotency key, as phase 1 and phase 3 look it up.
fn message_key(access: &Access, run: &Run, key: &str) -> String {
	let principal = crate::registry::digest(
		&json!({"tenant":access.identity.tenant,"subject":access.identity.subject}),
	);
	let principal = crate::registry::digest(&json!({"principal":principal,"run_id":run.id}));
	format!(
		"channel:{}:{}:{}",
		run.thread_id,
		principal,
		operation_id(run.id, key, 8)
	)
}

impl Local<'_> {
	/// Whether this call's message is already posted, refusing a key another
	/// message used.
	async fn posted(&self, access: &mut Access) -> Result<bool> {
		use reinhardt::query::{
			Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
		};
		let previous: Option<(Uuid, String, String, Option<Uuid>)> =
			crate::database::native::query_as(
				&Query::select()
					.columns(["thread_id", "sender", "content", "run_id"].map(Alias::new))
					.from(Alias::new("messages"))
					.and_where(
						Expr::col("idempotency_key")
							.eq(Expr::value(message_key(access, self.run, self.key))),
					)
					.to_string(PostgresQueryBuilder),
			)
			.columns(&["thread_id", "sender", "content", "run_id"])
			.fetch_optional(&mut **access.tx)
			.await?;
		match previous {
			Some((thread, sender, original, publisher))
				if thread != self.run.thread_id
					|| sender != self.agent
					|| original != self.content
					|| publisher != Some(self.run.id) =>
			{
				Err(Error::Conflict("message idempotency key reused".into()))
			}
			previous => Ok(previous.is_some()),
		}
	}

	/// The checks both admissions make, in this order: the Subnode first, so
	/// the transaction holds its lock through the post (#759).
	async fn writable(&self, access: &mut Access) -> Result<()> {
		crate::apps::execution::repositories::subnodes::require_writable(
			access.tx.native_mut(),
			self.run.thread_id,
		)
		.await?;
		let thread = access.thread(self.run.thread_id).await?;
		access.require(&thread, "message.create").await
	}
}

#[async_trait::async_trait]
impl SendPhases for Local<'_> {
	type Admitted = Admitted;
	type Staged = StagedFile;

	async fn admit(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Option<Admitted>> {
		let worker = self.worker;
		let this = &*self;
		// Placing the Task Pod runs with the lease released (ADR 0255 §4).
		let mut rounds = super::OutsideRounds::default();
		let prepared = loop {
			let placed = rounds.take();
			let attempt = async {
				let outer = worker.access.read().await;
				let mut access = Access::under_lease(outer.active_ref()?).await?;
				let prepare: Result<Option<(String, _)>> = async {
					this.writable(&mut access).await?;
					// Older successful posts predate the receipt. The invocation
					// journal has already checked this key's complete original input.
					let posted = this.posted(&mut access).await?;
					let mut scope =
						crate::bootstrap::file_scope(Some(this.store), &mut access, Some(this.run));
					scope.outside = placed;
					let pod = aidash_application::capabilities::files::prepare_message_files_once(
						&mut scope,
						&this.run.metadata(),
						this.receipt_key,
						&this.receipt_digest,
						posted,
					)
					.await?;
					Ok(pod.map(|pod| (access.identity.tenant.clone(), pod)))
				}
				.await;
				access.finish(prepare).await
			}
			.await;
			if let std::ops::ControlFlow::Break(prepared) = worker
				.settle_outside(outside, &mut rounds, this.store, this.run, None, attempt)
				.await
			{
				break prepared;
			}
		};
		let Some((tenant, pod)) = prepared? else {
			return Ok(None);
		};
		let files = aidash_application::capabilities::files::snapshot_message_files(
			outside, pod, this.paths,
		)
		.await?;
		// An Agent describes every image it posts, so people and Agents
		// that cannot see it can still find and understand it (#622
		// decision 7).
		if let Some((file, _)) = files.files.iter().find(|(file, _)| {
			file.media_type.starts_with("image/") && !this.descriptions.contains_key(&file.path)
		}) {
			return Err(Error::Invalid(format!(
				"{} is an image: give it an Image Description in image_descriptions",
				file.path
			)));
		}
		// The files reach the object volume before phase 3 reserves them,
		// so refuse now what the volume or the Tenant's storage cannot
		// hold, as reserving an object would.
		let total = files
			.files
			.iter()
			.fold(0_u64, |total, (file, _)| total.saturating_add(file.size));
		this.store
			.capabilities
			.check_object_volume(i64::try_from(total).unwrap_or(i64::MAX))?;
		let outer = worker.access.read().await;
		let mut access = Access::under_lease(outer.active_ref()?).await?;
		let fits = async {
			if this
				.store
				.capabilities
				.free_bytes(&mut access)
				.await?
				.is_some_and(|free| free < total)
			{
				return Err(Error::Conflict(
					"STORAGE_QUOTA: the message's files exceed the Tenant's storage".into(),
				));
			}
			Ok(())
		}
		.await;
		access.finish(fits).await?;
		Ok(Some(Admitted { tenant, files }))
	}

	fn files(&self, admitted: &Admitted) -> usize {
		admitted.files.files.len()
	}

	async fn stage(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		admitted: &Admitted,
		index: usize,
	) -> Result<StagedFile> {
		StagedFile::stream(outside, self.store, &admitted.files, index).await
	}

	async fn complete(&mut self, admitted: &Admitted, staged: Vec<StagedFile>) -> Result<()> {
		// Admit again on the Run as it is now, not as it was when the files
		// began to move.
		let current = self
			.store
			.run(&TenancyScope::tenant(&admitted.tenant)?, self.run.id)
			.await?;
		if current.metadata().phase.is_terminal()
			|| current.control != aidash_domain::RunControl::Active
		{
			return Err(Error::Conflict("RUN_NOT_ACTIVE".into()));
		}
		let unchanged = task_pods::unchanged(
			self.store,
			&admitted.tenant,
			self.run.task_id,
			admitted
				.files
				.files
				.iter()
				.zip(&staged)
				.map(|((file, _), staged)| (file.path.as_str(), staged.digest.as_str()))
				.collect(),
		)
		.await?;
		let outer = self.worker.access.read().await;
		let mut access = Access::under_lease(outer.active_ref()?).await?;
		let checked: Result<bool> = async {
			self.writable(&mut access).await?;
			self.posted(&mut access).await
		}
		.await;
		match checked {
			// Another call with the same key posted it while these streamed.
			Ok(true) => return access.finish(Ok(())).await,
			Ok(false) => {}
			Err(error) => return access.finish(Err(error)).await,
		}
		let mut lease = crate::collaboration::access::Lease::from_access(access);
		let result: Result<()> = async {
			let mut ids = Vec::with_capacity(staged.len());
			for (index, ((file, _), staged)) in admitted.files.files.iter().zip(&staged).enumerate()
			{
				let input = crate::collaboration::ChannelAttachmentUploadQuery {
					filename: file.path.rsplit('/').next().unwrap_or("").to_owned(),
					media_type: file.media_type.clone(),
					idempotency_key: operation_id(self.run.id, self.key, index),
					description: self.descriptions.get(&file.path).cloned(),
				};
				let attachment = crate::collaboration::attachments::attach_file_for_run(
					self.store,
					&mut lease,
					self.run.thread_id,
					input,
					staged.file.path(),
					staged.size,
					&staged.digest,
					self.run.id,
				)
				.await?;
				lineage::outputs::record_attached_in(
					&mut **lease.access_mut().tx,
					&admitted.tenant,
					&lineage::outputs::AttachedFile {
						task: self.run.task_id,
						run: Some(self.run.id),
						path: &file.path,
						digest: &staged.digest,
						bytes: staged.size,
						unchanged_in: unchanged.base_of(&file.path),
						thread: self.run.thread_id,
						attachment: attachment.id,
					},
				)
				.await?;
				ids.push(attachment.id);
			}
			let mut scope = crate::bootstrap::channel_scope(self.store, &mut lease);
			scope.run_id = Some(self.run.id);
			scope.agent = Some(self.agent.clone());
			aidash_application::threads::channels::post(
				&mut scope,
				self.run.thread_id,
				aidash_application::threads::channels::MessageSubmission {
					content: self.content,
					idempotency_key: operation_id(self.run.id, self.key, 8),
					attachment_ids: &ids,
					citations: &[],
				},
			)
			.await?;
			crate::apps::execution::capabilities::sessions::cache(
				lease.access_mut(),
				self.receipt_key,
				&self.receipt_digest,
				&json!({"sent":true}),
			)
			.await?;
			Ok(())
		}
		.await;
		lease.finish(result).await
	}
}

/// A Scratch Space file streamed from the Pod into a file beside the object
/// store, checked against the size and digest it was named by. The file is
/// removed when this drops.
pub(super) struct StagedFile {
	file: tempfile::NamedTempFile,
	size: u64,
	digest: String,
}

/// Where staged files go, beside the object store so turning one into an
/// object stays on the same volume.
const STAGING: &str = ".message-staging";
/// A staged file older than this was left by a process that stopped mid-send.
const STALE_STAGING: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

impl StagedFile {
	async fn stream(
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		files: &MessageFiles,
		index: usize,
	) -> Result<Self> {
		use sha2::{Digest, Sha256};
		use tokio::io::AsyncWriteExt as _;
		let (entry, _) = files
			.files
			.get(index)
			.ok_or_else(|| Error::Invalid("message file index out of range".into()))?;
		let directory = store.capabilities.0.storage.join(STAGING);
		tokio::fs::create_dir_all(&directory).await?;
		remove_stale(&directory).await;
		let staged = tempfile::NamedTempFile::new_in(&directory)?;
		let mut out = tokio::fs::File::from_std(staged.reopen()?);
		let mut hash = Sha256::new();
		let mut offset = 0_u64;
		while offset < entry.size {
			let part = files.part(outside, index, offset).await?;
			if part.is_empty() {
				return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
			}
			hash.update(&part);
			out.write_all(&part).await?;
			offset += part.len() as u64;
		}
		out.flush().await?;
		let digest = format!("{:x}", hash.finalize());
		if offset != entry.size || digest != entry.digest {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		Ok(Self {
			file: staged,
			size: offset,
			digest,
		})
	}
}

/// Remove staged files a stopped process left; best effort.
async fn remove_stale(directory: &std::path::Path) {
	let Ok(mut entries) = tokio::fs::read_dir(directory).await else {
		return;
	};
	while let Ok(Some(entry)) = entries.next_entry().await {
		let stale = entry
			.metadata()
			.await
			.ok()
			.and_then(|metadata| metadata.modified().ok())
			.and_then(|modified| modified.elapsed().ok())
			.is_some_and(|age| age > STALE_STAGING);
		if stale && let Err(error) = tokio::fs::remove_file(entry.path()).await {
			tracing::warn!(%error, "a stale staged message file could not be removed");
		}
	}
}

#[cfg(test)]
#[path = "message_files/tests.rs"]
mod tests;
