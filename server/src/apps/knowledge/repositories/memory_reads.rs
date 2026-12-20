//! Canonical source revisions are independent of disposable search generations.
use super::{access::Lease, bindings, units};
use crate::{Error, Result, database::native};
use aidash_application::{
	authorization::visibility::provenance::ReadBlock,
	ports::authorization::visibility::provenance::MemoryCause,
};
use aidash_domain::{
	RunMetadata,
	memory::{Bank, Evidence, SourceFilter, Unit, UserRole},
	semantic::Failure,
};
use reinhardt::query::{
	Alias, ColumnRef, Condition, Expr, ExprTrait, LockType, OnConflict, Order,
	PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

/// The exact non-Unit source references survive changes to the selected revision.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ReadSources {
	pub(super) bank: Bank,
	pub(super) evidence: Vec<Evidence>,
	/// Old flattened snapshots did not record unsourced supporting Units.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	unsourced_support: Option<bool>,
}

async fn source_references(lease: &mut Lease<'_>, unit: &Unit, cap: usize) -> Result<ReadSources> {
	let mut pending = unit.content.evidence.clone();
	let mut seen = std::collections::BTreeSet::new();
	let mut evidence = Vec::new();
	let mut unsourced_support = false;
	while let Some(source) = pending.pop() {
		if !seen.insert(source.clone()) {
			continue;
		}
		if seen.len() > cap {
			return Err(Error::Conflict(
				"Run memory read journal exceeds its provenance bound".into(),
			));
		}
		if let Evidence::Unit { id, revision, .. } = source {
			let source = units::load(lease, id, false)
				.await?
				.ok_or(Error::Forbidden(
					aidash_domain::settlement::ForbiddenReason::Unspecified,
				))?;
			if source.revision != revision {
				return Err(Error::Conflict("memory support revision changed".into()));
			}
			unsourced_support |= source.content.evidence.is_empty();
			pending.extend(source.content.evidence);
		} else {
			evidence.push(source);
		}
	}
	Ok(ReadSources {
		bank: unit.bank.clone(),
		evidence,
		unsourced_support: Some(unsourced_support),
	})
}

/// A bare name remains ambiguous. Only an explicit Handle matching a known
/// Tenant person establishes the Mentioned relation.
fn mentions(text: &str, subject: &str) -> bool {
	text.split(|ch: char| ch.is_whitespace() || "()[]{}<>,;!?、。！？".contains(ch))
		.any(|part| {
			part.strip_prefix('@').is_some_and(|handle| {
				handle == subject || handle.strip_suffix('.').is_some_and(|name| name == subject)
			})
		})
}

enum RunAssociation<'a> {
	Correction,
	Exact(Uuid),
	Requester(&'a str),
}

async fn has_associated_run(
	lease: &mut Lease<'_>,
	thread: Uuid,
	message: Uuid,
	cap: usize,
	association: RunAssociation<'_>,
) -> Result<bool> {
	let mut inputs = Query::select();
	inputs
		.column(Alias::new("run_id"))
		.from(Alias::new("run_inputs"))
		.and_where(Expr::col("message_id").eq(Expr::value(message)));
	match association {
		RunAssociation::Correction => {
			use aidash_domain::run_input::{CHANNEL_MESSAGE_PREFIX, THREAD_CONTINUATION_PREFIX};
			inputs
				.and_where(Expr::col("reference_only").eq(false))
				.and_where(
					Expr::col("idempotency_key").not_like(format!("{CHANNEL_MESSAGE_PREFIX}%")),
				)
				.and_where(
					Expr::col("idempotency_key").not_like(format!("{THREAD_CONTINUATION_PREFIX}%")),
				);
		}
		RunAssociation::Exact(run) => {
			inputs.and_where(Expr::col("run_id").eq(Expr::value(run)));
		}
		RunAssociation::Requester(user) => {
			inputs.and_where(
				Expr::col("run_id").in_subquery(
					Query::select()
						.column(Alias::new("run_id"))
						.from(Alias::new("authorization_execution"))
						.and_where(Expr::col("root_subject").eq(user))
						.to_owned(),
				),
			);
		}
	}
	let runs: Vec<RunMetadata> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(Expr::col("id").in_subquery(inputs))
			.limit(cap.saturating_add(1) as u64)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **lease.tx())
	.await?;
	if runs.len() > cap {
		return Err(Error::Conflict(
			"memory Run associations exceed their bound".into(),
		));
	}
	let access = lease.access().ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	for metadata in runs {
		if Box::pin(access.run_visible(metadata)).await? {
			return Ok(true);
		}
	}
	Ok(false)
}

pub(super) async fn is_correction(
	lease: &mut Lease<'_>,
	thread: Uuid,
	message: Uuid,
	cap: usize,
) -> Result<bool> {
	has_associated_run(lease, thread, message, cap, RunAssociation::Correction).await
}

/// Rank corrections only after source and bank admission, including for a
/// derived Unit whose support is an authorized human correction.
pub(crate) async fn is_corrected(lease: &mut Lease<'_>, unit: &Unit, cap: usize) -> Result<bool> {
	if lease.access().is_none() {
		return Ok(false);
	}
	let sources = source_references(lease, unit, cap).await?;
	for source in sources.evidence {
		if let Evidence::Message { id, .. } = source
			&& is_correction(lease, unit.bank.thread, id, cap).await?
		{
			return Ok(true);
		}
	}
	Ok(false)
}

/// Report a missing original only after the Unit has passed its retained
/// provenance and current authority checks. This is delivery metadata.
#[derive(Debug, serde::Serialize)]
pub(crate) struct ExpiredCitation {
	pub unit: Uuid,
	pub source: Evidence,
}

