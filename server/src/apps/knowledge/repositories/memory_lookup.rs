//! Scope and generation are applied before search, including to metadata.
//! The immutable journal deliberately has no FK to a purgeable snapshot.
use super::memory_documents::phase2::fences;
use crate::apps::knowledge::models::{
	memory_documents::{MemoryDocument, MemoryDocumentSource, MemorySource},
	memory_records::MemoryRemoteReadGate,
};
use crate::{
	Error, Result,
	database::{
		lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
		native,
	},
};
use aidash_domain::memory::{
	documents::{INDEX_PATH, MemoryScope, PersonalOwner, ProvenanceRef, SourceRevocationKind},
	l0::DeliveredDocument,
	lookup::{Lookup, SCAN},
};
use chrono::{DateTime, Utc};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, IntoValue, OnConflict, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder, SelectStatement,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use uuid::Uuid;

type Tx = dyn TransactionExecutor;

#[derive(Clone, Copy)]
pub(crate) enum Reader {
	Run(Uuid),
	Grant(Uuid),
}
impl Reader {
	fn key(self) -> (&'static str, &'static str, Uuid) {
		match self {
			Self::Run(id) => ("memory_document_reads", "run_id", id),
			Self::Grant(id) => ("memory_remote_document_reads", "grant_id", id),
		}
	}
}

fn kind(scope: &MemoryScope) -> &'static str {
	match scope {
		MemoryScope::Tenant => "tenant",
		MemoryScope::Node(_) => "node",
		MemoryScope::Personal(_) => "personal",
	}
}

fn within(scope: &MemoryScope) -> Condition {
	let all = Condition::all().add(Expr::col("scope_kind").eq(kind(scope)));
	match scope {
		MemoryScope::Tenant => all,
		MemoryScope::Node(node) => all.add(Expr::col("node").eq(node.as_str())),
		MemoryScope::Personal(owner) => {
			let (all, kind, id) = match owner {
				PersonalOwner::Subject(id) => (all, "subject", id.clone()),
				PersonalOwner::Duty {
					duty_id,
					thread_generation,
				} => (
					all.add(Expr::col("thread_generation").eq(*thread_generation)),
					"duty",
					duty_id.to_string(),
				),
				PersonalOwner::RemoteParticipant {
					home_node,
					participant,
				} => (
					all.add(Expr::col("home_node").eq(home_node.as_str())),
					"remote_participant",
					participant.clone(),
				),
			};
			all.add(Expr::col("owner_kind").eq(kind))
				.add(Expr::col("owner_id").eq(id))
		}
	}
}

fn stored(tenant: &str) -> SelectStatement {
	let mut q = Query::select();
	q.from(Alias::new("memory_documents"))
		.and_where(Expr::col("tenant").eq(tenant));
	q
}

fn scoped(tenant: &str, scope: &MemoryScope) -> SelectStatement {
	let mut q = stored(tenant);
	q.and_where(Expr::col("revoked").eq(false))
		.cond_where(within(scope));
	q
}

/// Documents that an earlier delivery may still be checked against. Withdrawing
/// one source of an index retires the whole revision and builds a new one. A Run
/// that got other rows keeps them as long as their own recorded sources stand.
fn delivered(tenant: &str, scope: &MemoryScope, recorded: bool) -> SelectStatement {
	let mut q = stored(tenant);
	let mut live = Condition::any().add(Expr::col("revoked").eq(false));
	if recorded {
		live = live.add(Expr::col("doc_kind").eq("index"));
	}
	q.cond_where(within(scope)).cond_where(live);
	q
}

/// Escape `\`, `%`, and `_` so a literal term can be matched with `ILIKE ... ESCAPE '\'`.
pub(crate) fn escape_ilike_contains(term: &str) -> String {
	let mut escaped = String::with_capacity(term.len() + 2);
	escaped.push('%');
	for ch in term.chars() {
		if matches!(ch, '\\' | '%' | '_') {
			escaped.push('\\');
		}
		escaped.push(ch);
	}
	escaped.push('%');
	escaped
}

