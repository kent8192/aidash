// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! One upstream call whose sender also reads the response body.
//!
//! ADR 0234 keeps the borrow of the [`OutsideTx`] from the send until the body
//! was read or dropped. The body the broker forwards outlives the handler that
//! made the call, so a task of its own makes the call, holds the borrow and
//! hands the body over in parts.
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
	) -> Option<reqwest::Result<Self>> {
		let (head, answered) = oneshot::channel();
		// One part at a time: a slow client slows the upstream down.
		let (sender, parts) = mpsc::channel(1);
		let reader = spawn_isolated_root(outside, move |outside| {
			Box::pin(async move {
				outside
					.exclusive(async move || {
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
							if sender.send(part).await.is_err() || complete {
								return;
							}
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
			_reader: reader,
		}))
	}

	/// The next part of the body, or `None` after its last one.
	pub(crate) async fn chunk(&mut self) -> Result<Option<Bytes>, Interrupted> {
		self.parts.recv().await.ok_or(Interrupted)
	}
}
