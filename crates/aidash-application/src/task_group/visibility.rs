//! Task-local Visibility Epoch propagation for parent-correlated children (ADR 0153, ADR 0234).
use super::IsolatedOutput;
use std::{
	future::Future,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

/// Expected Visibility Epoch passed from a parent task to correlated child
/// tasks (Tool Batch, Decision Judge, Cell coordination).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpectedVisibilityEpoch(pub i64);

#[derive(Debug, Clone)]
struct VisibilityEpochScope {
	expected: ExpectedVisibilityEpoch,
	stale: Arc<AtomicBool>,
}

/// Returned when a child observed a different Visibility Epoch than its parent
/// expected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("visibility epoch stale: expected {expected}, observed {observed}")]
pub struct StaleVisibilityEpoch {
	pub expected: i64,
	pub observed: i64,
}

/// Returned when a parent refuses to adopt a child outcome that observed
/// staleness, even if the child handled the error locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("refused to adopt stale isolated child outcome")]
pub struct StaleAdoption;

tokio::task_local! {
	static CURRENT_EPOCH: Option<VisibilityEpochScope>;
}

/// Run `work` with `expected` installed as the child task's expected Visibility
/// Epoch. Returns the output together with whether any check in this scope
/// observed staleness.
pub async fn scope_expected_epoch<F: Future>(
	expected: ExpectedVisibilityEpoch,
	work: F,
) -> (F::Output, bool) {
	under(Some(expected), work).await
}

pub(super) async fn under<F: Future>(
	expected: Option<ExpectedVisibilityEpoch>,
	work: F,
) -> (F::Output, bool) {
	let scope = expected.map(|expected| VisibilityEpochScope {
		expected,
		stale: Arc::new(AtomicBool::new(false)),
	});
	let stale = scope.as_ref().map(|scope| Arc::clone(&scope.stale));
	let output = CURRENT_EPOCH.scope(scope, work).await;
	(
		output,
		stale.is_some_and(|stale| stale.load(Ordering::Acquire)),
	)
}

/// Return the expected Visibility Epoch installed on the current task, if any.
pub fn current_expected_epoch() -> Option<ExpectedVisibilityEpoch> {
	CURRENT_EPOCH
		.try_with(|scope| scope.as_ref().map(|scope| scope.expected))
		.ok()
		.flatten()
}

/// Record that the current child task observed a stale Visibility Epoch.
pub fn mark_current_epoch_stale() {
	let _ = CURRENT_EPOCH.try_with(|scope| {
		if let Some(scope) = scope {
			scope.stale.store(true, Ordering::Release);
		}
	});
}

/// Return whether the current child task has observed a stale Visibility Epoch.
pub fn current_epoch_is_stale() -> bool {
	CURRENT_EPOCH
		.try_with(|scope| {
			scope
				.as_ref()
				.is_some_and(|scope| scope.stale.load(Ordering::Acquire))
		})
		.unwrap_or(false)
}

/// Compare `observed` against the current task's expected Visibility Epoch.
/// Once staleness is observed in a scope, every subsequent check remains stale
/// even if a caller swallowed an earlier error.
pub fn check_expected_epoch(observed: i64) -> Result<(), StaleVisibilityEpoch> {
	let Ok(Some((expected, stale))) = CURRENT_EPOCH.try_with(|scope| {
		scope
			.as_ref()
			.map(|scope| (scope.expected, Arc::clone(&scope.stale)))
	}) else {
		return Ok(());
	};
	if stale.load(Ordering::Acquire) || observed != expected.0 {
		stale.store(true, Ordering::Release);
		return Err(StaleVisibilityEpoch {
			expected: expected.0,
			observed,
		});
	}
	Ok(())
}

/// Unwrap an isolated child outcome only when no Visibility Epoch staleness was
/// observed during its execution.
pub fn adopt_fresh<T>(output: IsolatedOutput<T>) -> Result<T, StaleAdoption> {
	if output.visibility_stale {
		Err(StaleAdoption)
	} else {
		Ok(output.value)
	}
}

/// Unwrap ordered isolated child outcomes only when every child remained fresh.
pub fn adopt_fresh_ordered<T>(outputs: Vec<IsolatedOutput<T>>) -> Result<Vec<T>, StaleAdoption> {
	if outputs.iter().any(|output| output.visibility_stale) {
		return Err(StaleAdoption);
	}
	Ok(outputs.into_iter().map(|output| output.value).collect())
}
