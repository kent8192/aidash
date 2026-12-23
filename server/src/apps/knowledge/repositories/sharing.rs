//! Tenant-controlled reach of built-in cross-Run memory.
mod requester;
use crate::database::lock_order::{self, GatewayLock, LockKey, LockMode, LockResource};
use crate::{Error, Result, database::native};
use aidash_domain::memory::{Bank, RecallAudience, SharingScope};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
pub(crate) use requester::may_read;
use uuid::Uuid;

pub(crate) async fn get(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<(SharingScope, i64)> {
	if !lock_order::gateway_found(tx, GatewayLock::Tenant(tenant.to_owned())).await? {
		return Err(Error::NotFound("tenant".into()));
	}
	let mut settings = scope_query(tenant);
	if !lock_order::gateway_found(tx, GatewayLock::Sharing(tenant.to_owned())).await? {
		settings.and_where(Expr::value(false));
	}
	scope_of(
		native::query(&settings.to_string(PostgresQueryBuilder))
			.fetch_optional(tx)
			.await?,
	)
}

pub(crate) async fn for_lease(
	lease: &mut super::access::Lease<'_>,
	tenant: &str,
) -> Result<(SharingScope, i64)> {
	lock_tenant(lease.tx(), tenant).await?;
	let direct = crate::database::gateway_locks::deployment(lease.tx());
	lock_scope(lease.tx(), tenant, direct).await
}

/// Keep the Tenant (rank 160) while its scope is read. A bank's row names it,
/// so later locks may be held already.
async fn lock_tenant(tx: &mut native::Transaction, tenant: &str) -> Result<()> {
	if !crate::database::gateway_locks::deployment(tx) {
		return if lock_order::gateway_found_late(
			tx.as_mut(),
			GatewayLock::Tenant(tenant.to_owned()),
		)
		.await?
		{
			Ok(())
		} else {
			Err(Error::NotFound("tenant".into()))
		};
	}
	let mut query = Query::select();
	query
		.column(Alias::new("name"))
		.from(Alias::new("tenants"))
		.and_where(Expr::col("name").eq(tenant));
	let keys = vec![LockKey::Text(tenant.to_owned())];
	let behavior = lock_order::late(tx, LockResource::Tenants, &keys);
	lock_order::query_one(
		tx.as_mut(),
		LockResource::Tenants,
		keys,
		LockMode::KeyShare,
		behavior,
		query,
	)
	.await?;
	Ok(())
}

/// Lock and read `memory_tenant_scope` (rank 2640) assuming the caller has
/// already locked `tenants` (rank 160).
pub(crate) async fn lock_scope(
	tx: &mut native::Transaction,
	tenant: &str,
	direct: bool,
) -> Result<(SharingScope, i64)> {
	let mut settings = scope_query(tenant);
	let row = if direct {
		let keys = vec![LockKey::Text(tenant.to_owned())];
		let behavior = lock_order::late(tx, LockResource::MemoryTenantScope, &keys);
		lock_order::query_optional(
			tx.as_mut(),
			LockResource::MemoryTenantScope,
			keys,
			LockMode::Share,
			behavior,
			settings,
			None,
		)
		.await?
	} else {
		if !lock_order::gateway_found_late(tx.as_mut(), GatewayLock::Sharing(tenant.to_owned()))
			.await?
		{
			settings.and_where(Expr::value(false));
		}
		native::query(&settings.to_string(PostgresQueryBuilder))
			.fetch_optional(&mut **tx)
			.await?
	};
	scope_of(row)
}

fn scope_query(tenant: &str) -> reinhardt::query::SelectStatement {
	let mut settings = Query::select();
	settings
		.columns(["scope", "revision"].map(Alias::new))
		.from(Alias::new("memory_tenant_scope"))
		.and_where(Expr::col("tenant").eq(tenant));
	settings
}
fn scope_of(row: Option<native::Row>) -> Result<(SharingScope, i64)> {
	match row {
		Some(row) => Ok((
			from_stored(&row.try_get::<String>("scope")?)?,
			row.try_get("revision")?,
		)),
		None => Ok((SharingScope::default(), 0)),
	}
}

/// The stored name of a scope. `memory_scope_valid` keeps the Thread scope's
/// pre-#1008 name `workspace` (ADR 0140), so the row never changes meaning.
fn stored(scope: SharingScope) -> &'static str {
	match scope {
		SharingScope::Thread => "workspace",
		SharingScope::TenantAgent => "tenant_agent",
	}
}