/// A glossary key is a single query-safe digest token; synonym expansion runs
/// in Rust into bounded `pg_trgm`-backed `ILIKE` predicates (ADR 0277).
pub(crate) async fn glossary(tx: &mut Tx, tenant: &str, term: &str) -> Result<Vec<String>> {
	let key = aidash_domain::registry::rules::digest(&json!([tenant, term]))[7..].to_owned();
	let row = lock_order::late::query_optional(
		tx,
		lock_order::LockResource::MemorySynonyms,
		vec![lock_order::LockKey::All],
		lock_order::LockMode::Share,
		// orm-query-exception: `lock_order` adds the FOR SHARE row lock to this query.
		Query::select()
			.column(Alias::new("synonyms"))
			.from(Alias::new("memory_synonyms"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("term").eq(key))
			.to_owned(),
	)
	.await?;
	match row {
		Some(r) => Ok(r.try_get("synonyms")?),
		None => Ok(vec![]),
	}
}

pub(crate) struct Document {
	pub id: Uuid,
	pub revision: i64,
	pub path: String,
	pub title: String,
	pub bytes: usize,
}

pub(crate) async fn candidates(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
	request: &Lookup,
	generation: DateTime<Utc>,
	after: Option<Uuid>,
	patterns: &[String],
) -> Result<Vec<Document>> {
	let mut q = scoped(tenant, scope);
	q.columns(["id", "revision", "virtual_path"].map(Alias::new))
		.expr_as(Expr::cust("left(title, 256)"), Alias::new("title"))
		.expr_as(Expr::cust("octet_length(body)"), Alias::new("bytes"));
	let prefix = match request {
		Lookup::List(p) => p.path_prefix.as_deref(),
		Lookup::Read(p) => {
			q.and_where(Expr::col("virtual_path").eq(p.path.as_str()));
			None
		}
		Lookup::Grep(p) => {
			if let Some(category) = &p.category {
				q.and_where(Expr::cust_with_values(
					"categories @> ?",
					[Expr::value(json!([category]))],
				));
			}
			if let Some(lower) = p.after {
				q.cond_where(
					Condition::any()
						.add(Expr::col("time_through").is_null())
						.add(Expr::col("time_through").gt(Expr::value(lower))),
				);
			}
			if let Some(upper) = p.before {
				q.cond_where(
					Condition::any()
						.add(Expr::col("time_from").is_null())
						.add(Expr::col("time_from").lt(Expr::value(upper))),
				);
			}
			if !p.regex {
				let mut matches = Condition::any();
				if patterns.is_empty() {
					matches = matches.add(Expr::cust_with_values(
						r"normalize(body, NFKC) ILIKE ? ESCAPE '\'",
						[Expr::value(escape_ilike_contains(&p.query))],
					));
				} else {
					for pattern in patterns {
						matches = matches.add(Expr::cust_with_values(
							r"normalize(body, NFKC) ILIKE ? ESCAPE '\'",
							[Expr::value(escape_ilike_contains(pattern))],
						));
					}
				}
				q.cond_where(matches);
			}
			p.path_prefix.as_deref()
		}
	};
	if let Some(prefix) = prefix {
		q.and_where(Expr::cust_with_values(
			"starts_with(virtual_path, ?)",
			[Expr::value(prefix)],
		));
	}
	if let Some(id) = after {
		q.and_where(Expr::col("id").gt(Expr::value(id)));
	}
	if !matches!(request, Lookup::Read(_)) {
		q.and_where(Expr::col("updated_at").lte(Expr::value(generation)));
	}
	// Only the source locks decide about a withdrawal. A stronger lock here
	// would make two Runs that read one document deadlock when both edit it.
	let rows = lock_order::late::query_all(
		tx,
		lock_order::LockResource::MemoryDocumentReaders,
		vec![lock_order::LockKey::All],
		lock_order::LockMode::KeyShare,
		q.order_by(Alias::new("id"), Order::Asc)
			.limit((SCAN.max_documents + 1) as u64)
			.to_owned(),
		None,
	)
	.await?;
	rows.into_iter()
		.map(|row| {
			Ok(Document {
				id: row.try_get("id")?,
				revision: row.try_get("revision")?,
				path: row.try_get("virtual_path")?,
				title: row.try_get("title")?,
				bytes: row.try_get::<i32>("bytes")? as usize,
			})
		})
		.collect()
}

pub(crate) async fn body(
	tx: &mut Tx,
	tenant: &str,
	doc: &Document,
	revision: i64,
) -> Result<String> {
	// A newer revision can replace this one at any time and leaves it as a snapshot.
	for (resource, table, id) in [
		(
			LockResource::MemoryDocumentReaders,
			"memory_documents",
			"id",
		),
		(
			LockResource::MemoryDocumentVersions,
			"memory_document_versions",
			"document_id",
		),
	] {
		let query = Query::select()
			.column(Alias::new("body"))
			.from(Alias::new(table))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col(id).eq(Expr::value(doc.id)))
			.and_where(Expr::col("revision").eq(revision))
			.to_owned();
		let body = lock_order::late::scalar_optional(
			&mut *tx,
			resource,
			vec![LockKey::All],
			LockMode::KeyShare,
			query,
		)
		.await?;
		if let Some(body) = body {
			return Ok(body);
		}
	}
	Err(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))
}

