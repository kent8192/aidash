use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::database::fixture::PoolFixture as _;
use aidash_application::tenancy::TEST_FIXTURE;
use rstest::rstest;

#[test]
fn postgres_strength_is_a_total_order() {
	use LockMode::*;
	let modes = [KeyShare, Share, NoKeyUpdate, Update];
	let expected = [
		[true, false, false, false],
		[true, true, false, false],
		[true, true, true, false],
		[true; 4],
	];
	for (mode, row) in modes.into_iter().zip(expected) {
		for (required, allowed) in modes.into_iter().zip(row) {
			assert_eq!(mode.covers(required), allowed);
		}
	}
}

fn ids(values: &[u128]) -> SortedIds<Uuid> {
	values.iter().copied().map(Uuid::from_u128).collect()
}

#[test]
fn keys_are_unique_and_sorted() {
	assert_eq!(ids(&[3, 1, 3, 2]).0, [1, 2, 3].map(Uuid::from_u128));
}

#[test]
#[should_panic(expected = "database lock order violation")]
fn debug_violation_panics() {
	let mut tracker = Tracker::default();
	let _: Result<()> = tracker.reject(LockResource::Threads);
}

struct First;
struct Last;
macro_rules! probe {
	($name:ident,$resource:ident,$table:literal) => {
		impl sealed::Marker for $name {}
		impl Level for $name {
			const RANK: Rank = Self::RESOURCE.rank();
		}
		impl Entity for $name {
			const RESOURCE: LockResource = LockResource::$resource;
			const KEY: &'static str = "id";
			const TABLE: &'static str = $table;
		}
	};
}
probe!(First, Threads, "lock_probe_first");
probe!(Last, Tasks, "lock_probe_last");

