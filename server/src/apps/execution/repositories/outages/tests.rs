use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::database::fixture::PoolFixture as _;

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
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			let stale = others[0].admit(outside, timeout).await.unwrap();
			let concurrent = others[1].admit(outside, timeout).await.unwrap();
			let initial = first.admit(outside, timeout).await.unwrap();
			let wait = first
				.failed(outside, initial, "rate_limit", Duration::seconds(60))
				.await
				.unwrap()
				.unwrap();
			assert!(wait.next_try >= wait.started_at + Duration::seconds(60));
			let member_wait = others[1]
				.failed(outside, concurrent, "rate_limit", Duration::seconds(60))
				.await
				.unwrap()
				.unwrap();
			assert_eq!(member_wait.outage_id.as_deref(), Some(first.id.as_str()));
			assert!(!member_wait.probes);
			assert_safety_net(&member_wait, 300);
			let joined = futures_util::future::join_all(others.iter().map(|gate| {
				let gate = gate.clone();
				async move {
					crate::database::provider_io::try_isolated_root_scoped(move |outside| {
						Box::pin(async move { gate.admit(outside, timeout).await })
					})
					.await
					.unwrap()
					.value
				}
			}))
			.await;
			assert!(joined.into_iter().all(|result| matches!(result, Err(aidash_application::Error::Port(source)) if source.is::<DependencyWait>())));
			let rows = list(
				outside,
				&pool,
				DeploymentScopeReason::DeploymentAdministratorList,
			)
			.await
			.unwrap();
			assert_eq!(rows.len(), 1);
			assert_eq!(rows[0].waiting, 28);
			assert_eq!(rows[0].representative, first.run);
			assert!(
				Gate::new(&pool, "another", "Provider", &["connection-one"], first.run)
					.admit(outside, timeout)
					.await
					.is_ok()
			);
			assert!(
				Gate::new(&pool, "acme", "Provider", &["connection-two"], first.run)
					.admit(outside, timeout)
					.await
					.is_ok()
			);
			// Advance the saved retry deadline without sleeping for the provider's minute.
			first
				.change(outside, |state| state.open.as_mut().unwrap().due = Utc::now())
				.await
				.unwrap();
			// A cancelled representative releases its lease immediately, even if the
			// outstanding caller is still finishing network I/O.
			let cancelled = first.admit(outside, timeout).await.unwrap();
			let mut tx = pool
				.begin(&TenancyScope::tenant("acme").unwrap())
				.await
				.unwrap();
			detach(&mut *tx, first.run).await.unwrap();
			tx.commit().await.unwrap();
			let rows = list(
				outside,
				&pool,
				DeploymentScopeReason::DeploymentAdministratorList,
			)
			.await
			.unwrap();
			assert_eq!(rows[0].waiting, 27);
			let next = others
				.iter()
				.find(|gate| gate.run == rows[0].representative)
				.unwrap();
			let started = Utc::now();
			let long_request = Duration::hours(1);
			let elected = next.admit(outside, long_request).await.unwrap();
			let expires = next
				.change(outside, |state| state.open.as_ref().unwrap().lease.unwrap().1)
				.await
				.unwrap();
			assert!(expires >= started + long_request);
			assert!(
				first
					.failed(outside, cancelled, "unavailable", Duration::hours(8))
					.await
					.unwrap()
					.is_none()
			);
			assert!(next.admit(outside, timeout).await.is_err());
			next.answered(outside, elected).await;
			assert!(
				others[0]
					.failed(outside, stale, "unavailable", Duration::hours(1))
					.await
					.unwrap()
					.is_none()
			);
			assert!(
				list(
					outside,
					&pool,
					DeploymentScopeReason::DeploymentAdministratorList,
				)
				.await
				.unwrap()
				.is_empty()
			);
			let mut parked: Vec<_> = others.iter().filter(|gate| gate.run != next.run).collect();
			parked.sort_by_key(|gate| gate.run);
			let tickets = futures_util::future::join_all(parked[..5].iter().map(|g| {
				let g = (*g).clone();
				async move {
					crate::database::provider_io::try_isolated_root_scoped(move |outside| {
						Box::pin(async move { g.admit(outside, timeout).await })
					})
					.await
					.unwrap()
					.value
				}
			}))
			.await;
			let tickets: Vec<_> = tickets
				.into_iter()
				.collect::<aidash_application::Result<_>>()
				.unwrap();
			// Even after the old time window elapses, four successes cannot release the next five.
			for (gate, ticket) in parked[..4].iter().zip(tickets.iter()) {
				gate.answered(outside, *ticket).await;
				assert!(gate.admit(outside, timeout).await.unwrap().lease.is_none());
			}
			assert!(next.admit(outside, timeout).await.unwrap().lease.is_none());
			tokio::time::sleep(std::time::Duration::from_secs(1)).await;
			assert!(parked[5].admit(outside, timeout).await.is_err());
			// A prevented retry made no provider call, so it gives up its slot and the
			// next group goes on without waiting for it.
			parked[4].yield_retry(outside, tickets[4]).await;
			let tickets = futures_util::future::join_all(parked[5..10].iter().map(|g| {
				let g = (*g).clone();
				async move {
					crate::database::provider_io::try_isolated_root_scoped(move |outside| {
						Box::pin(async move { g.admit(outside, timeout).await })
					})
					.await
					.unwrap()
					.value
				}
			}))
			.await;
			let tickets: Vec<_> = tickets
				.into_iter()
				.collect::<aidash_application::Result<_>>()
				.unwrap();
			assert!(parked[10].admit(outside, timeout).await.is_err());
			// The yielded member waits again for a later group.
			assert!(parked[4].admit(outside, timeout).await.is_err());
			assert!(
				parked[5]
					.failed(outside, tickets[0], "rate_limit", Duration::seconds(60))
					.await
					.unwrap()
					.is_some()
			);
			parked[6].answered(outside, tickets[1]).await;
			assert!(parked[10].admit(outside, timeout).await.is_err());
			let rows = list(
				outside,
				&pool,
				DeploymentScopeReason::DeploymentAdministratorList,
			)
			.await
			.unwrap();
			// The four answered members left; the yielded one waits again.
			assert_eq!(rows[0].waiting, parked.len() - 4);
		},
	))
	.await;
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
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			let opened = representative.admit(outside, timeout).await.unwrap();
			representative
				.failed(outside, opened, "rate_limit", Duration::zero())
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
				assert!(member.admit(outside, timeout).await.is_err());
			}
			// The representative's success opens a five-member confirmation group.
			representative
				.change(outside, |state| {
					state.open.as_mut().unwrap().due = Utc::now()
				})
				.await
				.unwrap();
			let retry = representative.admit(outside, timeout).await.unwrap();
			representative.answered(outside, retry).await;
			let cohort: Vec<Uuid> = representative
				.change(outside, |state| {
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
				tickets.push(gate(*run).admit(outside, timeout).await.unwrap());
			}
			for (run, ticket) in cohort[..3].iter().zip(tickets.iter()) {
				gate(*run).answered(outside, *ticket).await;
			}
			// The fourth call was prevented by another dependency, so it never became a
			// provider call and must leave the group instead of holding its slot.
			gate(cohort[3]).yield_retry(outside, tickets[3]).await;
			assert!(waiting.admit(outside, timeout).await.is_err());
			// The idle slot expires after a minute without a call and the next group opens.
			gate(cohort[4])
				.change(outside, |state| {
					state
						.release
						.as_mut()
						.unwrap()
						.idle
						.insert(cohort[4], Utc::now() - Duration::seconds(61));
				})
				.await
				.unwrap();
			assert!(waiting.admit(outside, timeout).await.is_ok());
		},
	))
	.await;
}

