//! Native memory unit projections borrow the caller's authority transaction.
use super::access::Lease;
use crate::apps::execution::models::invocation_records::result_uncertain;
use crate::database::lock_order::{self, GatewayLock, LockKey, LockMode, LockResource};
use crate::{Error, Result, authorization::access::Access, database::native};
use aidash_domain::memory::{Bank, Content, Policy, TimeRange, Unit};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use serde_json::json;
use uuid::Uuid;

// Run evidence hashes ordered JSON. Retain the previous writer's bytes for
// rollback. Match the exact final fields so nested payloads are never edited.
fn proof_snapshot(run: &aidash_domain::Run, current: &str) -> Result<String> {
	if run.lease_owner.is_some() {
		return Err(Error::Conflict("completed Run still has a lease".into()));
	}
	let updated = serde_json::to_string(&run.updated_at)?;
	let causes = serde_json::to_string(&run.causes)?;
	let suffix = format!(r#","causes":{causes},"lease_owner":null,"updated_at":{updated}}}"#);
	let prefix = current
		.strip_suffix(&suffix)
		.ok_or_else(|| Error::Conflict("unexpected Run proof format".into()))?;
	let field = if run.causes == Default::default() {
		// Before 0310 a successful Run always had a null error.
		r#""error":null"#.to_owned()
	} else {
		// Never drop diagnostic fields that the legacy format cannot express.
		format!(r#""causes":{causes}"#)
	};
	Ok(format!(
		r#"{prefix},{field},"lease_owner":null,"lease_until":null,"updated_at":{updated}}}"#
	))
}

pub(super) fn run_proof_digest(run: &aidash_domain::Run) -> Result<String> {
	Ok(aidash_domain::semantic::indexing::content_digest(
		&proof_snapshot(run, &serde_json::to_string(run)?)?,
	))
}

pub(super) fn run_digest_matches(run: &aidash_domain::Run, digest: &str) -> Result<bool> {
	use aidash_domain::semantic::indexing::content_digest;
	let current = serde_json::to_string(run)?;
	if content_digest(&current) == digest {
		return Ok(true);
	}
	if run.lease_owner.is_some() {
		return Ok(false);
	}
	// 0310 also issued proofs using causes with the nullable lease clock.
	let updated = serde_json::to_string(&run.updated_at)?;
	let suffix = format!(r#","lease_owner":null,"updated_at":{updated}}}"#);
	if let Some(prefix) = current.strip_suffix(&suffix) {
		let with_clock =
			format!(r#"{prefix},"lease_owner":null,"lease_until":null,"updated_at":{updated}}}"#);
		if content_digest(&with_clock) == digest {
			return Ok(true);
		}
	}
	Ok(content_digest(&proof_snapshot(run, &current)?) == digest)
}

/// A recovered transient error alone does not disqualify a completed Run.
/// An unsafe call with unknown effects does, even after invocation retention.
pub(super) fn clean_evidence(causes: &aidash_domain::run_state::RunCauses) -> bool {
	causes.terminal_cause.is_none()
		&& causes.current_wait.is_none()
		&& causes.unrecorded_calls.is_empty()
}

fn run_memory_visible(reader: Option<Uuid>, run: Uuid, terminal: bool) -> bool {
	terminal || reader.is_none_or(|reader| reader == run)
}

/// [`load`] for a Unit the caller names: an absent one reads like a hidden one.
pub(crate) async fn require(lease: &mut Lease<'_>, id: Uuid, exclusive: bool) -> Result<Unit> {
	load(lease, id, exclusive)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))
}

pub(crate) async fn load(lease: &mut Lease<'_>, id: Uuid, exclusive: bool) -> Result<Option<Unit>> {
	// Discover bank_id unlocked so we lock in canonical DAG order:
	// memory_bank_settings (2650) -> memory_banks (2660) -> memory_units (2800).
	let bank_id: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("bank_id"))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **lease.tx())
	.await?;
	let Some(bank_id) = bank_id else {
		return Ok(None);
	};
	let settings = super::bank_settings::get_by_id(lease, bank_id).await?;
	let mut bank_query = Query::select();
	bank_query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("memory_banks"))
		.and_where(Expr::col(Alias::new("id")).eq(Expr::value(bank_id)));
	let bank = lock_order::queries::gateway_select_optional(
		lease.tx(),
		bank_query,
		GatewayLock::Bank(bank_id).late(),
	)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	let bank_value = Bank {
		home: bank.try_get("home")?,
		tenant: bank.try_get("tenant")?,
		thread: bank.try_get("thread_id")?,
		participant: bank.try_get("participant_id")?,
	};
	load_with_bank(
		lease,
		id,
		bank_id,
		settings.as_ref(),
		&bank_value,
		exclusive,
	)
	.await
}

/// Load a memory unit when the caller has already locked its bank settings
/// (2650) and bank row (2660) earlier in canonical lock order.
pub(crate) async fn load_with_bank(
	lease: &mut Lease<'_>,
	id: Uuid,
	bank_id: Uuid,
	settings: Option<&super::bank_settings::Settings>,
	bank: &Bank,
	exclusive: bool,
) -> Result<Option<Unit>> {
	let mut unit = Query::select();
	unit.column(ColumnRef::Asterisk)
		.from(Alias::new("memory_units"))
		.and_where(Expr::col("id").eq(Expr::value(id)));
	// A writer that holds the bank may later mark stale, evict or delete a Unit
	// it only reads here, and a held lock is never strengthened. Take its Units
	// for update from the start; other readers wait on the bank already.
	let key = LockKey::Uuid(id);
	let exclusive = exclusive
		|| lock_order::is_held(
			lease.tx(),
			LockResource::MemoryBanks,
			&LockKey::Uuid(bank_id),
			LockMode::Update,
		) && !lock_order::is_held(
			lease.tx(),
			LockResource::MemoryUnits,
			&key,
			LockMode::KeyShare,
		);
	let row = if exclusive {
		let behavior = lock_order::late(
			lease.tx(),
			LockResource::MemoryUnits,
			std::slice::from_ref(&key),
		);
		lock_order::query_optional(
			lease.tx().as_mut(),
			LockResource::MemoryUnits,
			vec![key],
			LockMode::Update,
			behavior,
			unit,
			None,
		)
		.await?
	} else {
		lock_order::queries::gateway_select_optional(lease.tx(), unit, GatewayLock::Unit(id).late())
			.await?
	};
	let Some(row) = row else {
		return Ok(None);
	};
	if row.try_get::<Uuid>("bank_id")? != bank_id {
		return Err(Error::Conflict("memory unit bank changed".into()));
	}
	let unit = Unit {
		id,
		bank: bank.clone(),
		revision: row.try_get("revision")?,
		content: content(&row)?,
		learned_at: row.try_get("learned_at")?,
		updated_at: row.try_get("updated_at")?,
		deleted: row.try_get("deleted")?,
		stale: row.try_get("stale")?,
		deletion_marks: row
			.try_get::<Option<Vec<_>>>("deletion_marks")?
			.unwrap_or_default(),
	};
	let builtin = settings.is_some_and(|settings| {
		settings.provider.id == aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
			&& settings.provider.version
				== aidash_domain::registry::bindings::memory_defaults::VERSION
	});
	if !builtin {
		lease.tx().require_memory_current(&unit)?;
	}
	Ok(Some(unit))
}

