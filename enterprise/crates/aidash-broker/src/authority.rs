// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! A signature binds the Run, but only the server can say its lease is still current.
use aidash_capability::RunSubject;
use std::{sync::Arc, time::Duration};

#[async_trait::async_trait]
pub trait RunAuthority: Send + Sync {
	/// A missing, stale or unreachable lease grants no access.
	async fn current(&self, run: RunSubject) -> bool;
}

#[derive(Clone)]
pub(crate) struct Lease {
	authority: Arc<dyn RunAuthority>,
	run: RunSubject,
}

impl Lease {
	pub(crate) fn new(authority: &Arc<dyn RunAuthority>, run: RunSubject) -> Self {
		Self {
			authority: authority.clone(),
			run,
		}
	}

	pub(crate) async fn current(lease: &Option<Self>) -> bool {
		match lease {
			Some(lease) => lease.authority.current(lease.run).await,
			None => true,
		}
	}

	pub(crate) async fn revoked(&self) {
		loop {
			tokio::time::sleep(Duration::from_secs(1)).await;
			if !self.authority.current(self.run).await {
				return;
			}
		}
	}
}
