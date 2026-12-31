//! What the lifecycle of a plan counts on: one worker at a time holds the refresh of a plan, and
//! whoever lost it changes nothing any more.
use super::*;
use crate::models::PlanConnections;
use aidash_domain::plan_connections::{PlanConnection, Scope, State};
use app::plan_connections::{
	ClaimOutcome, CommitRefreshOutcome, RefreshClaim, RefreshClaimState as Phase, Repository,
	Snapshot, StateUpdate,
};

const EVENT: &str = "plan_connection.tested";
const ACTOR: &str = "owner";
const INTENT: &str = "plan/versions/2";

fn lease() -> Duration {
	Duration::seconds(60)
}

/// A lease that has ended when the next one asks.
fn over() -> Duration {
	Duration::seconds(-1)
}

/// What the next change makes of `row`.
fn after(row: &PlanConnection) -> PlanConnection {
	PlanConnection {
		revision: row.revision + 1,
		..row.clone()
	}
}

fn rotated(row: &PlanConnection) -> PlanConnection {
	PlanConnection {
		pinned_version: Some("plan/versions/3".into()),
		refreshed_at: Some(Utc::now()),
		..after(row)
	}
}

/// A stranger that guessed everything about the claim except who holds it.
fn forged(claim: RefreshClaim) -> RefreshClaim {
	RefreshClaim {
		owner: Uuid::now_v7(),
		..claim
	}
}

/// The plan of `person` as a sign-in registers it, before it has any token.
pub(super) async fn registered(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
) -> (Scope, PlanConnection) {
	let (tenant, _) = app::tenants::first_login(outside, store, person, Utc::now())
		.await
		.unwrap();
	let scope = Scope::of(&tenant, person).unwrap();
	let (id, now) = (Uuid::now_v7(), Utc::now());
	let row = PlanConnection {
		id,
		tenant_id: tenant.id,
		owner_identity_id: person,
		provider: aidash_domain::provider_credentials::Provider::Chatgpt,
		client_id: "client".into(),
		account: "account".into(),
		secret_resource: plan::service(store).unwrap().store.plan_resource(id),
		pinned_version: None,
		state: State::NeedsReconnection,
		access_expires_at: now,
		earliest_refresh_at: None,
		refresh_expires_at: now,
		connected_at: now,
		refreshed_at: None,
		revision: 1,
	};
	assert!(
		store
			.insert_registered(outside, &row, false, EVENT, ACTOR)
			.await
			.unwrap()
	);
	(scope, row)
}

/// The same plan after its first grant. The grant itself is not stored.
pub(super) async fn connected(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
) -> (Scope, PlanConnection) {
	let (scope, row) = registered(store, outside, person).await;
	let row = reconnect(store, outside, &scope, &row).await;
	(scope, row)
}

async fn reconnect(
	store: &Store,
	outside: &mut OutsideTx,
	scope: &Scope,
	row: &PlanConnection,
) -> PlanConnection {
	let now = Utc::now();
	let next = PlanConnection {
		pinned_version: Some("plan/versions/1".into()),
		state: State::Active,
		access_expires_at: now + Duration::hours(1),
		refresh_expires_at: now + Duration::days(30),
		..after(row)
	};
	let generation = generation(&seen(store, outside, scope).await);
	store
		.save_reconnected(
			outside,
			scope,
			row.revision,
			generation,
			&next,
			EVENT,
			ACTOR,
		)
		.await
		.unwrap();
	next
}

async fn seen(store: &Store, outside: &mut OutsideTx, scope: &Scope) -> Snapshot {
	store.read_snapshot(outside, scope).await.unwrap()
}

fn generation(seen: &Snapshot) -> i64 {
	seen.claim.as_ref().unwrap().generation()
}

fn is_idle(seen: &Snapshot) -> bool {
	matches!(seen.claim, Some(Phase::Idle { .. }))
}

