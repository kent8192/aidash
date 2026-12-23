//! Only the Home's admission path issues or binds a logical participant to a Run.
use super::{access::Lease, native_memory as repository, units};
use crate::database::lock_order::{self, GatewayLock, LockKey, LockMode, LockResource};
use crate::{Error, Result, database::native, store::Store};
use aidash_domain::{
	RunMetadata,
	memory::*,
	registry::{AgentConfig, EntityRef, Entry},
};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use uuid::Uuid;

pub(crate) async fn claimed(
	store: &Store,
	lease: &mut Lease<'_>,
	task: Uuid,
	agent: &Entry,
) -> Result<Option<Binding>> {
	if agent.id == aidash_domain::tool::conductor::ID {
		return Ok(None);
	}
	// Discover the Run id unlocked first so we lock by Uuid (matching claim_in's
	// Update/created entry on task_executions) instead of LockKey::All.
	let run_id: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(crate::database::scope::local_home(
				"task_executions",
				store.deployment.as_str(),
			))
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(lease.tx().as_mut())
	.await?;
	let Some(run_id) = run_id else {
		return Ok(None);
	};
	let mut run_query = Query::select();
	run_query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("id").eq(Expr::value(run_id)))
		.and_where(crate::database::scope::local_home(
			"task_executions",
			store.deployment.as_str(),
		))
		.and_where(Expr::col("task_id").eq(Expr::value(task)));
	let run: Option<aidash_domain::Run> = lock_order::queries::query_optional_record(
		lease.tx().as_mut(),
		LockResource::TaskExecutions,
		vec![LockKey::Uuid(run_id)],
		LockMode::Share,
		None,
		run_query,
	)
	.await?;
	let Some(run) = run else {
		return Ok(None);
	};
	// Built-in memory is optional at Run activation. Its first tool or
	// background use admits it in that operation's own transaction.
	let implicit_without_snapshot = run.context.binding_snapshot.is_none()
		&& serde_json::from_value::<aidash_domain::registry::bindings::AgentBindings>(
			agent.config.clone(),
		)
		.is_ok_and(|settings| {
			!settings.bindings.iter().any(|binding| {
				binding.kind == aidash_domain::registry::bindings::BindingKind::Memory
			})
		});
	if uses_builtin(&run) || implicit_without_snapshot {
		return Ok(None);
	}
	admit(store, lease, &run.metadata(), agent).await
}

fn uses_builtin(run: &aidash_domain::Run) -> bool {
	run.context
		.binding_snapshot
		.as_ref()
		.is_some_and(|snapshot| {
			snapshot.bindings.iter().any(|binding| {
				binding.excluded_reason.is_none()
					&& binding.identity.id
						== aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
					&& binding.identity.version
						== aidash_domain::registry::bindings::memory_defaults::VERSION
			})
		})
}

pub(crate) async fn for_run(
	store: &Store,
	lease: &mut Lease<'_>,
	run: &aidash_domain::Run,
) -> Result<Option<Binding>> {
	if run.agent_id == aidash_domain::tool::conductor::ID {
		return Ok(None);
	}
	if let Some(binding) = load(lease.tx(), &run.metadata()).await? {
		return Ok(Some(binding));
	}
	if !uses_builtin(run) {
		return Ok(None);
	}
	let snapshot = run
		.context
		.binding_snapshot
		.as_ref()
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	let agent = snapshot
		.definitions
		.iter()
		.find(|definition| definition.identity == snapshot.agent)
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	admit(store, lease, &run.metadata(), &agent.definition).await
}

