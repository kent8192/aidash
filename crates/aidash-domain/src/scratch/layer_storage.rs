//! Adaptive Task Layer storage sizing, growth, hold/resume, and restore rules (ADR 0210).
use serde::{Deserialize, Serialize};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
const GIB: u64 = 1024 * MIB;

/// Writable space threshold at or below which writes must hold if growth cannot provide room.
const URGENT_AVAILABLE_BYTES: u64 = 512 * MIB;
/// Predicted exhaustion horizon (seconds) at or below which growth is urgent.
const URGENT_EXHAUSTION_SECS: u64 = 60;
/// Writable space threshold strictly above which a sample qualifies to resume held writes.
const RECOVERED_AVAILABLE_BYTES: u64 = 768 * MIB;
/// Predicted exhaustion horizon (seconds) strictly above which writes may resume.
const RECOVERED_EXHAUSTION_SECS: u64 = 120;
/// Near-term projection window (seconds) for growth targeting.
const PROJECTION_HORIZON_SECS: u128 = 60;
/// Minimum continuous low-use duration (seconds) before reducing starting size.
const LOW_WINDOW_SECS: i128 = 600;
/// Minimum number of distinct recent items with peaks below half the starting size.
const MIN_LOW_ITEMS: usize = 3;
/// Maximum number of distinct recent items retained per queue/participant history.
const MAX_RECENT_ITEMS: usize = 16;
/// Assumed filesystem metadata and reserved-block overhead denominator (1/10 = 10%)
/// when fitting restored data onto a ceiling-sized volume.
const RESTORE_OVERHEAD_DENOMINATOR: u128 = 10;

/// Adaptive Task Layer storage sizing policy for a volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
	pub floor: u64,
	pub start: u64,
	pub ceiling: u64,
	pub unit: u64,
}

impl Default for Policy {
	fn default() -> Self {
		Self {
			floor: GIB,
			start: 2 * GIB,
			ceiling: 20 * GIB,
			unit: GIB,
		}
	}
}

impl Policy {
	/// Builds a policy constrained to `unit`-aligned allocations that satisfy
	/// the provider `minimum` and never exceed `ceiling`.
	pub fn new(floor: u64, start: u64, ceiling: u64, minimum: u64, unit: u64) -> Option<Self> {
		if unit == 0 || ceiling == 0 {
			return None;
		}
		let max_aligned = (ceiling / unit) * unit;
		if max_aligned == 0 {
			return None;
		}
		let floor = floor
			.max(minimum)
			.max(unit)
			.checked_next_multiple_of(unit)?;
		if floor > max_aligned {
			return None;
		}
		let start = match start.max(floor).checked_next_multiple_of(unit) {
			Some(rounded) if rounded <= max_aligned => rounded,
			_ => max_aligned,
		};
		Some(Self {
			floor,
			start,
			ceiling,
			unit,
		})
	}

	fn max_aligned(&self) -> Option<u64> {
		if self.unit == 0 || self.ceiling == 0 {
			return None;
		}
		let aligned = (self.ceiling / self.unit) * self.unit;
		(aligned > 0).then_some(aligned)
	}

	/// Computes the fresh volume allocation for restoring saved Layer data, or
	/// `None` if neither the full-headroom target nor ceiling-reduced headroom
	/// fits the uncompressed data and filesystem overhead.
	pub fn restore(&self, uncompressed: u64, peak: u64) -> Option<u64> {
		let max_aligned = self.max_aligned()?;
		if self.floor > max_aligned {
			return None;
		}
		let unit = u128::from(self.unit);
		let by_uncompressed = (u128::from(uncompressed) * 3).div_ceil(2);
		let by_peak = (u128::from(peak) * 5).div_ceil(4);
		let raw_target = u128::from(self.floor).max(by_uncompressed).max(by_peak);
		let aligned_target = raw_target.div_ceil(unit) * unit;
		let max_128 = u128::from(max_aligned);
		if aligned_target <= max_128 {
			return u64::try_from(aligned_target).ok();
		}
		let overhead = u128::from(uncompressed).div_ceil(RESTORE_OVERHEAD_DENOMINATOR);
		if u128::from(uncompressed) + overhead <= max_128 {
			Some(max_aligned)
		} else {
			None
		}
	}

