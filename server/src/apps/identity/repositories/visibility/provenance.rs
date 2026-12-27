//! Journal queries retain their original order, strict Run decoding, and caller transaction.
use super::{NativeReads, Reads};
use crate::Result as NativeResult;
use crate::apps::execution::generation::repositories::contracts::RequestAccess;
use crate::apps::identity::models::AuthorizationPublication;
use crate::apps::identity::services::catalog::{self, PinnedDefinitions};
use aidash_application::{
	Result,
	ports::authorization::visibility::provenance::{
		LocalOutputScope, OutputScope, ReadProvenanceScope, RecordedRead,
	},
};
use aidash_domain::{
	Conversation, Message, RunMetadata, Task,
	generation::requests::Request,
	provenance::{Content, ContentKind, Journal, Policy, Read as ProvenanceRead},
	registry::{EntityRef, bindings::BindingSnapshot},
};
use async_trait::async_trait;
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::orm::{Model, execution::convert_values};
use reinhardt::query::{
	Alias, ColumnRef, Condition, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

// Native interactions and regular visibility checks use the same projection.
// The human request's own Run still goes through the strict execution reader.
async fn source_run_metadata(
	access: &mut super::Access,
	id: Uuid,
	thread: Uuid,
) -> Result<Option<RunMetadata>> {
	if let Some(run) = access.walk_run(id, thread) {
		return Ok(run);
	}
	aidash_server::database::query_as(&source_run_query(id, thread).to_string(PostgresQueryBuilder))
		.fetch_optional(&mut **access.tx)
		.await
		.map_err(Into::into)
}

// Provenance revisits the same Runs many times. Only the metadata is
// needed here, even for a Run with a large history (#404, #1603).
fn source_run_query(id: Uuid, thread: Uuid) -> reinhardt::query::SelectStatement {
	Query::select()
		.columns(
			aidash_server::database::RUN_METADATA_COLUMNS
				.iter()
				.copied(),
		)
		.from("task_executions")
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
		.to_owned()
}

/// Historical pins can still supply the Registry ids required by a read
/// check. The execution decoder keeps rejecting the old shape and Run details
/// report its state error. The stored snapshot and its digests stay intact.
fn inspection_snapshot(mut snapshot: Value) -> serde_json::Result<BindingSnapshot> {
	for collection in ["bindings", "definitions"] {
		if let Some(entries) = snapshot.get_mut(collection).and_then(Value::as_array_mut) {
			for entry in entries {
				if let Some(definition) = entry.get_mut("definition").and_then(Value::as_object_mut)
					&& definition
						.get("skills")
						.and_then(Value::as_array)
						.is_some_and(|skills| skills.iter().all(Value::is_string))
				{
					definition.remove("skills");
				}
			}
		}
	}
	serde_json::from_value(snapshot)
}
#[async_trait]
trait JournalAccess: ReadProvenanceScope {
	fn access_mut(&mut self) -> &mut crate::apps::identity::services::access::Access;
}

impl JournalAccess for Reads<'_> {
	fn access_mut(&mut self) -> &mut crate::apps::identity::services::access::Access {
		self.access
	}
}

impl JournalAccess for NativeReads<'_> {
	fn access_mut(&mut self) -> &mut crate::apps::identity::services::access::Access {
		self.access
	}
}

