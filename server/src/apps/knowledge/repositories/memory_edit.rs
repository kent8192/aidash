//! Memory Edit holds the active path and source proofs until the enclosing
//! authority transaction commits the revision, provenance and human answer.
use super::{
	external_memory,
	memory_documents::{Address, Audit, phase2, snapshot},
	memory_lookup::Authority,
	memory_promotion::{MAX_RUN_WALK, load_run},
};
use crate::{
	Error, Result,
	apps::{
		collections::aidash_models::AppRunReadRow,
		drives::repository as drives,
		identity::models::{
			AuthorizationExecution, AuthorizationRunOutput, AuthorizationRunRead,
			AuthorizationRunRemoteRead, AuthorizationThread,
		},
		knowledge::models::{
			SemanticRunRead,
			memory_documents::{
				MemoryAmendment as Amendment, MemoryDocument as Document,
				MemoryDocumentSource as Link, MemorySource as Source,
			},
		},
		workspaces::models::{DutyRecord, Message, Task, Thread},
	},
	database::{
		lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
		native,
	},
};
use aidash_domain::{
	memory::{
		documents::{DocumentKind, MemoryScope, PersonalOwner, ProvenanceRef},
		dreaming::{excerpt_from_body, sanitize_summary},
		edit::{Amend, Proposal, Publication, mark_confirmed},
		synthesis::Sources,
	},
	nodes::NodeName,
};
use chrono::Utc;
use reinhardt::{
	core::exception::Error as FrameworkError,
	db::{associations::ForeignKeyField, backends::TransactionExecutor, orm::Model},
	query::{
		Alias, Condition, Expr, ExprTrait, Order, PostgresQueryBuilder, Query,
		QueryStatementBuilder,
	},
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use uuid::Uuid;

type Tx = dyn TransactionExecutor;

/// Somebody is deleting or withdrawing an input of the edit right now. The Read
/// Recheck before an edit already holds sources, so waiting for the other side
/// here could be waiting in a circle.
fn busy() -> Error {
	Error::Conflict(
		"Something this Run read is being deleted or withdrawn. Re-read and try again.".into(),
	)
}

/// Lock the document at `address` against every other writer. `known` is the
/// state that `inputs` was collected for, and those inputs are already held, so
/// the locks follow the order described at [`phase2::lock_topic`].
pub(crate) async fn lock(
	tx: &mut native::Transaction,
	address: &Address<'_>,
	known: Option<&Document>,
	index: bool,
) -> Result<Option<Document>> {
	let new;
	let topic = match known {
		Some(doc) => doc,
		// The path has no row to lock on create. The topic has a lock anyway.
		None => {
			new = address.new_document(DocumentKind::Topic, address.path.as_str(), "");
			&new
		}
	};
	phase2::lock_topic(tx, topic, index).await?;
	address.find(&mut **tx, true).await
}

/// A direction in force, with the section of the document that it confirms now.
pub(crate) struct Confirmed {
	pub section: String,
	pub row: Amendment,
}

/// The directions in force in this document, found by the mapping stored with
/// it. Another section with the same wording is never taken for one of them.
/// With `lock`, only these rows are locked. Their sources are inputs of the edit
/// and held already, so an erasure of one of them waits there, not here.
pub(crate) async fn active(
	tx: &mut native::Transaction,
	doc: &Document,
	lock: bool,
) -> Result<Vec<Confirmed>> {
	let mut sections = phase2::confirmed_sections(doc);
	if sections.is_empty() {
		// Only another part of the topic can have made this one verified.
		if doc.verification == "verified"
			&& !(phase2::is_canonical(doc)
				&& phase2::topic_parts(tx, doc)
					.await?
					.iter()
					.any(|part| !phase2::confirmed_sections(part).is_empty()))
		{
			return Err(Error::Conflict("memory document is out of date".into()));
		}
		return Ok(vec![]);
	}
	let ids: BTreeSet<Uuid> = sections.keys().copied().collect();
	if lock {
		lock_order::late::query_all(
			&mut **tx,
			LockResource::MemoryAmendments,
			ids.iter().copied().map(LockKey::Uuid).collect(),
			LockMode::Update,
			Query::select()
				.column("id")
				.from(Amendment::table_name())
				.and_where(Expr::col("tenant").eq(doc.tenant.as_str()))
				.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
				.order_by("id", Order::Asc)
				.to_owned(),
			Some("id"),
		)
		.await?;
	}
	let rows = Amendment::objects()
		.filter(Amendment::field_tenant().eq(&doc.tenant))
		.filter(Amendment::field_id().is_in(ids.into_iter().collect::<Vec<_>>()))
		.order_by(&["id"])
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?;
	let found: Vec<_> = rows
		.into_iter()
		.filter(phase2::in_force)
		.filter_map(|row| {
			let section = sections.remove(&row.id)?;
			Some(Confirmed { section, row })
		})
		.collect();
	// A mapped direction that no longer holds means the document is out of date.
	if sections.is_empty() {
		Ok(found)
	} else {
		Err(Error::Conflict("memory document is out of date".into()))
	}
}

pub(crate) async fn save(tx: &mut Tx, doc: &Document) -> Result<()> {
	Document::objects()
		.save_with_executor(tx, doc)
		.await
		.map_err(FrameworkError::from)?;
	Ok(())
}

pub(crate) async fn ensure_interactive(
	tx: &mut Tx,
	thread: Uuid,
	task: Option<Uuid>,
) -> Result<()> {
	if !DutyRecord::objects()
		.filter(DutyRecord::field_thread_id().eq(thread))
		.all_with_executor(tx)
		.await
		.map_err(FrameworkError::from)?
		.is_empty()
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	if let Some(id) = task
		&& Task::objects()
			.filter(Task::field_id().eq(id))
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.pop()
			.is_none_or(|t| t.started_by_duty.is_some())
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	Ok(())
}

async fn thread_boundary(
	tx: &mut Tx,
	tenant: &str,
	thread: Uuid,
	subject: &str,
) -> Result<Publication> {
	let row = Thread::objects()
		.filter(Thread::field_id().eq(thread))
		.filter(Thread::field_tenant().eq(tenant))
		.all_with_executor(tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	if row.deleted_at.is_some() {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	if row.node_readable {
		return Ok(Publication::Node(NodeName::parse(&row.node)?));
	}
	let owner = AuthorizationThread::objects()
		.filter(AuthorizationThread::field_thread_id().eq(thread))
		.filter(AuthorizationThread::field_tenant().eq(tenant))
		.all_with_executor(tx)
		.await
		.map_err(FrameworkError::from)?
		.pop();
	if owner.is_none_or(|o| o.owner_subject != subject) {
		return Ok(Publication::Restricted);
	}
	// A limited Thread stays restricted even if the requester owns it.
	let foreign = native::query(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new(Message::table_name()))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(Expr::col("run_id").is_null())
			.and_where(Expr::col("sender").ne(subject))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?;
	Ok(if foreign.is_some() {
		Publication::Restricted
	} else {
		Publication::Own
	})
}

/// Whether a Run called an external service, read app data, or recorded Drive
/// prefix/snapshot dependencies. No one recorded who may see such content, so
/// it never leaves the reader's own memory. The same rule blocks Episode
/// Promotion.
async fn read_outside(tx: &mut native::Transaction, tenant: &str, run: Uuid) -> Result<bool> {
	let Some(record) = load_run(tx, tenant, run).await? else {
		return Ok(true);
	};
	let has_drive_prefix_dep = !crate::apps::drives::models::DriveReadDependenciesRow::objects()
		.filter(crate::apps::drives::models::DriveReadDependenciesRow::field_tenant().eq(tenant))
		.filter(crate::apps::drives::models::DriveReadDependenciesRow::field_run_id().eq(run))
		.limit(1)
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.is_empty();
	Ok(
		external_memory::RunSources::load_with_tx(&mut **tx, &record)
			.await?
			.has_external_invocation
			|| has_drive_prefix_dep
			|| native::query(
				&Query::select()
					.column(Alias::new("id"))
					.from(Alias::new(AppRunReadRow::table_name()))
					.and_where(Expr::col("tenant").eq(tenant))
					.and_where(Expr::col("run_id").eq(Expr::value(run)))
					.limit(1)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **tx)
			.await?
			.is_some(),
	)
}

#[derive(Default)]
pub(crate) struct Inputs {
	refs: HashSet<ProvenanceRef>,
	index_links: HashSet<(ProvenanceRef, String)>,
	boundaries: Vec<Publication>,
	/// Inputs that may have no memory source yet. The edit's own source names
	/// them, so that deleting one of them still reaches the document.
	drive_entries: BTreeSet<Uuid>,
	threads: BTreeSet<Uuid>,
	/// Runs whose reads are part of these inputs.
	runs: HashSet<Uuid>,
	/// These are the inputs behind a source that an earlier Run wrote, not those
	/// of the edit. They only decide how far that source may travel.
	origin: bool,
}

/// The Run that a source in the reader's own memory was learned from. What that
/// Run had read is not part of the source, so its boundary has to be derived.
fn origin_run(subject: &str, source: &Source) -> Result<Option<Uuid>> {
	if source.source_kind == "memory_edit"
		&& source.scope_kind == "personal"
		&& source.metadata.0["owner_subject"] == subject
		&& source.metadata.0["publishable"] == true
	{
		let run: Uuid = serde_json::from_value(source.metadata.0["run_id"].clone())
			.map_err(|_| Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible))?;
		return Ok(Some(run));
	}
	let origin = &source.metadata.0["origin"];
	if source.source_kind == "drive"
		|| origin["scope"]
			!= json!(MemoryScope::Personal(PersonalOwner::Subject(
				subject.into()
			))) {
		return Ok(None);
	}
	let run: Option<Uuid> = serde_json::from_value(origin["origin_run_id"].clone())
		.map_err(|_| Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible))?;
	// Only a message or an answer that a person wrote has no Run behind it.
	if run.is_none() && !matches!(source.source_kind.as_str(), "message" | "response") {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	Ok(run)
}

/// How far the holder of a source lets its content travel, judged from what the
/// host stored with it. Dreaming stores an `origin`, Memory Edit an owner. For a
/// source with an [`origin_run`], the reads of that Run narrow the result.
async fn publication(
	tx: &mut Tx,
	tenant: &str,
	subject: &str,
	source: &Source,
) -> Result<Publication> {
	let meta = &source.metadata.0;
	if meta["third_party_restricted"] == true || meta["origin"]["third_party_restricted"] == true {
		return Ok(Publication::Restricted);
	}
	if let Ok(scope) = serde_json::from_value::<MemoryScope>(meta["origin"]["scope"].clone()) {
		return Ok(match scope {
			MemoryScope::Tenant => Publication::Tenant,
			MemoryScope::Node(node) => Publication::Node(node),
			// Other people may have written in the Thread it was learned from.
			MemoryScope::Personal(PersonalOwner::Subject(owner))
				if owner == subject && source.source_kind != "drive" =>
			{
				let thread = serde_json::from_value(meta["thread_id"].clone()).map_err(|_| {
					Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible)
				})?;
				thread_boundary(tx, tenant, thread, subject).await?
			}
			_ => Publication::Restricted,
		});
	}
	Ok(match source.scope_kind.as_str() {
		"tenant" => Publication::Tenant,
		"node" => Publication::Node(NodeName::parse(meta["node"].as_str().ok_or(
			Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
		)?)?),
		"personal" if meta["owner_subject"] == subject && meta["publishable"] == true => {
			Publication::Own
		}
		_ => Publication::Restricted,
	})
}

impl Inputs {
	fn admit(&self, target: &MemoryScope) -> Result<()> {
		if self.boundaries.iter().all(|b| b.permits(target)) {
			Ok(())
		} else {
			Err(Error::Invalid("A source this Run read cannot be published to that scope. Independent human publication is required.".into()))
		}
	}

	// Direct reads have no sharing grant. Match the concrete resource, never
	// a grant for a different publication of that resource.
	async fn direct(
		&mut self,
		tx: &mut Tx,
		tenant: &str,
		subject: &str,
		kind: &str,
		id: Uuid,
	) -> Result<()> {
		if kind == "drive_file" {
			return self.drive(tx, tenant, subject, id).await;
		}
		let source = Source::objects()
			.filter(Source::field_tenant().eq(tenant))
			.filter(Source::field_source_kind().eq(kind))
			.filter(Source::field_source_key().eq(id.to_string()))
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.pop();
		if let Some(source) = source {
			self.refs.insert(ProvenanceRef {
				source_id: source.id,
				source_revision: source.source_revision,
				grant_id: None,
			});
		}
		Ok(())
	}

	/// Phase 1 keys a Drive source by the learning request and keeps the file in
	/// its evidence. One file can have a source for each scope it was learned in.
	async fn drive(&mut self, tx: &mut Tx, tenant: &str, subject: &str, entry: Uuid) -> Result<()> {
		self.drive_entries.insert(entry);
		let ids: Vec<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new(Source::table_name()))
				.and_where(Expr::col("tenant").eq(tenant))
				.cond_where(
					Condition::any()
						.add(
							Condition::all()
								.add(Expr::col("source_kind").eq("drive"))
								.add(phase2::fences::drive_entry().eq(entry.to_string())),
						)
						.add(
							Condition::all()
								.add(Expr::col("source_kind").eq("drive_file"))
								.add(Expr::col("source_key").eq(entry.to_string())),
						),
				)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut *tx)
		.await?;
		let mut best: Option<(u8, ProvenanceRef)> = None;
		if !ids.is_empty() {
			for source in Source::objects()
				.filter(Source::field_tenant().eq(tenant))
				.filter(Source::field_id().is_in(ids))
				.order_by(&["id"])
				.all_with_executor(&mut *tx)
				.await
				.map_err(FrameworkError::from)?
			{
				if source.do_not_relearn {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					));
				}
				if source.status == "revoked" {
					continue;
				}
				let rank = match publication(tx, tenant, subject, &source).await? {
					Publication::Tenant => 3,
					Publication::Node(_) => 2,
					Publication::Own => 1,
					Publication::Restricted => 0,
				};
				if best.is_none_or(|(widest, _)| rank > widest) {
					best = Some((
						rank,
						ProvenanceRef {
							source_id: source.id,
							source_revision: source.source_revision,
							grant_id: None,
						},
					));
				}
			}
		}
		match best {
			Some((_, reference)) => {
				self.refs.insert(reference);
			}
			// A Drive file is restricted unless the host recorded publication.
			None => self.boundaries.push(Publication::Restricted),
		}
		Ok(())
	}

	// Wave 1 has no document delivery. Once the lookup journal is installed,
	// consume its durable entries, including L0, independent of context offload.
	async fn delivered(
		&mut self,
		tx: &mut Tx,
		tenant: &str,
		subject: &str,
		run: Uuid,
		remote: bool,
	) -> Result<()> {
		let (table, column) = if remote {
			("memory_remote_document_reads", "grant_id")
		} else {
			("memory_document_reads", "run_id")
		};
		if native::query(
			&Query::select()
				.column(Alias::new("tablename"))
				.from(Alias::new("pg_tables"))
				.and_where(Expr::col("tablename").eq(table))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *tx)
		.await?
		.is_none()
		{
			return Ok(());
		}
		for row in native::query(
			&Query::select()
				.columns(["document_id", "revision", "scope", "provenance"].map(Alias::new))
				.from(Alias::new(table))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col(column).eq(Expr::value(run)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut *tx)
		.await?
		{
			let id: Uuid = row.try_get("document_id")?;
			let revision: i64 = row.try_get("revision")?;
			let scope: MemoryScope = serde_json::from_value(row.try_get("scope")?)?;
			let refs: Vec<ProvenanceRef> = serde_json::from_value(row.try_get("provenance")?)?;
			// Withdrawing one source retires the whole index revision. The rows
			// this Run got stand on their own recorded sources.
			if Document::objects()
				.filter(Document::field_tenant().eq(tenant))
				.filter(Document::field_id().eq(id))
				.all_with_executor(tx)
				.await
				.map_err(FrameworkError::from)?
				.pop()
				.is_none_or(|d| {
					d.revision < revision || d.revoked && (d.doc_kind != "index" || refs.is_empty())
				}) {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
			self.record_delivery(subject, scope, refs);
		}
		Ok(())
	}

	fn record_delivery(&mut self, subject: &str, scope: MemoryScope, refs: Vec<ProvenanceRef>) {
		self.boundaries.push(match scope {
			MemoryScope::Tenant => Publication::Tenant,
			MemoryScope::Node(node) => Publication::Node(node),
			// Personal ownership alone does not prove a third party's data publishable.
			MemoryScope::Personal(PersonalOwner::Subject(owner))
				if owner == subject && !refs.is_empty() =>
			{
				Publication::Own
			}
			_ => Publication::Restricted,
		});
		self.refs.extend(refs);
	}

	/// Collect what these Runs, and every Run behind what they read, had read.
	async fn walk(
		&mut self,
		tx: &mut native::Transaction,
		tenant: &str,
		subject: &str,
		home: Option<Uuid>,
		mut runs: Vec<Uuid>,
	) -> Result<()> {
		let mut threads: HashSet<Uuid> = home.into_iter().collect();
		while let Some(run) = runs.pop() {
			if !self.runs.insert(run) {
				continue;
			}
			if self.origin && self.runs.len() > MAX_RUN_WALK {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
			self.direct(&mut **tx, tenant, subject, "run", run).await?;
			self.delivered(&mut **tx, tenant, subject, run, false)
				.await?;
			if !SemanticRunRead::for_run(&mut **tx, run).await?.is_empty()
				|| !AuthorizationRunRemoteRead::for_run(&mut **tx, run, true)
					.await?
					.is_empty() || read_outside(tx, tenant, run).await?
			{
				self.boundaries.push(Publication::Restricted);
			}
			for (thread, kind, id) in AuthorizationRunRead::for_run(&mut **tx, run).await? {
				threads.insert(thread);
				self.direct(&mut **tx, tenant, subject, &kind, id).await?;
				match kind.as_str() {
					"run" => runs.push(id),
					"task" => runs
						.extend(AuthorizationExecution::source_run_for_task(&mut **tx, id).await?),
					// The publication of a file does not name its producer among
					// the Run outputs. The version that added the file does.
					"drive_file" => {
						let file = drives::load_sources(&mut **tx, tenant, &[id])
							.await?
							.pop()
							.ok_or(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::NotVisible,
							))?;
						runs.extend(file.producer());
					}
					_ => {}
				}
				runs.extend(AuthorizationRunOutput::producers(&mut **tx, thread, &kind, id).await?);
			}
		}
		for thread in threads {
			if Some(thread) != home {
				self.threads.insert(thread);
			}
			self.direct(&mut **tx, tenant, subject, "thread", thread)
				.await?;
			self.boundaries
				.push(thread_boundary(&mut **tx, tenant, thread, subject).await?);
		}
		Ok(())
	}

	/// Hold the Threads and files behind this edit until it commits. A deletion
	/// that comes later finds the source of the edit and withdraws it. After an
	/// earlier one, the edit has to stop, even if no source was ever recorded.
	/// This never waits, see [`busy`].
	async fn hold(&self, tx: &mut native::Transaction, tenant: &str, home: Uuid) -> Result<()> {
		let threads: BTreeSet<Uuid> = self.threads.iter().copied().chain([home]).collect();
		let mut live = Query::select();
		live.column(Alias::new("id"))
			.from(Alias::new(Thread::table_name()))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").is_in(threads.iter().map(|id| Expr::value(*id))))
			.and_where(Expr::col("deleted_at").is_null())
			.order_by(Alias::new("id"), Order::Asc);
		let found: Vec<Uuid> = native::query_scalar(&live.to_string(PostgresQueryBuilder))
			.scalar_all(&mut **tx)
			.await?;
		if found.len() != threads.len() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
		// A deletion takes the full row lock. Ordinary updates of a Thread go on.
		let held = lock_order::locked_ids(
			&mut **tx,
			LockResource::Threads,
			threads.iter().copied().map(LockKey::Uuid).collect(),
			LockMode::KeyShare,
			Some(NonBlocking::SkipLocked),
			live,
			"id",
		)
		.await?;
		if held.len() != threads.len() {
			return Err(busy());
		}
		match drives::hold_files(tx, tenant, &self.drive_entries).await? {
			drives::Hold::Held => Ok(()),
			drives::Hold::Deleted => Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			)),
			drives::Hold::Busy => Err(busy()),
		}
	}

	/// The sources that this document names now, with the index row of each.
	async fn links(tx: &mut Tx, doc: &Document) -> Result<Vec<(ProvenanceRef, Option<String>)>> {
		Ok(Link::objects()
			.filter(Link::field_tenant().eq(&doc.tenant))
			.filter(Link::field_document_id().eq(doc.id))
			.filter(Link::field_document_revision().eq(doc.revision))
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.into_iter()
			.map(|link| {
				let reference = ProvenanceRef {
					source_id: link.source_id,
					source_revision: link.source_revision,
					grant_id: link.grant_id,
				};
				(reference, link.index_entry_key)
			})
			.collect())
	}

	/// Add the sources of the document that the edit changes.
	async fn document(&mut self, tx: &mut Tx, doc: &Document, active: &[Confirmed]) -> Result<()> {
		// Confirmed wording can survive snapshot retention and a rebuild.
		for confirmed in active {
			self.refs
				.extend(confirmed.row.inherited_provenance.0.iter().copied());
		}
		for (reference, key) in Self::links(tx, doc).await? {
			if let Some(key) = key {
				self.index_links.insert((reference, key));
			}
			self.refs.insert(reference);
		}
		Ok(())
	}

	/// Whether the locked document still rests on the sources held for it. The
	/// first part of a topic can gain sources without a new revision.
	pub(crate) async fn covers(
		&self,
		tx: &mut native::Transaction,
		doc: &Document,
		active: &[Confirmed],
	) -> Result<bool> {
		let mut current = Self::default();
		current.document(&mut **tx, doc, active).await?;
		Ok(current.refs.is_subset(&self.refs) && current.index_links.is_subset(&self.index_links))
	}

	/// Check every collected source at once, and hold them against a withdrawal
	/// until the edit commits. A shared lock is enough, and lets edits of other
	/// documents that read the same sources proceed. This never waits, see
	/// [`busy`].
	async fn sources(
		&mut self,
		tx: &mut native::Transaction,
		tenant: &str,
		subject: &str,
	) -> Result<()> {
		let refs: Vec<ProvenanceRef> = self.refs.iter().copied().collect();
		if refs.is_empty() {
			return Ok(());
		}
		let reader = [subject.to_owned()];
		let mut authority = Authority::load(tx, tenant, &refs, false).await?;
		if !authority.permits(&reader, None, &refs) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ReadRecheckFailed,
			));
		}
		if !self.origin {
			authority = Authority::try_hold(tx, tenant, &refs).await?;
			if !authority.permits(&reader, None, &refs) {
				return Err(busy());
			}
		}
		let ids: BTreeSet<Uuid> = refs.iter().map(|r| r.source_id).collect();
		let stored: BTreeMap<Uuid, Source> = Source::objects()
			.filter(Source::field_tenant().eq(tenant))
			.filter(Source::field_id().is_in(ids.into_iter().collect::<Vec<_>>()))
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?
			.into_iter()
			.map(|source| (source.id, source))
			.collect();
		let mut origins = vec![];
		for r in refs {
			let boundary = if let Some(id) = r.grant_id {
				match authority.grant_scope(id).ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))? {
					("tenant", _) => Publication::Tenant,
					("node", Some(node)) => Publication::Node(NodeName::parse(node)?),
					_ => {
						return Err(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						));
					}
				}
			} else {
				let source = stored.get(&r.source_id).ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
				match publication(&mut **tx, tenant, subject, source).await? {
					Publication::Restricted => Publication::Restricted,
					own => match origin_run(subject, source) {
						Ok(run) => {
							origins.extend(run.filter(|run| !self.runs.contains(run)));
							own
						}
						Err(_) => Publication::Restricted,
					},
				}
			};
			self.boundaries.push(boundary);
		}
		// Nothing can narrow the result further once a single input is restricted.
		if !origins.is_empty() && !self.boundaries.contains(&Publication::Restricted) {
			let mut behind = Self {
				runs: std::mem::take(&mut self.runs),
				origin: true,
				..Default::default()
			};
			let outcome = match behind.walk(tx, tenant, subject, None, origins).await {
				Ok(()) => Box::pin(behind.sources(tx, tenant, subject)).await,
				Err(error) => Err(error),
			};
			self.runs = behind.runs;
			match outcome {
				Ok(()) => self.boundaries.extend(behind.boundaries),
				// Gone, withdrawn or no longer readable. The reader keeps the
				// source, but nobody can show that it may be published.
				Err(Error::ForbiddenBecause(_)) => {
					self.boundaries.push(Publication::Restricted);
				}
				Err(error) => return Err(error),
			}
		}
		Ok(())
	}
}

