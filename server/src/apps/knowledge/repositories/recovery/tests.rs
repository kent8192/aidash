use super::*;
use rstest::rstest;
use std::sync::Arc;

#[tokio::test]
async fn a_busy_ledger_or_an_open_restore_closes_serving_without_waiting() {
	let dir = tempfile::tempdir().unwrap();
	let open =
		|| Arc::new(FileRecovery::new(dir.path().to_owned(), "aidash://ledger".into()).unwrap());
	let recovery = open();
	recovery.initialize().await.unwrap();
	recovery.require_serving().unwrap();
	let epoch = recovery.epoch().unwrap();
	let closed = |result| {
		assert!(matches!(
			result,
			Err(aidash_application::Error::MemoryClosed)
		))
	};

	// Another process holds the ledger. A reader must answer, not queue.
	let guard = OpenOptions::new()
		.read(true)
		.write(true)
		.open(dir.path().join("ledger.lock"))
		.unwrap();
	guard.try_lock().unwrap();
	let reader = recovery.clone();
	closed(
		tokio::time::timeout(
			std::time::Duration::from_secs(3),
			tokio::task::spawn_blocking(move || reader.require_serving()),
		)
		.await
		.expect("a serving check waited for the ledger")
		.unwrap(),
	);
	drop(guard);

	// A fresh process must see the gate that a restore closed.
	recovery.gate(true, epoch).unwrap();
	let restarted = open();
	closed(restarted.require_serving());
	assert!(restarted.gate(false, uuid::Uuid::new_v4()).is_err());
	closed(restarted.require_serving());
	restarted.gate(false, epoch).unwrap();
	restarted.require_serving().unwrap();
	assert_eq!(restarted.epoch().unwrap(), epoch);
}
