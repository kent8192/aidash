use super::*;
use crate::database::{
	classification::TABLES,
	fixture::PoolFixture as _,
	native,
	scope::TEST_FIXTURE,
	test_database::{DatabaseFixture, database},
};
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
	let _: Result<()> = tracker.reject(LockResource::Tasks);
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
probe!(First, Tasks, "lock_probe_first");
probe!(Last, TaskRuns, "lock_probe_last");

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

/// A lock on a table without a resource could not be ordered against any other,
/// and a resource without a table orders nothing.
#[test]
fn every_classified_table_has_one_lock_resource() {
	// Community's list does not name the tables of the Enterprise build.
	const ENTERPRISE: [&str; 2] = ["tenant_billing", "workspace_billing"];
	let ranked: BTreeSet<_> = LockResource::ALL
		.iter()
		.map(|resource| resource.name())
		.filter(|name| !name.starts_with('@') && !ENTERPRISE.contains(name))
		.collect();
	let classified: BTreeSet<_> = TABLES
		.iter()
		.map(|table| table.name)
		// Only the migration command writes its own ledger.
		.filter(|name| *name != "reinhardt_migrations")
		.collect();
	assert_eq!(ranked, classified);
	for table in ENTERPRISE {
		assert!(LockResource::from_table(table).is_some(), "{table}");
	}
}

/// Inserting a child locks its parent, so work that takes the rows in rank order
/// must reach the parent first. Tables that refer to each other cannot both come
/// first, and each exception here names the one that work locks first.
#[rstest]
#[tokio::test]
async fn a_parent_is_ranked_before_its_children(#[future] database: DatabaseFixture) {
	const LOCKED_BEFORE_ITS_PARENT: [(&str, &str); 6] = [
		("duties", "task_runs"),
		("duty_events", "task_runs"),
		("external_operations", "tool_consents"),
		("tasks", "completion_candidates"),
		("tasks", "task_goal_revisions"),
		("tenants", "tenant_members"),
	];
	let db = database.await;
	let references: Vec<(String, String)> = native::query_as(
		"SELECT DISTINCT conrelid::regclass::text AS child, confrelid::regclass::text AS parent \
		 FROM pg_constraint \
		 WHERE contype = 'f' AND connamespace = 'public'::regnamespace AND conrelid <> confrelid",
	)
	.columns(&["child", "parent"])
	.fetch_all(&mut *db.begin_fixture().await)
	.await
	.unwrap();
	assert!(references.len() > 50, "{references:?}");

	let rank = |table: &str| LockResource::from_table(table).unwrap().rank();
	let mut reversed: Vec<_> = references
		.iter()
		.filter(|(child, parent)| rank(child) <= rank(parent))
		.map(|(child, parent)| (child.as_str(), parent.as_str()))
		.collect();
	reversed.sort_unstable();
	assert_eq!(reversed, LOCKED_BEFORE_ITS_PARENT);
}

#[test]
fn reviewed_wait_paths_increase_strictly() {
	use LockResource::*;
	let paths: &[&[LockResource]] = &[
		// Signing in, which creates a person, their Personal Tenant and a Workspace.
		&[Identities, Tenants, Workspaces, TenantMembers],
		// Accepting an invitation adds the member, opens the Restricted Workspaces it
		// names and uses it up.
		&[
			Identities,
			Tenants,
			Workspaces,
			TenantMembers,
			WorkspaceMembers,
			TenantInvitations,
		],
		// Removing a member stops their Duties and their Tasks.
		&[TenantMembers, WorkspaceMembers, Duties, Tasks, TaskRuns],
		// Replacing a secret, and the connection that uses it.
		&[
			CredentialStoreResources,
			CredentialStoreVersions,
			TenantConnections,
		],
		// The Configurator changes the Registry and reports what it did.
		&[
			ConfiguratorSessions,
			TenantConnections,
			TenantModels,
			TenantSkills,
			TenantScriptTools,
			ConfiguratorModels,
			TenantAgents,
			TenantPlugins,
			ConfiguratorMessages,
		],
		// A model call is written down under the locks of every change of a Workspace.
		&[Tenants, Workspaces, Tasks, TaskRuns, InferenceAttempts],
		// A due Duty or a delivered event starts a Task.
		&[Duties, DutyEvents, Tasks, TaskGoalRevisions, TaskRuns],
		// A person changes a Task's goal while its Runs work.
		&[
			WorkspaceMembers,
			Tasks,
			TaskGoalRevisions,
			TaskRuns,
			TaskHelpRequests,
			Messages,
			RunNotices,
			CompletionCandidates,
			JudgmentAttempts,
		],
		// A Run claims work, renews the claim with progress and says so.
		&[
			Tasks,
			TaskRuns,
			WorkClaims,
			WorkClaimRenewals,
			Messages,
			RunNotices,
			Artifacts,
		],
		// A candidate is submitted, judged and becomes the Task's answer.
		&[
			Tasks,
			TaskRuns,
			Artifacts,
			CompletionCandidates,
			JudgmentAttempts,
		],
		// An effect outside is checked against its Run, claim and consent.
		&[
			DutyAdvanceConsents,
			TaskRuns,
			WorkClaims,
			InferenceAttempts,
			ExternalOperations,
			ToolConsents,
		],
		&[
			TaskRuns,
			InferenceAttempts,
			EgressGrants,
			RunActivities,
			RunActivityContents,
			RunPhaseTransitions,
		],
		// A Run defines a specialist for its Task and asks for its help.
		&[Tasks, TaskRuns, TaskSpecialists, TaskHelpRequests],
		// A Run saves what outlives its Task.
		&[
			Tasks,
			TaskRuns,
			Artifacts,
			TenantAgents,
			TenantPlugins,
			PluginData,
		],
		&[Tasks, TaskRuns, Artifacts, WorkspaceFiles, MemoryNotes],
		&[
			Tasks,
			TaskRuns,
			ScriptCalls,
			Collections,
			CollectionRules,
			CollectionRecords,
			CollectionRecordVersions,
			CollectionUniqueValues,
		],
	];
	for path in paths {
		for pair in path.windows(2) {
			assert!(pair[0].rank() < pair[1].rank(), "{pair:?}");
		}
	}
}

/// A lock taken out of order is a bug. Work that repeated it as if the database
/// had been away would never end.
#[test]
fn an_ordering_bug_is_not_an_outage() {
	assert!(!Error::LockOrderViolation.is_transient_database());
}

mod statements;