/// Hold Units that an earlier read named, in order and in the mode
/// [`load_with_bank`] gives them. A bank this transaction claimed excludes
/// everyone else from its Units, so those are taken last without waiting.
pub(crate) async fn hold(lease: &mut Lease<'_>, ids: impl IntoIterator<Item = Uuid>) -> Result<()> {
	let mut pending = Vec::new();
	for id in ids {
		if !lock_order::is_held(
			lease.tx(),
			LockResource::MemoryUnits,
			&LockKey::Uuid(id),
			LockMode::KeyShare,
		) {
			pending.push(id);
		}
	}
	if pending.is_empty() {
		return Ok(());
	}
	let rows = native::query(
		&Query::select()
			.columns(["id", "bank_id"].map(Alias::new))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("id").is_in(pending.into_iter().map(Expr::value)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **lease.tx())
	.await?;
	let mut shared = std::collections::BTreeSet::new();
	let mut claimed = std::collections::BTreeSet::new();
	for row in rows {
		let bank = LockKey::Uuid(row.try_get("bank_id")?);
		let group = if lock_order::is_held(
			lease.tx(),
			LockResource::MemoryBanks,
			&bank,
			LockMode::Update,
		) {
			&mut claimed
		} else {
			&mut shared
		};
		group.insert(row.try_get::<Uuid>("id")?);
	}
	hold_as(lease, shared, LockMode::Share).await?;
	hold_as(lease, claimed, LockMode::Update).await
}

/// Lock exactly these Units, by id.
pub(crate) async fn hold_as(
	lease: &mut Lease<'_>,
	ids: impl IntoIterator<Item = Uuid>,
	mode: LockMode,
) -> Result<()> {
	let ids: lock_order::SortedIds<Uuid> = ids.into_iter().collect();
	if ids.is_empty() {
		return Ok(());
	}
	let keys: Vec<LockKey> = ids.iter().copied().map(LockKey::Uuid).collect();
	let behavior = lock_order::late(lease.tx(), LockResource::MemoryUnits, &keys);
	let mut query = Query::select();
	query
		.column(Alias::new("id"))
		.from(Alias::new("memory_units"))
		.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
		.order_by(Alias::new("id"), reinhardt::query::Order::Asc);
	lock_order::locked_ids(
		lease.tx().as_mut(),
		LockResource::MemoryUnits,
		keys,
		mode,
		behavior,
		query,
		"id",
	)
	.await?;
	Ok(())
}

pub(crate) fn content(row: &native::Row) -> Result<Content> {
	let start = row.try_get("occurred_start")?;
	let end = row.try_get("occurred_end")?;
	let occurred = match (start, end) {
		(Some(start), Some(end)) => Some(TimeRange { start, end }),
		(None, None) => None,
		_ => return Err(Error::Invalid("corrupt memory occurrence window".into())),
	};
	Ok(Content {
		mental_model: row.try_get("mental_model")?,
		text: row.try_get("text")?,
		kind: serde_json::from_value(json!(row.try_get::<String>("kind")?))?,
		learning: serde_json::from_value(json!(row.try_get::<String>("learning")?))?,
		verification: serde_json::from_value(json!(row.try_get::<String>("verification")?))?,
		occurred,
		entities: row.try_get("entities")?,
		evidence: row.try_get("evidence")?,
		links: row.try_get("links")?,
	})
}

pub(crate) async fn authorize(lease: &mut Lease<'_>, bank: &Bank, action: &str) -> Result<()> {
	authorize_inner(lease, bank, action, false).await
}

pub(crate) async fn authorize_initial_builtin(
	lease: &mut Lease<'_>,
	bank: &Bank,
	action: &str,
) -> Result<()> {
	if super::bank_settings::get(lease, bank).await?.is_some() {
		return authorize(lease, bank, action).await;
	}
	authorize_inner(lease, bank, action, true).await
}

async fn authorize_inner(
	lease: &mut Lease<'_>,
	bank: &Bank,
	action: &str,
	initial_builtin: bool,
) -> Result<()> {
	let builtin = initial_builtin || super::bank_settings::is_builtin(lease, bank).await?;
	if !builtin {
		lease.tx().pool().require_memory_serving()?;
	}
	bank.validate()?;
	// Lock `memory_banks` (2660) before `memory_participants` (2730) so callers
	// that authorize and then call `bank_provider` or `units::load` never invert.
	if let Some(bank_id) = super::native_memory::bank_id(lease, bank, false).await? {
		let mut bank_query = Query::select();
		bank_query
			.column(Alias::new("id"))
			.from(Alias::new("memory_banks"))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(bank_id)));
		lock_order::queries::gateway_select_optional(
			lease.tx(),
			bank_query,
			GatewayLock::Bank(bank_id).late(),
		)
		.await?;
	}
	if let Some(access) = lease.access() {
		if builtin && bank.participant.is_none() && action == "memory.read" {
			// This Thread stores the Node's shared bank. The source checks
			// still require Thread visibility for any fact learned from it.
			let home = aidash_domain::nodes::NodeAddress::parse(&bank.home)?;
			if home.deployment.as_str() != access.node_id
				|| bank.tenant != access.identity.tenant
				|| home.node != access.thread_node(bank.thread).await?
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			access.use_node(home.node).await?;
			// The Topology's private Cards and conducted Threads stay hidden
			// (#1274).
			let subject = access.identity.subject.clone();
			let owner = crate::apps::identity::models::AuthorizationThread::owner_in(
				&mut *access.tx,
				bank.thread,
				&bank.tenant,
				true,
				Some(&subject),
			)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
			let mut attributes =
				aidash_application::authorization::threads::attributes(bank.thread, &owner);
			attributes["participant_id"] = serde_json::Value::Null;
			attributes["shared"] = json!(true);
			let mut resource = access.resource("memory", bank.thread, attributes);
			if owner.duty_id.is_none()
				&& let Some(attributes) = resource.attributes.as_object_mut()
			{
				attributes.remove("duty_id");
			}
			return access.require(&resource, action).await;
		}
		let thread = access.thread(bank.thread).await?;
		if aidash_domain::nodes::deployment_of(&bank.home) != access.node_id
			|| bank.tenant != thread.tenant
			|| bank.tenant != access.identity.tenant
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		access.require(&thread, "thread.read").await?;
		let mut attributes = thread.attributes;
		attributes["participant_id"] = json!(bank.participant);
		attributes["shared"] = json!(bank.participant.is_none());
		if let Some(id) = bank.participant {
			let mut p_query = Query::select();
			p_query
				.column(ColumnRef::Asterisk)
				.from(Alias::new("memory_participants"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)));
			let row = lock_order::queries::gateway_select_optional(
				&mut access.tx,
				p_query,
				GatewayLock::Participant(id).late(),
			)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
			if row.try_get::<bool>("deleted")?
				|| row.try_get::<String>("home")? != bank.home
				|| row.try_get::<String>("tenant")? != bank.tenant
				|| row.try_get::<Uuid>("thread_id")? != bank.thread
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
			attributes["created_by"] = json!(row.try_get::<String>("principal")?);
			attributes["agent_id"] = json!(row.try_get::<String>("agent_id")?);
		}
		let resource = access.resource(
			"memory",
			bank.participant
				.map_or_else(|| bank.thread.to_string(), |id| id.to_string()),
			attributes,
		);
		access.require(&resource, action).await?;
		Ok(())
	} else {
		// Deployment Administrator access is still limited by current Home visibility; no executor bank union.
		crate::authorization::remote::deployment_administrator::require(lease.tx(), bank.thread)
			.await?;
		if let Some(id) = bank.participant {
			let mut p_query = Query::select();
			p_query
				.column(ColumnRef::Asterisk)
				.from(Alias::new("memory_participants"))
				.and_where(Expr::col("id").eq(Expr::value(id)));
			let row = lock_order::queries::gateway_select_optional(
				lease.tx(),
				p_query,
				GatewayLock::Participant(id).late(),
			)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
			if row.try_get::<bool>("deleted")?
				|| row.try_get::<String>("home")? != bank.home
				|| row.try_get::<String>("tenant")? != bank.tenant
				|| row.try_get::<Uuid>("thread_id")? != bank.thread
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
		}
		Ok(())
	}
}

