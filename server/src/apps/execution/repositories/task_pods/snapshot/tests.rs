//! The blocking archive engine: one spool per archive, positioned range reads,
//! hardlink dedup and budget ownership across cancellation (ADR 0255 section 4).
use super::budget::{ArchiveBudget, BudgetLease, GrowthTurn, SemaphoreBudget};
use super::offload::{offload, probe};
use super::{Entry, SpoolPermit, VerifiedSpool, restore_bytes};
use crate::Error;
use aidash_domain::capabilities::Digest;
use sha2::{Digest as _, Sha256};
use std::{sync::Arc, time::Duration};
use tokio::io::AsyncReadExt as _;

fn budget(spool_bytes: u64, blocking_ops: usize) -> Arc<SemaphoreBudget> {
	budget_waiting(spool_bytes, blocking_ops, Duration::from_millis(50))
}

fn budget_waiting(spool_bytes: u64, blocking_ops: usize, wait: Duration) -> Arc<SemaphoreBudget> {
	Arc::new(SemaphoreBudget::new(spool_bytes, blocking_ops, wait))
}

fn sha(bytes: &[u8]) -> Digest {
	Digest::from_bytes(Sha256::digest(bytes).into())
}

/// Append one ustar member as the Runner writes it.
pub(in super::super) fn member(
	out: &mut Vec<u8>,
	path: &str,
	typeflag: u8,
	data: &[u8],
	link: &str,
) {
	let mut header = [0u8; 512];
	header[..path.len()].copy_from_slice(path.as_bytes());
	header[100..108].copy_from_slice(b"0000644\0");
	header[108..116].copy_from_slice(b"0000000\0");
	header[116..124].copy_from_slice(b"0000000\0");
	header[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
	header[136..148].copy_from_slice(b"00000000000\0");
	header[156] = typeflag;
	header[157..157 + link.len()].copy_from_slice(link.as_bytes());
	header[257..263].copy_from_slice(b"ustar\0");
	header[263..265].copy_from_slice(b"00");
	header[329..337].copy_from_slice(b"0000000\0");
	header[337..345].copy_from_slice(b"0000000\0");
	header[148..156].fill(b' ');
	let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
	header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
	out.extend_from_slice(&header);
	out.extend_from_slice(data);
	out.resize(out.len().next_multiple_of(512), 0);
}

/// End an archive.
pub(in super::super) fn finish(mut out: Vec<u8>) -> Vec<u8> {
	out.resize(out.len() + 1024, 0);
	out
}

/// A file, a hardlink to it, a directory and a whiteout.
fn linked_archive() -> Vec<u8> {
	let mut out = Vec::new();
	member(&mut out, "work/a.txt", b'0', b"alpha", "");
	member(&mut out, "work/link", b'1', b"", "work/a.txt");
	member(&mut out, "work/dir/", b'5', b"", "");
	member(&mut out, "work/gone", b'3', b"", "");
	member(&mut out, "work/b.txt", b'0', b"bravo!", "");
	finish(out)
}

async fn spooled(budget: &Arc<SemaphoreBudget>, bytes: &[u8]) -> crate::Result<VerifiedSpool> {
	VerifiedSpool::fill(budget.clone(), bytes, Some(sha(bytes))).await
}

#[tokio::test]
async fn one_spool_parses_members_and_shares_hardlinked_ranges() {
	// Arrange
	let budget = budget(1 << 20, 2);
	let archive = linked_archive();
	// Act
	let spool = spooled(&budget, &archive).await.unwrap();
	let members = spool.members().await.unwrap();
	// Assert
	assert_eq!(spool.len(), archive.len() as u64);
	let file = Entry::File {
		offset: 512,
		size: 5,
	};
	assert_eq!(members["work/a.txt"].entry, file);
	assert_eq!(members["work/link"].entry, file);
	assert_eq!(members["work/link"].metadata["hardlink"], "work/a.txt");
	assert_eq!(members["work/dir"].entry, Entry::Directory);
	assert_eq!(members["work/gone"].entry, Entry::Deleted);
	assert_eq!(members.len(), 5);
}

#[tokio::test]
async fn hardlinked_ranges_hash_once_and_restore_once() {
	let budget = budget(1 << 20, 2);
	let spool = spooled(&budget, &linked_archive()).await.unwrap();
	let members = spool.members().await.unwrap();
	let ranges = members.values().filter_map(|m| match m.entry {
		Entry::File { offset, size } => Some((offset, size)),
		_ => None,
	});
	let digests = spool.digests(ranges).await.unwrap();
	// Three file members name two distinct ranges.
	assert_eq!(digests.len(), 2);
	assert_eq!(digests[&(512, 5)], sha(b"alpha"));
	assert_eq!(spool.digest(512, 5).await.unwrap(), sha(b"alpha"));
	let Entry::File { offset, size } = members["work/b.txt"].entry else {
		panic!("b.txt is a file");
	};
	assert_eq!(digests[&(offset, size)], sha(b"bravo!"));
	// The hardlink's bytes are written once by a restore.
	assert_eq!(restore_bytes(&members).unwrap(), 5 + 6);
	let (sized, restored) = spool.members_with_restore_bytes().await.unwrap();
	assert_eq!((sized.len(), restored), (members.len(), 5 + 6));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_range_readers_never_share_a_cursor() {
	// Arrange: members larger than one read chunk, read at the same time.
	let contents: Vec<Vec<u8>> = (0..3u8)
		.map(|seed| {
			(0..(5 << 19) + usize::from(seed) * 7)
				.map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
				.collect()
		})
		.collect();
	let mut out = Vec::new();
	for (i, data) in contents.iter().enumerate() {
		member(&mut out, &format!("work/f{i}"), b'0', data, "");
	}
	let archive = finish(out);
	let budget = budget(16 << 20, 2);
	let spool = spooled(&budget, &archive).await.unwrap();
	let members = spool.members().await.unwrap();
	let range = |i: usize| match members[&format!("work/f{i}")].entry {
		Entry::File { offset, size } => (offset, size),
		_ => panic!("f{i} is a file"),
	};
	// Act
	let read = |i: usize| {
		let (offset, size) = range(i);
		let mut reader = spool.reader(offset, size).unwrap();
		async move {
			let mut bytes = Vec::new();
			reader.read_to_end(&mut bytes).await.unwrap();
			bytes
		}
	};
	let (first, second, third, whole) = tokio::join!(read(0), read(1), read(2), async {
		let (offset, size) = range(1);
		spool.read(offset, size).await.unwrap()
	});
	// Assert
	assert_eq!(first, contents[0]);
	assert_eq!(second, contents[1]);
	assert_eq!(third, contents[2]);
	assert_eq!(whole, contents[1]);
	assert!(matches!(
		spool.reader(spool.len() - 1, 2),
		Err(Error::Invalid(_))
	));
}

#[tokio::test]
async fn a_tampered_archive_is_a_conflict() {
	let budget = budget(1 << 20, 1);
	let archive = linked_archive();
	let error = VerifiedSpool::fill(budget.clone(), &archive[..], Some(sha(b"other")))
		.await
		.err()
		.unwrap();
	assert!(matches!(error, Error::Conflict(_)), "{error}");
	assert_eq!(budget.reserved_bytes(), 0);
}

#[tokio::test]
async fn an_archive_larger_than_the_budget_is_refused_at_once() {
	let archive = linked_archive();
	let budget = budget(archive.len() as u64 - 1, 1);
	let error = spooled(&budget, &archive).await.err().unwrap();
	assert!(
		matches!(&error, Error::Unavailable(message) if message.contains("exceeds")),
		"{error}"
	);
	assert_eq!(budget.reserved_bytes(), 0);
}

#[tokio::test]
async fn a_full_budget_is_retryable_once_another_spool_ends() {
	// Arrange: the first spool holds most of the budget.
	let archive = linked_archive();
	let budget = budget(archive.len() as u64 + 512, 1);
	let held = spooled(&budget, &archive).await.unwrap();
	assert_eq!(budget.reserved_bytes(), archive.len() as u64);
	// Act + Assert: a second spool cannot fit and says so as retryable.
	let error = spooled(&budget, &archive).await.err().unwrap();
	assert!(
		matches!(&error, Error::Unavailable(message) if message.contains("exhausted")),
		"{error}"
	);
	drop(held);
	assert_eq!(budget.reserved_bytes(), 0);
	spooled(&budget, &archive).await.unwrap();
}

/// Two archives of unknown length that fit alone but not together: each
/// yields while it writes, so without turns each would hold a part and wait
/// for the other's until both time out.
#[tokio::test]
async fn archives_of_unknown_length_take_turns_instead_of_waiting_on_each_other() {
	// Arrange
	let budget = budget_waiting(4 << 20, 2, Duration::from_secs(5));
	let archive = vec![7u8; 3 << 20];
	let fill = || async {
		let spool = VerifiedSpool::fill(budget.clone(), &archive[..], Some(sha(&archive)))
			.await
			.unwrap();
		assert_eq!(budget.reserved_bytes(), archive.len() as u64);
		spool.len()
	};
	// Act: a wait that reaches the budget's 5 s limit fails the fill.
	let done = tokio::join!(fill(), fill());
	// Assert
	assert_eq!(done, (3 << 20, 3 << 20));
	assert_eq!(budget.reserved_bytes(), 0);
}

/// A measured reservation that has to wait stands behind the growing spool
/// and never keeps the bytes that spool still needs.
#[tokio::test]
async fn a_measured_reservation_never_starves_a_growing_spool() {
	// Arrange: the growing spool holds its first byte range and its turn.
	let budget = budget_waiting(4 << 20, 1, Duration::from_secs(5));
	let turn = budget.growth_turn().await.unwrap();
	let first = budget.grow_spool(&turn, 1 << 20).await.unwrap();
	// Act: a whole-budget reservation waits while the spool grows.
	let (whole, second) = tokio::join!(budget.reserve_spool(4 << 20), async {
		tokio::task::yield_now().await;
		let second = budget.grow_spool(&turn, 2 << 20).await.unwrap();
		let held = budget.reserved_bytes();
		drop((first, second, turn));
		held
	});
	// Assert
	assert_eq!(second, 3 << 20);
	whole.unwrap();
	assert_eq!(budget.reserved_bytes(), 0);
}

/// A stream that never sends a byte still holds a file, so open spools are
/// bounded from before the file exists until its last owner drops it.
#[tokio::test]
async fn an_open_spool_counts_until_its_last_owner_drops_it() {
	// Arrange: one finished spool and one stalled reader fill the limit.
	let budget =
		Arc::new(SemaphoreBudget::new(1 << 20, 2, Duration::from_millis(50)).with_files(2));
	let held = spooled(&budget, &linked_archive()).await.unwrap();
	let (writer, stalled) = tokio::io::duplex(64);
	let waiting = tokio::spawn(VerifiedSpool::fill(budget.clone(), stalled, None));
	while budget.open_files() < 2 {
		tokio::time::sleep(Duration::from_millis(5)).await;
	}
	// Act + Assert: a third one is refused by name and is retryable.
	let error = SpoolPermit::reserve(budget.clone(), 1).await.err().unwrap();
	assert!(
		matches!(&error, Error::Unavailable(message) if message.contains("AIDASH_ARCHIVE_SPOOL_FILES")),
		"{error}"
	);
	// Act + Assert: a file ends with its spool, or with its cancelled reader.
	drop(held);
	assert_eq!(budget.open_files(), 1);
	waiting.abort();
	assert!(waiting.await.err().unwrap().is_cancelled());
	drop(writer);
	tokio::time::timeout(Duration::from_secs(5), async {
		while budget.open_files() != 0 {
			tokio::time::sleep(Duration::from_millis(5)).await;
		}
	})
	.await
	.expect("the files close with their owners");
}

/// A Runner that answers and then stops sending gives the only growth turn
/// back, so the next archive of unknown length is spooled. One that sends a
/// byte now and then is no better.
#[rstest::rstest]
#[case::silent(false)]
#[case::trickling(true)]
#[tokio::test]
async fn a_stalled_stream_gives_the_growth_turn_back(#[case] trickling: bool) {
	// Arrange
	let budget = Arc::new(
		SemaphoreBudget::new(8 << 20, 2, Duration::from_secs(20))
			.stalling_after(Duration::from_millis(200)),
	);
	let (mut writer, stalled) = tokio::io::duplex(64);
	let sender = tokio::spawn(async move {
		use tokio::io::AsyncWriteExt as _;
		while trickling && writer.write_all(b"x").await.is_ok() {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
		// Keep the connection open: the reader sees no end.
		tokio::time::sleep(Duration::from_secs(60)).await;
		drop(writer);
	});
	let first = tokio::spawn(VerifiedSpool::fill(budget.clone(), stalled, None));
	while budget.open_files() == 0 {
		tokio::time::sleep(Duration::from_millis(5)).await;
	}
	// Act: another archive waits for its turn behind the stalled one.
	let archive = linked_archive();
	let second = tokio::time::timeout(Duration::from_secs(10), spooled(&budget, &archive))
		.await
		.expect("the stalled stream must not keep the turn");
	// Assert
	assert_eq!(second.unwrap().len(), archive.len() as u64);
	let error = first.await.unwrap().err().unwrap();
	assert!(
		matches!(&error, Error::Unavailable(message) if message.contains("stalled")),
		"{error}"
	);
	assert_eq!((budget.open_files(), budget.reserved_bytes()), (0, 0));
	sender.abort();
}

/// A stored archive that stops delivering is a storage failure, which spends an
/// attempt of its materialization. A Runner's stream that does the same is not.
#[rstest::rstest]
#[case::stored(true)]
#[case::from_a_runner(false)]
#[tokio::test]
async fn a_stalled_stored_archive_is_a_timed_out_read(#[case] stored: bool) {
	let budget = Arc::new(
		SemaphoreBudget::new(8 << 20, 2, Duration::from_secs(20))
			.stalling_after(Duration::from_millis(50)),
	);
	// The connection stays open: the reader sees no end.
	let (_writer, stalled) = tokio::io::duplex(64);
	let filled = if stored {
		let permit = SpoolPermit::reserve(budget.clone(), 1024).await.unwrap();
		VerifiedSpool::fill_reserved(permit, stalled, None).await
	} else {
		VerifiedSpool::fill(budget.clone(), stalled, None).await
	};
	let error = filled.err().unwrap();
	if stored {
		assert!(
			matches!(&error, Error::Io(error) if error.kind() == std::io::ErrorKind::TimedOut),
			"{error}"
		);
	} else {
		assert!(matches!(&error, Error::Unavailable(_)), "{error}");
	}
	assert_eq!((budget.open_files(), budget.reserved_bytes()), (0, 0));
}

/// Holds the blocking closure that creates a spool file, where it asks for the
/// directory.
struct GatedDir {
	inner: Arc<SemaphoreBudget>,
	entered: std::sync::mpsc::Sender<()>,
	proceed: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

#[async_trait::async_trait]
impl ArchiveBudget for GatedDir {
	fn spool_dir(&self) -> Option<&std::path::Path> {
		self.entered.send(()).unwrap();
		self.proceed.lock().unwrap().recv().unwrap();
		None
	}
	fn spool_capacity(&self) -> u64 {
		self.inner.spool_capacity()
	}
	async fn spool_file(&self) -> crate::Result<BudgetLease> {
		self.inner.spool_file().await
	}
	async fn reserve_spool(&self, bytes: u64) -> crate::Result<BudgetLease> {
		self.inner.reserve_spool(bytes).await
	}
	async fn growth_turn(&self) -> crate::Result<GrowthTurn> {
		self.inner.growth_turn().await
	}
	async fn grow_spool(&self, turn: &GrowthTurn, bytes: u64) -> crate::Result<BudgetLease> {
		self.inner.grow_spool(turn, bytes).await
	}
	fn stream_stall(&self) -> Duration {
		self.inner.stream_stall()
	}
	async fn blocking_slot(&self) -> crate::Result<BudgetLease> {
		self.inner.blocking_slot().await
	}
}

/// A caller that goes away while its spool file is being created leaves the
/// file's count and its bytes with the blocking work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_being_created_counts_after_its_caller_is_gone() {
	// Arrange: one file at a time, and a creation that has started.
	let inner = Arc::new(SemaphoreBudget::new(1 << 20, 2, Duration::from_millis(50)).with_files(1));
	let (entered, creating) = std::sync::mpsc::channel();
	let (proceed, gate) = std::sync::mpsc::channel();
	let gated = Arc::new(GatedDir {
		inner: inner.clone(),
		entered,
		proceed: std::sync::Mutex::new(gate),
	});
	let permit = SpoolPermit::reserve(gated, 1024).await.unwrap();
	let caller = tokio::spawn(VerifiedSpool::fill_reserved(
		permit,
		tokio::io::empty(),
		None,
	));
	tokio::task::spawn_blocking(move || creating.recv().unwrap())
		.await
		.unwrap();
	// Act
	caller.abort();
	assert!(caller.await.err().unwrap().is_cancelled());
	// Assert: neither the count nor the bytes are free while it runs.
	assert_eq!((inner.open_files(), inner.reserved_bytes()), (1, 1024));
	let error = SpoolPermit::reserve(inner.clone(), 1).await.err().unwrap();
	assert!(matches!(error, Error::Unavailable(_)), "{error}");
	proceed.send(()).unwrap();
	tokio::time::timeout(Duration::from_secs(5), async {
		while inner.open_files() != 0 || inner.reserved_bytes() != 0 {
			tokio::time::sleep(Duration::from_millis(5)).await;
		}
	})
	.await
	.expect("the budget returns once the file was created and dropped");
}

#[tokio::test]
async fn a_missing_spool_directory_fails_the_start_probe() {
	let root = tempfile::tempdir().unwrap();
	let at = |dir: std::path::PathBuf| {
		Arc::new(SemaphoreBudget::new(1 << 20, 1, Duration::from_millis(50)).in_dir(Some(dir)))
	};
	probe(at(root.path().into())).await.unwrap();
	let error = probe(at(root.path().join("absent"))).await.unwrap_err();
	assert!(matches!(error, Error::Io(_)), "{error}");
}

#[tokio::test]
async fn reservations_wider_than_one_semaphore_acquisition_hold_exact_bytes() {
	// Arrange: a budget wider than u32::MAX permits; permits are counts, so
	// nothing of this size is allocated.
	let gib = 1u64 << 30;
	let budget = budget(6 * gib, 1);
	let small = budget.reserve_spool(gib).await.unwrap();
	// Act + Assert: a reservation that does not fit times out as retryable and
	// returns the chunks it had already taken.
	let error = budget.reserve_spool(5 * gib + 1).await.err().unwrap();
	assert!(
		matches!(&error, Error::Unavailable(message) if message.contains("exhausted")),
		"{error}"
	);
	assert_eq!(budget.reserved_bytes(), gib);
	// Act + Assert: one that fits holds exactly its bytes until dropped.
	let large = budget.reserve_spool(5 * gib).await.unwrap();
	assert_eq!(budget.reserved_bytes(), 6 * gib);
	drop((small, large));
	assert_eq!(budget.reserved_bytes(), 0);
	let whole = budget.reserve_spool(6 * gib).await.unwrap();
	assert_eq!(budget.reserved_bytes(), 6 * gib);
	drop(whole);
	// Act + Assert: more than the whole budget is refused at once.
	let error = budget.reserve_spool(6 * gib + 1).await.err().unwrap();
	assert!(
		matches!(&error, Error::Unavailable(message) if message.contains("more than")),
		"{error}"
	);
	assert_eq!(budget.reserved_bytes(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_caller_leaves_the_budget_with_the_running_blocking_work() {
	// Arrange: a spool and a blocking operation that holds it.
	let budget = budget(1 << 20, 1);
	let spool = spooled(&budget, &linked_archive()).await.unwrap();
	let reserved = budget.reserved_bytes();
	assert!(reserved > 0);
	let (started, running) = std::sync::mpsc::channel();
	let (release, released) = std::sync::mpsc::channel::<()>();
	let kept = spool.clone();
	let caller = tokio::spawn(offload(budget.clone(), move || {
		let _kept = kept;
		started.send(()).unwrap();
		released.recv().unwrap();
		Ok(())
	}));
	tokio::task::spawn_blocking(move || running.recv().unwrap())
		.await
		.unwrap();
	// Act: the caller goes away and drops its own spool handle.
	caller.abort();
	assert!(caller.await.unwrap_err().is_cancelled());
	drop(spool);
	// Assert: the running closure still owns the slot, the reservation and
	// the file until it exits.
	assert_eq!(budget.busy_slots(), 1);
	assert_eq!(budget.reserved_bytes(), reserved);
	release.send(()).unwrap();
	tokio::time::timeout(Duration::from_secs(5), async {
		while budget.busy_slots() != 0 || budget.reserved_bytes() != 0 {
			tokio::time::sleep(Duration::from_millis(5)).await;
		}
	})
	.await
	.expect("the budget returns once the blocking work exits");
}