pub(crate) async fn expired_citations(
	lease: &mut Lease<'_>,
	unit: &Unit,
	cap: usize,
) -> Result<Vec<ExpiredCitation>> {
	use reinhardt::query::Func;
	let sources = source_references(lease, unit, cap).await?;
	let mut expired = Vec::new();
	for source in sources.evidence {
		let Evidence::JournalRange {
			run_id,
			from_seq,
			through_seq,
		} = source
		else {
			continue;
		};
		let count: i64 = native::query_scalar(
			&Query::select()
				.expr(Func::count(Expr::col(ColumnRef::Asterisk).into()))
				.from(Alias::new(
					crate::apps::execution::repositories::context_journal::EVENTS,
				))
				.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
				.and_where(Expr::col("seq").gte(from_seq as i64))
				.and_where(Expr::col("seq").lte(through_seq as i64))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **lease.tx())
		.await?;
		if count as u64 != through_seq.saturating_sub(from_seq).saturating_add(1)
			&& super::journal_proofs::load(lease, run_id, from_seq, through_seq)
				.await?
				.is_some()
		{
			expired.push(ExpiredCitation {
				unit: unit.id,
				source,
			});
		}
	}
	Ok(expired)
}

/// Association filters run on Units that passed the current provenance check.
pub(super) async fn matches_filter(
	lease: &mut Lease<'_>,
	unit: &Unit,
	filter: &SourceFilter,
	limit: usize,
) -> Result<bool> {
	use aidash_application::ports::semantic::visibility::SemanticDisclosureScope;
	let source_thread = filter.thread.filter(|id| *id != unit.bank.thread);
	if source_thread.is_none() && filter.run.is_none() && filter.user.is_none() {
		return Ok(true);
	}
	if let Some(user) = &filter.user {
		let access = lease.access().ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
		if !crate::apps::identity::repositories::approval_preferences::is_person(
			&access.snapshot.bundle,
			user,
		) {
			return Ok(false);
		}
	}
	let sources = source_references(lease, unit, limit).await?;
	let mut runs = std::collections::BTreeSet::new();
	let mut messages = Vec::new();
	let mut user_matches = filter.user.is_none();
	for source in sources.evidence {
		match source {
			Evidence::JournalRange { run_id, .. } | Evidence::ExternalCall { run_id, .. } => {
				runs.insert(run_id);
			}
			Evidence::Run { id, .. } => {
				runs.insert(id);
			}
			Evidence::Message { id, .. } | Evidence::Deliverable { id, .. } => {
				let mut disclosure = super::disclosure::Disclosure { lease };
				if let Some(message) = disclosure.message(id, unit.bank.thread).await? {
					runs.extend(message.run_id);
					if filter.role.is_none_or(|role| role == UserRole::Author)
						&& filter.user.as_deref() == Some(message.sender.as_str())
					{
						user_matches = true;
					}
					if filter.role.is_none_or(|role| role == UserRole::Mentioned)
						&& filter
							.user
							.as_deref()
							.is_some_and(|subject| mentions(&message.content, subject))
					{
						user_matches = true;
					}
					messages.push(id);
				}
			}
			Evidence::HumanResponse { id, run_id, .. } => {
				let (record, text) = super::learning::human_response(
					lease,
					unit.bank.thread,
					id,
					units::RunVisibility::Disclosure,
				)
				.await?;
				runs.insert(run_id);
				if filter.role.is_none_or(|role| role == UserRole::Author)
					&& filter.user.as_deref() == record.answered_by.as_deref()
				{
					user_matches = true;
				}
				if filter.role.is_none_or(|role| role == UserRole::Mentioned)
					&& filter
						.user
						.as_deref()
						.is_some_and(|subject| mentions(&text, subject))
				{
					user_matches = true;
				}
			}
			Evidence::DriveFile { file } => {
				let origin = units::drive_file_origin(lease, unit.bank.thread, &file).await?;
				if let Some(run) = origin.run_id {
					let metadata: Option<RunMetadata> = crate::database::query_as(
						&Query::select()
							.column(ColumnRef::Asterisk)
							.from(Alias::new("task_executions"))
							.and_where(Expr::col("id").eq(Expr::value(run)))
							.to_string(PostgresQueryBuilder),
					)
					.fetch_optional(&mut **lease.tx())
					.await?;
					let access = lease.access().ok_or(Error::Forbidden(
						aidash_domain::settlement::ForbiddenReason::Unspecified,
					))?;
					if let Some(metadata) = metadata
						&& Box::pin(access.run_visible(metadata)).await?
					{
						runs.insert(run);
					}
				}
				if filter.role.is_none_or(|role| role == UserRole::Author)
					&& filter.user.as_deref() == Some(origin.author.as_str())
				{
					user_matches = true;
				}
			}
			// An explicit publication can disclose its text without disclosing
			// identities from the private bank that produced it.
			_ => {}
		}
	}
	if let Some(run) = filter.run
		&& !runs.contains(&run)
	{
		let mut matched = false;
		for message in &messages {
			if has_associated_run(
				lease,
				unit.bank.thread,
				*message,
				limit,
				RunAssociation::Exact(run),
			)
			.await?
			{
				matched = true;
				break;
			}
		}
		if !matched {
			return Ok(false);
		}
		runs.insert(run);
	}
	if let Some(thread) = source_thread
		&& (runs.is_empty()
			|| native::query(
				&Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
					.and_where(Expr::col("id").is_in(runs.iter().copied().map(Expr::value)))
					.limit(1)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **lease.tx())
			.await?
			.is_none())
	{
		return Ok(false);
	}
	if !user_matches
		&& filter.role.is_none_or(|role| role == UserRole::Requester)
		&& let Some(user) = &filter.user
	{
		if !runs.is_empty()
			&& native::query(
				&Query::select()
					.column(Alias::new("run_id"))
					.from(Alias::new("authorization_execution"))
					.and_where(Expr::col("run_id").is_in(runs.into_iter().map(Expr::value)))
					.and_where(Expr::col("root_subject").eq(user.as_str()))
					.limit(1)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **lease.tx())
			.await?
			.is_some()
		{
			return Ok(true);
		}
		for message in messages {
			if has_associated_run(
				lease,
				unit.bank.thread,
				message,
				limit,
				RunAssociation::Requester(user),
			)
			.await?
			{
				return Ok(true);
			}
		}
	}

	Ok(user_matches)
}

