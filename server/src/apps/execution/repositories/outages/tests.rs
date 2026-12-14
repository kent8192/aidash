use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};

#[rstest::rstest]
#[tokio::test]
async fn shared_retry_survives_restart_and_releases_provider_runs_in_waves(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	// An outage row references its Tenant.
	database.tenant("acme").await;
	database.tenant("another").await;
	let pool = database.pool().await;
	let restarted = database.pool().await;
	let first = Gate::new(
		&pool,
		"acme",
		"Provider",
		&["connection-one"],
		Uuid::new_v4(),
	);
	let others: Vec<_> = (0..27)
		.map(|_| {
			Gate::new(
				&restarted,
				"acme",
				"Provider",
				&["connection-one"],
				Uuid::new_v4(),
			)
		})
		.collect();
	let timeout = Duration::seconds(10);
	let stale = others[0].admit(timeout).await.unwrap();
	let concurrent = others[1].admit(timeout).await.unwrap();
	let initial = first.admit(timeout).await.unwrap();
	let wait = first
		.failed(initial, "rate_limit", Duration::seconds(60))
		.await
		.unwrap()
		.unwrap();
	assert!(wait.next_try >= wait.started_at + Duration::seconds(60));
	let member_wait = others[1]
		.failed(concurrent, "rate_limit", Duration::seconds(60))
		.await
		.unwrap()
		.unwrap();
	assert!(member_wait.next_try <= Utc::now() + Duration::seconds(30));
	let joined =
		futures_util::future::join_all(others.iter().map(|gate| gate.admit(timeout))).await;
	assert!(joined.into_iter().all(|result| matches!(result, Err(aidash_application::Error::Port(source)) if source.is::<DependencyWait>())));
	let rows = list(&pool, DeploymentScopeReason::DeploymentAdministratorList)
		.await
		.unwrap();
	assert_eq!(rows.len(), 1);
	assert_eq!(rows[0].waiting, 28);
	assert_eq!(rows[0].representative, first.run);
	assert!(
		Gate::new(&pool, "another", "Provider", &["connection-one"], first.run)
			.admit(timeout)
			.await
			.is_ok()
	);
	assert!(
		Gate::new(&pool, "acme", "Provider", &["connection-two"], first.run)
			.admit(timeout)
			.await
			.is_ok()
	);
	// Advance the saved retry deadline without sleeping for the provider's minute.
	first
		.change(|state| state.open.as_mut().unwrap().due = Utc::now())
		.await
		.unwrap();
	// A cancelled representative releases its lease immediately, even if the
	// outstanding caller is still finishing network I/O.
	let cancelled = first.admit(timeout).await.unwrap();
	let mut tx = pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	detach(&mut *tx, first.run).await.unwrap();
	tx.commit().await.unwrap();
	let rows = list(&pool, DeploymentScopeReason::DeploymentAdministratorList)
		.await
		.unwrap();
	assert_eq!(rows[0].waiting, 27);
	let next = others
		.iter()
		.find(|gate| gate.run == rows[0].representative)
		.unwrap();
	let started = Utc::now();
	let long_request = Duration::hours(1);
	let elected = next.admit(long_request).await.unwrap();
	let expires = next
		.change(|state| state.open.as_ref().unwrap().lease.unwrap().1)
		.await
		.unwrap();
	assert!(expires >= started + long_request);
	assert!(
		first
			.failed(cancelled, "unavailable", Duration::hours(8))
			.await
			.unwrap()
			.is_none()
	);
	assert!(next.admit(timeout).await.is_err());
	next.answered(elected).await;
	assert!(
		others[0]
			.failed(stale, "unavailable", Duration::hours(1))
			.await
			.unwrap()
			.is_none()
	);
	assert!(
		list(&pool, DeploymentScopeReason::DeploymentAdministratorList)
			.await
			.unwrap()
			.is_empty()
	);
	let mut parked: Vec<_> = others.iter().filter(|gate| gate.run != next.run).collect();
	parked.sort_by_key(|gate| gate.run);
	let tickets =
		futures_util::future::join_all(parked[..5].iter().map(|g| g.admit(timeout))).await;
	let tickets: Vec<_> = tickets
		.into_iter()
		.collect::<aidash_application::Result<_>>()
		.unwrap();
	// Even after the old time window elapses, four successes cannot release the next five.
	for (gate, ticket) in parked[..4].iter().zip(tickets.iter()) {
		gate.answered(*ticket).await;
		assert!(gate.admit(timeout).await.unwrap().lease.is_none());
	}
	assert!(next.admit(timeout).await.unwrap().lease.is_none());
	tokio::time::sleep(std::time::Duration::from_secs(1)).await;
	assert!(parked[5].admit(timeout).await.is_err());
	// A prevented retry made no provider call, so it gives up its slot and the
	// next group goes on without waiting for it.
	parked[4].yield_retry(tickets[4]).await;
	let tickets =
		futures_util::future::join_all(parked[5..10].iter().map(|g| g.admit(timeout))).await;
	let tickets: Vec<_> = tickets
		.into_iter()
		.collect::<aidash_application::Result<_>>()
		.unwrap();
	assert!(parked[10].admit(timeout).await.is_err());
	// The yielded member waits again for a later group.
	assert!(parked[4].admit(timeout).await.is_err());
	assert!(
		parked[5]
			.failed(tickets[0], "rate_limit", Duration::seconds(60))
			.await
			.unwrap()
			.is_some()
	);
	parked[6].answered(tickets[1]).await;
	assert!(parked[10].admit(timeout).await.is_err());
	let rows = list(&pool, DeploymentScopeReason::DeploymentAdministratorList)
		.await
		.unwrap();
	// The four answered members left; the yielded one waits again.
	assert_eq!(rows[0].waiting, parked.len() - 4);
}

