//! Memory Edit holds the active path and source proofs until the enclosing
//! authority transaction commits the revision, provenance and human answer.
use super::memory_documents::{Address, Audit, snapshot};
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
				MemoryDocumentSource as Link, MemoryRevocationFence as Fence,
				MemorySharingGrant as Grant, MemorySource as Source,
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
		edit::{Amend, Proposal, Publication},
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
		Alias, Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder,
		SimpleExpr,
	},
};
use serde_json::json;
use std::collections::HashSet;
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

pub(crate) async fn active(tx: &mut Tx, doc: &Document) -> Result<Vec<Amendment>> {
	Ok(Amendment::objects()
		.filter(Amendment::field_document_id().eq(doc.id))
		.filter(Amendment::field_tenant().eq(&doc.tenant))
		.select_for_update()
		.all_with_executor(tx)
		.await
		.map_err(FrameworkError::from)?
		.into_iter()
		.filter(|a| a.erased_at.is_none() && a.cleared_at.is_none() && a.superseded_by.is_none())
		.collect())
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
	async fn direct(&mut self, tx: &mut Tx, tenant: &str, kind: &str, id: Uuid) -> Result<()> {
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
			if kind == "drive_file" && source.scope_kind == "personal" {
				self.boundaries.push(Publication::Restricted);
			}
		} else if kind == "drive_file" {
			// A Drive file is restricted unless the host recorded publication.
			self.boundaries.push(Publication::Restricted);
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
			if Document::objects()
				.filter(Document::field_tenant().eq(tenant))
				.filter(Document::field_id().eq(id))
				.filter(Document::field_revoked().eq(false))
				.all_with_executor(tx)
				.await
				.map_err(FrameworkError::from)?
				.pop()
				.is_none_or(|d| d.revision < revision)
			{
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

	async fn source(
		&mut self,
		tx: &mut Tx,
		tenant: &str,
		subject: &str,
		r: ProvenanceRef,
	) -> Result<()> {
		let s = Source::objects()
			.filter(Source::field_tenant().eq(tenant))
			.filter(Source::field_id().eq(r.source_id))
			.select_for_update()
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.pop()
			.ok_or(Error::Forbidden)?;
		if s.source_revision != r.source_revision
			|| s.do_not_relearn
			|| match s.revocation_kind.as_deref() {
				Some("access_loss") => false, // subject-specific fences below
				Some("unshare") => s.grant_id == r.grant_id,
				Some(_) => true,
				None => s.status == "revoked",
			} {
			return Err(Error::Forbidden);
		}
		for fence in Fence::objects()
			.filter(Fence::field_source_id().eq(s.id))
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
		{
			match fence.revocation_kind.as_str() {
				"access_loss" if fence.subject.as_deref() != Some(subject) => {}
				"unshare" if fence.grant_id != r.grant_id => {}
				_ => return Err(Error::Forbidden),
			}
		}
		let boundary = if let Some(id) = r.grant_id {
			let grant = Grant::objects()
				.filter(Grant::field_id().eq(id))
				.filter(Grant::field_tenant().eq(tenant))
				.select_for_update()
				.all_with_executor(tx)
				.await
				.map_err(FrameworkError::from)?
				.pop()
				.ok_or(Error::Forbidden)?;
			if grant.source_id != s.id
				|| grant.source_revision != r.source_revision
				|| grant.revoked_at.is_some()
			{
				return Err(Error::Forbidden);
			}
			match grant.scope_kind.as_str() {
				"tenant" => Publication::Tenant,
				"node" => Publication::Node(NodeName::parse(
					grant.node.as_deref().ok_or(Error::Forbidden)?,
				)?),
				_ => return Err(Error::Forbidden),
			}
		} else {
			match s.scope_kind.as_str() {
				"tenant" => Publication::Tenant,
				"node" => Publication::Node(NodeName::parse(
					s.metadata.0["node"].as_str().ok_or(Error::Forbidden)?,
				)?),
				"personal"
					if s.metadata.0["owner_subject"] == subject
						&& s.metadata.0["publishable"] == true =>
				{
					Publication::Own
				}
				_ => Publication::Restricted,
			}
		};
		self.boundaries.push(boundary);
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
	tx: &mut Tx,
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
			inputs.direct(tx, tenant, "run", run).await?;
			inputs.delivered(tx, tenant, subject, run, false).await?;
			let legacy = MemoryRunRead::objects()
				.filter(MemoryRunRead::field_run_id().eq(run))
				.all_with_executor(tx)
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
				inputs.direct(tx, tenant, &kind, id).await?;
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
			inputs.direct(tx, tenant, "thread", thread).await?;
			inputs
				.boundaries
				.push(thread_boundary(tx, tenant, thread, subject).await?);
		}
	}
	for link in Link::objects()
		.filter(Link::field_tenant().eq(tenant))
		.filter(Link::field_document_id().eq(doc.id))
		.filter(Link::field_document_revision().eq(doc.revision))
		.all_with_executor(tx)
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
	let mut refs: Vec<_> = inputs.refs.iter().copied().collect();
	refs.sort_by_key(|r| r.source_id);
	for r in refs {
		inputs.source(tx, tenant, subject, r).await?;
	}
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
			"node":doc.node, "publishable":publishable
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
	let editor = if let Some((actor, mut active)) = confirmation {
		let section = edit.section();
		let clear = edit.proposal == Some(Proposal::Clear);
		let id = Uuid::new_v4();
		if !clear {
			let row = Amendment {
				id,
				tenant: doc.tenant.clone(),
				document: ForeignKeyField::new(),
				document_id: doc.id,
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
	let verified_summary = if is_confirmation && doc.verification == "verified" {
		edit.wording(&doc.body).ok().and_then(sanitize_summary)
	} else {
		None
	};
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