pub(crate) async fn provenance(
	tx: &mut Tx,
	tenant: &str,
	id: Uuid,
	revision: i64,
) -> Result<Vec<ProvenanceRef>> {
	lock_order::late::query_all(
		tx,
		lock_order::LockResource::MemoryDocumentSources,
		vec![lock_order::LockKey::All],
		lock_order::LockMode::Share,
		Query::select()
			.columns(["source_id", "source_revision", "grant_id"].map(Alias::new))
			.from(Alias::new("memory_document_sources"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("document_id").eq(Expr::value(id)))
			.and_where(Expr::col("document_revision").eq(revision))
			.order_by(Alias::new("id"), Order::Asc)
			.to_owned(),
		None,
	)
	.await?
	.into_iter()
	.map(|row| {
		Ok(ProvenanceRef {
			source_id: row.try_get("source_id")?,
			source_revision: row.try_get("source_revision")?,
			grant_id: row.try_get("grant_id")?,
		})
	})
	.collect()
}

struct SourceState {
	revision: i64,
	do_not_relearn: bool,
	revoked: bool,
	revocation_kind: Option<String>,
	grant_id: Option<Uuid>,
}
struct GrantState {
	source_id: Uuid,
	source_revision: i64,
	scope_kind: String,
	node: Option<String>,
}

/// How [`Authority::read`] takes the rows it decides on.
#[derive(Clone, Copy)]
enum Hold {
	No,
	Share,
	/// Leave out what somebody else holds.
	TryShare,
}
impl Hold {
	/// `table` has an `id` column, and the query selects it.
	async fn rows(
		self,
		tx: &mut native::Transaction,
		resource: LockResource,
		ids: &BTreeSet<Uuid>,
		query: SelectStatement,
	) -> Result<Vec<native::Row>> {
		let keys = || ids.iter().copied().map(LockKey::Uuid).collect::<Vec<_>>();
		let behavior = match self {
			Self::No => {
				return native::query(&query.to_string(PostgresQueryBuilder))
					.fetch_all(&mut **tx)
					.await;
			}
			Self::Share => lock_order::late(tx, resource, &keys()),
			Self::TryShare => Some(NonBlocking::SkipLocked),
		};
		lock_order::query_all(
			&mut **tx,
			resource,
			keys(),
			LockMode::Share,
			behavior,
			query,
			None,
			Some("id"),
		)
		.await
	}
}

/// Current authority over a set of sources, read with a fixed number of queries
/// so that the cost does not grow with the number of index rows.
#[derive(Default)]
pub(crate) struct Authority {
	sources: BTreeMap<Uuid, SourceState>,
	withdrawals: BTreeMap<Uuid, Vec<SourceRevocationKind>>,
	grants: BTreeMap<Uuid, GrantState>,
	/// Sources whose Thread the reader can no longer open.
	lost: BTreeSet<Uuid>,
}
impl Authority {
	pub(crate) fn lose(&mut self, sources: &BTreeSet<Uuid>) {
		self.lost.extend(sources);
	}

	/// With `lock`, a withdrawal waits for the caller's transaction. Rows are
	/// locked in ID order, like every other holder of several source locks.
	pub(crate) async fn load(
		tx: &mut native::Transaction,
		tenant: &str,
		refs: &[ProvenanceRef],
		lock: bool,
	) -> Result<Self> {
		let hold = if lock { Hold::Share } else { Hold::No };
		Self::read(tx, tenant, refs, hold).await
	}

	/// The same locks without waiting. Whatever a withdrawal holds right now is
	/// missing from the result, so it is not permitted.
	pub(crate) async fn try_hold(
		tx: &mut native::Transaction,
		tenant: &str,
		refs: &[ProvenanceRef],
	) -> Result<Self> {
		Self::read(tx, tenant, refs, Hold::TryShare).await
	}

	async fn read(
		tx: &mut native::Transaction,
		tenant: &str,
		refs: &[ProvenanceRef],
		hold: Hold,
	) -> Result<Self> {
		if let Some(recovery) = tx.pool().memory_recovery() {
			recovery.require_serving().await?;
		}
		let mut authority = Self::default();
		let ids: BTreeSet<Uuid> = refs.iter().map(|r| r.source_id).collect();
		let grants: BTreeSet<Uuid> = refs.iter().filter_map(|r| r.grant_id).collect();
		if ids.is_empty() {
			return Ok(authority);
		}
		let mut q = Query::select();
		q.columns(
			[
				"id",
				"source_revision",
				"do_not_relearn",
				"status",
				"revocation_kind",
				"grant_id",
				"fence_epoch",
			]
			.map(Alias::new),
		)
		.from(Alias::new("memory_sources"))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("id").is_in(ids.iter().map(|id| Expr::value(*id))))
		.order_by(Alias::new("id"), Order::Asc);
		let mut epochs = BTreeMap::new();
		for row in hold.rows(tx, LockResource::MemorySources, &ids, q).await? {
			let id: Uuid = row.try_get("id")?;
			epochs.insert(id, row.try_get::<i64>("fence_epoch")?);
			authority.sources.insert(
				id,
				SourceState {
					revision: row.try_get("source_revision")?,
					do_not_relearn: row.try_get("do_not_relearn")?,
					revoked: row.try_get::<String>("status")? == "revoked",
					revocation_kind: row.try_get("revocation_kind")?,
					grant_id: row.try_get("grant_id")?,
				},
			);
		}
		if !grants.is_empty() {
			let mut q = Query::select();
			q.columns(["id", "source_id", "source_revision", "scope_kind", "node"].map(Alias::new))
				.from(Alias::new("memory_sharing_grants"))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("id").is_in(grants.iter().map(|id| Expr::value(*id))))
				.and_where(Expr::col("revoked_at").is_null())
				.order_by(Alias::new("id"), Order::Asc);
			for row in hold
				.rows(tx, LockResource::MemorySharingGrants, &grants, q)
				.await?
			{
				authority.grants.insert(
					row.try_get("id")?,
					GrantState {
						source_id: row.try_get("source_id")?,
						source_revision: row.try_get("source_revision")?,
						scope_kind: row.try_get("scope_kind")?,
						node: row.try_get("node")?,
					},
				);
			}
		}
		authority.withdrawals = fences::histories(tx, tenant, &epochs).await?;
		Ok(authority)
	}

	/// The scope kind and Node that a live grant covers.
	pub(crate) fn grant_scope(&self, grant: Uuid) -> Option<(&str, Option<&str>)> {
		self.grants
			.get(&grant)
			.map(|grant| (grant.scope_kind.as_str(), grant.node.as_deref()))
	}

	/// Whether these readers may see text derived from every one of `refs`.
	/// `scope` is the scope of the document, when a grant has to cover it.
	pub(crate) fn permits(
		&self,
		subjects: &[String],
		scope: Option<&MemoryScope>,
		refs: &[ProvenanceRef],
	) -> bool {
		refs.iter().all(|r| {
			let (Some(source), Some(withdrawals)) = (
				self.sources.get(&r.source_id),
				self.withdrawals.get(&r.source_id),
			) else {
				return false;
			};
			let withdrawn = source.do_not_relearn
				|| match source.revocation_kind.as_deref() {
					Some("unshare") => source.grant_id == r.grant_id,
					Some("access_loss") => false, // subject-specific withdrawals below
					Some(_) => true,
					None => source.revoked,
				} || withdrawals.iter().any(|w| match w {
				SourceRevocationKind::AccessLoss { subject } => subjects.contains(subject),
				w => fences::denies(w, r, None),
			});
			let granted = r.grant_id.is_none_or(|id| {
				self.grants.get(&id).is_some_and(|grant| {
					grant.source_id == r.source_id
						&& grant.source_revision == r.source_revision
						&& match scope {
							Some(MemoryScope::Tenant) => grant.scope_kind == "tenant",
							Some(MemoryScope::Node(node)) => {
								grant.scope_kind == "tenant"
									|| grant.node.as_deref() == Some(node.as_str())
							}
							_ => true,
						}
				})
			});
			source.revision == r.source_revision
				&& !withdrawn
				&& granted && !self.lost.contains(&r.source_id)
		})
	}
}

