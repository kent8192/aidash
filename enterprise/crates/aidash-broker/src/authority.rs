// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! A signature binds the Run, but only the server can say that its lease is still current
//! and that its Workspace may still use the credential. The same holds for an answer of the
//! Tenant Configurator, which has no lease but an end.
use aidash_gcp::capability::run_use::CredentialUse;
use std::{sync::Arc, time::Duration};
use tokio::time::{Instant, sleep, timeout_at};

/// An answer under way goes on this long without a word from the server, which may be starting
/// again. Longer than that, nobody has said that the credential may still be used.
const GRACE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
	Current,
	/// The server says no: the lease is missing or stale, the Connection's
	/// `ConnectionWorkspaceScope` leaves the Run's Workspace out, the answer of the Configurator
	/// has ended, or its person administers the Tenant no more.
	Over,
	/// The server says nothing. That opens nothing new.
	Unanswered,
}

#[async_trait::async_trait]
pub trait RunAuthority: Send + Sync {
	async fn standing(&self, asked: CredentialUse) -> Standing;
}

#[derive(Clone)]
pub(crate) struct Lease {
	authority: Arc<dyn RunAuthority>,
	asked: CredentialUse,
}

impl Lease {
	pub(crate) fn new(authority: &Arc<dyn RunAuthority>, asked: CredentialUse) -> Self {
		Self {
			authority: authority.clone(),
			asked,
		}
	}

	pub(crate) async fn standing(lease: &Option<Self>) -> Standing {
		match lease {
			Some(lease) => lease.authority.standing(lease.asked).await,
			None => Standing::Current,
		}
	}

	/// Returns when an answer under way must stop.
	pub(crate) async fn revoked(&self) {
		let mut silent_until = Instant::now() + GRACE;
		loop {
			sleep(Duration::from_secs(1)).await;
			match timeout_at(silent_until, self.authority.standing(self.asked)).await {
				Ok(Standing::Current) => silent_until = Instant::now() + GRACE,
				Ok(Standing::Unanswered) if Instant::now() < silent_until => {}
				_ => return,
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_capability::TurnSubject;
	use aidash_gcp::capability::run_use::{LentCredential, TurnUse};
	use rstest::rstest;
	use std::{collections::VecDeque, sync::Mutex};
	use uuid::Uuid;

	const YES: Option<Standing> = Some(Standing::Current);
	const NO: Option<Standing> = Some(Standing::Over);
	const SILENCE: Option<Standing> = Some(Standing::Unanswered);
	/// The question hangs.
	const HANGS: Option<Standing> = None;

	/// Gives these answers, and the last one from then on.
	struct Script(Mutex<VecDeque<Option<Standing>>>);
	#[async_trait::async_trait]
	impl RunAuthority for Script {
		async fn standing(&self, _: CredentialUse) -> Standing {
			let answer = {
				let mut script = self.0.lock().unwrap();
				if script.len() > 1 {
					script.pop_front().unwrap()
				} else {
					script[0]
				}
			};
			match answer {
				Some(answer) => answer,
				None => std::future::pending().await,
			}
		}
	}

	#[rstest]
	#[case::a_no_counts_at_once(vec![NO], 1)]
	#[case::a_no_after_yeses(vec![YES, YES, YES, NO], 4)]
	#[case::a_no_after_a_silence(vec![SILENCE, SILENCE, NO], 3)]
	#[case::nothing_but_silence(vec![SILENCE], 10)]
	#[case::a_question_that_hangs(vec![HANGS], 10)]
	#[case::a_yes_ends_the_silence(
		[vec![SILENCE; 8], vec![YES, SILENCE]].concat(), 19
	)]
	#[tokio::test(start_paused = true)]
	async fn an_answer_under_way_outlives_a_short_silence_and_no_refusal(
		#[case] script: Vec<Option<Standing>>,
		#[case] seconds: u64,
	) {
		let authority: Arc<dyn RunAuthority> = Arc::new(Script(Mutex::new(script.into())));
		let turn = TurnSubject {
			tenant_id: Uuid::new_v4().into(),
			session: Uuid::new_v4(),
			turn: Uuid::new_v4(),
			call: Uuid::new_v4(),
		};
		let credential = LentCredential::Secret(Uuid::new_v4());
		let started = Instant::now();
		Lease::new(
			&authority,
			CredentialUse::Turn(TurnUse { turn, credential }),
		)
		.revoked()
		.await;
		assert_eq!(started.elapsed().as_secs(), seconds);
	}
}
