//! Memory Edit holds the active path and source proofs until the enclosing
//! authority transaction commits the revision, provenance and human answer.
use super::{
	memory_documents::{Address, Audit, phase2, snapshot},
	memory_lookup::Authority,
};
use crate::{
	Error, Result,
	apps::{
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
			memory_records::MemoryRunRead,
		},
		workspaces::models::{DutyRecord, Message, Task, Thread},
	},
	database::native,
};
use aidash_domain::{
	memory::{
		documents::{MemoryScope, PersonalOwner, ProvenanceRef},
		dreaming::{excerpt_from_body, sanitize_summary},
		edit::{Amend, Piece, Proposal, Publication, pieces},
	},
	nodes::NodeName,
};
use chrono::Utc;
use reinhardt::{
	core::exception::Error as FrameworkError,
	db::{
		associations::ForeignKeyField,
		backends::TransactionExecutor,
		orm::{Model, execution::convert_values},
	},
	query::{
		Alias, Condition, Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query,
		QueryStatementBuilder, SimpleExpr,
	},
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use uuid::Uuid;

type Tx = dyn TransactionExecutor;

pub(crate) async fn lock(tx: &mut Tx, address: &Address<'_>) -> Result<Option<Document>> {
	// The path has no row to lock on create. Use the same key for every writer.
	let key = serde_json::to_string(&("memory_edit", address.tenant, address.scope, address.path))?;
	let (sql, values) = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"pg_advisory_xact_lock".into_iden(),
			vec![SimpleExpr::FunctionCall(
				"hashtextextended".into_iden(),
				vec![Expr::value(key).into(), Expr::value(0_i64).into()],
			)],
		))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	address.find(tx, true).await
}

/// The confirmed directions that hold in this document. A rebuild can move a
/// confirmed section to another part of the topic, or give it a new ID there, so
/// each one gets the ID of the section that has its wording now.
pub(crate) async fn active(tx: &mut native::Transaction, doc: &Document) -> Result<Vec<Amendment>> {
	let mut documents = phase2::topic_documents(tx, doc).await?;
	documents.push(doc.id);
	let mut rows = Amendment::objects()
		.filter(Amendment::field_tenant().eq(&doc.tenant))
		.filter(Amendment::field_document_id().is_in(documents))
		.order_by(&["id"])
		.select_for_update()
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?;
	rows.retain(|a| {
		a.erased_at.is_none()
			&& a.cleared_at.is_none()
			&& a.superseded_by.is_none()
			&& (a.document_id == doc.id || doc.body.contains(&a.exact_wording))
	});
	for a in &mut rows {
		let mut ids = pieces(&doc.body)
			.into_iter()
			.filter_map(|piece| match piece {
				Piece::Section { id, content } if content == a.exact_wording => Some(id),
				_ => None,
			})
			.collect::<BTreeSet<_>>();
		if !ids.contains(a.stable_section_id.as_str())
			&& let Some(id) = ids.pop_first()
		{
			a.stable_section_id = id.to_owned();
		}
	}
	Ok(rows)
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
		return Err(Error::Forbidden);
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
		return Err(Error::Forbidden);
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
		.ok_or(Error::Forbidden)?;
	if row.deleted_at.is_some() {
		return Err(Error::Forbidden);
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

#[derive(Default)]
pub(crate) struct Inputs {
	refs: HashSet<ProvenanceRef>,
	index_links: HashSet<(ProvenanceRef, String)>,
	boundaries: Vec<Publication>,
	/// Inputs that may have no memory source yet. The edit's own source names
	/// them, so that deleting one of them still reaches the document.
	drive_entries: BTreeSet<Uuid>,
	threads: BTreeSet<Uuid>,
}

/// How far the holder of a source lets its content travel, judged from what the
/// host stored with it. Dreaming stores an `origin`, Memory Edit an owner.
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
				let thread = serde_json::from_value(meta["thread_id"].clone())
					.map_err(|_| Error::Forbidden)?;
				thread_boundary(tx, tenant, thread, subject).await?
			}
			_ => Publication::Restricted,
		});
	}
	Ok(match source.scope_kind.as_str() {
		"tenant" => Publication::Tenant,
		"node" => Publication::Node(NodeName::parse(
			meta["node"].as_str().ok_or(Error::Forbidden)?,
		)?),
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
					return Err(Error::Forbidden);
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
				return Err(Error::Forbidden);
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

	/// Check every collected source at once, and hold them against a withdrawal
	/// until the edit commits. A shared lock is enough, and lets edits of other
	/// documents that read the same sources proceed.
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
		let authority = Authority::load(tx, tenant, &refs, true).await?;
		if !authority.permits(&[subject.to_owned()], None, &refs) {
			return Err(Error::Forbidden);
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
		for r in refs {
			let boundary = if let Some(id) = r.grant_id {
				match authority.grant_scope(id).ok_or(Error::Forbidden)? {
					("tenant", _) => Publication::Tenant,
					("node", Some(node)) => Publication::Node(NodeName::parse(node)?),
					_ => return Err(Error::Forbidden),
				}
			} else {
				let source = stored.get(&r.source_id).ok_or(Error::Forbidden)?;
				publication(tx, tenant, subject, source).await?
			};
			self.boundaries.push(boundary);
		}
		Ok(())
	}
}

pub(crate) struct Reader<'a> {
	pub tenant: &'a str,
	pub subject: &'a str,
	pub thread: Uuid,
	pub run: Uuid,
	pub grant: Option<Uuid>,
}