pub(crate) async fn text(lease: &mut Lease<'_>, id: Uuid, thread: Uuid) -> Result<Option<String>> {
	let preview = native::query(
		&Query::select()
			.columns([
				(Alias::new("memory_banks"), Alias::new("home")),
				(Alias::new("memory_banks"), Alias::new("tenant")),
				(Alias::new("memory_banks"), Alias::new("thread_id")),
				(Alias::new("memory_banks"), Alias::new("participant_id")),
			])
			.column((Alias::new("memory_units"), Alias::new("deleted")))
			.column((Alias::new("memory_units"), Alias::new("stale")))
			.from(Alias::new("memory_units"))
			.join(
				reinhardt::query::JoinType::InnerJoin,
				Alias::new("memory_banks"),
				Expr::col((Alias::new("memory_units"), Alias::new("bank_id")))
					.equals((Alias::new("memory_banks"), Alias::new("id"))),
			)
			.and_where(
				Expr::col((Alias::new("memory_units"), Alias::new("id"))).eq(Expr::value(id)),
			)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **lease.tx())
	.await?;
	let Some(preview) = preview else {
		return Ok(None);
	};
	let bank = Bank {
		home: preview.try_get("home")?,
		tenant: preview.try_get("tenant")?,
		thread: preview.try_get("thread_id")?,
		participant: preview.try_get("participant_id")?,
	};
	if bank.thread != thread
		|| preview.try_get::<bool>("deleted")?
		|| preview.try_get::<bool>("stale")?
	{
		return Ok(None);
	}
	authorize(lease, &bank, "memory.read").await?;
	let Some(unit) = load(lease, id, false).await? else {
		return Ok(None);
	};
	if unit.bank != bank || !unit.visible() {
		return Ok(None);
	}
	let policy = unexpired(lease, &unit).await?;
	current(
		lease,
		thread,
		&unit.content.evidence,
		policy.bounds.max_graph_visits,
	)
	.await?;
	Ok(Some(unit.content.text))
}

const UNIT_EXPIRED: &str = "memory unit retention expired";
const SUPPORT_REMOVED: &str = "memory support removed";
const SUPPORT_CHANGED: &str = "memory support changed";

/// TTL is a disclosure fence even before the bounded maintenance worker runs.
/// Keep raw loading available to deletion/restore paths so they can clean up.
pub(crate) async fn unexpired(lease: &mut Lease<'_>, unit: &Unit) -> Result<Policy> {
	let settings = super::bank_settings::require(lease, &unit.bank).await?;
	let policy =
		crate::semantic::native_memory::policy(lease, &unit.bank.tenant, &settings.provider)
			.await?;
	if policy
		.retention
		.unit_expired(unit.learned_at, chrono::Utc::now())
	{
		return Err(Error::Conflict(UNIT_EXPIRED.into()));
	}
	Ok(policy)
}

/// Traverse exact support revisions under the same policy/source locks. Cycles and
/// oversized provenance graphs fail closed rather than delivering partial evidence.
pub(crate) async fn current(
	lease: &mut Lease<'_>,
	thread: Uuid,
	evidence: &[aidash_domain::memory::Evidence],
	max_visits: usize,
) -> Result<()> {
	current_in(lease, thread, evidence, max_visits, &mut 0).await
}

