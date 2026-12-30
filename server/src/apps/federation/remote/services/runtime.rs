use crate::apps::execution::repositories::node_cancellations::home_commands;
use crate::apps::execution::repositories::settlement::terminal::{self, Ending};
use crate::apps::federation::remote::repositories::routes;
use crate::{
	Error, Result,
	config::Config,
	domain::*,
	registry::{EntityRef, Entry, Registry, Search},
	store::{RunResponseMessage, Store},
};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::federation::execution::settlement::{FrozenSettlement, SettlementVersion};
use aidash_domain::federation::route::{Route, Sender};
use reinhardt::DiError;
use reinhardt::DiResult;
use reinhardt::Injectable;
use reinhardt::InjectionContext;
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

fn route_draining(_: aidash_application::task_group::DrainError) -> Error {
	Error::Unavailable("the peer route lookup is stopping".into())
}

/// One part of a remote attachment: its bytes and where the next one starts.
struct AttachmentPart {
	filename: String,
	media_type: String,
	size: u64,
	sha256: String,
	bytes: Vec<u8>,
	next_offset: Option<u64>,
}

/// One direct delegate's request. Metadata checks and byte transfers use
/// the same subject, grant and admission on the same Home.
struct AttachmentFetch<'a> {
	federation: &'a Federation,
	sender: Sender,
	home_node: String,
	grant: Uuid,
	admission: Uuid,
	attachment: Uuid,
	message: Uuid,
}

impl AttachmentFetch<'_> {
	async fn part(&self, offset: u64) -> Result<Option<AttachmentPart>> {
		let response: Value = match crate::authorization::peer::authority_request(
			self.federation,
			&self.sender,
			&self.home_node,
			"/thread-attachment/1/fetch",
			&json!({
				"grant_id": self.grant,
				"admission_id": self.admission,
				"attachment_id": self.attachment,
				"offset": offset,
			}),
		)
		.await
		{
			Ok(value) => value,
			Err(Error::ForbiddenBecause(_) | Error::Unauthorized | Error::NotFound(_)) => {
				return Ok(None);
			}
			Err(error) => return Err(error),
		};
		decode_attachment_part(response, self.message, offset).map(Some)
	}
}

fn decode_attachment_part(
	response: Value,
	message_id: Uuid,
	offset: u64,
) -> Result<AttachmentPart> {
	use base64::Engine as _;
	let invalid = || {
		Error::upstream(
			aidash_application::upstream::Service::Federation,
			"read attachment",
			"invalid attachment response",
		)
	};
	let text = |key: &str| {
		response[key]
			.as_str()
			.map(str::to_owned)
			.ok_or_else(invalid)
	};
	let encoded = response["content_base64"].as_str().ok_or_else(invalid)?;
	if encoded.len() > 4 * (4 * 1024 * 1024usize).div_ceil(3) {
		return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
	}
	let bytes = base64::engine::general_purpose::STANDARD
		.decode(encoded)
		.map_err(|_| invalid())?;
	if bytes.len() > 4 * 1024 * 1024 {
		return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
	}
	let size = response["size_bytes"].as_u64().ok_or_else(invalid)?;
	let next_offset = match &response["next_offset"] {
		Value::Null => None,
		value => Some(value.as_u64().ok_or_else(invalid)?),
	};
	let end = offset
		.checked_add(bytes.len() as u64)
		.ok_or_else(|| Error::Conflict("OBJECT_INTEGRITY".into()))?;
	if response["message_id"] != json!(message_id)
		|| response["offset"].as_u64() != Some(offset)
		|| end > size
		|| next_offset
			.is_some_and(|next| next != end || next >= size || bytes.len() < MIN_ATTACHMENT_PART)
		|| (next_offset.is_none() && end != size)
	{
		return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
	}
	Ok(AttachmentPart {
		filename: text("filename")?,
		media_type: text("media_type")?,
		size,
		sha256: text("sha256")?,
		bytes,
		next_offset,
	})
}

/// The least a part other than the last carries, so a whole of `size` bytes
/// takes at most `size / MIN_ATTACHMENT_PART + 1` requests. The Home sends
/// 4 MiB parts.
const MIN_ATTACHMENT_PART: usize = 1024 * 1024;

fn same_whole(first: &AttachmentPart, part: &AttachmentPart) -> bool {
	part.filename == first.filename
		&& part.media_type == first.media_type
		&& part.size == first.size
		&& part.sha256 == first.sha256
}

