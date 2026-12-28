//! Single-use ADR 0224 exception token for Drive personal index (#1908).
//!
//! Only the Drive personal index send keeps the requester's policy lease open
//! while sending one embedding request. This token cannot construct, borrow,
//! or yield an [`crate::OutsideTx`], and it is consumed by value on its sole
//! send.
//!
//! ```compile_fail
//! use aidash_application::outside_tx::drive_index::DrivePersonalIndexSend;
//! let _token = DrivePersonalIndexSend { _not_sync: std::marker::PhantomData };
//! ```
//! ```compile_fail,E0277
//! fn needs_clone<T: Clone>() {}
//! needs_clone::<aidash_application::outside_tx::drive_index::DrivePersonalIndexSend>();
//! ```
//! ```compile_fail,E0277
//! fn needs_default<T: Default>() {}
//! needs_default::<aidash_application::outside_tx::drive_index::DrivePersonalIndexSend>();
//! ```
//! ```compile_fail,E0277
//! fn needs_send<T: Send>() {}
//! needs_send::<&aidash_application::outside_tx::drive_index::DrivePersonalIndexSend>();
//! ```
//! ```compile_fail,E0382
//! use aidash_application::outside_tx::drive_index::DrivePersonalIndexSend;
//! fn reuse(token: DrivePersonalIndexSend) {
//!     token.consume();
//!     token.consume();
//! }
//! ```
//! ```compile_fail,E0308
//! use aidash_application::{OutsideTx, outside_tx::drive_index::DrivePersonalIndexSend};
//! fn escape(token: &mut DrivePersonalIndexSend) -> &mut OutsideTx {
//!     token
//! }
//! ```
use std::{
	cell::Cell,
	marker::PhantomData,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

/// Single-use authorization for the one HTTP send of Drive personal indexing
/// (#1908). Consumed by value on use; a shared atomic gate also rejects any
/// second attempt within the same scope at runtime.
pub struct DrivePersonalIndexSend {
	used: Arc<AtomicBool>,
	_not_sync: PhantomData<Cell<()>>,
}

impl DrivePersonalIndexSend {
	/// Consume this token for its sole permitted send.
	#[track_caller]
	pub fn consume(self) {
		assert!(
			!self.used.swap(true, Ordering::SeqCst),
			"DrivePersonalIndexSend token was already used (#1908)"
		);
	}
}

/// Issue a single-use token for `work`. `scripts/static_checks.py` restricts
/// calls to `server/src/database/provider_io.rs`.
#[doc(hidden)]
pub async fn with_single_send<T>(work: impl AsyncFnOnce(DrivePersonalIndexSend) -> T) -> T {
	struct RevokeOnExit(Arc<AtomicBool>);
	impl Drop for RevokeOnExit {
		fn drop(&mut self) {
			self.0.store(true, Ordering::SeqCst);
		}
	}
	let used = Arc::new(AtomicBool::new(false));
	let _revoke = RevokeOnExit(Arc::clone(&used));
	let token = DrivePersonalIndexSend {
		used,
		_not_sync: PhantomData,
	};
	work(token).await
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn single_use_token_allows_one_consume_and_rejects_reuse() {
		let used = Arc::new(AtomicBool::new(false));
		let first = DrivePersonalIndexSend {
			used: Arc::clone(&used),
			_not_sync: PhantomData,
		};
		let second = DrivePersonalIndexSend {
			used,
			_not_sync: PhantomData,
		};
		first.consume();
		let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
			second.consume();
		}));
		assert!(panic.is_err());
	}
}
