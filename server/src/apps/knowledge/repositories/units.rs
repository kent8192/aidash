//! Native memory unit projections borrow the caller's authority transaction.
use super::access::Lease;
use crate::apps::{execution::models::HumanRequest, workspaces::models::Message};
use crate::database::lock_order::{self, GatewayLock, LockKey, LockMode, LockResource};
use crate::{Error, Result, authorization::access::Access, database::native};
use aidash_domain::memory::Bank;
use reinhardt::{
	core::exception::Error as FrameworkError,
	db::orm::Model as _,
	query::{
		Alias, ColumnRef, Expr, ExprTrait as _, PostgresQueryBuilder, Query,
		QueryStatementBuilder as _,
	},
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

pub(crate) async fn authorize(lease: &mut Lease<'_>, bank: &Bank, action: &str) -> Result<()> {
	bank.validate()?;
	// Lock `memory_banks` (2660) before `memory_participants` (2730) so callers
	// that authorize and then write to the bank never invert.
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
		if bank.participant.is_none() && action == "memory.read" {
			// This Thread stores the Node's shared bank. The source checks
			// still require Thread visibility for any fact learned from it.
			let home = aidash_domain::nodes::NodeAddress::parse(&bank.home)?;
			if home.deployment.as_str() != access.node_id
				|| bank.tenant != access.identity.tenant
				|| home.node != access.thread_node(bank.thread).await?
			{
				return Err(Error::Forbidden);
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
			.ok_or(Error::Forbidden)?;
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
			return Err(Error::Forbidden);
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
			.ok_or(Error::Forbidden)?;
			if row.try_get::<bool>("deleted")?
				|| row.try_get::<String>("home")? != bank.home
				|| row.try_get::<String>("tenant")? != bank.tenant
				|| row.try_get::<Uuid>("thread_id")? != bank.thread
			{
				return Err(Error::Forbidden);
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
			.ok_or(Error::Forbidden)?;
			if row.try_get::<bool>("deleted")?
				|| row.try_get::<String>("home")? != bank.home
				|| row.try_get::<String>("tenant")? != bank.tenant
				|| row.try_get::<Uuid>("thread_id")? != bank.thread
			{
				return Err(Error::Forbidden);
			}
		}
		Ok(())
	}
}

/// Take the locks of several evidence sources in one rank-ascending sweep, each
/// once and in its strongest needed mode, so that [`current`] never inverts the
/// canonical lock order, however the caller listed them. Sources that a caller
/// only learns after a higher lock are taken without waiting
/// ([`lock_order::late`]).
/// Returns all Run IDs discovered so callers can also pre-lock
/// `memory_run_bindings` (2720) -> `memory_participants` (2730).
pub(crate) async fn prelock_evidence_sources(
	lease: &mut Lease<'_>,
	thread: Uuid,
	evidence: &[aidash_domain::memory::Evidence],
) -> Result<std::collections::BTreeSet<Uuid>> {
	use aidash_domain::memory::Evidence;
	use std::collections::{BTreeMap, BTreeSet};

	let reader = lease.access().and_then(|access| access.read_run);
	let mut task_executions = BTreeMap::<Uuid, LockMode>::new();
	let mut binding_runs = BTreeSet::<Uuid>::new();
	let mut journal_ranges = BTreeSet::<(Uuid, i64, i64)>::new();
	let mut messages = BTreeSet::<Uuid>::new();
	let mut human_responses = BTreeSet::<Uuid>::new();
	let mut deliverable_messages = BTreeSet::<Uuid>::new();

	let record_run = |map: &mut BTreeMap<Uuid, LockMode>, id: Uuid, mode: LockMode| {
		map.entry(id)
			.and_modify(|existing| {
				if mode == LockMode::Share {
					*existing = LockMode::Share;
				}
			})
			.or_insert(mode);
	};

	for source in evidence {
		match source {
			Evidence::JournalRange {
				run_id,
				from_seq,
				through_seq,
			} => {
				binding_runs.insert(*run_id);
				if reader != Some(*run_id) {
					record_run(&mut task_executions, *run_id, LockMode::KeyShare);
				}
				if let (Ok(from), Ok(through)) =
					(i64::try_from(*from_seq), i64::try_from(*through_seq))
					&& through_seq
						.checked_sub(*from_seq)
						.and_then(|n| n.checked_add(1))
						.is_some_and(|n| n <= 10_000)
				{
					journal_ranges.insert((*run_id, from, through));
				}
			}
			Evidence::Run { id, .. } => {
				binding_runs.insert(*id);
				record_run(&mut task_executions, *id, LockMode::Share);
			}
			Evidence::Message { id, .. } => {
				messages.insert(*id);
			}
			Evidence::Deliverable { id, .. } => {
				messages.insert(*id);
				deliverable_messages.insert(*id);
			}
			Evidence::HumanResponse { id, .. } => {
				human_responses.insert(*id);
			}
			Evidence::Unit { .. }
			| Evidence::Publication { .. }
			| Evidence::ExternalCall { .. }
			| Evidence::DriveFile { .. } => {}
		}
	}

	if !deliverable_messages.is_empty() {
		let rows = Message::objects()
			.filter(Message::field_thread_id().eq(thread))
			.filter(Message::field_id().is_in(deliverable_messages))
			.all_with_executor(&mut **lease.tx())
			.await
			.map_err(FrameworkError::from)?;
		for run_id in rows.into_iter().filter_map(|row| row.run_id) {
			binding_runs.insert(run_id);
			record_run(&mut task_executions, run_id, LockMode::KeyShare);
		}
	}
	if !human_responses.is_empty() {
		let rows = HumanRequest::objects()
			.filter(HumanRequest::field_thread_id().eq(thread))
			.filter(HumanRequest::field_id().is_in(human_responses.iter().copied()))
			.all_with_executor(&mut **lease.tx())
			.await
			.map_err(FrameworkError::from)?;
		binding_runs.extend(rows.into_iter().map(|row| row.run_id));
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
	for id in messages {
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
	for id in human_responses {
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
			return Err(Error::Forbidden);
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

/// Check that every source still exists, is unchanged and may be disclosed. More
/// than `max_visits` sources fail closed rather than being checked in part.
pub(crate) fn current<'a>(
	lease: &'a mut Lease<'_>,
	thread: Uuid,
	evidence: &'a [aidash_domain::memory::Evidence],
	max_visits: usize,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
	let visibility = RunVisibility::Disclosure;
	Box::pin(async move {
		use aidash_application::ports::semantic::visibility::SemanticDisclosureScope;
		use aidash_domain::memory::Evidence;
		// One source is one lock. Several are taken in order and in the mode the
		// strictest of them needs, however the caller listed them.
		if evidence.len() > max_visits {
			return Err(Error::Invalid("memory evidence exceeds its bound".into()));
		}
		if evidence.len() > 1 {
			prelock_evidence_sources(lease, thread, evidence).await?;
		}
		let reader = lease.access().and_then(|access| access.read_run);
		let sources: std::collections::BTreeSet<_> = evidence.iter().cloned().collect();
		let mut held: Option<String> = None;
		for source in sources {
			// A silent Node stops one piece of evidence, not the walk: the rest is
			// judged too, so a source another check refuses is not counted (#770).
			let deliverable = matches!(&source, Evidence::Deliverable { .. });
			let step: Result<()> = async {
				match source {
					Evidence::JournalRange {
						run_id,
						from_seq,
						through_seq,
					} => {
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
							return Err(Error::Forbidden);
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
							return Err(Error::Forbidden);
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
					// The Unit store these name is retired (ADR 0242).
					Evidence::Publication { .. } | Evidence::Unit { .. } => {
						return Err(Error::Conflict("memory source removed".into()));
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
								return Err(Error::Forbidden);
							}
						}
						let message = disclosure.message(id, thread).await?.ok_or_else(|| {
							Error::Conflict("memory message source removed".into())
						})?;
						if disclosure.scoped() && !disclosure.message_visible(&message).await? {
							return Err(Error::Forbidden);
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
							return Err(Error::Forbidden);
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
						if effects.len() > max_visits
							|| effects.iter().any(|effect| {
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
				Err(error @ (Error::Forbidden | Error::ForbiddenBecause(_))) => {
					match lease.take_row_silence() {
						Some(node) => {
							held.get_or_insert(node);
						}
						None => return Err(error),
					}
				}
				Err(error) => return Err(error),
			}
		}
		if let Some(node) = held {
			lease.set_row_silence(Some(node));
			return Err(Error::Forbidden);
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
