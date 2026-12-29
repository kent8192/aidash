//! Requests whose answer waits for a script, an Agent or a model (#1657).
//!
//! Every admitted request holds one permit of the server's shared pool until it
//! answers. A few operations of the App API and the Registry may take minutes.
//! They ask for a place first, so that however many of them wait, the pool keeps
//! room for every other request and for every other Tenant.
use crate::{Error, Result};
use std::{
	collections::HashMap,
	future::Future,
	sync::{Arc, Mutex},
	time::Duration,
};

/// How long an answer that waits may take: the 600 s one command, Agent or
/// model call may run, and the time to admit it and read its result. It stays
/// under the 660 s for which the Script SDK waits.
const LIMIT: Duration = Duration::from_secs(630);

tokio::task_local! {
	static CURRENT: Current;
}

struct Current {
	places: Places,
	/// The place of this request. It is kept until the request ends, so every
	/// request with the longer deadline counts against the limits.
	held: Arc<Mutex<Option<Place>>>,
}

/// The places for waiting requests: half of the pool, an eighth for one Tenant.
#[derive(Clone)]
pub(super) struct Places {
	all: usize,
	per_tenant: usize,
	taken: Arc<Mutex<HashMap<String, usize>>>,
}

impl Places {
	pub(super) fn new(concurrency: usize) -> Self {
		Self {
			all: (concurrency / 2).max(1),
			per_tenant: (concurrency / 8).max(1),
			taken: Arc::default(),
		}
	}

	/// The answer of `handler`, or `None` when it took too long. A handler that
	/// took a place has until [`LIMIT`]; every other one has `deadline`.
	pub(super) async fn answer<T>(
		&self,
		deadline: Duration,
		handler: impl Future<Output = T>,
	) -> Option<T> {
		let held = Arc::new(Mutex::new(None));
		let current = Current {
			places: self.clone(),
			held: held.clone(),
		};
		let mut handler = std::pin::pin!(CURRENT.scope(current, handler));
		if let Ok(answer) = tokio::time::timeout(deadline, &mut handler).await {
			return Some(answer);
		}
		if held.lock().expect("place of the request").is_none() {
			return None;
		}
		tokio::time::timeout(LIMIT.saturating_sub(deadline), handler)
			.await
			.ok()
	}

	fn take(&self, tenant: &str) -> Result<Place> {
		let mut taken = self.taken.lock().expect("waiting requests");
		let own = taken.get(tenant).copied().unwrap_or_default();
		if own >= self.per_tenant || taken.values().sum::<usize>() >= self.all {
			return Err(Error::Unavailable(
				"too many calls are waiting for a script, an Agent or a model; try again later"
					.into(),
			));
		}
		taken.insert(tenant.to_owned(), own + 1);
		Ok(Place {
			places: self.clone(),
			tenant: tenant.to_owned(),
		})
	}
}

/// One place, given back when it is dropped.
struct Place {
	places: Places,
	tenant: String,
}

impl Drop for Place {
	fn drop(&mut self) {
		let mut taken = self.places.taken.lock().expect("waiting requests");
		if let Some(own) = taken.get_mut(&self.tenant) {
			*own -= 1;
			if *own == 0 {
				taken.remove(&self.tenant);
			}
		}
	}
}

/// Takes a place for this request, whose work may take minutes. Call it before
/// that work starts. A request takes one place, however often it asks. Work
/// outside an HTTP request holds no permit and needs no place.
pub(crate) fn admit(tenant: &str) -> Result<()> {
	CURRENT
		.try_with(|current| {
			let mut held = current.held.lock().expect("place of the request");
			if held.is_none() {
				*held = Some(current.places.take(tenant)?);
			}
			Ok(())
		})
		.unwrap_or(Ok(()))
}

#[cfg(test)]
mod tests;