	/// Computes the next total allocation size in whole `unit`s when `sample`
	/// requires growth and pool `free` capacity permits an increase within
	/// `ceiling`. Returns `None` if the sample is invalid, growth is not
	/// needed, or no positive whole-unit increase is feasible.
	pub fn grow(&self, current: u64, free: u64, sample: Sample) -> Option<u64> {
		if !sample.valid() || !sample.needs_growth() {
			return None;
		}
		let max_aligned = self.max_aligned()?;
		if current >= max_aligned {
			return None;
		}
		let unit = u128::from(self.unit);
		let current_128 = u128::from(current);
		let max_128 = u128::from(max_aligned);

		let projected_use = match sample.prior_used {
			Some(prior) if sample.elapsed_secs > 0 => {
				let delta = u128::from(sample.used.saturating_sub(prior));
				let added =
					(delta * PROJECTION_HORIZON_SECS).div_ceil(u128::from(sample.elapsed_secs));
				u128::from(sample.used) + added
			}
			_ => u128::from(sample.used),
		};

		let by_current = (current_128 * 3).div_ceil(2);
		let by_projected = (projected_use * 5).div_ceil(4);
		let raw_target = by_current.max(by_projected);
		let aligned_target = raw_target.div_ceil(unit) * unit;
		let capped_target = aligned_target.min(max_128);

		let max_feasible = ((current_128 + u128::from(free)) / unit) * unit;
		let next = capped_target.min(max_feasible);
		if next <= current_128 {
			return None;
		}
		u64::try_from(next).ok()
	}
}

/// Filesystem measurement of a mounted Task Layer computed from now and a
/// 30-second lookback observation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
	pub capacity: u64,
	pub used: u64,
	pub available: u64,
	pub prior_used: Option<u64>,
	pub elapsed_secs: u64,
}

impl Sample {
	/// Returns whether the measurement has positive capacity and consistent bounds.
	pub fn valid(&self) -> bool {
		self.capacity > 0 && self.used <= self.capacity && self.available <= self.capacity
	}

	/// Predicted seconds until writable space is exhausted at the observed net
	/// growth rate, or `u64::MAX` when no positive rate is available.
	pub fn exhaustion_secs(&self) -> u64 {
		if !self.valid() || self.elapsed_secs == 0 {
			return u64::MAX;
		}
		let Some(prior) = self.prior_used else {
			return u64::MAX;
		};
		let delta = self.used.saturating_sub(prior);
		if delta == 0 {
			return u64::MAX;
		}
		let secs = (u128::from(self.available) * u128::from(self.elapsed_secs)) / u128::from(delta);
		u64::try_from(secs).unwrap_or(u64::MAX)
	}

	/// Returns whether usage reaches 70% of capacity or writable space/rate is urgent.
	pub fn needs_growth(&self) -> bool {
		self.valid()
			&& (self.urgent() || u128::from(self.used) * 10 >= u128::from(self.capacity) * 7)
	}

	/// Returns whether writable space is at or below 512 MiB or exhaustion is
	/// predicted within 60 seconds, requiring writes to hold when growth cannot
	/// provide room. A filesystem under 1.5 GiB holds at a third of its capacity.
	pub fn urgent(&self) -> bool {
		self.valid()
			&& (self.available <= URGENT_AVAILABLE_BYTES.min(self.capacity / 3)
				|| self.exhaustion_secs() <= URGENT_EXHAUSTION_SECS)
	}

