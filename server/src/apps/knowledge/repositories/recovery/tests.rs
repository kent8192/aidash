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
	recovery.require_serving().await.unwrap();
	let epoch = recovery.epoch().await.unwrap();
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
		tokio::time::timeout(std::time::Duration::from_secs(3), reader.require_serving())
			.await
			.expect("a serving check waited for the ledger"),
	);
	drop(guard);

	// A fresh process must see the gate that a restore closed.
	recovery.gate(true, epoch).unwrap();
	let restarted = open();
	closed(restarted.require_serving().await);
	assert!(restarted.gate(false, uuid::Uuid::new_v4()).is_err());
	closed(restarted.require_serving().await);
	restarted.gate(false, epoch).unwrap();
	restarted.require_serving().await.unwrap();
	assert_eq!(restarted.epoch().await.unwrap(), epoch);
}

#[tokio::test]
async fn object_storage_recovery_has_zero_cross_pod_stale_window_and_step_memoization() {
	use super::object_store::{ObjectStorageRecovery, with_step_memo};
	let backend = Arc::new(aidash_integrations::recovery::ObjectStoreRecoveryObjects::in_memory());
	let pod_a =
		ObjectStorageRecovery::new("aidash://stateless-home".into(), backend.clone()).unwrap();
	let pod_b =
		ObjectStorageRecovery::new("aidash://stateless-home".into(), backend.clone()).unwrap();

	// Closed before initialization.
	assert!(pod_a.require_serving().await.is_err());
	pod_a.initialize().await.unwrap();
	assert!(matches!(pod_b.initialize().await, Err(Error::Conflict(_))));

	let epoch = pod_a.epoch().await.unwrap();
	assert_eq!(pod_b.epoch().await.unwrap(), epoch);
	pod_b.require_serving().await.unwrap();

	// Pod A withdraws a source; Pod B observes it immediately on its very next operation.
	let source_one = uuid::Uuid::new_v4();
	let source_two = uuid::Uuid::new_v4();
	let sources = BTreeSet::from([source_one, source_two]);
	assert_eq!(
		pod_b
			.withdrawals(&sources)
			.await
			.unwrap()
			.get(&source_one)
			.unwrap(),
		&Vec::<SourceRevocationKind>::new()
	);
	pod_a
		.withdraw(source_one, &[], &SourceRevocationKind::Deletion)
		.await
		.unwrap();
	assert_eq!(
		pod_b
			.withdrawals(&sources)
			.await
			.unwrap()
			.get(&source_one)
			.unwrap(),
		&vec![SourceRevocationKind::Deletion]
	);

	// Step-scoped memoization reuses the snapshot within a single step while another Pod writes,
	// and a new step refreshes immediately.
	with_step_memo(async {
		assert_eq!(
			pod_b
				.withdrawals(&sources)
				.await
				.unwrap()
				.get(&source_two)
				.unwrap(),
			&Vec::<SourceRevocationKind>::new()
		);
		// Run Pod A's withdrawal on a separate task so it does not clear Pod B's task-local step memo.
		let writer = pod_a.clone();
		tokio::spawn(async move {
			writer
				.withdraw(source_two, &[], &SourceRevocationKind::Erasure)
				.await
				.unwrap();
		})
		.await
		.unwrap();
		// Same step reuses memoized generation snapshot.
		assert_eq!(
			pod_b
				.withdrawals(&sources)
				.await
				.unwrap()
				.get(&source_two)
				.unwrap(),
			&Vec::<SourceRevocationKind>::new()
		);
	})
	.await;
	// Next step sees the new generation immediately with zero stale-cache window across steps.
	with_step_memo(async {
		assert_eq!(
			pod_b
				.withdrawals(&sources)
				.await
				.unwrap()
				.get(&source_two)
				.unwrap(),
			&vec![SourceRevocationKind::Erasure]
		);
	})
	.await;

	// Restore gate closes Pod B immediately on the next check.
	pod_a.gate(true, epoch).await.unwrap();
	assert!(matches!(
		pod_b.require_serving().await,
		Err(aidash_application::Error::MemoryClosed)
	));
	pod_a.gate(false, epoch).await.unwrap();
	pod_b.require_serving().await.unwrap();
}

#[derive(Clone, Default)]
struct CapturedLogs(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLogs {
	fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
		self.0.lock().unwrap().extend_from_slice(buf);
		Ok(buf.len())
	}

	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}

impl CapturedLogs {
	fn count(&self, needle: &str) -> usize {
		let bytes = self.0.lock().unwrap();
		String::from_utf8_lossy(&bytes).matches(needle).count()
	}

	fn clear(&self) {
		self.0.lock().unwrap().clear();
	}
}

#[tokio::test(flavor = "current_thread")]
async fn object_storage_recovery_verify_emits_closed_only_on_failure_not_restore() {
	use super::object_store::ObjectStorageRecovery;
	use aidash_application::ports::memory::objects::RecoveryObjects;

	let logs = CapturedLogs::default();
	let writer = logs.clone();
	let subscriber = tracing_subscriber::fmt()
		.with_ansi(false)
		.with_writer(move || writer.clone())
		.finish();
	let _guard = tracing::subscriber::set_default(subscriber);

	let backend = Arc::new(aidash_integrations::recovery::ObjectStoreRecoveryObjects::in_memory());
	let recovery =
		ObjectStorageRecovery::new("aidash://verify-events".into(), backend.clone()).unwrap();

	// Missing ledger: verify() emits memory_recovery_closed (verification_failed) once.
	assert!(recovery.verify().await.is_err());
	assert_eq!(logs.count("memory_recovery_closed"), 1);
	assert_eq!(logs.count("verification_failed"), 1);

	// Initialize and verify a healthy ledger emits nothing.
	logs.clear();
	recovery.initialize().await.unwrap();
	let epoch = recovery.epoch().await.unwrap();
	recovery.verify().await.unwrap();
	assert_eq!(logs.count("memory_recovery_closed"), 0);

	// Planned restore: require_serving and withdrawals return MemoryClosed silently.
	recovery.gate(true, epoch).await.unwrap();
	assert!(matches!(
		recovery.require_serving().await,
		Err(aidash_application::Error::MemoryClosed)
	));
	assert!(matches!(
		recovery.withdrawals(&BTreeSet::new()).await,
		Err(aidash_application::Error::MemoryClosed)
	));
	assert_eq!(logs.count("memory_recovery_closed"), 0);
	recovery.gate(false, epoch).await.unwrap();

	// Corrupt ledger: verify() emits memory_recovery_closed (verification_failed) once.
	logs.clear();
	let current = backend
		.get(&recovery.ledger_key(), None)
		.await
		.unwrap()
		.unwrap();
	backend
		.put_if_generation(
			&recovery.ledger_key(),
			Some(&current.generation),
			b"not-valid-cbor",
		)
		.await
		.unwrap();
	assert!(recovery.verify().await.is_err());
	assert_eq!(logs.count("memory_recovery_closed"), 1);
	assert_eq!(logs.count("verification_failed"), 1);
}