/// Only metadata and the rolling digest survive the next peer request.
#[derive(Default)]
struct AttachmentCheck {
	first: Option<AttachmentPart>,
	digest: sha2::Sha256,
	size: u64,
}
impl AttachmentCheck {
	fn accept(
		&mut self,
		mut part: AttachmentPart,
		expected: &str,
		media: Option<(&str, u64)>,
	) -> Result<Vec<u8>> {
		use sha2::Digest as _;
		if part.sha256 != expected
			|| self
				.first
				.as_ref()
				.is_some_and(|first| !same_whole(first, &part))
			|| media.is_some_and(|(kind, size)| kind != part.media_type || size != part.size)
		{
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		if self.first.is_none() && media.is_some() {
			aidash_domain::provider::validate_media_header(&part.media_type, &part.bytes)?;
		}
		let bytes = std::mem::take(&mut part.bytes);
		self.size = self
			.size
			.checked_add(bytes.len() as u64)
			.filter(|size| *size <= part.size)
			.ok_or_else(|| Error::Conflict("OBJECT_INTEGRITY".into()))?;
		self.digest.update(&bytes);
		self.first.get_or_insert(part);
		Ok(bytes)
	}
	fn finish(self) -> Result<(String, String)> {
		use sha2::Digest as _;
		let first = self
			.first
			.ok_or_else(|| Error::Conflict("OBJECT_INTEGRITY".into()))?;
		if self.size != first.size || format!("{:x}", self.digest.finalize()) != first.sha256 {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		Ok((first.filename, first.media_type))
	}
}

#[cfg(test)]
fn join_attachment_parts(
	parts: Vec<AttachmentPart>,
	expected: &str,
) -> Result<(String, String, Vec<u8>)> {
	let mut check = AttachmentCheck::default();
	let mut bytes = Vec::new();
	for part in parts {
		bytes.extend(check.accept(part, expected, None)?);
	}
	let (filename, kind) = check.finish()?;
	Ok((filename, kind, bytes))
}

#[derive(Clone)]
pub struct Federation {
	pub sandbox: aidash_runtime::sandbox::Sessions,
	pub store: Store,
	pub registry: Registry,
	pub config: Config,
	pub client: reqwest::Client,
	pub notify: std::sync::Arc<tokio::sync::Notify>,
}

/// Everything a `Federation` holds except its `Store`. A `Store` holds this
/// once a server has bound it (#751), so a caller holding only a `Store`
/// reaches the in-process handlers of the other Nodes of this Deployment.
/// `Federation` contains `Store`, so the `Store` cannot hold a `Federation`
/// without a cycle; none of these fields holds a `Store`.
#[derive(Clone)]
pub struct InProcess {
	pub sandbox: aidash_runtime::sandbox::Sessions,
	pub registry: Registry,
	pub config: Config,
	pub client: reqwest::Client,
	pub notify: std::sync::Arc<tokio::sync::Notify>,
}

impl InProcess {
	/// The `Federation` of `store` and these handlers.
	pub fn federation(&self, store: Store) -> Federation {
		Federation {
			sandbox: self.sandbox.clone(),
			store,
			registry: self.registry.clone(),
			config: self.config.clone(),
			client: self.client.clone(),
			notify: self.notify.clone(),
		}
	}
}

impl Federation {
	/// Bind the data connections together so callbacks and Registry reads
	/// follow the same placement as the request transaction.
	pub(crate) async fn in_cell(&self, cell: &str) -> Result<Self> {
		let mut runtime = self.clone();
		if cell == "default" {
			return Ok(runtime);
		}
		let pools = self.store.cells.named(cell).await?;
		let work = pools
			.work
			.clone()
			.with_dashboard_policy(self.store.pool.dashboard_policy())
			.with_journal_cache(self.store.journal_cache.clone());
		runtime.registry = runtime.registry.with_pool(work.clone());
		runtime.store.control_pool = pools
			.control
			.clone()
			.with_dashboard_policy(self.store.control_pool.dashboard_policy());
		runtime.store.process_recovery_pool = Some(pools.recovery.clone());
		runtime.store.restoration_pool = work.clone();
		runtime.store.pool = work;
		runtime.store.in_process = Default::default();
		Ok(runtime.bind_in_process())
	}

	/// Route a Tenant-wide operation to the Tenant's authoritative home Cell
	/// when running on the API server; workers have only their local Cell pool
	/// and must verify [`crate::database::cells::Cells::require_local_tenant_home`]
	/// before mutating Tenant-wide state.
	pub(crate) async fn tenant_home(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
	) -> Result<Self> {
		if !self.store.cells.is_directory() {
			return Ok(self.clone());
		}
		let home = crate::database::cells::resolve(
			outside,
			&self.store.pool,
			tenant,
			crate::database::cells::Data::Tenant,
		)
		.await?
		.cell;
		self.in_cell(&home).await
	}

	/// Keep protocol work on the pool available to callers holding Work connections.
	pub(crate) fn using_control_pool(&self) -> Self {
		let mut runtime = self.clone();
		runtime.store.pool = runtime.store.control_pool.clone();
		runtime
	}

	/// Let every clone of this Federation's `Store` reach the other Nodes of
	/// its Deployment. The first binding wins; a second is ignored.
	pub fn bind_in_process(self) -> Self {
		let _ = self.store.in_process.set(InProcess {
			sandbox: self.sandbox.clone(),
			registry: self.registry.clone(),
			config: self.config.clone(),
			client: self.client.clone(),
			notify: self.notify.clone(),
		});
		self
	}

	pub async fn admit_run_message(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		sender: &str,
		content: &str,
		key: &str,
		limit: usize,
	) -> Result<()> {
		aidash_application::federation::run_messages::admit(
			outside,
			&crate::bootstrap::execution_message_scope(self, run),
			sender,
			content,
			key,
			limit,
		)
		.await
		.map_err(Into::into)
	}
	pub async fn acknowledge_run_messages(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<()> {
		aidash_application::federation::run_messages::acknowledge_observed(
			outside,
			&crate::bootstrap::run_message_scope(self, &run.metadata()),
		)
		.await
		.map_err(Into::into)
	}
	/// Explicit cancellation or failure supersedes any still-unobserved
	/// correction. Consume the home fences in the same task-row transaction as
	/// the terminal transition so a legacy completion cannot enter between them.
	pub async fn transition_terminal_run_messages(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		target: TaskStatus,
	) -> Result<Task> {
		self.transition_terminal_metadata(outside, &run.metadata(), target, None, None)
			.await
	}
	pub async fn require_terminal_safe_delivery(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<()> {
		aidash_application::federation::run_messages::require_terminal_safe_delivery(
			outside,
			&crate::bootstrap::run_message_scope(self, &run.metadata()),
		)
		.await
		.map_err(Into::into)
	}
	pub async fn run_message_limit(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<usize> {
		aidash_application::execution::headroom::message_limit(
			&crate::bootstrap::execution_headroom(self, outside),
			&run.metadata(),
		)
		.await
		.map_err(Into::into)
	}

	/// Size an input inside the transaction that admits it (ADR 0260). `run`
	/// is read on `tx`, which is scoped to the Run's Tenant.
	pub(crate) async fn message_limit_in(
		&self,
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		run: &Run,
	) -> Result<usize> {
		aidash_application::execution::headroom::message_limit(
			&super::super::repositories::headroom::Borrowed::new(self, run, tx),
			&run.metadata(),
		)
		.await
		.map_err(Into::into)
	}

	pub(crate) async fn run_media_input_routes(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &RunMetadata,
	) -> Result<Vec<Vec<String>>> {
		aidash_application::execution::headroom::media_routes(
			&crate::bootstrap::execution_headroom(self, outside),
			run,
		)
		.await
		.map_err(Into::into)
	}

	pub async fn deliver_run_messages(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<()> {
		self.deliver_run_message_metadata(outside, &run.metadata())
			.await
	}

	pub async fn reconcile_run_messages(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<()> {
		aidash_application::federation::run_messages::reconcile(
			outside,
			&crate::bootstrap::execution_message_scope(self, run),
		)
		.await
		.map_err(Into::into)
	}

	pub(crate) async fn historical_run_message_batch(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<Vec<(String, Message)>> {
		aidash_application::federation::run_messages::historical_batch(
			outside,
			&crate::bootstrap::run_message_scope(self, &run.metadata()),
		)
		.await
		.map_err(Into::into)
	}
	pub async fn recover_historical_run_message(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		key: &str,
		content: &str,
	) -> Result<bool> {
		aidash_application::federation::run_messages::recover_historical(
			outside,
			&crate::bootstrap::execution_message_scope(self, run),
			key,
			content,
		)
		.await
		.map_err(Into::into)
	}

	/// Reuse process pools when moving work to an embedded worker.
	pub async fn for_workers(&self) -> Result<Self> {
		let store = self.store.isolated_pool().await?;
		Ok(Self {
			registry: Registry::new(store.pool.clone(), &store.deployment)?
				.with_keyless_origins(store.keyless.clone()),
			store,
			..self.clone()
		})
	}
	pub async fn for_recovery(&self) -> Result<Self> {
		let store = self.store.recovery_pool().await?;
		Ok(Self {
			registry: Registry::new(store.pool.clone(), &store.deployment)?
				.with_keyless_origins(store.keyless.clone()),
			store,
			..self.clone()
		})
	}
	pub async fn for_runtime_workers(&self) -> Result<Self> {
		let store = self.store.worker_pool().await?;
		Ok(Self {
			registry: Registry::new(store.pool.clone(), &store.deployment)?
				.with_keyless_origins(store.keyless.clone()),
			store,
			..self.clone()
		})
	}

	/// The Tenant that holds `node`, from the Deployment-wide record of Node names.
	pub(crate) async fn node_tenant_of(
		&self,
		outside: &mut aidash_application::OutsideTx,
		node: &aidash_domain::nodes::NodeName,
	) -> Result<aidash_domain::tenancy::TenantName> {
		let holder = self
			.store
			.pool
			.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
				crate::apps::identity::repositories::node_registrations::name_tenant(
					tx,
					node.as_str(),
				)
				.await
			})
			.await?
			.ok_or_else(|| Error::NotFound("node not found".into()))?;
		Ok(aidash_domain::tenancy::TenantName::new(holder)?)
	}
	/// The Tenant that holds the Node at `address`, or `None` when the address
	/// is not a Node of this Deployment.
	pub(crate) async fn tenant_of_node_address(
		&self,
		outside: &mut aidash_application::OutsideTx,
		address: &str,
	) -> Result<Option<String>> {
		let Ok(address) = aidash_domain::nodes::NodeAddress::parse(address) else {
			return Ok(None);
		};
		if address.deployment != self.config.deployment {
			return Ok(None);
		}
		self.store
			.control_pool
			.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
				crate::apps::identity::repositories::node_registrations::name_tenant(
					tx,
					address.node.as_str(),
				)
				.await
			})
			.await
	}
	/// The sender's way to `node`, or `Unauthorized` when it has none.
	///
	/// Callers send to several Nodes at once from one task, so each lookup runs
	/// its transaction on a task of its own (ADR 0220, ADR 0234).
	pub async fn route(&self, sender: &Sender, node: &str) -> Result<Route> {
		let (runtime, sender, node) = (self.clone(), sender.clone(), node.to_owned());
		crate::database::provider_io::try_isolated_root(move |outside| {
			Box::pin(async move {
				let own = &runtime.config.deployment;
				let scope = TenancyScope::Tenant(sender.tenant.clone());
				runtime
					.store
					.pool
					.atomic_with(outside, &scope, async |tx| {
						routes::route_to(tx, own, &sender, &node, false).await
					})
					.await
			})
		})
		.await
		.map_err(route_draining)??
		.ok_or_else(routes::unregistered)
	}
	/// Delivery of an immutable durable obligation may outlive its sending Node.
	pub(crate) async fn route_delivery(
		&self,
		sender: &Sender,
		node: &str,
		request: &aidash_application::federation::inbound::RequestDigest<'_>,
	) -> Result<Route> {
		let target =
			aidash_domain::nodes::NodeAddress::parse(node).map_err(|_| routes::unregistered())?;
		let pool = if super::inbound::is_transaction_protocol(request) {
			self.store.control_pool.clone()
		} else {
			self.store.pool.clone()
		};
		let (own, sender) = (self.config.deployment.clone(), sender.clone());
		let (method, path) = (request.method.to_owned(), request.path.to_owned());
		let body = request.body.to_vec();
		// On a task of its own, as in `route`: a submission sends to every
		// participant at once while its own transaction is open.
		crate::database::provider_io::try_isolated_root(move |outside| {
			Box::pin(async move {
				let request = aidash_application::federation::inbound::RequestDigest {
					method: &method,
					path: &path,
					body: &body,
				};
				let scope = TenancyScope::Tenant(sender.tenant.clone());
				pool.atomic_with(outside, &scope, async |tx| {
					routes::route_delivery(tx, &own, &sender, &target, &request).await
				})
				.await
			})
		})
		.await
		.map_err(route_draining)??
		.ok_or_else(routes::unregistered)
	}
	/// Every Node the sender addresses.
	pub async fn routes(
		&self,
		outside: &mut aidash_application::OutsideTx,
		sender: &Sender,
	) -> Result<Vec<Route>> {
		self.store
			.pool
			.atomic_with(
				outside,
				&TenancyScope::Tenant(sender.tenant.clone()),
				async |tx| routes::all(tx, &self.config.deployment, sender, false).await,
			)
			.await
	}
	pub async fn request<T: DeserializeOwned>(
		&self,
		sender: &Sender,
		node: &str,
		method: Method,
		path: &str,
		body: Option<&Value>,
	) -> Result<T> {
		crate::bootstrap::federation(self, sender)
			.request(node, method.as_str(), path, body)
			.await
			.map_err(Into::into)
	}
}

// All worker operations use this single home-node boundary.
#[derive(Clone)]
pub struct Home {
	pub federation: Federation,
	pub run: RunMetadata,
	included_input_seq: i64,
	execution: Option<Run>,
	pub(crate) authority: Option<crate::authorization::execution::WorkerAuthority>,
	/// The authority a Run executing for another Home holds on this Node (ADR 0139): its mapped
	/// subject within the Remote Grant. It acts only on this Node's own tables, so core tools and
	/// Subnodes use it; every call that would act on the Home's Thread still goes to the Home
	/// as a command, so it never fills `authority`.
	pub(crate) receiver: Option<crate::authorization::execution::WorkerAuthority>,
	/// The Run revision of the last checkpoint this step saved, 0 before the
	/// first. `run` keeps the revision the step began with.
	checkpointed: std::sync::Arc<std::sync::atomic::AtomicI64>,
}

impl Home {
	/// The scope of every local transaction for this Run: its authority's
	/// Tenant, or otherwise the Run's Tenant found by id.
	pub(crate) async fn tenancy(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<TenancyScope> {
		match &self.authority {
			Some(authority) => authority.tenancy().await,
			None => {
				self.federation
					.store
					.run_tenancy(outside, self.run.id)
					.await
			}
		}
	}
	pub async fn human_request(
		&self,
		outside: &mut aidash_application::OutsideTx,
		kind: &str,
		prompt: &str,
		key: &str,
	) -> Result<HumanRequest> {
		let scope = self.tenancy(outside).await?;
		if self.local() {
			// A member of a remote Run's Subnode cannot ask the Home's person, and asking a
			// person of this Tenant instead would put the question to the wrong one.
			let remote_member = self
				.federation
				.store
				.pool
				.atomic_with(outside, &scope, async |tx| {
					crate::apps::execution::repositories::operations::remote_tools::is_remote_member(
						tx,
						self.run.id,
					)
					.await
				})
				.await?;
			if remote_member {
				return Err(Error::ToolRefused(
					aidash_domain::coordination::Refusal::Subnode(
						aidash_domain::subnodes::Refusal::RemoteMemberCannotAskPerson,
					)
					.refused(),
				));
			}
			let run = self.execution.as_ref().ok_or(Error::Internal(
				"a Run Home without an execution asked a person".into(),
			))?;
			self.federation
				.store
				.human_request(&scope, run, kind, prompt, key)
				.await
		} else {
			let request: HumanRequest = self
				.command(
					outside,
					"human_request",
					json!({"run_id":self.run.id,"kind":kind,"prompt":prompt,"key":key}),
				)
				.await?;
			if crate::authorization::peer::admission::run_grant(
				outside,
				&self.federation.store,
				&self.run,
			)
			.await?
			.is_none()
			{
				self.federation
					.store
					.cache_home_human(
						&scope,
						self.execution.as_ref().ok_or(Error::Internal(
							"a Run Home without an execution cached a request".into(),
						))?,
						&request,
						key,
					)
					.await?;
			}
			Ok(request)
		}
	}
	pub async fn human_request_by_id(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<HumanRequest> {
		let scope = self.tenancy(outside).await?;
		if self.local() {
			self.federation.store.human_request_by_id(&scope, id).await
		} else {
			self.command(outside, "human_read", json!({"run_id":self.run.id,"id":id}))
				.await
		}
	}
	/// Answer a Home request on the Run's own behalf: `system` locally, this
	/// node through the delegated route.
	pub async fn close_human_request(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		response: Value,
	) -> Result<HumanRequest> {
		if self.local() {
			let scope = self.tenancy(outside).await?;
			self.federation
				.store
				.close_human_request(&scope, id, response)
				.await
		} else {
			self.answer_home_human(outside, id, response).await
		}
	}
	pub(crate) async fn answer_home_human(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		response: Value,
	) -> Result<HumanRequest> {
		self.command(
			outside,
			"human_answer",
			json!({"run_id":self.run.id,"id":id,"response":response}),
		)
		.await
	}

	pub fn new(federation: Federation, run: Run) -> Self {
		Self {
			federation,
			included_input_seq: run.included_input_seq(),
			run: run.metadata(),
			execution: Some(run),
			authority: None,
			receiver: None,
			checkpointed: Default::default(),
		}
	}
	pub(crate) fn with_authority(
		mut self,
		authority: Option<crate::authorization::execution::WorkerAuthority>,
	) -> Self {
		self.authority = authority;
		self
	}
	/// Carry the receiving Node's authority of a Run executing for another Home.
	pub(crate) fn with_receiver_authority(
		mut self,
		receiver: Option<crate::authorization::execution::WorkerAuthority>,
	) -> Self {
		self.receiver = receiver;
		self
	}
	/// Follow the checkpoints that the step saves, so that a settlement is
	/// checked against the revision the same worker saved last.
	pub(crate) fn with_checkpointed(
		mut self,
		checkpointed: std::sync::Arc<std::sync::atomic::AtomicI64>,
	) -> Self {
		self.checkpointed = checkpointed;
		self
	}
	/// The Run as the worker that settles it knows it.
	fn settling_writer(&self) -> RunMetadata {
		let mut writer = self.run.clone();
		writer.revision = writer
			.revision
			.max(self.checkpointed.load(std::sync::atomic::Ordering::Acquire));
		writer
	}
	/// The authority core tools and Subnode operations run under: the local Run's own, or the
	/// receiver authority of a Run executing for another Home.
	pub(crate) fn tool_authority(
		&self,
	) -> Option<&crate::authorization::execution::WorkerAuthority> {
		self.authority.as_ref().or(self.receiver.as_ref())
	}
	pub async fn discover(
		&self,
		outside: &mut aidash_application::OutsideTx,
		search: &Search,
	) -> Result<Discovery> {
		let Some(authority) = &self.authority else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::LocalRunOnly,
			));
		};
		authority.discover(outside, &self.federation, search).await
	}
	/// Discovery as a model sees it. A Run started by a Remote Grant discovers
	/// through its Home, the Node every Task it hands on is granted from
	/// (#654, ADR 0109); only cards come back.
	pub async fn discover_cards(
		&self,
		outside: &mut aidash_application::OutsideTx,
		search: &Search,
	) -> Result<aidash_domain::federation::DiscoveryCards> {
		self.discover_cards_on(outside, search, None).await
	}

	pub(crate) async fn discover_cards_on(
		&self,
		outside: &mut aidash_application::OutsideTx,
		search: &Search,
		target: Option<&aidash_domain::nodes::NodeAddress>,
	) -> Result<aidash_domain::federation::DiscoveryCards> {
		if self.run.agent_id == aidash_domain::tool::conductor::ID {
			let authority = match self.receiving_card(outside).await? {
				Some((authority, _)) => authority,
				None => self.authority.as_ref().ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::LocalRunOnly,
				))?,
			};
			return Ok(aidash_domain::federation::DiscoveryCards::from(
				&authority
					.discover_for_conductor(outside, &self.federation, search, target)
					.await?,
			));
		}
		if target.is_some() {
			return Err(Error::Invalid(
				"Node-scoped discovery is available to a Conductor.".into(),
			));
		}
		if crate::authorization::peer::admission::run_grant(
			outside,
			&self.federation.store,
			&self.run,
		)
		.await?
		.is_some()
		{
			return self
				.command(outside, "discover", json!({"search": search}))
				.await;
		}
		Ok(aidash_domain::federation::DiscoveryCards::from(
			&self.discover(outside, search).await?,
		))
	}
	pub fn owner(&self) -> String {
		self.run
			.executor_subject(self.federation.config.deployment.as_str())
	}
	pub fn local(&self) -> bool {
		self.run
			.is_local(self.federation.config.deployment.as_str())
	}
	/// The Node at which this remote Run executes, as the Home's callbacks are
	/// sent from it. A callback acts as the Node and names no subject.
	pub(crate) async fn admitted_sender(
		&self,
		outside: &mut aidash_application::OutsideTx,
		operation: &str,
		data: &Value,
	) -> Result<Sender> {
		Ok(self.admitted_origin(outside, operation, data).await?.0)
	}

	async fn admitted_origin(
		&self,
		outside: &mut aidash_application::OutsideTx,
		operation: &str,
		data: &Value,
	) -> Result<(
		Sender,
		Option<aidash_domain::federation::execution::node_handoff::NodeHandoff>,
	)> {
		let scope = self.tenancy(outside).await?;
		let tenant = scope
			.tenant_name()
			.ok_or(Error::Internal("a Run Home has no Tenant scope".into()))?
			.clone();
		let (node, handoff): (String, Option<Value>) = self
			.federation
			.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				use reinhardt::query::{
					Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
				};
				home_commands::require_in(tx, tenant.as_str(), &self.run, operation, data).await?;
				let sql = Query::select()
					.column(Alias::new("node"))
					.expr_as(
						Expr::cust("description -> 'node_handoff'"),
						Alias::new("handoff"),
					)
					.from(Alias::new("authorization_remote_admissions"))
					.and_where(Expr::col("id").eq(Expr::value(self.run.id)))
					.to_string(PostgresQueryBuilder);
				let row = crate::database::native::query(&sql)
					.fetch_optional(&mut *tx)
					.await?
					.ok_or(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					))?;
				Ok((row.try_get("node")?, row.try_get("handoff")?))
			})
			.await?;
		Ok((
			Sender {
				tenant,
				node: Some(aidash_domain::nodes::NodeName::parse(&node)?),
				subject: None,
			},
			handoff
				.filter(|h| !h.is_null())
				.map(serde_json::from_value)
				.transpose()?,
		))
	}
	async fn attachment_fetch(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		message_id: Uuid,
	) -> Result<Option<AttachmentFetch<'_>>> {
		use crate::authorization::peer::admission::run_grant;
		use aidash_application::ports::authorization::peer::PeerAdmissionRecords as _;
		let parent_run;
		let run = if self.local() {
			let Some(parent) = self.confirmed_input_home(outside, "attachment", id).await? else {
				return Ok(None);
			};
			parent_run = parent.run;
			&parent_run
		} else {
			&self.run
		};
		let grant = match run_grant(outside, &self.federation.store, run).await {
			Ok(Some(grant)) => grant,
			Ok(None)
			| Err(Error::ForbiddenBecause(_) | Error::Unauthorized | Error::NotFound(_)) => {
				return Ok(None);
			}
			Err(error) => return Err(error),
		};
		let Some(record) = crate::bootstrap::peer_admission_records(&self.federation.store)
			.record(outside, run.id)
			.await?
		else {
			return Ok(None);
		};
		if record.grant_id != grant || record.source_node != run.home_node {
			return Ok(None);
		}
		let sender = Sender {
			tenant: aidash_domain::tenancy::TenantName::new(&record.tenant)?,
			node: Some(record.node),
			subject: Some(
				record
					.subject_chain
					.first()
					.cloned()
					.ok_or(Error::Internal(
						"an admission record has no subject chain".into(),
					))?,
			),
		};
		Ok(Some(AttachmentFetch {
			federation: &self.federation,
			sender,
			home_node: run.home_node.clone(),
			grant,
			admission: run.id,
			attachment: id,
			message: message_id,
		}))
	}

	/// A Thread record can be visible under the grant even when the Home has
	/// no Peer Mapping for the attachment fetch. Request the empty range at
	/// EOF to check that authority before building the model request. The
	/// opener still fetches every byte under fresh authority (ADR 0108, 0246).
	pub(crate) async fn thread_attachment_available(
		&self,
		outside: &mut aidash_application::OutsideTx,
		selection: &aidash_domain::media::ThreadAttachmentSelection,
		media_type: &str,
		size: u64,
	) -> Result<bool> {
		let Some(fetch) = self
			.attachment_fetch(outside, selection.attachment_id, selection.message_id)
			.await?
		else {
			return Ok(false);
		};
		let Some(part) = fetch.part(size).await? else {
			return Ok(false);
		};
		if part.size != size
			|| part.media_type != media_type
			|| part.sha256 != selection.expected_digest
		{
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		Ok(true)
	}

	/// Fetch an immutable attachment from the direct Home without caching it.
	pub(crate) async fn thread_attachment(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		message_id: Uuid,
		expected_digest: &str,
	) -> Result<Option<(String, String, Vec<u8>)>> {
		let mut bytes = Vec::new();
		let result = self
			.write_thread_attachment(outside, id, message_id, expected_digest, None, &mut bytes)
			.await?;
		Ok(result.map(|(filename, kind)| (filename, kind, bytes)))
	}
	pub(crate) async fn write_thread_attachment(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		message_id: Uuid,
		expected_digest: &str,
		media: Option<(&str, u64)>,
		writer: &mut (dyn tokio::io::AsyncWrite + Unpin + Send),
	) -> Result<Option<(String, String)>> {
		use tokio::io::AsyncWriteExt as _;
		let Some(fetch) = self.attachment_fetch(outside, id, message_id).await? else {
			return Ok(None);
		};
		// An attachment of any size arrives in parts (#1168 decision 13). Each
		// part must agree with the first about the whole and continue where the
		// last ended, so a Home cannot grow the transfer as it goes.
		let mut check = AttachmentCheck::default();
		let mut offset = Some(0_u64);
		while let Some(at) = offset {
			let Some(part) = fetch.part(at).await? else {
				return Ok(None);
			};
			offset = part.next_offset;
			let bytes = check.accept(part, expected_digest, media)?;
			writer
				.write_all(&bytes)
				.await
				.map_err(|e| Error::Unavailable(format!("attachment write failed: {e}")))?;
			writer
				.flush()
				.await
				.map_err(|e| Error::Unavailable(format!("attachment flush failed: {e}")))?;
		}
		check.finish().map(Some)
	}
	pub(crate) async fn command<T: DeserializeOwned>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		op: &str,
		data: Value,
	) -> Result<T> {
		let preflight = async {
			let grant = crate::authorization::peer::admission::run_grant(
				outside,
				&self.federation.store,
				&self.run,
			)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?;
			let (mut sender, handoff) = self.admitted_origin(outside, op, &data).await?;
			// Delivery evidence needs both the grant and the recipient's
			// live mapping (ADR 0212). Other callbacks act as the Node.
			use crate::authorization::remote::execution::queue_deliveries::{
				DECIDE_OPERATION, READ_OPERATION,
			};
			if matches!(op, READ_OPERATION | DECIDE_OPERATION) {
				use aidash_application::ports::authorization::peer::PeerAdmissionRecords as _;
				let record = crate::bootstrap::peer_admission_records(&self.federation.store)
					.record(outside, self.run.id)
					.await?
					.ok_or(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					))?;
				if record.grant_id != grant
					|| record.source_node != self.run.home_node
					|| sender.node.as_ref() != Some(&record.node)
					|| sender.tenant.as_str() != record.tenant
				{
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::WrongScope,
					));
				}
				sender.subject = Some(record.subject_chain.first().cloned().ok_or(
					Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotGranted),
				)?);
			}
			Ok::<_, Error>((grant, sender, handoff))
		}
		.await;
		let (grant, sender, handoff) =
			preflight.map_err(|error| {
				if op == aidash_domain::identity::commands::connections::CALL
					&& !matches!(
						error,
						Error::ForbiddenBecause(_)
							| Error::TenantDeleted
							| Error::Unauthorized | Error::AuthorityRefused(_)
							| Error::Refused(_) | Error::ToolRefused(_)
					) {
					Error::ToolNotDelivered {
						message: "remote execution authority unavailable".into(),
						retry_after: None,
					}
				} else {
					error
				}
			})?;
		let mut command =
			json!({"grant_id":grant,"admission_id":self.run.id,"operation":op,"data":data});
		if let Some(route) = handoff
			&& let (Some(seq), Some(key), Some(trace)) =
				(route.causing_event, route.dedup_key, route.trace_id)
		{
			command["causing_event"] = json!(seq);
			command["dedup_key"] = json!(key);
			command["trace_id"] = json!(trace);
		}
		crate::authorization::peer::authority_request_keeping_not_found(
			&self.federation,
			&sender,
			&self.run.home_node,
			"/scoped/execution/commands",
			&command,
		)
		.await
	}
	pub(crate) async fn optional_command<T: DeserializeOwned>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		op: &str,
		data: Value,
	) -> Result<Option<T>> {
		self.command(outside, op, data).await.map(Some)
	}
	async fn receiving_card(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Option<(&crate::authorization::execution::WorkerAuthority, Task)>> {
		if self.local() || self.run.agent_id != aidash_domain::tool::conductor::ID {
			return Ok(None);
		}
		let authority = self.receiver.as_ref().ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		Ok(Some((
			authority,
			authority.receiving_card(outside, self.run.id).await?,
		)))
	}
	/// Find the direct Home for a pinned input owned by this Run or handed to
	/// its exact Entry Point. Every other record takes the usual local path.
	pub(crate) async fn confirmed_input_home(
		&self,
		outside: &mut aidash_application::OutsideTx,
		kind: &str,
		id: Uuid,
	) -> Result<Option<Self>> {
		use aidash_application::ports::authorization::peer::PeerAdmissionRecords as _;
		if !matches!(kind, "message" | "attachment") {
			return Ok(None);
		}
		let admission = if self.local() {
			let Some(authority) = &self.authority else {
				return Ok(None);
			};
			let Some(admission) = authority.node_input_admission(outside, &self.run).await? else {
				return Ok(None);
			};
			admission
		} else if self.run.agent_id == aidash_domain::tool::conductor::ID {
			self.run.id
		} else {
			return Ok(None);
		};
		let records = crate::bootstrap::peer_admission_records(&self.federation.store);
		let description = records.description(outside, admission).await?;
		let handoff: aidash_domain::federation::execution::node_handoff::NodeHandoff =
			serde_json::from_value(description["node_handoff"].clone())?;
		if handoff.input_record(kind, id).is_none() {
			return Ok(None);
		}
		let tenancy = self.tenancy(outside).await?;
		let run = self
			.federation
			.store
			.run(outside, &tenancy, admission)
			.await?;
		Ok(Some(Self::new(self.federation.clone(), run)))
	}

	async fn confirmed_input_record(
		&self,
		outside: &mut aidash_application::OutsideTx,
		operation: &str,
		kind: &str,
		id: Uuid,
		data: Value,
	) -> Result<Option<Value>> {
		use aidash_application::ports::authorization::peer::PeerAdmissionRecords as _;
		let Some(home) = self.confirmed_input_home(outside, kind, id).await? else {
			return Ok(None);
		};
		let record = crate::bootstrap::peer_admission_records(&home.federation.store)
			.record(outside, home.run.id)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?;
		let mut sender = home.admitted_sender(outside, operation, &data).await?;
		if record.source_node != home.run.home_node {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		sender.subject = Some(
			record
				.subject_chain
				.first()
				.cloned()
				.ok_or(Error::Internal(
					"an admission record has no subject chain".into(),
				))?,
		);
		crate::authorization::peer::authority_request_keeping_not_found(
			&home.federation,
			&sender,
			&home.run.home_node,
			"/scoped/execution/commands",
			&json!({
				"grant_id":record.grant_id,"admission_id":home.run.id,
				"operation":operation,"data":data
			}),
		)
		.await
		.map(Some)
	}

	/// Fetch the bytes through the live source lease before placing them in
	/// the receiving Entry Point's private Task Layer.
	pub(crate) async fn download_confirmed_attachment(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<Option<(Value, Vec<u8>)>> {
		let Some(record) = self
			.confirmed_input_record(
				outside,
				"thread_record",
				"attachment",
				id,
				json!({"kind":"attachment","id":id}),
			)
			.await?
		else {
			return Ok(None);
		};
		let message = serde_json::from_value(record["message_id"].clone())?;
		let digest = record["sha256"]
			.as_str()
			.ok_or(Error::Conflict("OBJECT_INTEGRITY".into()))?;
		let Some((filename, media_type, bytes)) =
			self.thread_attachment(outside, id, message, digest).await?
		else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		};
		if record["attachment"]["filename"] != filename
			|| record["attachment"]["media_type"] != media_type
		{
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		Ok(Some((record, bytes)))
	}

	pub async fn snapshot(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<ThreadSnapshot> {
		if let Some((authority, root)) = self.receiving_card(outside).await? {
			return authority.snapshot(outside, root.thread_id).await;
		}
		let scope = self.tenancy(outside).await?;
		if crate::authorization::peer::admission::run_grant(
			outside,
			&self.federation.store,
			&self.run,
		)
		.await?
		.is_some()
		{
			return self.command(outside, "snapshot", json!({})).await;
		}
		if let Some(authority) = &self.authority {
			authority.snapshot(outside, self.run.thread_id).await
		} else if self.local() {
			self.federation
				.store
				.snapshot(outside, &scope, self.run.thread_id)
				.await
		} else {
			let mut snapshot = ThreadSnapshot {
				next_event_cursor: None,
				partial: false,
				thread: self.command(outside, "snapshot_thread", json!({})).await?,
				tasks: self.snapshot_collection(outside, "tasks").await?,
				events: self.snapshot_collection(outside, "events").await?,
				messages: self.snapshot_collection(outside, "messages").await?,
				unconfirmed: vec![],
			};
			snapshot
				.tasks
				.sort_by_key(|item| (item.created_at, item.id));
			snapshot.events.sort_by_key(|item| item.sequence);
			snapshot
				.messages
				.sort_by_key(|item| (item.created_at, item.id));
			Ok(snapshot)
		}
	}
	/// The Thread view the model's observe tool reads: every event.
	pub async fn observation(
		&self,
		outside: &mut aidash_application::OutsideTx,
		offset: usize,
		limit: usize,
	) -> Result<Value> {
		self.observe(outside, offset, limit, None).await
	}
	/// The Thread view a Run's step pins as evidence. It leaves out the
	/// Run's own events, which its history already holds and which every step
	/// renews, so the evidence and its page counts stay put (#942).
	pub async fn step_observation(
		&self,
		outside: &mut aidash_application::OutsideTx,
		offset: usize,
		limit: usize,
	) -> Result<Value> {
		self.observe(outside, offset, limit, Some(self.run.id))
			.await
	}
	async fn observe(
		&self,
		outside: &mut aidash_application::OutsideTx,
		offset: usize,
		limit: usize,
		exclude_run: Option<Uuid>,
	) -> Result<Value> {
		if let Some((authority, root)) = self.receiving_card(outside).await? {
			return authority
				.workspace_observation(outside, root.thread_id, offset, limit, exclude_run)
				.await;
		}
		if let Some(authority) = &self.authority {
			return authority
				.workspace_observation(outside, self.run.thread_id, offset, limit, exclude_run)
				.await;
		}
		if !self.local() {
			let limit = limit.clamp(1, aidash_domain::context::observation::MAX_LIMIT);
			// The home Node knows this Run by the same id (`admission_id`).
			// An older home Node ignores the key and returns every event.
			let mut data = json!({"offset":offset,"limit":limit});
			if let Some(run) = exclude_run {
				data["exclude_run"] = json!(run);
			}
			return self.command(outside, "workspace_observation", data).await;
		}
		let mut snapshot = self.snapshot(outside).await?;
		if let Some(run) = exclude_run {
			aidash_domain::context::observation::without_run_events(&mut snapshot, run);
		}
		Ok(crate::context::observation::project(
			&snapshot, offset, limit,
		))
	}
	/// How many records of each kind to ask another Home for.
	pub(crate) fn remote_observation_limit(limit: usize) -> usize {
		limit.clamp(1, aidash_domain::context::observation::MAX_LIMIT)
	}
	/// The most of another Home's `observation` that `fits`.
	pub(crate) fn fit_remote_observation(
		observation: &Value,
		offset: usize,
		limit: usize,
		mut fits: impl FnMut(usize, &Value) -> Result<bool>,
	) -> Result<Option<(usize, Value)>> {
		for candidate in (1..=limit).rev() {
			let mut output = observation.clone();
			for name in ["tasks", "events", "messages"] {
				output[name]
					.as_array_mut()
					.ok_or_else(|| {
						Error::upstream(
							aidash_application::upstream::Service::Federation,
							"read observation",
							"invalid remote observation",
						)
					})?
					.truncate(candidate);
				let page = &mut output["pages"][name];
				let total = page["total"].as_u64().ok_or_else(|| {
					Error::upstream(
						aidash_application::upstream::Service::Federation,
						"read observation",
						"invalid remote observation",
					)
				})?;
				let end = (offset as u64).saturating_add(candidate as u64).min(total);
				page["limit"] = json!(candidate);
				page["next_offset"] = json!((end < total).then_some(end));
			}
			if fits(candidate, &output)? {
				return Ok(Some((candidate, output)));
			}
		}
		Ok(None)
	}
	pub async fn observation_fitted<F>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		offset: usize,
		limit: usize,
		fits: F,
	) -> Result<Option<(usize, Value)>>
	where
		F: FnMut(usize, &Value) -> Result<bool>,
	{
		if let Some(authority) = &self.authority {
			return authority
				.workspace_observation_fitted(outside, self.run.thread_id, offset, limit, fits)
				.await;
		}
		if !self.local() {
			let limit = Self::remote_observation_limit(limit);
			let observation = self.observation(outside, offset, limit).await?;
			return Self::fit_remote_observation(&observation, offset, limit, fits);
		}
		let snapshot = self.snapshot(outside).await?;
		crate::context::observation::fit_projection(&snapshot, offset, limit, fits)
	}
	/// See `ExecutionHome::prerequisite_status`. A Home answers for the Tasks of
	/// its Thread under the grant of the remote Run.
	pub(crate) async fn prerequisite_status(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<TaskStatus> {
		if self.local()
			&& let Some(authority) = &self.authority
		{
			return authority
				.prerequisite_status(outside, self.run.thread_id, id)
				.await;
		}
		let task: Task =
			serde_json::from_value(self.read_record(outside, "task", &id.to_string()).await?)?;
		Ok(task.status)
	}
	pub async fn read_record(
		&self,
		outside: &mut aidash_application::OutsideTx,
		kind: &str,
		id: &str,
	) -> Result<Value> {
		let record_id = id
			.parse()
			.map_err(|_| Error::Invalid("invalid thread record id".into()))?;
		if let Some(record) = self
			.confirmed_input_record(
				outside,
				"thread_record",
				kind,
				record_id,
				json!({"kind":kind,"id":record_id}),
			)
			.await?
		{
			return Ok(record);
		}
		self.read_unpinned_record(outside, kind, record_id).await
	}

	async fn read_unpinned_record(
		&self,
		outside: &mut aidash_application::OutsideTx,
		kind: &str,
		record_id: Uuid,
	) -> Result<Value> {
		if let Some((authority, root)) = self.receiving_card(outside).await? {
			return authority
				.thread_record(outside, root.thread_id, kind, record_id)
				.await;
		}
		if let Some(authority) = &self.authority {
			return authority
				.thread_record(outside, self.run.thread_id, kind, record_id)
				.await;
		}
		if self.local() {
			let scope = self.tenancy(outside).await?;
			return self
				.federation
				.store
				.thread_record(outside, &scope, self.run.thread_id, kind, record_id)
				.await;
		}
		self.command(
			outside,
			"thread_record",
			json!({"kind":kind,"id":record_id}),
		)
		.await
	}
	/// Return the authorized attachment and whether this Run received it
	/// through a confirmed Node input or a local team delivery (ADR 0191).
	pub(crate) async fn read_tool_attachment(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: &str,
	) -> Result<(Value, bool)> {
		let id = id
			.parse::<Uuid>()
			.map_err(|_| Error::Invalid("invalid thread record id".into()))?;
		let kind = "attachment";
		if let Some(record) = self
			.confirmed_input_record(
				outside,
				"thread_record",
				kind,
				id,
				json!({"kind":kind,"id":id}),
			)
			.await?
		{
			return Ok((record, true));
		}
		if let Some(authority) = &self.authority {
			// Model calls get a corrective message for missing records.
			return authority
				.tool_attachment_record(outside, self.run.thread_id, id)
				.await;
		}
		self.read_unpinned_record(outside, kind, id)
			.await
			.map(|record| (record, false))
	}
	pub async fn read_record_chunk(
		&self,
		outside: &mut aidash_application::OutsideTx,
		kind: &str,
		id: &str,
		offset: usize,
		max_chars: usize,
	) -> Result<Value> {
		let id = id
			.parse::<Uuid>()
			.map_err(|_| Error::Invalid("invalid thread record id".into()))?;
		let data = json!({"kind":kind,"id":id,"offset":offset,"max_chars":max_chars.min(16000)});
		if let Some(chunk) = self
			.confirmed_input_record(outside, "thread_record_chunk", kind, id, data.clone())
			.await?
		{
			return Ok(chunk);
		}
		if let Some((authority, root)) = self.receiving_card(outside).await? {
			let record = authority
				.tool_thread_record(outside, root.thread_id, kind, id)
				.await?;
			return crate::context::observation::chunk_record(
				record,
				kind,
				&id.to_string(),
				offset,
				max_chars,
			);
		}
		if kind == "thread" && id != self.run.thread_id && self.tool_authority().is_some() {
			return self
				.read_subnode_record_chunk(outside, id, kind, &id.to_string(), offset, max_chars)
				.await;
		}
		let scope = self.tenancy(outside).await?;
		if let Some(authority) = &self.authority {
			let record = authority
				.tool_thread_record(outside, self.run.thread_id, kind, id)
				.await?;
			return crate::context::observation::chunk_record(
				record,
				kind,
				&id.to_string(),
				offset,
				max_chars,
			);
		}
		if self.local() {
			let record = self
				.federation
				.store
				.thread_record(outside, &scope, self.run.thread_id, kind, id)
				.await?;
			return crate::context::observation::chunk_record(
				record,
				kind,
				&id.to_string(),
				offset,
				max_chars,
			);
		}
		self.command(outside, "thread_record_chunk", data).await
	}
	pub(crate) async fn read_subnode_record_chunk(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
		kind: &str,
		id: &str,
		offset: usize,
		max_chars: usize,
	) -> Result<Value> {
		let id = id
			.parse::<Uuid>()
			.map_err(|_| Error::Invalid("invalid thread record id".into()))?;
		// The creating Run, remote or not, reads its own Subnode's Thread on this Node.
		let authority = self.tool_authority().ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		let record = authority
			.subnode_thread_record(outside, self.execution_run()?, thread, kind, id)
			.await?;
		crate::context::observation::chunk_record(record, kind, &id.to_string(), offset, max_chars)
	}
	pub(crate) async fn child_summary(
		&self,
		outside: &mut aidash_application::OutsideTx,
		parent: Uuid,
	) -> Result<ChildTaskSummary> {
		if let Some((authority, root)) = self.receiving_card(outside).await? {
			let parent = if parent == self.run.task_id {
				root.id
			} else {
				parent
			};
			return authority
				.thread_child_summary(outside, root.thread_id, parent)
				.await;
		}
		let scope = self.tenancy(outside).await?;
		if let Some(authority) = &self.authority {
			return authority
				.thread_child_summary(outside, self.run.thread_id, parent)
				.await;
		}
		if self.local() {
			return self
				.federation
				.store
				.child_task_summary(outside, &scope, self.run.thread_id, parent)
				.await;
		}
		self.command(outside, "thread_children", json!({"parent_id":parent}))
			.await
	}
	async fn snapshot_collection<T: DeserializeOwned>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		collection: &str,
	) -> Result<Vec<T>> {
		let mut items = vec![];
		let mut after: Option<Uuid> = None;
		loop {
			let page: SnapshotPage = self
				.command(
					outside,
					"snapshot_page",
					json!({"collection":collection,"after":after}),
				)
				.await?;
			items.extend(
				page.items
					.into_iter()
					.map(serde_json::from_value)
					.collect::<std::result::Result<Vec<T>, _>>()?,
			);
			let Some(next) = page.next else {
				return Ok(items);
			};
			if after.is_some_and(|previous| next <= previous) {
				return Err(Error::upstream(
					aidash_application::upstream::Service::Federation,
					"read snapshot",
					"peer snapshot cursor did not advance",
				));
			}
			after = Some(next);
		}
	}
	pub async fn task(&self, outside: &mut aidash_application::OutsideTx) -> Result<Task> {
		let scope = self.tenancy(outside).await?;
		if self.authority.is_some() {
			return serde_json::from_value(
				self.read_record(outside, "task", &self.run.task_id.to_string())
					.await?,
			)
			.map_err(Into::into);
		}
		if self.local() {
			self.federation
				.store
				.task(outside, &scope, self.run.task_id)
				.await
		} else {
			self.command(outside, "task", json!({})).await
		}
	}
	pub async fn claim(
		&self,
		outside: &mut aidash_application::OutsideTx,
		task: &Task,
		agent: &Entry,
	) -> Result<Task> {
		let _scope = self.tenancy(outside).await?;
		if task.owner.as_deref() == Some(&self.owner())
			&& task.status != crate::domain::TaskStatus::Open
		{
			return Ok(task.clone());
		}
		if self.local() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		self.command(
			outside,
			"claim",
			json!({"revision":task.revision,"entry":agent}),
		)
		.await
	}
	pub async fn transition(
		&self,
		outside: &mut aidash_application::OutsideTx,
		next: TaskStatus,
	) -> Result<Task> {
		let scope = self.tenancy(outside).await?;
		let t = self.task(outside).await?;
		if t.status == next {
			return Ok(t);
		}
		if self.local() {
			self.federation
				.store
				.transition(&scope, t.id, t.revision, &self.owner(), next)
				.await
		} else {
			self.command(
				outside,
				"transition",
				json!({"revision":t.revision,"status":next}),
			)
			.await
		}
	}
	pub async fn transition_terminal(
		&self,
		outside: &mut aidash_application::OutsideTx,
		next: TaskStatus,
		through_seq: i64,
	) -> Result<Task> {
		self.transition_terminal_with_reason(outside, next, through_seq, None)
			.await
	}
	pub(crate) async fn send_frozen_terminal_transition(
		&self,
		outside: &mut aidash_application::OutsideTx,
		next: TaskStatus,
		revision: i64,
		through_seq: i64,
		reason: Option<&str>,
		frozen: &FrozenSettlement,
	) -> Result<Option<Task>> {
		// A could_not the Agent declared before the Run failed is how its Task
		// ends, with the Agent's reason (#1848).
		let declared = self
			.run
			.causes
			.terminal_cause
			.as_ref()
			.filter(|cause| cause.kind == aidash_domain::run_state::TerminalKind::CouldNot)
			.map(|cause| cause.detail.clone());
		let mut data = json!({
			"revision":revision,
			"status":next,
			"run_id":self.run.id,
			"keys":[],
			"through_seq":through_seq
		});
		// Only the declared kind crosses the Node boundary (#1848).
		let reason = reason.or_else(|| {
			(next == TaskStatus::Failed && declared.is_some())
				.then(|| aidash_domain::goal::TaskOutcome::CouldNot.as_str())
		});
		if let Some(reason) = reason {
			data["reason"] = json!(reason);
		}
		data["key"] = json!(frozen.request_key());
		frozen.attach(&mut data)?;
		self.optional_command(outside, "run_message_terminal_transition", data)
			.await
	}
	pub(crate) async fn transition_terminal_with_reason(
		&self,
		outside: &mut aidash_application::OutsideTx,
		next: TaskStatus,
		through_seq: i64,
		reason: Option<&str>,
	) -> Result<Task> {
		let scope = self.tenancy(outside).await?;
		if self.local() {
			let task = self.task(outside).await?;
			// A could_not the Agent declared before the Run failed is how its Task
			// ends, with the Agent's reason (#1848).
			let declared = self
				.run
				.causes
				.terminal_cause
				.as_ref()
				.filter(|cause| cause.kind == aidash_domain::run_state::TerminalKind::CouldNot)
				.map(|cause| cause.detail.clone());
			let reason = reason.or_else(|| declared.as_ref().and_then(|detail| detail.as_deref()));
			let could_not = declared
				.clone()
				.filter(|_| next == TaskStatus::Failed)
				.map(|reason| aidash_domain::goal::OutcomeDeclaration {
					outcome: aidash_domain::goal::TaskOutcome::CouldNot,
					reason,
				});
			let store = self.federation.store.clone();
			let owner = self.owner();
			let reason = reason.map(str::to_owned);
			let task_id = task.id;
			let task_revision = task.revision;
			let run_id = self.run.id;
			let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move {
					let ending = Ending {
						evidence: aidash_domain::settlement::AttemptEvidence {
							declared: could_not.as_ref(),
							..Default::default()
						},
						..Default::default()
					};
					store
						.pool
						.scoped_with(outside, &scope, async |tx| {
							let card =
								crate::authorization::execution::conductor::settlement::lock_card(
									tx, task_id,
								)
								.await?;
							let mut ended = store
								.transition_in(tx, task_id, task_revision, &owner, next, &ending)
								.await?;
							if let Some(detail) =
								declared.as_ref().filter(|_| next == TaskStatus::Failed)
							{
								crate::authorization::execution::conductor::settlement::could_not(
									&mut *tx,
									&mut ended,
									detail.clone(),
								)
								.await?;
							}
							crate::authorization::execution::conductor::settlement::failed(
								&store,
								tx,
								card,
								&mut ended,
								Some(run_id),
								reason.as_deref(),
							)
							.await?;
							Ok(ended)
						})
						.await
				})
			})
			.await
			.map_err(|error| Error::Conflict(error.to_string()))?;
			output.apply_refusal_note();
			return output.value;
		}
		let phase = match next {
			TaskStatus::Completed => RunPhase::Completed,
			TaskStatus::Failed => RunPhase::Failed,
			_ => RunPhase::Cancelled,
		};
		let task = match self.task(outside).await {
			Ok(task) => task,
			Err(error @ Error::ForbiddenBecause(_)) => {
				let frozen = self
					.federation
					.store
					.pool
					.atomic_with(outside, &scope, async |tx| {
						terminal::frozen_in(tx, self.run.id, phase).await
					})
					.await?;
				if let Some(frozen) = frozen {
					match self
						.send_frozen_terminal_transition(
							outside,
							next,
							0,
							through_seq,
							reason,
							&frozen,
						)
						.await
					{
						Ok(Some(task)) => return Ok(task),
						Ok(None)
						| Err(
							Error::ForbiddenBecause(_)
							| Error::Unauthorized
							| Error::RemoteSemantic(_),
						) => return Err(error),
						Err(other) => return Err(other),
					}
				}
				return Err(error);
			}
			Err(error) => return Err(error),
		};
		let frozen = self.freeze(outside, phase, None).await?;
		if let Some(task) = self
			.send_frozen_terminal_transition(
				outside,
				next,
				task.revision,
				through_seq,
				reason,
				&frozen,
			)
			.await?
		{
			return Ok(task);
		}
		// A preceding home version has no durable fence table, so there is no
		// split fence-consumption operation to race on that peer.
		self.transition(outside, next).await
	}
	/// Fix how this Run ends and the version the Home hears it in, before the
	/// Home hears anything (ADR 0253 Section 1). A later call returns what the
	/// first one fixed.
	async fn freeze(
		&self,
		outside: &mut aidash_application::OutsideTx,
		phase: RunPhase,
		completion: Option<&aidash_domain::deliverable::Completion>,
	) -> Result<FrozenSettlement> {
		let scope = self.tenancy(outside).await?;
		let store = &self.federation.store;
		let mut tx = store.pool.begin_with(outside, &scope).await?;
		let earlier = terminal::frozen_in(&mut **tx, self.run.id, phase).await?;
		tx.commit().await?;
		if let Some(earlier) = earlier {
			return Ok(earlier);
		}
		let capability: Value = self
			.command(outside, "run_message_delivery_capability", json!({}))
			.await?;
		// The words an Agent or Aidash left on the Run stay on this Node; the
		// Home learns the kind and the typed failure (#1848). A completion
		// already carries the reason the Agent gave the Home.
		let mut causes = self.run.causes.clone();
		if let Some(cause) = causes.terminal_cause.as_mut() {
			cause.detail = None;
		}
		let declared = (completion.is_none()
			&& causes.ended_by() == Some(aidash_domain::run_state::TerminalKind::CouldNot))
		.then_some(aidash_domain::goal::OutcomeDeclaration {
			outcome: aidash_domain::goal::TaskOutcome::CouldNot,
			reason: None,
		});
		let ending = Ending {
			evidence: aidash_domain::settlement::AttemptEvidence {
				causes: Some(&causes),
				completion,
				declared: declared.as_ref(),
				..Default::default()
			},
			message: completion.map(|completion| completion.message_id),
			..Default::default()
		};
		let mut tx = store.pool.begin_with(outside, &scope).await?;
		crate::apps::execution::models::Run::worker_context(&mut **tx).await?;
		let frozen = terminal::freeze_in(
			&mut **tx,
			&self.settling_writer(),
			phase,
			&ending,
			SettlementVersion::advertised(&capability),
		)
		.await?;
		tx.commit().await?;
		Ok(frozen)
	}
	pub(crate) async fn record_goal_verdict(
		&self,
		outside: &mut aidash_application::OutsideTx,
		verdict: &aidash_domain::goal::VerdictRecord,
		revision: aidash_domain::goal::scope::GoalRevision,
	) -> Result<aidash_domain::goal::VerdictRecord> {
		if let Some((_, root)) = self.receiving_card(outside).await? {
			let pool = self.federation.store.pool.clone();
			let scope = self.tenancy(outside).await?;
			let root_id = root.id;
			let verdict = verdict.clone();
			let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move {
					pool.scoped_with(outside, &scope, async |tx| {
						crate::apps::workspaces::repositories::goals::record(
							&mut **tx, root_id, &verdict,
						)
						.await
					})
					.await
				})
			})
			.await
			.map_err(|error| Error::Conflict(error.to_string()))?;
			output.apply_refusal_note();
			output.value?;
		}
		if self.local() {
			let pool = self.federation.store.pool.clone();
			let scope = self.tenancy(outside).await?;
			let task_id = self.run.task_id;
			let verdict = verdict.clone();
			let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move {
					pool.scoped_with(outside, &scope, async |tx| {
						crate::apps::workspaces::repositories::goals::record_at(
							&mut **tx, task_id, &verdict, revision,
						)
						.await
					})
					.await
				})
			})
			.await
			.map_err(|error| Error::Conflict(error.to_string()))?;
			output.apply_refusal_note();
			output.value
		} else {
			self.command(
				outside,
				"goal_verdict",
				aidash_domain::identity::commands::goal_verdict(self.run.id, verdict, revision),
			)
			.await
		}
	}
	pub async fn complete(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		completion: &aidash_domain::deliverable::Completion,
		abandon: &[Uuid],
	) -> Result<aidash_domain::deliverable::Completion> {
		self.complete_prepared(outside, key, completion, abandon, None)
			.await
	}
	pub(crate) async fn complete_prepared(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		completion: &aidash_domain::deliverable::Completion,
		abandon: &[Uuid],
		prepared: Option<
			std::sync::Arc<crate::apps::execution::repositories::task_pods::fold::gate::Prepared>,
		>,
	) -> Result<aidash_domain::deliverable::Completion> {
		if self.local() {
			let scope = self.tenancy(outside).await?;
			// Retain `task.complete` and `task.abandon` policy locks through the
			// local completion transaction so a concurrent revocation cannot commit
			// between the earlier authorization phase and `complete_from_worker`.
			let completion_call = if let Some(authority) = &self.authority {
				let mut call = authority.hold_for_adoption(outside).await?;
				let checked = async {
					let access = call.access_mut()?;
					let task = access.task_read(self.run.task_id).await?;
					let resource = access.task_resource(&task).await?;
					access.require(&resource, "task.complete").await?;
					for child_id in abandon {
						let child = access.task_read(*child_id).await?;
						let resource = access.task_resource(&child).await?;
						access.require(&resource, "task.abandon").await?;
					}
					Ok(())
				}
				.await;
				if let Err(error) = checked {
					return call.end(Err(error)).await;
				}
				Some(call)
			} else {
				None
			};
			let ended = self
				.federation
				.store
				.complete_from_worker(
					&scope,
					self.run.task_id,
					self.run.id,
					&self.owner(),
					key,
					completion,
					self.authority.is_some(),
					abandon,
					prepared,
				)
				.await;
			if let Some(call) = completion_call {
				call.end(Ok(())).await?;
			}
			let (task, message) = match ended {
				Ok(ended) => ended,
				Err(crate::store::Settling::Failed(error)) => return Err(error),
				Err(crate::store::Settling::Card(card)) => {
					crate::apps::execution::repositories::settle::start(
						self.federation.clone(),
						scope,
						card,
					);
					return Err(Error::Settling);
				}
			};
			let f_dispatch = self.federation.clone();
			let scope_dispatch = scope.clone();
			let thread_id = task.thread_id;
			if let Some(authority) = &self.authority {
				authority
					.outside_transaction(outside, async |_outside| {
						let settled =
							crate::database::provider_io::try_isolated_root(move |outside| {
								Box::pin(async move {
									crate::authorization::execution::conductor::work_queues::dispatch_pending_for_thread(
										outside,
										&f_dispatch,
										&scope_dispatch,
										thread_id,
									)
									.await
								})
							})
							.await;
						match settled {
							Ok(Ok(())) => {}
							Ok(Err(error)) => {
								tracing::warn!(task = %task.id, %error, "failed to dispatch next Work Queue batch");
							}
							Err(error) => {
								tracing::warn!(task = %task.id, %error, "failed to dispatch next Work Queue batch");
							}
						}
					})
					.await?;
			} else {
				match crate::database::provider_io::try_isolated_root(move |outside| {
					Box::pin(async move {
						crate::authorization::execution::conductor::work_queues::dispatch_pending_for_thread(
								outside,
								&f_dispatch,
								&scope_dispatch,
								thread_id,
							)
							.await
					})
				})
				.await
				{
					Ok(Ok(())) => {}
					Ok(Err(error)) => {
						tracing::warn!(task = %task.id, %error, "failed to dispatch next Work Queue batch");
					}
					Err(error) => {
						tracing::warn!(task = %task.id, %error, "failed to dispatch next Work Queue batch");
					}
				}
			}
			Ok(message)
		} else {
			let phase = if completion.failed() {
				RunPhase::Failed
			} else {
				RunPhase::Completed
			};
			// Only the worker's frozen replay may lack a live receiver step.
			if self.run.agent_id == aidash_domain::tool::conductor::ID && self.receiver.is_none() {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				));
			}
			let frozen = self.freeze(outside, phase, Some(completion)).await?;
			self.send_frozen_complete(outside, key, completion, abandon, &frozen)
				.await
		}
	}
	pub(crate) async fn send_frozen_complete(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		completion: &aidash_domain::deliverable::Completion,
		abandon: &[Uuid],
		frozen: &FrozenSettlement,
	) -> Result<aidash_domain::deliverable::Completion> {
		let receiving = self.run.agent_id == aidash_domain::tool::conductor::ID;
		let through_seq = self.included_input_seq;
		let mut data = json!({"run_id":self.run.id,"through_seq":through_seq,"key":key,"completion":completion});
		// Absent when empty, so an ordinary completion keeps its shape.
		if !receiving && !abandon.is_empty() {
			data["abandon"] = json!(abandon);
		}
		// A completion names its version even when the Home settles alone.
		data["settlement_version"] = json!(frozen.version);
		frozen.attach(&mut data)?;
		if receiving {
			crate::authorization::execution::WorkerAuthority::complete_receiving_card(
				outside,
				self.receiver.as_ref(),
				&self.federation,
				&self.run,
				key,
				completion,
				abandon,
				async |outside| {
					if self.receiver.is_some() {
						return self.command(outside, "run_message_complete", data).await;
					}
					// A replay has no step whose task owns the lease on the Card. This task
					// holds it, so the command opens its transactions beside it.
					let home = self.clone();
					crate::apps::execution::repositories::agent::output_beside_step(
						move |outside| {
							Box::pin(async move {
								home.command(outside, "run_message_complete", data).await
							})
						},
					)
					.await?
				},
			)
			.await
		} else {
			self.command(outside, "run_message_complete", data).await
		}
	}
	/// Abandon Unassigned children of the Run's Task without completing it.
	pub async fn abandon_unassigned(
		&self,
		outside: &mut aidash_application::OutsideTx,
		parent: Uuid,
		ids: &[Uuid],
	) -> Result<Vec<Uuid>> {
		if parent != self.run.task_id {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let scope = self.tenancy(outside).await?;
		if self.local() {
			self.federation
				.store
				.abandon_unassigned_for_run(&scope, parent, &self.owner(), self.run.id, ids)
				.await
		} else {
			// The same ids replay as the same command.
			let key = format!(
				"{}:abandon:{}",
				self.run.id,
				aidash_domain::registry::rules::digest(&json!(ids))
			);
			let result = self
				.command::<Value>(
					outside,
					"run_abandon_unassigned",
					json!({"key":key,"abandon":ids}),
				)
				.await?;
			Ok(serde_json::from_value(result["abandoned"].clone())?)
		}
	}
	pub async fn assign(
		&self,
		outside: &mut aidash_application::OutsideTx,
		task: Uuid,
		policy: &str,
		reason: &str,
		draft: Option<&aidash_domain::generation::policy::Draft>,
	) -> Result<crate::generation::Assignment> {
		let authority = self.authority.as_ref().ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::LocalRunOnly,
		))?;
		authority
			.assign(
				outside,
				&self.federation,
				self.execution_run()?,
				task,
				policy,
				reason,
				draft,
			)
			.await
	}
	pub(crate) async fn subnode_command(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		command: &aidash_application::subnodes::Command,
	) -> Result<Value> {
		// The Subnode, its Thread and its members live on this Node, so a remote creator acts
		// under its receiver authority, never the Home's (ADR 0110, ADR 0139).
		let authority = self.tool_authority().ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		authority
			.subnode_command(
				outside,
				&self.federation,
				self.execution_run()?,
				key,
				command,
			)
			.await
	}
	pub(crate) async fn subnode_create(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		input: &aidash_application::subnodes::Create,
	) -> Result<aidash_domain::subnodes::Subnode> {
		let authority = self.tool_authority().ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		authority
			.create_subnode(outside, &self.federation, self.execution_run()?, key, input)
			.await
	}
	pub async fn create_task(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		input: &NewTask,
	) -> Result<Task> {
		let scope = self.tenancy(outside).await?;
		if let Some(authority) = &self.authority {
			return authority
				.create_task(outside, &self.federation, self.execution_run()?, key, input)
				.await;
		}
		if self.local() {
			self.federation
				.store
				.create_task(&scope, self.run.thread_id, input, &self.owner(), Some(key))
				.await
		} else {
			self.command(outside, "create_task", json!({"key":key,"task":input}))
				.await
		}
	}
	pub(crate) async fn set_child_goal(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		child: Uuid,
		goal: &str,
	) -> Result<()> {
		if !self.local() {
			self.command::<Value>(
				outside,
				"child_goal",
				json!({"key":key,"child":child,"goal":goal}),
			)
			.await?;
			return Ok(());
		}
		use crate::apps::workspaces::repositories::goals;
		let pool = self.federation.store.pool.clone();
		let scope = self.tenancy(outside).await?;
		let owner = self.owner();
		let parent_task_id = self.run.task_id;
		let thread_id = self.run.thread_id;
		let goal = goal.to_owned();
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool.scoped_with(outside, &scope, async |tx| {
					let task = goals::locked_task(&mut **tx, child).await?;
					if task.parent_id != Some(parent_task_id) || task.thread_id != thread_id {
						return Err(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::WrongScope,
						));
					}
					crate::apps::identity::services::goal_edits::change(
						&mut **tx,
						&task,
						&owner,
						goals::Change {
							goal: Some(goal),
							expected_revision: task.revision,
							resume: false,
							operation_id: None,
						},
					)
					.await?;
					Ok(())
				})
				.await
			})
		})
		.await
		.map_err(|error| Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value
	}
	pub async fn delegate(
		&self,
		outside: &mut aidash_application::OutsideTx,
		task_id: Uuid,
		node: &str,
		agent: &EntityRef,
	) -> Result<Delegation> {
		let key = format!(
			"run:{}:task:{}:node:{}:agent:{}@{}",
			self.run.id, task_id, node, agent.id, agent.version
		);
		self.delegate_with_key(outside, &key, task_id, node, agent)
			.await
	}
	pub async fn delegate_with_key(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		task_id: Uuid,
		node: &str,
		agent: &EntityRef,
	) -> Result<Delegation> {
		self.delegate_selected(outside, key, task_id, node, agent, None)
			.await
	}
	pub async fn delegate_selected(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		task_id: Uuid,
		node: &str,
		agent: &EntityRef,
		selection: Option<&aidash_domain::TaskModel>,
	) -> Result<Delegation> {
		// A Run started by a Remote Grant has no local authority: its Home owns
		// the Task and hands it on, to its own Node or to any other (#654).
		let _scope = self.tenancy(outside).await?;
		if let Some(authority) = &self.authority {
			return authority
				.delegate_selected(
					outside,
					&self.federation,
					self.execution_run()?,
					task_id,
					node,
					agent,
					selection,
				)
				.await
				.map_err(|error| map_delegation_error(task_id, true, error));
		}
		if self.local() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			));
		}
		let mut command = json!({"key":key,"task_id":task_id,"node_id":node,"agent":agent});
		// The Home applies the inherited model only to a child without its own,
		// so an explicit selection and the inherited fallback travel apart.
		if let Some(model) = selection {
			command["task_model"] = json!(model);
		} else if let Some(model) = self
			.execution_run()?
			.context
			.binding_snapshot
			.as_deref()
			.map(|s| s.inherited_model())
			.transpose()?
		{
			command["inherited_task_model"] = json!(model);
		}
		self.command(outside, "delegate", command)
			.await
			.map_err(|error| map_delegation_error(task_id, false, error))
	}
	pub async fn message(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		content: &str,
	) -> Result<()> {
		if let Some((_, root)) = self.receiving_card(outside).await? {
			let mut local = self.execution_run()?.metadata();
			local.thread_id = root.thread_id;
			local.task_id = root.id;
			return self
				.federation
				.store
				.message_from_run(
					&self.tenancy(outside).await?,
					&local,
					&self.owner(),
					content,
					key,
					false,
				)
				.await;
		}
		let scope = self.tenancy(outside).await?;
		if self.authority.is_some() || self.local() {
			let run = match self.authority {
				Some(_) => self.execution_run()?.metadata(),
				None => self.run.clone(),
			};
			self.federation
				.store
				.message_from_run(
					&scope,
					&run,
					&self.owner(),
					content,
					key,
					self.authority.is_some(),
				)
				.await
		} else {
			self.command::<Value>(outside, "message", json!({"key":key,"content":content}))
				.await?;
			Ok(())
		}
	}
	pub async fn response_message(
		&self,
		outside: &mut aidash_application::OutsideTx,
		worker: Uuid,
		included_input_seq: i64,
		key: &str,
		content: &str,
	) -> Result<()> {
		if let Some((_, root)) = self.receiving_card(outside).await? {
			let mut local = self.execution_run()?.clone();
			local.thread_id = root.thread_id;
			local.task_id = root.id;
			let scope = self.tenancy(outside).await?;
			return self
				.federation
				.store
				.response_message_in_run(
					outside,
					&scope,
					RunResponseMessage {
						run: &local,
						worker,
						included_input_seq,
						sender: &self.owner(),
						content,
						key,
					},
				)
				.await;
		}
		let scope = self.tenancy(outside).await?;
		if self.authority.is_some() || self.local() {
			self.federation
				.store
				.response_message_in_run(
					outside,
					&scope,
					RunResponseMessage {
						run: self.execution_run()?,
						worker,
						included_input_seq,
						sender: &self.owner(),
						content,
						key,
					},
				)
				.await
		} else {
			// The lease is not held across the call. A worker that lost it after
			// this check publishes the response the Run stored before this step,
			// under the key of that response's epoch: whoever continues the Run
			// sends the same text under the same key, and the Home keeps one.
			self.federation
				.store
				.ensure_run_response_current(
					outside,
					&scope,
					self.run.id,
					worker,
					included_input_seq,
				)
				.await?;
			self.command::<Value>(outside,
				"run_message_output",
				json!({"run_id":self.run.id,"included_input_seq":included_input_seq,"key":key,"content":content}),
			)
			.await?;
			Ok(())
		}
	}
	pub async fn human_message(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		content: &str,
	) -> Result<()> {
		let scope = self.tenancy(outside).await?;
		if self.local() {
			self.federation
				.store
				.message(&scope, self.run.thread_id, "human", content, Some(key))
				.await
		} else {
			self.command::<Value>(
				outside,
				"human_message",
				json!({"key":key,"content":content}),
			)
			.await?;
			Ok(())
		}
	}
	pub async fn reserve_run_message(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		content: &str,
	) -> Result<bool> {
		aidash_application::federation::run_messages::reserve(
			outside,
			&crate::bootstrap::run_message_scope(&self.federation, &self.run),
			key,
			content,
		)
		.await
		.map_err(Into::into)
	}
	pub async fn commit_run_message(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		content: &str,
	) -> Result<()> {
		aidash_application::federation::run_messages::commit(
			outside,
			&crate::bootstrap::run_message_scope(&self.federation, &self.run),
			key,
			content,
		)
		.await
		.map_err(Into::into)
	}
	pub async fn release_run_messages(
		&self,
		outside: &mut aidash_application::OutsideTx,
		keys: &[String],
	) -> Result<()> {
		aidash_application::federation::run_messages::release(
			outside,
			&crate::bootstrap::run_message_scope(&self.federation, &self.run),
			keys,
		)
		.await
		.map_err(Into::into)
	}
	pub async fn acknowledge_run_messages(
		&self,
		outside: &mut aidash_application::OutsideTx,
		keys: &[String],
	) -> Result<()> {
		aidash_application::federation::run_messages::acknowledge(
			outside,
			&crate::bootstrap::run_message_scope(&self.federation, &self.run),
			keys,
		)
		.await
		.map_err(Into::into)
	}
	pub async fn human_message_record(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		content: &str,
	) -> Result<Message> {
		aidash_application::federation::run_messages::record(
			outside,
			&crate::bootstrap::run_message_scope(&self.federation, &self.run),
			key,
			content,
		)
		.await
		.map_err(Into::into)
	}
	pub async fn historical_run_messages(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Vec<Message>> {
		aidash_application::federation::run_messages::history(
			outside,
			&crate::bootstrap::run_message_scope(&self.federation, &self.run),
		)
		.await
		.map_err(Into::into)
	}
	pub async fn report(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		kind: &str,
		data: Value,
	) -> Result<()> {
		if self.run.agent_id == aidash_domain::tool::conductor::ID || self.local() {
			return Ok(());
		}
		self.command::<Value>(outside, "event", json!({"key":key,"kind":kind,"data":data}))
			.await?;
		Ok(())
	}
}

