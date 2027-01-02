//! Immediate cancellation of local connections after a committed revocation.
//! Durable authority is still checked on admission and periodically while open.
use aidash_domain::{ExecutionGeneration, RunId, WorkspaceId, egress::ScopeId};
use std::{
	collections::HashMap,
	sync::{Arc, Mutex, Weak},
};
use tokio::sync::watch;

pub(super) type Execution = (ScopeId, ExecutionGeneration);

/// Share a clone with every gateway listener on this process. Deliver committed
/// Run stops and lease takeovers to each replica, naming the *old* generation.
#[derive(Clone, Default)]
pub struct Revocations(Arc<Mutex<HashMap<Execution, Weak<Signal>>>>);

struct Signal {
	key: Execution,
	registry: Revocations,
	stop: watch::Sender<bool>,
}

impl Drop for Signal {
	fn drop(&mut self) {
		// A concurrent admission may already have installed a new listener.
		let mut live = self.registry.0.lock().unwrap();
		if live
			.get(&self.key)
			.is_some_and(|entry| entry.strong_count() == 0)
		{
			live.remove(&self.key);
		}
	}
}

impl Revocations {
	/// Wake every queued or open caller of one execution. Notifications can
	/// repeat or arrive late. No new generation inherits the cancelled state.
	pub fn revoke(
		&self,
		workspace_id: WorkspaceId,
		run_id: RunId,
		generation: ExecutionGeneration,
	) {
		let key = (
			ScopeId {
				workspace_id,
				run_id,
			},
			generation,
		);
		let signal = self.0.lock().unwrap().get(&key).and_then(Weak::upgrade);
		if let Some(signal) = signal {
			signal.stop.send_replace(true);
		}
	}

	/// Subscribe before the final live authority check to close the interval
	/// between authenticating the credential and forwarding its first byte.
	pub(super) fn subscribe(&self, key: Execution) -> Revocation {
		let mut live = self.0.lock().unwrap();
		let signal = live.get(&key).and_then(Weak::upgrade).unwrap_or_else(|| {
			let signal = Arc::new(Signal {
				key,
				registry: self.clone(),
				stop: watch::channel(false).0,
			});
			live.insert(key, Arc::downgrade(&signal));
			signal
		});
		Revocation {
			receiver: signal.stop.subscribe(),
			_signal: signal,
		}
	}
}

#[derive(Clone)]
pub(super) struct Revocation {
	receiver: watch::Receiver<bool>,
	_signal: Arc<Signal>,
}

impl Revocation {
	pub(super) fn revoked(&self) -> bool {
		*self.receiver.borrow()
	}

	pub(super) async fn cancelled(&mut self) {
		let _ = self.receiver.wait_for(|revoked| *revoked).await;
	}
}