async fn fact_producer(
	lease: &mut Lease<'_>,
	bank_thread: Uuid,
	evidence: &[Evidence],
) -> Result<Option<Uuid>> {
	for source in evidence {
		if let Some(run_id) = source.run_id() {
			return Ok(Some(run_id));
		}
		match source {
			Evidence::Message { id, .. } | Evidence::Deliverable { id, .. } => {
				let run_id: Option<Uuid> = native::query_scalar::<Option<Uuid>>(
					&Query::select()
						.column(Alias::new("run_id"))
						.from(Alias::new("messages"))
						.and_where(Expr::col("id").eq(Expr::value(*id)))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **lease.tx())
				.await?
				.flatten();
				if run_id.is_some() {
					return Ok(run_id);
				}
			}
			Evidence::DriveFile { file } if lease.access().is_some() => {
				let origin = units::drive_file_origin(lease, bank_thread, file).await?;
				if origin.run_id.is_some() {
					return Ok(origin.run_id);
				}
			}
			_ => {}
		}
	}
	Ok(None)
}

pub(crate) async fn record(lease: &mut Lease<'_>, run: Uuid, selected: &[Unit]) -> Result<()> {
	// The delivery transaction owns durability. A savepoint also prevents a
	// rejected operation leaking staged roots when an inherited caller recovers.
	let savepoint = format!("memory_reads_{}", Uuid::new_v4().simple());
	lease.tx().savepoint(&savepoint).await?;
	let result = record_in(lease, run, selected).await;
	if result.is_err() {
		lease.tx().rollback_to_savepoint(&savepoint).await?;
	}
	lease.tx().release_savepoint(&savepoint).await?;
	result
}

