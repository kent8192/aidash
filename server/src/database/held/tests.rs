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