#[rstest::rstest]
#[tokio::test]
async fn admit_returns_due_for_representative_and_the_safety_net_for_others(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	database.tenant("acme").await;
	let pool = database.pool().await;
	let gate = || {
		Gate::new(
			&pool,
			"acme",
			"Provider",
			&["connection-due"],
			Uuid::new_v4(),
		)
	};
	let (representative, member) = (gate(), gate());
	let timeout = Duration::seconds(10);
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			let ticket = representative.admit(outside, timeout).await.unwrap();
			let failed = representative
				.failed(outside, ticket, "plan_allowance", Duration::hours(1))
				.await
				.unwrap()
				.unwrap();
			let due = representative
				.change(outside, |state| state.open.as_ref().unwrap().due)
				.await
				.unwrap();
			assert_eq!(failed.next_try, due);
			assert!(due > Utc::now() + Duration::minutes(30));
			// The representative keeps the retry it already scheduled.
			let own = refusal(representative.admit(outside, timeout).await);
			assert!(own.probes);
			assert_eq!(own.next_try, due);
			// Another member sleeps for the hourly cadence unless its turn comes.
			let other = refusal(member.admit(outside, timeout).await);
			assert!(!other.probes);
			assert_safety_net(&other, 3600);
		},
	))
	.await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_dropped_ticket_frees_its_probe_while_the_outage_row_is_locked(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	database.tenant("acme").await;
	let pool = database.pool().await;
	let gate = || {
		Gate::new(
			&pool,
			"acme",
			"Provider",
			&["connection-drop"],
			Uuid::new_v4(),
		)
	};
	let (representative, next) = (gate(), gate());
	let timeout = Duration::seconds(10);
	let drains = aidash_application::task_group::RunDrains::new();
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			let opened = representative.admit(outside, timeout).await.unwrap();
			representative
				.failed(outside, opened, "rate_limit", Duration::zero())
				.await
				.unwrap()
				.unwrap();
			representative
				.change(outside, |state| {
					state.open.as_mut().unwrap().due = Utc::now()
				})
				.await
				.unwrap();
			// Only a member can take the probe over.
			refusal(next.admit(outside, timeout).await);
			let held = HeldTicket {
				ticket: Some(representative.admit(outside, timeout).await.unwrap()),
				gate: representative.clone(),
				releases: drains.service_slot("outage_gate_release"),
			};
			// The caller is cancelled while its release cannot take the row yet.
			let mut blocker = pool
				.begin(&TenancyScope::tenant("acme").unwrap())
				.await
				.unwrap();
			lock_order::query_one(
				&mut *blocker,
				LockResource::DependencyOutages,
				vec![LockKey::Text(representative.id.clone())],
				LockMode::Update,
				None,
				Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("dependency_outages"))
					.and_where(reinhardt::query::ExprTrait::eq(
						reinhardt::query::Expr::col("id"),
						representative.id.as_str(),
					))
					.to_owned(),
			)
			.await
			.unwrap();
			drop(held);
			tokio::time::sleep(std::time::Duration::from_millis(200)).await;
			blocker.rollback().await.unwrap();
			// The probe is free again long before its fifteen-minute lease ends.
			tokio::time::timeout(std::time::Duration::from_secs(20), async {
				while next.admit(outside, timeout).await.is_err() {
					tokio::time::sleep(std::time::Duration::from_millis(200)).await;
				}
			})
			.await
			.expect("the dropped ticket gave its lease back");
		},
	))
	.await;
}