/// Pre-lock low-rank evidence sources (`< 2650`) referenced directly or
/// transitively via `Evidence::Unit` so later calls to [`current_for_run`]
/// after locking `memory_bank_settings` (2650), `memory_banks` (2660), or
/// `memory_units` (2800) never invert the canonical lock order. Each source is
/// taken once, in its strongest needed mode. Sources that a caller only learns
/// after such a lock are taken without waiting ([`lock_order::late`]).
/// Returns all Run IDs discovered so callers can also pre-lock
/// `memory_run_bindings` (2720) -> `memory_participants` (2730).
pub(crate) async fn prelock_evidence_sources(
	lease: &mut Lease<'_>,
	thread: Uuid,
	seeds: &[aidash_domain::memory::Evidence],
	reader: Option<Uuid>,
) -> Result<std::collections::BTreeSet<Uuid>> {
	if seeds.is_empty() {
		return Ok(std::collections::BTreeSet::new());
	}
	let mut by_thread = std::collections::BTreeMap::new();
	by_thread.insert(thread, seeds.to_vec());
	prelock_evidence_sources_batch(lease, &by_thread, reader, None).await
}

/// Batch variant of [`prelock_evidence_sources`] that locks every thread's
/// evidence in a single global rank-ascending sweep. `max_visits` ends the
/// discovery of a graph whose own check refuses more than that; without it,
/// the whole graph is followed.
pub(crate) async fn prelock_evidence_sources_batch(
	lease: &mut Lease<'_>,
	by_thread: &std::collections::BTreeMap<Uuid, Vec<aidash_domain::memory::Evidence>>,
	reader: Option<Uuid>,
	max_visits: Option<usize>,
) -> Result<std::collections::BTreeSet<Uuid>> {
	use aidash_domain::memory::Evidence;
	use std::collections::{BTreeMap, BTreeSet, VecDeque};

	const UNITS_PER_QUERY: usize = 1024;
	let reader = reader.or_else(|| lease.access().and_then(|access| access.read_run));
	let mut pending: VecDeque<(Uuid, Evidence)> = by_thread
		.iter()
		.flat_map(|(&thread, seeds)| seeds.iter().cloned().map(move |e| (thread, e)))
		.collect();
	if pending.is_empty() {
		return Ok(BTreeSet::new());
	}
	let mut seen_evidence = BTreeSet::new();
	let mut seen_units = BTreeSet::new();
	let mut task_executions = BTreeMap::<Uuid, LockMode>::new();
	let mut binding_runs = BTreeSet::<Uuid>::new();
	let mut journal_ranges = BTreeSet::<(Uuid, i64, i64)>::new();
	let mut messages = BTreeMap::<Uuid, Uuid>::new();
	let mut human_responses = BTreeMap::<Uuid, Uuid>::new();
	let mut deliverable_messages = BTreeMap::<Uuid, Uuid>::new();
	let mut visits = 0usize;
	let within = |visits: usize| max_visits.is_none_or(|limit| visits <= limit);

	let record_run = |map: &mut BTreeMap<Uuid, LockMode>, id: Uuid, mode: LockMode| {
		map.entry(id)
			.and_modify(|existing| {
				if mode == LockMode::Share {
					*existing = LockMode::Share;
				}
			})
			.or_insert(mode);
	};

	while !pending.is_empty() && within(visits) {
		let mut unit_batch = BTreeMap::<Uuid, Uuid>::new();
		while unit_batch.len() < UNITS_PER_QUERY
			&& let Some((thread, source)) = pending.pop_front()
		{
			visits = visits.saturating_add(1);
			if !within(visits) {
				break;
			}
			if !seen_evidence.insert((thread, source.clone())) {
				continue;
			}
			match source {
				Evidence::JournalRange {
					run_id,
					from_seq,
					through_seq,
				} => {
					binding_runs.insert(run_id);
					if reader != Some(run_id) {
						record_run(&mut task_executions, run_id, LockMode::KeyShare);
					}
					if let (Ok(from), Ok(through)) =
						(i64::try_from(from_seq), i64::try_from(through_seq))
						&& through_seq
							.checked_sub(from_seq)
							.and_then(|n| n.checked_add(1))
							.is_some_and(|n| n <= 10_000)
					{
						journal_ranges.insert((run_id, from, through));
					}
				}
				Evidence::Run { id, .. } => {
					binding_runs.insert(id);
					record_run(&mut task_executions, id, LockMode::Share);
				}
				Evidence::Message { id, .. } => {
					messages.insert(id, thread);
				}
				Evidence::Deliverable { id, .. } => {
					messages.insert(id, thread);
					deliverable_messages.insert(id, thread);
				}
				Evidence::HumanResponse { id, .. } => {
					human_responses.insert(id, thread);
				}
				Evidence::Unit { bank, id, .. } => {
					if bank.thread == thread && seen_units.insert(id) {
						unit_batch.insert(id, thread);
					}
				}
				Evidence::Publication { .. }
				| Evidence::ExternalCall { .. }
				| Evidence::DriveFile { .. } => {}
			}
		}
		if !unit_batch.is_empty() {
			let rows = native::query(
				&Query::select()
					.columns(["id", "evidence"].map(Alias::new))
					.from(Alias::new("memory_units"))
					.and_where(Expr::col("id").is_in(unit_batch.keys().copied().map(Expr::value)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(&mut **lease.tx())
			.await?;
			for row in rows {
				let id: Uuid = row.try_get("id")?;
				if let Some(&thread) = unit_batch.get(&id) {
					for ev in row.try_get::<Vec<Evidence>>("evidence")? {
						pending.push_back((thread, ev));
					}
				}
			}
		}
	}

	if !deliverable_messages.is_empty() {
		let rows = native::query(
			&Query::select()
				.columns(["id", "thread_id", "run_id"].map(Alias::new))
				.from(Alias::new("messages"))
				.and_where(
					Expr::col("id").is_in(deliverable_messages.keys().copied().map(Expr::value)),
				)
				.and_where(Expr::col("run_id").is_not_null())
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **lease.tx())
		.await?;
		for row in rows {
			let id: Uuid = row.try_get("id")?;
			let thread_id: Uuid = row.try_get("thread_id")?;
			if deliverable_messages.get(&id) == Some(&thread_id)
				&& let Some(run_id) = row.try_get::<Option<Uuid>>("run_id")?
			{
				binding_runs.insert(run_id);
				record_run(&mut task_executions, run_id, LockMode::KeyShare);
			}
		}
	}
	if !human_responses.is_empty() {
		let rows = native::query(
			&Query::select()
				.columns(["id", "thread_id", "run_id"].map(Alias::new))
				.from(Alias::new("human_requests"))
				.and_where(Expr::col("id").is_in(human_responses.keys().copied().map(Expr::value)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **lease.tx())
		.await?;
		for row in rows {
			let id: Uuid = row.try_get("id")?;
			let thread_id: Uuid = row.try_get("thread_id")?;
			if human_responses.get(&id) == Some(&thread_id) {
				let run_id: Uuid = row.try_get("run_id")?;
				binding_runs.insert(run_id);
			}
		}
	}

	// Acquire in strict rank order:
	// TaskExecutions (1720) -> RunContextEvents (1910) -> Messages (1950) -> HumanRequests (2010).
	for (run_id, mode) in task_executions {
		let key = LockKey::Uuid(run_id);
		if lock_order::is_held(lease.tx(), LockResource::TaskExecutions, &key, mode) {
			continue;
		}
		let behavior = lock_order::late(
			lease.tx(),
			LockResource::TaskExecutions,
			std::slice::from_ref(&key),
		);
		let mut query = Query::select();
		query
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run_id)));
		let _ = lock_order::query_optional(
			lease.tx().as_mut(),
			LockResource::TaskExecutions,
			vec![key],
			mode,
			behavior,
			query,
			None,
		)
		.await?;
	}
	for (run, from, through) in journal_ranges {
		if lock_order::is_held(
			lease.tx(),
			LockResource::RunContextEvents,
			&LockKey::Range(run, from, through),
			LockMode::Share,
		) {
			continue;
		}
		let direct = Query::select()
			.column(Alias::new("seq"))
			.from(Alias::new(
				crate::apps::execution::repositories::context_journal::EVENTS,
			))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("seq").gte(Expr::value(from)))
			.and_where(Expr::col("seq").lte(Expr::value(through)))
			.order_by(Alias::new("seq"), reinhardt::query::Order::Asc)
			.to_owned();
		let _ = lock_order::gateway_rows(
			lease.tx(),
			direct,
			GatewayLock::JournalRange { run, from, through }.late(),
			None,
		)
		.await?;
	}
	for (id, thread) in messages {
		if lock_order::is_held(
			lease.tx(),
			LockResource::Messages,
			&LockKey::Uuid(id),
			LockMode::Share,
		) {
			continue;
		}
		let mut query = Query::select();
		query
			.column(Alias::new("id"))
			.from(Alias::new("messages"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)));
		let _ = lock_order::queries::gateway_select_optional(
			lease.tx(),
			query,
			GatewayLock::Message { id, thread }.late(),
		)
		.await?;
	}
	for (id, thread) in human_responses {
		if lock_order::is_held(
			lease.tx(),
			LockResource::HumanRequests,
			&LockKey::Uuid(id),
			LockMode::Share,
		) {
			continue;
		}
		let mut query = Query::select();
		query
			.column(Alias::new("id"))
			.from(Alias::new("human_requests"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)));
		let _ = lock_order::queries::gateway_select_optional(
			lease.tx(),
			query,
			GatewayLock::HumanResponse { id, thread }.late(),
		)
		.await?;
	}
	Ok(binding_runs)
}