#[rstest]
#[tokio::test]
async fn physical_order_and_proof_lifetime(#[future] database: DatabaseFixture) {
	let db = database.await;
	let pool = db.pool().await;
	for table in [First::TABLE, Last::TABLE] {
		// Fixture-only owner DDL. Grant the server role only row-lock privileges.
		for sql in [
			format!("CREATE TABLE {table} (id uuid PRIMARY KEY)"),
			format!("GRANT SELECT, UPDATE ON {table} TO aidash_server"),
		] {
			db.owner_connection.execute(&sql, vec![]).await.unwrap();
		}
		let mut insert = Query::insert();
		insert
			.into_table(Alias::new(table))
			.columns([Alias::new("id")]);
		for n in [3, 2, 1] {
			insert.values_panic([Uuid::from_u128(n)]);
		}
		db.owner_connection
			.execute(&insert.to_string(PostgresQueryBuilder), vec![])
			.await
			.unwrap();
	}
	let one = Uuid::from_u128(1);
	let mut tx = pool.begin(&TEST_FIXTURE).await.unwrap();
	tx.lock_tracker().production = true;
	let (mut scope, proofs) = tx
		.lock_scope()
		.lock::<First, Update>(ids(&[2, 4, 1, 2]))
		.await
		.unwrap();
	assert_eq!(
		proofs.iter().map(LockProof::id).collect::<Vec<_>>(),
		ids(&[1, 2]).0
	);
	proofs[0]
		.require::<Share>(scope.transaction(), one)
		.unwrap();
	let mut other = pool.begin(&TEST_FIXTURE).await.unwrap();
	other.lock_tracker().production = true;
	let mut concurrent = other.lock_scope();
	let skipped = concurrent
		.try_escalate_nowait::<First, Update>(ids(&[1, 2, 3]), NonBlocking::SkipLocked)
		.await
		.unwrap();
	assert_eq!(skipped.len(), 1);
	assert_eq!(skipped[0].id(), Uuid::from_u128(3));
	let refused = concurrent
		.try_escalate_nowait::<First, Update>(ids(&[1]), NonBlocking::Nowait)
		.await;
	assert!(refused.err().unwrap().has_database_code("55P03"));
	other.rollback().await.unwrap();

	let mut foreign = pool.begin(&TEST_FIXTURE).await.unwrap();
	foreign.lock_tracker().production = true;
	assert!(matches!(
		proofs[0].require::<KeyShare>(&mut foreign, one),
		Err(Error::LockOrderViolation)
	));
	assert!(matches!(
		foreign.commit().await,
		Err(Error::LockOrderViolation)
	));

	scope.transaction().savepoint("outer").await.unwrap();
	scope.transaction().savepoint("child").await.unwrap();
	let (mut child, later) = scope.lock::<Last, Share>(ids(&[1])).await.unwrap();
	child
		.transaction()
		.release_savepoint("child")
		.await
		.unwrap();
	later[0]
		.require::<KeyShare>(child.transaction(), one)
		.unwrap();
	child
		.transaction()
		.as_mut()
		.rollback_to_savepoint("outer")
		.await
		.unwrap();
	proofs[0]
		.require::<NoKeyUpdate>(child.transaction(), one)
		.unwrap();
	child
		.transaction()
		.lock_scope()
		.lock::<First, Update>(ids(&[3]))
		.await
		.unwrap();
	let (_, replacement) = child
		.transaction()
		.lock_scope()
		.lock::<Last, Share>(ids(&[1]))
		.await
		.unwrap();
	assert_eq!(replacement.len(), 1);
	assert!(matches!(
		later[0].require::<Share>(child.transaction(), one),
		Err(Error::LockOrderViolation)
	));
	assert!(matches!(tx.commit().await, Err(Error::LockOrderViolation)));

	let mut tx = pool.begin(&TEST_FIXTURE).await.unwrap();
	tx.lock_tracker().production = true;
	let (mut scope, proofs) = tx
		.lock_scope()
		.lock::<First, Share>(ids(&[1]))
		.await
		.unwrap();
	assert!(matches!(
		proofs[0].require::<Share>(scope.transaction(), Uuid::from_u128(2)),
		Err(Error::LockOrderViolation)
	));
	tx.rollback().await.unwrap();

	let mut tx = pool.begin(&TEST_FIXTURE).await.unwrap();
	tx.lock_tracker().production = true;
	tx.lock_scope()
		.lock::<First, Update>(ids(&[1]))
		.await
		.unwrap();
	let mut loan = tx.lend();
	loan.savepoint("held").await.unwrap();
	loan.lock_scope()
		.lock::<Last, Update>(ids(&[1]))
		.await
		.unwrap();
	loan.release_savepoint("held").await.unwrap();
	tx.restore(loan);
	tx.lock_scope()
		.lock::<First, Share>(ids(&[1]))
		.await
		.unwrap();
	let mut scope = tx.lock_scope();
	let earlier = scope
		.try_escalate_nowait::<First, KeyShare>(ids(&[2]), NonBlocking::Nowait)
		.await
		.unwrap();
	assert_eq!(earlier.len(), 1);
	let mut erased = tx.into_executor().await.unwrap();
	assert!(matches!(
		lock_erased::<First, Share>(erased.as_mut(), ids(&[3])).await,
		Err(Error::LockOrderViolation)
	));
	assert!(erased.commit().await.is_err());

	let mut tx = pool.begin(&TEST_FIXTURE).await.unwrap();
	tx.lock_tracker().production = true;
	tx.lock_scope()
		.lock::<First, Share>(ids(&[3]))
		.await
		.unwrap();
	tx.savepoint("cannot_clear").await.unwrap();
	assert!(matches!(
		tx.lock_scope().lock::<First, Share>(ids(&[2])).await,
		Err(Error::LockOrderViolation)
	));
	tx.rollback_to_savepoint("cannot_clear").await.unwrap();
	assert!(matches!(tx.commit().await, Err(Error::LockOrderViolation)));

	let before = VIOLATIONS.load(Ordering::Relaxed);
	for (from, to) in [
		(LockMode::Share, LockMode::Update),
		(LockMode::Share, LockMode::NoKeyUpdate),
		(LockMode::KeyShare, LockMode::Share),
		(LockMode::NoKeyUpdate, LockMode::Update),
	] {
		let mut tx = pool.begin(&TEST_FIXTURE).await.unwrap();
		tx.lock_tracker().production = true;
		macro_rules! take {
			($mode:ty) => {
				tx.lock_scope()
					.lock::<First, $mode>(ids(&[1]))
					.await
					.map(|_| ())
			};
		}
		let mut attempt = async |mode| match mode {
			LockMode::KeyShare => take!(KeyShare),
			LockMode::Share => take!(Share),
			LockMode::NoKeyUpdate => take!(NoKeyUpdate),
			LockMode::Update => take!(Update),
		};
		attempt(from).await.unwrap();
		attempt(from).await.unwrap();
		assert!(matches!(attempt(to).await, Err(Error::LockOrderViolation)));
		assert!(matches!(tx.commit().await, Err(Error::LockOrderViolation)));
	}
	assert!(VIOLATIONS.load(Ordering::Relaxed) >= before + 4);

	// A row found late refuses a wait only when it precedes a held lock.
	let mut holder = pool.begin(&TEST_FIXTURE).await.unwrap();
	holder
		.lock_scope()
		.lock::<First, Update>(ids(&[1]))
		.await
		.unwrap();
	let mut tx = pool.begin(&TEST_FIXTURE).await.unwrap();
	let key = |n| LockKey::Uuid(Uuid::from_u128(n));
	let first = First::RESOURCE;
	assert_eq!(late(&mut tx, first, &[key(1), key(2)]), None);
	assert_eq!(
		late(&mut tx, first, &[key(2), key(1)]),
		Some(NonBlocking::Nowait)
	);
	tx.lock_scope()
		.lock::<First, Share>(ids(&[2]))
		.await
		.unwrap();
	assert_eq!(late(&mut tx, first, &[key(2), key(3)]), None);
	assert_eq!(late(&mut tx, Last::RESOURCE, &[LockKey::All]), None);
	for keys in [&[key(1)], &[LockKey::All]] {
		assert_eq!(late(&mut tx, first, keys), Some(NonBlocking::Nowait));
	}
	// An erased executor of the same transaction gets the same answers.
	for (resource, key) in [(first, key(1)), (first, key(3)), (Last::RESOURCE, key(1))] {
		let expected = late(&mut tx, resource, std::slice::from_ref(&key));
		let erased = late_in(tx.as_mut(), resource, &[key]).await.unwrap();
		assert_eq!(erased, expected);
	}
	// It also tells which rows a stronger request would have to raise or take.
	for (required, open) in [
		(LockMode::Share, vec![key(1)]),
		(LockMode::NoKeyUpdate, vec![key(1), key(2)]),
	] {
		let keys = vec![key(1), key(2)];
		let answer = not_held_in(tx.as_mut(), first, keys, required).await;
		assert_eq!(answer.unwrap(), open);
	}
	assert!(matches!(
		execute_table_dml(
			tx.as_mut(),
			"lock_probe_unranked",
			"SELECT 1",
			reinhardt::query::Values(Vec::new()),
		)
		.await,
		Err(Error::Conflict(_))
	));
	let behavior = late(&mut tx, first, &[key(1)]);
	let refused = tx
		.lock_scope()
		.try_escalate_nowait::<First, Share>(ids(&[1]), behavior.unwrap())
		.await;
	assert!(refused.err().unwrap().has_database_code("55P03"));
	tx.rollback().await.unwrap();
	holder.rollback().await.unwrap();

	// PostgreSQL grants a weaker mode on a row the transaction already holds.
	let mut tx = pool.begin(&TEST_FIXTURE).await.unwrap();
	tx.lock_scope()
		.lock::<First, NoKeyUpdate>(ids(&[1]))
		.await
		.unwrap();
	tx.lock_scope()
		.lock::<First, Share>(ids(&[1]))
		.await
		.unwrap();
	tx.commit().await.unwrap();
}