pub(crate) struct IndexDocument {
	pub id: Uuid,
	pub revision: i64,
	pub path: String,
	pub body: String,
	pub omitted_count: usize,
}

pub(crate) struct ThreadL0Meta {
	pub created_by: String,
	pub node_readable: bool,
	pub card_thread_id: Option<Uuid>,
	pub incoming_admission: Option<Uuid>,
	pub conducted: bool,
}

pub(crate) async fn duty_thread_id(
	tx: &mut Tx,
	tenant: &str,
	duty_id: Uuid,
) -> Result<Option<Uuid>> {
	lock_order::late::scalar_optional(
		tx,
		lock_order::LockResource::Duties,
		vec![lock_order::LockKey::Uuid(duty_id)],
		lock_order::LockMode::Share,
		Query::select()
			.column(Alias::new("thread_id"))
			.from(Alias::new("duties"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(duty_id)))
			.to_owned(),
	)
	.await
}

pub(crate) async fn thread_l0_meta(
	tx: &mut Tx,
	tenant: &str,
	thread_id: Uuid,
) -> Result<Option<ThreadL0Meta>> {
	let row = lock_order::late::query_optional(
		tx,
		lock_order::LockResource::Threads,
		vec![lock_order::LockKey::Uuid(thread_id)],
		lock_order::LockMode::Share,
		Query::select()
			.columns([
				"created_by",
				"node_readable",
				"card_thread_id",
				"incoming_admission",
				"conducted",
			])
			.from(Alias::new("threads"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(thread_id)))
			.and_where(Expr::col("deleted_at").is_null())
			.to_owned(),
	)
	.await?;
	row.map(|r| {
		Ok(ThreadL0Meta {
			created_by: r.try_get("created_by")?,
			node_readable: r.try_get("node_readable")?,
			card_thread_id: r.try_get("card_thread_id")?,
			incoming_admission: r.try_get("incoming_admission")?,
			conducted: r.try_get("conducted")?,
		})
	})
	.transpose()
}

/// Fetch the top-level active `Memory Index` document (`INDEX.md`) of every
/// scope in one query, in the order of `scopes` (ADR 0241).
pub(crate) async fn index_documents(
	tx: &mut Tx,
	tenant: &str,
	scopes: &[MemoryScope],
) -> Result<Vec<(MemoryScope, IndexDocument)>> {
	if scopes.is_empty() {
		return Ok(vec![]);
	}
	let any = scopes
		.iter()
		.fold(Condition::any(), |any, scope| any.add(within(scope)));
	let rows = lock_order::late::query_all(
		tx,
		lock_order::LockResource::MemoryDocumentReaders,
		vec![lock_order::LockKey::All],
		lock_order::LockMode::KeyShare,
		stored(tenant)
			.columns(
				[
					"scope_kind",
					"id",
					"revision",
					"virtual_path",
					"body",
					"metadata",
				]
				.map(Alias::new),
			)
			.and_where(Expr::col("revoked").eq(false))
			.and_where(Expr::col("doc_kind").eq("index"))
			.and_where(Expr::col("virtual_path").eq(INDEX_PATH))
			.cond_where(any)
			.order_by(Alias::new("id"), Order::Asc)
			.to_owned(),
		None,
	)
	.await?;
	// A Run has at most one scope of each kind.
	let mut found = HashMap::new();
	for r in rows {
		let metadata: Value = r.try_get("metadata")?;
		found.insert(
			r.try_get::<String>("scope_kind")?,
			IndexDocument {
				id: r.try_get("id")?,
				revision: r.try_get("revision")?,
				path: r.try_get("virtual_path")?,
				body: r.try_get("body")?,
				omitted_count: metadata["omitted_count"].as_u64().unwrap_or(0) as usize,
			},
		);
	}
	Ok(scopes
		.iter()
		.filter_map(|scope| Some((scope.clone(), found.remove(kind(scope))?)))
		.collect())
}

/// An index revision that was delivered earlier.
pub(crate) struct DeliveredIndex {
	pub body: String,
	/// Withdrawing one of its sources has retired this revision.
	pub retired: bool,
}

/// Read an index at the exact recorded `revision` without substituting a newer
/// un-rechecked revision.
pub(crate) async fn index_at_revision(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
	id: Uuid,
	revision: i64,
) -> Result<Option<DeliveredIndex>> {
	let row = lock_order::late::query_optional(
		&mut *tx,
		lock_order::LockResource::MemoryDocumentReaders,
		vec![lock_order::LockKey::All],
		lock_order::LockMode::KeyShare,
		delivered(tenant, scope, true)
			.columns(["revision", "body", "revoked"].map(Alias::new))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("doc_kind").eq("index"))
			.and_where(Expr::col("virtual_path").eq(INDEX_PATH))
			.and_where(Expr::col("revision").gte(revision))
			.to_owned(),
	)
	.await?;
	let Some(row) = row else {
		return Ok(None);
	};
	let retired = row.try_get("revoked")?;
	if row.try_get::<i64>("revision")? == revision {
		return Ok(Some(DeliveredIndex {
			body: row.try_get("body")?,
			retired,
		}));
	}
	let body = lock_order::late::scalar_optional(
		tx,
		lock_order::LockResource::MemoryDocumentVersions,
		vec![lock_order::LockKey::All],
		lock_order::LockMode::KeyShare,
		Query::select()
			.column(Alias::new("body"))
			.from(Alias::new("memory_document_versions"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("document_id").eq(Expr::value(id)))
			.and_where(Expr::col("revision").eq(revision))
			.to_owned(),
	)
	.await?;
	Ok(body.map(|body| DeliveredIndex { body, retired }))
}