fn from_stored(value: &str) -> Result<SharingScope> {
	match value {
		"workspace" => Ok(SharingScope::Thread),
		"tenant_agent" => Ok(SharingScope::TenantAgent),
		_ => Err(Error::Invalid("invalid memory scope".into())),
	}
}

pub(crate) async fn set(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	scope: SharingScope,
	expected: i64,
) -> Result<i64> {
	let mut tenant_lock = Query::select();
	tenant_lock
		.column(Alias::new("name"))
		.from(Alias::new("tenants"))
		.and_where(Expr::col("name").eq(tenant));
	lock_order::query_one(
		tx,
		LockResource::Tenants,
		vec![LockKey::Text(tenant.to_owned())],
		LockMode::Update,
		None,
		tenant_lock,
	)
	.await?;
	let (_, current) = get(tx, tenant).await?;
	if current != expected || current < 0 || current == i64::MAX {
		return Err(Error::Conflict("memory scope revision changed".into()));
	}
	let revision = current + 1;
	let value = stored(scope);
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_tenant_scope"))
			.columns(["tenant", "scope", "revision", "updated_at"].map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value(tenant))
					.expr(Expr::value(value))
					.expr(Expr::value(revision))
					.expr(Expr::value(chrono::Utc::now()))
					.to_owned(),
			)
			.on_conflict(
				OnConflict::column(Alias::new("tenant"))
					.update_columns(["scope", "revision", "updated_at"].map(Alias::new))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(revision)
}

/// A published bank can be discovered within the Node where its Thread lives.
pub(crate) fn node_published(bank: &Bank, home: &str, tenant: &str) -> bool {
	bank.home == home && bank.tenant == tenant && bank.participant.is_none()
}

/// Published banks from a different Node still require the Run's current
/// Tenant and NODE_USE authority. Thread and source ACLs are checked separately.
pub(crate) async fn can_read_published_node(
	lease: &mut super::access::Lease<'_>,
	bank: &Bank,
	from_home: &str,
	tenant: &str,
) -> Result<bool> {
	if bank.tenant != tenant || bank.participant.is_some() {
		return Ok(false);
	}
	if bank.home == from_home {
		return Ok(true);
	}
	let target = aidash_domain::nodes::NodeAddress::parse(&bank.home)?;
	let Some(access) = lease.access() else {
		return Ok(false);
	};
	if access.identity.tenant != tenant || target.deployment.as_str() != access.node_id {
		return Ok(false);
	}
	let resource = match access.node_resource(&target.node).await {
		Ok(resource) => resource,
		Err(Error::Forbidden | Error::ForbiddenBecause(_) | Error::NotFound(_)) => {
			return Ok(false);
		}
		Err(error) => return Err(error),
	};
	access
		.decide(
			&resource,
			aidash_domain::identity::tenant_administration::NODE_USE,
		)
		.await
}

/// Ownership of a foreign bank is proven from all leaves; a derived Unit
/// inherits both its sources' audience and its own admission boundary.
///
/// A Node's shared bank (ADR 0196) is the other audience: every Agent on the
/// Node recalls it, whatever the Tenant's scope, except that a fact from a
/// Duty's Run stays with that Duty (ADR 0173). A fact with a source Thread
/// still needs the requester's read of that Thread; one learned only from
/// Drive files has none, so the files' own access decides.
pub(crate) struct Reader<'a> {
	agent: &'a str,
	audience: RecallAudience,
	node_shared: bool,
	/// The requester may read the bank's Thread. Every Thread-bound source of
	/// a fact in the bank is in that Thread (`units::current_for_run`).
	thread_read: bool,
}

