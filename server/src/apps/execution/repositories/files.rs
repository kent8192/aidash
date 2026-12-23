//! File adapters retain verified handles, pending-object guards and native publication statements.
use super::operations::pods::{OutsideDone, context_under_lease, settle_file_context};
use crate::apps::execution::capabilities::{
	models::CoreRequest,
	serializers::contracts::{Area as NativeArea, FileEntry},
	services::{approvals, extraction, operations, sessions, skills},
};
use crate::{
	Error as NativeError, Result as NativeResult,
	authorization::access::Access,
	domain::Run,
	registry::{EntityRef, Entry},
	store::Store,
};
use aidash_application::{
	Error, Result,
	capabilities::{extraction::OriginalSource as _, files::scratch_access_denied},
	ports::capabilities::files::{
		Action, FileScopePort, Limits, PatchClaims, PendingPatch, SeatFile, VerifiedFile,
		VolumeIdentity,
	},
	tenancy::TenancyScope,
};
use aidash_domain::{
	RunMetadata,
	capabilities::{operations::MountedFile, sessions::Area},
	external_agent::Material,
	policy::Resource,
};
use async_trait::async_trait;
use reinhardt::db::orm::Model;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, IntoValue as _, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _,
};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt};
use uuid::Uuid;
pub(crate) struct Scope<'a> {
	pub(crate) store: Option<&'a Store>,
	pub(crate) access: &'a mut Access,
	pub(crate) run: Option<&'a Run>,
	pub(crate) drawn: Option<Box<extraction::DrawnPage>>,
	pub(crate) draw: Option<Box<extraction::DrawPage>>,
	/// What the owner of `access`'s transaction ran outside it for this call
	/// before (ADR 0255 §4): the Task Pod it placed or the saved tree it read.
	pub(crate) outside: Option<OutsideDone>,
}
fn file_size(size: i64) -> Result<u64> {
	u64::try_from(size).map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))
}
impl Scope<'_> {
	/// An attachment of a message the Run received, after the Read Recheck of that
	/// message (ADR 0221).
	async fn seat_attachment(
		&mut self,
		run: &RunMetadata,
		message: Uuid,
		attachment: Uuid,
	) -> Result<aidash_domain::threads::channels::AttachmentState> {
		let thread = crate::authorization::execution::conductor::teams::recheck_input_message(
			self.access,
			run.id,
			run.thread_id,
			message,
		)
		.await?;
		crate::apps::workspaces::models::channel_attachments::ChannelAttachment::state_in(
			&mut **self.access.tx,
			thread,
			attachment,
		)
		.await?
		.filter(|row| row.message_id == Some(message))
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))
	}
	async fn page(
		&mut self,
		source: extraction::BlobSource,
		target: &aidash_domain::capabilities::extraction::PageTarget,
	) -> Result<Option<aidash_domain::capabilities::extraction::PageView>> {
		match extraction::render_page(
			self.store.ok_or_else(missing)?,
			self.access,
			source,
			self.drawn.take(),
			target,
		)
		.await?
		{
			extraction::Page::Ready(view) => Ok(Some(view)),
			extraction::Page::Draw(request) => {
				self.draw = Some(request);
				Ok(None)
			}
		}
	}
}
struct Reader {
	inner: Option<tokio::io::BufReader<aidash_application::ports::blob_store::BlobReader>>,
	store: std::sync::Arc<dyn aidash_application::ports::blob_store::BlobStore>,
	tenant: String,
	digest: aidash_domain::capabilities::Digest,
	size: u64,
}
/// The most one file call of this Run returns, from its pinned model's window
/// (#1168 decision 9). A call outside a Run has no window and gets the floor.
pub(crate) fn run_read_bytes(run: Option<&Run>) -> usize {
	run.and_then(|run| run.context.binding_snapshot.as_deref())
		.map_or_else(
			|| aidash_domain::capabilities::files::window_read_bytes(None),
			|snapshot| snapshot.read_bytes(),
		)
}
fn missing() -> Error {
	Error::Internal("file repository scope invariant".into())
}

pub(crate) mod reference_documents;

/// A Reference Document text held for one search pass.
struct TextReader {
	bytes: Vec<u8>,
	offset: usize,
}