/// One provenance row of a document, with the index entry it belongs to.
pub(crate) type Proof = (Option<String>, ProvenanceRef);

/// Live thread-read requirement for a restricted Personal source (ADR 0242).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Restriction {
	/// Reader must currently be able to open every Thread in this non-empty set.
	Threads(BTreeSet<Uuid>),
	/// Source is restricted, but its required Thread provenance cannot be
	/// recovered. Readers fail closed.
	Unrecoverable,
}

fn parse_uuid_strict(value: &Value) -> std::result::Result<Uuid, ()> {
	value.as_str().and_then(|s| s.parse().ok()).ok_or(())
}

fn parse_optional_uuid_strict(value: Option<&Value>) -> std::result::Result<Option<Uuid>, ()> {
	match value {
		None | Some(Value::Null) => Ok(None),
		Some(v) => parse_uuid_strict(v).map(Some),
	}
}

fn parse_uuid_array_strict(value: Option<&Value>) -> std::result::Result<BTreeSet<Uuid>, ()> {
	match value {
		None | Some(Value::Null) => Ok(BTreeSet::new()),
		Some(Value::Array(items)) => {
			let mut out = BTreeSet::new();
			for item in items {
				out.insert(parse_uuid_strict(item)?);
			}
			Ok(out)
		}
		Some(_) => Err(()),
	}
}

async fn run_thread_optional(tx: &mut Tx, tenant: &str, run: Uuid) -> Result<Option<Uuid>> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("thread_id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
}

/// Whether `run` or any Run reachable via its direct reads, Drive file
/// producers, or delivered memory documents has a Drive prefix read dependency
/// (ADR 0242). Used at read time to guard pre-cutover `memory_edit` rows
/// admitted before `drive_read_dependencies` enforcement.
async fn run_has_drive_prefix_dependency(tx: &mut Tx, tenant: &str, run: Uuid) -> Result<bool> {
	use crate::apps::drives::repository as drives;
	use crate::apps::identity::models::{
		AuthorizationExecution, AuthorizationRunOutput, AuthorizationRunRead,
	};
	use crate::apps::knowledge::models::memory_documents::MemoryDocumentRead;
	let mut visited = BTreeSet::new();
	let mut queue = vec![run];
	while let Some(current) = queue.pop() {
		if !visited.insert(current) {
			continue;
		}
		if visited.len() > 64 {
			return Ok(true);
		}
		let has_dep = !crate::apps::drives::models::DriveReadDependenciesRow::objects()
			.filter(
				crate::apps::drives::models::DriveReadDependenciesRow::field_tenant().eq(tenant),
			)
			.filter(
				crate::apps::drives::models::DriveReadDependenciesRow::field_run_id().eq(current),
			)
			.limit(1)
			.all_with_executor(&mut *tx)
			.await
			.map_err(FrameworkError::from)?
			.is_empty();
		if has_dep {
			return Ok(true);
		}
		let reads = AuthorizationRunRead::for_run(&mut *tx, current).await?;
		for (thread, kind, id) in reads {
			match kind.as_str() {
				"run" => queue.push(id),
				"task" => {
					queue.extend(AuthorizationExecution::source_run_for_task(&mut *tx, id).await?);
				}
				"drive_file" => {
					if let Some(file) = drives::load_sources(&mut *tx, tenant, &[id]).await?.pop() {
						queue.extend(file.producer());
					}
				}
				_ => {}
			}
			queue.extend(AuthorizationRunOutput::producers(&mut *tx, thread, &kind, id).await?);
		}
		let doc_reads = MemoryDocumentRead::objects()
			.filter(MemoryDocumentRead::field_tenant().eq(tenant))
			.filter(MemoryDocumentRead::field_run_id().eq(current))
			.all_with_executor(&mut *tx)
			.await
			.map_err(FrameworkError::from)?;
		let source_ids: BTreeSet<Uuid> = doc_reads
			.into_iter()
			.flat_map(|row| row.provenance.0.into_iter().map(|r| r.source_id))
			.collect();
		if !source_ids.is_empty() {
			for src in MemorySource::objects()
				.filter(MemorySource::field_tenant().eq(tenant))
				.filter(MemorySource::field_id().is_in(source_ids.into_iter().collect::<Vec<_>>()))
				.all_with_executor(&mut *tx)
				.await
				.map_err(FrameworkError::from)?
			{
				let src_meta = &src.metadata.0;
				if let Ok(Some(src_run)) = parse_optional_uuid_strict(src_meta.get("run_id")) {
					queue.push(src_run);
				}
				if let Some(origin) = src_meta.get("origin")
					&& let Ok(Some(origin_run)) =
						parse_optional_uuid_strict(origin.get("origin_run_id"))
				{
					queue.push(origin_run);
				}
			}
		}
	}
	Ok(false)
}