impl<'a> Reader<'a> {
	pub(crate) async fn for_bank(
		lease: &mut super::access::Lease<'_>,
		bank: &aidash_domain::memory::Bank,
		run: &'a aidash_domain::RunMetadata,
	) -> Result<Self> {
		Self::for_bank_with_scopes(lease, bank, run, None).await
	}

	pub(crate) async fn for_bank_with_scopes(
		lease: &mut super::access::Lease<'_>,
		bank: &aidash_domain::memory::Bank,
		run: &'a aidash_domain::RunMetadata,
		preloaded_scopes: Option<&std::collections::BTreeMap<String, (SharingScope, i64)>>,
	) -> Result<Self> {
		let local = bank.thread == run.thread_id;
		// Lock Tenants (160) before `may_read` locks Threads (1560) /
		// AuthorizationThreads (1570) so `for_lease` after `may_read` only
		// acquires MemoryTenantScope (2640).
		if !local {
			lock_tenant(lease.tx(), &bank.tenant).await?;
		}
		let thread_read = may_read(lease, run.thread_id, bank).await?;
		// Only a shared bank of another Thread can hold a fact without a
		// source Thread; `permits` admits nothing else from it.
		if !thread_read && (local || bank.participant.is_some()) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ThreadVisibilityDenied,
			));
		}
		let (scope, revision) = if local {
			(SharingScope::default(), 0)
		} else if let Some(pair) = preloaded_scopes.and_then(|m| m.get(&bank.tenant)).copied() {
			pair
		} else {
			for_lease(lease, &bank.tenant).await?
		};
		let duty: Option<Uuid> = if local {
			None
		} else {
			run_duty(lease, run, &bank.tenant).await?
		};
		Ok(Self {
			agent: &run.agent_id,
			audience: RecallAudience {
				scope,
				same_thread: local,
				duty,
				legacy_agent_sharing: revision > 0 && run.home_node == bank.home,
			},
			node_shared: !local && node_published(bank, &run.home_node, &bank.tenant),
			thread_read,
		})
	}
	/// Also admit the shared bank of another Node of the Tenant that the
	/// Run's identity may use: one a query explicitly selected, or a read of
	/// one that is replayed (ADR 0196).
	pub(crate) async fn with_published_node(
		mut self,
		lease: &mut super::access::Lease<'_>,
		bank: &Bank,
		run: &aidash_domain::RunMetadata,
	) -> Result<Self> {
		if !self.audience.same_thread && !self.node_shared {
			self.node_shared =
				can_read_published_node(lease, bank, &run.home_node, &bank.tenant).await?;
		}
		Ok(self)
	}
	pub(crate) async fn permits(
		&self,
		lease: &mut super::access::Lease<'_>,
		unit: &aidash_domain::memory::Unit,
		bound: usize,
	) -> Result<bool> {
		// `for_bank` refused a bank in the requesting Thread that its
		// requester may not read.
		if self.audience.same_thread {
			return Ok(true);
		}
		if self.node_shared {
			return self.node_sources(lease, unit, bound).await;
		}
		if !self.thread_read {
			return Ok(false);
		}
		let scoped = request_scoped(lease, unit.id).await?;
		if !scoped && !self.audience.admits_legacy() {
			return Ok(false);
		}
		self.provenance(lease, unit, bound, scoped).await
	}
	/// A fact in a Node's shared bank (ADR 0196) needs no Agent or scope, but
	/// every Run it cites must be outside any other Duty (ADR 0173), and
	/// without the requester's read of the bank's Thread only sources outside
	/// every Thread (Drive files) may support it.
	async fn node_sources(
		&self,
		lease: &mut super::access::Lease<'_>,
		unit: &aidash_domain::memory::Unit,
		bound: usize,
	) -> Result<bool> {
		use aidash_domain::memory::Evidence;
		use std::collections::{BTreeSet, VecDeque};
		let mut pending: VecDeque<_> = unit.content.evidence.iter().cloned().collect();
		let mut seen = BTreeSet::new();
		let mut visits = 0usize;
		let mut threadless = false;
		while let Some(source) = pending.pop_front() {
			visits += 1;
			if visits > bound {
				return Err(Error::Invalid(
					"memory sharing provenance exceeds its bound".into(),
				));
			}
			if let Evidence::Unit { id, .. } = source {
				if seen.insert(id) {
					let Some(source) = super::units::load(lease, id, false).await? else {
						return Ok(false);
					};
					pending.extend(source.content.evidence);
				}
				continue;
			}
			if source.threadless() {
				threadless = true;
				continue;
			}
			if !self.thread_read {
				return Ok(false);
			}
			let Some(run) = source.run_id() else { continue };
			let owner = native::query(
				&Query::select()
					.columns(["task_id", "thread_id"].map(Alias::new))
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("id").eq(Expr::value(run)))
					.and_where(Expr::col("tenant").eq(unit.bank.tenant.as_str()))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **lease.tx())
			.await?;
			let Some(owner) = owner else { return Ok(false) };
			let source_duty = task_duty(
				lease,
				owner.try_get("task_id")?,
				owner.try_get("thread_id")?,
				&unit.bank.tenant,
			)
			.await?;
			if !self.audience.permits_node_shared(source_duty) {
				return Ok(false);
			}
		}
		Ok(self.thread_read || threadless)
	}
	async fn provenance(
		&self,
		lease: &mut super::access::Lease<'_>,
		unit: &aidash_domain::memory::Unit,
		bound: usize,
		scoped: bool,
	) -> Result<bool> {
		use aidash_domain::memory::Evidence;
		use std::collections::{BTreeSet, VecDeque};
		let mut pending: VecDeque<_> = unit
			.content
			.evidence
			.iter()
			.cloned()
			.map(|source| (source, scoped))
			.collect();
		let mut seen = BTreeSet::new();
		let mut visits = 0usize;
		let mut has_run = false;
		while let Some((source, scoped)) = pending.pop_front() {
			visits += 1;
			if visits > bound {
				return Err(Error::Invalid(
					"memory sharing provenance exceeds its bound".into(),
				));
			}
			match source {
				Evidence::JournalRange { run_id, .. } => {
					has_run = true;
					let owner = native::query(
						&Query::select()
							.column(("task_executions", "agent_id"))
							.column(("task_executions", "task_id"))
							.from(Alias::new("task_executions"))
							.and_where(Expr::col(("task_executions", "id")).eq(Expr::value(run_id)))
							.and_where(
								Expr::col(("task_executions", "thread_id"))
									.eq(Expr::value(unit.bank.thread)),
							)
							.and_where(
								Expr::col(("task_executions", "tenant"))
									.eq(unit.bank.tenant.as_str()),
							)
							.to_string(PostgresQueryBuilder),
					)
					.fetch_optional(&mut **lease.tx())
					.await?;
					let Some(owner) = owner else { return Ok(false) };
					let source_duty = task_duty(
						lease,
						owner.try_get("task_id")?,
						unit.bank.thread,
						&unit.bank.tenant,
					)
					.await?;
					let allowed = self.audience.permits(
						scoped,
						owner.try_get::<String>("agent_id")? == self.agent,
						source_duty,
					);
					if !allowed {
						return Ok(false);
					}
				}
				Evidence::Unit { bank, id, revision } => {
					if bank != unit.bank {
						return Ok(false);
					}
					if !seen.insert((id, revision, scoped)) {
						continue;
					}
					let Some(source) = super::units::load(lease, id, false).await? else {
						return Ok(false);
					};
					if source.bank != bank || source.revision != revision || !source.visible() {
						return Ok(false);
					}
					let child_scoped = request_scoped(lease, id).await?;
					if !child_scoped && !self.audience.admits_legacy() {
						return Ok(false);
					}
					// A new observation of a legacy source must satisfy both audiences.
					for item in source.content.evidence {
						pending.push_back((item.clone(), child_scoped));
						if scoped != child_scoped {
							pending.push_back((item, scoped));
						}
					}
				}
				_ if self.audience.same_thread => {}
				_ => return Ok(false),
			}
		}
		Ok(has_run || self.audience.same_thread)
	}
}
/// Enforce read access for `unit` and, with `other_nodes`, also admit a shared
/// bank of another Node the Run's identity may use (see [`Reader::with_published_node`]).
pub(crate) async fn require_unit_in_with_scopes(
	lease: &mut super::access::Lease<'_>,
	unit: &aidash_domain::memory::Unit,
	run: &aidash_domain::RunMetadata,
	bound: usize,
	other_nodes: bool,
	preloaded_scopes: Option<&std::collections::BTreeMap<String, (SharingScope, i64)>>,
) -> Result<()> {
	let mut reader = Reader::for_bank_with_scopes(lease, &unit.bank, run, preloaded_scopes).await?;
	if other_nodes {
		reader = reader.with_published_node(lease, &unit.bank, run).await?;
	}
	if !reader.permits(lease, unit, bound).await? {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	Ok(())
}

/// The Duty that owns the requesting Run's Task, if any. A Duty's facts cross
/// every Thread of that Duty even where the Tenant keeps memory per Thread.
pub(crate) async fn run_duty(
	lease: &mut super::access::Lease<'_>,
	run: &aidash_domain::RunMetadata,
	tenant: &str,
) -> Result<Option<Uuid>> {
	task_duty(lease, run.task_id, run.thread_id, tenant).await
}

async fn task_duty(
	lease: &mut super::access::Lease<'_>,
	task: Uuid,
	thread: Uuid,
	tenant: &str,
) -> Result<Option<Uuid>> {
	let card_duty = crate::apps::workspaces::repositories::duties::own_duty(
		Expr::col(("tasks", "thread_id")).into(),
		Expr::col(("tasks", "tenant")).into(),
	);
	Ok(native::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::coalesce(vec![
				Expr::col(("tasks", "duty_id")).into(),
				card_duty,
			]))
			.from("tasks")
			.and_where(Expr::col(("tasks", "id")).eq(Expr::value(task)))
			.and_where(Expr::col(("tasks", "thread_id")).eq(Expr::value(thread)))
			.and_where(Expr::col(("tasks", "tenant")).eq(tenant))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **lease.tx())
	.await?
	.flatten())
}