#[async_trait]
impl VerifiedFile for TextReader {
	async fn read_range(&mut self, offset: u64, limit: u64) -> Result<Vec<u8>> {
		let start =
			usize::try_from(offset).map_err(|_| Error::Invalid("INVALID_READ_RANGE".into()))?;
		if start > self.bytes.len() {
			return Err(Error::Invalid("INVALID_READ_RANGE".into()));
		}
		let end = self
			.bytes
			.len()
			.min(start.saturating_add(usize::try_from(limit).unwrap_or(usize::MAX)));
		Ok(self.bytes[start..end].to_vec())
	}
	async fn fill_buf(&mut self) -> Result<&[u8]> {
		Ok(&self.bytes[self.offset..])
	}
	fn consume(&mut self, count: usize) {
		self.offset = self.bytes.len().min(self.offset + count);
	}
}

#[async_trait]
impl VerifiedFile for Reader {
	async fn read_range(&mut self, offset: u64, limit: u64) -> Result<Vec<u8>> {
		if offset > self.size {
			return Err(Error::Invalid("INVALID_READ_RANGE".into()));
		}
		let end = offset.saturating_add(limit).min(self.size);
		if end == offset {
			if self.size == 0
				&& self.inner.is_none()
				&& !self.store.exists(&self.tenant, self.digest).await?
			{
				return Err(Error::NotFound("file unavailable".into()));
			}
			return Ok(Vec::new());
		}
		let mut reader = self
			.store
			.get(&self.tenant, self.digest, Some(offset..end))
			.await?
			.ok_or_else(|| Error::NotFound("file unavailable".into()))?;
		let mut bytes = vec![];
		reader.read_to_end(&mut bytes).await.map_err(|e| {
			Error::upstream(
				aidash_application::upstream::Service::BlobStore,
				"read file",
				e.to_string(),
			)
		})?;
		if bytes.len() as u64 != end - offset {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		Ok(bytes)
	}
	async fn fill_buf(&mut self) -> Result<&[u8]> {
		if self.inner.is_none() {
			let reader = self
				.store
				.get(&self.tenant, self.digest, None)
				.await?
				.ok_or_else(|| Error::NotFound("file unavailable".into()))?;
			self.inner = Some(tokio::io::BufReader::new(reader));
		}
		self.inner
			.as_mut()
			.expect("reader initialized")
			.fill_buf()
			.await
			.map_err(NativeError::from)
			.map_err(Into::into)
	}
	fn consume(&mut self, count: usize) {
		if let Some(reader) = self.inner.as_mut() {
			reader.consume(count);
		}
	}
}
#[async_trait]
impl FileScopePort for Scope<'_> {
	fn local_node(&self) -> &str {
		&self.access.node_id
	}

	fn binding_snapshot(&self) -> Result<&aidash_domain::registry::bindings::BindingSnapshot> {
		self.run
			.and_then(|run| run.context.binding_snapshot.as_deref())
			.ok_or_else(|| Error::Invalid("Run has no admitted Binding snapshot".into()))
	}