async fn memory_edit_restriction(
	tx: &mut Tx,
	tenant: &str,
	meta: &Value,
	include_run_threads: bool,
) -> Result<Restriction> {
	let Ok(mut threads) = parse_uuid_array_strict(meta.get("read_threads")) else {
		return Ok(Restriction::Unrecoverable);
	};
	match parse_optional_uuid_strict(meta.get("thread_id")) {
		Ok(Some(thread)) => {
			threads.insert(thread);
		}
		Ok(None) => {}
		Err(()) => return Ok(Restriction::Unrecoverable),
	}
	if include_run_threads {
		let Ok(Some(run_id)) = parse_optional_uuid_strict(meta.get("run_id")) else {
			return Ok(Restriction::Unrecoverable);
		};
		let Some(run_thread_id) = run_thread_optional(tx, tenant, run_id).await? else {
			return Ok(Restriction::Unrecoverable);
		};
		threads.insert(run_thread_id);
		let reads =
			crate::apps::identity::models::AuthorizationRunRead::for_run(tx, run_id).await?;
		threads.extend(reads.into_iter().map(|(thread, ..)| thread));
	}
	Ok(if threads.is_empty() {
		Restriction::Unrecoverable
	} else {
		Restriction::Threads(threads)
	})
}

async fn personal_edit_owner_kinds(
	tx: &mut Tx,
	tenant: &str,
	sources: &[MemorySource],
) -> Result<HashMap<Uuid, BTreeSet<Option<String>>>> {
	let edit_ids: Vec<Uuid> = sources
		.iter()
		.filter(|source| source.scope_kind == "personal" && source.source_kind == "memory_edit")
		.map(|source| source.id)
		.collect();
	if edit_ids.is_empty() {
		return Ok(HashMap::new());
	}
	let links = MemoryDocumentSource::objects()
		.filter(MemoryDocumentSource::field_tenant().eq(tenant))
		.filter(MemoryDocumentSource::field_source_id().is_in(edit_ids))
		.all_with_executor(&mut *tx)
		.await
		.map_err(FrameworkError::from)?;
	let doc_ids: BTreeSet<Uuid> = links.iter().map(|link| link.document_id).collect();
	if doc_ids.is_empty() {
		return Ok(HashMap::new());
	}
	let docs: HashMap<Uuid, Option<String>> = MemoryDocument::objects()
		.filter(MemoryDocument::field_tenant().eq(tenant))
		.filter(MemoryDocument::field_id().is_in(doc_ids.into_iter().collect::<Vec<_>>()))
		.all_with_executor(&mut *tx)
		.await
		.map_err(FrameworkError::from)?
		.into_iter()
		.map(|doc| (doc.id, doc.owner_kind))
		.collect();
	let mut owners: HashMap<Uuid, BTreeSet<Option<String>>> = HashMap::new();
	for link in links {
		if let Some(owner_kind) = docs.get(&link.document_id) {
			owners
				.entry(link.source_id)
				.or_default()
				.insert(owner_kind.clone());
		}
	}
	Ok(owners)
}

fn is_non_subject_personal_edit(
	source: &MemorySource,
	owners: &HashMap<Uuid, BTreeSet<Option<String>>>,
) -> bool {
	if source.scope_kind != "personal"
		|| source.source_kind != "memory_edit"
		|| source.metadata.0.get("publishable") == Some(&Value::Bool(true))
	{
		return false;
	}
	let Some(kinds) = owners.get(&source.id) else {
		return false;
	};
	!kinds.is_empty()
		&& kinds
			.iter()
			.all(|kind| matches!(kind.as_deref(), Some("remote_participant" | "duty")))
}

