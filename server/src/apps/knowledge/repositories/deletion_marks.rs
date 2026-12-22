//! Reverse lineage for a person's deletion in Built-in Memory.
use super::{access::Lease, units};
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use crate::{Error, Result, database::native};
use aidash_domain::memory::{Bank, DeletionMark, DeletionNotice, Evidence, MarkedFact, Unit};
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use uuid::Uuid;

pub(crate) struct Impact {
	pub facts: BTreeSet<Uuid>,
	pub readers: BTreeMap<Uuid, BTreeSet<Uuid>>,
	pub remote_readers: BTreeMap<Uuid, BTreeSet<Uuid>>,
}

fn check_bound(visits: usize, cap: usize) -> Result<()> {
	if visits > cap {
		return Err(Error::Conflict(
			"memory deletion impact exceeds its declared bound".into(),
		));
	}
	Ok(())
}

pub(crate) async fn impact(lease: &mut Lease<'_>, root: Uuid, cap: usize) -> Result<Impact> {
	walk(lease, root, cap, false).await
}

async fn walk(lease: &mut Lease<'_>, root: Uuid, cap: usize, marking: bool) -> Result<Impact> {
	// Discover the impact set first, then lock non-root units in SortedIds
	// order when marking so concurrent deletions never invert row IDs.
	let impact = discover_impact(lease, root, cap).await?;
	if marking && !impact.facts.is_empty() {
		units::hold_as(lease, impact.facts.iter().copied(), LockMode::Update).await?;
		let verified = discover_impact(lease, root, cap).await?;
		if verified.facts != impact.facts {
			return Err(Error::Conflict(
				"memory deletion impact changed while locking dependents".into(),
			));
		}
		return Ok(verified);
	}
	Ok(impact)
}