async fn claim(
	store: &Store,
	outside: &mut OutsideTx,
	scope: &Scope,
	row: &PlanConnection,
	lease: Duration,
) -> RefreshClaim {
	let outcome = store
		.acquire_refresh_claim(outside, scope, &row.pin(), row.revision, lease)
		.await
		.unwrap();
	match outcome {
		ClaimOutcome::Acquired(claim) => claim,
		other => panic!("the plan was not free: {other:?}"),
	}
}

#[tokio::test]
async fn one_worker_at_a_time_refreshes_a_plan_and_commits_it_once() {
	let (_db, store, _, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let (scope, row) = connected(&store, outside, person).await;
		let mut other = row.pin();
		other.account = "another account".into();
		for (pin, revision) in [(row.pin(), row.revision - 1), (other, row.revision)] {
			assert_eq!(
				store
					.acquire_refresh_claim(outside, &scope, &pin, revision, lease())
					.await
					.unwrap(),
				ClaimOutcome::Moved
			);
		}

		let held = claim(&store, outside, &scope, &row, lease()).await;
		assert_eq!(
			store
				.acquire_refresh_claim(outside, &scope, &row.pin(), row.revision, lease())
				.await
				.unwrap(),
			ClaimOutcome::Busy
		);
		assert!(matches!(
			seen(&store, outside, &scope).await.claim,
			Some(Phase::Claimed { claim, .. }) if claim == held
		));
		let ineligible = PlanConnection {
			state: State::Ineligible,
			..after(&row)
		};
		assert!(
			!store
				.save_state(outside, &scope, row.revision, &ineligible, EVENT, ACTOR)
				.await
				.unwrap(),
			"the refresh decides first"
		);

		// Only the holder may send the refresh, and only once.
		for (by, sent) in [(forged(held), false), (held, true), (held, false)] {
			assert_eq!(
				store
					.mark_refresh_dispatched(outside, &scope, by, INTENT, lease())
					.await
					.unwrap(),
				sent
			);
		}
		assert!(matches!(
			seen(&store, outside, &scope).await.claim,
			Some(Phase::Dispatched { claim, intent_version, .. })
				if claim == held && intent_version == INTENT
		));

		let next = rotated(&row);
		for (by, intent) in [(forged(held), INTENT), (held, "plan/versions/9")] {
			assert_eq!(
				store
					.commit_refreshed(outside, &scope, by, intent, &next, EVENT, ACTOR)
					.await
					.unwrap(),
				CommitRefreshOutcome::Stale
			);
		}
		let stranger = PlanConnection {
			account: "another account".into(),
			..next.clone()
		};
		assert!(matches!(
			store
				.commit_refreshed(outside, &scope, held, INTENT, &stranger, EVENT, ACTOR)
				.await,
			Err(app::Error::Conflict(_))
		));
		let before = seen(&store, outside, &scope).await.row.unwrap();
		assert_eq!(
			(before.revision, before.pinned_version),
			(row.revision, row.pinned_version.clone())
		);
		for outcome in [CommitRefreshOutcome::Committed, CommitRefreshOutcome::Stale] {
			assert_eq!(
				store
					.commit_refreshed(outside, &scope, held, INTENT, &next, EVENT, ACTOR)
					.await
					.unwrap(),
				outcome
			);
		}
		let done = seen(&store, outside, &scope).await;
		assert!(is_idle(&done) && generation(&done) > held.generation);
		let done = done.row.unwrap();
		assert_eq!(done.revision, next.revision);
		assert_eq!(done.pinned_version, next.pinned_version);
		assert!(done.refreshed_at.is_some());

		let ineligible = PlanConnection {
			state: State::Ineligible,
			..after(&done)
		};
		for (revision, saved) in [(row.revision, false), (done.revision, true)] {
			assert_eq!(
				store
					.save_state(outside, &scope, revision, &ineligible, EVENT, ACTOR)
					.await
					.unwrap(),
				saved
			);
		}
		let last = store.settled_row(outside, &scope).await.unwrap().unwrap();
		assert_eq!(last.state, State::Ineligible);
	})
	.await;
}

