//! Memory participants, the authority of Built-in Memory work, and the saved
//! authority that memory work resumes between provider calls.
use super::super::repositories::{access::Lease, native_memory as repository, units};
use crate::{
	Error, Result,
	authorization::{
		access::{Access, Posture},
		identity::{Actor, HttpSession},
	},
	database::{
		lock_order::{self, LockKey, LockMode, LockResource},
		native,
	},
	federation::Federation,
	store::Store,
};
use aidash_domain::{memory::*, registry::EntityRef};
use reinhardt::{
	injectable,
	query::{Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone)]
pub struct NativeMemory {
	runtime: Federation,
}
#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> NativeMemory {
	NativeMemory { runtime }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateParticipant {
	pub agent: EntityRef,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpgradeParticipant {
	pub agent: EntityRef,
	pub expected_revision: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Participant {
	pub id: Uuid,
	pub bank: Bank,
	pub agent: EntityRef,
	pub revision: i64,
}

/// Closed authority snapshot opened in fresh short-lived transactions per
/// Memory Read/Write phase so no database transaction spans a provider call
/// (ADR 0234).
pub(crate) struct SavedLease {
	pub authority: serde_json::Value,
	pub proof: bool,
	/// `None` for a lease that no Subject's authority limits.
	pub posture: Option<Posture>,
	/// The browser sign-in of the caller. Every phase needs it to be current.
	session: Option<HttpSession>,
	unconfirmed: std::sync::Mutex<aidash_domain::unconfirmed::Tally>,
}

impl SavedLease {
	pub(crate) fn from_scoped(lease: &mut Lease<'_>) -> Result<Self> {
		Ok(Self {
			authority: lease.saved()?,
			proof: lease.proof(),
			posture: lease.access().map(|access| access.posture()),
			session: lease
				.access()
				.and_then(|access| access.identity.http_session.clone()),
			unconfirmed: std::sync::Mutex::new(aidash_domain::unconfirmed::Tally::new()),
		})
	}

	/// Save the authority of `access` and end its transaction.
	pub(crate) async fn from_access(mut access: Access) -> Result<Self> {
		let saved = Self::from_scoped(&mut Lease::Inherited(&mut access));
		access.finish(saved).await
	}

	/// Work as the caller that saved this lease did, not as the worker a saved
	/// job is restored as.
	async fn resume(&self, lease: &mut Lease<'_>) -> Result<()> {
		if let (Some(posture), Some(access)) = (&self.posture, lease.access()) {
			access.resume_posture(posture).await?;
		}
		Ok(())
	}

	pub(crate) async fn scoped<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		thread: Uuid,
		work: impl for<'l, 'a> AsyncFnOnce(&'l mut Lease<'a>) -> Result<T>,
	) -> Result<T> {
		let work = async |lease: &mut Lease<'_>| {
			self.resume(lease).await?;
			let result = work(lease).await;
			self.drain(lease);
			result
		};
		Lease::scoped_resume(
			outside,
			store,
			self.authority.clone(),
			self.session.clone(),
			thread,
			self.proof,
			work,
		)
		.await
	}

	pub(crate) fn scoped_boxed<'o, T: Send + 'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		store: &'o Store,
		thread: Uuid,
		work: impl for<'l, 'a> FnOnce(
			&'l mut Lease<'a>,
			aidash_application::outside_tx::Within<'a, 'o>,
		) -> futures_util::future::BoxFuture<'l, Result<T>>
		+ Send
		+ 'o,
	) -> futures_util::future::BoxFuture<'o, Result<T>> {
		Lease::scoped_resume_boxed(
			outside,
			store,
			self.authority.clone(),
			self.session.clone(),
			thread,
			self.proof,
			move |lease, within| {
				Box::pin(async move {
					self.resume(lease).await?;
					let result = work(lease, within).await;
					self.drain(lease);
					result
				})
			},
		)
	}

	pub(crate) fn drain(&self, lease: &mut Lease<'_>) {
		let tally = lease.take_unconfirmed();
		if !tally.is_empty() {
			self.unconfirmed.lock().unwrap().merge(tally);
		}
	}

	pub(crate) fn take_unconfirmed(&self) -> aidash_domain::unconfirmed::Tally {
		std::mem::take(&mut *self.unconfirmed.lock().unwrap())
	}
}