	fn limits(&self) -> Result<Limits> {
		let store = self.store.ok_or_else(missing)?;
		let bytes = run_read_bytes(self.run);
		Ok(Limits {
			read_bytes: bytes,
			search_bytes: bytes,
			search_seconds: store.capacity.search_seconds,
		})
	}
	fn policy_revision(&self) -> i64 {
		self.access.snapshot.revision
	}
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		self.access.resource(kind, id, attributes)
	}
	async fn entry(&mut self, reference: &EntityRef, action: &str) -> Result<Entry> {
		crate::authorization::catalog::entry(self.access, reference, action)
			.await
			.map_err(Into::into)
	}
	async fn check_pinned(&mut self, entry: &Entry) -> Result<()> {
		crate::marketplace::check_pinned(self.access, entry)
			.await
			.map_err(Into::into)
	}
	async fn effective(&mut self, reference: &EntityRef) -> Result<Entry> {
		let store = self.store.ok_or_else(missing)?;
		let registry = crate::registry::Registry::new(store.pool.clone(), &store.deployment)?;
		let tenant = aidash_domain::tenancy::TenantName::new(self.access.identity.tenant.clone())?;
		registry
			.get_for_run(
				&tenant,
				self.run.ok_or_else(missing)?,
				&reference.id,
				&reference.version,
			)
			.await
			.map_err(Into::into)
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.access
			.require(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn for_run(&mut self, run: &RunMetadata) -> Result<Area> {
		aidash_application::capabilities::sessions::for_run(
			&mut crate::bootstrap::session_scope(None, self.access),
			run,
		)
		.await
	}
	async fn pod(
		&mut self,
		run: &RunMetadata,
	) -> Result<Option<aidash_application::ports::capabilities::pod_operations::PodContext>> {
		let store = self.store.ok_or_else(missing)?;
		context_under_lease(
			store,
			self.access,
			run,
			self.outside.as_ref(),
			scratch_access_denied,
		)
		.await
	}
	async fn scratch_source(
		&mut self,
		run: &RunMetadata,
		task: Option<&str>,
		query: &aidash_application::capabilities::files::ScratchQuery,
	) -> Result<aidash_application::ports::capabilities::files::ScratchSource> {
		let store = self.store.ok_or_else(missing)?;
		super::task_pods::view::scratch_source(
			store,
			self.access,
			run,
			task,
			query,
			self.outside.as_ref(),
		)
		.await
	}
	async fn recheck_pod(
		&mut self,
		run: &RunMetadata,
	) -> Result<Option<aidash_application::ports::capabilities::pod_operations::PodContext>> {
		let store = self.store.ok_or_else(missing)?;
		settle_file_context(store, self.access, run, scratch_access_denied).await
	}
	async fn storage_write_hold(
		&mut self,
		run: &RunMetadata,
	) -> Result<Option<aidash_application::CapacityPending>> {
		let store = self.store.ok_or_else(missing)?;
		let tenant = self.access.identity.tenant.clone();
		super::operations::pods::run_storage_write_hold(store, &tenant, run).await
	}
	async fn seat_file(&mut self, run: &RunMetadata, source: &Material) -> Result<SeatFile> {
		match source {
			Material::Attachment {
				attachment_id,
				message_id,
				..
			} => {
				let row = self
					.seat_attachment(run, *message_id, *attachment_id)
					.await?;
				Ok(SeatFile {
					id: row.id,
					path: row.filename,
					digest: row.sha256,
					size: file_size(row.size_bytes)?,
				})
			}
			Material::Drive { node, path, .. } => {
				let store = self.store.ok_or_else(missing)?;
				let own = self.run.ok_or_else(missing)?;
				let (_, entry) =
					crate::apps::drives::tools::seat_file(store, self.access, own, node, path)
						.await?;
				Ok(SeatFile {
					id: entry.id,
					path: entry.file.path,
					digest: entry.file.digest,
					size: file_size(entry.file.size)?,
				})
			}
			Material::File { .. } | Material::Scratch { .. } => Err(missing()),
		}
	}
	async fn seat_file_part(
		&mut self,
		run: &RunMetadata,
		source: &Material,
		offset: u64,
		limit: u64,
	) -> Result<Vec<u8>> {
		let store = self.store.ok_or_else(missing)?;
		match source {
			Material::Attachment {
				attachment_id,
				message_id,
				..
			} => {
				let row = self
					.seat_attachment(run, *message_id, *attachment_id)
					.await?;
				let size = file_size(row.size_bytes)?;
				let tenant = self.access.identity.tenant.clone();
				let mut source =
					extraction::BlobSource::new(store, &tenant, &row.sha256, size).await?;
				if row.object_id.is_none() {
					source.legacy_content(row.content.ok_or(Error::Internal(
						"a legacy attachment has no stored content".into(),
					))?)?;
				}
				let mut bytes = source.read_part(offset).await?;
				bytes.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
				Ok(bytes)
			}
			Material::Drive { node, path, .. } => {
				let own = self.run.ok_or_else(missing)?;
				let (grant, entry) =
					crate::apps::drives::tools::seat_file(store, self.access, own, node, path)
						.await?;
				let end = offset
					.saturating_add(limit)
					.min(file_size(entry.file.size)?);
				let mut bytes = Vec::new();
				crate::apps::drives::transfer::open(store, &grant, &entry, Some(offset..end))
					.await?
					.read_to_end(&mut bytes)
					.await
					.map_err(NativeError::from)?;
				Ok(bytes)
			}
			Material::File { .. } | Material::Scratch { .. } => Err(missing()),
		}
	}
	async fn authorize(&mut self, area: &Area, action: &str) -> Result<()> {
		aidash_application::capabilities::sessions::authorize(
			&mut crate::bootstrap::session_scope(None, self.access),
			area,
			action,
		)
		.await
	}
	async fn execute(
		&mut self,
		action: Action<'_>,
		area: &mut Area,
		input: Value,
		_key: &str,
	) -> Result<Value> {
		let store = self.store.ok_or_else(missing)?;
		let run = self.run.ok_or_else(missing)?;
		let mut native: NativeArea = area.clone().into();
		let result: NativeResult<Value> = async {
			Ok(match action {
				Action::Outbound => {
					// A Run executing for another Home asks its Home's person through
					// `outbound_to_home`, before any record is made here (ADR 0139, decision 22).
					// This scope never approves for them, so a call that reached it is refused.
					if !run.is_local(store.deployment.as_str()) {
						return Err(NativeError::ForbiddenBecause(
							aidash_domain::ForbiddenReason::LocalRunOnly,
						));
					}
					// A Subnode member of such a Run is a Run of this Node, but asking this
					// Tenant's approvers would bypass the Home's person, and the member cannot
					// ask that person either (ADR 0110 as amended by ADR 0139, decision 27).
					if crate::apps::execution::repositories::operations::remote_tools::is_remote_member(
						self.access.tx.as_mut(),
						run.id,
					)
					.await?
					{
						return Err(NativeError::ToolRefused(
							aidash_domain::coordination::Refusal::Subnode(
								aidash_domain::subnodes::Refusal::RemoteMemberCannotAskPerson,
							)
							.refused(),
						));
					}
					approvals::prepare(
						store,
						self.access,
						run,
						&native,
						serde_json::from_value(input)
							.map_err(|e| NativeError::Invalid(e.to_string()))?,
					)
					.await?
				}
				Action::Skill(name) => skills::invoke(store, self.access, run, name, input).await?,
				Action::PodCommand {
					kind,
					scratch_space_id,
				} => {
					operations::prepare_pod(
						store,
						self.access,
						run,
						&mut native,
						input,
						kind,
						&scratch_space_id,
					)
					.await?
				}
				Action::Control { kind, cancel } => {
					operations::poll(
						store,
						self.access,
						run,
						&native,
						serde_json::from_value(input)
							.map_err(|e| NativeError::Invalid(e.to_string()))?,
						kind,
						cancel,
					)
					.await?
				}
			})
		}
		.await;
		*area = native.into();
		result.map_err(Into::into)
	}
	async fn output(&mut self, area: &Area, id: Uuid) -> Result<Option<(String, i64, String)>> {
		let result: NativeResult<_> = async {
			let access = &mut *self.access;
			let row = {
				let query_bind_1 = id;
				let query_bind_2 = area.id;
				let query_bind_3 = &area.tenant;
				crate::database::native::query_as(
					&Query::select()
						.columns(["digest", "size", "kind"].map(Alias::new))
						.from(Alias::new("core_objects"))
						.and_where(
							Expr::col(Alias::new("id")).eq(Expr::value(query_bind_1.to_owned())),
						)
						.and_where(
							Expr::col(Alias::new("area_id"))
								.eq(Expr::value(query_bind_2.to_owned())),
						)
						.and_where(
							Expr::col(Alias::new("tenant"))
								.eq(Expr::value(query_bind_3.to_owned())),
						)
						.and_where(Expr::col(Alias::new("kind")).is_in([
							"output",
							"display",
							"network_output",
						]))
						.to_string(PostgresQueryBuilder),
				)
				.columns(&["digest", "size", "kind"])
				.fetch_optional(&mut **access.tx)
				.await?
			};
			Ok(row)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn bound_references(
		&mut self,
		config: &aidash_domain::registry::AgentConfig,
	) -> Result<Vec<MountedFile>> {
		let store = self.store.ok_or_else(missing)?;
		crate::apps::execution::capabilities::services::references::bound_files(
			store,
			self.access,
			config,
		)
		.await
		.map_err(Into::into)
	}

	async fn unusable_references(
		&mut self,
		ids: &[Uuid],
	) -> Result<std::collections::BTreeSet<Uuid>> {
		crate::apps::execution::capabilities::services::records::unusable_references(
			self.access,
			ids,
		)
		.await
		.map_err(Into::into)
	}

	async fn reference_documents(&mut self, _run: &RunMetadata) -> Result<Vec<MountedFile>> {
		let snapshot = self.binding_snapshot()?.clone();
		reference_documents::files(self.access, &snapshot)
			.await
			.map_err(Into::into)
	}

	async fn reference_document_range(
		&mut self,
		file: &MountedFile,
		offset: u64,
		limit: u64,
	) -> Result<Vec<u8>> {
		let snapshot = self.binding_snapshot()?.clone();
		reference_documents::range(self.access, &snapshot, file, offset, limit)
			.await
			.map_err(Into::into)
	}

	async fn open(&mut self, file: &MountedFile) -> Result<Box<dyn VerifiedFile>> {
		if file.scope == aidash_domain::capabilities::operations::FileScope::ReferenceDocuments {
			let snapshot = self.binding_snapshot()?.clone();
			let bytes = reference_documents::text(self.access, &snapshot, file).await?;
			return Ok(Box::new(TextReader { bytes, offset: 0 }));
		}
		let row: FileEntry = file.clone().into();
		let file = self
			.store
			.ok_or_else(missing)?
			.capabilities
			.verified(self.access, &row)
			.await?;
		let store = self
			.store
			.ok_or_else(missing)?
			.capabilities
			.blob_store()
			.await?;
		let digest = row
			.digest
			.parse()
			.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
		Ok(Box::new(Reader {
			inner: Some(tokio::io::BufReader::new(file)),
			store,
			tenant: self.access.identity.tenant.clone(),
			digest,
			size: row.size,
		}))
	}
	async fn open_ranges(&mut self, file: &MountedFile) -> Result<Box<dyn VerifiedFile>> {
		let row: FileEntry = file.clone().into();
		let runtime = &self.store.ok_or_else(missing)?.capabilities;
		runtime.validate_object(self.access, &row).await?;
		Ok(Box::new(Reader {
			inner: None,
			store: runtime.blob_store().await?,
			tenant: self.access.identity.tenant.clone(),
			digest: row
				.digest
				.parse()
				.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?,
			size: row.size,
		}))
	}
	async fn attachment_page(
		&mut self,
		id: Uuid,
		expected: Option<&str>,
		target: &aidash_domain::capabilities::extraction::PageTarget,
	) -> Result<Option<Value>> {
		use crate::apps::execution::capabilities::services::extraction;
		use crate::apps::workspaces::models::channel_attachments::ChannelAttachment;
		use aidash_domain::media::{PageImageSelection, ThreadAttachmentSelection};
		let store = self.store.ok_or_else(missing)?;
		let run = self.run.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		if !run.is_local(store.deployment.as_str()) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::LocalRunOnly,
			));
		}
		let record = self
			.access
			.tool_thread_record(run.thread_id, run.thread_id, "attachment", id)
			.await?;
		let row = ChannelAttachment::state_in(&mut **self.access.tx, run.thread_id, id)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
		let message_id = row.message_id.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
		if record["message_id"] != serde_json::json!(message_id)
			|| record["sha256"] != row.sha256
			|| expected.is_some_and(|d| d != row.sha256)
		{
			return Err(Error::Conflict("FILE_CHANGED".into()));
		}
		let size = u64::try_from(row.size_bytes)
			.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
		let tenant = self.access.identity.tenant.clone();
		let mut source = extraction::BlobSource::new(store, &tenant, &row.sha256, size).await?;
		if row.object_id.is_none() {
			source.legacy_content(row.content.ok_or(Error::Internal(
				"a legacy attachment has no stored content".into(),
			))?)?;
		}
		let Some(view) = self.page(source, target).await? else {
			return Ok(None);
		};
		let mut result =
			aidash_application::capabilities::files::document_view(target, view, |page_image| {
				PageImageSelection {
					page_image,
					page: target.page,

					visual: (target.visual != Default::default()).then(|| target.visual.clone()),
					source_digest: row.sha256.clone(),
					origin: aidash_domain::media::PageImageOrigin::ThreadAttachment {
						filename: row.filename.clone(),
						attachment: ThreadAttachmentSelection {
							attachment_id: id,
							message_id,
							expected_digest: row.sha256,
							wav: false,
						},
					},
				}
			});
		result["metadata"] = record["attachment"].clone();
		Ok(Some(result))
	}
	async fn render_page(
		&mut self,
		file: &MountedFile,
		page: &aidash_domain::capabilities::extraction::PageTarget,
	) -> Result<Option<aidash_domain::capabilities::extraction::PageView>> {
		use crate::apps::execution::capabilities::services::extraction;
		let store = self.store.ok_or_else(missing)?;
		let row: FileEntry = file.clone().into();
		store
			.capabilities
			.validate_object(self.access, &row)
			.await?;
		let tenant = self.access.identity.tenant.clone();
		let source = extraction::BlobSource::new(store, &tenant, &row.digest, row.size).await?;
		self.page(source, page).await
	}
	async fn render_reference_document_page(
		&mut self,
		file: &MountedFile,
		page: &aidash_domain::capabilities::extraction::PageTarget,
	) -> Result<
		Option<(
			aidash_domain::registry::DocumentOriginal,
			aidash_domain::capabilities::extraction::PageView,
		)>,
	> {
		use crate::apps::execution::capabilities::services::extraction;
		let store = self.store.ok_or_else(missing)?;
		let snapshot = self.binding_snapshot()?.clone();
		let original = reference_documents::original(self.access, &snapshot, file).await?;
		let tenant = self.access.identity.tenant.clone();
		let source =
			extraction::BlobSource::new(store, &tenant, &original.digest, original.size).await?;
		Ok(self
			.page(source, page)
			.await?
			.map(|rendered| (original, rendered)))
	}
	async fn cached(&mut self, key: Uuid, digest: &str) -> Result<Option<Value>> {
		sessions::cached(self.access, key, digest)
			.await
			.map_err(Into::into)
	}
	async fn cache(&mut self, key: Uuid, digest: &str, result: &Value) -> Result<()> {
		sessions::cache(self.access, key, digest, result)
			.await
			.map_err(Into::into)
	}
	async fn complete_patch(
		&mut self,
		key: Uuid,
		digest: &str,
		claim: &PendingPatch,
		result: &Value,
	) -> Result<()> {
		let access = &mut *self.access;
		let updated = crate::database::native::query(
			// orm-query-exception: the row count of the condition on `result` reports a lost claim.
			&Query::update()
				.table(Alias::new("core_requests"))
				.value(Alias::new("result"), result.clone().into_value())
				.and_where(Expr::col("tenant").eq(Expr::value(&access.identity.tenant)))
				.and_where(Expr::col("principal").eq(Expr::value(&access.identity.subject)))
				.and_where(Expr::col("key").eq(Expr::value(key)))
				.and_where(Expr::col("digest").eq(Expr::value(digest)))
				.and_where(Expr::col("result").eq(claim.row().into_value()))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **access.tx)
		.await?
		.rows_affected();
		if updated != 1 {
			return Err(Error::Conflict("PATCH_CLAIM_CHANGED".into()));
		}
		Ok(())
	}
}