#[tokio::test]
async fn a_worker_whose_lease_ended_leaves_the_plan_to_recovery() {
	let (_db, store, _, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let (scope, row) = connected(&store, outside, person).await;
		let first = claim(&store, outside, &scope, &row, over()).await;
		// The next one does not refresh. It learns that somebody may have done so.
		let outcome = store
			.acquire_refresh_claim(outside, &scope, &row.pin(), row.revision, lease())
			.await
			.unwrap();
		let ClaimOutcome::Uncertain {
			generation: uncertain,
			base_revision,
			intent_version: None,
		} = outcome
		else {
			panic!("an expired claim was given away: {outcome:?}")
		};
		assert_eq!(base_revision, row.revision);
		assert!(uncertain > first.generation);
		assert_eq!(
			seen(&store, outside, &scope).await.claim,
			Some(Phase::Uncertain {
				generation: uncertain,
				base_revision,
				intent_version: None,
			})
		);
		// Nothing was sent, so the plan is free again.
		for (generation, freed) in [(first.generation, false), (uncertain, true)] {
			assert_eq!(
				store
					.release_undispatched_expired_claim(outside, &scope, generation, row.revision)
					.await
					.unwrap(),
				freed
			);
		}
		assert!(is_idle(&seen(&store, outside, &scope).await));

		// This one sent the refresh, and its answer came too late.
		let late = claim(&store, outside, &scope, &row, lease()).await;
		assert!(
			store
				.mark_refresh_dispatched(outside, &scope, late, INTENT, over())
				.await
				.unwrap()
		);
		let next = rotated(&row);
		assert_eq!(
			store
				.commit_refreshed(outside, &scope, late, INTENT, &next, EVENT, ACTOR)
				.await
				.unwrap(),
			CommitRefreshOutcome::Expired
		);
		let left = seen(&store, outside, &scope).await;
		assert_eq!(left.row.as_ref().unwrap().revision, row.revision);
		let uncertain = generation(&left);
		assert!(matches!(
			left.claim,
			Some(Phase::Uncertain { intent_version: Some(intent), .. }) if intent == INTENT
		));
		assert!(
			!store
				.release_undispatched_expired_claim(outside, &scope, uncertain, row.revision)
				.await
				.unwrap(),
			"a refresh that was sent is not forgotten"
		);
		// Recovery found the new tokens and takes them over, once.
		for (generation, recovered) in [
			(late.generation, false),
			(uncertain, true),
			(uncertain, false),
		] {
			assert_eq!(
				store
					.commit_recovered(
						outside,
						&scope,
						row.revision,
						Some(generation),
						&next,
						EVENT,
						ACTOR,
					)
					.await
					.unwrap(),
				recovered
			);
		}
		let done = seen(&store, outside, &scope).await;
		assert!(is_idle(&done));
		assert_eq!(done.row.unwrap().pinned_version, next.pinned_version);
	})
	.await;
}