async fn record_in(lease: &mut Lease<'_>, run: Uuid, selected: &[Unit]) -> Result<()> {
	let metadata = crate::database::query_as::<RunMetadata>(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut **lease.tx())
	.await?;
	let binding = bindings::load(lease.tx(), &metadata)
		.await?
		.ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
	let policy =
		crate::semantic::native_memory::policy(lease, &binding.bank.tenant, &binding.provider)
			.await?;
	// Separate gate avoids upgrading the binding lock held by the calling scope.
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_run_read_gates"))
			.columns([Alias::new("run_id"), Alias::new("tenant")])
			.from_subquery(
				Query::select()
					.expr(Expr::value(run))
					.expr(crate::database::scope::tenant_of(
						"task_executions",
						"id",
						run,
					))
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
	// Lock order: this gate, then each selected Unit. A person's deletion
	// (`deletion_marks::apply`) and the purge redaction lock Units before they
	// append to or rewrite this gate's notices, the inverse order. PostgreSQL
	// then aborts one side with 40P01, a transient error
	// (`Error::is_transient_database`): nothing stale is delivered and the
	// aborted transaction may be retried as a whole.
	native::query(
		&Query::select()
			.column(Alias::new("run_id"))
			.from(Alias::new("memory_run_read_gates"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.lock(LockType::Update)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut **lease.tx())
	.await?;
	let mut ordered: Vec<_> = selected.iter().collect();
	ordered.sort_by_key(|unit| unit.id);
	for unit in ordered {
		let current = units::load(lease, unit.id, false)
			.await?
			.ok_or(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			))?;
		// A deletion mark does not bump the revision. Compare marks too, so a
		// delivery that raced a person's deletion retries and carries the mark.
		if current.bank != unit.bank
			|| current.revision != unit.revision
			|| current.deletion_marks != unit.deletion_marks
			|| !current.visible()
		{
			return Err(Error::Conflict(
				"memory source changed before delivery".into(),
			));
		}
		let prior: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("unit_id"))
				.from(Alias::new("memory_run_reads"))
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.and_where(Expr::col("unit_id").eq(Expr::value(unit.id)))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **lease.tx())
		.await?;
		let references = source_references(lease, &current, policy.bounds.max_graph_visits).await?;
		let producer = fact_producer(lease, current.bank.thread, &references.evidence).await?;
		let inserted = native::query(
			&Query::insert()
				.into_table(Alias::new("memory_run_reads"))
				.columns(
					[
						"run_id",
						"unit_id",
						"revision",
						"tenant",
						"source_references",
						"deletion_causes",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::value(run))
						.expr(Expr::value(unit.id))
						.expr(Expr::value(unit.revision))
						.expr(crate::database::scope::tenant_of(
							"task_executions",
							"id",
							run,
						))
						.expr(Expr::value(serde_json::to_value(references)?))
						.expr(Expr::value(super::deletion_marks::read_causes(&current)?))
						.to_owned(),
				)
				.on_conflict(
					OnConflict::columns([
						Alias::new("run_id"),
						Alias::new("unit_id"),
						Alias::new("revision"),
					])
					.do_nothing()
					.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **lease.tx())
		.await?;
		crate::apps::identity::services::run_inputs::publish(
			&mut **lease.tx(),
			current.bank.thread,
			&aidash_domain::provenance::Publication {
				content: aidash_domain::provenance::Content::new(
					aidash_domain::provenance::ContentKind::Memory,
					current.id,
				),
				producer,
				audience: aidash_domain::provenance::Audience::Run(run),
				subnode_handoff: false,
			},
		)
		.await?;
		if metadata.home_node == unit.bank.home {
			super::memory_decay::delivery(
				lease,
				unit,
				inserted.rows_affected() > 0 && prior.is_none(),
			)
			.await?;
		}
	}
	// A future Run proof also visits the Run itself. Automatic learning validates
	// that proof together with all canonical input/output evidence, whose finite
	// envelope includes the Run root. Reserve the entire admitted envelope so a
	// full journal cannot make an otherwise bounded learning input unprovable.
	let reserved = if policy.learn_from_runs {
		policy
			.bounds
			.max_evidence
			.min(policy.bounds.max_graph_visits)
	} else {
		1
	};
	let journal_visits = policy.bounds.max_graph_visits - reserved;
	let reads = native::query(
		&Query::select()
			.columns(["unit_id", "revision", "source_references"].map(Alias::new))
			.from(Alias::new("memory_run_reads"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.order_by(Alias::new("unit_id"), Order::Asc)
			.order_by(Alias::new("revision"), Order::Asc)
			.limit(journal_visits as u64 + 1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **lease.tx())
	.await?;
	if reads.len() > journal_visits {
		return Err(Error::Conflict(
			"Run memory read journal exceeds its provenance bound".into(),
		));
	}
	// Built-in Memory changes its Units on its own (eviction, correction,
	// reconciliation). An earlier read whose Unit changed is not this read's
	// failure (#852 decision 8), but a withdrawn source behind it (revoked or
	// expired Research, ADR 0046) is: the Run's earlier memory tool results
	// quote that source and nothing redacts them.
	let builtin = binding.provider.id
		== aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
		&& binding.provider.version == aidash_domain::registry::bindings::memory_defaults::VERSION;
	let mut evidence = std::collections::BTreeMap::<Uuid, Vec<Evidence>>::new();
	for read in reads {
		let revision: i64 = read.try_get("revision")?;
		let references: Option<ReadSources> = read.try_get("source_references")?;
		let id = read.try_get("unit_id")?;
		let Some(unit) = units::load(lease, id, false).await? else {
			if builtin {
				if let Some(references) = references {
					check_retained_bank(
						lease,
						&binding.bank,
						&references.bank,
						&references.evidence,
					)
					.await?;
					evidence
						.entry(references.bank.thread)
						.or_default()
						.extend(references.evidence);
				} else {
					check_historical_bank(lease, &binding.bank, id, revision).await?;
				}
				continue;
			}
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		};
		if builtin {
			// The requester and audience are rechecked for every read Unit
			// (#1274); a Node's shared bank is one audience (ADR 0196).
			if !read_allowed(
				lease,
				&unit,
				&metadata,
				&binding.bank.tenant,
				policy.bounds.max_graph_visits,
			)
			.await?
			{
				return Err(Error::Forbidden(
					aidash_domain::settlement::ForbiddenReason::Unspecified,
				));
			}
			if unit.bank.thread != metadata.thread_id || unit.bank != binding.bank {
				units::authorize(lease, &unit.bank, "memory.read").await?;
			}
		}
		if builtin
			&& !unit.stale
			&& let Some(references) = references
		{
			evidence
				.entry(references.bank.thread)
				.or_default()
				.extend(references.evidence);
			continue;
		}
		evidence
			.entry(unit.bank.thread)
			.or_default()
			.push(Evidence::Unit {
				bank: unit.bank,
				id: unit.id,
				revision,
			});
	}
	let mut visits = 0;
	let unit_changes = if builtin {
		units::UnitChanges::Forgive
	} else {
		units::UnitChanges::Refuse
	};
	for (thread, sources) in evidence {
		match units::sources_in_reader(
			lease,
			thread,
			&sources,
			journal_visits,
			&mut visits,
			Some(run),
			unit_changes,
		)
		.await
		{
			Err(Error::Invalid(message)) if message == units::TRAVERSAL_BOUND => {
				return Err(Error::Conflict(
					"Run memory read journal exceeds its provenance bound".into(),
				));
			}
			result => result?,
		}
	}
	Ok(())
}

/// Read journals predating source snapshots may have outlived the current
/// Unit. Recover only the original bank identity from its recorded revision.
async fn check_historical_bank(
	lease: &mut Lease<'_>,
	bound: &Bank,
	id: Uuid,
	revision: i64,
) -> Result<()> {
	let bank = historical_sources(lease, &bound.tenant, id, revision)
		.await?
		.bank;
	check_retained_bank(lease, bound, &bank, &[]).await
}

/// Source evidence retained with the selected revision, for older read journals.
async fn historical_sources(
	lease: &mut Lease<'_>,
	tenant: &str,
	id: Uuid,
	revision: i64,
) -> Result<ReadSources> {
	let row = native::query(
		&Query::select()
			.columns(
				["home", "tenant", "thread_id", "participant_id"]
					.map(|name| (Alias::new("memory_banks"), Alias::new(name))),
			)
			.column(("memory_history", "evidence"))
			.from(Alias::new("memory_history"))
			.inner_join(
				Alias::new("memory_banks"),
				Expr::col(("memory_history", "bank_id")).equals(("memory_banks", "id")),
			)
			.and_where(Expr::col(("memory_history", "unit_id")).eq(Expr::value(id)))
			.and_where(Expr::col(("memory_history", "revision")).eq(revision))
			.and_where(Expr::col(("memory_banks", "tenant")).eq(tenant))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **lease.tx())
	.await?
	.ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	Ok(ReadSources {
		bank: Bank {
			home: row.try_get("home")?,
			tenant: row.try_get("tenant")?,
			thread: row.try_get("thread_id")?,
			participant: row.try_get("participant_id")?,
		},
		evidence: row.try_get("evidence")?,
		unsourced_support: Some(false),
	})
}
/// `evidence` is the read's retained source leaves. Sources outside every
/// Thread (Drive files) need no read of a Node's shared bank's Thread (see
/// `sharing::Reader`).
async fn check_retained_bank(
	lease: &mut Lease<'_>,
	bound: &Bank,
	source: &Bank,
	evidence: &[Evidence],
) -> Result<()> {
	if bound.tenant != source.tenant {
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	if !super::sharing::may_read(lease, bound.thread, source).await? {
		let threadless = !evidence.is_empty() && evidence.iter().all(Evidence::threadless);
		if !threadless
			|| source.thread == bound.thread
			|| !super::sharing::can_read_published_node(lease, source, &bound.home, &bound.tenant)
				.await?
		{
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		return units::authorize(lease, source, "memory.read").await;
	}
	// Another Thread's bank is a Node's shared bank (ADR 0196), or any bank
	// while the Tenant shares memory per Agent.
	let shared = source.thread == bound.thread
		|| super::sharing::can_read_published_node(lease, source, &bound.home, &bound.tenant)
			.await?
		|| super::sharing::for_lease(lease, &source.tenant).await?.0
			== aidash_domain::memory::SharingScope::TenantAgent;
	if !shared {
		return Err(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		));
	}
	units::authorize(lease, source, "memory.read").await
}

/// Recheck the requester and the recorded ownership boundary on replay,
/// including Runs that execute without a credential. A Node's shared bank,
/// also one of another Node the Run's identity may use, is an audience of its
/// own (ADR 0196). The caller also rechecks the current source and
/// `memory.read` authority.
async fn read_allowed(
	lease: &mut Lease<'_>,
	unit: &Unit,
	run: &RunMetadata,
	tenant: &str,
	max_visits: usize,
) -> Result<bool> {
	if unit.bank.tenant != tenant {
		return Ok(false);
	}
	match super::sharing::require_unit_in(lease, unit, run, max_visits, true).await {
		Ok(()) => Ok(true),
		Err(Error::Forbidden(_)) => Ok(false),
		Err(error) => Err(error),
	}
}

#[cfg(test)]
pub(crate) async fn visible(lease: &mut Lease<'_>, run_id: Uuid) -> Result<bool> {
	Ok(invalidity(lease, run_id).await?.is_none())
}

/// A Run depends on private memory only after at least one Unit was delivered.
pub(crate) async fn has_reads(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run_id: Uuid,
) -> Result<bool> {
	Ok(native::query(
		&Query::select()
			.column(Alias::new("unit_id"))
			.from(Alias::new("memory_run_reads"))
			.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?
	.is_some())
}

/// Why a Run's memory read journal no longer holds, or `None` while it does.
/// A changed, withdrawn, deleted or expired source is `Invalidated`; a changed
/// participant or provider is `Configuration`; lost access is `Authority`.
///
/// Built-in Memory (#852 decision 8, ADR 0126) evicts, corrects, deletes and
/// reconciles its Units automatically, and its failures are tool errors, never
/// a Run stop. For it a read Unit that changed, left the bank or expired is not
/// a failure: the Run already holds what it read, and Run-start hydration drops
/// that Unit from later inferences. Lost authority still fails, and so does a
/// withdrawn source behind a read Unit, such as revoked or expired Research.
///
/// This judges the Run's own recall by the recall rule; [`walk_invalidity`] is the read walk's.
pub(crate) async fn invalidity(lease: &mut Lease<'_>, run_id: Uuid) -> Result<Option<Failure>> {
	own_invalidity(lease, run_id).await
}

/// The reader comes from the authenticated execution lease. A producer can be
/// the root of a nested walk, so the traversal's root does not identify its reader.
pub(crate) async fn walk_invalidity(
	lease: &mut Lease<'_>,
	run_id: Uuid,
) -> Result<Option<Failure>> {
	let consumer = lease.access().is_some_and(|access| {
		access.memory_cause = None;
		access.read_run != Some(run_id)
	});
	if consumer && let Some(failure) = consumer_invalidity(lease, run_id).await? {
		return Ok(failure);
	}
	own_invalidity(lease, run_id).await
}

pub(crate) async fn walk_visible(lease: &mut Lease<'_>, run_id: Uuid) -> Result<bool> {
	Ok(walk_invalidity(lease, run_id).await?.is_none())
}

async fn own_invalidity(lease: &mut Lease<'_>, run_id: Uuid) -> Result<Option<Failure>> {
	// Error kinds of the shared helpers: `Conflict` reports a changed or removed
	// source, `Forbidden` lost authority.
	let source = |error: Error| match error {
		Error::Conflict(_) => Ok(Some(Failure::Invalidated)),
		Error::Forbidden(_) => Ok(Some(Failure::Authority)),
		error => Err(error),
	};
	let binding_change = |error: Error| match error {
		Error::Conflict(_) | Error::NotFound(_) | Error::Invalid(_) => {
			Ok(Some(Failure::Configuration))
		}
		Error::Forbidden(_) => Ok(Some(Failure::Authority)),
		error => Err(error),
	};
	let cached_run = lease
		.access()
		.and_then(|access| access.state_metadata(run_id));
	let run = if let Some(run) = cached_run {
		Some(run)
	} else {
		crate::database::query_as::<RunMetadata>(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(run_id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **lease.tx())
		.await?
	};
	let Some(run) = run else {
		return Ok(Some(Failure::Authority));
	};
	let binding = match if lease
		.access()
		.and_then(|access| access.state_binding_exists(run_id))
		== Some(false)
	{
		Ok(None)
	} else {
		bindings::load(lease.tx(), &run).await
	} {
		Ok(binding) => binding,
		Err(error) => return binding_change(error),
	};
	let cached_reads = lease
		.access()
		.and_then(|access| access.state_memory_reads(run_id));
	let reads = if let Some(reads) = cached_reads {
		reads
	} else {
		has_reads(&mut **lease.tx(), run_id).await?
	};
	let Some(binding) = binding else {
		return Ok(reads.then_some(Failure::Authority));
	};
	let builtin = binding.provider.id
		== aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
		&& binding.provider.version == aidash_domain::registry::bindings::memory_defaults::VERSION;
	if !reads {
		return Ok(None);
	}
	if let Err(error) = units::authorize(lease, &binding.bank, "memory.read").await {
		return binding_change(error);
	}
	let policy = match crate::apps::knowledge::services::native_memory::policy(
		lease,
		&binding.bank.tenant,
		&binding.provider,
	)
	.await
	{
		Ok(policy) => policy,
		Err(error) => return binding_change(error),
	};
	// The journal spans the whole Run. Each bounded page still validates every
	// delivered revision; accumulated dependencies must never be sampled away.
	let page_size = policy.bounds.max_graph_visits.min(256) as u64;
	let mut cursor = None;
	loop {
		let reads = read_page(lease, run_id, cursor, page_size).await?;
		if reads.is_empty() {
			return Ok(None);
		}
		for read in reads {
			let id: Uuid = read.try_get("unit_id")?;
			let revision: i64 = read.try_get("revision")?;
			cursor = Some((id, revision));
			let references: Option<ReadSources> = read.try_get("source_references")?;
			let Some(unit) = units::load(lease, id, false).await? else {
				if builtin {
					if let Some(references) = references {
						if let Err(error) = check_retained_bank(
							lease,
							&binding.bank,
							&references.bank,
							&references.evidence,
						)
						.await
						{
							return source(error);
						}
						if let Err(error) = units::sources_in_reader(
							lease,
							references.bank.thread,
							&references.evidence,
							policy.bounds.max_graph_visits,
							&mut 0,
							Some(run_id),
							units::UnitChanges::Forgive,
						)
						.await
						{
							return source(error);
						}
					} else if let Err(error) =
						check_historical_bank(lease, &binding.bank, id, revision).await
					{
						return source(error);
					}
					continue;
				}
				return Ok(Some(Failure::Invalidated));
			};
			// Authority over another Thread's Unit is checked before any change
			// to it is forgiven: losing it fails the Run even then.
			if builtin
				&& !read_allowed(
					lease,
					&unit,
					&run,
					&binding.bank.tenant,
					policy.bounds.max_graph_visits,
				)
				.await?
			{
				return Ok(Some(Failure::Authority));
			}
			if unit.bank.thread != run.thread_id || (builtin && unit.bank != binding.bank) {
				if !builtin {
					return Ok(Some(Failure::Authority));
				}
				if let Err(error) = units::authorize(lease, &unit.bank, "memory.read").await {
					return source(error);
				}
			}
			if builtin {
				if unit.stale {
					return Ok(Some(Failure::Invalidated));
				}
				if let Some(references) = references {
					if let Err(error) = units::sources_in_reader(
						lease,
						references.bank.thread,
						&references.evidence,
						policy.bounds.max_graph_visits,
						&mut 0,
						Some(run_id),
						units::UnitChanges::Forgive,
					)
					.await
					{
						return source(error);
					}
					continue;
				}
				// A Unit that changed, left the bank or expired is forgiven, but
				// a withdrawn source behind it (revoked or expired Research, ADR
				// 0046) still invalidates the Run: its earlier memory_recall and
				// memory_reflect results quote that source, Run-start hydration
				// refreshes only MemoryRecall events and Research redaction does
				// not recognize memory results.
				if let Err(error) = units::sources_in_reader(
					lease,
					unit.bank.thread,
					&[Evidence::Unit {
						bank: unit.bank.clone(),
						id: unit.id,
						revision,
					}],
					policy.bounds.max_graph_visits,
					&mut 0,
					Some(run_id),
					units::UnitChanges::Forgive,
				)
				.await
				{
					return source(error);
				}
				continue;
			}
			if !unit.visible() || unit.revision != revision {
				return Ok(Some(Failure::Invalidated));
			}
			let policy = match units::unexpired(lease, &unit).await {
				Ok(policy) => policy,
				Err(error) => return source(error),
			};
			if let Err(error) = units::current_for_run(
				lease,
				unit.bank.thread,
				&[Evidence::Unit {
					bank: unit.bank.clone(),
					id: unit.id,
					revision: unit.revision,
				}],
				policy.bounds.max_graph_visits,
				Some(run_id),
			)
			.await && let Some(failure) = source(error)?
			{
				return Ok(Some(failure));
			}
		}
	}
}

async fn read_page(
	lease: &mut Lease<'_>,
	run_id: Uuid,
	cursor: Option<(Uuid, i64)>,
	page_size: u64,
) -> Result<Vec<native::Row>> {
	let mut query = Query::select();
	query
		.columns(["unit_id", "revision", "source_references"].map(Alias::new))
		.from(Alias::new("memory_run_reads"))
		.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
		.order_by(Alias::new("unit_id"), Order::Asc)
		.order_by(Alias::new("revision"), Order::Asc)
		.limit(page_size);
	if let Some((unit, revision)) = cursor {
		query.cond_where(
			Condition::any()
				.add(Expr::col("unit_id").gt(Expr::value(unit)))
				.add(
					Condition::all()
						.add(Expr::col("unit_id").eq(Expr::value(unit)))
						.add(Expr::col("revision").gt(Expr::value(revision))),
				),
		);
	}
	native::query(&query.to_string(PostgresQueryBuilder))
		.fetch_all(&mut **lease.tx())
		.await
}

async fn recorded_builtin(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: Uuid,
) -> Result<Option<bool>> {
	let provider = native::query(
		&Query::select()
			.columns(["provider_id", "provider_version"].map(Alias::new))
			.from(Alias::new("memory_run_bindings"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?;
	use aidash_domain::registry::bindings::memory_defaults::{MEMORY_ID, VERSION};
	provider
		.map(|row| {
			Ok(row.try_get::<String>("provider_id")? == MEMORY_ID
				&& row.try_get::<String>("provider_version")? == VERSION)
		})
		.transpose()
}

/// Ledgers with an explicit provider retain their private bank gate. Built-in
/// facts have their own source checks on the Run walk.
pub(crate) async fn requires_bank_read(
	access: &mut crate::authorization::access::Access,
	run: Uuid,
) -> Result<bool> {
	if !has_reads(&mut **access.tx, run).await? {
		return Ok(false);
	}
	Ok(
		access.read_run == Some(run)
			|| recorded_builtin(&mut **access.tx, run).await? != Some(true),
	)
}

/// `None` leaves an explicitly bound provider to its existing checks.
/// Built-in Memory needs only the recorded provider, not the producer's current participant.
fn consumer_invalidity<'a>(
	lease: &'a mut Lease<'_>,
	run: Uuid,
) -> futures_util::future::BoxFuture<'a, Result<Option<Option<Failure>>>> {
	// Journal, message and file evidence can enter the read walk again.
	Box::pin(async move {
		let access = lease.access().ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
		if access.state_memory_reads(run) == Some(false) {
			return Ok(Some(None));
		}
		let tenant = access.identity.tenant.clone();
		let mut reads = read_page(lease, run, None, 256).await?;
		if reads.is_empty() {
			return Ok(Some(None));
		}
		use aidash_domain::registry::bindings::memory_defaults::{MEMORY_ID, VERSION};
		match recorded_builtin(&mut **lease.tx(), run).await? {
			Some(true) => {}
			Some(false) => return Ok(None),
			None => return Ok(Some(Some(Failure::Configuration))),
		}
		let policy = crate::apps::knowledge::services::native_memory::policy(
			lease,
			&tenant,
			&aidash_domain::registry::EntityRef {
				id: MEMORY_ID.into(),
				version: VERSION.into(),
			},
		)
		.await?;
		let access = lease.access().ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
		let owns_budget = access.memory_source_budget.is_none();
		if owns_budget {
			access.memory_source_budget = Some(policy.bounds.max_graph_visits);
		}
		let outer_block = access.read_block.take();
		let result: Result<_> = async {
			let mut silent = None;
			while !reads.is_empty() {
				let mut cursor = None;
				for read in reads {
					let id = read.try_get("unit_id")?;
					let revision = read.try_get("revision")?;
					cursor = Some((id, revision));
					match source_read(
						lease,
						&tenant,
						id,
						revision,
						read.try_get("source_references")?,
					)
					.await?
					{
						None => {}
						Some((failure, cause)) => {
							if let Some(node) = lease.take_row_silence() {
								silent.get_or_insert((node, failure, cause));
								continue;
							}
							return Ok(Some((failure, cause)));
						}
					}
				}
				reads = read_page(lease, run, cursor, 256).await?;
			}
			Ok(silent.map(|(node, failure, cause)| {
				lease.set_row_silence(Some(node));
				(failure, cause)
			}))
		}
		.await;
		let access = lease.access().ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
		access.read_block = outer_block;
		if owns_budget {
			access.memory_source_budget = None;
		}
		let failure = result?.map(|(failure, cause)| {
			access.memory_cause = Some(cause);
			failure
		});
		Ok(Some(failure))
	})
}

fn spend_source_visit(lease: &mut Lease<'_>) -> bool {
	let Some(remaining) = lease
		.access()
		.and_then(|access| access.memory_source_budget.as_mut())
	else {
		return false;
	};
	if let Some(next) = remaining.checked_sub(1) {
		*remaining = next;
		return true;
	}
	false
}

/// Retained snapshots keep the selected revision's evidence. Older rows can
/// still point to Units, which lead to their own evidence and bank.
async fn source_read(
	lease: &mut Lease<'_>,
	tenant: &str,
	id: Uuid,
	revision: i64,
	references: Option<ReadSources>,
) -> Result<Option<(Failure, MemoryCause)>> {
	let refuse = |cause| Ok(Some((Failure::Authority, cause)));
	let withdrawn = || Ok(Some((Failure::Invalidated, MemoryCause::Unavailable)));
	if !spend_source_visit(lease) {
		return refuse(MemoryCause::Bound);
	}
	let unit = units::load(lease, id, false).await?;
	if unit.as_ref().is_some_and(|unit| unit.stale) {
		return withdrawn();
	}
	let ReadSources {
		bank,
		evidence,
		unsourced_support,
	} = match (references, unit) {
		(Some(mut references), original) => {
			// With only file leaves, an older flattened snapshot may have
			// dropped an unsourced Unit. Recover its supporting Units from
			// the exact revision. Without that record, require the bank Thread.
			if references.unsourced_support.is_none()
				&& !references.evidence.is_empty()
				&& references.evidence.iter().all(Evidence::threadless)
			{
				let evidence = match original {
					Some(unit) if unit.revision == revision && unit.bank == references.bank => {
						Some(unit.content.evidence)
					}
					_ => match historical_sources(lease, tenant, id, revision).await {
						Ok(sources) if sources.bank == references.bank => Some(sources.evidence),
						Ok(_) | Err(Error::Forbidden(_)) => None,
						Err(error) => return Err(error),
					},
				};
				references.unsourced_support = Some(evidence.is_none());
				references.evidence.extend(
					evidence
						.into_iter()
						.flatten()
						.filter(|source| matches!(source, Evidence::Unit { .. })),
				);
			}
			references
		}
		(None, Some(unit)) if unit.revision == revision => ReadSources {
			bank: unit.bank,
			evidence: unit.content.evidence,
			unsourced_support: Some(false),
		},
		(None, _) => match historical_sources(lease, tenant, id, revision).await {
			Ok(sources) => sources,
			Err(Error::Forbidden(_)) => return withdrawn(),
			Err(error) => return Err(error),
		},
	};
	if bank.tenant != tenant {
		return refuse(MemoryCause::Unavailable);
	}
	let mut pending = evidence;
	let thread = bank.thread;
	if (pending.is_empty() || unsourced_support == Some(true))
		&& let Some(failure) = bank_source(lease, thread).await?
	{
		return Ok(Some(failure));
	}
	let mut silent = None;
	while let Some(evidence) = pending.pop() {
		if !spend_source_visit(lease) {
			return refuse(MemoryCause::Bound);
		}
		let (result, cause) = match evidence {
			Evidence::Unit { bank, id, revision } => {
				if bank.tenant != tenant || bank.thread != thread {
					return refuse(MemoryCause::Unavailable);
				}
				let sources = match units::load(lease, id, false).await? {
					Some(unit) if unit.stale || unit.bank != bank => return withdrawn(),
					Some(unit) if unit.revision == revision => unit.content.evidence,
					_ => match historical_sources(lease, tenant, id, revision).await {
						Ok(sources) if sources.bank == bank => sources.evidence,
						Ok(_) | Err(Error::Forbidden(_)) => return withdrawn(),
						Err(error) => return Err(error),
					},
				};
				if sources.is_empty()
					&& let Some(failure) = bank_source(lease, thread).await?
				{
					return Ok(Some(failure));
				}
				pending.extend(sources);
				continue;
			}
			Evidence::DriveFile { file } => {
				let access = lease.access().ok_or(Error::Forbidden(
					aidash_domain::settlement::ForbiddenReason::Unspecified,
				))?;
				let result = Box::pin(crate::apps::drives::repository::memory_file_by_id(
					access, &file,
				))
				.await;
				(result, MemoryCause::File)
			}
			evidence => {
				if let Some(failure) = bank_source(lease, thread).await? {
					return Ok(Some(failure));
				}
				let access = lease.access().ok_or(Error::Forbidden(
					aidash_domain::settlement::ForbiddenReason::Unspecified,
				))?;
				access.open_recheck_thread(thread);
				let result = check_thread_source(lease, thread, evidence).await;
				lease
					.access()
					.ok_or(Error::Forbidden(
						aidash_domain::settlement::ForbiddenReason::Unspecified,
					))?
					.recheck_threads
					.pop();
				(result, MemoryCause::Thread(thread))
			}
		};
		// A nested Run walk may report a message or another resource. The
		// owning dependency at this level is the recalled fact.
		let access = lease.access().ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))?;
		let nested = access.read_block.take();
		match result {
			Ok(()) => continue,
			Err(Error::Forbidden(aidash_domain::settlement::ForbiddenReason::Unspecified))
				if matches!(
					nested,
					Some(ReadBlock::Memory {
						cause: MemoryCause::Bound,
						..
					})
				) =>
			{
				return refuse(MemoryCause::Bound);
			}
			Err(Error::Forbidden(_)) => {}
			Err(Error::Conflict(_)) => return withdrawn(),
			Err(Error::Invalid(message)) if message == units::TRAVERSAL_BOUND => {
				return refuse(MemoryCause::Bound);
			}
			Err(error) => return Err(error),
		}
		if let Some(node) = lease.take_row_silence() {
			silent.get_or_insert((node, cause));
		} else {
			return refuse(cause);
		}
	}
	if let Some((node, cause)) = silent {
		lease.set_row_silence(Some(node));
		return refuse(cause);
	}
	Ok(None)
}

async fn check_thread_source(
	lease: &mut Lease<'_>,
	thread: Uuid,
	evidence: Evidence,
) -> Result<()> {
	if let Evidence::JournalRange { run_id, .. } = evidence {
		return Box::pin(units::run_source(lease, thread, run_id)).await;
	}
	let access = lease.access().ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	let remaining = access.memory_source_budget.unwrap_or_default();
	let mut visits = 0;
	let result = units::sources_in_reader(
		lease,
		thread,
		&[evidence],
		remaining + 1,
		&mut visits,
		None,
		units::UnitChanges::SourcesOnly,
	)
	.await;
	let access = lease.access().ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	let budget = access.memory_source_budget.unwrap_or_default();
	let extra = visits.saturating_sub(1);
	access.memory_source_budget = Some(budget.saturating_sub(extra));
	if extra > budget {
		return Err(Error::Invalid(units::TRAVERSAL_BOUND.into()));
	}
	result
}

async fn bank_source(
	lease: &mut Lease<'_>,
	thread: Uuid,
) -> Result<Option<(Failure, MemoryCause)>> {
	if thread.is_nil() {
		return Ok(Some((Failure::Authority, MemoryCause::Unsourced)));
	}
	let access = lease.access().ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	access.open_recheck_thread(thread);
	let resource = access.thread(thread).await;
	access.recheck_threads.pop();
	let readable = match resource {
		Ok(resource) => access.decide(&resource, "thread.read").await?,
		Err(Error::Forbidden(_) | Error::NotFound(_)) => false,
		Err(error) => return Err(error),
	};
	if readable {
		return Ok(None);
	}
	Ok(Some((Failure::Authority, MemoryCause::Thread(thread))))
}

#[cfg(test)]
#[path = "memory_reads/tests.rs"]
mod tests;

#[cfg(test)]
mod association_tests {
	use super::mentions;

	#[test]
	fn a_mention_requires_an_exact_explicit_handle() {
		assert!(mentions("Ask @alice、then review.", "alice"));
		assert!(mentions("Ask @alice.", "alice"));
		assert!(!mentions("Ask Alice.", "alice"));
		assert!(!mentions("Ask @alice2.", "alice"));
		assert!(!mentions("Email team@alice.", "alice"));
	}
}