#[cfg(test)]
#[path = "../tests/services_runtime_review_tests.rs"]
mod review_tests;

#[async_trait::async_trait]
impl Injectable for Federation {
	async fn inject(ctx: &InjectionContext) -> DiResult<Self> {
		ctx.get_singleton::<Self>()
			.map(|value| {
				let mut runtime = (*value).clone();
				runtime.store.http_services = std::sync::Arc::downgrade(ctx.singleton_scope());
				runtime
			})
			.ok_or_else(|| DiError::NotFound("Aidash runtime".into()))
	}
}

pub use crate::apps::federation::remote::serializers::runtime::{
	Delegation, DiscoveredAgent, Discovery,
};

impl Federation {
	pub(crate) async fn transition_terminal_metadata(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &RunMetadata,
		target: TaskStatus,
		authority: Option<crate::authorization::execution::WorkerAuthority>,
		reason: Option<&str>,
	) -> Result<Task> {
		let scope = self.store.run_tenancy(outside, run.id).await?;
		let through_seq = self
			.store
			.run_input_high_watermark(outside, &scope, run.id)
			.await?;
		let home = Home::for_delivery(self.clone(), run.clone()).with_authority(authority);
		match home
			.transition_terminal_with_reason(outside, target, through_seq, reason)
			.await
		{
			// A race or a lost reply may mean the Home already settled. Re-read
			// under the same authority before spending a refusal or blocking.
			Err(error @ (Error::Conflict(_) | Error::ToolRefused(_) | Error::Invalid(_))) => {
				let current = home.task(outside).await?;
				if current.status.is_terminal() {
					Ok(current)
				} else {
					Err(error)
				}
			}
			result => result,
		}
	}
}