/// The sources among these that a person may use only while they can open
/// certain Threads, with those Threads. Each writer of a source decides that;
/// pre-retirement Personal rows without `restricted_threads` derive their
/// required Threads from persisted provenance and fail closed when incomplete.
pub(crate) async fn restricted_threads(
	tx: &mut native::Transaction,
	tenant: &str,
	ids: BTreeSet<Uuid>,
) -> Result<Vec<(Uuid, Restriction)>> {
	if ids.is_empty() {
		return Ok(vec![]);
	}
	let sources = MemorySource::objects()
		.filter(MemorySource::field_tenant().eq(tenant))
		.filter(MemorySource::field_id().is_in(ids.into_iter().collect::<Vec<_>>()))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?;
	let edit_owners = personal_edit_owner_kinds(&mut **tx, tenant, &sources).await?;
	let mut restricted = Vec::new();
	for source in sources {
		let meta = &source.metadata.0;
		if let Some(value) = meta.get("restricted_threads") {
			let Ok(threads) = serde_json::from_value::<Option<BTreeSet<Uuid>>>(value.clone())
			else {
				restricted.push((source.id, Restriction::Unrecoverable));
				continue;
			};
			if let Some(threads) = threads {
				let restriction = if threads.is_empty() {
					Restriction::Unrecoverable
				} else {
					Restriction::Threads(threads)
				};
				restricted.push((source.id, restriction));
				continue;
			}
			// Guard legacy subject-owned `memory_edit` rows with
			// `restricted_threads: null` whose Run had Drive prefix read
			// dependencies (ADR 0242). Remote-participant edits store the
			// remote admission ID in `run_id` and intentionally keep
			// `restricted_threads: null`.
			if source.scope_kind == "personal"
				&& source.source_kind == "memory_edit"
				&& !is_non_subject_personal_edit(&source, &edit_owners)
			{
				match parse_optional_uuid_strict(meta.get("run_id")) {
					Ok(Some(run_id)) => {
						if run_thread_optional(&mut **tx, tenant, run_id)
							.await?
							.is_none()
						{
							restricted.push((source.id, Restriction::Unrecoverable));
						} else if run_has_drive_prefix_dependency(&mut **tx, tenant, run_id).await?
						{
							restricted.push((
								source.id,
								memory_edit_restriction(&mut **tx, tenant, meta, true).await?,
							));
						}
					}
					Ok(None) | Err(()) => {
						restricted.push((source.id, Restriction::Unrecoverable));
					}
				}
			}
			continue;
		}
		if source.scope_kind != "personal" {
			continue;
		}
		if source.source_kind == "memory_edit" {
			if is_non_subject_personal_edit(&source, &edit_owners) {
				continue;
			}
			if meta.get("publishable") == Some(&Value::Bool(true)) {
				match parse_optional_uuid_strict(meta.get("run_id")) {
					Ok(Some(run_id)) => {
						if run_thread_optional(&mut **tx, tenant, run_id)
							.await?
							.is_none()
						{
							restricted.push((source.id, Restriction::Unrecoverable));
						} else if run_has_drive_prefix_dependency(&mut **tx, tenant, run_id).await?
						{
							restricted.push((
								source.id,
								memory_edit_restriction(&mut **tx, tenant, meta, true).await?,
							));
						}
					}
					Ok(None) | Err(()) => {
						restricted.push((source.id, Restriction::Unrecoverable));
					}
				}
				continue;
			}
			restricted.push((
				source.id,
				memory_edit_restriction(&mut **tx, tenant, meta, false).await?,
			));
			continue;
		}
		if let Some(origin) = meta.get("origin") {
			let third_party = origin
				.get("third_party_restricted")
				.and_then(Value::as_bool)
				.or_else(|| meta.get("third_party_restricted").and_then(Value::as_bool));
			if third_party == Some(false) {
				continue;
			}
			let scope = origin
				.get("scope")
				.and_then(|s| serde_json::from_value::<MemoryScope>(s.clone()).ok());
			match scope {
				Some(
					MemoryScope::Tenant
					| MemoryScope::Node(_)
					| MemoryScope::Personal(
						PersonalOwner::Duty { .. } | PersonalOwner::RemoteParticipant { .. },
					),
				) => continue,
				Some(MemoryScope::Personal(PersonalOwner::Subject(subject)))
					if !subject.is_empty() => {}
				_ => {
					// Missing or malformed `origin.scope` must fail closed.
					restricted.push((source.id, Restriction::Unrecoverable));
					continue;
				}
			}
			let origin_run = match parse_optional_uuid_strict(origin.get("origin_run_id")) {
				Ok(run_id) => run_id,
				Err(()) => {
					restricted.push((source.id, Restriction::Unrecoverable));
					continue;
				}
			};
			if source.source_kind == "drive" && origin_run.is_none() {
				continue;
			}
			let mut threads = BTreeSet::new();
			match parse_optional_uuid_strict(meta.get("thread_id")) {
				Ok(Some(thread)) => {
					threads.insert(thread);
				}
				Ok(None) => {}
				Err(()) => {
					restricted.push((source.id, Restriction::Unrecoverable));
					continue;
				}
			}
			let mut missing_run = false;
			if let Some(run_id) = origin_run {
				if let Some(run_thread_id) = run_thread_optional(&mut **tx, tenant, run_id).await? {
					threads.insert(run_thread_id);
					let reads = crate::apps::identity::models::AuthorizationRunRead::for_run(
						&mut **tx, run_id,
					)
					.await?;
					threads.extend(reads.into_iter().map(|(thread, ..)| thread));
				} else {
					missing_run = true;
				}
			}
			restricted.push((
				source.id,
				if missing_run || threads.is_empty() {
					Restriction::Unrecoverable
				} else {
					Restriction::Threads(threads)
				},
			));
			continue;
		}
		if meta.get("third_party_restricted") == Some(&Value::Bool(true)) {
			let restriction = match parse_optional_uuid_strict(meta.get("thread_id")) {
				Ok(Some(thread)) => Restriction::Threads(BTreeSet::from([thread])),
				Ok(None) | Err(()) => Restriction::Unrecoverable,
			};
			restricted.push((source.id, restriction));
		}
	}
	Ok(restricted)
}

/// The provenance rows of several exact revisions, read in one query.
pub(crate) async fn provenance_entries(
	tx: &mut Tx,
	tenant: &str,
	documents: &[(Uuid, i64)],
) -> Result<HashMap<(Uuid, i64), Vec<Proof>>> {
	let mut proofs = HashMap::<(Uuid, i64), Vec<Proof>>::new();
	if documents.is_empty() {
		return Ok(proofs);
	}
	let any = documents
		.iter()
		.fold(Condition::any(), |any, (id, revision)| {
			any.add(
				Condition::all()
					.add(Expr::col("document_id").eq(Expr::value(*id)))
					.add(Expr::col("document_revision").eq(*revision)),
			)
		});
	for row in lock_order::late::query_all(
		tx,
		lock_order::LockResource::MemoryDocumentSources,
		vec![lock_order::LockKey::All],
		lock_order::LockMode::Share,
		Query::select()
			.columns(
				[
					"document_id",
					"document_revision",
					"index_entry_key",
					"source_id",
					"source_revision",
					"grant_id",
				]
				.map(Alias::new),
			)
			.from(Alias::new("memory_document_sources"))
			.and_where(Expr::col("tenant").eq(tenant))
			.cond_where(any)
			.order_by(Alias::new("id"), Order::Asc)
			.to_owned(),
		None,
	)
	.await?
	{
		proofs
			.entry((
				row.try_get("document_id")?,
				row.try_get("document_revision")?,
			))
			.or_default()
			.push((
				row.try_get("index_entry_key")?,
				ProvenanceRef {
					source_id: row.try_get("source_id")?,
					source_revision: row.try_get("source_revision")?,
					grant_id: row.try_get("grant_id")?,
				},
			));
	}
	Ok(proofs)
}