/// Whether text that rests on this source, which no grant covers, may travel to
/// `target`. The reads of the Run that the source was learned from narrow it.
/// The caller holds the source.
pub(super) async fn may_travel(
	tx: &mut native::Transaction,
	tenant: &str,
	subject: &str,
	source: ProvenanceRef,
	target: &MemoryScope,
) -> Result<bool> {
	let mut inputs = Inputs {
		refs: HashSet::from([source]),
		origin: true,
		..Default::default()
	};
	match inputs.sources(tx, tenant, subject).await {
		Ok(()) => Ok(inputs.boundaries.iter().all(|b| b.permits(target))),
		Err(Error::ForbiddenBecause(_)) => Ok(false),
		Err(error) => Err(error),
	}
}

pub(crate) struct Reader<'a> {
	pub tenant: &'a str,
	pub subject: &'a str,
	pub thread: Uuid,
	pub run: Uuid,
	pub grant: Option<Uuid>,
}

/// Everything the edit rests on, held until it commits. `doc` is what the caller
/// found before it locked the topic. [`Inputs::covers`] checks it afterwards.
pub(crate) async fn inputs(
	tx: &mut native::Transaction,
	reader: &Reader<'_>,
	target: &MemoryScope,
	doc: Option<&Document>,
) -> Result<Inputs> {
	let mut inputs = Inputs::default();
	let tenant = reader.tenant;
	let subject = reader.subject;
	if let Some(grant) = reader.grant {
		inputs.boundaries.push(Publication::Restricted);
		inputs
			.delivered(&mut **tx, tenant, subject, grant, true)
			.await?;
	} else {
		inputs
			.walk(tx, tenant, subject, Some(reader.thread), vec![reader.run])
			.await?;
	}
	inputs.hold(tx, tenant, reader.thread).await?;
	if let Some(doc) = doc {
		let active = active(tx, doc, false).await?;
		inputs.document(&mut **tx, doc, &active).await?;
	}
	inputs.sources(tx, tenant, subject).await?;
	inputs.admit(target)?;
	Ok(inputs)
}