pub(crate) fn request_id(run: Uuid, key: &str) -> Result<Uuid> {
	let digest =
		aidash_domain::semantic::indexing::content_digest(&serde_json::to_string(&(run, key))?);
	let mut bytes = [0u8; 16];
	for (index, byte) in bytes.iter_mut().enumerate() {
		*byte = u8::from_str_radix(&digest[index * 2..index * 2 + 2], 16)
			.map_err(|_| Error::Invalid("memory request identity".into()))?;
	}
	Ok(Uuid::from_bytes(bytes))
}
/// Role configuration comes from the immutable definition, never an installation overlay.
pub(crate) async fn definition(
	lease: &mut Lease<'_>,
	tenant: &str,
	reference: &EntityRef,
	kind: &str,
) -> Result<crate::registry::Entry> {
	if lease
		.tx()
		.scope()
		.and_then(|scope| scope.tenant_name())
		.is_some_and(|scope| scope.as_ref() != tenant)
	{
		return Err(Error::Forbidden);
	}
	let entry = if crate::database::gateway_locks::deployment(lease.tx()) {
		crate::apps::registry::models::Definition::read_of(
			&mut **lease.tx(),
			tenant,
			&reference.id,
			&reference.version,
		)
		.await?
	} else {
		crate::apps::registry::models::Definition::read_in(
			&mut **lease.tx(),
			&reference.id,
			&reference.version,
		)
		.await?
	};
	if entry.kind != kind {
		return Err(Error::Invalid(format!("memory role requires {kind}")));
	}
	if !aidash_application::registry::system::is_builtin(&entry)
		&& let Some(access) = lease.access()
	{
		let permitted =
			crate::authorization::catalog::entry(access, reference, "registry.read").await?;
		if permitted.config != entry.config {
			return Err(Error::Conflict(
				"memory roles require immutable Registry definitions".into(),
			));
		}
	}
	Ok(entry)
}
pub(crate) async fn policy(
	lease: &mut Lease<'_>,
	tenant: &str,
	provider: &EntityRef,
) -> Result<Policy> {
	let entry = definition(lease, tenant, provider, "memory").await?;
	let config: ProviderConfig = serde_json::from_value(entry.config)?;
	config.policy.validate()?;
	Ok(config.policy)
}
pub(crate) async fn scope(
	store: &Store,
	lease: &mut Lease<'_>,
	bank: &Bank,
	action: &str,
) -> Result<()> {
	bank.validate()?;
	if aidash_domain::nodes::deployment_of(&bank.home) != store.deployment {
		return Err(Error::Forbidden);
	}
	let node: Option<String> = native::query_scalar(
		&Query::select()
			.column(("threads", "node"))
			.from(Alias::new("authorization_threads"))
			.inner_join(
				Alias::new("threads"),
				Expr::col(("authorization_threads", "thread_id")).equals(("threads", "id")),
			)
			.and_where(Expr::col(("threads", "id")).eq(Expr::value(bank.thread)))
			.and_where(Expr::col(("threads", "deleted_at")).is_null())
			.and_where(
				Expr::col(("authorization_threads", "tenant")).eq(Expr::value(bank.tenant.clone())),
			)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **lease.tx())
	.await?;
	let Some(node) = node else {
		return Err(Error::Forbidden);
	};
	let home = store
		.deployment
		.node(aidash_domain::nodes::NodeName::parse(&node)?)
		.to_string();
	if bank.home != home {
		return Err(Error::Forbidden);
	}
	units::authorize(lease, bank, action).await
}