fn refusal(refused: aidash_application::Result<Ticket>) -> DependencyWait {
	let Err(aidash_application::Error::Port(source)) = refused else {
		panic!("expected a DependencyWait");
	};
	*source.downcast::<DependencyWait>().unwrap()
}

/// The wait ends `seconds` from now, within the ±20% jitter.
fn assert_safety_net(wait: &DependencyWait, seconds: i64) {
	let delay = wait.next_try - Utc::now();
	assert!(
		delay >= Duration::seconds(seconds * 8 / 10 - 10)
			&& delay <= Duration::seconds(seconds * 12 / 10),
		"expected about {seconds} s, got {delay}"
	);
}

/// An open Outage whose members joined one second apart, in the given order.
fn outage(runs: &[Uuid], due: Time) -> State {
	let started = due - Duration::minutes(10);
	State {
		generation: 1,
		open: Some(Open {
			started,
			reason: "unavailable".into(),
			attempt: 1,
			due,
			representative: runs[0],
			lease: None,
			members: runs.iter().copied().collect(),
			joined: runs
				.iter()
				.zip(0..)
				.map(|(run, second)| (*run, started + Duration::seconds(second)))
				.collect(),
			asked: None,
			passed: BTreeSet::new(),
		}),
		release: None,
	}
}

