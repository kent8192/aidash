//! Native memory authority and provenance checks borrow the caller's authority transaction.
use super::access::Lease;
use crate::{Error, Result, authorization::access::Access, database::native};
use aidash_domain::memory::Bank;
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait as _, LockType, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _,
};
use serde_json::json;
use uuid::Uuid;

fn run_memory_visible(reader: Option<Uuid>, run: Uuid, terminal: bool) -> bool {
	terminal || reader.is_none_or(|reader| reader == run)
}

pub(crate) async fn authorize(lease: &mut Lease<'_>, bank: &Bank, action: &str) -> Result<()> {
	bank.validate()?;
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
			let row = native::query(
				&crate::database::gateway_locks::select(
					&mut access.tx,
					Query::select()
						.column(ColumnRef::Asterisk)
						.from(Alias::new("memory_participants"))
						.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
						.to_owned(),
					LockType::Share,
					"public.aidash_lock_participant(?)",
					vec![Expr::value(id).into()],
				)
				.await?
				.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **access.tx)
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
			let row = native::query(
				&crate::database::gateway_locks::select(
					lease.tx(),
					Query::select()
						.column(ColumnRef::Asterisk)
						.from(Alias::new("memory_participants"))
						.and_where(Expr::col("id").eq(Expr::value(id)))
						.to_owned(),
					LockType::Share,
					"public.aidash_lock_participant(?)",
					vec![Expr::value(id).into()],
				)
				.await?
				.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **lease.tx())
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

pub(crate) const TRAVERSAL_BOUND: &str = "memory evidence traversal exceeds its bound";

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
	let access = lease.access().ok_or(Error::Forbidden)?;
	let node = access.thread_node(thread).await?;
	let (origin, _) = crate::apps::drives::repository::memory_file(access, &node, file).await?;
	Ok(origin)
}

/// The existing Run provenance under the reader's authority, without opening
/// the Run's memory bank. The caller checks the source Thread.
pub(super) async fn run_source(lease: &mut Lease<'_>, thread: Uuid, id: Uuid) -> Result<()> {
	let run: aidash_domain::RunMetadata = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.lock(LockType::KeyShare)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **lease.tx())
	.await?
	.ok_or_else(|| Error::Conflict("memory Run source removed".into()))?;
	RunVisibility::Dependency.require(lease.access(), run).await
}

pub(crate) async fn current(
	lease: &mut Lease<'_>,
	thread: Uuid,
	evidence: &[aidash_domain::memory::Evidence],
	max_visits: usize,
) -> Result<()> {
	sources_in_reader(
		lease,
		thread,
		evidence,
		max_visits,
		&mut 0,
		None,
		UnitChanges::Refuse,
	)
	.await
}

pub(crate) async fn current_for_run(
	lease: &mut Lease<'_>,
	thread: Uuid,
	evidence: &[aidash_domain::memory::Evidence],
	max_visits: usize,
	reader: Option<Uuid>,
) -> Result<()> {
	sources_in_reader(
		lease,
		thread,
		evidence,
		max_visits,
		&mut 0,
		reader,
		UnitChanges::Refuse,
	)
	.await
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnitChanges {
	Refuse,
	SourcesOnly,
}

/// [`current_for_run`] with a choice of how provenance visibility is checked.
pub(crate) fn sources_in_reader<'a>(
	lease: &'a mut Lease<'_>,
	thread: Uuid,
	evidence: &'a [aidash_domain::memory::Evidence],
	max_visits: usize,
	visits: &'a mut usize,
	reader: Option<Uuid>,
	changes: UnitChanges,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
	let visibility = match changes {
		UnitChanges::SourcesOnly => RunVisibility::Dependency,
		UnitChanges::Refuse => RunVisibility::Disclosure,
	};
	Box::pin(async move {
		use aidash_application::ports::semantic::visibility::SemanticDisclosureScope;
		use aidash_domain::memory::Evidence;
		let mut pending: std::collections::VecDeque<_> = evidence
			.iter()
			.cloned()
			.map(|e| (e, std::collections::BTreeSet::<(u8, Uuid)>::new()))
			.collect();
		let mut seen = std::collections::BTreeSet::new();
		let mut held: Option<String> = None;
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
						if reader != Some(run_id) {
							select.lock(LockType::KeyShare);
						}
						// Metadata only: a Run stored by an older build may not decode
						// into the current `Run` context, and one unreadable provenance
						// row must not make every recall unavailable. The check needs
						// the Thread, the visibility and the phase, not the context.
						let run: aidash_domain::RunMetadata =
							crate::database::query_as(&select.to_string(PostgresQueryBuilder))
								.fetch_optional(&mut **lease.tx())
								.await?
								.ok_or_else(|| {
									Error::Conflict("memory Journal Run removed".into())
								})?;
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
						let retained =
							super::journal_proofs::load(lease, run_id, from_seq, through_seq)
								.await?;
						let sql = if crate::database::gateway_locks::deployment(lease.tx()) {
							Query::select()
								.columns(["seq", "event", "digest"].map(Alias::new))
								.from(Alias::new(
									crate::apps::execution::repositories::context_journal::EVENTS,
								))
								.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
								.and_where(Expr::col("seq").gte(Expr::value(from)))
								.and_where(Expr::col("seq").lte(Expr::value(through)))
								.order_by(Alias::new("seq"), reinhardt::query::Order::Asc)
								.lock(LockType::Share)
								.to_string(PostgresQueryBuilder)
						} else {
							crate::database::gateway_locks::locked_rows(
								"public.aidash_lock_journal_range(?, ?, ?)",
								vec![
									Expr::value(run_id).into(),
									Expr::value(from).into(),
									Expr::value(through).into(),
								],
								None,
							)
						};
						let rows = native::query(&sql).fetch_all(&mut **lease.tx()).await?;
						if rows.len() as u64 != count {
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
					Evidence::Publication { .. } | Evidence::Unit { .. } => {
						return Err(Error::Conflict(
							"legacy Hindsight memory evidence is retired".into(),
						));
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
						let row = native::query(
							&Query::select()
								.column(ColumnRef::Asterisk)
								.from(Alias::new("task_executions"))
								.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
								.lock(LockType::Share)
								.to_string(PostgresQueryBuilder),
						)
						.fetch_optional(&mut **lease.tx())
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
						if run.error.is_some() {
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
						let sql = if crate::database::gateway_locks::deployment(lease.tx()) {
							Query::select()
								.column(Alias::new("status"))
								.from(Alias::new("invocations"))
								.and_where(Expr::col("run_id").eq(Expr::value(id)))
								.limit(max_visits as u64 + 1)
								.lock(LockType::Share)
								.to_string(PostgresQueryBuilder)
						} else {
							crate::database::gateway_locks::locked_rows(
								"public.aidash_lock_invocation_statuses(?, ?)",
								vec![
									Expr::value(id).into(),
									Expr::value(max_visits as i64 + 1).into(),
								],
								Some("status"),
							)
						};
						let effects = native::query(&sql).fetch_all(&mut **lease.tx()).await?;
						let over_limit = effects.len() > max_visits;
						if over_limit && changes == UnitChanges::SourcesOnly {
							return Err(Error::Invalid(TRAVERSAL_BOUND.into()));
						}
						if over_limit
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
						if aidash_domain::semantic::indexing::content_digest(
							&serde_json::to_string(&run)?,
						) != digest
						{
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
				Err(Error::Forbidden) => match lease.take_row_silence() {
					Some(node) => {
						held.get_or_insert(node);
					}
					None => return Err(Error::Forbidden),
				},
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