/// Built-in Memory is the only memory provider (ADR 0242).
pub(crate) fn require_builtin(provider: &EntityRef) -> Result<()> {
	use aidash_domain::registry::bindings::memory_defaults;
	if provider.id != memory_defaults::MEMORY_ID || provider.version != memory_defaults::VERSION {
		return Err(Error::Invalid(
			"only the built-in memory provider is available".into(),
		));
	}
	Ok(())
}

/// An explicit version upgrade retains the same logical identity. Changing the
/// Agent definition ID is a clone and must create a fresh participant instead.
pub async fn upgrade_participant(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	bank: Bank,
	input: UpgradeParticipant,
) -> Result<Participant> {
	if input.expected_revision < 1 || input.expected_revision >= i64::MAX - 1 {
		return Err(Error::Invalid("invalid participant revision".into()));
	}
	let id = bank
		.participant
		.ok_or_else(|| Error::Invalid("shared memory has no Agent participant".into()))?;
	Lease::scoped(outside, store, actor, bank.thread, async |lease| {
		repository::lock_thread(lease, bank.thread, true).await?;
		let accepted = definition(lease, &bank.tenant, &input.agent, "agent").await?;
		let configuration = super::super::repositories::bindings::configuration(
			lease,
			&bank.tenant,
			&accepted,
			store.deployment.as_str(),
		)
		.await?;
		if let Some(provider) = &configuration.memory {
			require_builtin(provider)?;
			policy(lease, &bank.tenant, provider).await?;
		}
		// The bank (2660) comes before its participant (2730), which `scope`
		// would otherwise share first.
		if let Some(bank_id) = repository::bank_id(lease, &bank, false).await? {
			repository::claim_bank_by_id(lease, bank_id).await?;
		}
		let mut participant_query = Query::select();
		participant_query
			.columns(["agent_id", "revision"].map(Alias::new))
			.from(Alias::new("memory_participants"))
			.and_where(Expr::col("id").eq(Expr::value(id)));
		let row = lock_order::query_one(
			lease.tx().as_mut(),
			LockResource::MemoryParticipants,
			vec![LockKey::Uuid(id)],
			LockMode::Update,
			None,
			participant_query,
		)
		.await?;
		scope(store, lease, &bank, "memory.participant.manage").await?;
		if row.try_get::<String>("agent_id")? != input.agent.id
			|| row.try_get::<i64>("revision")? != input.expected_revision
		{
			return Err(Error::Conflict(
				"participant definition or revision changed".into(),
			));
		}
		let revision = input.expected_revision + 1;
		lock_order::execute_update_for(
			lease.tx().as_mut(),
			LockResource::MemoryParticipants,
			vec![LockKey::Uuid(id)],
			false,
			|update| {
				update
					.value_expr(
						Alias::new("agent_version"),
						Expr::value(&input.agent.version),
					)
					.value_expr(Alias::new("revision"), Expr::value(revision))
					.and_where(Expr::col("id").eq(Expr::value(id)));
			},
		)
		.await?;
		Ok(Participant {
			id,
			bank,
			agent: input.agent,
			revision,
		})
	})
	.await
}