#[tokio::test]
async fn a_failed_refresh_frees_the_plan_or_asks_for_a_new_sign_in() {
	let (_db, store, _, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let (scope, row) = connected(&store, outside, person).await;
		// The token was not spent.
		let held = claim(&store, outside, &scope, &row, lease()).await;
		assert!(
			store
				.mark_refresh_dispatched(outside, &scope, held, INTENT, lease())
				.await
				.unwrap()
		);
		for (intent, freed) in [(None, false), (Some(INTENT.to_owned()), true)] {
			assert_eq!(
				store
					.release_refresh_claim(outside, &scope, held, intent)
					.await
					.unwrap(),
				freed
			);
		}
		assert!(is_idle(&seen(&store, outside, &scope).await));

		// Nobody knows whether it was.
		let held = claim(&store, outside, &scope, &row, lease()).await;
		let stranded = PlanConnection {
			state: State::NeedsReconnection,
			..after(&row)
		};
		for (by, marked) in [
			(None, false),
			(Some(forged(held)), false),
			(Some(held), true),
		] {
			let strand = StateUpdate {
				row: stranded.clone(),
				event: EVENT,
				actor: ACTOR.into(),
			};
			assert_eq!(
				store
					.mark_refresh_uncertain(
						outside,
						&scope,
						by,
						row.revision,
						Some(held.generation),
						Some(INTENT.into()),
						Some(strand),
					)
					.await
					.unwrap(),
				marked
			);
		}
		let left = seen(&store, outside, &scope).await;
		assert!(matches!(
			&left.claim,
			Some(Phase::Uncertain { base_revision, intent_version: Some(intent), .. })
				if *base_revision == row.revision && intent == INTENT
		));
		let left = left.row.unwrap();
		assert_eq!(left.state, State::NeedsReconnection);
		assert_eq!(left.revision, stranded.revision);

		// The provider ended the grant, so its tokens go. A new sign-in had brought it back.
		let row = reconnect(&store, outside, &scope, &left).await;
		let held = claim(&store, outside, &scope, &row, lease()).await;
		let discarded = PlanConnection {
			state: State::NeedsReconnection,
			pinned_version: None,
			..after(&row)
		};
		for (by, done) in [
			(None, false),
			(Some(forged(held)), false),
			(Some(held), true),
		] {
			assert_eq!(
				store
					.finish_discard(outside, &scope, by, row.revision, &discarded, EVENT, ACTOR)
					.await
					.unwrap(),
				done
			);
		}
		let left = seen(&store, outside, &scope).await;
		assert!(is_idle(&left));
		let left = left.row.unwrap();
		assert_eq!(left.state, State::NeedsReconnection);
		assert_eq!(left.pinned_version, None);
	})
	.await;
}

#[tokio::test]
async fn an_ending_keeps_everyone_else_away_until_it_is_over_or_given_up() {
	let (_db, store, _, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let (scope, row) = connected(&store, outside, person).await;
		assert!(matches!(
			store
				.begin_disconnect(outside, &scope, row.revision - 1)
				.await,
			Err(app::Error::Conflict(_))
		));
		let refresh = claim(&store, outside, &scope, &row, lease()).await;
		let ending = store
			.begin_disconnect(outside, &scope, row.revision)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(ending.row.id, row.id);
		assert!(ending.claim.generation > refresh.generation);
		assert!(
			!store
				.mark_refresh_dispatched(outside, &scope, refresh, INTENT, lease())
				.await
				.unwrap(),
			"the refresh lost the plan before it was sent"
		);
		let joined = store
			.begin_disconnect(outside, &scope, row.revision)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(joined.claim, ending.claim);
		let again = after(&row);
		let refused = store
			.save_reconnected(
				outside,
				&scope,
				row.revision,
				ending.claim.generation,
				&again,
				EVENT,
				ACTOR,
			)
			.await
			.unwrap_err();
		assert!(refused.to_string().contains("being disconnected"));
		store
			.extend_ending(outside, &scope, ending.claim)
			.await
			.unwrap();
		assert!(matches!(
			store
				.extend_ending(outside, &scope, forged(ending.claim))
				.await,
			Err(app::Error::Conflict(_))
		));
		assert!(matches!(
			store
				.finish_disconnect(outside, &again, true, EVENT, ACTOR)
				.await,
			Err(app::Error::Conflict(_))
		));

		// Giving it up needs its holder, and lets a retry begin at once.
		store
			.release_ending(outside, &scope, forged(ending.claim))
			.await
			.unwrap();
		assert!(matches!(
			seen(&store, outside, &scope).await.claim,
			Some(Phase::Ending { claim, .. }) if claim == ending.claim
		));
		store
			.release_ending(outside, &scope, ending.claim)
			.await
			.unwrap();
		let left = seen(&store, outside, &scope).await;
		assert!(matches!(left.claim, Some(Phase::Uncertain { .. })));
		assert!(matches!(
			store
				.finish_disconnect(outside, &ending.row, true, EVENT, ACTOR)
				.await,
			Err(app::Error::Conflict(_))
		));
		assert!(matches!(
			store
				.save_reconnected(
					outside,
					&scope,
					row.revision - 1,
					generation(&left),
					&again,
					EVENT,
					ACTOR,
				)
				.await,
			Err(app::Error::Conflict(_))
		));
		let retried = store
			.begin_disconnect(outside, &scope, row.revision)
			.await
			.unwrap()
			.unwrap();
		assert_ne!(retried.claim, ending.claim);
		store
			.finish_disconnect(outside, &retried.row, true, EVENT, ACTOR)
			.await
			.unwrap();

		let gone = seen(&store, outside, &scope).await;
		assert!(gone.row.is_none() && gone.claim.is_none());
		assert!(
			store
				.begin_disconnect(outside, &scope, row.revision)
				.await
				.unwrap()
				.is_none()
		);
		assert!(matches!(
			store.extend_ending(outside, &scope, retried.claim).await,
			Err(app::Error::NotFound(_))
		));
		assert!(matches!(
			store
				.finish_disconnect(outside, &retried.row, true, EVENT, ACTOR)
				.await,
			Err(app::Error::NotFound(_))
		));
	})
	.await;
}