/// The purges find their tables in the classification, so a table without a
/// resource stops every purge, even one that has no row of it to delete.
#[test]
fn every_purged_table_has_a_lock_resource() {
	use crate::database::classification::{TABLES, node};
	let missing: Vec<_> = TABLES
		.iter()
		.filter(|table| table.purged() || table.audit_history() || node::erased(table.name))
		.map(|table| table.name)
		.chain(
			crate::database::classification::UNLINKED
				.iter()
				.map(|(table, _)| *table),
		)
		.filter(|table| LockResource::from_table(table).is_none())
		.collect();
	assert!(missing.is_empty(), "add a LockResource for {missing:?}");
}

#[test]
fn reviewed_wait_paths_increase_strictly() {
	use LockResource::*;
	assert!(matches!(
		LateGuard::EventKeys.targets(),
		(
			&[Tenants, NodeNames, Threads],
			LockMode::KeyShare,
			NonBlocking::Nowait
		)
	));
	assert!(matches!(
		LateGuard::AtomicGate.targets(),
		(&[AtomicGate], LockMode::Share, NonBlocking::Nowait)
	));
	let paths: &[&[LockResource]] = &[
		&[
			AuthorizationBundles,
			AdvisoryNodeCreation,
			Tenants,
			Nodes,
			NodeDeletions,
			TenantDeletions,
		],
		&[
			CardHeads,
			Threads,
			Tasks,
			TaskExecutions,
			Subnodes,
			SettleRequests,
			CardEffects,
			CardInterventionRequests,
			CardJudgeRequests,
		],
		&[Threads, AuthorizationThreads, Duties],
		// A delayed event that is created, replaced, cancelled or fired.
		&[
			Duties,
			AdvisoryDutyDelayedEvent,
			DutyDelayedEvents,
			CoreQuotas,
		],
		// DataChange subscription fence: Record writes take it shared before
		// watching Duties and Collections; trigger mutations take it exclusively
		// before locking their Duty and its triggers.
		&[
			AuthorizationBundles,
			AdvisoryDataChangeSubscription,
			Duties,
			DutyTriggers,
		],
		&[
			AuthorizationBundles,
			AdvisoryDataChangeSubscription,
			Duties,
			Collections,
			CollectionRecords,
		],
		// A Deployment Administrator's policy write, by host token or session.
		&[
			AdvisoryAuthorityChange,
			AuthorizationBundles,
			DashboardIdentities,
			DashboardDeploymentAdministratorGrants,
			DeploymentAdministratorTokens,
		],
		// An administrator's change to a Node, a deletion, an Invitation or a
		// registration: the policy, its targets, then who asks, then the audit.
		&[
			AdvisoryAuthorityChange,
			AuthorizationBundles,
			AdvisoryNodeCreation,
			Tenants,
			NodeNames,
			Nodes,
			NodeRegistrations,
			NodeDeletions,
			TenantDeletions,
			DashboardIdentities,
			AuthorizationCredentials,
			DashboardMappings,
			DashboardSessions,
			TenantInvitations,
			AdvisoryAuthorizationDecision,
		],
		&[DemoReservations, AdvisoryPlanConnection, PlanConnections],
		// A change of an OAuth Client or a Tenant Secret, also as the answer to a Setting Request.
		&[
			AuthorizationCredentials,
			DashboardSessions,
			TenantSecretClaims,
			TenantSecrets,
			AdvisoryOauthClient,
			OauthClients,
			Threads,
			HumanRequests,
		],
		&[PersonalTenants, AdvisoryInvitation, TenantInvitations],
		// An admission of a Run, and a worker that opens its Run.
		&[
			AuthorizationBundles,
			AdvisoryDistribution,
			CardHeads,
			Threads,
			AuthorizationThreads,
			Tasks,
			TaskExecutions,
			AdvisoryApprovalPreference,
			Events,
		],
		&[Tenants, DashboardIdentities],
		&[DashboardDeploymentAdministratorGrants, DashboardSessions],
		&[TaskExecutions, CoreOperations, AdvisoryPlacementAdmission],
		&[
			Threads,
			MemoryBanks,
			MemoryRunBindings,
			MemoryParticipants,
			SemanticIndexes,
			AdvisoryAttachmentImage,
			SemanticEntries,
			MemoryJournalProofs,
			MemoryRemoteReadGates,
			MemoryEngineJobs,
		],
		&[
			Tenants,
			NodeNames,
			Threads,
			RunInboxHeads,
			AdvisoryEventPublicationSequence,
		],
	];
	for path in paths {
		for pair in path.windows(2) {
			assert!(pair[0].rank() < pair[1].rank(), "{pair:?}");
		}
	}
}

#[test]
fn worker_does_not_retry_an_ordering_bug_as_an_outage() {
	use crate::apps::execution::repositories::worker::classify_failure;
	use aidash_application::recovery::ExecutionFailure;
	let error = Error::LockOrderViolation;
	assert!(
		matches!(classify_failure(&error),ExecutionFailure::Database(message) if message == error.to_string())
	);
}