/// Pre-lock `memory_run_bindings` (2720) and then `memory_participants` (2730)
/// in ascending UUID order. Absent bindings are recorded on `Access` so
/// `Access::memory_resource` does not re-query rank 2720 after higher locks.
pub(crate) async fn prelock_run_bindings(
	lease: &mut Lease<'_>,
	run_ids: &std::collections::BTreeSet<Uuid>,
	extra_participants: &std::collections::BTreeSet<Uuid>,
) -> Result<()> {
	let mut participants = extra_participants.clone();
	for &run_id in run_ids {
		let mut query = Query::select();
		query
			.column(Alias::new("participant_id"))
			.from(Alias::new("memory_run_bindings"))
			.and_where(Expr::col("run_id").eq(Expr::value(run_id)));
		if let Some(row) = lock_order::queries::gateway_select_optional(
			lease.tx(),
			query,
			GatewayLock::RunBinding(run_id).late(),
		)
		.await?
		{
			participants.insert(row.try_get("participant_id")?);
		} else if let Some(access) = lease.access() {
			access.remember_absent_binding(run_id);
		}
	}
	for participant_id in participants {
		let mut query = Query::select();
		query
			.column(Alias::new("id"))
			.from(Alias::new("memory_participants"))
			.and_where(Expr::col("id").eq(Expr::value(participant_id)));
		let _ = lock_order::queries::gateway_select_optional(
			lease.tx(),
			query,
			GatewayLock::Participant(participant_id).late(),
		)
		.await?;
	}
	Ok(())
}

/// Apply the originating Run's visibility even for credentialless workers.
pub(crate) async fn current_for_run(
	lease: &mut Lease<'_>,
	thread: Uuid,
	evidence: &[aidash_domain::memory::Evidence],
	max_visits: usize,
	reader: Option<Uuid>,
) -> Result<()> {
	current_in_reader(lease, thread, evidence, max_visits, &mut 0, reader).await
}

pub(crate) fn current_in<'a>(
	lease: &'a mut Lease<'_>,
	thread: Uuid,
	evidence: &'a [aidash_domain::memory::Evidence],
	max_visits: usize,
	visits: &'a mut usize,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
	current_in_reader(lease, thread, evidence, max_visits, visits, None)
}

pub(crate) fn current_in_reader<'a>(
	lease: &'a mut Lease<'_>,
	thread: Uuid,
	evidence: &'a [aidash_domain::memory::Evidence],
	max_visits: usize,
	visits: &'a mut usize,
	reader: Option<Uuid>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
	sources_in_reader(
		lease,
		thread,
		evidence,
		max_visits,
		visits,
		reader,
		UnitChanges::Refuse,
	)
}

/// How a provenance traversal treats a memory Unit on its way that changed,
/// left its bank or expired.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnitChanges {
	/// The Unit no longer supports what was read: `Conflict`.
	Refuse,
	/// Built-in Memory changes its own Units (#852 decision 8): pass over the
	/// change and keep checking every source behind the Unit, so any `Conflict`
	/// left reports a withdrawn source (revoked or expired Research, a removed
	/// Journal range, message, Run or publication).
	Forgive,
	/// Follow a Built-in Memory fact's sources as a reader of derived content.
	SourcesOnly,
}

