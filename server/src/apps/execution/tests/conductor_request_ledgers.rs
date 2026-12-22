//! ADR 0240 §7: which Cards the 30-second sweep visits.
use super::{ConductorRequestLedgerRow, owes_delivery};
use crate::apps::execution::tests::native_database::{DatabaseFixture, database};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::conductor_request::{
	ConductorRequestId, ConductorRequestKind, ConductorRequestLedger, ConductorSeat, JournalLink,
	LedgerCommand, OpenRequest, Reply, RequestOrigin, RequestStage,
};
use rstest::rstest;
use uuid::Uuid;

const RUN: Uuid = Uuid::from_u128(0x9a);

/// A Card whose Conductor was asked one question and saw it.
fn asked(card: Uuid) -> (ConductorRequestLedger, ConductorRequestId) {
	let mut ledger = ConductorRequestLedger::new(
		card,
		ConductorSeat::Accepting {
			run: Uuid::from_u128(0xc0),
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
				run: RUN,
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

fn answered(card: Uuid) -> (ConductorRequestLedger, ConductorRequestId) {
	let (mut ledger, request) = asked(card);
	ledger
		.apply(LedgerCommand::Reply {
			request,
			reply: Reply::Answer("Page 2.".into()),
		})
		.unwrap();
	(ledger, request)
}

#[test]
fn an_unread_reply_is_still_owed_until_its_reader_reads_it() {
	let card = Uuid::from_u128(1);
	let (mut ledger, request) = answered(card);
	let delivered = ledger
		.requests()
		.any(|entry| matches!(entry.stage(), RequestStage::Delivered { .. }));
	assert!(delivered, "{ledger:?}");
	assert!(owes_delivery(&ledger));
	ledger
		.apply(LedgerCommand::ReplyObserved {
			request,
			run: RUN,
			input: request.resolution_input(RUN),
		})
		.unwrap();
	assert!(!owes_delivery(&ledger), "{ledger:?}");
}

#[rstest]
#[tokio::test]
async fn a_pass_reaches_the_cards_behind_unchanged_ones(#[future] database: DatabaseFixture) {
	let database = database.await;
	database.tenant("acme").await;
	let store = crate::store::Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://ledger-sweep").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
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
			answered(card)
		} else {
			asked(card)
		};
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
