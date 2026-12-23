//! The only door into the blocking archive engine (ADR 0255 section 4).
//!
//! `archive` and `spool` are synchronous. This module calls them solely from
//! closures it hands to [`offload`], which runs them on Tokio's blocking pool
//! under the process [`ArchiveBudget`]. A closure owns its blocking slot and
//! an `Arc` of the spool it touches, so a caller that stops waiting never
//! releases the slot, the spool's byte reservation or its file handle while
//! the blocking work still runs. `scripts/static_checks.py blocking-io`
//! keeps every `archive::` and `spool::` call inside such a closure.
use super::{
	Member, archive,
	budget::{ArchiveBudget, BudgetLease, GrowthTurn},
	spool,
};
use crate::{Error, Result};
use aidash_domain::capabilities::Digest;
use sha2::{Digest as _, Sha256};
use std::{
	collections::{BTreeMap, HashMap},
	future::Future,
	pin::Pin,
	sync::{Arc, Mutex, PoisonError},
	task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncReadExt as _, ReadBuf};

/// Bytes per spool write or range read.
const CHUNK: usize = 1 << 20;
/// Bytes hashed by one blocking operation before it yields its slot.
const HASH_BATCH: u64 = 256 << 20;

/// Run `work` on the blocking pool while holding one blocking slot. The
/// closure owns the slot and everything it captures until it returns, even
/// when the caller drops this future first.
pub(super) async fn offload<T: Send + 'static>(
	budget: Arc<dyn ArchiveBudget>,
	work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
	let slot = budget.blocking_slot().await?;
	match tokio::task::spawn_blocking(move || {
		let _slot = slot;
		work()
	})
	.await
	{
		Ok(result) => result,
		Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
		Err(error) => Err(Error::Internal(format!(
			"blocking archive operation stopped: {error}"
		))),
	}
}

/// One spool file and the spool bytes it holds. Shared through `Arc` by every
/// blocking operation on it, so both outlive a cancelled caller.
struct SpoolFile {
	file: std::fs::File,
	/// The process's count of open spool files.
	_open: BudgetLease,
	reservation: Mutex<Reservation>,
}

#[derive(Default)]
struct Reservation {
	bytes: u64,
	leases: Vec<BudgetLease>,
}

impl SpoolFile {
	/// Grow this spool's reservation by `bytes`, refusing at once when the
	/// archive alone would exceed the whole budget.
	async fn grow(&self, budget: &dyn ArchiveBudget, turn: &GrowthTurn, bytes: u64) -> Result<()> {
		let held = self
			.reservation
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.bytes;
		if held
			.checked_add(bytes)
			.is_none_or(|total| total > budget.spool_capacity())
		{
			return Err(Error::Unavailable(format!(
				"Task Layer archive exceeds the {} byte archive spool budget",
				budget.spool_capacity()
			)));
		}
		let lease = budget.grow_spool(turn, bytes).await?;
		let mut reservation = self
			.reservation
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		reservation.bytes += bytes;
		reservation.leases.push(lease);
		Ok(())
	}
}

/// An archive read once into one spool file. Clones share the file, its
/// budget reservation and the digests already computed for its ranges.
#[derive(Clone)]
pub(in super::super) struct VerifiedSpool {
	file: Arc<SpoolFile>,
	len: u64,
	budget: Arc<dyn ArchiveBudget>,
	digests: Arc<Mutex<HashMap<(u64, u64), Digest>>>,
}

/// Create one spool file and drop it, so a process whose spool directory is
/// missing or read-only fails when it starts, not at its first checkpoint.
pub(in super::super) async fn probe(budget: Arc<dyn ArchiveBudget>) -> Result<()> {
	let settings = budget.clone();
	offload(budget, move || {
		spool::create(settings.spool_dir()).map(drop)
	})
	.await
}

/// One spool file and all its bytes, reserved before the work that spools
/// them was claimed (ADR 0255 §3b): a worker never holds a claim while
/// waiting for budget.
pub(in super::super) struct SpoolPermit {
	bytes: u64,
	open: BudgetLease,
	lease: BudgetLease,
	budget: Arc<dyn ArchiveBudget>,
}

impl SpoolPermit {
	/// Reserve `bytes` of the process spool budget, waiting a bounded time.
	pub(in super::super) async fn reserve(
		budget: Arc<dyn ArchiveBudget>,
		bytes: u64,
	) -> Result<Self> {
		let open = budget.spool_file().await?;
		let lease = budget.reserve_spool(bytes).await?;
		Ok(Self {
			bytes,
			open,
			lease,
			budget,
		})
	}

	pub(in super::super) fn bytes(&self) -> u64 {
		self.bytes
	}
}

/// What a fill knows about the archive's length.
enum Length {
	/// The recorded length; its bytes are reserved.
	Recorded(u64),
	/// Unknown: bytes are reserved as they arrive.
	Growing(GrowthTurn),
}