pub(super) const TRAVERSAL_BOUND: &str = "memory evidence traversal exceeds its bound";

#[derive(Clone, Copy)]
pub(super) enum RunVisibility {
	Disclosure,
	Dependency,
}

impl RunVisibility {
	pub(super) async fn require(
		self,
		access: Option<&mut Access>,
		run: aidash_domain::RunMetadata,
	) -> Result<()> {
		use aidash_application::ports::authorization::visibility::provenance::ReadProvenanceScope;
		let visible = match (self, access) {
			(Self::Disclosure, None) => true,
			(Self::Dependency, None) => false,
			(Self::Disclosure, Some(access)) => Box::pin(access.run_visible(run)).await?,
			(Self::Dependency, Some(access)) => {
				let base = crate::bootstrap::run_visibility_scope(access)
					.run_dependency_visible(&run)
					.await?;
				base && Box::pin(access.run_reads_visible(run.id)).await?
			}
		};
		if !visible {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
		Ok(())
	}
}

pub(super) async fn drive_file_origin(
	lease: &mut Lease<'_>,
	thread: Uuid,
	file: &aidash_domain::drive::FileEvidence,
) -> Result<crate::apps::drives::repository::MemoryFileOrigin> {
	let access = lease.require_access()?;
	let node = access.thread_node(thread).await?;
	let (origin, _) = crate::apps::drives::repository::memory_file(access, &node, file).await?;
	Ok(origin)
}

/// The existing Run provenance under the reader's authority, without opening
/// the Run's memory bank. The caller checks the source Thread.
pub(super) async fn run_source(lease: &mut Lease<'_>, thread: Uuid, id: Uuid) -> Result<()> {
	let mut query = Query::select();
	query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.and_where(Expr::col("thread_id").eq(Expr::value(thread)));
	let key = LockKey::Uuid(id);
	let behavior = lock_order::late(
		lease.tx(),
		LockResource::TaskExecutions,
		std::slice::from_ref(&key),
	);
	let run: aidash_domain::RunMetadata = lock_order::queries::query_optional_record(
		lease.tx().as_mut(),
		LockResource::TaskExecutions,
		vec![key],
		LockMode::KeyShare,
		behavior,
		query,
	)
	.await?
	.ok_or_else(|| Error::Conflict("memory Run source removed".into()))?;
	RunVisibility::Dependency.require(lease.access(), run).await
}

/// [`current_in_reader`] with a choice of how changed Units count.
pub(crate) fn sources_in_reader<'a>(
	lease: &'a mut Lease<'_>,
	thread: Uuid,
	evidence: &'a [aidash_domain::memory::Evidence],
	max_visits: usize,
	visits: &'a mut usize,
	reader: Option<Uuid>,
	changes: UnitChanges,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
	let forgive = changes == UnitChanges::Forgive;
	let visibility = match changes {
		UnitChanges::SourcesOnly => RunVisibility::Dependency,
		UnitChanges::Refuse | UnitChanges::Forgive => RunVisibility::Disclosure,
	};
	Box::pin(async move {
		use aidash_application::ports::semantic::visibility::SemanticDisclosureScope;
		use aidash_domain::memory::Evidence;
		// One source is one lock. Several are taken in order and in the mode the
		// strictest of them needs, however the caller listed them.
		if evidence.len() > 1 || matches!(evidence, [Evidence::Unit { .. }]) {
			let by_thread = std::collections::BTreeMap::from([(thread, evidence.to_vec())]);
			prelock_evidence_sources_batch(lease, &by_thread, reader, Some(max_visits)).await?;
		}
		let mut pending: std::collections::VecDeque<_> = evidence
			.iter()
			.cloned()
			.map(|e| (e, std::collections::BTreeSet::<(u8, Uuid)>::new()))
			.collect();
		let mut seen = std::collections::BTreeSet::new();
		let mut held: Option<(String, Error)> = None;
		while let Some((source, mut ancestry)) = pending.pop_front() {
			*visits = visits
				.checked_add(1)
				.ok_or_else(|| Error::Invalid("memory evidence traversal overflow".into()))?;
			if *visits > max_visits {
				return Err(Error::Invalid(TRAVERSAL_BOUND.into()));
			}
			if let Evidence::Unit { id, .. } = &source
				&& !ancestry.insert((0, *id))
			{
				return Err(Error::Invalid("cyclic memory support".into()));
			}
			if let Evidence::Run { id, .. } = &source
				&& !ancestry.insert((1, *id))
			{
				return Err(Error::Invalid("cyclic Run memory support".into()));
			}
			if !seen.insert(source.clone()) && !matches!(source, Evidence::Unit { .. }) {
				continue;
			}
			// A silent Node stops one piece of evidence, not the walk: the rest is
			// judged too, so a unit another check refuses is not counted (#770).
			let deliverable = matches!(&source, Evidence::Deliverable { .. });
			let step: Result<()> = async {
				match source {
					Evidence::JournalRange {
						run_id,
						from_seq,
						through_seq,
					} => {
						let reader =
							reader.or_else(|| lease.access().and_then(|access| access.read_run));
						// Only the row's existence matters here, not its other columns: a
						// state change during the check only widens who may read the Run's
						// facts. `FOR KEY SHARE` keeps the row from being removed without
						// blocking the Run's own updates (lease renewal, step saves); `FOR
						// SHARE` queued those behind memory work that was waiting on the Run,
						// and the Run hung (#1121). The reading Run holds its own lease, so
						// its row is not locked at all: its Context Journal fence and its
						// lease renewal run on other connections while this check waits.
						let mut select = Query::select();
						select
							.column(ColumnRef::Asterisk)
							.from(Alias::new("task_executions"))
							.and_where(Expr::col("id").eq(Expr::value(run_id)));
						let run: aidash_domain::RunMetadata = if reader != Some(run_id) {
							let key = LockKey::Uuid(run_id);
							let behavior = lock_order::late(
								lease.tx(),
								LockResource::TaskExecutions,
								std::slice::from_ref(&key),
							);
							lock_order::queries::query_optional_record(
								lease.tx().as_mut(),
								LockResource::TaskExecutions,
								vec![key],
								LockMode::KeyShare,
								behavior,
								select,
							)
							.await?
						} else {
							crate::database::query_as(&select.to_string(PostgresQueryBuilder))
								.fetch_optional(&mut **lease.tx())
								.await?
						}
						.ok_or_else(|| Error::Conflict("memory Journal Run removed".into()))?;
						if run.thread_id != thread {
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::WrongScope,
							));
						}
						// An active Run's facts are available to that Run only. At a
						// terminal state the same evidence becomes cross-Run memory.
						let terminal = matches!(
							run.phase,
							aidash_domain::RunPhase::Completed
								| aidash_domain::RunPhase::Failed
								| aidash_domain::RunPhase::Cancelled
						);
						visibility.require(lease.access(), run).await?;
						if !run_memory_visible(reader, run_id, terminal) {
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::NotVisible,
							));
						}
						let from = i64::try_from(from_seq).map_err(|_| {
							Error::Invalid("Journal range exceeds storage bounds".into())
						})?;
						let through = i64::try_from(through_seq).map_err(|_| {
							Error::Invalid("Journal range exceeds storage bounds".into())
						})?;
						let count = through_seq
							.checked_sub(from_seq)
							.and_then(|n| n.checked_add(1))
							.filter(|n| *n <= 10_000)
							.ok_or_else(|| {
								Error::Invalid("Journal range exceeds evidence limit".into())
							})?;
						let direct = Query::select()
							.columns(["seq", "event", "digest"].map(Alias::new))
							.from(Alias::new(
								crate::apps::execution::repositories::context_journal::EVENTS,
							))
							.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
							.and_where(Expr::col("seq").gte(Expr::value(from)))
							.and_where(Expr::col("seq").lte(Expr::value(through)))
							.order_by(Alias::new("seq"), reinhardt::query::Order::Asc)
							.to_owned();
						let rows = lock_order::gateway_rows(
							lease.tx(),
							direct,
							GatewayLock::JournalRange {
								run: run_id,
								from,
								through,
							}
							.late(),
							None,
						)
						.await?;
						if rows.len() as u64 != count {
							// Check retained proof (2850) only after the journal range
							// lock (1910), never before it.
							let retained =
								super::journal_proofs::load(lease, run_id, from_seq, through_seq)
									.await?;
							retained.ok_or_else(|| {
								Error::Conflict(
									"memory Journal range removed before provenance was recorded"
										.into(),
								)
							})?;
							return Ok(());
						}
						for (offset, row) in rows.iter().enumerate() {
							let seq: i64 = row.try_get("seq")?;
							let event: serde_json::Value = row.try_get("event")?;
							let digest: String = row.try_get("digest")?;
							if seq != from + offset as i64
								|| aidash_domain::registry::rules::digest(&event) != digest
							{
								return Err(Error::Conflict("memory Journal range changed".into()));
							}
						}
					}
					Evidence::Publication { id, revision } => {
						Box::pin(super::publications::check(
							lease, thread, id, revision, max_visits, visits, reader,
						))
						.await?;
					}
					Evidence::Unit { bank, id, revision } => {
						if bank.thread != thread {
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::WrongScope,
							));
						}
						let Some(unit) = load(lease, id, false).await? else {
							if forgive {
								return Ok(());
							}
							return Err(Error::Conflict(SUPPORT_REMOVED.into()));
						};
						if unit.bank != bank {
							if forgive {
								return Ok(());
							}
							return Err(Error::Conflict(SUPPORT_CHANGED.into()));
						}
						// A forgiven Unit's current sources stand in for those of the
						// revision that was read: older revisions are not kept. A stale
						// Unit lost a purged source (purge dependencies), which is a
						// withdrawal even for Built-in Memory.
						if unit.stale
							|| (!forgive && (unit.revision != revision || !unit.visible()))
						{
							return Err(Error::Conflict(SUPPORT_CHANGED.into()));
						}
						authorize(lease, &bank, "memory.read").await?;
						match unexpired(lease, &unit).await {
							Err(Error::Conflict(message)) if forgive && message == UNIT_EXPIRED => {
							}
							result => {
								result?;
							}
						}
						pending.extend(
							unit.content
								.evidence
								.into_iter()
								.map(|e| (e, ancestry.clone())),
						);
					}
					Evidence::Message {
						id,
						revision,
						digest,
					}
					| Evidence::Deliverable {
						id,
						revision,
						digest,
					} => {
						let mut disclosure = super::disclosure::Disclosure { lease };
						if disclosure.scoped() {
							let thread_resource = disclosure.thread_resource(thread).await?;
							if !disclosure.decide(&thread_resource, "thread.read").await? {
								return Err(Error::ForbiddenBecause(
									aidash_domain::ForbiddenReason::ThreadVisibilityDenied,
								));
							}
						}
						let message = disclosure.message(id, thread).await?.ok_or_else(|| {
							Error::Conflict("memory message source removed".into())
						})?;
						if disclosure.scoped() && !disclosure.message_visible(&message).await? {
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::NotVisible,
							));
						}
						// Message bodies are immutable version 1; Run input sequence is tracked separately.
						let text = if deliverable {
							Box::pin(super::learning::require_deliverable_source(
								lease, &message, visibility,
							))
							.await?;
							super::learning::deliverable_text(&message)?
						} else {
							message.content
						};
						if revision != 1
							|| aidash_domain::semantic::indexing::content_digest(&text) != digest
						{
							return Err(Error::Conflict("memory message source changed".into()));
						}
					}
					Evidence::HumanResponse {
						id,
						run_id,
						revision,
						digest,
					} => {
						let (record, text) = Box::pin(super::learning::human_response(
							lease, thread, id, visibility,
						))
						.await?;
						if record.run_id != run_id
							|| revision != 1 || aidash_domain::semantic::indexing::content_digest(
							&text,
						) != digest
						{
							return Err(Error::Conflict("memory response source changed".into()));
						}
					}
					ref proof @ Evidence::ExternalCall { ref key, .. } => {
						let (current, _) = Box::pin(super::external_memory::source(
							lease, thread, key, visibility,
						))
						.await?;
						if &current != proof {
							return Err(Error::Conflict("memory external source changed".into()));
						}
					}
					Evidence::DriveFile { file } => {
						Box::pin(drive_file_origin(lease, thread, &file)).await?;
					}
					Evidence::Run {
						id,
						revision,
						digest,
					} => {
						let mut run_query = Query::select();
						run_query
							.column(ColumnRef::Asterisk)
							.from(Alias::new("task_executions"))
							.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)));
						let key = LockKey::Uuid(id);
						let behavior = lock_order::late(
							lease.tx(),
							LockResource::TaskExecutions,
							std::slice::from_ref(&key),
						);
						let row = lock_order::query_optional(
							lease.tx().as_mut(),
							LockResource::TaskExecutions,
							vec![key],
							LockMode::Share,
							behavior,
							run_query,
							None,
						)
						.await?
						.ok_or_else(|| Error::Conflict("memory Run evidence removed".into()))?;
						if row.try_get::<Uuid>("thread_id")? != thread
							|| row.try_get::<i64>("revision")? != revision
							|| row.try_get::<String>("phase")? != "COMPLETED"
						{
							return Err(Error::Conflict(
								"memory Run evidence is incomplete or changed".into(),
							));
						}
						let run: aidash_domain::Run = crate::database::query_as(
							&Query::select()
								.column(ColumnRef::Asterisk)
								.from(Alias::new("task_executions"))
								.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
								.to_string(PostgresQueryBuilder),
						)
						.fetch_one(&mut **lease.tx())
						.await?;
						// A Run that waited or ended without its goal is not clean evidence.
						if !clean_evidence(&run.causes) {
							return Err(Error::Conflict(
								"memory Run evidence has a failed outcome".into(),
							));
						}
						if super::external_memory::RunSources::load(lease, &run)
							.await?
							.has_external_invocation
						{
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::PolicyDenied,
							));
						}
						if changes != UnitChanges::SourcesOnly {
							// A Run can carry an admitted unit into extracted candidates or
							// later memory. Preserve this exact dependency for Deployment Administrator
							// maintenance as well as subject disclosure, within the same
							// traversal budget and ancestry (no recursive budget reset).
							let direct = Query::select()
								.columns(
									["unit_id", "revision", "source_references"].map(Alias::new),
								)
								.from(Alias::new("memory_run_reads"))
								.and_where(Expr::col("run_id").eq(Expr::value(id)))
								.limit(max_visits as u64 + 1)
								.to_owned();
							let reads = lock_order::gateway_rows(
								lease.tx(),
								direct,
								GatewayLock::RunReads {
									run: id,
									limit: max_visits as i64 + 1,
								}
								.late(),
								None,
							)
							.await?;
							if reads.len() > max_visits {
								return Err(Error::Invalid(
									"Run memory support exceeds its bound".into(),
								));
							}
							if !reads.is_empty() {
								let binding = super::bindings::load(lease.tx(), &run.metadata())
									.await?
									.ok_or(Error::ForbiddenBecause(
										aidash_domain::ForbiddenReason::NotGranted,
									))?;
								authorize(lease, &binding.bank, "memory.read").await?;
							}
							for read in reads {
								if forgive
									&& let Some(snapshot) = read.try_get::<Option<
										super::memory_reads::ReadSources,
									>>("source_references")?
								{
									if snapshot.bank.thread != thread {
										return Err(Error::ForbiddenBecause(
											aidash_domain::ForbiddenReason::WrongScope,
										));
									}
									authorize(lease, &snapshot.bank, "memory.read").await?;
									pending.extend(
										snapshot
											.evidence
											.into_iter()
											.map(|source| (source, ancestry.clone())),
									);
									continue;
								}
								let unit = require(lease, read.try_get("unit_id")?, false).await?;
								pending.push_back((
									Evidence::Unit {
										bank: unit.bank,
										id: unit.id,
										revision: read.try_get("revision")?,
									},
									ancestry.clone(),
								));
							}
						}
						let direct = Query::select()
							.column(Alias::new("status"))
							.from(Alias::new("invocations"))
							.and_where(Expr::col("run_id").eq(Expr::value(id)))
							.limit(max_visits as u64 + 1)
							.to_owned();
						let effects = lock_order::gateway_rows(
							lease.tx(),
							direct,
							GatewayLock::InvocationStatuses {
								run: id,
								limit: max_visits as i64 + 1,
							}
							.late(),
							Some("status"),
						)
						.await?;
						// A finished call whose outcome is unknown is still an uncertain
						// effect. The lock above holds these rows.
						let unknown: Option<String> = native::query_scalar(
							// orm-query-exception: `result_uncertain` is a JSONB condition
							&Query::select()
								.column(Alias::new("status"))
								.from(Alias::new("invocations"))
								.and_where(Expr::col("run_id").eq(Expr::value(id)))
								.and_where(result_uncertain())
								.limit(1)
								.to_string(PostgresQueryBuilder),
						)
						.scalar_optional(&mut *lease.tx())
						.await?;
						let over_limit = effects.len() > max_visits;
						if over_limit && changes == UnitChanges::SourcesOnly {
							return Err(Error::Invalid(TRAVERSAL_BOUND.into()));
						}
						if over_limit
							|| unknown.is_some() || effects.iter().any(|effect| {
							effect
								.try_get::<String>("status")
								.map_or(true, |state| state != "COMPLETED")
						}) {
							return Err(Error::Conflict(
								"memory Run evidence contains incomplete or uncertain effects"
									.into(),
							));
						}
						visibility.require(lease.access(), run.metadata()).await?;
						if !run_digest_matches(&run, &digest)? {
							return Err(Error::Conflict(
								"memory Run evidence digest changed".into(),
							));
						}
					}
				}
				Ok(())
			}
			.await;
			match step {
				Ok(()) => {}
				Err(error @ Error::ForbiddenBecause(_)) => match lease.take_row_silence() {
					Some(node) => {
						held.get_or_insert((node, error));
					}
					None => return Err(error),
				},
				Err(error) => return Err(error),
			}
		}
		if let Some((node, error)) = held {
			lease.set_row_silence(Some(node));
			return Err(error);
		}
		Ok(())
	})
}

#[cfg(test)]
mod run_scope_tests {
	use super::*;
	#[test]
	fn facts_become_visible_to_other_runs_only_at_terminal_state() {
		let owner = Uuid::now_v7();
		let other = Uuid::now_v7();
		assert!(run_memory_visible(Some(owner), owner, false));
		assert!(!run_memory_visible(Some(other), owner, false));
		assert!(run_memory_visible(Some(other), owner, true));
	}
}
