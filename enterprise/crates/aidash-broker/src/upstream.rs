// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! One upstream call whose sender also reads the response body.
//!
//! ADR 0234 keeps the borrow of the [`OutsideTx`] from the send until the body
//! was read or dropped. The body the broker forwards outlives the handler that
//! made the call, so a task of its own makes the call, holds the borrow and
//! hands the body over in parts.
use crate::Lease;
use aidash_application::{
	OutsideTx,
	task_group::{IsolatedHandle, spawn_isolated_root},
};
use axum::{
	body::Bytes,
	http::{HeaderMap, StatusCode},
};
use tokio::{
	sync::{mpsc, oneshot},
	time::{Instant, timeout_at},
};

/// The body ended before the upstream completed it: a transport error, or the
/// deadline of the call.
#[derive(Debug)]
pub(crate) struct Interrupted;

pub(crate) struct Upstream {
	pub(crate) status: StatusCode,
	pub(crate) headers: HeaderMap,
	/// `None` marks the end of a complete body.
	parts: mpsc::Receiver<Option<Bytes>>,
	deadline: Instant,
	/// Dropping the response ends the call.
	_reader: IsolatedHandle<()>,
}

impl Upstream {
	/// Sends `call` and waits for the response head. Returns `None` once
	/// `deadline` passed; it also ends a body that is still being read.
	pub(crate) async fn send(
		outside: &mut OutsideTx,
		call: reqwest::RequestBuilder,
		deadline: Instant,
		lease: Option<Lease>,
	) -> Option<reqwest::Result<Self>> {
		let (head, answered) = oneshot::channel();
		// One part at a time: a slow client slows the upstream down.
		let (sender, parts) = mpsc::channel(1);
		let reader = spawn_isolated_root(outside, move |outside| {
			Box::pin(async move {
				outside
					.exclusive(async move || {
						let transfer = async move {
							let mut response = match timeout_at(deadline, call.send()).await {
								Ok(Ok(response)) => response,
								Ok(Err(error)) => {
									let _ = head.send(Err(error));
									return;
								}
								Err(_) => return,
							};
							let answer = (response.status(), response.headers().clone());
							if head.send(Ok(answer)).is_err() {
								return;
							}
							while let Ok(Ok(part)) = timeout_at(deadline, response.chunk()).await {
								let complete = part.is_none();
								// A client that stopped reading keeps the channel
								// full. It must not keep the call past its deadline.
								match timeout_at(deadline, sender.send(part)).await {
									Ok(Ok(())) if !complete => {}
									_ => return,
								}
							}
						};
						if let Some(lease) = lease {
							// allow-same-task-mux: only network I/O in this stateless reader. Dropping the transfer cuts idle or backpressured streams too.
							tokio::select! {
								biased;
								_ = lease.revoked() => {},
								_ = transfer => {},
							}
						} else {
							transfer.await;
						}
					})
					.await
			})
		});
		let answer = outside.exclusive(async move || answered.await).await.ok()?;
		Some(answer.map(|(status, headers)| Self {
			status,
			headers,
			parts,
			deadline,
			_reader: reader,
		}))
	}

	/// The next part of the body, or `None` after its last one.
	pub(crate) async fn chunk(&mut self) -> Result<Option<Bytes>, Interrupted> {
		match self.parts.recv().await {
			// If the sender was cut off, discard even the queued part. A successful
			// sender always leaves the final None marker in the channel.
			Some(Some(_))
				if Instant::now() >= self.deadline
					|| (self.parts.is_closed() && self.parts.is_empty()) =>
			{
				Err(Interrupted)
			}
			Some(part) => Ok(part),
			None => Err(Interrupted),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::time::Duration;

	/// A client that keeps its connection but does not read fills the channel.
	/// The call still ends at its deadline.
	#[tokio::test]
	async fn a_client_that_stops_reading_does_not_keep_the_call_past_its_deadline() {
		// Arrange
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let endless = axum::Router::new().fallback(|| async {
			axum::body::Body::from_stream(futures_util::stream::repeat_with(|| {
				Ok::<_, std::io::Error>(Bytes::from_static(b"part"))
			}))
		});
		let server = tokio::spawn(async move { axum::serve(listener, endless).await });
		let call = reqwest::Client::new().get(format!("http://{address}/"));
		let deadline = Instant::now() + Duration::from_secs(2);
		// Act
		let mut upstream =
			crate::broker_root(async |outside| Upstream::send(outside, call, deadline, None).await)
				.await
				.unwrap()
				.unwrap();
		assert!(upstream.chunk().await.unwrap().is_some());
		// The sender is gone only when the task that made the call ended.
		tokio::time::timeout(Duration::from_secs(10), async {
			while !upstream.parts.is_closed() {
				tokio::time::sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("the call ends at its deadline");
		// Assert
		assert!(Instant::now() >= deadline);
		assert!(upstream.chunk().await.is_err());
		server.abort();
	}
}