#[test]
fn old_release_rows_resume_in_confirmation_gated_groups() {
	let members: BTreeSet<_> = (0..7).map(|_| Uuid::new_v4()).collect();
	let state: State = serde_json::from_value(serde_json::json!({
		"generation": 2, "open": null, "release": [Utc::now(), 3, members]
	}))
	.unwrap();
	let release = state.release.unwrap();
	assert_eq!(release.members, members);
	assert_eq!(release.cohort.len(), 5);
}

#[rstest::rstest]
#[tokio::test]
async fn an_idle_confirmation_slot_and_a_prevented_retry_do_not_stall_the_next_group(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	database.tenant("acme").await;
	let pool = database.pool().await;
	let representative = Gate::new(
		&pool,
		"acme",
		"Provider",
		&["connection-idle"],
		Uuid::new_v4(),
	);
	let timeout = Duration::seconds(10);
	let opened = representative.admit(timeout).await.unwrap();
	representative
		.failed(opened, "rate_limit", Duration::zero())
		.await
		.unwrap()
		.unwrap();
	let parked: Vec<_> = (0..6)
		.map(|_| {
			Gate::new(
				&pool,
				"acme",
				"Provider",
				&["connection-idle"],
				Uuid::new_v4(),
			)
		})
		.collect();
	for member in &parked {
		assert!(member.admit(timeout).await.is_err());
	}
	// The representative's success opens a five-member confirmation group.
	representative
		.change(|state| state.open.as_mut().unwrap().due = Utc::now())
		.await
		.unwrap();
	let retry = representative.admit(timeout).await.unwrap();
	representative.answered(retry).await;
	let cohort: Vec<Uuid> = representative
		.change(|state| {
			state
				.release
				.as_ref()
				.unwrap()
				.cohort
				.keys()
				.copied()
				.collect()
		})
		.await
		.unwrap();
	assert_eq!(cohort.len(), 5);
	let gate = |run: Uuid| parked.iter().find(|gate| gate.run == run).unwrap();
	let waiting = parked
		.iter()
		.find(|gate| !cohort.contains(&gate.run))
		.unwrap();
	// Four members claim and settle their slots; one stays idle.
	let mut tickets = vec![];
	for run in &cohort[..4] {
		tickets.push(gate(*run).admit(timeout).await.unwrap());
	}
	for (run, ticket) in cohort[..3].iter().zip(tickets.iter()) {
		gate(*run).answered(*ticket).await;
	}
	// The fourth call was prevented by another dependency, so it never became a
	// provider call and must leave the group instead of holding its slot.
	gate(cohort[3]).yield_retry(tickets[3]).await;
	assert!(waiting.admit(timeout).await.is_err());
	// The idle slot expires after a minute without a call and the next group opens.
	gate(cohort[4])
		.change(|state| {
			state
				.release
				.as_mut()
				.unwrap()
				.idle
				.insert(cohort[4], Utc::now() - Duration::seconds(61));
		})
		.await
		.unwrap();
	assert!(waiting.admit(timeout).await.is_ok());
}

#[rstest::rstest]
#[tokio::test]
async fn admit_returns_due_for_representative_and_caps_non_representative_at_30s(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	database.tenant("acme").await;
	let pool = database.pool().await;
	let representative = Gate::new(
		&pool,
		"acme",
		"Provider",
		&["connection-due"],
		Uuid::new_v4(),
	);
	let member = Gate::new(
		&pool,
		"acme",
		"Provider",
		&["connection-due"],
		Uuid::new_v4(),
	);
	let timeout = Duration::seconds(10);
	let ticket = representative.admit(timeout).await.unwrap();
	let rep_wait = representative
		.failed(ticket, "plan_allowance", Duration::hours(1))
		.await
		.unwrap()
		.unwrap();
	let saved_due = representative
		.change(|state| state.open.as_ref().unwrap().due)
		.await
		.unwrap();
	assert_eq!(rep_wait.next_try, saved_due);
	assert!(saved_due > Utc::now() + Duration::minutes(30));

	// Representative calling admit before `due` must receive the full `due`
	// timestamp instead of a 30-second cap.
	let rep_err = representative.admit(timeout).await.err().unwrap();
	let aidash_application::Error::Port(source) = rep_err else {
		panic!("expected DependencyWait");
	};
	let rep_admit_wait = source.downcast_ref::<DependencyWait>().unwrap();
	assert_eq!(rep_admit_wait.next_try, saved_due);

	// Non-representative member preserves the 30-second polling cap (#1709).
	let before_member = Utc::now();
	let member_err = member.admit(timeout).await.err().unwrap();
	let after_member = Utc::now();
	let aidash_application::Error::Port(source) = member_err else {
		panic!("expected DependencyWait");
	};
	let member_wait = source.downcast_ref::<DependencyWait>().unwrap();
	assert!(member_wait.next_try <= after_member + Duration::seconds(30));
	assert!(member_wait.next_try >= before_member + Duration::seconds(29));
}