pub(crate) async fn record(
	tx: &mut Tx,
	tenant: &str,
	reader: Reader,
	id: Uuid,
	revision: i64,
	scope: &MemoryScope,
	sources: &[ProvenanceRef],
) -> Result<()> {
	let resource = match reader {
		Reader::Run(_) => LockResource::MemoryDocumentReads,
		Reader::Grant(_) => LockResource::MemoryRemoteDocumentReads,
	};
	let (table, key, reader) = reader.key();
	let inserted = native::query(
		&Query::insert()
			.into_table(Alias::new(table))
			.columns(
				[
					"tenant",
					key,
					"document_id",
					"revision",
					"scope",
					"provenance",
				]
				.map(Alias::new),
			)
			.values_panic([
				tenant.into_value(),
				reader.into_value(),
				id.into_value(),
				revision.into_value(),
				json!(scope).into_value(),
				json!(sources).into_value(),
			])
			.on_conflict(
				OnConflict::columns(["tenant", key, "document_id", "revision"].map(Alias::new))
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	if inserted.rows_affected() > 0 || sources.is_empty() {
		return Ok(());
	}
	// Union newly delivered entries' provenance with any earlier read of this
	// exact `(document_id, revision)` (e.g. L0 delivered Entry A, then
	// `memory_read` delivered Entry B).
	let existing: Value = lock_order::late::scalar_one(
		&mut *tx,
		resource,
		vec![LockKey::Text(format!("{reader}\0{id}\0{revision}"))],
		LockMode::Update,
		Query::select()
			.column(Alias::new("provenance"))
			.from(Alias::new(table))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col(key).eq(Expr::value(reader)))
			.and_where(Expr::col("document_id").eq(Expr::value(id)))
			.and_where(Expr::col("revision").eq(revision))
			.to_owned(),
	)
	.await?;
	let mut merged: Vec<ProvenanceRef> = serde_json::from_value(existing)?;
	let before = merged.len();
	for source in sources {
		if !merged.contains(source) {
			merged.push(*source);
		}
	}
	if merged.len() == before {
		return Ok(());
	}
	native::query(
		&Query::update()
			.table(Alias::new(table))
			.value(Alias::new("provenance"), json!(merged))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col(key).eq(Expr::value(reader)))
			.and_where(Expr::col("document_id").eq(Expr::value(id)))
			.and_where(Expr::col("revision").eq(revision))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

/// What the Run of a grant got at its start, or nothing before that start. A
/// grant has one Run. The receiver sends its own list back, so the Home decides
/// from this record alone. Lookup reads never count as this delivery.
pub(crate) async fn fixed_start(
	tx: &mut Tx,
	tenant: &str,
	grant: Uuid,
) -> Result<Option<Vec<DeliveredDocument>>> {
	let gate = MemoryRemoteReadGate::objects()
		.filter(MemoryRemoteReadGate::field_tenant().eq(tenant))
		.filter(MemoryRemoteReadGate::field_grant_id().eq(grant))
		.all_with_executor(tx)
		.await
		.map_err(FrameworkError::from)?
		.pop();
	Ok(gate
		.and_then(|gate| gate.start_delivery)
		.map(|start| start.0))
}

/// Take the gate of a grant for its start and return the delivery that another
/// start already fixed. The gate comes before the documents in the lock order,
/// so a start opens it before it reads any.
pub(crate) async fn open_start(
	tx: &mut Tx,
	tenant: &str,
	grant: Uuid,
) -> Result<Option<Vec<DeliveredDocument>>> {
	super::remote_memory_reads::open_gate(tx, grant).await?;
	fixed_start(tx, tenant, grant).await
}

/// Fix the start delivery of a grant after [`open_start`], an empty one
/// included. It never changes again.
pub(crate) async fn fix_start(
	tx: &mut Tx,
	tenant: &str,
	grant: Uuid,
	documents: &[DeliveredDocument],
) -> Result<()> {
	// orm-query-exception: the ORM cannot update a row only while a column is null
	let fixed = native::query(
		&Query::update()
			.table(Alias::new("memory_remote_read_gates"))
			.value(Alias::new("start_delivery"), json!(documents))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("grant_id").eq(Expr::value(grant)))
			.and_where(Expr::col("start_delivery").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	if fixed.rows_affected() == 0 {
		return Err(Error::Conflict(
			"the start of this Run is already fixed".into(),
		));
	}
	Ok(())
}

pub(crate) async fn reads(
	tx: &mut Tx,
	tenant: &str,
	reader: Reader,
) -> Result<Vec<(MemoryScope, Uuid, i64, Vec<ProvenanceRef>)>> {
	let (table, key, id) = reader.key();
	native::query(
		&Query::select()
			.columns(["scope", "document_id", "revision", "provenance"].map(Alias::new))
			.from(Alias::new(table))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col(key).eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?
	.into_iter()
	.map(|r| {
		Ok((
			serde_json::from_value(r.try_get::<Value>("scope")?)?,
			r.try_get("document_id")?,
			r.try_get("revision")?,
			serde_json::from_value(r.try_get("provenance")?)?,
		))
	})
	.collect()
}
/// Whether a delivered document still stands. `recorded` tells whether the
/// delivery has sources of its own to check instead of the whole document.
pub(crate) async fn active(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
	id: Uuid,
	revision: i64,
	recorded: bool,
) -> Result<bool> {
	Ok(lock_order::late::query_optional(
		tx,
		lock_order::LockResource::MemoryDocumentReaders,
		vec![lock_order::LockKey::All],
		lock_order::LockMode::KeyShare,
		delivered(tenant, scope, recorded)
			.column(Alias::new("id"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("revision").gte(revision))
			.to_owned(),
	)
	.await?
	.is_some())
}

pub(crate) async fn run_thread(tx: &mut Tx, tenant: &str, run: Uuid) -> Result<Uuid> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("thread_id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(tx)
	.await
}
