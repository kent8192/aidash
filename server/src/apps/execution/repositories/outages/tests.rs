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
	let before_member_fail = Utc::now();
	let member_wait = others[1]
		.failed(concurrent, "rate_limit", Duration::seconds(60))
		.await
		.unwrap()
		.unwrap();
	let delay = member_wait.next_try - before_member_fail;
	assert!(
		delay >= Duration::seconds(235) && delay <= Duration::seconds(365),
		"expected 5-minute safety net (±20% jitter), got {delay}"
	);
	assert_eq!(member_wait.outage_id.as_deref(), Some(first.id.as_str()));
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
async fn detach_names_earliest_joined_representative_and_arrival_election_is_gone(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	database.tenant("acme").await;
	let pool = database.pool().await;
	let first = Gate::new(&pool, "acme", "Provider", &["rep-order"], Uuid::new_v4());
	let second = Gate::new(
		&pool,
		"acme",
		"Provider",
		&["rep-order"],
		Uuid::from_u128(u128::MAX - 1),
	);
	let third = Gate::new(
		&pool,
		"acme",
		"Provider",
		&["rep-order"],
		Uuid::from_u128(1),
	);
	let timeout = Duration::seconds(10);
	let t0 = first.admit(timeout).await.unwrap();
	first
		.failed(t0, "unavailable", Duration::seconds(1))
		.await
		.unwrap();
	// `second` joins before `third`, even though `third` has the smaller UUID.
	assert!(second.admit(timeout).await.is_err());
	tokio::time::sleep(std::time::Duration::from_millis(20)).await;
	assert!(third.admit(timeout).await.is_err());

	// Even past `due + 2s`, non-representatives cannot take over by arrival order.
	first
		.change(|state| {
			state.open.as_mut().unwrap().due = Utc::now() - Duration::seconds(10);
		})
		.await
		.unwrap();
	assert!(second.admit(timeout).await.is_err());
	assert!(third.admit(timeout).await.is_err());

	// Detaching `first` names `second` (earliest `joined`), not `third` (lowest UUID).
	let mut tx = pool
		.begin(&TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	detach(&mut *tx, first.run).await.unwrap();
	tx.commit().await.unwrap();
	let rows = list(&pool, DeploymentScopeReason::DeploymentAdministratorList)
		.await
		.unwrap();
	assert_eq!(rows[0].representative, second.run);
	assert!(third.admit(timeout).await.is_err());
	assert!(second.admit(timeout).await.is_ok());
}

#[rstest::rstest]
#[tokio::test]
async fn refused_uses_adr_0184_cadence_for_representative_and_members(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	database.tenant("acme").await;
	let pool = database.pool().await;
	let rep = Gate::new(
		&pool,
		"acme",
		"Execution Pod",
		&["pod-refused"],
		Uuid::new_v4(),
	);
	let member = Gate::new(
		&pool,
		"acme",
		"Execution Pod",
		&["pod-refused"],
		Uuid::new_v4(),
	);
	let before = Utc::now();
	let rep_wait = rep.refused("pod_unavailable").await.unwrap();
	let rep_delay = rep_wait.next_try - before;
	assert!(
		rep_delay >= Duration::milliseconds(1500) && rep_delay <= Duration::milliseconds(2500),
		"expected ~2s initial Pod retry, got {rep_delay}"
	);
	let before_member = Utc::now();
	let member_wait = member.refused("pod_unavailable").await.unwrap();
	let member_delay = member_wait.next_try - before_member;
	assert!(
		member_delay >= Duration::seconds(23) && member_delay <= Duration::seconds(37),
		"expected ~30s Pod safety net, got {member_delay}"
	);
}
