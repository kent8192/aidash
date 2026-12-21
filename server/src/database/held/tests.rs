use super::*;
use rstest::rstest;

#[rstest]
#[tokio::test]
async fn a_flow_holds_a_transaction_until_it_ends() {
	// A test body is not a Tokio task; production work runs in one.
	let (before, during, after) = tokio::spawn(async {
		// Arrange
		let before = held_now();

		// Act
		let held = Held::open();
		let during = held_now();
		drop(held);
		(before, during, held_now())
	})
	.await
	.unwrap();

	// Assert
	assert!(!before && during && !after);
}

#[rstest]
#[tokio::test]
async fn joined_flows_do_not_share_their_transactions() {
	// Arrange
	let (opened, released) = (tokio::sync::Notify::new(), tokio::sync::Notify::new());

	// Act: one flow holds a transaction while the other looks.
	let ((), other_saw) = tokio::join!(
		flow(async {
			let held = Held::open();
			opened.notify_one();
			released.notified().await;
			drop(held);
		}),
		flow(async {
			opened.notified().await;
			let seen = held_now();
			released.notify_one();
			seen
		}),
	);

	// Assert
	assert!(!other_saw);
}

/// A Tool call joined in a step runs while the step may still hold its own
/// transaction. The step waits for the call before it can end it, so the
/// call holds it too (#1847).
#[rstest]
#[tokio::test]
async fn a_flow_sees_the_transactions_of_the_flow_it_runs_inside() {
	let (inner, sibling_after) = tokio::spawn(async {
		// Arrange
		let held = Held::open();

		// Act
		let inner = flow(async { held_now() }).await;
		drop(held);
		let after = flow(async { held_now() }).await;
		(inner, after)
	})
	.await
	.unwrap();

	// Assert
	assert!(inner && !sibling_after);
}