pub(crate) async fn inputs(
	tx: &mut native::Transaction,
	reader: &Reader<'_>,
	target: &MemoryScope,
	doc: &Document,
	active: &[Amendment],
) -> Result<Inputs> {
	let mut inputs = Inputs::default();
	// Confirmed wording can survive snapshot retention and a document rebuild.
	for amendment in active {
		inputs
			.refs
			.extend(amendment.inherited_provenance.0.iter().copied());
	}
	let tenant = reader.tenant;
	let subject = reader.subject;
	if let Some(grant) = reader.grant {
		inputs.boundaries.push(Publication::Restricted);
		inputs.delivered(tx, tenant, subject, grant, true).await?;
	} else {
		let mut runs = vec![reader.run];
		let mut threads = HashSet::from([reader.thread]);
		let mut seen = HashSet::new();
		while let Some(run) = runs.pop() {
			if !seen.insert(run) {
				continue;
			}
			inputs.direct(tx, tenant, subject, "run", run).await?;
			inputs.delivered(tx, tenant, subject, run, false).await?;
			let legacy = MemoryRunRead::objects()
				.filter(MemoryRunRead::field_run_id().eq(run))
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?;
			if !legacy.is_empty()
				|| !SemanticRunRead::for_run(tx, run).await?.is_empty()
				|| !AuthorizationRunRemoteRead::for_run(tx, run, true)
					.await?
					.is_empty()
			{
				inputs.boundaries.push(Publication::Restricted);
			}
			for (thread, kind, id) in AuthorizationRunRead::for_run(tx, run).await? {
				threads.insert(thread);
				inputs.direct(tx, tenant, subject, &kind, id).await?;
				match kind.as_str() {
					"run" => runs.push(id),
					"task" => {
						runs.extend(AuthorizationExecution::source_run_for_task(tx, id).await?)
					}
					_ => {}
				}
				runs.extend(AuthorizationRunOutput::producers(tx, thread, &kind, id).await?);
			}
		}
		for thread in threads {
			if thread != reader.thread {
				inputs.threads.insert(thread);
			}
			inputs.direct(tx, tenant, subject, "thread", thread).await?;
			inputs
				.boundaries
				.push(thread_boundary(tx, tenant, thread, subject).await?);
		}
	}
	for link in Link::objects()
		.filter(Link::field_tenant().eq(tenant))
		.filter(Link::field_document_id().eq(doc.id))
		.filter(Link::field_document_revision().eq(doc.revision))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
	{
		let reference = ProvenanceRef {
			source_id: link.source_id,
			source_revision: link.source_revision,
			grant_id: link.grant_id,
		};
		if let Some(key) = link.index_entry_key {
			inputs.index_links.insert((reference, key));
		}
		inputs.refs.insert(reference);
	}
	inputs.sources(tx, tenant, subject).await?;
	inputs.admit(target)?;
	Ok(inputs)
}