/// Home issues a fresh participant identity. Agent names, definition versions and
/// processes never select an existing bank or inherit another participant's authority.
pub async fn create_participant(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	thread: Uuid,
	input: CreateParticipant,
) -> Result<Participant> {
	Lease::scoped(outside, store, actor, thread, async |lease| {
		repository::lock_thread(lease, thread, true).await?;
		lease.thread(thread, "memory.participant.manage").await?;
		let tenant: String = native::query_scalar(
			&Query::select()
				.column(Alias::new("tenant"))
				.from(Alias::new("authorization_threads"))
				.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **lease.tx())
		.await?;
		let node: String = native::query_scalar(
			&Query::select()
				.column(Alias::new("node"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").eq(Expr::value(thread)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **lease.tx())
		.await?;
		let accepted = definition(lease, &tenant, &input.agent, "agent").await?;
		let configuration = super::super::repositories::bindings::configuration(
			lease,
			&tenant,
			&accepted,
			store.deployment.as_str(),
		)
		.await?;
		if let Some(provider) = &configuration.memory {
			require_builtin(provider)?;
		}
		let principal = lease.saved()?["subject"]
			.as_str()
			.ok_or(Error::Forbidden)?
			.to_owned();
		let id = Uuid::now_v7();
		let bank = Bank {
			home: format!("{}/{node}", store.deployment),
			tenant,
			thread,
			participant: Some(id),
		};
		bank.validate()?;
		lock_order::execute_fresh_row(
			lease.tx().as_mut(),
			LockResource::MemoryParticipants,
			LockKey::Uuid(id),
			None,
			|insert| {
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
							.expr(Expr::value(&bank.home))
							.expr(Expr::value(&bank.tenant))
							.expr(Expr::value(thread))
							.expr(Expr::value(principal))
							.expr(Expr::value(&input.agent.id))
							.expr(Expr::value(&input.agent.version))
							.expr(Expr::value(1_i64))
							.expr(Expr::value(false))
							.to_owned(),
					);
			},
		)
		.await?;
		repository::bank_id(lease, &bank, true).await?;
		Ok(Participant {
			id,
			bank,
			agent: input.agent,
			revision: 1,
		})
	})
	.await
}

impl NativeMemory {
	pub async fn upgrade(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		thread: Uuid,
		participant: Uuid,
		input: UpgradeParticipant,
	) -> Result<Participant> {
		let bank = Lease::scoped(
			outside,
			&self.runtime.store,
			&actor,
			thread,
			async |lease| {
				let row = native::query(
					&Query::select()
						.columns(["home", "tenant", "thread_id"].map(Alias::new))
						.from(Alias::new("memory_participants"))
						.and_where(Expr::col("id").eq(Expr::value(participant)))
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **lease.tx())
				.await?
				.ok_or(Error::Forbidden)?;
				let bank = Bank {
					home: row.try_get("home")?,
					tenant: row.try_get("tenant")?,
					thread: row.try_get("thread_id")?,
					participant: Some(participant),
				};
				if bank.thread != thread {
					return Err(Error::Forbidden);
				}
				Ok(bank)
			},
		)
		.await?;
		upgrade_participant(outside, &self.runtime.store, &actor, bank, input).await
	}
	pub async fn participant(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		thread: Uuid,
		input: CreateParticipant,
	) -> Result<Participant> {
		create_participant(outside, &self.runtime.store, &actor, thread, input).await
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssignedParticipant {
	pub participant_id: Uuid,
	pub participant_revision: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssignmentChange {
	pub task_revision: i64,
	pub expected: Option<AssignedParticipant>,
	pub target: Option<AssignedParticipant>,
}
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TaskAssignment {
	pub task_revision: i64,
	pub participant: Option<AssignedParticipant>,
}

pub async fn task_assignment(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	thread: Uuid,
	task: Uuid,
) -> Result<TaskAssignment> {
	Lease::scoped(outside, store, actor, thread, async |lease| {
		lease.thread(thread, "thread.read").await?;
		let mut task_query = Query::select();
		task_query
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)));
		let record: crate::domain::Task = lock_order::queries::query_optional_record(
			lease.tx().as_mut(),
			LockResource::Tasks,
			vec![LockKey::Uuid(task)],
			LockMode::Share,
			None,
			task_query,
		)
		.await?
		.ok_or(Error::Forbidden)?;
		if let Some(access) = lease.access() {
			let resource = access.task_resource(&record).await?;
			access.require(&resource, "task.read").await?;
		}
		let mut participant_query = Query::select();
		participant_query
			.columns(["participant_id", "participant_revision"].map(Alias::new))
			.from(Alias::new("memory_task_participants"))
			.and_where(Expr::col("task_id").eq(Expr::value(task)));
		let participant = lock_order::query_optional(
			lease.tx().as_mut(),
			LockResource::MemoryTaskParticipants,
			vec![LockKey::Uuid(task)],
			LockMode::Share,
			None,
			participant_query,
			None,
		)
		.await?
		.map(|row| -> Result<_> {
			Ok(AssignedParticipant {
				participant_id: row.try_get("participant_id")?,
				participant_revision: row.try_get("participant_revision")?,
			})
		})
		.transpose()?;
		if let Some(assigned) = &participant {
			let row = native::query(
				&Query::select()
					.columns(["home", "tenant", "thread_id"].map(Alias::new))
					.from(Alias::new("memory_participants"))
					.and_where(Expr::col("id").eq(Expr::value(assigned.participant_id)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(&mut **lease.tx())
			.await?;
			scope(
				store,
				lease,
				&Bank {
					home: row.try_get("home")?,
					tenant: row.try_get("tenant")?,
					thread: row.try_get("thread_id")?,
					participant: Some(assigned.participant_id),
				},
				"memory.read",
			)
			.await?;
		}
		Ok(TaskAssignment {
			task_revision: record.revision,
			participant,
		})
	})
	.await
}
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ParticipantPage {
	pub items: Vec<Participant>,
	pub next: Option<Uuid>,
}

pub async fn participants(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	thread: Uuid,
	after: Option<Uuid>,
) -> Result<ParticipantPage> {
	Lease::scoped(outside, store, actor, thread, async |lease| {
		lease.thread(thread, "thread.read").await?;
		let mut query = Query::select();
		query
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("memory_participants"))
			.and_where(crate::database::scope::in_deployment(
				"home",
				store.deployment.as_str(),
			))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(Expr::col("deleted").eq(false))
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
			.limit(101);
		if let Some(after) = after {
			query.and_where(Expr::col("id").gt(Expr::value(after)));
		}
		let rows = native::query(&query.to_string(PostgresQueryBuilder))
			.fetch_all(&mut **lease.tx())
			.await?;
		let next = if rows.len() > 100 {
			Some(rows[99].try_get("id")?)
		} else {
			None
		};
		let mut items = vec![];
		for row in rows.into_iter().take(100) {
			let id = row.try_get("id")?;
			let bank = Bank {
				home: row.try_get("home")?,
				tenant: row.try_get("tenant")?,
				thread,
				participant: Some(id),
			};
			match scope(store, lease, &bank, "memory.read").await {
				Err(Error::Forbidden | Error::ForbiddenBecause(_)) => continue,
				result => result?,
			}
			items.push(Participant {
				id,
				bank,
				agent: EntityRef {
					id: row.try_get("agent_id")?,
					version: row.try_get("agent_version")?,
				},
				revision: row.try_get("revision")?,
			});
		}
		Ok(ParticipantPage { items, next })
	})
	.await
}

/// Only a person assigns a participant: memory a Run holds is not its to move.
fn require_person(lease: &mut Lease<'_>) -> Result<()> {
	if let Some(access) = lease.access() {
		let subject = access
			.snapshot
			.bundle
			.subjects
			.get(&access.identity.subject)
			.ok_or(Error::Forbidden)?;
		if subject.kind != aidash_domain::policy::SubjectKind::User
			|| access.read_run.is_some()
			|| access.read_grant.is_some()
			|| access.subjects.iter().any(|id| {
				access
					.snapshot
					.bundle
					.subjects
					.get(id)
					.is_some_and(|subject| {
						subject.kind == aidash_domain::policy::SubjectKind::Agent
					})
			}) {
			return Err(Error::Forbidden);
		}
	}
	Ok(())
}

pub async fn assign_participant(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	actor: &Actor,
	thread: Uuid,
	task: Uuid,
	input: AssignmentChange,
) -> Result<Option<AssignedParticipant>> {
	Lease::scoped(outside, store, actor, thread, async |lease| {
		require_person(lease)?;
		repository::lock_thread(lease, thread, true).await?;
		lease.thread(thread, "memory.participant.manage").await?;
		let mut task_query = Query::select();
		task_query
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)));
		let task_row: crate::domain::Task = lock_order::queries::query_optional_record(
			lease.tx().as_mut(),
			LockResource::Tasks,
			vec![LockKey::Uuid(task)],
			LockMode::Update,
			None,
			task_query,
		)
		.await?
		.ok_or(Error::Forbidden)?;
		if task_row.revision != input.task_revision
			|| task_row.status != aidash_domain::TaskStatus::Open
		{
			return Err(Error::Conflict(
				"participant assignment requires the observed open Task revision".into(),
			));
		}
		if let Some(access) = lease.access() {
			let resource = access.task_resource(&task_row).await?;
			access.require(&resource, "task.claim").await?;
		}
		let mut prior_query = Query::select();
		prior_query
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("memory_task_participants"))
			.and_where(Expr::col("task_id").eq(Expr::value(task)));
		let prior = lock_order::query_optional(
			lease.tx().as_mut(),
			LockResource::MemoryTaskParticipants,
			vec![LockKey::Uuid(task)],
			LockMode::Update,
			None,
			prior_query,
			None,
		)
		.await?
		.map(|row| -> Result<_> {
			Ok(AssignedParticipant {
				participant_id: row.try_get("participant_id")?,
				participant_revision: row.try_get("participant_revision")?,
			})
		})
		.transpose()?;
		if prior != input.expected && prior != input.target {
			return Err(Error::Conflict(
				"observed participant assignment changed".into(),
			));
		}
		if let Some(target) = &input.target {
			let mut target_query = Query::select();
			target_query
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(Alias::new("memory_participants"))
				.and_where(Expr::col("id").eq(Expr::value(target.participant_id)));
			let row = lock_order::query_optional(
				lease.tx().as_mut(),
				LockResource::MemoryParticipants,
				vec![LockKey::Uuid(target.participant_id)],
				LockMode::Share,
				None,
				target_query,
				None,
			)
			.await?
			.ok_or(Error::Forbidden)?;
			let bank = Bank {
				home: row.try_get("home")?,
				tenant: row.try_get("tenant")?,
				thread: row.try_get("thread_id")?,
				participant: Some(target.participant_id),
			};
			if bank.thread != thread {
				return Err(Error::Forbidden);
			}
			scope(store, lease, &bank, "memory.participant.use").await?;
			if row.try_get::<i64>("revision")? != target.participant_revision {
				return Err(Error::Conflict(
					"logical participant revision changed".into(),
				));
			}
		}
		if prior == input.target {
			return Ok(input.target);
		}
		native::query(
			&Query::delete()
				.from_table(Alias::new("memory_task_participants"))
				.and_where(Expr::col("task_id").eq(Expr::value(task)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **lease.tx())
		.await?;
		if let Some(target) = &input.target {
			native::query(
				&Query::insert()
					.into_table(Alias::new("memory_task_participants"))
					.columns(
						[
							"task_id",
							"participant_id",
							"participant_revision",
							"tenant",
						]
						.map(Alias::new),
					)
					.from_subquery(
						Query::select()
							.expr(Expr::value(task))
							.expr(Expr::value(target.participant_id))
							.expr(Expr::value(target.participant_revision))
							.expr(crate::database::scope::tenant_of("tasks", "id", task))
							.to_owned(),
					)
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **lease.tx())
			.await?;
		}
		Ok(input.target)
	})
	.await
}
impl NativeMemory {
	pub async fn assignment(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		thread: Uuid,
		task: Uuid,
	) -> Result<TaskAssignment> {
		task_assignment(outside, &self.runtime.store, &actor, thread, task).await
	}
	pub async fn participants(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		thread: Uuid,
		after: Option<Uuid>,
	) -> Result<ParticipantPage> {
		participants(outside, &self.runtime.store, &actor, thread, after).await
	}
	pub async fn assign(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		thread: Uuid,
		task: Uuid,
		input: AssignmentChange,
	) -> Result<Option<AssignedParticipant>> {
		assign_participant(outside, &self.runtime.store, &actor, thread, task, input).await
	}
}