pub(crate) fn duty_threads(tenant: &str, duty: Uuid) -> reinhardt::query::SelectStatement {
	let cards = Query::select()
		.distinct()
		.column("thread_id")
		.from("tasks")
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
		.to_owned();
	Query::select()
		.column("id")
		.from("threads")
		.and_where(Expr::col("tenant").eq(tenant))
		.cond_where(
			reinhardt::query::Condition::any()
				.add(Expr::col("id").in_subquery(cards.clone()))
				.add(Expr::col("card_thread_id").in_subquery(cards)),
		)
		.to_owned()
}

async fn request_scoped(lease: &mut super::access::Lease<'_>, id: Uuid) -> Result<bool> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("request_scoped"))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **lease.tx())
	.await
}

#[cfg(test)]
mod tests {
	use super::super::access::Lease;
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use crate::apps::knowledge::repositories::fixture::{bounds, setup};
	use aidash_application::tenancy::TEST_FIXTURE;
	use aidash_domain::memory::*;
	use rstest::rstest;
	use uuid::Uuid;

	#[rstest]
	#[tokio::test]
	async fn cross_node_publication_requires_current_node_use_and_never_includes_private_banks(
		#[future] database: DatabaseFixture,
		bounds: Bounds,
	) {
		use crate::apps::identity::repositories::{nodes, tenants::Creator};
		use crate::apps::knowledge::repositories::fixture::administrator;
		use crate::authorization::Authorization;

		let database = database.await;
		let (store, _, thread) = setup(&database, bounds).await;
		let actor = administrator(&store).await;
		let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
		let node = nodes::create(
			&mut *tx,
			"acme",
			"Published Memory",
			false,
			Creator::HostAccess,
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		let origin = store
			.deployment
			.node(aidash_domain::nodes::NodeName::derived("acme"));
		let target = store.deployment.node(node.name);
		let bank = Bank {
			home: target.to_string(),
			tenant: "acme".into(),
			thread,
			participant: None,
		};

		crate::database::run_owner(crate::database::run_root(async |outside| {
			Lease::scoped(outside, &store, &actor, thread, async |lease| {
				assert!(
					can_read_published_node(lease, &bank, &origin.to_string(), "acme")
						.await
						.unwrap()
				);
				let private = Bank {
					participant: Some(Uuid::now_v7()),
					..bank.clone()
				};
				assert!(
					!can_read_published_node(lease, &private, &origin.to_string(), "acme")
						.await
						.unwrap()
				);
				assert!(
					!can_read_published_node(lease, &bank, &origin.to_string(), "other")
						.await
						.unwrap()
				);
				Ok(())
			})
			.await
			.unwrap();
		}))
		.await;

		let policy = serde_json::json!({
			"tenant": "acme",
			"subjects": {"alice": {"kind": "user"}},
			"policies": [
				{"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},
				{"id":"revoke-target","effect":"deny","subjects":{"any":true},"actions":["node.use"],
				 "resources":{"kinds":["node"],"ids":[target.node]}}
			],
		});
		Authorization {
			pool: store.pool.clone(),
		}
		.replace(
			"acme",
			1,
			serde_json::from_value(policy).unwrap(),
			"fixture",
		)
		.await
		.unwrap();
		crate::database::run_owner(crate::database::run_root(async |outside| {
			Lease::scoped(outside, &store, &actor, thread, async |lease| {
				assert!(
					!can_read_published_node(lease, &bank, &origin.to_string(), "acme")
						.await
						.unwrap()
				);
				Ok(())
			})
			.await
			.unwrap();
		}))
		.await;
	}

	#[rstest]
	#[tokio::test]
	async fn tenant_scope_requires_the_same_agent_on_every_provenance_leaf(
		#[future] database: DatabaseFixture,
		bounds: Bounds,
	) {
		let database = database.await;
		let (store, _, thread) = setup(&database, bounds).await;
		let mut runs = Vec::new();
		for agent in ["a", "other-agent"] {
			let task = store
				.create_task(
					&TEST_FIXTURE,
					thread,
					&aidash_domain::NewTask {
						task_model: None,
						title: "source".into(),
						description: "source".into(),
						goal: None,
						requirements: serde_json::json!({}),
						dependencies: vec![],
						parent_id: None,
					},
					"deployment_administrator",
					None,
				)
				.await
				.unwrap();
			let run = Uuid::now_v7();
			let pending = aidash_domain::run_state::encode(
				&aidash_domain::run_state::RunState::Completed(
					aidash_domain::run_state::TerminalState {},
				),
				&aidash_domain::run_state::RecoveryState::default(),
			)
			.unwrap();
			let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
			lock_order::execute_fresh_row(
				tx.as_mut(),
				LockResource::TaskExecutions,
				LockKey::Uuid(run),
				None,
				|insert| {
					insert
						.columns(
							[
								"id",
								"task_id",
								"thread_id",
								"home_node",
								"node",
								"agent_id",
								"agent_version",
								"phase",
								"pending",
								"revision",
								"tenant",
							]
							.map(Alias::new),
						)
						.from_subquery(
							Query::select()
								.expr(Expr::value(run))
								.expr(Expr::value(task.id))
								.expr(Expr::value(thread))
								.expr(Expr::value(
									aidash_domain::nodes::NodeAddress::derived(
										store.deployment.as_str(),
										"acme",
									)
									.to_string(),
								))
								.expr(Expr::value(
									aidash_domain::nodes::NodeName::derived("acme").to_string(),
								))
								.expr(Expr::value(agent))
								.expr(Expr::value("1.0.0"))
								.expr(Expr::value("COMPLETED"))
								.expr(Expr::value(pending))
								.expr(Expr::value(1_i64))
								.expr(Expr::value("acme"))
								.to_owned(),
						);
				},
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
			runs.push(run);
		}
		let bank = Bank {
			home: aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme")
				.to_string(),
			tenant: "acme".into(),
			thread,
			participant: None,
		};
		let mut unit = Unit {
			id: Uuid::now_v7(),
			bank,
			revision: 1,
			content: Content {
				mental_model: None,
				text: "fact".into(),
				kind: Kind::World,
				learning: Learning::Fact,
				verification: Verification::Recorded,
				occurred: None,
				entities: vec![],
				evidence: vec![Evidence::JournalRange {
					run_id: runs[0],
					from_seq: 1,
					through_seq: 1,
				}],
				links: vec![],
			},
			learned_at: chrono::Utc::now(),
			updated_at: chrono::Utc::now(),
			deleted: false,
			stale: false,
			deletion_marks: vec![],
		};
		let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
		crate::database::run_owner(crate::database::run_root(async |outside| {
			super::super::access::Lease::scoped_within(outside, &store, &scope, async |lease| {
				assert_eq!(
					get(&mut **lease.tx(), "acme").await.unwrap().0,
					SharingScope::TenantAgent
				);
				Ok(())
			})
			.await
			.unwrap();
			store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					assert_eq!(
						set(tx.as_mut(), "acme", SharingScope::TenantAgent, 0)
							.await
							.unwrap(),
						1
					);
					Ok(())
				})
				.await
				.unwrap();
			super::super::access::Lease::scoped_within(outside, &store, &scope, async |lease| {
				let audience = RecallAudience {
					scope: SharingScope::TenantAgent,
					same_thread: false,
					legacy_agent_sharing: true,
					duty: None,
				};
				let reader = Reader {
					agent: "a",
					audience,
					node_shared: false,
					thread_read: true,
				};
				let other = Reader {
					agent: "other-agent",
					audience,
					node_shared: false,
					thread_read: true,
				};
				assert!(reader.provenance(lease, &unit, 16, false).await.unwrap());
				assert!(!other.provenance(lease, &unit, 16, false).await.unwrap());
				// A Node's shared bank ignores the Agent, but a Journal range still
				// needs the requester's read of its Thread; Drive files need none.
				let shared = |thread_read| Reader {
					agent: "other-agent",
					audience,
					node_shared: true,
					thread_read,
				};
				assert!(shared(true).permits(lease, &unit, 16).await.unwrap());
				assert!(!shared(false).permits(lease, &unit, 16).await.unwrap());
				let drive = Unit {
					content: Content {
						evidence: vec![Evidence::DriveFile {
							file: aidash_domain::drive::FileEvidence {
								drive_id: Uuid::now_v7(),
								version: 1,
								entry_id: Uuid::now_v7(),
								digest: "d".into(),
							},
						}],
						..unit.content.clone()
					},
					..unit.clone()
				};
				assert!(shared(false).permits(lease, &drive, 16).await.unwrap());
				unit.content.evidence.push(Evidence::JournalRange {
					run_id: runs[1],
					from_seq: 1,
					through_seq: 1,
				});
				assert!(!reader.provenance(lease, &unit, 16, false).await.unwrap());
				Ok(())
			})
			.await
			.unwrap();
		}))
		.await;
	}

	/// A bank with no `memory_bank_settings` row is the initial Built-in
	/// Memory bank. Rechecking a recalled Unit must still prove that the
	/// requesting Thread's owner may read the source Thread.
	#[rstest]
	#[tokio::test]
	async fn a_bank_without_settings_still_requires_the_requester_thread_read(
		#[future] database: DatabaseFixture,
		bounds: Bounds,
	) {
		use chrono::SubsecRound;
		let database = database.await;
		let (store, _, source_thread) = setup(&database, bounds).await;
		let home = aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme")
			.to_string();
		let bank = Bank {
			home: home.clone(),
			tenant: "acme".into(),
			thread: source_thread,
			participant: None,
		};
		// The reader is a different, live Thread owned by alice. A deny on the
		// source Thread makes her read the case the fix must catch. The
		// deployment lease keeps `scope` (the worker's own authority) out of the
		// way, so only `require_unit_in` can refuse.
		let reader = store
			.create_thread(
				&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
				"alice",
				"Reader",
			)
			.await
			.unwrap()
			.id;
		let authorization = crate::authorization::Authorization {
			pool: store.pool.clone(),
		};
		let current = authorization.snapshot("acme").await.unwrap();
		let mut bundle: serde_json::Value = serde_json::to_value(&current.bundle).unwrap();
		bundle["policies"]
			.as_array_mut()
			.unwrap()
			.push(serde_json::json!({
				"id": "hide-source",
				"effect": "deny",
				"subjects": {"ids": ["alice"]},
				"actions": ["thread.read"],
				"resources": {"kinds": ["thread"], "ids": [source_thread]},
			}));
		authorization
			.replace(
				"acme",
				current.revision,
				serde_json::from_value(bundle).unwrap(),
				"fixture",
			)
			.await
			.unwrap();
		crate::database::run_owner(crate::database::run_root(async |outside| {
			super::super::access::Lease::scoped_deployment(
				outside,
				&store,
				aidash_application::tenancy::DeploymentScopeReason::MemoryRecovery,
				async |lease| {
					let bank_id = super::super::native_memory::bank_id(lease, &bank, true)
						.await
						.unwrap()
						.unwrap();
					let mut unit = Unit {
						id: Uuid::now_v7(),
						bank: bank.clone(),
						revision: 1,
						content: Content {
							mental_model: None,
							text: "fact".into(),
							kind: Kind::World,
							learning: Learning::Fact,
							verification: Verification::Recorded,
							occurred: None,
							entities: vec![],
							evidence: vec![Evidence::JournalRange {
								run_id: Uuid::now_v7(),
								from_seq: 1,
								through_seq: 1,
							}],
							links: vec![],
						},
						learned_at: chrono::Utc::now(),
						updated_at: chrono::Utc::now(),
						deleted: false,
						stale: false,
						deletion_marks: vec![],
					};
					unit.learned_at = unit.learned_at.trunc_subsecs(6);
					unit.updated_at = unit.updated_at.trunc_subsecs(6);
					// A bank without settings is not "built-in" to `units::load`, so the
					// unit also has to be current in this transaction's recovery fence.
					lease.tx().observe_memory(&unit).unwrap();
					let mut columns = ["id", "bank_id", "revision"].map(Alias::new).to_vec();
					columns.extend(super::super::native_memory::content_columns());
					columns.extend(
						[
							"learned_at",
							"updated_at",
							"deleted",
							"stale",
							"tenant",
							"request_scoped",
						]
						.map(Alias::new),
					);
					let mut select = Query::select();
					select
						.expr(Expr::value(unit.id))
						.expr(Expr::value(bank_id))
						.expr(Expr::value(unit.revision));
					for value in super::super::native_memory::content_values(&unit.content).unwrap()
					{
						select.expr(value);
					}
					select
						.expr(Expr::value(unit.learned_at.trunc_subsecs(6)))
						.expr(Expr::value(unit.updated_at.trunc_subsecs(6)))
						.expr(Expr::value(unit.deleted))
						.expr(Expr::value(unit.stale))
						.expr(Expr::value(unit.bank.tenant.clone()))
						.expr(Expr::value(false));
					lock_order::execute_fresh_row(
						lease.tx().as_mut(),
						LockResource::MemoryUnits,
						LockKey::Uuid(unit.id),
						None,
						|insert| {
							insert.columns(columns).from_subquery(select);
						},
					)
					.await
					.unwrap();
					let run = aidash_domain::Run {
						id: Uuid::now_v7(),
						task_id: Uuid::now_v7(),
						thread_id: reader,
						node: aidash_domain::nodes::NodeName::derived("acme"),
						home_node: home,
						agent_id: "a".into(),
						agent_version: "1.0.0".into(),
						state_version: Default::default(),
						state: aidash_domain::run_state::RunState::Completed(
							aidash_domain::run_state::TerminalState {},
						),
						recovery: Default::default(),
						control: aidash_domain::entities::RunControl::Active,
						control_revision: 0,
						control_source: Default::default(),
						context: Default::default(),
						step: 0,
						revision: 1,
						observed_input_seq: 0,
						ledger_worker_ready: true,
						causes: Default::default(),
						lease_owner: None,
						updated_at: chrono::Utc::now(),
					};
					let result = crate::apps::knowledge::services::memory_context::current_unit(
						&store, lease, &run, &unit,
					)
					.await;
					assert!(
						result.as_ref().is_err_and(Error::is_forbidden),
						"an initial built-in bank must still require the requester read: {result:?}"
					);
					Ok(())
				},
			)
			.await
			.unwrap();
		}))
		.await;
	}
}
