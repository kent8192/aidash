//! What a call, a reconnection or a disconnect makes of work that another
//! worker left unfinished or finishes meanwhile. A spent refresh token is never
//! sent twice, and nobody's grant is lost or left live by accident.
use super::*;

const PAST: Duration = Duration::seconds(-1);
const AHEAD: Duration = Duration::minutes(1);

/// Another worker over the same database and Secret Store.
fn other_worker(fixture: &Fixture) -> Fixture {
	let authorization = Arc::new(FakeAuthorization::default());
	Fixture {
		repo: fixture.repo.clone(),
		store: fixture.store.clone(),
		service: Service {
			repository: Arc::new(fixture.repo.clone()),
			store: Arc::new(fixture.store.clone()),
			reader: Arc::new(fixture.store.clone()),
			authorization: authorization.clone(),
		},
		authorization,
	}
}
async fn connected(authorization: FakeAuthorization) -> (Fixture, PlanConnection) {
	let fixture = fixture(authorization);
	connect(&fixture, None, Some("oaiapp_1")).await.unwrap();
	let row = only_row(&fixture).await;
	(fixture, row)
}
async fn status(fixture: &Fixture) -> Result<State> {
	crate::OutsideTx::test_root(async |outside| fixture.service.status(outside, &owner()).await)
		.await
		.map(|status| status.unwrap().state)
}
async fn disconnect(fixture: &Fixture, revision: i64) -> Result<bool> {
	crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.disconnect(outside, &owner(), revision, "alice")
			.await
	})
	.await
	.map(|ended| ended.revoked)
}
async fn store(fixture: &Fixture, row: &PlanConnection, value: &SecretString) -> String {
	crate::OutsideTx::test_root(async |outside| {
		fixture
			.store
			.add_version(outside, TENANT, &row.secret_resource, value)
			.await
	})
	.await
	.unwrap()
}
fn refreshes(fixture: &Fixture) -> usize {
	fixture.authorization.calls.lock().unwrap().refreshes
}
fn revoked(fixture: &Fixture) -> Vec<String> {
	fixture.authorization.calls.lock().unwrap().revoked.clone()
}
fn needs_reconnection<T>(result: &Result<T>) -> bool {
	matches!(result, Err(Error::Plan(Failure::NeedsReconnection)))
}
/// Temporary: the caller tries again and nobody is asked to reconnect.
fn unavailable<T>(result: &Result<T>) -> bool {
	matches!(result, Err(Error::Upstream(_)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Left {
	NoClaim,
	Claimed,
	Dispatched,
	Ending,
	Uncertain,
}
/// The claim another worker holds on `row`, or left when its lease ended.
fn claim_on(row: &PlanConnection, left: Left, lease: Duration) -> Option<RefreshClaimState> {
	let claim = RefreshClaim {
		connection: row.id,
		owner: Uuid::from_u128(77),
		generation: 7,
		base_revision: row.revision,
	};
	let lease_until = Utc::now() + lease;
	Some(match left {
		Left::NoClaim => return None,
		Left::Claimed => RefreshClaimState::Claimed { claim, lease_until },
		Left::Dispatched => RefreshClaimState::Dispatched {
			claim,
			lease_until,
			intent_version: format!("{}/versions/9", row.secret_resource),
		},
		Left::Ending => RefreshClaimState::Ending {
			claim,
			lease_until,
			intent_version: None,
		},
		Left::Uncertain => RefreshClaimState::Uncertain {
			generation: 7,
			base_revision: row.revision,
			intent_version: None,
		},
	})
}
async fn leave(repo: &Repo, row: &PlanConnection, left: Left, lease: Duration) {
	let mut data = repo.0.lock().await;
	data.claims.remove(&row.id);
	if let Some(claim) = claim_on(row, left, lease) {
		data.claims.insert(row.id, claim);
	}
}

/// A worker that stopped before it wrote its intent sent nothing to OpenAI, so
/// the connection goes on as if it had never started.
#[rstest::rstest]
#[case(Left::NoClaim)]
#[case(Left::Claimed)]
#[case(Left::Ending)]
#[case(Left::Uncertain)]
#[tokio::test]
async fn a_claim_that_sent_nothing_does_not_cost_the_connection(#[case] left: Left) {
	let (fixture, row) = connected(FakeAuthorization::default()).await;
	leave(&fixture.repo, &row, left, PAST).await;
	assert_eq!(bearer(&fixture, &row.pin()).await.unwrap(), "access-1");
	assert_eq!(refreshes(&fixture), 0);
	leave(&fixture.repo, &row, left, PAST).await;
	set_row(&fixture, |row| row.access_expires_at = Utc::now()).await;
	assert_eq!(bearer(&fixture, &row.pin()).await.unwrap(), "access-r1");
	assert_eq!(refreshes(&fixture), 1);
	assert_eq!(status(&fixture).await.unwrap(), State::Active);
}

/// A claim that may have spent the refresh token, or whose tokens are gone,
/// asks for a reconnection. The token is not sent to find out.
#[rstest::rstest]
#[case::dispatched_without_a_trace(Left::Dispatched, false, false)]
#[case::intent_without_a_claim(Left::NoClaim, true, false)]
#[case::pin_gone(Left::NoClaim, false, true)]
#[tokio::test]
async fn an_unproven_refresh_asks_for_reconnection(
	#[case] left: Left,
	#[case] intent: bool,
	#[case] pin_gone: bool,
) {
	let (fixture, row) = connected(FakeAuthorization::default()).await;
	leave(&fixture.repo, &row, left, PAST).await;
	if intent {
		let intent = StoredVersion::Intent {
			refresh_intent: RefreshIntent::for_row(&row),
		};
		store(&fixture, &row, &intent.seal()).await;
	}
	if pin_gone {
		for versions in fixture.store.0.lock().unwrap().values_mut() {
			versions.clear();
		}
	}
	assert!(needs_reconnection(&bearer(&fixture, &row.pin()).await));
	assert_eq!(only_row(&fixture).await.state, State::NeedsReconnection);
	assert_eq!(status(&fixture).await.unwrap(), State::NeedsReconnection);
	assert_eq!(refreshes(&fixture), 0);
	if intent || pin_gone {
		// Nobody can say that the unknown grant ended.
		assert!(!disconnect(&fixture, row.revision + 1).await.unwrap());
	}
}

/// Whoever settles an old claim looks again if the connection changed since it
/// read it, and leaves that change as it is.
#[rstest::rstest]
#[case(Left::Claimed, false)]
#[case(Left::Dispatched, false)]
#[case(Left::Ending, false)]
#[case(Left::Uncertain, false)]
#[case(Left::NoClaim, true)]
#[tokio::test]
async fn recovery_does_not_overwrite_a_change_made_meanwhile(
	#[case] left: Left,
	#[case] intent: bool,
) {
	let (fixture, row) = connected(FakeAuthorization::default()).await;
	leave(&fixture.repo, &row, left, PAST).await;
	if intent {
		let intent = StoredVersion::Intent {
			refresh_intent: RefreshIntent::for_row(&row),
		};
		store(&fixture, &row, &intent.seal()).await;
	}
	let events = {
		let mut data = fixture.repo.0.lock().await;
		data.after_snapshot = Some(|row| row.state = State::Ineligible);
		data.events.clone()
	};
	assert!(matches!(
		bearer(&fixture, &row.pin()).await,
		Err(Error::Plan(Failure::Ineligible))
	));
	let after = only_row(&fixture).await;
	assert_eq!(after.state, State::Ineligible);
	assert_eq!(after.revision, row.revision + 1);
	assert_eq!(after.pinned_version, row.pinned_version);
	assert_eq!(fixture.repo.0.lock().await.events, events);
	assert_eq!(refreshes(&fixture), 0);
}

/// An unsettled claim on another revision proves nothing about this one.
#[tokio::test]
async fn a_claim_on_another_revision_is_not_settled_by_a_guess() {
	let (fixture, row) = connected(FakeAuthorization::default()).await;
	let mut earlier = row.clone();
	earlier.revision -= 1;
	leave(&fixture.repo, &earlier, Left::Uncertain, PAST).await;
	assert!(unavailable(&status(&fixture).await));
	assert!(unavailable(&bearer(&fixture, &row.pin()).await));
	assert_eq!(only_row(&fixture).await.revision, row.revision);
	assert_eq!(refreshes(&fixture), 0);
}

#[tokio::test]
async fn status_reads_a_connection_that_another_worker_is_refreshing() {
	let (fixture, row) = connected(FakeAuthorization::default()).await;
	leave(&fixture.repo, &row, Left::Claimed, AHEAD).await;
	let held = fixture.repo.0.lock().await.claims.clone();
	assert_eq!(status(&fixture).await.unwrap(), State::Active);
	// Unused past its refresh lifetime, it already needs a reconnection.
	set_row(&fixture, |row| row.refresh_expires_at = Utc::now() + PAST).await;
	assert_eq!(status(&fixture).await.unwrap(), State::NeedsReconnection);
	assert_eq!(only_row(&fixture).await.state, State::Active);
	assert_eq!(fixture.repo.0.lock().await.claims, held);
}

/// Whoever holds the claim records the outcome itself. Everybody else waits.
#[rstest::rstest]
#[tokio::test]
async fn a_call_waits_for_the_worker_that_holds_the_claim(
	#[values("lapsed", "unreadable", "expiring")] found: &str,
) {
	let (fixture, row) = connected(FakeAuthorization::default()).await;
	leave(&fixture.repo, &row, Left::Claimed, AHEAD).await;
	match found {
		"lapsed" => set_row(&fixture, |row| row.refresh_expires_at = Utc::now() + PAST).await,
		"expiring" => set_row(&fixture, |row| row.access_expires_at = Utc::now()).await,
		_ => {
			fixture.store.1.lock().unwrap().read =
				Some((row.pinned_version.clone().unwrap(), false));
		}
	}
	assert!(unavailable(&bearer(&fixture, &row.pin()).await));
	let after = only_row(&fixture).await;
	assert_eq!((after.state, after.revision), (State::Active, row.revision));
	assert_eq!(fixture.store.plaintexts().len(), 1);
	assert_eq!(refreshes(&fixture), 0);
}

/// A pin the Store refuses for good needs a reconnection; a Store that cannot
/// be reached for now does not.
#[rstest::rstest]
#[case::refused(false, false)]
#[case::unreachable_pin(true, false)]
#[case::unreachable_journal(true, true)]
#[tokio::test]
async fn only_a_lost_pin_ends_the_connection(#[case] unreachable: bool, #[case] journal: bool) {
	let (fixture, row) = connected(FakeAuthorization::default()).await;
	if journal {
		let other = Tokens::seal(&issued("access-2", "refresh-2", None));
		store(&fixture, &row, &other).await;
	}
	{
		let mut faults = fixture.store.1.lock().unwrap();
		faults.unreachable = unreachable;
		faults.read = Some((row.pinned_version.clone().unwrap(), false));
	}
	let served = bearer(&fixture, &row.pin()).await;
	let after = only_row(&fixture).await;
	if unreachable {
		assert!(unavailable(&served));
		assert_eq!((after.state, after.revision), (State::Active, row.revision));
	} else {
		assert!(needs_reconnection(&served));
		assert_eq!(after.state, State::NeedsReconnection);
		// Disconnecting still finds the version it cannot read.
		assert_eq!(after.pinned_version, row.pinned_version);
	}
}

/// Another worker takes, or lost, the claim after this call read the
/// connection and before it asked for the claim.
#[rstest::rstest]
#[case::refreshing(Left::Claimed, AHEAD)]
#[case::stopped_before_sending(Left::Claimed, PAST)]
#[case::stopped_after_sending(Left::Dispatched, PAST)]
#[tokio::test]
async fn a_claim_taken_while_this_call_reads_decides_its_refresh(
	#[case] left: Left,
	#[case] lease: Duration,
) {
	let (fixture, pin) = expiring(FakeAuthorization::default()).await;
	let row = only_row(&fixture).await;
	let repo = fixture.repo.clone();
	fixture.store.1.lock().unwrap().during_versions = Some(Box::pin(async move {
		leave(&repo, &row, left, lease).await;
	}));
	let served = bearer(&fixture, &pin).await;
	let state = only_row(&fixture).await.state;
	if lease == AHEAD {
		assert!(unavailable(&served));
		assert_eq!((state, refreshes(&fixture)), (State::Active, 0));
	} else if left == Left::Claimed {
		assert_eq!(served.unwrap(), "access-r1");
		assert_eq!((state, refreshes(&fixture)), (State::Active, 1));
	} else {
		assert!(needs_reconnection(&served));
		assert_eq!((state, refreshes(&fixture)), (State::NeedsReconnection, 0));
	}
}

/// Another worker stored its rotated pair and stopped before it recorded it.
/// This call adopts that pair instead of spending the old token again.
#[tokio::test(start_paused = true)]
async fn a_pair_stored_while_this_call_reads_is_adopted() {
	let (fixture, pin) = expiring(FakeAuthorization::default()).await;
	let other = other_worker(&fixture);
	let refreshing = other.authorization.clone();
	let pinned = pin.clone();
	fixture.store.1.lock().unwrap().during_versions = Some(Box::pin(async move {
		other.repo.0.lock().await.failing_commits = COMMIT_ATTEMPTS;
		assert!(bearer(&other, &pinned).await.is_err());
		other.repo.0.lock().await.expire_claims();
	}));
	assert_eq!(bearer(&fixture, &pin).await.unwrap(), "access-r1");
	assert_eq!(refreshing.calls.lock().unwrap().refreshes, 1);
	assert_eq!(refreshes(&fixture), 0);
	assert_eq!(only_row(&fixture).await.state, State::Active);
}

/// The adapter's answer is checked too: no path uses or ends a connection of
/// another Personal Tenant.
#[tokio::test]
async fn a_row_of_another_tenant_is_never_used() {
	let (fixture, row) = connected(FakeAuthorization::default()).await;
	set_row(&fixture, |row| row.tenant_id = Uuid::from_u128(99).into()).await;
	fixture.repo.0.lock().await.unfiltered = true;
	assert!(matches!(
		bearer(&fixture, &row.pin()).await,
		Err(Error::Plan(Failure::NotConnected))
	));
	assert!(matches!(
		status(&fixture).await,
		Err(Error::Plan(Failure::NotConnected))
	));
	assert!(matches!(
		disconnect(&fixture, row.revision).await,
		Err(Error::Plan(Failure::NotConnected))
	));
	assert!(revoked(&fixture).is_empty());
	assert_eq!(fixture.store.plaintexts().len(), 1);
	assert_eq!(only_row(&fixture).await.id, row.id);
}

/// A grant that Aidash cannot use is revoked and nothing of it is stored. An
/// unconfirmed revocation does not hide why it was refused.
#[rstest::rstest]
#[tokio::test]
async fn unusable_grants_are_revoked_and_not_stored(#[values(false, true)] revoke_fails: bool) {
	type Grant = (&'static str, fn(&mut Issued));
	let grants: [Grant; 4] = [
		("no ID token", |issued| issued.id_token = None),
		("no access token", |issued| {
			issued.access_token = String::new().into();
		}),
		("already expired", |issued| issued.expires_in = 0),
		("more than a day", |issued| issued.expires_in = 86_401),
	];
	for (name, change) in grants {
		let fixture = fixture(FakeAuthorization {
			exchanged: Some(change),
			revoke_fails,
			..FakeAuthorization::default()
		});
		let refused = connect(&fixture, None, Some("oaiapp_1")).await;
		if name == "no ID token" {
			assert!(matches!(refused, Err(Error::Invalid(_))), "{name}");
		} else {
			assert!(unavailable(&refused), "{name}");
		}
		assert_eq!(revoked(&fixture), vec!["refresh-1"], "{name}");
		assert_eq!(fixture.store.resources(), 0, "{name}");
		assert!(fixture.repo.0.lock().await.rows.is_empty(), "{name}");
	}
}

/// The old refresh token is spent, so a reply Aidash cannot use ends the
/// connection. If that cannot be recorded, a later call finds the intent.
#[rstest::rstest]
#[tokio::test]
async fn an_unusable_refresh_reply_ends_the_connection(#[values(false, true)] cleanup_fails: bool) {
	let (fixture, pin) = expiring(FakeAuthorization {
		refreshed: Some(|issued| issued.expires_in = 0),
		..FakeAuthorization::default()
	})
	.await;
	fixture.store.1.lock().unwrap().destroy = cleanup_fails;
	let first = bearer(&fixture, &pin).await;
	assert_eq!(revoked(&fixture), vec!["refresh-r1"]);
	if cleanup_fails {
		assert!(unavailable(&first));
		assert_eq!(only_row(&fixture).await.state, State::Active);
		fixture.store.1.lock().unwrap().destroy = false;
		fixture.repo.0.lock().await.expire_claims();
		assert!(needs_reconnection(&bearer(&fixture, &pin).await));
	} else {
		assert!(needs_reconnection(&first));
		assert!(fixture.store.plaintexts().is_empty());
	}
	assert_eq!(only_row(&fixture).await.state, State::NeedsReconnection);
	assert_eq!(refreshes(&fixture), 1);
}

/// A disconnect that takes the connection while OpenAI answers owns its row
/// and its tokens from then on: the refresh leaves both to it.
#[rstest::rstest]
#[case::rejected(RefreshMode::Terminal)]
#[case::without_plan_usage(RefreshMode::WithoutPlanScope)]
#[tokio::test]
async fn an_ended_refresh_leaves_the_tokens_to_the_disconnect(#[case] refresh: RefreshMode) {
	let gate = Arc::new(Gate::default());
	let (fixture, pin) = expiring(FakeAuthorization {
		refresh,
		gate: Some(gate.clone()),
		..FakeAuthorization::default()
	})
	.await;
	let before = only_row(&fixture).await;
	let (served, ()) = tokio::join!(bearer(&fixture, &pin), async {
		gate.arrived.notified().await;
		fixture.repo.0.lock().await.take_ending(before.clone());
		gate.answer.notify_one();
	});
	assert!(needs_reconnection(&served));
	let after = only_row(&fixture).await;
	assert_eq!(
		(after.state, after.revision),
		(State::Active, before.revision)
	);
	assert_eq!(after.pinned_version, before.pinned_version);
	// The pinned pair and the intent that shows the interrupted refresh.
	assert_eq!(fixture.store.plaintexts().len(), 2);
	assert!(!disconnect(&fixture, before.revision).await.unwrap());
	assert!(fixture.store.plaintexts().is_empty());
	assert!(fixture.repo.0.lock().await.rows.is_empty());
}

/// OpenAI answers after the claim's lease ended. Whether or not it rotated the
/// token, the call that follows never sends the old one again.
#[rstest::rstest]
#[case::rotated(RefreshMode::Ok)]
#[case::unavailable(RefreshMode::Unavailable)]
#[tokio::test]
async fn an_answer_after_the_lease_is_settled_by_the_next_call(#[case] refresh: RefreshMode) {
	let gate = Arc::new(Gate::default());
	let (fixture, pin) = expiring(FakeAuthorization {
		refresh,
		gate: Some(gate.clone()),
		..FakeAuthorization::default()
	})
	.await;
	let (served, ()) = tokio::join!(bearer(&fixture, &pin), async {
		gate.arrived.notified().await;
		fixture.repo.0.lock().await.expire_claims();
		gate.answer.notify_one();
	});
	let next = bearer(&fixture, &pin).await;
	if refresh == RefreshMode::Ok {
		assert!(unavailable(&served));
		assert_eq!(next.unwrap(), "access-r1");
	} else {
		assert!(matches!(
			served,
			Err(Error::ProviderRejected { status: 503, .. })
		));
		assert!(needs_reconnection(&next));
	}
	assert_eq!(refreshes(&fixture), 1);
	assert!(revoked(&fixture).is_empty());
}

/// Without its claim a worker may not ask OpenAI, so the token is unspent and
/// the next call refreshes with it.
#[tokio::test]
async fn a_claim_lost_before_dispatch_sends_nothing() {
	let (fixture, pin) = expiring(FakeAuthorization::default()).await;
	let repo = fixture.repo.clone();
	fixture.store.1.lock().unwrap().during_add_version = Some(Box::pin(async move {
		repo.0.lock().await.expire_claims();
	}));
	assert!(unavailable(&bearer(&fixture, &pin).await));
	assert_eq!(refreshes(&fixture), 0);
	assert_eq!(fixture.store.plaintexts().len(), 1);
	assert_eq!(bearer(&fixture, &pin).await.unwrap(), "access-r1");
	assert_eq!(refreshes(&fixture), 1);
}

/// OpenAI did not spend the token. Taking the attempt back survives a short
/// failure; one that lasts reads as an interrupted refresh, never as a free one.
#[rstest::rstest]
#[case::database_once(false, 1)]
#[case::database_lost(false, usize::MAX)]
#[case::store_lost(true, 0)]
#[tokio::test(start_paused = true)]
async fn an_unavailable_refresh_is_taken_back_or_ends(
	#[case] store_fails: bool,
	#[case] failing_releases: usize,
) {
	let (fixture, pin) = expiring(FakeAuthorization {
		refresh: RefreshMode::Unavailable,
		..FakeAuthorization::default()
	})
	.await;
	fixture.store.1.lock().unwrap().destroy = store_fails;
	fixture.repo.0.lock().await.failing_releases = failing_releases;
	let first = bearer(&fixture, &pin).await;
	fixture.store.1.lock().unwrap().destroy = false;
	{
		let mut data = fixture.repo.0.lock().await;
		data.failing_releases = 0;
		data.expire_claims();
	}
	let next = bearer(&fixture, &pin).await;
	if failing_releases == 1 {
		for answer in [first, next] {
			assert!(matches!(
				answer,
				Err(Error::ProviderRejected { status: 503, .. })
			));
		}
		assert_eq!(refreshes(&fixture), 2);
		assert_eq!(only_row(&fixture).await.state, State::Active);
	} else {
		// The failed cleanup is reported, not the provider's answer.
		assert!(matches!(
			first,
			Err(Error::Internal(_) | Error::Upstream(_))
		));
		assert!(needs_reconnection(&next));
		assert_eq!(refreshes(&fixture), 1);
	}
}

/// Two first sign-ins at once make one connection. The later one renews it, or
/// is refused if OpenAI issued it another client.
#[rstest::rstest]
#[case::same_client("oaiapp_1", false)]
#[case::same_client_uncleaned("oaiapp_1", true)]
#[case::other_client("oaiapp_2", false)]
#[tokio::test]
async fn concurrent_first_sign_ins_make_one_connection(
	#[case] client: &'static str,
	#[case] cleanup_fails: bool,
) {
	let fixture = fixture(FakeAuthorization::default());
	let other = other_worker(&fixture);
	let earlier = other.authorization.clone();
	{
		let mut faults = fixture.store.1.lock().unwrap();
		faults.delete = cleanup_fails;
		faults.during_create = Some(Box::pin(async move {
			assert_eq!(
				connect(&other, None, Some(client)).await.unwrap(),
				Outcome::Connected
			);
		}));
	}
	let later = connect(&fixture, None, Some("oaiapp_1")).await;
	let row = only_row(&fixture).await;
	assert_eq!((row.state, row.client_id.as_str()), (State::Active, client));
	if client == "oaiapp_1" {
		assert_eq!(later.unwrap(), Outcome::Reconnected);
		assert!(revoked(&fixture).is_empty());
	} else {
		assert!(matches!(later, Err(Error::Invalid(_))));
		assert_eq!(revoked(&fixture), vec!["refresh-1"]);
	}
	assert!(earlier.calls.lock().unwrap().revoked.is_empty());
	assert_eq!(bearer(&fixture, &row.pin()).await.unwrap(), "access-1");
	// The resource of the registration that lost holds no tokens.
	assert_eq!(fixture.store.plaintexts().len(), 1);
	assert_eq!(fixture.store.resources(), 1 + usize::from(cleanup_fails));
}

/// A registration that did not commit leaves no grant behind. Its empty
/// resource stays only while nobody can say whether a row names it.
#[rstest::rstest]
#[case::refused(true, false)]
#[case::unconfirmed(true, true)]
#[case::without_plan_usage(false, false)]
#[tokio::test]
async fn a_failed_registration_leaves_no_grant(#[case] plan_usage: bool, #[case] unsettled: bool) {
	let mut authorization = FakeAuthorization::default();
	if !plan_usage {
		authorization.scope = Some("openid offline_access".into());
	}
	let fixture = fixture(authorization);
	{
		let mut data = fixture.repo.0.lock().await;
		data.failing_commits = 1;
		data.unsettled = unsettled;
	}
	let outcome = connect(&fixture, None, Some("oaiapp_1")).await;
	if plan_usage {
		assert!(matches!(outcome, Err(Error::Internal(_))));
	} else {
		assert_eq!(outcome.unwrap(), Outcome::PlanUsageNotGranted);
	}
	assert_eq!(revoked(&fixture), vec!["refresh-1"]);
	assert!(fixture.repo.0.lock().await.rows.is_empty());
	assert!(fixture.store.plaintexts().is_empty());
	assert_eq!(fixture.store.resources(), usize::from(unsettled));
}

/// A disconnect reports a revocation only if it could read every grant. It
/// deletes the versions it could not read all the same.
#[tokio::test]
async fn an_unreadable_earlier_grant_is_deleted_and_reported() {
	let (fixture, row) = connected(FakeAuthorization::default()).await;
	fixture.store.1.lock().unwrap().read = Some((row.pinned_version.unwrap(), false));
	connect(&fixture, Some("oaiapp_1"), None).await.unwrap();
	assert_eq!(fixture.store.plaintexts().len(), 2);
	let revision = only_row(&fixture).await.revision;
	assert!(!disconnect(&fixture, revision).await.unwrap());
	assert_eq!(revoked(&fixture), vec!["refresh-1"]);
	assert_eq!(fixture.store.resources(), 0);
}

/// What a refresh could not clean up is superseded, so the next reconnection
/// removes it and a disconnect still confirms the whole grant.
#[tokio::test]
async fn a_reconnection_cleans_up_after_an_earlier_refresh() {
	let (fixture, pin) = expiring(FakeAuthorization::default()).await;
	fixture.store.1.lock().unwrap().destroy = true;
	assert_eq!(bearer(&fixture, &pin).await.unwrap(), "access-r1");
	// The first pair, the intent and the rotated pair.
	assert_eq!(fixture.store.plaintexts().len(), 3);
	fixture.store.1.lock().unwrap().destroy = false;
	connect(&fixture, Some("oaiapp_1"), None).await.unwrap();
	assert_eq!(fixture.store.plaintexts().len(), 1);
	let revision = only_row(&fixture).await.revision;
	assert!(disconnect(&fixture, revision).await.unwrap());
}

/// A reconnection keeps the record that an earlier refresh may have left an
/// unknown grant behind, even if its intent is gone from the Store.
#[tokio::test]
async fn a_reconnection_records_a_refresh_without_a_trace() {
	let (fixture, row) = connected(FakeAuthorization::default()).await;
	fixture.repo.0.lock().await.claims.insert(
		row.id,
		RefreshClaimState::Uncertain {
			generation: 7,
			base_revision: row.revision,
			intent_version: Some(format!("{}/versions/9", row.secret_resource)),
		},
	);
	assert_eq!(
		connect(&fixture, Some("oaiapp_1"), None).await.unwrap(),
		Outcome::Reconnected
	);
	let row = only_row(&fixture).await;
	assert_eq!(bearer(&fixture, &row.pin()).await.unwrap(), "access-1");
	assert!(!disconnect(&fixture, row.revision).await.unwrap());
}

/// The connection lapsed when this call read it, and changed before the call
/// could record that. The change wins and its tokens stay.
#[rstest::rstest]
#[case::reconnected(true)]
#[case::claimed(false)]
#[tokio::test]
async fn a_lapsed_connection_is_checked_again_before_its_tokens_go(#[case] reconnected: bool) {
	let (fixture, row) = connected(FakeAuthorization::default()).await;
	set_row(&fixture, |row| row.refresh_expires_at = Utc::now() + PAST).await;
	let other = other_worker(&fixture);
	let held = row.clone();
	{
		let mut faults = fixture.store.1.lock().unwrap();
		// The reconnection leaves the lapsed pair for the call to trip over.
		faults.destroy = reconnected;
		faults.during_versions = Some(Box::pin(async move {
			if reconnected {
				connect(&other, Some("oaiapp_1"), None).await.unwrap();
			} else {
				leave(&other.repo, &held, Left::Claimed, AHEAD).await;
			}
		}));
	}
	let served = bearer(&fixture, &row.pin()).await;
	fixture.store.1.lock().unwrap().destroy = false;
	let after = only_row(&fixture).await;
	assert_eq!(after.state, State::Active);
	if reconnected {
		assert!(needs_reconnection(&served));
		assert_eq!(bearer(&fixture, &row.pin()).await.unwrap(), "access-1");
	} else {
		assert!(unavailable(&served));
		assert_eq!(after.revision, row.revision);
		assert_eq!(fixture.store.plaintexts().len(), 1);
	}
}

/// Reports about a connection that is not, or no longer, theirs to change.
#[tokio::test]
async fn reports_leave_another_or_an_ending_connection_alone() {
	let (fixture, row) = connected(FakeAuthorization::default()).await;
	crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.mark_unreadable(outside, &owner(), Uuid::from_u128(5), true, "recovery")
			.await
	})
	.await
	.unwrap();
	fixture.repo.0.lock().await.take_ending(row.clone());
	crate::OutsideTx::test_root(async |outside| {
		fixture
			.service
			.mark_ineligible(outside, &owner(), &row.pin())
			.await
	})
	.await
	.unwrap();
	let after = only_row(&fixture).await;
	assert_eq!((after.state, after.revision), (State::Active, row.revision));
	assert_eq!(fixture.store.plaintexts().len(), 1);
}

/// A resource that is already gone does not keep its connection alive.
#[tokio::test]
async fn a_disconnect_finishes_without_its_resource() {
	let (fixture, row) = connected(FakeAuthorization::default()).await;
	fixture.store.0.lock().unwrap().clear();
	fixture.store.1.lock().unwrap().reports_missing = true;
	assert!(!disconnect(&fixture, row.revision).await.unwrap());
	assert!(fixture.repo.0.lock().await.rows.is_empty());
}

/// A failed disconnect reports its own failure. If it cannot give its claim
/// back either, the lease does, and a retry finishes.
#[tokio::test]
async fn an_unreleased_disconnect_is_retried_after_its_lease() {
	let (fixture, row) = connected(FakeAuthorization::default()).await;
	fixture.store.1.lock().unwrap().delete = true;
	fixture.repo.0.lock().await.failing_releases = 1;
	assert!(unavailable(&disconnect(&fixture, row.revision).await));
	assert!(matches!(
		connect(&fixture, Some("oaiapp_1"), None).await,
		Err(Error::Conflict(_))
	));
	fixture.store.1.lock().unwrap().delete = false;
	fixture.repo.0.lock().await.expire_claims();
	assert!(!disconnect(&fixture, row.revision).await.unwrap());
	assert!(fixture.repo.0.lock().await.rows.is_empty());
	assert_eq!(fixture.store.resources(), 0);
}
