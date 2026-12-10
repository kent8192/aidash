//! Tenant-controlled reach of built-in cross-Run memory.
use crate::{Error, Result, database::native};
use aidash_domain::memory::{Bank, SharingScope};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, LockType, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};

pub(crate) async fn get(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<(SharingScope, i64)> {
	native::query(
		&Query::select()
			.column(Alias::new("name"))
			.from(Alias::new("tenants"))
			.and_where(Expr::col("name").eq(tenant))
			.lock(LockType::KeyShare)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await?;
	let row = native::query(
		&Query::select()
			.columns(["scope", "revision"].map(Alias::new))
			.from(Alias::new("memory_tenant_scope"))
			.and_where(Expr::col("tenant").eq(tenant))
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?;
	match row {
		Some(row) => Ok((
			from_stored(&row.try_get::<String>("scope")?)?,
			row.try_get("revision")?,
		)),
		None => Ok((SharingScope::Thread, 0)),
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
	native::query(
		&Query::select()
			.column(Alias::new("name"))
			.from(Alias::new("tenants"))
			.and_where(Expr::col("name").eq(tenant))
			.lock(LockType::Update)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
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
		Err(Error::Forbidden | Error::NotFound(_)) => return Ok(false),
		Err(error) => return Err(error),
	};
	access
		.decide(
			&resource,
			aidash_domain::identity::tenant_administration::NODE_USE,
		)
		.await
}

/// A cross-Thread Unit belongs to an Agent only if every provenance leaf
/// names one of its Runs. Derived observations inherit all source leaves.
pub(crate) async fn agent_unit(
	lease: &mut super::access::Lease<'_>,
	unit: &aidash_domain::memory::Unit,
	agent: &str,
	bound: usize,
) -> Result<bool> {
	use aidash_domain::memory::Evidence;
	use std::collections::{BTreeSet, VecDeque};
	let mut pending: VecDeque<_> = unit.content.evidence.iter().cloned().collect();
	let mut seen = BTreeSet::new();
	let mut visits = 0usize;
	let mut has_run = false;
	while let Some(source) = pending.pop_front() {
		visits += 1;
		if visits > bound {
			return Err(Error::Invalid(
				"memory sharing provenance exceeds its bound".into(),
			));
		}
		match source {
			Evidence::JournalRange { run_id, .. } => {
				has_run = true;
				let owner: Option<String> = native::query_scalar(
					&Query::select()
						.column(Alias::new("agent_id"))
						.from(Alias::new("task_executions"))
						.and_where(Expr::col("id").eq(Expr::value(run_id)))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **lease.tx())
				.await?;
				if !SharingScope::TenantAgent.permits(true, false, owner.as_deref() == Some(agent))
				{
					return Ok(false);
				}
			}
			Evidence::Unit { bank, id, revision } => {
				if bank != unit.bank {
					return Ok(false);
				}
				if !seen.insert((id, revision)) {
					continue;
				}
				let Some(source) = super::units::load(lease, id, false).await? else {
					return Ok(false);
				};
				if source.bank != bank || source.revision != revision || !source.visible() {
					return Ok(false);
				}
				pending.extend(source.content.evidence);
			}
			_ => return Ok(false),
		}
	}
	Ok(has_run)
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

		{
			let mut lease = Lease::begin(&store, &actor, thread).await.unwrap();
			assert!(
				can_read_published_node(&mut lease, &bank, &origin.to_string(), "acme")
					.await
					.unwrap()
			);
			let private = Bank {
				participant: Some(Uuid::now_v7()),
				..bank.clone()
			};
			assert!(
				!can_read_published_node(&mut lease, &private, &origin.to_string(), "acme")
					.await
					.unwrap()
			);
			assert!(
				!can_read_published_node(&mut lease, &bank, &origin.to_string(), "other")
					.await
					.unwrap()
			);
			lease.finish(Ok(())).await.unwrap();
		}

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
		let mut lease = Lease::begin(&store, &actor, thread).await.unwrap();
		assert!(
			!can_read_published_node(&mut lease, &bank, &origin.to_string(), "acme")
				.await
				.unwrap()
		);
		lease.finish(Ok(())).await.unwrap();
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
			native::query(
				&Query::insert()
					.into_table(Alias::new("task_executions"))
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
					)
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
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
		let mut lease = super::super::access::Lease::within(&store, &TEST_FIXTURE)
			.await
			.unwrap();
		assert_eq!(
			get(&mut **lease.tx(), "acme").await.unwrap().0,
			SharingScope::Thread
		);
		assert_eq!(
			set(&mut **lease.tx(), "acme", SharingScope::TenantAgent, 0)
				.await
				.unwrap(),
			1
		);
		assert!(agent_unit(&mut lease, &unit, "a", 16).await.unwrap());
		assert!(
			!agent_unit(&mut lease, &unit, "other-agent", 16)
				.await
				.unwrap()
		);
		unit.content.evidence.push(Evidence::JournalRange {
			run_id: runs[1],
			from_seq: 1,
			through_seq: 1,
		});
		assert!(!agent_unit(&mut lease, &unit, "a", 16).await.unwrap());
		lease.finish(Ok(())).await.unwrap();
	}
}