impl Length {
	/// The error of a stream that delivered no chunk for `stall`. A recorded
	/// length is a stored archive's, so its storage failed and a retry counts
	/// (ADR 0255 §3b). The other streams come from a Runner, which may just be
	/// giving its resources back: that proves nothing about the archive.
	fn stalled(&self, stall: std::time::Duration) -> Error {
		let message = format!(
			"Task Layer archive stream stalled: it delivered less than {CHUNK} bytes in {stall:?}"
		);
		match self {
			Self::Recorded(_) => {
				Error::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, message))
			}
			Self::Growing(_) => Error::Unavailable(message),
		}
	}
}

impl VerifiedSpool {
	/// Spool `reader`, whose length is not known, to its end, checking its
	/// SHA-256 against `expected` when given. One process fills one such
	/// spool at a time.
	///
	/// The turn is taken once the reader exists. A Runner may need half an hour
	/// before it answers with its archive, and no other archive could be spooled
	/// meanwhile if the turn came first.
	pub(in super::super) async fn fill(
		budget: Arc<dyn ArchiveBudget>,
		reader: impl AsyncRead + Unpin,
		expected: Option<Digest>,
	) -> Result<Self> {
		let open = budget.spool_file().await?;
		let turn = budget.growth_turn().await?;
		let length = Length::Growing(turn);
		Self::fill_from(
			budget,
			open,
			Reservation::default(),
			length,
			reader,
			expected,
		)
		.await
	}

	/// [`VerifiedSpool::fill`] into the bytes `permit` reserved. An archive
	/// longer than the permit is refused: its recorded size was wrong.
	pub(in super::super) async fn fill_reserved(
		permit: SpoolPermit,
		reader: impl AsyncRead + Unpin,
		expected: Option<Digest>,
	) -> Result<Self> {
		let length = Length::Recorded(permit.bytes);
		let reservation = Reservation {
			bytes: permit.bytes,
			leases: vec![permit.lease],
		};
		let (budget, open) = (permit.budget, permit.open);
		Self::fill_from(budget, open, reservation, length, reader, expected).await
	}

	async fn fill_from(
		budget: Arc<dyn ArchiveBudget>,
		open: BudgetLease,
		reservation: Reservation,
		length: Length,
		mut reader: impl AsyncRead + Unpin,
		expected: Option<Digest>,
	) -> Result<Self> {
		let settings = budget.clone();
		// The closure owns the file's count and bytes while it creates the file:
		// a caller that goes away meanwhile must not give them back early.
		let shared = offload(budget.clone(), move || {
			Ok(Arc::new(SpoolFile {
				file: spool::create(settings.spool_dir())?,
				_open: open,
				reservation: Mutex::new(reservation),
			}))
		})
		.await?;
		let mut sha = Sha256::new();
		let mut buf = vec![0u8; CHUNK];
		let mut len = 0u64;
		loop {
			let stall = budget.stream_stall();
			let read = tokio::time::timeout(stall, fill_chunk(&mut reader, &mut buf))
				.await
				.map_err(|_| length.stalled(stall))??;
			if read == 0 {
				break;
			}
			match &length {
				Length::Recorded(bytes) if len + read as u64 > *bytes => {
					return Err(Error::Conflict(format!(
						"Task Layer archive is longer than its recorded {bytes} bytes"
					)));
				}
				Length::Recorded(_) => {}
				Length::Growing(turn) => {
					shared.grow(budget.as_ref(), turn, read as u64).await?;
				}
			}
			let target = shared.clone();
			let offset = len;
			(buf, sha) = offload(budget.clone(), move || {
				spool::write_hashed(&target.file, offset, &buf[..read], &mut sha)?;
				Ok((buf, sha))
			})
			.await?;
			len = len
				.checked_add(read as u64)
				.ok_or_else(|| Error::Invalid("archive size overflow".into()))?;
		}
		if let Some(expected) = expected
			&& Digest::from_bytes(sha.finalize().into()) != expected
		{
			return Err(Error::Conflict(format!(
				"Task Layer archive {expected} digest mismatch"
			)));
		}
		Ok(Self {
			file: shared,
			len,
			budget,
			digests: Arc::new(Mutex::new(HashMap::new())),
		})
	}

	pub(in super::super) fn len(&self) -> u64 {
		self.len
	}

	fn check(&self, offset: u64, size: u64) -> Result<()> {
		if offset.checked_add(size).is_none_or(|end| end > self.len) {
			return Err(Error::Invalid("invalid snapshot range".into()));
		}
		Ok(())
	}

	/// The archive's members, parsed on the blocking pool.
	pub(in super::super) async fn members(&self) -> Result<BTreeMap<String, Member>> {
		let file = self.file.clone();
		let len = self.len;
		offload(self.budget.clone(), move || {
			archive::read_members(&file.file, len)
		})
		.await
	}

	/// The archive's members and the bytes a restore writes for them, both
	/// computed on the blocking pool: an archive may have very many members.
	pub(in super::super) async fn members_with_restore_bytes(
		&self,
	) -> Result<(BTreeMap<String, Member>, u64)> {
		let file = self.file.clone();
		let len = self.len;
		offload(self.budget.clone(), move || {
			let members = archive::read_members(&file.file, len)?;
			let restore_bytes = super::restore_bytes(&members)?;
			Ok((members, restore_bytes))
		})
		.await
	}