async fn load_journal_producers(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	sources: &[RecordedRead],
) -> NativeResult<std::collections::BTreeMap<(String, Uuid), Vec<Uuid>>> {
	let mut map = std::collections::BTreeMap::new();
	if sources.is_empty() {
		return Ok(map);
	}
	const CHUNK: usize = 512;
	let ids: Vec<Uuid> = sources
		.iter()
		.map(|(_, _, id)| *id)
		.collect::<std::collections::BTreeSet<_>>()
		.into_iter()
		.collect();
	for chunk in ids.chunks(CHUNK) {
		// orm-query-exception: projects resource_kind/resource_id/producer_run_id/relay_runs over dyn TransactionExecutor.
		let (sql, values) = Query::select()
			.columns(
				[
					"resource_kind",
					"resource_id",
					"producer_run_id",
					"relay_runs",
				]
				.map(Alias::new),
			)
			.from(Alias::new(AuthorizationPublication::table_name()))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("resource_id").is_in(chunk.iter().copied().map(Expr::value)))
			.build(PostgresQueryBuilder);
		for row in tx.fetch_all(&sql, convert_values(values)).await? {
			let kind: String = row.get("resource_kind").map_err(FrameworkError::from)?;
			let id: Uuid = row.get("resource_id").map_err(FrameworkError::from)?;
			let producer: Option<Uuid> = match row.data.get("producer_run_id") {
				Some(reinhardt::db::backends::QueryValue::Null) => None,
				_ => Some(row.get("producer_run_id").map_err(FrameworkError::from)?),
			};
			let mut runs: Vec<Uuid> =
				super::super::node_registrations::optional_json(&row, "relay_runs")?
					.unwrap_or_default();
			runs.extend(producer);
			map.insert((kind, id), runs);
		}
	}
	Ok(map)
}

async fn build_scope_journal<S: JournalAccess>(scope: &mut S, run: Uuid) -> Result<Journal> {
	if !scope.first_visit(run) {
		return Ok(Journal {
			run,
			gates: Policy::Allowed,
			reads: Vec::new(),
			ledger: Default::default(),
		});
	}
	let opened = scope.open_run_reads(run).await?;
	let outer = scope.enter_run(run);
	let result = async {
		let gates = aidash_application::authorization::visibility::provenance::evaluate_run_gates(
			scope, run,
		)
		.await?;
		// A refused gate or a Run without reads needs no ledger: the walk
		// consults the ledger only for reads.
		if matches!(gates, Policy::Revoked { .. }) {
			return Ok(Journal {
				run,
				gates,
				reads: Vec::new(),
				ledger: Default::default(),
			});
		}
		let sources = scope.sources(run).await?;
		if sources.is_empty() {
			return Ok(Journal {
				run,
				gates,
				reads: Vec::new(),
				ledger: Default::default(),
			});
		}
		// A state page loads its Runs' ledgers and producers with the page.
		let ledger = match scope.access_mut().state_ledger(run) {
			Some(ledger) => ledger,
			None => crate::apps::identity::services::run_inputs::ledger(
				&mut **scope.access_mut().tx,
				run,
			)
			.await
			.map_err(aidash_application::Error::from)?,
		};
		scope.prepare_sources(&sources).await?;
		let producers_map = match scope
			.access_mut()
			.state_publication_producers(run, &sources)
		{
			Some(map) => map,
			None => {
				let tenant = scope.access_mut().identity.tenant.clone();
				load_journal_producers(&mut **scope.access_mut().tx, &tenant, &sources)
					.await
					.map_err(aidash_application::Error::from)?
			}
		};
		let mut reads = Vec::with_capacity(sources.len());
		for (thread, kind, id) in sources {
			let Some(content_kind) = ContentKind::parse(&kind) else {
				return Ok(Journal {
					run,
					gates: Policy::Revoked {
						check: kind,
						subject: id.to_string(),
					},
					reads: Vec::new(),
					ledger,
				});
			};
			let content = Content::new(content_kind, id);
			if ledger.outputs.contains(&content) {
				reads.push(ProvenanceRead {
					content,
					policy: Policy::Allowed,
					producers: Vec::new(),
				});
				continue;
			}
			if !ledger.inputs.contains_key(&content) {
				reads.push(ProvenanceRead {
					content,
					policy: Policy::Allowed,
					producers: Vec::new(),
				});
				break;
			}
			let policy =
				aidash_application::authorization::visibility::provenance::evaluate_read_policy(
					scope, thread, &kind, id,
				)
				.await?;
			let revoked = matches!(policy, Policy::Revoked { .. });
			let walk_producer = !revoked
				&& ledger.inputs.get(&content) == Some(&aidash_domain::provenance::Walk::Producer);
			let mut producers: Vec<Uuid> = if walk_producer {
				producers_map.get(&(kind, id)).cloned().unwrap_or_default()
			} else {
				Vec::new()
			};
			if walk_producer && content_kind == ContentKind::Run && !producers.contains(&id) {
				producers.push(id);
			}
			reads.push(ProvenanceRead {
				content,
				policy,
				producers,
			});
			if revoked {
				break;
			}
		}
		Ok(Journal {
			run,
			gates,
			reads,
			ledger,
		})
	}
	.await;
	scope.leave_run(outer);
	if opened {
		scope.close_run_reads();
	}
	result
}

