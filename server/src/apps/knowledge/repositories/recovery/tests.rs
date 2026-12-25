use super::*;
use rstest::rstest;
use std::sync::Arc;

/// Neither fault is a refusal of the caller: one is a stale request, the
/// other a damaged ledger (#2199).
#[rstest]
#[tokio::test]
async fn an_epoch_mismatch_is_not_reported_as_a_refusal() {
	// Arrange
	let directory = tempfile::tempdir().unwrap();
	let recovery = FileRecovery::new(directory.path().to_owned(), "aidash://home".into()).unwrap();
	recovery.initialize().await.unwrap();

	// Act
	let stale = recovery.gate(true, uuid::Uuid::new_v4());
	atomic_write(&directory.path().join("epoch.cbor"), &uuid::Uuid::new_v4()).unwrap();
	let damaged = recovery.load();

	// Assert
	assert!(matches!(stale, Err(Error::Conflict(_))));
	assert!(matches!(damaged, Err(Error::Internal(_))));
}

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

/// Neither fault is a refusal of the caller: one is a stale request, the
/// other a damaged ledger (#2199).
#[tokio::test]
async fn an_epoch_mismatch_is_not_reported_as_a_refusal() {
	// Arrange
	let directory = tempfile::tempdir().unwrap();
	let recovery = FileRecovery::new(directory.path().to_owned(), "aidash://home".into()).unwrap();
	recovery.initialize().await.unwrap();

	// Act
	let stale = recovery.gate(true, uuid::Uuid::new_v4());
	atomic_write(&directory.path().join("epoch.cbor"), &uuid::Uuid::new_v4()).unwrap();
	let damaged = recovery.load();

	// Assert
	assert!(matches!(stale, Err(Error::Conflict(_))));
	assert!(matches!(damaged, Err(Error::Internal(_))));
}