	/// Returns whether this measurement satisfies the resume criteria (more than
	/// 768 MiB writable and no predicted exhaustion within 120 seconds). A
	/// filesystem under 1.5 GiB resumes above half its capacity, so a small
	/// fixed volume that held can still resume once files are deleted.
	pub fn recovered(&self) -> bool {
		self.valid()
			&& self.available > RECOVERED_AVAILABLE_BYTES.min(self.capacity / 2)
			&& self.exhaustion_secs() > RECOVERED_EXHAUSTION_SECS
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ItemPeak {
	item: String,
	peak: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct LowWindow {
	started_at: i64,
	max_peak: u64,
	items: Vec<ItemPeak>,
}

/// Bounded per-(Work Queue, Participant) usage history used to choose the
/// starting size of the next fresh Task Layer volume.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct History {
	next_start: Option<u64>,
	recent_items: Vec<ItemPeak>,
	low_window: Option<LowWindow>,
}

impl History {
	/// Returns the starting allocation size (in bytes) for the next fresh volume.
	pub fn start(&self, policy: Policy) -> u64 {
		let Some(max_aligned) = policy.max_aligned() else {
			return policy.start.min(policy.ceiling);
		};
		let min_bound = policy.floor.min(max_aligned);
		self.next_start
			.unwrap_or(policy.start)
			.clamp(min_bound, max_aligned)
	}

	/// Records an observation for `item` at `now` (seconds) under `policy`.
	pub fn observe(
		&mut self,
		policy: Policy,
		item: &str,
		now: i64,
		used: Option<u64>,
		pending: bool,
	) {
		let Some(max_aligned) = policy.max_aligned() else {
			return;
		};
		let min_bound = policy.floor.min(max_aligned);
		let current_start = self.start(policy);

		let Some(used_bytes) = used else {
			self.low_window = None;
			return;
		};

		let item_peak = record_item_peak(&mut self.recent_items, item, used_bytes);

		if pending {
			self.low_window = None;
		}

		if u128::from(item_peak) * 5 >= u128::from(current_start) * 4 {
			let unit = u128::from(policy.unit);
			let target = (u128::from(item_peak) * 3).div_ceil(2);
			let aligned = (target.div_ceil(unit) * unit).min(u128::from(max_aligned));
			let raised = u64::try_from(aligned)
				.unwrap_or(max_aligned)
				.clamp(min_bound, max_aligned);
			if raised > current_start {
				self.next_start = Some(raised);
			}
			self.low_window = None;
			return;
		}

		if pending {
			return;
		}

		if u128::from(item_peak) * 2 >= u128::from(current_start) {
			self.low_window = None;
			return;
		}

		let window = self.low_window.get_or_insert_with(|| LowWindow {
			started_at: now,
			max_peak: item_peak,
			items: Vec::new(),
		});
		window.max_peak = window.max_peak.max(item_peak);
		record_item_peak(&mut window.items, item, item_peak);

		if i128::from(now) - i128::from(window.started_at) < LOW_WINDOW_SECS
			|| window.items.len() < MIN_LOW_ITEMS
		{
			return;
		}

		if current_start <= min_bound {
			return;
		}

		let unit = u128::from(policy.unit);
		let current_128 = u128::from(current_start);
		let eighty_pct = (current_128 * 4).div_ceil(5);
		let rounded_step = eighty_pct.div_ceil(unit) * unit;
		let stepped = if rounded_step >= current_128 {
			current_128.saturating_sub(unit)
		} else {
			rounded_step
		};

		let headroom = (u128::from(window.max_peak) * 5).div_ceil(4);
		let headroom_aligned = headroom.div_ceil(unit) * unit;
		let lower_bound = u128::from(min_bound).max(headroom_aligned);
		let reduced = stepped.max(lower_bound).min(current_128);
		let reduced_u64 = u64::try_from(reduced).unwrap_or(current_start);

		if reduced_u64 < current_start {
			self.next_start = Some(reduced_u64);
			self.low_window = None;
		}
	}
}

fn record_item_peak(items: &mut Vec<ItemPeak>, item: &str, used: u64) -> u64 {
	if let Some(index) = items.iter().position(|entry| entry.item == item) {
		let mut entry = items.remove(index);
		entry.peak = entry.peak.max(used);
		let peak = entry.peak;
		items.push(entry);
		peak
	} else {
		if items.len() >= MAX_RECENT_ITEMS {
			items.remove(0);
		}
		items.push(ItemPeak {
			item: item.to_owned(),
			peak: used,
		});
		used
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn policy_new_respects_provider_minimum_unit_and_ceiling() {
		assert_eq!(
			Policy::new(GIB, 2 * GIB, 20 * GIB, 0, GIB),
			Some(Policy::default())
		);
		assert_eq!(Policy::new(GIB, 2 * GIB, 20 * GIB, 0, 0), None);
		assert_eq!(Policy::new(GIB, 2 * GIB, 0, 0, GIB), None);
		assert_eq!(Policy::new(GIB, 2 * GIB, 512 * MIB, 0, GIB), None);
		assert_eq!(Policy::new(GIB, 2 * GIB, 20 * GIB, 21 * GIB, GIB), None);
		assert_eq!(Policy::new(GIB, 2 * GIB, 1500 * MIB, 1200 * MIB, GIB), None);

		let raised = Policy::new(GIB, 2 * GIB, 20 * GIB, 1500 * MIB, GIB).unwrap();
		assert_eq!(raised.floor, 2 * GIB);
		assert_eq!(raised.start, 2 * GIB);

		let clamped = Policy::new(GIB, 2 * GIB, 1500 * MIB, 512 * MIB, GIB).unwrap();
		assert_eq!(clamped.floor, GIB);
		assert_eq!(clamped.start, GIB);
		assert_eq!(clamped.ceiling, 1500 * MIB);

		let zero_floor = Policy::new(0, 0, 5 * GIB, 0, GIB).unwrap();
		assert_eq!(zero_floor.floor, GIB);
		assert_eq!(zero_floor.start, GIB);

		// Overflow safety on u64::MAX rounding.
		assert_eq!(Policy::new(u64::MAX, u64::MAX, u64::MAX, 0, 2), None);
		let max_clamped = Policy::new(1, u64::MAX, u64::MAX, 0, 2).unwrap();
		assert_eq!(max_clamped.floor, 2);
		assert_eq!(max_clamped.start, u64::MAX - 1);
	}

	#[test]
	fn policy_restore_sizes_headroom_reduces_at_ceiling_and_defers_overflow() {
		let policy = Policy::default();
		assert_eq!(policy.restore(0, 0), Some(GIB));
		assert_eq!(policy.restore(GIB, GIB), Some(2 * GIB));
		assert_eq!(policy.restore(4 * GIB, 8 * GIB), Some(10 * GIB));
		// 14 GiB * 1.5 = 21 GiB > 20 GiB ceiling, but data + overhead fits in 20 GiB.
		assert_eq!(policy.restore(14 * GIB, 16 * GIB), Some(20 * GIB));
		assert_eq!(policy.restore(18 * GIB, 18 * GIB), Some(20 * GIB));
		// Data + filesystem overhead cannot fit at ceiling.
		assert_eq!(policy.restore(19 * GIB, 19 * GIB), None);
		assert_eq!(policy.restore(20 * GIB, 20 * GIB), None);
		assert_eq!(policy.restore(21 * GIB, 21 * GIB), None);
		assert_eq!(policy.restore(u64::MAX, u64::MAX), None);
	}

	#[test]
	fn sample_valid_exhaustion_growth_urgent_and_recovered_boundaries() {
		assert!(!Sample::default().valid());
		assert_eq!(Sample::default().exhaustion_secs(), u64::MAX);
		assert!(!Sample::default().needs_growth());
		assert!(!Sample::default().urgent());
		assert!(!Sample::default().recovered());

		let invalid_used = Sample {
			capacity: GIB,
			used: GIB + 1,
			available: 0,
			prior_used: None,
			elapsed_secs: 0,
		};
		assert!(!invalid_used.valid());
		assert!(!invalid_used.urgent());

		let invalid_avail = Sample {
			capacity: GIB,
			used: 0,
			available: GIB + 1,
			prior_used: None,
			elapsed_secs: 0,
		};
		assert!(!invalid_avail.valid());
		assert!(!invalid_avail.recovered());

		// 70% capacity threshold boundary without lookback.
		let below_70 = Sample {
			capacity: 10 * GIB,
			used: 7 * GIB - 1,
			available: 3 * GIB + 1,
			prior_used: None,
			elapsed_secs: 0,
		};
		assert!(below_70.valid());
		assert_eq!(below_70.exhaustion_secs(), u64::MAX);
		assert!(!below_70.needs_growth());
		assert!(!below_70.urgent());
		assert!(below_70.recovered());

		let at_70 = Sample {
			used: 7 * GIB,
			available: 3 * GIB,
			..below_70
		};
		assert!(at_70.needs_growth());
		assert!(!at_70.urgent());

		// 512 MiB urgent boundary.
		let at_512 = Sample {
			capacity: 10 * GIB,
			used: 2 * GIB,
			available: 512 * MIB,
			prior_used: Some(2 * GIB),
			elapsed_secs: 30,
		};
		assert_eq!(at_512.exhaustion_secs(), u64::MAX);
		assert!(at_512.urgent());
		assert!(at_512.needs_growth());

		let above_512 = Sample {
			available: 512 * MIB + 1,
			..at_512
		};
		assert!(!above_512.urgent());
		assert!(!above_512.needs_growth());

		// 60s exhaustion boundary: 10 MiB/s => 600 MiB -> 60s, 610 MiB -> 61s.
		let exhaust_60 = Sample {
			capacity: 10 * GIB,
			used: 2 * GIB,
			available: 600 * MIB,
			prior_used: Some(2 * GIB - 300 * MIB),
			elapsed_secs: 30,
		};
		assert_eq!(exhaust_60.exhaustion_secs(), 60);
		assert!(exhaust_60.urgent());
		assert!(exhaust_60.needs_growth());

		let exhaust_61 = Sample {
			available: 610 * MIB,
			..exhaust_60
		};
		assert_eq!(exhaust_61.exhaustion_secs(), 61);
		assert!(!exhaust_61.urgent());
		assert!(!exhaust_61.needs_growth());

		// 768 MiB / 120s recovery boundaries: 10 MiB/s.
		let at_768 = Sample {
			capacity: 10 * GIB,
			used: 2 * GIB,
			available: 768 * MIB,
			prior_used: None,
			elapsed_secs: 0,
		};
		assert!(!at_768.recovered());

		let exhaust_120 = Sample {
			capacity: 10 * GIB,
			used: 2 * GIB,
			available: 1200 * MIB,
			prior_used: Some(2 * GIB - 300 * MIB),
			elapsed_secs: 30,
		};
		assert_eq!(exhaust_120.exhaustion_secs(), 120);
		assert!(!exhaust_120.recovered());

		let exhaust_121 = Sample {
			available: 1210 * MIB,
			..exhaust_120
		};
		assert_eq!(exhaust_121.exhaustion_secs(), 121);
		assert!(exhaust_121.recovered());

		// A 512 MiB filesystem holds at a third and resumes above half its
		// capacity, so emptying it can release a hold.
		let small = Sample {
			capacity: 512 * MIB,
			used: 512 * MIB - 171 * MIB,
			available: 171 * MIB,
			prior_used: None,
			elapsed_secs: 0,
		};
		assert!(!small.urgent());
		let small_low = Sample {
			used: small.used + MIB,
			available: 170 * MIB,
			..small
		};
		assert!(small_low.urgent());
		assert!(!small_low.recovered());
		let small_half = Sample {
			used: 256 * MIB,
			available: 256 * MIB,
			..small
		};
		assert!(!small_half.recovered());
		let small_empty = Sample {
			used: 0,
			available: 500 * MIB,
			..small
		};
		assert!(!small_empty.urgent());
		assert!(small_empty.recovered());

		// Net decrease treats rate as zero.
		let decreasing = Sample {
			capacity: 10 * GIB,
			used: 2 * GIB,
			available: 8 * GIB,
			prior_used: Some(3 * GIB),
			elapsed_secs: 30,
		};
		assert_eq!(decreasing.exhaustion_secs(), u64::MAX);
		assert!(decreasing.recovered());

		// Overflow safety at u64::MAX.
		let huge = Sample {
			capacity: u64::MAX,
			used: u64::MAX / 2,
			available: u64::MAX / 2,
			prior_used: Some(u64::MAX / 2 - 1),
			elapsed_secs: 30,
		};
		assert_eq!(huge.exhaustion_secs(), u64::MAX);
		assert!(huge.recovered());
	}

	#[test]
	fn policy_grow_matches_adr_example_and_handles_limits_and_overflow() {
		let policy = Policy::default();
		let sample = Sample {
			capacity: 8 * GIB,
			used: 6 * GIB,
			available: 2 * GIB,
			prior_used: Some(4 * GIB),
			elapsed_secs: 30,
		};
		assert_eq!(policy.grow(8 * GIB, 10 * GIB, sample), Some(13 * GIB));
		assert_eq!(policy.grow(8 * GIB, 2 * GIB, sample), Some(10 * GIB));
		assert_eq!(policy.grow(8 * GIB, GIB - 1, sample), None);
		assert_eq!(policy.grow(20 * GIB, 10 * GIB, sample), None);

		let unaligned_ceiling = Policy::new(GIB, 2 * GIB, 11 * GIB + 512 * MIB, 0, GIB).unwrap();
		assert_eq!(
			unaligned_ceiling.grow(8 * GIB, 10 * GIB, sample),
			Some(11 * GIB)
		);

		let no_growth = Sample {
			capacity: 8 * GIB,
			used: 2 * GIB,
			available: 6 * GIB,
			prior_used: Some(2 * GIB),
			elapsed_secs: 30,
		};
		assert_eq!(policy.grow(8 * GIB, 10 * GIB, no_growth), None);
		assert_eq!(policy.grow(8 * GIB, 10 * GIB, Sample::default()), None);

		let max_policy = Policy::new(1, 2, u64::MAX, 0, 1).unwrap();
		let max_sample = Sample {
			capacity: u64::MAX,
			used: u64::MAX - 10,
			available: 10,
			prior_used: Some(u64::MAX - 20),
			elapsed_secs: 30,
		};
		assert_eq!(
			max_policy.grow(u64::MAX - 10, u64::MAX, max_sample),
			Some(u64::MAX)
		);
		assert_eq!(max_policy.grow(u64::MAX, u64::MAX, max_sample), None);
	}

	#[test]
	fn history_handles_fast_raise_resets_distinct_items_and_step_downs() {
		let policy = Policy::default();
		let mut history = History::default();
		assert_eq!(history.start(policy), 2 * GIB);

		// Below 80% of 2 GiB (1638.4 MiB): no raise.
		history.observe(policy, "a", 0, Some(1600 * MIB), false);
		assert_eq!(history.start(policy), 2 * GIB);

		// At >= 80% of 2 GiB, even while pending: fast raise to 1.5x peak (rounded up to 3 GiB).
		history.observe(policy, "a", 10, Some(1639 * MIB), true);
		assert_eq!(history.start(policy), 3 * GIB);

		// Same item "a" later emits a small sample: its peak is still 1639 MiB (>= 1.5 GiB half),
		// so it does not count as low use.
		history.observe(policy, "a", 20, Some(100 * MIB), false);

		// Distinct low items start the 10-minute window.
		history.observe(policy, "b", 30, Some(200 * MIB), false);
		history.observe(policy, "c", 40, Some(200 * MIB), false);
		// Missing measurement resets the window.
		history.observe(policy, "d", 50, None, false);

		// Restart after reset: needs full 600s and 3 distinct items.
		history.observe(policy, "e", 100, Some(200 * MIB), false);
		history.observe(policy, "f", 200, Some(200 * MIB), false);
		history.observe(policy, "g", 699, Some(200 * MIB), false);
		assert_eq!(history.start(policy), 3 * GIB);

		// Pending also resets the low window.
		history.observe(policy, "h", 700, Some(200 * MIB), true);
		assert_eq!(history.start(policy), 3 * GIB);

		// Clean 10-minute low window with 3 distinct items reduces 3 GiB -> 2 GiB.
		history.observe(policy, "i", 800, Some(200 * MIB), false);
		history.observe(policy, "j", 900, Some(200 * MIB), false);
		history.observe(policy, "k", 1400, Some(200 * MIB), false);
		assert_eq!(history.start(policy), 2 * GIB);

		// Subsequent step-down from 2 GiB -> 1 GiB (one-unit fallback) requires a new 10m window.
		history.observe(policy, "l", 1410, Some(200 * MIB), false);
		history.observe(policy, "m", 1420, Some(200 * MIB), false);
		history.observe(policy, "n", 2009, Some(200 * MIB), false);
		assert_eq!(history.start(policy), 2 * GIB);
		history.observe(policy, "n", 2010, Some(200 * MIB), false);
		assert_eq!(history.start(policy), GIB);
	}

	#[test]
	fn history_enforces_headroom_20_percent_step_bounded_items_and_extremes() {
		let policy = Policy::new(GIB, 10 * GIB, 20 * GIB, 0, GIB).unwrap();
		let mut history = History::default();

		// 10 GiB -> 8 GiB (20% step) while preserving 25% headroom above 2 GiB peak.
		history.observe(policy, "1", 0, Some(2 * GIB), false);
		history.observe(policy, "2", 10, Some(2 * GIB), false);
		history.observe(policy, "3", 600, Some(2 * GIB), false);
		assert_eq!(history.start(policy), 8 * GIB);

		// Peaks of 3.9 GiB (< 4 GiB half of 8 GiB) require 1.25 * 3.9 = 4.875 -> 5 GiB headroom,
		// so 8 GiB steps down by 20% (6.4 -> 7 GiB) cleanly.
		history.observe(policy, "4", 700, Some(3900 * MIB), false);
		history.observe(policy, "5", 710, Some(100 * MIB), false);
		history.observe(policy, "6", 1300, Some(100 * MIB), false);
		assert_eq!(history.start(policy), 7 * GIB);

		// At 2 GiB start with 900 MiB peak (< 1 GiB half), 25% headroom is 1125 MiB -> 2 GiB,
		// so reduction is blocked.
		let small = Policy::default();
		let mut blocked = History::default();
		blocked.observe(small, "x", i64::MIN, Some(900 * MIB), false);
		blocked.observe(small, "y", i64::MIN + 10, Some(100 * MIB), false);
		blocked.observe(small, "z", i64::MAX, Some(100 * MIB), false);
		assert_eq!(blocked.start(small), 2 * GIB);

		// Bounded recent items across many distinct items, plus serialization round-trip.
		let mut many = History::default();
		for idx in 0..40 {
			let name = format!("item-{idx}");
			many.observe(policy, &name, idx * 20, Some(100 * MIB), false);
		}
		assert_eq!(many.recent_items.len(), MAX_RECENT_ITEMS);
		assert_eq!(many.start(policy), 8 * GIB);

		let encoded = serde_json::to_string(&many).unwrap();
		let decoded: History = serde_json::from_str(&encoded).unwrap();
		assert_eq!(decoded, many);
	}
}
