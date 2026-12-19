//! Pure LRU victim selection for App Pod room reclamation (#1658 Decision 18).

use crate::app_pods::AppPodKey;
use std::time::Instant;

/// Snapshot of a `Ready` App Pod considered for room reclamation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvictionCandidate {
	pub key: AppPodKey,
	pub last_used_at: Instant,
	pub always_on: bool,
	pub memory_bytes: u64,
}

/// Select the least-recently-used `Ready` pods needed to reclaim at least `needed_bytes`.
///
/// Ordering invariants:
/// - Callers pass only `Ready` pods; `Starting`, `Draining`, `Stopped`, and `Failed` pods are
///   never evicted.
/// - Non-`always_on` pods are always selected before any `always_on` pod.
/// - Within each group, the oldest `last_used_at` is selected first, breaking ties by key.
/// - Zero-byte entries are skipped because stopping them reclaims no room.
pub fn select_evictions(candidates: &[EvictionCandidate], needed_bytes: u64) -> Vec<AppPodKey> {
	if needed_bytes == 0 {
		return Vec::new();
	}
	let mut ordered: Vec<&EvictionCandidate> = candidates
		.iter()
		.filter(|candidate| candidate.memory_bytes > 0)
		.collect();
	ordered.sort_by(|left, right| {
		left.always_on
			.cmp(&right.always_on)
			.then_with(|| left.last_used_at.cmp(&right.last_used_at))
			.then_with(|| left.key.cmp(&right.key))
	});

	let mut selected = Vec::new();
	let mut reclaimed: u64 = 0;
	for candidate in ordered {
		selected.push(candidate.key.clone());
		reclaimed = reclaimed.saturating_add(candidate.memory_bytes);
		if reclaimed >= needed_bytes {
			break;
		}
	}
	selected
}
