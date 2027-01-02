//! What a caller learns when an object is absent, differs or cannot be copied.
use super::*;

fn files(contents: &[&[u8]]) -> Arc<Files> {
	Arc::new(Files {
		bytes: contents
			.iter()
			.map(|content| (digest_of(content), content.to_vec()))
			.collect(),
		open: AtomicUsize::new(0),
		peak: AtomicUsize::new(0),
		opened: Mutex::new(Vec::new()),
	})
}
fn planned(content: &[u8], at: i64) -> PlannedUpload {
	PlannedUpload {
		digest: digest_of(content),
		size: content.len() as u64,
		generation: generation(at),
	}
}
fn is_integrity(error: &Error) -> bool {
	matches!(error, Error::Conflict(code) if code == "OBJECT_INTEGRITY")
}

#[tokio::test]
async fn verification_tells_an_absent_object_from_a_damaged_one() {
	let store = MemoryBlobStore::default();
	let digest = digest_of(b"abc");
	for (at, stored) in [(2, "abcd"), (3, "ab"), (4, "abd")] {
		store.corrupt_for_test(ONE, digest, generation(at), stored.into());
	}
	with_token(async |outside| {
		assert!(
			!store
				.verify_generation(outside, ONE, digest, generation(1), 3)
				.await
				.unwrap()
		);
		for at in 2..=4 {
			let error = store
				.verify_generation(outside, ONE, digest, generation(at), 3)
				.await
				.unwrap_err();
			assert!(is_integrity(&error), "{error}");
		}
	})
	.await;
}

#[tokio::test]
async fn uploads_one_at_a_time_report_in_the_order_of_the_plan() {
	let contents: [&[u8]; 3] = [b"first", b"second", b"third"];
	let plan = [
		planned(contents[2], 7),
		planned(contents[0], 8),
		planned(contents[1], 9),
	];
	let store = Arc::new(MemoryBlobStore::default());
	let files = files(&contents);
	let outcomes = with_token(async |outside| {
		upload_missing(
			store.clone(),
			outside,
			ONE,
			&plan,
			files.clone(),
			NonZeroUsize::MIN,
		)
		.await
		.unwrap()
	})
	.await;
	let expected = plan.map(|planned| UploadOutcome {
		digest: planned.digest,
		generation: planned.generation,
		put: PutResult::Inserted,
	});
	assert_eq!(outcomes, expected);
	assert_eq!(files.peak.load(Ordering::SeqCst), 1);
	for planned in plan {
		assert_eq!(store.generations(ONE, planned.digest), [planned.generation]);
	}
}

/// The caller gets the reason of the upload that failed, and nothing of the
/// plan after it is begun.
#[tokio::test]
async fn a_damaged_object_ends_concurrent_uploads() {
	let contents: [&[u8]; 3] = [b"first", b"second", b"third"];
	let plan = contents.map(|content| planned(content, 7));
	let store = Arc::new(MemoryBlobStore::default());
	store.corrupt_for_test(ONE, plan[1].digest, generation(7), b"damage".to_vec());
	let files = files(&contents);
	let error = with_token(async |outside| {
		upload_missing(
			store.clone(),
			outside,
			ONE,
			&plan,
			files.clone(),
			NonZeroUsize::new(2).unwrap(),
		)
		.await
		.unwrap_err()
	})
	.await;
	assert!(is_integrity(&error), "{error}");
	assert!(store.generations(ONE, plan[2].digest).is_empty());
}

#[tokio::test]
async fn a_copy_that_breaks_off_is_reported() {
	let store = MemoryBlobStore::default();
	let digest = digest_of(b"abc");
	let (mut sink, reader) = tokio::io::duplex(8);
	drop(reader);
	let error = with_token(async |outside| {
		let input: BlobReader = Box::pin(std::io::Cursor::new(b"abc"));
		store
			.put_generation(outside, ONE, digest, 3, generation(1), input)
			.await
			.unwrap();
		store
			.read_generation(outside, ONE, digest, generation(1), None, &mut sink)
			.await
			.unwrap_err()
	})
	.await;
	assert!(matches!(error, Error::Upstream(_)), "{error}");
}