#[async_trait]
impl ReadProvenanceScope for Reads<'_> {
	async fn output_producers(
		&mut self,
		thread: Uuid,
		kind: &str,
		id: Uuid,
	) -> Result<Option<Vec<Uuid>>> {
		for grant in self.remote_grants(thread, kind, id).await? {
			if !self.grant_visible(grant).await? {
				return Ok(None);
			}
		}
		Ok(Some(self.producers(thread, kind, id).await?))
	}
	async fn open_run_reads(&mut self, run: Uuid) -> Result<bool> {
		self.access.open_run_reads(run).await.map_err(Into::into)
	}
	fn enter_run(&mut self, run: Uuid) -> Option<Uuid> {
		self.access.walking_run.replace(run)
	}
	fn leave_run(&mut self, outer: Option<Uuid>) {
		self.access.walking_run = outer;
	}
	fn close_run_reads(&mut self) {
		self.access.close_run_reads();
	}
	/// A recorded definition read is checked by `registry.read` alone: a Catalog Approval
	/// decides use, not who reads what a Run produced (#769).
	async fn catalog_read(&mut self, _: Uuid, reference: &EntityRef) -> Result<()> {
		let node = self.access.node.clone();
		if self
			.access
			.read_lookups
			.catalog_read_passed(&node, reference, false)
		{
			return Ok(());
		}
		catalog::read_recorded(self.access, reference, &self.pins)
			.await
			.map_err(aidash_application::Error::from)?;
		self.access
			.read_lookups
			.remember_catalog_read(&node, reference, false);
		Ok(())
	}
	async fn remote_reads(
		&mut self,
		run: Uuid,
	) -> Result<aidash_application::ports::federation::registry_reads::RemoteReads> {
		self.access.remote_reads(run).await.map_err(Into::into)
	}
	async fn semantic_reads(&mut self, run: Uuid) -> Result<bool> {
		self.access
			.semantic_reads_visible(run)
			.await
			.map_err(Into::into)
	}
	async fn app_reads_visible(&mut self, run: Uuid) -> Result<bool> {
		crate::apps::collections::aidash_audit::app_reads_visible(self.access, run)
			.await
			.map_err(Into::into)
	}
	async fn semantic_invalidity(
		&mut self,
		run: Uuid,
		pending: &mut Vec<Uuid>,
	) -> Result<Option<aidash_domain::semantic::Failure>> {
		self.access
			.semantic_reads_invalidity(run, pending)
			.await
			.map_err(Into::into)
	}
	async fn received_semantic(&mut self, run: Uuid) -> Result<bool> {
		self.access
			.received_semantic_visible(run)
			.await
			.map_err(Into::into)
	}
	fn first_visit(&mut self, run: Uuid) -> bool {
		self.access.read_lookups.first_visit(run, false)
	}
	async fn prepare_sources(&mut self, sources: &[RecordedRead]) -> Result<()> {
		self.access
			.prepare_walk_sources(sources)
			.await
			.map_err(Into::into)
	}
	async fn run_base_visible(&mut self, run: &RunMetadata) -> Result<bool> {
		self.access.run_base_visible(run).await.map_err(Into::into)
	}
	async fn run_dependency_visible(&mut self, run: &RunMetadata) -> Result<bool> {
		if self.access.read_lookups.dependency_passed(run.id, false) {
			return Ok(true);
		}
		let visible = if !run.is_local(&self.access.node_id) {
			self.run_base_visible(run).await?
		} else {
			aidash_application::authorization::visibility::local_dependency_without_memory_visible(
				&mut crate::bootstrap::run_visibility_scope(self.access),
				run,
			)
			.await?
		};
		if visible {
			self.access.read_lookups.remember_dependency(run.id, false);
		}
		Ok(visible)
	}
	async fn classified_run_dependency_visible(
		&mut self,
		run: &RunMetadata,
		pending: &mut Vec<Uuid>,
	) -> Result<bool> {
		if !run.is_local(&self.access.node_id) {
			return aidash_application::authorization::visibility::classified_base_visible(
				self, run, pending,
			)
			.await;
		}
		aidash_application::authorization::visibility::classified_local_dependency_visible(
			self, run, pending, false,
		)
		.await
	}
	async fn generation_visible(&mut self, job: &Request) -> Result<bool> {
		job.visible(self.access).await.map_err(Into::into)
	}
	async fn registry_entries(&mut self, run: Uuid) -> Result<Vec<EntityRef>> {
		let result: NativeResult<Vec<EntityRef>> = async {
			let this = &mut *self.access;
			let mut entries: Vec<(String, String)> =
				if let Some(entries) = this.state_registry_reads(run) {
					entries
				} else {
					let query_bind_1 = run;
					crate::database::native::query_as(
						&Query::select()
							.columns([Alias::new("entry_id"), Alias::new("entry_version")])
							.from(Alias::new("authorization_run_registry_reads"))
							.and_where(
								reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("run_id")))
									.eq(SimpleExpr::CustomWithExpr(
										"(?)".to_owned(),
										vec![Expr::value(query_bind_1.to_owned()).into()],
									)),
							)
							.and_where(
								Expr::col("run_only")
									.eq(false)
									.or(Expr::value(this.checks_own_discovery(run))),
							)
							.order_by(Alias::new("entry_id"), Order::Asc)
							.order_by(Alias::new("entry_version"), Order::Asc)
							.to_string(PostgresQueryBuilder),
					)
					.columns(&["entry_id", "entry_version"])
					.fetch_all(&mut **this.tx)
					.await?
				};
			let snapshot = match this
				.plan_sources()
				.and_then(|plan| plan.bindings.get(&run).cloned())
			{
				Some(snapshot) => Some(snapshot),
				None => {
					let raw: Option<Value> = if let Some(snapshot) = this.state_snapshot(run) {
						snapshot
					} else {
						crate::apps::execution::models::Run::cached_binding_snapshot_in(
							&mut **this.tx,
							&this.journal_cache,
							&this.node_id,
							run,
							&this.identity.tenant,
							None,
							None,
						)
						.await?
					};
					let binding = raw
						.filter(|value| !value.is_null())
						.map(inspection_snapshot)
						.transpose()?
						.map(Arc::new);
					// Only a positive, already admitted pin is immutable.
					if let (Some(plan), Some(binding)) = (this.plan_sources(), &binding) {
						plan.bindings.insert(run, Arc::clone(binding));
					}
					binding
				}
			};
			let mut deciders = Vec::new();
			if let Some(snapshot) = &snapshot {
				for definition in &snapshot.definitions {
					if definition.identity.registry_deployment != this.node_id {
						continue;
					}
					if definition.identity.id == "aidash.capability_unload"
						&& definition.identity.version == "1.0.0"
						&& aidash_domain::registry::bindings::is_retired_capability_unload_pinned(
							&definition.definition,
							&definition.digest,
						) {
						continue;
					}
					if aidash_domain::registry::bindings::sources::is_selection_decider(
						&definition.definition,
					) {
						deciders.push((definition.identity.local(), definition.digest.as_str()));
					} else {
						entries.push((
							definition.identity.id.clone(),
							definition.identity.version.clone(),
						));
					}
				}
			}
			entries.sort();
			entries.dedup();
			self.pins = PinnedDefinitions::load(this, &entries, &deciders).await?;
			for (reference, digest) in deciders {
				// Dormant metadata remains a live policy dependency, without
				// manufacturing a completed approval-gated Registry read.
				let current = catalog::metadata_from(this, &reference, Some(&self.pins)).await?;
				if aidash_domain::registry::rules::digest(&serde_json::to_value(current)?) != digest
				{
					return Err(crate::Error::Conflict("admitted definition changed".into()));
				}
			}
			Ok(entries
				.into_iter()
				.map(|(id, version)| EntityRef { id, version })
				.collect())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn journal(&mut self, run: Uuid) -> Result<Journal> {
		build_scope_journal(self, run).await
	}
	async fn sources(&mut self, run: Uuid) -> Result<Vec<RecordedRead>> {
		if let Some(sources) = self.access.state_sources(run) {
			return Ok(sources);
		}
		crate::apps::identity::models::AuthorizationRunRead::for_run(self.access.tx.as_mut(), run)
			.await
			.map_err(Into::into)
	}
	async fn drive_source_visible(&mut self, entry: Uuid) -> Result<bool> {
		crate::apps::drives::repository::source_visible(self.access, entry)
			.await
			.map_err(Into::into)
	}
	async fn source_task(&mut self, id: Uuid, thread: Uuid) -> Result<Option<Task>> {
		if let Some(row) = self.access.state_source_task(id, thread) {
			return Ok(row);
		}
		if let Some(task) = self.access.read_lookups.task(id, thread) {
			return Ok(task);
		}
		let result: NativeResult<Option<Task>> = async {
			let this = &mut *self.access;
			let source: Option<Task> = {
				let query_bind_1 = id;
				let query_bind_2 = thread;
				aidash_server::database::query_as(
					&Query::select()
						.column(ColumnRef::Asterisk)
						.from(Alias::new("tasks"))
						.and_where(
							Condition::all()
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id")))
										.eq(SimpleExpr::CustomWithExpr(
											"(?)".to_owned(),
											vec![Expr::value(query_bind_1.to_owned()).into()],
										)),
								)
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new(
										"thread_id",
									)))
									.eq(SimpleExpr::CustomWithExpr(
										"(?)".to_owned(),
										vec![Expr::value(query_bind_2.to_owned()).into()],
									)),
								),
						)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **this.tx)
				.await?
			};
			Ok(source)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn source_message(&mut self, id: Uuid, thread: Uuid) -> Result<Option<Message>> {
		if let Some(row) = self.access.state_source_message(id, thread) {
			return Ok(row);
		}
		if let Some(message) = self.access.read_lookups.message(id, thread) {
			return Ok(message);
		}
		let result: NativeResult<Option<Message>> = async {
			let this = &mut *self.access;
			let source: Option<Message> = {
				let query_bind_1 = id;
				let query_bind_2 = thread;
				aidash_server::database::query_as(
					&Query::select()
						.column(ColumnRef::Asterisk)
						.from(Alias::new("messages"))
						.and_where(
							Condition::all()
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id")))
										.eq(SimpleExpr::CustomWithExpr(
											"(?)".to_owned(),
											vec![Expr::value(query_bind_1.to_owned()).into()],
										)),
								)
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new(
										"thread_id",
									)))
									.eq(SimpleExpr::CustomWithExpr(
										"(?)".to_owned(),
										vec![Expr::value(query_bind_2.to_owned()).into()],
									)),
								),
						)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **this.tx)
				.await?
			};
			Ok(source)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn source_attachment_message(
		&mut self,
		id: Uuid,
		thread: Uuid,
	) -> Result<Option<Message>> {
		if let Some(message) = self.access.state_source_attachment(id, thread) {
			return match message {
				Some(id) => self.source_message(id, thread).await,
				None => Ok(None),
			};
		}
		if let Some(message) = self.access.read_lookups.attachment(id, thread) {
			return match message {
				Some(id) => self.source_message(id, thread).await,
				None => Ok(None),
			};
		}
		let message_id: Option<Uuid> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("message_id"))
				.from(Alias::new("channel_attachments"))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
				.and_where(Expr::col("message_id").is_not_null())
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **self.access.tx)
		.await?;
		match message_id {
			Some(id) => self.source_message(id, thread).await,
			None => Ok(None),
		}
	}
	async fn source_run(&mut self, id: Uuid, thread: Uuid) -> Result<Option<RunMetadata>> {
		source_run_metadata(self.access, id, thread).await
	}
	async fn source_conversation(
		&mut self,
		id: Uuid,
		thread: Uuid,
	) -> Result<Option<Conversation>> {
		if let Some(row) = self.access.state_source_conversation(id, thread) {
			return Ok(row);
		}
		if let Some(conversation) = self.access.read_lookups.conversation(id, thread) {
			return Ok(conversation);
		}
		let result: NativeResult<Option<Conversation>> = async {
			let this = &mut *self.access;
			let source: Option<crate::domain::Conversation> = {
				let query_bind_1 = id;
				let query_bind_2 = thread;
				aidash_server::database::query_as(
					&Query::select()
						.column(ColumnRef::Asterisk)
						.from(Alias::new("conversations"))
						.and_where(
							crate::apps::workspaces::models::Conversation::current_target(
								Expr::col("target_kind"),
							),
						)
						.and_where(
							Condition::all()
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id")))
										.eq(SimpleExpr::CustomWithExpr(
											"(?)".to_owned(),
											vec![Expr::value(query_bind_1.to_owned()).into()],
										)),
								)
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new(
										"thread_id",
									)))
									.eq(SimpleExpr::CustomWithExpr(
										"(?)".to_owned(),
										vec![Expr::value(query_bind_2.to_owned()).into()],
									)),
								),
						)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **this.tx)
				.await?
			};
			Ok(source)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn source_generation(&mut self, id: Uuid, thread: Uuid) -> Result<Option<Request>> {
		let result: NativeResult<Option<Request>> = async {
			let this = &mut *self.access;
			let source: Option<crate::generation::Request> = {
				let query_bind_1 = id;
				let query_bind_2 = thread;
				crate::database::query_as(
					&Query::select()
						.column(ColumnRef::Asterisk)
						.from(Alias::new("generation_requests"))
						.and_where(
							Condition::all()
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id")))
										.eq(SimpleExpr::CustomWithExpr(
											"(?)".to_owned(),
											vec![Expr::value(query_bind_1.to_owned()).into()],
										)),
								)
								.add(
									reinhardt::query::SimpleExpr::from(Expr::col(Alias::new(
										"thread_id",
									)))
									.eq(SimpleExpr::CustomWithExpr(
										"(?)".to_owned(),
										vec![Expr::value(query_bind_2.to_owned()).into()],
									)),
								),
						)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **this.tx)
				.await?
			};
			Ok(source)
		}
		.await;
		result.map_err(Into::into)
	}
}
#[async_trait]
impl ReadProvenanceScope for NativeReads<'_> {
	async fn output_producers(
		&mut self,
		thread: Uuid,
		kind: &str,
		id: Uuid,
	) -> Result<Option<Vec<Uuid>>> {
		Ok(Some(self.producers(thread, kind, id).await?))
	}
	async fn registry_entries(&mut self, run: Uuid) -> Result<Vec<EntityRef>> {
		let include_run_only = self.access.checks_own_discovery(run);
		let entries = crate::apps::identity::models::AuthorizationRunRegistryRead::for_run(
			self.access.tx.as_mut(),
			run,
			include_run_only,
		)
		.await
		.map_err(aidash_application::Error::from)?;
		let keys: Vec<_> = entries
			.iter()
			.map(|r| (r.id.clone(), r.version.clone()))
			.collect();
		self.pins = PinnedDefinitions::load(self.access, &keys, &[])
			.await
			.map_err(aidash_application::Error::from)?;
		Ok(entries)
	}
	async fn open_run_reads(&mut self, run: Uuid) -> Result<bool> {
		self.access.open_run_reads(run).await.map_err(Into::into)
	}
	fn enter_run(&mut self, run: Uuid) -> Option<Uuid> {
		self.access.walking_run.replace(run)
	}
	fn leave_run(&mut self, outer: Option<Uuid>) {
		self.access.walking_run = outer;
	}
	fn close_run_reads(&mut self) {
		self.access.close_run_reads();
	}
	async fn catalog_read(&mut self, _: Uuid, reference: &EntityRef) -> Result<()> {
		let node = self.access.node.clone();
		if self
			.access
			.read_lookups
			.catalog_read_passed(&node, reference, true)
		{
			return Ok(());
		}
		catalog::read_recorded(self.access, reference, &self.pins)
			.await
			.map_err(aidash_application::Error::from)?;
		self.access
			.read_lookups
			.remember_catalog_read(&node, reference, true);
		Ok(())
	}
	async fn remote_reads(
		&mut self,
		run: Uuid,
	) -> Result<aidash_application::ports::federation::registry_reads::RemoteReads> {
		self.access.remote_reads(run).await.map_err(Into::into)
	}
	async fn semantic_reads(&mut self, run: Uuid) -> Result<bool> {
		self.access
			.semantic_reads_visible(run)
			.await
			.map_err(Into::into)
	}
	async fn app_reads_visible(&mut self, run: Uuid) -> Result<bool> {
		crate::apps::collections::aidash_audit::app_reads_visible(self.access, run)
			.await
			.map_err(Into::into)
	}
	async fn semantic_invalidity(
		&mut self,
		run: Uuid,
		pending: &mut Vec<Uuid>,
	) -> Result<Option<aidash_domain::semantic::Failure>> {
		self.access
			.semantic_reads_invalidity(run, pending)
			.await
			.map_err(Into::into)
	}
	async fn journal(&mut self, run: Uuid) -> Result<Journal> {
		build_scope_journal(self, run).await
	}
	async fn sources(&mut self, run: Uuid) -> Result<Vec<RecordedRead>> {
		crate::apps::identity::models::AuthorizationRunRead::for_run(self.access.tx.as_mut(), run)
			.await
			.map_err(Into::into)
	}
	fn first_visit(&mut self, run: Uuid) -> bool {
		self.access.read_lookups.first_visit(run, true)
	}
	async fn prepare_sources(&mut self, sources: &[RecordedRead]) -> Result<()> {
		self.access
			.prepare_walk_sources(sources)
			.await
			.map_err(Into::into)
	}
	async fn drive_source_visible(&mut self, entry: Uuid) -> Result<bool> {
		crate::apps::drives::repository::source_visible(self.access, entry)
			.await
			.map_err(Into::into)
	}
	async fn source_task(&mut self, id: Uuid, thread: Uuid) -> Result<Option<Task>> {
		if let Some(task) = self.access.read_lookups.task(id, thread) {
			return Ok(task);
		}
		crate::apps::workspaces::models::Task::read_in(self.access.tx.as_mut(), id, thread)
			.await
			.map_err(Into::into)
	}
	async fn source_message(&mut self, id: Uuid, thread: Uuid) -> Result<Option<Message>> {
		if let Some(message) = self.access.read_lookups.message(id, thread) {
			return Ok(message);
		}
		crate::apps::workspaces::models::Message::read_in(
			self.access.tx.as_mut(),
			id,
			thread,
			false,
		)
		.await
		.map_err(Into::into)
	}
	async fn source_attachment_message(
		&mut self,
		id: Uuid,
		thread: Uuid,
	) -> Result<Option<Message>> {
		if let Some(message) = self.access.read_lookups.attachment(id, thread) {
			return match message {
				Some(id) => self.source_message(id, thread).await,
				None => Ok(None),
			};
		}
		let message_id: Option<Uuid> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("message_id"))
				.from(Alias::new("channel_attachments"))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
				.and_where(Expr::col("message_id").is_not_null())
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **self.access.tx)
		.await?;
		match message_id {
			Some(id) => self.source_message(id, thread).await,
			None => Ok(None),
		}
	}
	async fn source_run(&mut self, id: Uuid, thread: Uuid) -> Result<Option<RunMetadata>> {
		source_run_metadata(self.access, id, thread).await
	}
	async fn source_conversation(
		&mut self,
		id: Uuid,
		thread: Uuid,
	) -> Result<Option<Conversation>> {
		if let Some(conversation) = self.access.read_lookups.conversation(id, thread) {
			return Ok(conversation);
		}
		crate::apps::workspaces::models::Conversation::read_in(self.access.tx.as_mut(), id, thread)
			.await
			.map_err(Into::into)
	}
	async fn source_generation(&mut self, id: Uuid, thread: Uuid) -> Result<Option<Request>> {
		crate::apps::execution::generation::models::GenerationRequest::read_in(
			self.access.tx.as_mut(),
			id,
			thread,
		)
		.await
		.map_err(Into::into)
	}
	async fn run_base_visible(&mut self, run: &RunMetadata) -> Result<bool> {
		self.access.run_base_visible(run).await.map_err(Into::into)
	}
	async fn run_dependency_visible(&mut self, run: &RunMetadata) -> Result<bool> {
		if self.access.read_lookups.dependency_passed(run.id, true) {
			return Ok(true);
		}
		let visible = if !run.is_local(&self.access.node_id) {
			self.run_base_visible(run).await?
		} else {
			aidash_application::authorization::visibility::local_dependency_without_memory_visible(
				&mut crate::bootstrap::native_run_visibility_scope(self.access),
				run,
			)
			.await?
		};
		if visible {
			self.access.read_lookups.remember_dependency(run.id, true);
		}
		Ok(visible)
	}
	async fn classified_run_dependency_visible(
		&mut self,
		run: &RunMetadata,
		pending: &mut Vec<Uuid>,
	) -> Result<bool> {
		let require_memory = !run.is_local(&self.access.node_id);
		aidash_application::authorization::visibility::classified_local_dependency_visible(
			self,
			run,
			pending,
			require_memory,
		)
		.await
	}
	async fn generation_visible(&mut self, job: &Request) -> Result<bool> {
		aidash_application::generation::visibility::local_visible(
			&mut crate::bootstrap::native_generation_visibility_scope(self.access),
			job,
		)
		.await
	}
}

#[cfg(test)]
mod projection_tests {
	use super::*;

	#[test]
	fn provenance_reads_metadata_without_run_state() {
		let run = Uuid::from_u128(1);
		let thread = Uuid::from_u128(2);
		let sql = source_run_query(run, thread).to_string(PostgresQueryBuilder);
		let (columns, predicate) = sql.split_once(" FROM ").unwrap();
		assert!(!columns.contains('*'), "{sql}");
		assert!(
			!columns.contains("context") && !columns.contains("pending"),
			"{sql}"
		);
		for field in [
			"id",
			"task_id",
			"thread_id",
			"phase",
			"control",
			"control_source",
		] {
			assert!(columns.contains(&format!(r#""{field}""#)), "{sql}");
		}
		assert!(predicate.contains(&format!("\"id\" = '{run}'")), "{sql}");
		assert!(
			predicate.contains(&format!("\"thread_id\" = '{thread}'")),
			"{sql}"
		);
	}
}