#[rstest::rstest]
#[tokio::test]
async fn one_outage_read_counts_open_and_releasing_runs(#[future] database: DatabaseFixture) {
	let database = database.await;
	database.tenant("acme").await;
	let pool = database.pool().await;
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			assert!(sample(outside, &pool).await.unwrap().is_empty());
			let now = Utc::now();
			let mut mixed = outage(&[Uuid::new_v4(), Uuid::new_v4()], now);
			let mut releasing = State::default();
			for state in [&mut mixed, &mut releasing] {
				state.release = Some(ProviderRelease::new(
					now,
					BTreeSet::from([Uuid::new_v4()]),
					None,
				));
			}
			let recent = outage(&[Uuid::new_v4()], now + Duration::minutes(2));
			let runner = outage(&[Uuid::new_v4()], now);
			for (kind, key, saved) in [
				("Provider", "mixed", mixed),
				("Provider", "releasing", releasing),
				("Provider", "recent", recent),
				("Runner", "runner", runner),
			] {
				Gate::new(&pool, "acme", kind, &[key], Uuid::new_v4())
					.change(outside, |state| *state = saved)
					.await
					.unwrap();
			}

			let (samples, sql) =
				crate::egress_tests::statements::recorded(sample(outside, &pool)).await;
			let samples = samples.unwrap();
			assert_eq!(
				sql.iter()
					.filter(|s| s.contains("dependency_outages"))
					.count(),
				1
			);
			let provider = &samples["Provider"];
			assert_eq!(provider.open, 2);
			assert_eq!(provider.oldest, Some(now - Duration::minutes(10)));
			assert_eq!(provider.waiting["unavailable"], 3);
			assert_eq!(provider.parked, 5);
			assert_eq!(samples["Runner"].parked, 1);
		},
	))
	.await;
}

fn turn_of(state: &State, run: Uuid, now: Time) -> OutageTurn {
	state.turn("Provider".into(), run, now)
}

#[test]
fn an_overdue_probe_passes_to_every_member_in_join_order() {
	let now = Utc::now();
	// The identifiers sort against the order of arrival.
	let runs: Vec<Uuid> = (1..=3).rev().map(Uuid::from_u128).collect();
	let mut state = outage(&runs, now);
	let mut named = Vec::new();
	let mut at = now;
	for _ in 0..4 {
		assert!(
			state.sweep("Provider", at).0.is_empty(),
			"the probe just became due"
		);
		at += HANDOFF_GRACE;
		let wakes = state.sweep("Provider", at);
		let representative = state.open.as_ref().unwrap().representative;
		assert_eq!(wakes.0, [("representative", vec![representative])]);
		assert_eq!(turn_of(&state, representative, at), OutageTurn::Now);
		named.push(representative);
	}
	// Two members that cannot probe do not pass the turn only between each other.
	assert_eq!(named, [runs[1], runs[2], runs[0], runs[1]]);
}