impl Federation {
	pub(crate) async fn deliver_run_message_metadata(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &RunMetadata,
	) -> Result<()> {
		aidash_application::federation::run_messages::deliver(
			outside,
			&crate::bootstrap::run_message_scope(self, run),
		)
		.await
		.map_err(Into::into)
	}
}

impl Home {
	pub(crate) fn for_delivery(federation: Federation, run: RunMetadata) -> Self {
		Self {
			included_input_seq: run.observed_input_seq,
			federation,
			run,
			execution: None,
			authority: None,
			receiver: None,
			checkpointed: Default::default(),
		}
	}
}

impl Home {
	fn execution_run(&self) -> Result<&Run> {
		self.execution
			.as_ref()
			.ok_or_else(|| Error::Invalid("delivery has no executable continuation".into()))
	}
}

fn map_delegation_error(task_id: Uuid, local: bool, error: Error) -> Error {
	match error {
		Error::RemoteExecutionRefused(aidash_domain::federation::execution::Refusal::PolicyAsk) => {
			Error::AuthorityRefused(Box::new(aidash_domain::tool::AuthorityRefusal {
				tool: "task_delegate".into(),
				check: aidash_domain::tool::RefusalCheck::RemoteAsk,
				action: Some("federation.execute".into()),
				subject: None,
				call: None,
			}))
		}
		Error::RemoteExecutionRefused(
			aidash_domain::federation::execution::Refusal::NodeUseAsk,
		) => Error::AuthorityRefused(Box::new(aidash_domain::tool::AuthorityRefusal {
			tool: "task_delegate".into(),
			check: aidash_domain::tool::RefusalCheck::RemoteAsk,
			action: Some("node.use".into()),
			subject: None,
			call: None,
		})),
		// A refusal comes before the target Node admits anything; one after that
		// arrives already typed.
		Error::RemoteExecutionRefused(reason) => Error::ToolRefused(
			aidash_domain::coordination::task::TaskRefusal::TargetRefused(reason).refused(),
		),
		// On a local Home this can be a lost admission reply from the target Node,
		// so it claims no outcome. On the onward command branch, target silence
		// already arrives typed from the Home and this error means the Home itself
		// answered with a server error, so keep it retryable under the same key.
		error
			if local
				&& error.flattened_text().as_deref()
					== Some("remote execution authority unavailable") =>
		{
			Error::ToolRefused(
				aidash_domain::coordination::task::TaskRefusal::AdmissionUnanswered {
					task: task_id,
				}
				.refused(),
			)
		}
		other => other,
	}
}

#[cfg(test)]
mod delegation_error_tests {
	use super::*;

	#[test]
	fn onward_home_outage_stays_retryable_while_local_target_silence_is_uncertain() {
		let task_id = Uuid::from_u128(0x42);
		let unavailable = || {
			Error::from(aidash_application::Error::upstream(
				aidash_application::upstream::Service::Federation,
				"call home",
				"remote execution authority unavailable",
			))
		};
		let local_mapped = map_delegation_error(task_id, true, unavailable());
		assert!(
			matches!(local_mapped, Error::ToolRefused(_)),
			"{local_mapped:?}"
		);

		let onward_mapped = map_delegation_error(task_id, false, unavailable());
		assert!(
			!matches!(onward_mapped, Error::ToolRefused(_)),
			"Home server error on onward command must stay retryable: {onward_mapped:?}"
		);
	}
}