/// Writes to a pending Scratch patch claim in their own short transaction: the
/// Runner calls around them run with the Run's authority released.
pub(crate) struct RequestPatchClaims<'a> {
	pub(crate) store: &'a Store,
	pub(crate) tenant: &'a str,
	pub(crate) principal: &'a str,
}

#[async_trait]
impl PatchClaims for RequestPatchClaims<'_> {
	async fn record_volume(
		&self,
		key: Uuid,
		digest: &str,
		claim: Uuid,
		volume: VolumeIdentity,
	) -> Result<VolumeIdentity> {
		let unrecorded = PendingPatch {
			claim,
			volume: None,
		};
		let recorded = PendingPatch {
			claim,
			volume: Some(volume.clone()),
		};
		// orm-query-exception: the row count of the condition on `result` reports that another dispatch recorded first.
		let update = Query::update()
			.table(Alias::new("core_requests"))
			.value(Alias::new("result"), recorded.row().into_value())
			.and_where(Expr::col("tenant").eq(Expr::value(self.tenant)))
			.and_where(Expr::col("principal").eq(Expr::value(self.principal)))
			.and_where(Expr::col("key").eq(Expr::value(key)))
			.and_where(Expr::col("digest").eq(Expr::value(digest)))
			.and_where(Expr::col("result").eq(unrecorded.row().into_value()))
			.to_string(PostgresQueryBuilder);
		let scope = TenancyScope::tenant(self.tenant)?;
		let held = self
			.store
			.control_pool
			.atomic(&scope, async |tx| {
				let updated = crate::database::native::query(&update)
					.execute(&mut *tx)
					.await?
					.rows_affected();
				if updated == 1 {
					return Ok(volume.clone());
				}
				// Another dispatch of this claim recorded its volume first.
				let row = CoreRequest::objects()
					.filter(CoreRequest::field_tenant().eq(self.tenant))
					.filter(CoreRequest::field_principal().eq(self.principal))
					.filter(CoreRequest::field_key().eq(key))
					.filter(CoreRequest::field_digest().eq(digest))
					.all_with_db(&mut *tx)
					.await
					.map_err(reinhardt::core::exception::Error::from)
					.map_err(NativeError::from)?
					.into_iter()
					.next()
					.map(|request| request.result.0);
				match row
					.as_ref()
					.map(PendingPatch::from_row)
					.transpose()?
					.flatten()
				{
					Some(PendingPatch {
						claim: held,
						volume: Some(volume),
					}) if held == claim => Ok(volume),
					_ => Err(NativeError::Conflict("PATCH_CLAIM_CHANGED".into())),
				}
			})
			.await?;
		Ok(held)
	}
}