async fn discover_impact(lease: &mut Lease<'_>, root: Uuid, cap: usize) -> Result<Impact> {
	let mut pending = VecDeque::from([root]);
	let mut seen = BTreeSet::from([root]);
	let mut readers = BTreeMap::<Uuid, BTreeSet<Uuid>>::new();
	let mut remote_readers = BTreeMap::<Uuid, BTreeSet<Uuid>>::new();
	let mut visits = 0;
	while let Some(id) = pending.pop_front() {
		visits += 1;
		check_bound(visits, cap)?;
		let mut runs: Vec<Uuid> = native::query_scalar(
			&Query::select()
				.distinct()
				.column(Alias::new("run_id"))
				.from(Alias::new("memory_run_reads"))
				.and_where(Expr::col("unit_id").eq(Expr::value(id)))
				.limit(cap as u64 + 1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut **lease.tx())
		.await?;
		visits += runs.len();
		check_bound(visits, cap)?;
		for run in &runs {
			readers.entry(*run).or_default().insert(id);
		}
		let remote = native::query(
			&Query::select()
				.distinct()
				.columns([
					("authorization_remote_execution", "grant_id"),
					("authorization_remote_execution", "admission_id"),
				])
				.from(Alias::new("memory_remote_reads"))
				.inner_join(
					Alias::new("authorization_remote_execution"),
					Expr::col(("memory_remote_reads", "grant_id"))
						.equals(("authorization_remote_execution", "grant_id")),
				)
				.and_where(Expr::col(("memory_remote_reads", "unit_id")).eq(Expr::value(id)))
				.and_where(
					Expr::col(("authorization_remote_execution", "activated_at")).is_not_null(),
				)
				.limit(cap as u64 + 1)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **lease.tx())
		.await?;
		visits += remote.len();
		check_bound(visits, cap)?;
		for row in remote {
			remote_readers
				.entry(row.try_get("grant_id")?)
				.or_default()
				.insert(id);
			runs.push(row.try_get("admission_id")?);
		}
		for (kind, sources) in [
			("run", runs),
			("unit", if id == root { vec![] } else { vec![id] }),
		] {
			if sources.is_empty() {
				continue;
			}
			use aidash_domain::registry::bindings::memory_defaults;
			let mut query = Query::select();
			query
				.distinct()
				.column(("d", "unit_id"))
				.from_as(Alias::new("memory_dependencies"), Alias::new("d"))
				.inner_join(
					Alias::new("memory_units"),
					Expr::col(("d", "unit_id")).equals(("memory_units", "id")),
				)
				.inner_join(
					Alias::new("memory_bank_settings"),
					Expr::col(("memory_bank_settings", "bank_id"))
						.equals(("memory_units", "bank_id")),
				)
				.and_where(
					Expr::col(("memory_bank_settings", "provider_id"))
						.eq(memory_defaults::MEMORY_ID),
				)
				.and_where(
					Expr::col(("memory_bank_settings", "provider_version"))
						.eq(memory_defaults::VERSION),
				)
				.and_where(Expr::col(("d", "source_kind")).eq(kind))
				.and_where(
					Expr::col(("d", "source_id")).is_in(sources.into_iter().map(Expr::value)),
				)
				.and_where(Expr::col(("memory_units", "deleted")).eq(false))
				.and_where(Expr::col(("memory_units", "stale")).eq(false))
				.and_where(Expr::col(("memory_units", "verification")).ne("contradicted"))
				.limit(cap as u64 + 1);
			if kind == "unit" {
				query.and_where(Expr::col(("memory_units", "kind")).eq("observation"));
			}
			let facts: Vec<Uuid> = native::query_scalar(&query.to_string(PostgresQueryBuilder))
				.scalar_all(&mut **lease.tx())
				.await?;
			check_bound(facts.len(), cap)?;
			for fact in facts {
				if seen.insert(fact) {
					check_bound(visits + pending.len() + 1, cap)?;
					pending.push_back(fact);
				}
			}
		}
	}
	seen.remove(&root);
	Ok(Impact {
		facts: seen,
		readers,
		remote_readers,
	})
}

pub(crate) async fn apply(lease: &mut Lease<'_>, root: &Unit, cap: usize) -> Result<()> {
	let impact = walk(lease, root.id, cap, true).await?;
	let mark = DeletionMark::new(root.id, root.bank.clone(), root.content.text.clone());
	let mut marked = BTreeMap::new();
	for id in impact.facts {
		let Some(mut unit) = units::load(lease, id, true).await?.filter(Unit::visible) else {
			continue;
		};
		if unit
			.deletion_marks
			.iter()
			.any(|mark| mark.deleted_unit() == root.id)
		{
			continue;
		}
		check_bound(unit.deletion_marks.len() + 1, cap)?;
		unit.deletion_marks.push(mark.clone());
		let encoded_marks = serde_json::to_value(&unit.deletion_marks)?;
		lock_order::execute_update_for(
			lease.tx().as_mut(),
			LockResource::MemoryUnits,
			vec![LockKey::Uuid(id)],
			false,
			|update| {
				update
					.value(Alias::new("deletion_marks"), encoded_marks)
					.and_where(Expr::col("id").eq(Expr::value(id)));
			},
		)
		.await?;
		marked.insert(id, unit.content.text);
	}
	// Update gates (2860, 2865) before read rows (2870, 2880), matching
	// memory_reads::record_in and remote_memory_reads::record.
	for (run, reads) in impact.readers {
		let Some(metadata) = super::memory_impact::run(lease, run).await? else {
			continue;
		};
		if metadata.phase.is_terminal() || metadata.control == aidash_domain::RunControl::Cancelled
		{
			continue;
		}
		if let Some(notice) = notice(root, &reads, &marked) {
			queue(lease, run, notice).await?;
		}
	}
	for (grant, reads) in impact.remote_readers {
		if active_remote_thread(lease, grant).await?.is_some()
			&& let Some(notice) = notice(root, &reads, &marked)
		{
			append_notice(lease, "memory_remote_read_gates", "grant_id", grant, notice).await?;
		}
	}
	let affected: Vec<Uuid> = std::iter::once(root.id)
		.chain(marked.keys().copied())
		.collect();
	let causes = serde_json::json!([root.id]);
	for table in ["memory_run_reads", "memory_remote_reads"] {
		native::query(
			&Query::update()
				.table(Alias::new(table))
				.value_expr(
					Alias::new("deletion_causes"),
					Expr::cust_with_values(
						"COALESCE(deletion_causes, '[]'::jsonb) || ?",
						[Expr::value(causes.clone())],
					),
				)
				.and_where(Expr::col("unit_id").is_in(affected.iter().copied().map(Expr::value)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **lease.tx())
		.await?;
	}
	Ok(())
}

fn notice(
	root: &Unit,
	reads: &BTreeSet<Uuid>,
	marked: &BTreeMap<Uuid, String>,
) -> Option<DeletionNotice> {
	let read_deleted_unit = reads.contains(&root.id);
	let marked_facts: Vec<_> = reads
		.iter()
		.filter_map(|id| {
			Some(MarkedFact {
				id: *id,
				text: marked.get(id)?.clone(),
			})
		})
		.collect();
	(read_deleted_unit || !marked_facts.is_empty()).then(|| DeletionNotice {
		deleted_unit: root.id,
		deleted_text: root.content.text.clone(),
		read_deleted_unit,
		marked_facts,
	})
}

pub(crate) async fn active_remote_thread(
	lease: &mut Lease<'_>,
	grant: Uuid,
) -> Result<Option<Uuid>> {
	native::query_scalar(
		&Query::select()
			.column(("tasks", "thread_id"))
			.from_as(
				Alias::new("authorization_remote_execution"),
				Alias::new("e"),
			)
			.inner_join(
				Alias::new("tasks"),
				Expr::col(("tasks", "id")).equals(("e", "task_id")),
			)
			.and_where(Expr::col(("e", "grant_id")).eq(Expr::value(grant)))
			.and_where(Expr::col(("e", "activated_at")).is_not_null())
			.and_where(Expr::col(("tasks", "status")).is_not_in([
				"COMPLETED",
				"FAILED",
				"CANCELLED",
				"ABANDONED",
			]))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **lease.tx())
	.await
}

async fn queue(lease: &mut Lease<'_>, run: Uuid, notice: DeletionNotice) -> Result<()> {
	use reinhardt::query::OnConflict;
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_run_read_gates"))
			.columns(["run_id", "tenant", "deletion_notices"].map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value(run))
					.expr(crate::database::scope::tenant_of(
						"task_executions",
						"id",
						run,
					))
					.expr(Expr::value(None::<serde_json::Value>))
					.to_owned(),
			)
			.on_conflict(
				OnConflict::column(Alias::new("run_id"))
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **lease.tx())
	.await?;
	append_notice(lease, "memory_run_read_gates", "run_id", run, notice).await
}

async fn append_notice(
	lease: &mut Lease<'_>,
	table: &str,
	column: &str,
	id: Uuid,
	notice: DeletionNotice,
) -> Result<()> {
	let notices = serde_json::to_value([notice])?;
	native::query(
		&Query::update()
			.table(Alias::new(table))
			.value_expr(
				Alias::new("deletion_notices"),
				Expr::cust_with_values(
					"COALESCE(deletion_notices, '[]'::jsonb) || ?",
					[Expr::value(notices)],
				),
			)
			.and_where(Expr::col(Alias::new(column)).eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **lease.tx())
	.await?;
	Ok(())
}

async fn queued_notices(
	lease: &mut Lease<'_>,
	table: &str,
	column: &str,
	id: Uuid,
) -> Result<Vec<DeletionNotice>> {
	Ok(native::query_scalar::<Option<Vec<DeletionNotice>>>(
		&Query::select()
			.column(Alias::new("deletion_notices"))
			.from(Alias::new(table))
			.and_where(Expr::col(Alias::new(column)).eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **lease.tx())
	.await?
	.flatten()
	.unwrap_or_default())
}

pub(crate) async fn remote_notices(
	lease: &mut Lease<'_>,
	grant: Uuid,
) -> Result<Vec<DeletionNotice>> {
	if active_remote_thread(lease, grant).await?.is_none() {
		return Ok(Vec::new());
	}
	let notices = queued_notices(lease, "memory_remote_read_gates", "grant_id", grant).await?;
	disclosed_notices(lease, notices, true).await
}

pub(crate) async fn notices(lease: &mut Lease<'_>, run: Uuid) -> Result<Vec<DeletionNotice>> {
	let notices = queued_notices(lease, "memory_run_read_gates", "run_id", run).await?;
	let pending = undelivered(lease, run, notices).await?;
	disclosed_notices(lease, pending, false).await
}

async fn disclosed_notices(
	lease: &mut Lease<'_>,
	notices: Vec<DeletionNotice>,
	disclose: bool,
) -> Result<Vec<DeletionNotice>> {
	let mut pending = Vec::new();
	for mut notice in notices {
		if !can_read(lease, notice.deleted_unit, disclose).await? {
			continue;
		}
		let mut marked = Vec::new();
		for fact in notice.marked_facts {
			if can_read(lease, fact.id, disclose).await? {
				marked.push(fact);
			}
		}
		notice.marked_facts = marked;
		if notice.read_deleted_unit || !notice.marked_facts.is_empty() {
			pending.push(notice);
		}
	}
	Ok(pending)
}

pub(crate) async fn undelivered(
	lease: &mut Lease<'_>,
	run: Uuid,
	notices: Vec<DeletionNotice>,
) -> Result<Vec<DeletionNotice>> {
	let mut pending = Vec::new();
	for notice in notices {
		let already_delivered = native::query(
			&Query::select()
				.column(Alias::new("seq"))
				.from(Alias::new(
					crate::apps::execution::repositories::context_journal::EVENTS,
				))
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.and_where(Expr::col("event").binary(
					reinhardt::query::BinOper::PgOperator(
						reinhardt::query::types::PgBinOper::Contains,
					),
					Expr::value(serde_json::json!({
						"kind": "memory_deletion_notice",
						"notice": { "deleted_unit": notice.deleted_unit }
					})),
				))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **lease.tx())
		.await?
		.is_some();
		if !already_delivered {
			pending.push(notice);
		}
	}
	Ok(pending)
}

/// A propagated quote carries the deleted Unit's own disclosure boundary.
async fn can_read(lease: &mut Lease<'_>, id: Uuid, disclose: bool) -> Result<bool> {
	let Some(source) = units::load(lease, id, false).await? else {
		return Ok(false);
	};
	match authorize_quote(lease, &source.bank, disclose).await {
		Ok(()) => Ok(true),
		Err(Error::Forbidden | Error::ForbiddenBecause(_) | Error::Conflict(_)) => Ok(false),
		Err(error) => Err(error),
	}
}

async fn authorize_quote(lease: &mut Lease<'_>, bank: &Bank, disclose: bool) -> Result<()> {
	units::authorize(lease, bank, "memory.read").await?;
	if disclose {
		units::authorize(lease, bank, "memory.disclose").await?;
	}
	Ok(())
}

pub(crate) fn read_causes(unit: &Unit) -> Result<Option<serde_json::Value>> {
	let ids: Vec<_> = unit
		.deletion_marks
		.iter()
		.map(DeletionMark::deleted_unit)
		.collect();
	(!ids.is_empty())
		.then(|| serde_json::to_value(ids))
		.transpose()
		.map_err(Into::into)
}

/// A later fact can be admitted after the deletion committed. Use the same
/// lineage as the reverse walk, including the read of the deleted source.
pub(crate) async fn inherited(
	lease: &mut Lease<'_>,
	unit: &Unit,
	cap: usize,
) -> Result<Vec<DeletionMark>> {
	let mut causes = BTreeSet::new();
	let mut marks = BTreeMap::new();
	for evidence in &unit.content.evidence {
		match evidence {
			Evidence::Run { id, .. } | Evidence::JournalRange { run_id: id, .. } => {
				let grant = Query::select()
					.column(Alias::new("grant_id"))
					.from(Alias::new("authorization_remote_execution"))
					.and_where(Expr::col("admission_id").eq(Expr::value(*id)))
					.to_owned();
				for (table, scope) in [
					("memory_run_reads", Expr::col("run_id").eq(Expr::value(*id))),
					(
						"memory_remote_reads",
						Expr::col("grant_id").in_subquery(grant).into(),
					),
				] {
					let read_units: Vec<Uuid> = native::query_scalar(
						&Query::select()
							.distinct()
							.column(Alias::new("unit_id"))
							.from(Alias::new(table))
							.and_where(scope.clone())
							.limit(cap as u64 + 1)
							.to_string(PostgresQueryBuilder),
					)
					.scalar_all(&mut **lease.tx())
					.await?;
					check_bound(read_units.len(), cap)?;
					// A cross-Thread learner shares the source boundary with recall.
					// If deletion held that boundary, the next statement sees its causes.
					units::hold(lease, read_units).await?;
					let reads: Vec<Option<Vec<Uuid>>> = native::query_scalar(
						&Query::select()
							.column(Alias::new("deletion_causes"))
							.from(Alias::new(table))
							.and_where(scope)
							.limit(cap as u64 + 1)
							.to_string(PostgresQueryBuilder),
					)
					.scalar_all(&mut **lease.tx())
					.await?;
					check_bound(reads.len(), cap)?;
					causes.extend(reads.into_iter().flatten().flatten());
				}
			}
			Evidence::Unit { id, .. }
				if unit.content.kind == aidash_domain::memory::Kind::Observation =>
			{
				if let Some(source) = units::load(lease, *id, false).await? {
					for mark in source.deletion_marks {
						marks.insert(mark.deleted_unit(), mark);
					}
				}
			}
			_ => {}
		}
		check_bound(causes.len() + marks.len(), cap)?;
	}
	for id in causes {
		if !marks.contains_key(&id)
			&& let Some(unit) = units::load(lease, id, false).await?
			&& let Some(quote) = deleted_quote(lease, id).await?
		{
			marks.insert(id, DeletionMark::new(id, unit.bank, quote));
		}
	}
	Ok(marks.into_values().collect())
}

/// Where a deleted Unit's quote was copied to.
#[derive(Default)]
pub(crate) struct Copies {
	marks: BTreeSet<Uuid>,
	runs: BTreeSet<Uuid>,
	grants: BTreeSet<Uuid>,
}

const COPIES: [(&str, &str, &str, LockResource); 3] = [
	(
		"memory_units",
		"id",
		"deletion_marks",
		LockResource::MemoryUnits,
	),
	(
		"memory_run_read_gates",
		"run_id",
		"deletion_notices",
		LockResource::MemoryRunReadGates,
	),
	(
		"memory_remote_read_gates",
		"grant_id",
		"deletion_notices",
		LockResource::MemoryRemoteReadGates,
	),
];

impl Copies {
	fn ids(&mut self, resource: LockResource) -> &mut BTreeSet<Uuid> {
		match resource {
			LockResource::MemoryRunReadGates => &mut self.runs,
			LockResource::MemoryRemoteReadGates => &mut self.grants,
			_ => &mut self.marks,
		}
	}
}

// Marks and notices share the `deleted_unit` and `deleted_text` fields.
fn quotes(column: &str, unit: Uuid) -> reinhardt::query::SimpleExpr {
	Expr::col(Alias::new(column)).binary(
		reinhardt::query::BinOper::PgOperator(reinhardt::query::types::PgBinOper::Contains),
		Expr::value(serde_json::json!([{ "deleted_unit": unit }])),
	)
}

/// Lock every row [`redact`] changes, by id. The caller holds the Unit for
/// update, so no new mark is made from it; one copied from a marked fact is
/// found by reading again until nothing new appears.
pub(crate) async fn hold_copies(lease: &mut Lease<'_>, unit: Uuid) -> Result<Copies> {
	let mut copies = Copies::default();
	for (table, identity, column, resource) in COPIES {
		loop {
			let mut query = Query::select();
			query
				.column(Alias::new(identity))
				.from(Alias::new(table))
				.and_where(quotes(column, unit))
				.order_by(Alias::new(identity), Order::Asc);
			let found: Vec<Uuid> = native::query_scalar(&query.to_string(PostgresQueryBuilder))
				.scalar_all(&mut **lease.tx())
				.await?;
			let known = copies.ids(resource);
			let keys: Vec<LockKey> = found
				.into_iter()
				.filter(|id| known.insert(*id))
				.map(LockKey::Uuid)
				.collect();
			if keys.is_empty() {
				break;
			}
			query.and_where(
				Expr::col(Alias::new(identity)).is_in(keys.iter().filter_map(|key| match key {
					LockKey::Uuid(id) => Some(Expr::value(*id)),
					_ => None,
				})),
			);
			let behavior = lock_order::late(lease.tx(), resource, &keys);
			lock_order::locked_ids(
				lease.tx().as_mut(),
				resource,
				keys,
				LockMode::Update,
				behavior,
				query,
				identity,
			)
			.await?;
		}
	}
	Ok(copies)
}

/// Drops a purged Unit's quote from every copy this module made: its tombstone,
/// the marks on facts that depended on it, and queued notices. Each mark and
/// notice stays, so a reader is still told to check the fact.
///
/// The tombstone keeps a placeholder instead of NULL. `deleted_quote` returning
/// `Some` is what identifies a person's deletion for later inherited marks and
/// for remote reads of the tombstone.
pub(crate) async fn redact(lease: &mut Lease<'_>, unit: Uuid, mut copies: Copies) -> Result<()> {
	lock_order::execute_update_for(
		lease.tx().as_mut(),
		LockResource::MemoryUnits,
		vec![LockKey::Uuid(unit)],
		true,
		|update| {
			update
				.value(Alias::new("deleted_quote"), DeletionMark::PURGED_TEXT)
				.and_where(Expr::col("id").eq(Expr::value(unit)))
				.and_where(Expr::col("deleted_quote").is_not_null());
		},
	)
	.await?;
	for (table, identity, column, resource) in COPIES {
		let ids = copies.ids(resource);
		if ids.is_empty() {
			continue;
		}
		let keys = ids.iter().copied().map(LockKey::Uuid).collect();
		let mut update = Query::update();
		update
			.table(Alias::new(table))
			.value_expr(
				Alias::new(column),
				Expr::cust_with_values(
					format!(
						"(SELECT jsonb_agg(CASE WHEN item->>'deleted_unit' = ? \
						 THEN jsonb_set(item, '{{deleted_text}}', to_jsonb(?::text)) \
						 ELSE item END ORDER BY position) \
						 FROM jsonb_array_elements({column}) WITH ORDINALITY AS items(item, position))"
					),
					[
						Expr::value(unit.to_string()),
						Expr::value(DeletionMark::PURGED_TEXT),
					],
				),
			)
			.and_where(Expr::col(Alias::new(identity)).is_in(ids.iter().copied().map(Expr::value)))
			.and_where(quotes(column, unit));
		lock_order::queries::execute_update(lease.tx().as_mut(), resource, keys, &update, true)
			.await?;
	}
	Ok(())
}

pub(crate) async fn deleted_quote(lease: &mut Lease<'_>, id: Uuid) -> Result<Option<String>> {
	Ok(native::query_scalar::<Option<String>>(
		&Query::select()
			.column(Alias::new("deleted_quote"))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("removed_by").eq("person"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **lease.tx())
	.await?
	.flatten())
}

pub(crate) async fn require_read(lease: &mut Lease<'_>, unit: &Unit) -> Result<()> {
	let disclose = lease
		.access()
		.is_some_and(|access| access.read_grant.is_some());
	for mark in &unit.deletion_marks {
		authorize_quote(lease, mark.deleted_bank(), disclose).await?;
	}
	Ok(())
}
