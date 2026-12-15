//! One process-wide copy of the OpenRouter model catalog (#362). Every member
//! can read it, so the server fetches it at most once per period, whatever the
//! number of callers, and the egress to OpenRouter does not grow with them.
use crate::{Result, ports::ModelCatalog};
use aidash_domain::catalog::{CatalogModel, CatalogSnapshot};
use chrono::{DateTime, Duration, Utc};

/// How long a fetched catalog is served before it is refreshed.
pub const FRESH_FOR: Duration = Duration::minutes(10);
/// How long a catalog is served, marked stale, while refreshes fail.
pub const STALE_FOR: Duration = Duration::hours(24);
/// The least time between two attempts after a failed refresh.
pub const RETRY_AFTER: Duration = Duration::seconds(30);

struct Fetched {
	models: Vec<CatalogModel>,
	zero_data_retention: std::collections::BTreeMap<String, aidash_domain::catalog::ZdrRoutes>,
	at: DateTime<Utc>,
}

#[derive(Default)]
struct State {
	fetched: Option<Fetched>,
	failed_at: Option<DateTime<Utc>>,
}

pub struct CatalogCache {
	state: tokio::sync::Mutex<State>,
}

impl CatalogCache {
	pub const fn new() -> Self {
		Self {
			state: tokio::sync::Mutex::const_new(State {
				fetched: None,
				failed_at: None,
			}),
		}
	}

	/// The catalog, refreshed from `source` when it is older than
	/// [`FRESH_FOR`]. The lock is held across the refresh, so concurrent
	/// callers wait for one fetch instead of starting their own.
	pub async fn get(
		&self,
		source: &dyn ModelCatalog,
		clock: impl Fn() -> DateTime<Utc>,
	) -> Result<CatalogSnapshot> {
		let mut state = self.state.lock().await;
		let now = clock();
		let snapshot = |fetched: &Fetched, stale: bool| CatalogSnapshot {
			models: fetched.models.clone(),
			stale,
			fetched_at: fetched.at,
			zero_data_retention: fetched.zero_data_retention.clone(),
		};
		if let Some(fetched) = &state.fetched
			&& now - fetched.at < FRESH_FOR
		{
			return Ok(snapshot(fetched, false));
		}
		let recently_failed = state
			.failed_at
			.is_some_and(|failed| now - failed < RETRY_AFTER);
		let refreshed = if recently_failed {
			None
		} else {
			Some(source.models().await)
		};
		match refreshed {
			Some(Ok(mut models)) => {
				state.failed_at = None;
				// Without the ZDR list the models are still listed, with no
				// level judged for them.
				let zero_data_retention =
					source.zero_data_retention().await.unwrap_or_else(|error| {
						tracing::warn!(%error, "OpenRouter ZDR list unavailable");
						Default::default()
					});
				if !zero_data_retention.is_empty() {
					for model in &mut models {
						model.zero_data_retention = Some(
							zero_data_retention
								.get(&model.id)
								.copied()
								.unwrap_or(aidash_domain::catalog::ZdrRoutes::None),
						);
					}
				}
				let fetched = state.fetched.insert(Fetched {
					models,
					zero_data_retention,
					at: clock(),
				});
				Ok(snapshot(fetched, false))
			}
			failure => {
				// The retry floor runs from when the attempt ended: a slow
				// failure would otherwise leave no floor at all.
				if failure.is_some() {
					state.failed_at = Some(clock());
				}
				match &state.fetched {
					Some(fetched) if now - fetched.at < STALE_FOR => Ok(snapshot(fetched, true)),
					_ => match failure {
						Some(Err(error)) => Err(error),
						_ => Err(crate::Error::upstream(
							crate::upstream::Service::ModelProvider,
							"list models",
							"the OpenRouter model catalog is unavailable",
						)),
					},
				}
			}
		}
	}
}

impl Default for CatalogCache {
	fn default() -> Self {
		Self::new()
	}
}

#[cfg(test)]
mod tests;
