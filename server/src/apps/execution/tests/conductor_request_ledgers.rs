//! ADR 0240 §2 and §7: what a stored ledger proves, and which Cards the
//! 30-second sweep visits.
use super::{ConductorRequestLedgerRow, inbox_key, owes_delivery};
use crate::apps::execution::tests::native_database::{DatabaseFixture, database};
use crate::database::fixture::PoolFixture as _;
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::conductor_request::{
	ConductorRequestId, ConductorRequestKind, ConductorRequestLedger, ConductorSeat, JournalLink,
	LedgerCommand, OpenRequest, Reply, RequestOrigin, RequestStage,
};
use rstest::rstest;
use uuid::Uuid;

/// The Conductor and the Participant of a Card.
#[derive(Clone, Copy)]
struct Runs {
	conductor: Uuid,
	asker: Uuid,
}

const RUNS: Runs = Runs {
	conductor: Uuid::from_u128(0xc0),
	asker: Uuid::from_u128(0x9a),
};

/// A Card whose Conductor was asked one question and saw it.
fn asked(card: Uuid, runs: Runs) -> (ConductorRequestLedger, ConductorRequestId) {
	let mut ledger = ConductorRequestLedger::new(
		card,
		ConductorSeat::Accepting {
			run: runs.conductor,
		},
	);
	ledger
		.apply(LedgerCommand::Open(OpenRequest {
			admission_key: "ask".into(),
			kind: ConductorRequestKind::ConductorQuestion,
			origin: RequestOrigin::TeamMember {
				subnode: Uuid::from_u128(0x51),
				participant: "a".into(),
				task: Uuid::from_u128(0x7a),
				run: runs.asker,
			},
			proposal: None,
			text: "Which page is first?".into(),
			journal: Some(JournalLink {
				subnode: Uuid::from_u128(0x51),
				sequence: 1,
			}),
		}))
		.unwrap();
	(ledger, ConductorRequestId::mint(card, "ask"))
}

fn answered(card: Uuid, runs: Runs) -> (ConductorRequestLedger, ConductorRequestId) {
	let (mut ledger, request) = asked(card, runs);
	answer(&mut ledger, request);
	(ledger, request)
}

fn answer(ledger: &mut ConductorRequestLedger, request: ConductorRequestId) {
	ledger
		.apply(LedgerCommand::Reply {
			request,
			reply: Reply::Answer("Page 2.".into()),
		})
		.unwrap();
}

/// Put every input `ledger` claims beyond `before` into its Run's inbox.
async fn deliver(
	tx: &mut crate::database::native::Transaction,
	before: Option<&ConductorRequestLedger>,
	ledger: &ConductorRequestLedger,
) {
	for claim in ledger.claimed_inputs_since(before) {
		let (run, key) = inbox_key(claim);
		crate::database::native::query(&format!(
			"INSERT INTO run_inputs (run_id, tenant, sender, content, idempotency_key) \
			 VALUES ('{run}', 'acme', 'human', 'delivered', '{key}')"
		))
		.execute(&mut **tx)
		.await
		.unwrap();
	}
}

async fn ledger_store(database: &DatabaseFixture) -> (crate::store::Store, TenancyScope, Runs) {
	database.tenant("acme").await;
	let store = crate::store::Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://ledger-sweep").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let runs = Runs {
		conductor: crate::tenant_roots::egress_run(&store, "acme").await,
		asker: crate::tenant_roots::egress_run(&store, "acme").await,
	};
	(store, scope, runs)
}

#[test]
fn an_unread_reply_is_still_owed_until_its_reader_reads_it() {
	let card = Uuid::from_u128(1);
	let (mut ledger, request) = answered(card, RUNS);
	let delivered = ledger
		.requests()
		.any(|entry| matches!(entry.stage(), RequestStage::Delivered { .. }));
	assert!(delivered, "{ledger:?}");
	assert!(owes_delivery(&ledger));
	ledger
		.apply(LedgerCommand::ReplyObserved {
			request,
			run: RUNS.asker,
			input: request.resolution_input(RUNS.asker),
		})
		.unwrap();
	assert!(!owes_delivery(&ledger), "{ledger:?}");
}

/// A decision is stored only with the reply it says it delivered. Otherwise a
/// retry of the same reply finds it decided and never writes the input.
#[rstest]
#[tokio::test]
async fn a_decision_without_its_reply_is_not_stored(#[future] database: DatabaseFixture) {
	let database = database.await;
	let (store, scope, runs) = ledger_store(&database).await;
	let card = store
		.create_thread(&scope, "alice", "Card")
		.await
		.unwrap()
		.id;
	let (mut ledger, request) = asked(card, runs);
	let mut tx = store.pool.begin(&scope).await.unwrap();
	assert!(
		ConductorRequestLedgerRow::save(&mut *tx, &ledger, 1)
			.await
			.is_err(),
		"the Conductor's wake is missing"
	);
	deliver(&mut tx, None, &ledger).await;
	assert!(
		ConductorRequestLedgerRow::save(&mut *tx, &ledger, 1)
			.await
			.unwrap()
	);
	tx.commit().await.unwrap();

	let before = ledger.clone();
	answer(&mut ledger, request);
	// An input that was rolled back proves nothing to the next transaction.
	let mut tx = store.pool.begin(&scope).await.unwrap();
	deliver(&mut tx, Some(&before), &ledger).await;
	tx.rollback().await.unwrap();
	let mut tx = store.pool.begin(&scope).await.unwrap();
	assert!(matches!(
		ConductorRequestLedgerRow::save(&mut *tx, &ledger, 2).await,
		Err(crate::Error::Internal(_))
	));
	tx.rollback().await.unwrap();
	let mut tx = store.pool.begin(&scope).await.unwrap();
	let stored = ConductorRequestLedgerRow::load(&mut *tx, card)
		.await
		.unwrap()
		.unwrap();
	assert_eq!((&stored.ledger, stored.revision), (&before, 1));

	// With its input the same decision is stored.
	deliver(&mut tx, Some(&before), &ledger).await;
	assert!(
		ConductorRequestLedgerRow::save(&mut *tx, &ledger, 2)
			.await
			.unwrap()
	);
	tx.commit().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn a_pass_reaches_the_cards_behind_unchanged_ones(#[future] database: DatabaseFixture) {
	let database = database.await;
	let (store, scope, runs) = ledger_store(&database).await;
	let mut expected = Vec::new();
	for title in ["First", "Second", "Third"] {
		let card = store
			.create_thread(&scope, "alice", title)
			.await
			.unwrap()
			.id;
		let mut tx = store.pool.begin(&scope).await.unwrap();
		// The last Card only waits for its reply to be read.
		let (ledger, _) = if title == "Third" {
			answered(card, runs)
		} else {
			asked(card, runs)
		};
		deliver(&mut tx, None, &ledger).await;
		assert!(
			ConductorRequestLedgerRow::save(&mut *tx, &ledger, 1)
				.await
				.unwrap()
		);
		tx.commit().await.unwrap();
		expected.push(card);
	}
	expected.sort();

	let deployment = TenancyScope::Deployment(DeploymentScopeReason::GenerationReconcile);
	let mut visited = Vec::new();
	let mut after = None;
	loop {
		let mut tx = store.pool.begin(&deployment).await.unwrap();
		let page = ConductorRequestLedgerRow::outstanding(&mut *tx, after, 2)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		assert!(page.len() <= 2);
		let Some((last, ..)) = page.last() else {
			break;
		};
		after = Some(*last);
		visited.extend(page.into_iter().map(|(card, ..)| card));
	}
	assert_eq!(visited, expected);
}