/// Write `body` as the next revision of the locked document.
pub(crate) async fn persist(
	tx: &mut native::Transaction,
	doc: &mut Document,
	body: String,
	reader: &Reader<'_>,
	mut inputs: Inputs,
	edit: &Amend,
	confirmation: Option<(&str, Vec<Confirmed>)>,
) -> Result<()> {
	let now = Utc::now();
	let prior = phase2::edits(tx, doc).await?;
	doc.body = body;
	doc.revision = edit.expected_revision + 1;
	let publishable = inputs
		.boundaries
		.iter()
		.all(|b| matches!(b, Publication::Own | Publication::Tenant));
	// The text can repeat what another person controls, so it stays readable
	// only as long as its writer can open these Threads.
	let restricted_threads = (doc.owner_kind.as_deref() == Some("subject")
		&& inputs.boundaries.contains(&Publication::Restricted))
	.then(|| -> BTreeSet<Uuid> {
		inputs
			.threads
			.iter()
			.copied()
			.chain([reader.thread])
			.collect()
	});
	let source = Source {
		id: Uuid::new_v4(),
		tenant: doc.tenant.clone(),
		source_kind: "memory_edit".into(),
		source_key: format!("{}:{}:{}", reader.run, doc.id, doc.revision),
		source_revision: doc.revision,
		scope_kind: doc.scope_kind.clone(),
		status: "complete".into(),
		revocation_kind: None,
		grant_id: None,
		do_not_relearn: false,
		fence_epoch: 0,
		// No other source is a later version of this one.
		canonical_source_key: None,
		effective_at: Some(now),
		metadata: json!({
			"run_id":reader.run, "thread_id":reader.thread, "owner_subject":reader.subject,
			"node":doc.node, "publishable":publishable,
			"drive_entries":inputs.drive_entries, "read_threads":inputs.threads,
			"restricted_threads":restricted_threads
		})
		.into(),
	};
	Source::objects()
		.insert_with_executor(&mut **tx, &source)
		.await
		.map_err(FrameworkError::from)?;
	inputs.refs.insert(ProvenanceRef {
		source_id: source.id,
		source_revision: source.source_revision,
		grant_id: None,
	});
	let is_confirmation = confirmation.is_some();
	// What the index shows as `[Verified]`: the newest direction still in force.
	let mut confirmed = None;
	let editor = if let Some((actor, active)) = confirmation {
		let section = edit.section();
		let clear = edit.proposal == Some(Proposal::Clear);
		let id = Uuid::new_v4();
		let (replaced, kept): (Vec<_>, Vec<_>) =
			active.into_iter().partition(|a| a.section == section);
		let mut sections = phase2::confirmed_sections(doc);
		let mut marked: BTreeMap<String, String> = kept
			.iter()
			.map(|a| (a.section.clone(), a.row.applicability.clone()))
			.collect();
		if !clear {
			let row = Amendment {
				id,
				tenant: doc.tenant.clone(),
				document: ForeignKeyField::new(),
				// A successor has to belong to the document of the direction it
				// replaces, even after the section moved to another part.
				document_id: replaced.first().map_or(doc.id, |a| a.row.document_id),
				stable_section_id: section.clone(),
				exact_wording: edit.wording(&doc.body)?.into(),
				applicability: edit.applicability.clone().ok_or_else(|| {
					Error::Invalid("memory edit applicability is required".into())
				})?,
				author_subject: reader.subject.into(),
				confirmed_by: actor.into(),
				confirmed_at: now,
				superseded_by: None,
				cleared_at: None,
				cleared_by: None,
				inherited_provenance: inputs.refs.iter().copied().collect::<Vec<_>>().into(),
				erased_at: None,
			};
			Amendment::objects()
				.insert_with_executor(&mut **tx, &row)
				.await
				.map_err(FrameworkError::from)?;
			sections.insert(id, section.clone());
			marked.insert(section, row.applicability);
			confirmed = Some(row.exact_wording);
		} else {
			confirmed = kept
				.iter()
				.max_by_key(|a| a.row.confirmed_at)
				.map(|a| a.row.exact_wording.clone());
		}
		for Confirmed { row: mut old, .. } in replaced {
			sections.remove(&old.id);
			if clear {
				old.cleared_at = Some(now);
				old.cleared_by = Some(actor.into())
			} else {
				old.superseded_by = Some(id)
			}
			Amendment::objects()
				.save_with_executor(&mut **tx, &old)
				.await
				.map_err(FrameworkError::from)?;
		}
		doc.verification = if sections.is_empty() {
			"unverified"
		} else {
			"verified"
		}
		.into();
		// The labels in the body come from the directions, so they change in the
		// same revision as the directions do.
		doc.body = mark_confirmed(&doc.body, &marked);
		doc.metadata.0["confirmed"] = json!(sections);
		"human"
	} else {
		"agent"
	};
	doc.updated_at = now;
	let refs: Sources = inputs.refs.iter().copied().collect();
	if doc.doc_kind == "topic" {
		phase2::keep_edits(doc, prior, &refs);
	}
	let verified_summary = confirmed.as_deref().and_then(sanitize_summary);
	// The index labels a verified document's summary `[Verified]`, so an edit
	// nobody confirmed must not replace it.
	let summary = verified_summary
		.or_else(|| {
			edit.summary
				.as_deref()
				.filter(|_| is_confirmation || doc.verification != "verified")
				.and_then(sanitize_summary)
		})
		.or_else(|| {
			// It can be the wording that this change takes the confirmation from.
			doc.metadata.0["summary"]
				.as_str()
				.filter(|_| !is_confirmation)
				.and_then(sanitize_summary)
		})
		.or_else(|| excerpt_from_body(&doc.body));
	if let Some(summary) = summary {
		doc.metadata.0["summary"] = json!(summary);
	} else if let Some(meta) = doc.metadata.0.as_object_mut() {
		meta.remove("summary");
	}
	let key = aidash_domain::registry::rules::digest(&json!(edit.idempotency_key));
	doc.metadata.0["receipts"][&key] = json!({"revision":doc.revision,"digest":aidash_domain::registry::rules::digest(&json!(edit))});
	doc.metadata.0["pending_verification"] = json!({});
	doc.metadata.0["verification"] = json!(doc.verification);
	if doc.revision == 1 {
		Document::objects()
			.insert_with_executor(&mut **tx, doc)
			.await
			.map_err(FrameworkError::from)?;
	} else {
		save(&mut **tx, doc).await?;
	}
	snapshot(
		&mut **tx,
		doc,
		Audit {
			editor_kind: editor,
			reason: &edit.reason,
			idempotency_key: &edit.idempotency_key,
		},
	)
	.await?;
	let inherited = inputs
		.index_links
		.into_iter()
		.map(|(r, key)| (r, Some(key)));
	for (r, index_entry_key) in inputs.refs.into_iter().map(|r| (r, None)).chain(inherited) {
		Link::objects()
			.insert_with_executor(
				&mut **tx,
				&Link {
					id: Uuid::new_v4(),
					tenant: doc.tenant.clone(),
					document: ForeignKeyField::new(),
					document_id: doc.id,
					document_revision: doc.revision,
					index_entry_key,
					source: ForeignKeyField::new(),
					source_id: r.source_id,
					source_revision: r.source_revision,
					grant_id: r.grant_id,
				},
			)
			.await
			.map_err(FrameworkError::from)?;
	}
	if is_confirmation {
		let proposed = edit.summary.as_deref().map(|text| (text, &refs));
		phase2::refresh_canonical(tx, doc, proposed).await?;
	}
	Ok(())
}

#[cfg(test)]
mod tests;