#[test]
fn a_running_probe_and_a_lonely_or_unprobed_outage_keep_their_representative() {
	let now = Utc::now();
	let runs = [Uuid::from_u128(1), Uuid::from_u128(2)];
	let late = now - Duration::hours(1);
	let mut probing = outage(&runs, late);
	probing.open.as_mut().unwrap().lease = Some((Uuid::new_v4(), now + Duration::minutes(1)));
	let alone = outage(&runs[..1], late);
	for (kind, mut state) in [
		("Provider", probing),
		("Provider", alone),
		(ALLOWANCE_KIND, outage(&runs, late)),
	] {
		let before = state.clone();
		assert!(state.sweep(kind, now).0.is_empty());
		assert_eq!(state, before);
	}
}

#[test]
fn a_member_waits_until_the_representative_misses_its_probe() {
	let now = Utc::now();
	let runs = [Uuid::from_u128(1), Uuid::from_u128(2)];
	let kind = || "Provider".to_owned();
	let state = outage(&runs, now + Duration::seconds(5));
	let due = state.open.as_ref().unwrap().due;
	assert_eq!(
		turn_of(&state, runs[0], now),
		OutageTurn::At { due, kind: kind() }
	);
	assert_eq!(
		turn_of(&state, runs[1], due),
		OutageTurn::Wait { kind: kind() }
	);
	assert_eq!(
		turn_of(&state, runs[1], due + HANDOFF_GRACE),
		OutageTurn::Now
	);
	// A Run that left the Outage goes on.
	assert_eq!(turn_of(&state, Uuid::from_u128(9), now), OutageTurn::Now);
}

#[rstest::rstest]
#[tokio::test]
async fn detach_and_a_given_up_probe_name_the_earliest_joined_member(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	database.tenant("acme").await;
	let pool = database.pool().await;
	let gate = |run| Gate::new(&pool, "acme", "Provider", &["rep-order"], run);
	let first = gate(Uuid::new_v4());
	let second = gate(Uuid::from_u128(u128::MAX - 1));
	let third = gate(Uuid::from_u128(1));
	let timeout = Duration::seconds(10);
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			let opened = first.admit(outside, timeout).await.unwrap();
			first
				.failed(outside, opened, "unavailable", Duration::seconds(1))
				.await
				.unwrap();
			// `second` joins before `third`, even though `third` has the smaller UUID.
			refusal(second.admit(outside, timeout).await);
			tokio::time::sleep(std::time::Duration::from_millis(20)).await;
			refusal(third.admit(outside, timeout).await);
			// A due probe still belongs to the representative.
			first
				.change(outside, |state| {
					state.open.as_mut().unwrap().due = Utc::now() - Duration::seconds(10);
				})
				.await
				.unwrap();
			refusal(second.admit(outside, timeout).await);
			refusal(third.admit(outside, timeout).await);

			let mut tx = pool
				.begin(&TenancyScope::tenant("acme").unwrap())
				.await
				.unwrap();
			detach(&mut *tx, first.run).await.unwrap();
			tx.commit().await.unwrap();
			refusal(third.admit(outside, timeout).await);
			let ticket = second.admit(outside, timeout).await.unwrap();

			// Something else kept `second` from probing, so `third` is next.
			second.yield_retry(outside, ticket).await;
			let representative = second
				.change(outside, |state| state.open.as_ref().unwrap().representative)
				.await
				.unwrap();
			assert_eq!(representative, third.run);
			assert!(refusal(third.admit(outside, timeout).await).probes);
		},
	))
	.await;
}

#[rstest::rstest]
#[tokio::test]
async fn refused_uses_adr_0184_cadence_for_representative_and_members(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	database.tenant("acme").await;
	let pool = database.pool().await;
	let gate = || {
		Gate::new(
			&pool,
			"acme",
			"Execution Pod",
			&["pod-refused"],
			Uuid::new_v4(),
		)
	};
	let own = gate().refused("pod_unavailable").await.unwrap();
	let delay = own.next_try - Utc::now();
	assert!(own.probes);
	assert!(
		delay <= Duration::milliseconds(2400),
		"expected about 2 s before the first probe, got {delay}"
	);
	let other = gate().refused("pod_unavailable").await.unwrap();
	assert!(!other.probes);
	assert_safety_net(&other, 30);
}