pub(crate) async fn persist(
	tx: &mut Tx,
	doc: &mut Document,
	reader: &Reader<'_>,
	mut inputs: Inputs,
	edit: &Amend,
	confirmation: Option<(&str, Vec<Amendment>)>,
) -> Result<()> {
	let now = Utc::now();
	let publishable = inputs
		.boundaries
		.iter()
		.all(|b| matches!(b, Publication::Own | Publication::Tenant));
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
		metadata: json!({
			"run_id":reader.run, "thread_id":reader.thread, "owner_subject":reader.subject,
			"node":doc.node, "publishable":publishable,
			"drive_entries":inputs.drive_entries, "read_threads":inputs.threads
		})
		.into(),
	};
	Source::objects()
		.insert_with_executor(tx, &source)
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
	let editor = if let Some((actor, mut active)) = confirmation {
		let section = edit.section();
		let clear = edit.proposal == Some(Proposal::Clear);
		let id = Uuid::new_v4();
		if !clear {
			let row = Amendment {
				id,
				tenant: doc.tenant.clone(),
				document: ForeignKeyField::new(),
				// A successor has to belong to the document of the direction it
				// replaces, even after the section moved to another part.
				document_id: active
					.iter()
					.find(|a| a.stable_section_id == section)
					.map_or(doc.id, |a| a.document_id),
				stable_section_id: section.clone(),
				exact_wording: edit.wording(&doc.body)?.into(),
				applicability: edit.applicability.clone().ok_or(Error::Forbidden)?,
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
				.insert_with_executor(tx, &row)
				.await
				.map_err(FrameworkError::from)?;
			confirmed = Some(row.exact_wording);
		} else {
			confirmed = active
				.iter()
				.filter(|a| a.stable_section_id != section)
				.max_by_key(|a| a.confirmed_at)
				.map(|a| a.exact_wording.clone());
		}
		for old in active.iter_mut().filter(|a| a.stable_section_id == section) {
			if clear {
				old.cleared_at = Some(now);
				old.cleared_by = Some(actor.into())
			} else {
				old.superseded_by = Some(id)
			}
			Amendment::objects()
				.save_with_executor(tx, old)
				.await
				.map_err(FrameworkError::from)?;
		}
		doc.verification = if clear && active.iter().all(|a| a.stable_section_id == section) {
			"unverified"
		} else {
			"verified"
		}
		.into();
		"human"
	} else {
		"agent"
	};
	doc.updated_at = now;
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
			doc.metadata.0["summary"]
				.as_str()
				.and_then(sanitize_summary)
		})
		.or_else(|| excerpt_from_body(&doc.body));
	if let Some(summary) = summary {
		doc.metadata.0["summary"] = json!(summary);
	}
	let key = aidash_domain::registry::rules::digest(&json!(edit.idempotency_key));
	doc.metadata.0["receipts"][&key] = json!({"revision":doc.revision,"digest":aidash_domain::registry::rules::digest(&json!(edit))});
	doc.metadata.0["pending_verification"] = json!({});
	doc.metadata.0["verification"] = json!(doc.verification);
	if doc.revision == 1 {
		Document::objects()
			.insert_with_executor(tx, doc)
			.await
			.map_err(FrameworkError::from)?;
	} else {
		save(tx, doc).await?;
	}
	snapshot(
		tx,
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
				tx,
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
	Ok(())
}

#[cfg(test)]
mod tests;
