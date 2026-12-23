//! A stored file as a byte stream. No transaction and no capability is held
//! between its parts, so a slow receiver delays nobody else.
use super::StoredBlob;
use crate::{database::provider_io, store::Store};
use aidash_application::{Error, OutsideTx, Result, ports::blob_store::BlobReader};
use bytes::Bytes;
use futures_util::{FutureExt as _, future::BoxFuture};
use std::{
	io,
	ops::Range,
	pin::Pin,
	task::{Context, Poll, ready},
};
use tokio::io::{AsyncRead, ReadBuf};

/// The most one part holds in memory.
const PART_BYTES: u64 = 4 * 1024 * 1024;

impl StoredBlob {
	/// Stream `range` of the file, or all of it. The first part is read before
	/// this returns, so a missing file is `None` here instead of a broken
	/// stream. Each later part is read on a task root of its own when the
	/// receiver asks for it.
	pub(crate) async fn reader(
		mut self,
		store: &Store,
		outside: &mut OutsideTx,
		range: Option<Range<u64>>,
	) -> Result<Option<BlobReader>> {
		let range = range.unwrap_or(0..self.size);
		if range.start > range.end || range.end > self.size {
			return Err(Error::Invalid("INVALID_READ_RANGE".into()));
		}
		let first = part(&range);
		let Some(bytes) = self.read(store, outside, first.clone()).await? else {
			return Ok(None);
		};
		Ok(Some(Box::pin(Parts {
			ready: bytes.into(),
			rest: first.end..range.end,
			next: Box::new(StoredParts {
				store: store.clone(),
				blob: self,
			}),
			reading: None,
		})))
	}
}

/// The next part of `rest`.
fn part(rest: &Range<u64>) -> Range<u64> {
	rest.start..rest.end.min(rest.start.saturating_add(PART_BYTES))
}

trait ReadPart: Send {
	fn read(&self, range: Range<u64>) -> BoxFuture<'static, Result<Vec<u8>>>;
}

struct StoredParts {
	store: Store,
	blob: StoredBlob,
}

impl ReadPart for StoredParts {
	fn read(&self, range: Range<u64>) -> BoxFuture<'static, Result<Vec<u8>>> {
		let (store, mut blob) = (self.store.clone(), self.blob.clone());
		async move {
			provider_io::try_isolated_root(move |outside| {
				async move { blob.read(&store, outside, range).await }.boxed()
			})
			.await
			.map_err(|error| Error::Internal(error.to_string()))??
			.ok_or_else(|| Error::NotFound("file unavailable".into()))
		}
		.boxed()
	}
}

struct Parts {
	/// What was read and not handed out yet.
	ready: Bytes,
	/// What is still to be read after `reading`.
	rest: Range<u64>,
	next: Box<dyn ReadPart>,
	reading: Option<BoxFuture<'static, Result<Vec<u8>>>>,
}

impl AsyncRead for Parts {
	fn poll_read(
		mut self: Pin<&mut Self>,
		context: &mut Context<'_>,
		buffer: &mut ReadBuf<'_>,
	) -> Poll<io::Result<()>> {
		let this = &mut *self;
		if buffer.remaining() == 0 {
			return Poll::Ready(Ok(()));
		}
		while this.ready.is_empty() {
			let reading = match &mut this.reading {
				Some(reading) => reading,
				None if this.rest.is_empty() => return Poll::Ready(Ok(())),
				None => {
					let range = part(&this.rest);
					this.rest.start = range.end;
					this.reading.insert(this.next.read(range))
				}
			};
			let read = ready!(reading.as_mut().poll(context));
			this.reading = None;
			match read {
				Ok(bytes) => this.ready = bytes.into(),
				Err(error) => {
					// A failed stream stays ended: what follows the gap must
					// not be taken for what belongs in it.
					this.rest = 0..0;
					return Poll::Ready(Err(io::Error::other(error.to_string())));
				}
			}
		}
		let length = this.ready.len().min(buffer.remaining());
		buffer.put_slice(&this.ready.split_to(length));
		Poll::Ready(Ok(()))
	}
}

#[cfg(test)]
mod tests;