	/// The digest of every range. Each distinct `(offset, size)`, such as a
	/// hardlink to an earlier member, is hashed once per spool.
	pub(in super::super) async fn digests(
		&self,
		ranges: impl IntoIterator<Item = (u64, u64)>,
	) -> Result<HashMap<(u64, u64), Digest>> {
		let mut wanted: Vec<(u64, u64)> = ranges.into_iter().collect();
		wanted.sort_unstable();
		wanted.dedup();
		for &(offset, size) in &wanted {
			self.check(offset, size)?;
		}
		let missing: Vec<(u64, u64)> = {
			let known = self.digests.lock().unwrap_or_else(PoisonError::into_inner);
			wanted
				.iter()
				.copied()
				.filter(|range| !known.contains_key(range))
				.collect()
		};
		let mut batch = Vec::new();
		let mut batch_bytes = 0u64;
		for range in missing {
			batch_bytes = batch_bytes.saturating_add(range.1);
			batch.push(range);
			if batch_bytes >= HASH_BATCH {
				self.hash(std::mem::take(&mut batch)).await?;
				batch_bytes = 0;
			}
		}
		if !batch.is_empty() {
			self.hash(batch).await?;
		}
		let known = self.digests.lock().unwrap_or_else(PoisonError::into_inner);
		Ok(wanted
			.into_iter()
			.map(|range| (range, known[&range]))
			.collect())
	}

	async fn hash(&self, ranges: Vec<(u64, u64)>) -> Result<()> {
		let file = self.file.clone();
		let (ranges, digests) = offload(self.budget.clone(), move || {
			let digests = spool::hash_ranges(&file.file, &ranges)?;
			Ok((ranges, digests))
		})
		.await?;
		self.digests
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.extend(ranges.into_iter().zip(digests));
		Ok(())
	}

	/// The digest of one range.
	#[cfg(test)]
	pub(in super::super) async fn digest(&self, offset: u64, size: u64) -> Result<Digest> {
		Ok(self.digests([(offset, size)]).await?[&(offset, size)])
	}

	/// One range's bytes in memory.
	#[cfg(test)]
	pub(in super::super) async fn read(&self, offset: u64, size: u64) -> Result<Vec<u8>> {
		self.check(offset, size)?;
		let file = self.file.clone();
		offload(self.budget.clone(), move || {
			spool::read_range(&file.file, offset, size)
		})
		.await
	}

	/// A streaming reader of one range, in bounded chunks.
	pub(in super::super) fn reader(&self, offset: u64, size: u64) -> Result<RangeReader> {
		self.check(offset, size)?;
		Ok(RangeReader {
			spool: self.clone(),
			next: offset,
			end: offset + size,
			chunk: Vec::new(),
			position: 0,
			pending: None,
		})
	}
}

/// Read until `buf` is full or `reader` ends.
async fn fill_chunk(reader: &mut (impl AsyncRead + Unpin), buf: &mut [u8]) -> Result<usize> {
	let mut filled = 0;
	while filled < buf.len() {
		let read = reader.read(&mut buf[filled..]).await?;
		if read == 0 {
			break;
		}
		filled += read;
	}
	Ok(filled)
}

type ChunkRead = Pin<Box<dyn Future<Output = Result<Vec<u8>>> + Send>>;

/// Streams one spool range through positioned reads of at most one chunk,
/// each on the blocking pool. Readers of the same spool never share a cursor
/// and never open another file descriptor.
pub(in super::super) struct RangeReader {
	spool: VerifiedSpool,
	next: u64,
	end: u64,
	chunk: Vec<u8>,
	position: usize,
	pending: Option<ChunkRead>,
}

impl AsyncRead for RangeReader {
	fn poll_read(
		self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		out: &mut ReadBuf<'_>,
	) -> Poll<std::io::Result<()>> {
		let this = self.get_mut();
		loop {
			if this.position < this.chunk.len() {
				let count = out.remaining().min(this.chunk.len() - this.position);
				out.put_slice(&this.chunk[this.position..this.position + count]);
				this.position += count;
				return Poll::Ready(Ok(()));
			}
			if this.pending.is_none() {
				if this.next >= this.end {
					return Poll::Ready(Ok(()));
				}
				let size = (this.end - this.next).min(CHUNK as u64);
				let offset = this.next;
				let file = this.spool.file.clone();
				this.next += size;
				this.pending = Some(Box::pin(offload(this.spool.budget.clone(), move || {
					spool::read_range(&file.file, offset, size)
				})));
			}
			let Some(pending) = this.pending.as_mut() else {
				continue;
			};
			match pending.as_mut().poll(cx) {
				Poll::Pending => return Poll::Pending,
				Poll::Ready(result) => {
					this.pending = None;
					this.chunk =
						result.map_err(|error| std::io::Error::other(error.to_string()))?;
					this.position = 0;
				}
			}
		}
	}
}