#[tokio::test]
async fn a_person_has_one_plan_and_a_reconnection_never_brings_an_ended_one_back() {
	let (_db, store, _, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let (scope, row) = registered(&store, outside, person).await;
		let second = PlanConnection {
			id: Uuid::now_v7(),
			..row.clone()
		};
		assert!(
			!store
				.insert_registered(outside, &second, false, EVENT, ACTOR)
				.await
				.unwrap()
		);
		let stranger = PlanConnection {
			owner_identity_id: Uuid::now_v7().into(),
			..second.clone()
		};
		assert!(matches!(
			store
				.insert_registered(outside, &stranger, false, EVENT, ACTOR)
				.await,
			Err(app::Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		));
		let kept = seen(&store, outside, &scope).await.row.unwrap();
		assert_eq!(kept.id, row.id);

		let ending = store
			.begin_disconnect(outside, &scope, row.revision)
			.await
			.unwrap()
			.unwrap();
		store
			.finish_disconnect(outside, &ending.row, true, EVENT, ACTOR)
			.await
			.unwrap();
		assert!(matches!(
			store
				.insert_registered(outside, &second, true, EVENT, ACTOR)
				.await,
			Err(app::Error::Conflict(_))
		));
		assert!(seen(&store, outside, &scope).await.row.is_none());
	})
	.await;
}

/// A journal that nobody can read says nothing about who spends the token.
#[tokio::test]
async fn a_damaged_journal_is_an_error_and_never_a_free_plan() {
	let (_db, store, _, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let (scope, _) = connected(&store, outside, person).await;
		let tenant = scope.tenant_id();
		let sound = store
			.in_tenant(outside, tenant, async |tx| {
				Ok(PlanConnections::rows(tx, tenant.get())
					.await?
					.pop()
					.unwrap())
			})
			.await
			.unwrap();
		let held = json!({
			"refresh_owner": Uuid::now_v7(),
			"refresh_base_revision": sound.revision,
			"refresh_lease_until": Utc::now(),
		});
		let state = |name: &str, held: &Value| {
			let mut claim = held.clone();
			claim["refresh_state"] = json!(name);
			claim
		};
		for damage in [
			json!({"refresh_generation": "one"}),
			state("uncertain", &json!({})),
			state("claimed", &json!({})),
			state("dispatched", &held),
			state("paused", &held),
		] {
			let mut row = sound.clone();
			row.claim_state
				.as_object_mut()
				.unwrap()
				.extend(damage.as_object().unwrap().clone());
			store
				.in_tenant(outside, tenant, async |tx| row.put(tx).await)
				.await
				.unwrap();
			let error = store.read_snapshot(outside, &scope).await.unwrap_err();
			assert!(matches!(Error::from(error), Error::Internal(_)), "{damage}");
		}
	})
	.await;
}
