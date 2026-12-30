// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! A signature binds the Run, but only the server can say that its lease is still current
//! and that its Workspace may still use the credential.
use aidash_gcp::capability::run_use::RunUse;
use std::{sync::Arc, time::Duration};

#[async_trait::async_trait]
pub trait RunAuthority: Send + Sync {
	/// A missing, stale or unreachable lease grants no access, nor does a Connection whose
	/// `ConnectionWorkspaceScope` leaves the Run's Workspace out.
	async fn current(&self, asked: RunUse) -> bool;
}

#[derive(Clone)]
pub(crate) struct Lease {
	authority: Arc<dyn RunAuthority>,
	asked: RunUse,
}

impl Lease {
	pub(crate) fn new(authority: &Arc<dyn RunAuthority>, asked: RunUse) -> Self {
		Self {
			authority: authority.clone(),
			asked,
		}
	}

	pub(crate) async fn current(lease: &Option<Self>) -> bool {
		match lease {
			Some(lease) => lease.authority.current(lease.asked).await,
			None => true,
		}
	}

	pub(crate) async fn revoked(&self) {
		loop {
			tokio::time::sleep(Duration::from_secs(1)).await;
			if !self.authority.current(self.asked).await {
				return;
			}
		}
	}
}