/// The bank and provider an admitted Run is bound to, without locks, so a
/// writer can claim the bank first. [`for_run`] decides whether they hold.
pub(crate) async fn preview(
	lease: &mut Lease<'_>,
	run: &RunMetadata,
) -> Result<Option<(Bank, EntityRef)>> {
	native::query(
		&Query::select()
			.columns(
				[
					("memory_run_bindings", "participant_id"),
					("memory_run_bindings", "provider_id"),
					("memory_run_bindings", "provider_version"),
					("memory_participants", "home"),
					("memory_participants", "tenant"),
				]
				.map(|(table, column)| (Alias::new(table), Alias::new(column))),
			)
			.from(Alias::new("memory_run_bindings"))
			.inner_join(
				Alias::new("memory_participants"),
				Expr::col(("memory_participants", "id"))
					.equals(("memory_run_bindings", "participant_id")),
			)
			.and_where(Expr::col(("memory_run_bindings", "run_id")).eq(Expr::value(run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **lease.tx())
	.await?
	.map(|row| {
		Ok((
			Bank {
				home: row.try_get("home")?,
				tenant: row.try_get("tenant")?,
				thread: run.thread_id,
				participant: Some(row.try_get("participant_id")?),
			},
			EntityRef {
				id: row.try_get("provider_id")?,
				version: row.try_get("provider_version")?,
			},
		))
	})
	.transpose()
}

pub(crate) async fn load(
	tx: &mut crate::database::native::Transaction,
	run: &RunMetadata,
) -> Result<Option<Binding>> {
	let mut binding_query = Query::select();
	binding_query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("memory_run_bindings"))
		.and_where(Expr::col("run_id").eq(Expr::value(run.id)));
	let row = lock_order::queries::gateway_select_optional(
		tx,
		binding_query,
		GatewayLock::RunBinding(run.id).late(),
	)
	.await?;
	let Some(row) = row else {
		return Ok(None);
	};
	let participant: Uuid = row.try_get("participant_id")?;
	let mut participant_query = Query::select();
	participant_query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("memory_participants"))
		.and_where(Expr::col("id").eq(Expr::value(participant)));
	let p = lock_order::queries::gateway_select_optional(
		tx,
		participant_query,
		GatewayLock::Participant(participant).late(),
	)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	let revision: i64 = row.try_get("participant_revision")?;
	let provider = EntityRef {
		id: row.try_get("provider_id")?,
		version: row.try_get("provider_version")?,
	};
	let builtin = provider.id == aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
		&& provider.version == aidash_domain::registry::bindings::memory_defaults::VERSION;
	if p.try_get::<bool>("deleted")?
		|| p.try_get::<i64>("revision")? != revision
		|| p.try_get::<Uuid>("thread_id")? != run.thread_id
		|| p.try_get::<String>("home")? != run.home_node
		|| (!builtin
			&& (p.try_get::<String>("agent_id")? != run.agent_id
				|| p.try_get::<String>("agent_version")? != run.agent_version))
	{
		return Err(Error::Conflict(
			"Run logical participant changed; memory context requires recovery".into(),
		));
	}
	Ok(Some(Binding {
		bank: Bank {
			home: p.try_get("home")?,
			tenant: p.try_get("tenant")?,
			thread: run.thread_id,
			participant: Some(participant),
		},
		participant_revision: revision,
		agent: EntityRef {
			id: run.agent_id.clone(),
			version: run.agent_version.clone(),
		},
		provider,
	}))
}
pub(crate) async fn admit(
	store: &Store,
	lease: &mut Lease<'_>,
	run: &RunMetadata,
	agent: &Entry,
) -> Result<Option<Binding>> {
	let mut tenant_query = Query::select();
	tenant_query
		.column(Alias::new("tenant"))
		.from(Alias::new("authorization_threads"))
		.and_where(Expr::col("thread_id").eq(Expr::value(run.thread_id)));
	let keys = vec![LockKey::Uuid(run.thread_id)];
	let behavior = lock_order::late(lease.tx(), LockResource::AuthorizationThreads, &keys);
	let tenant: String = lock_order::scalar_optional(
		lease.tx().as_mut(),
		LockResource::AuthorizationThreads,
		keys,
		LockMode::Share,
		behavior,
		tenant_query,
	)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	let config = configuration(lease, &tenant, agent, store.deployment.as_str()).await?;
	let Some(provider) = config.memory else {
		return Ok(None);
	};
	let builtin = provider.id == aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
		&& provider.version == aidash_domain::registry::bindings::memory_defaults::VERSION;
	if !run.is_local(store.deployment.as_str()) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::LocalRunOnly,
		));
	}
	if agent.id != run.agent_id || agent.version != run.agent_version {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	// Discover existing binding and task assignment before taking bank/binding/participant
	// locks so acquisition follows settings (2650) -> banks (2660) -> task_participants (2710)
	// -> run_bindings (2720) -> participants (2730).
	let existing_binding = native::query(
		&Query::select()
			.column(Alias::new("run_id"))
			.from(Alias::new("memory_run_bindings"))
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **lease.tx())
	.await?
	.is_some();
	if existing_binding {
		if let Some(binding) = load(lease.tx(), run).await? {
			if binding.provider != provider {
				return Err(Error::Conflict("Run memory provider changed".into()));
			}
			return Ok(Some(binding));
		}
	}
	crate::semantic::native_memory::policy(lease, &tenant, &provider).await?;
	let assigned_hint = native::query(
		&Query::select()
			.column(Alias::new("participant_id"))
			.from(Alias::new("memory_task_participants"))
			.and_where(Expr::col("task_id").eq(Expr::value(run.task_id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **lease.tx())
	.await?
	.map(|row| row.try_get::<Uuid>("participant_id"))
	.transpose()?;
	let candidate_participant = assigned_hint.unwrap_or(if builtin {
		crate::semantic::native_memory::request_id(run.thread_id, "builtin-memory-thread")?
	} else {
		Uuid::now_v7()
	});
	let candidate_bank = Bank {
		home: run.home_node.clone(),
		tenant: tenant.clone(),
		thread: run.thread_id,
		participant: Some(candidate_participant),
	};
	let existing_bank = repository::bank_id(lease, &candidate_bank, false).await?;
	let bank_existed = existing_bank.is_some();
	if let Some(id) = existing_bank {
		// Only a memory writer holds the Thread this way. It will change the
		// bank it is bound to here, so nothing may share that bank first.
		if lock_order::is_held(
			lease.tx(),
			LockResource::Threads,
			&LockKey::Uuid(run.thread_id),
			LockMode::NoKeyUpdate,
		) {
			repository::claim_bank_by_id(lease, id).await?;
		}
		super::bank_settings::ensure(lease, &candidate_bank, &provider).await?;
	}
	let mut assigned_query = Query::select();
	assigned_query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("memory_task_participants"))
		.and_where(Expr::col("task_id").eq(Expr::value(run.task_id)));
	let keys = vec![LockKey::Uuid(run.task_id)];
	let behavior = lock_order::late(lease.tx(), LockResource::MemoryTaskParticipants, &keys);
	let assigned = lock_order::query_optional(
		lease.tx().as_mut(),
		LockResource::MemoryTaskParticipants,
		keys,
		LockMode::Share,
		behavior,
		assigned_query,
		None,
	)
	.await?;
	if let Some(binding) = load(lease.tx(), run).await? {
		if binding.provider != provider {
			return Err(Error::Conflict("Run memory provider changed".into()));
		}
		return Ok(Some(binding));
	}
	let (participant, revision, reauthorize) = if let Some(assignment) = assigned {
		let id: Uuid = assignment.try_get("participant_id")?;
		let observed: i64 = assignment.try_get("participant_revision")?;
		let bank = Bank {
			home: run.home_node.clone(),
			tenant: tenant.clone(),
			thread: run.thread_id,
			participant: Some(id),
		};
		let mut p_query = Query::select();
		p_query
			.columns(["revision", "agent_id", "agent_version"].map(Alias::new))
			.from(Alias::new("memory_participants"))
			.and_where(Expr::col("id").eq(Expr::value(id)));
		let keys = vec![LockKey::Uuid(id)];
		let behavior = lock_order::late(lease.tx(), LockResource::MemoryParticipants, &keys);
		let p = lock_order::query_one(
			lease.tx().as_mut(),
			LockResource::MemoryParticipants,
			keys,
			LockMode::Share,
			behavior,
			p_query,
		)
		.await?;
		units::authorize(lease, &bank, "memory.participant.use").await?;
		if p.try_get::<i64>("revision")? != observed
			|| p.try_get::<String>("agent_id")? != agent.id
			|| p.try_get::<String>("agent_version")? != agent.version
		{
			return Err(Error::Conflict(
				"assigned logical participant revision or Agent version changed".into(),
			));
		}
		(id, observed, false)
	} else {
		let id = candidate_participant;
		let principal = lease.principal();
		let build_insert = |insert: &mut reinhardt::query::InsertStatement| {
			insert
				.columns(
					[
						"id",
						"home",
						"tenant",
						"thread_id",
						"principal",
						"agent_id",
						"agent_version",
						"revision",
						"deleted",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::value(id))
						.expr(Expr::value(run.home_node.as_str()))
						.expr(Expr::value(&tenant))
						.expr(Expr::value(run.thread_id))
						.expr(Expr::value(principal))
						.expr(Expr::value(&agent.id))
						.expr(Expr::value(&agent.version))
						.expr(Expr::value(1_i64))
						.expr(Expr::value(false))
						.to_owned(),
				);
			if builtin {
				insert.on_conflict(OnConflict::column(Alias::new("id")).do_nothing().to_owned());
			}
		};
		let created = if builtin {
			lock_order::execute_checked_insert_for(
				lease.tx().as_mut(),
				LockResource::MemoryParticipants,
				LockKey::Uuid(id),
				build_insert,
			)
			.await? != 0
		} else {
			lock_order::execute_fresh_row(
				lease.tx().as_mut(),
				LockResource::MemoryParticipants,
				LockKey::Uuid(id),
				None,
				build_insert,
			)
			.await? != 0
		};
		if !created {
			let mut prior_query = Query::select();
			prior_query
				.column(ColumnRef::Asterisk)
				.from(Alias::new("memory_participants"))
				.and_where(Expr::col("id").eq(Expr::value(id)));
			let prior = lock_order::query_one(
				lease.tx().as_mut(),
				LockResource::MemoryParticipants,
				vec![LockKey::Uuid(id)],
				LockMode::Share,
				None,
				prior_query,
			)
			.await?;
			if prior.try_get::<bool>("deleted")?
				|| prior.try_get::<String>("home")? != run.home_node
				|| prior.try_get::<String>("tenant")? != tenant
				|| prior.try_get::<Uuid>("thread_id")? != run.thread_id
			{
				return Err(Error::Conflict(
					"built-in memory participant changed".into(),
				));
			}
			(id, prior.try_get("revision")?, true)
		} else {
			(id, 1, false)
		}
	};
	let binding = Binding {
		bank: Bank {
			home: run.home_node.clone(),
			tenant,
			thread: run.thread_id,
			participant: Some(participant),
		},
		participant_revision: revision,
		agent: EntityRef {
			id: agent.id.clone(),
			version: agent.version.clone(),
		},
		provider,
	};
	if !bank_existed || participant != candidate_participant {
		repository::bank_id(lease, &binding.bank, true).await?;
		super::bank_settings::ensure(lease, &binding.bank, &binding.provider).await?;
	}
	if reauthorize {
		units::authorize(lease, &binding.bank, "memory.participant.use").await?;
	}
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_run_bindings"))
			.columns(
				[
					"run_id",
					"participant_id",
					"provider_id",
					"provider_version",
					"participant_revision",
					"tenant",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(run.id))
					.expr(Expr::value(participant))
					.expr(Expr::value(&binding.provider.id))
					.expr(Expr::value(&binding.provider.version))
					.expr(Expr::value(revision))
					.expr(crate::database::scope::tenant_of(
						"task_executions",
						"id",
						run.id,
					))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **lease.tx())
	.await?;
	if let Some(access) = lease.access() {
		access.clear_absent_binding(run.id);
	}
	Ok(Some(binding))
}

/// Resolve only the explicitly bound immutable memory roles for participant APIs.
/// Execution admission independently pins and validates the complete Tool closure.
pub(crate) async fn configuration(
	lease: &mut Lease<'_>,
	tenant: &str,
	agent: &Entry,
	node: &str,
) -> Result<AgentConfig> {
	use aidash_domain::registry::bindings::BindingKind;
	let mut settings: AgentConfig = serde_json::from_value(agent.config.clone())?;
	settings.memory = None;
	for binding in &settings.bindings {
		let kind = match binding.kind {
			BindingKind::Memory => "memory",
			BindingKind::Source => "source",
			_ => continue,
		};
		if binding.target.registry_deployment != node {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let entry = crate::semantic::native_memory::definition(
			lease,
			tenant,
			&binding.target.local(),
			kind,
		)
		.await?;
		if entry.config.get("schema_version").is_some() {
			continue;
		}
		if kind == "memory" {
			if settings.memory.replace(binding.target.local()).is_some() {
				return Err(Error::Invalid(
					"Agent requires one primary memory provider".into(),
				));
			}
		} else {
			settings.sources.push(binding.target.local());
		}
	}
	if settings.memory.is_none() {
		settings.memory =
			Some(aidash_domain::registry::bindings::memory_defaults::reference(node).local());
	}
	Ok(settings)
}
