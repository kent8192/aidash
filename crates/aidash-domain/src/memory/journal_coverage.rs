//! Range coverage from successfully extracted partitions of one Run's Journal.
use std::{
	collections::{BTreeMap, BTreeSet},
	ops::RangeInclusive,
};

#[derive(Debug)]
pub struct CompletedPart<'a> {
	pub from: u64,
	pub through: u64,
	pub digest: &'a str,
	pub max_part_bytes: usize,
	pub part_count: usize,
	pub part: usize,
}

/// Disjoint, ordered inclusive ranges. Coverage is scoped to one Run and bank.
#[derive(Debug, Default)]
pub struct Coverage(Vec<RangeInclusive<u64>>);

impl Coverage {
	pub fn from_parts<'a>(parts: impl IntoIterator<Item = CompletedPart<'a>>) -> Self {
		let mut versions = BTreeMap::<_, BTreeSet<usize>>::new();
		for part in parts {
			if part.from == 0
				|| part.from > part.through
				|| part.digest.is_empty()
				|| part.part >= part.part_count
			{
				continue;
			}
			versions
				.entry((
					part.from,
					part.through,
					part.digest,
					part.max_part_bytes,
					part.part_count,
				))
				.or_default()
				.insert(part.part);
		}
		let mut covered: Vec<RangeInclusive<u64>> = Vec::new();
		for ((from, through, _, _, part_count), parts) in versions {
			if parts.len() != part_count {
				continue;
			}
			if let Some(last) = covered.last_mut()
				&& from <= last.end().saturating_add(1)
			{
				*last = *last.start()..=through.max(*last.end());
			} else {
				covered.push(from..=through);
			}
		}
		Self(covered)
	}

	pub(super) fn covers(&self, seq: u64) -> bool {
		let index = self.0.partition_point(|range| *range.end() < seq);
		self.0.get(index).is_some_and(|range| range.contains(&seq))
	}

	/// Returns gaps within an inclusive, retained source range.
	pub fn uncovered(&self, range: RangeInclusive<u64>) -> Vec<RangeInclusive<u64>> {
		let mut gaps = Vec::new();
		let (mut from, through) = range.into_inner();
		for covered in &self.0 {
			if *covered.end() < from {
				continue;
			}
			if *covered.start() > through {
				break;
			}
			if *covered.start() > from {
				gaps.push(from..=covered.start() - 1);
			}
			if *covered.end() >= through {
				return gaps;
			}
			from = covered.end() + 1;
		}
		if from <= through {
			gaps.push(from..=through);
		}
		gaps
	}
}

#[cfg(test)]
mod tests {
	use super::{CompletedPart, Coverage};

	#[test]
	fn coverage_requires_every_part_of_the_same_version() {
		let receipt = |from, through, digest, part_count, part| CompletedPart {
			from,
			through,
			digest,
			max_part_bytes: 16384,
			part_count,
			part,
		};
		let coverage = Coverage::from_parts([
			receipt(2, 4, "initial", 2, 0),
			receipt(2, 4, "initial", 2, 0),
			receipt(2, 4, "changed", 2, 1),
			receipt(5, 7, "complete", 2, 0),
			receipt(5, 7, "complete", 2, 1),
			receipt(7, 9, "adjacent", 1, 0),
		]);
		assert_eq!(coverage.uncovered(1..=10), vec![1..=4, 10..=10]);
		assert!(coverage.uncovered(6..=9).is_empty());
		assert!(coverage.covers(7));
		assert!(!coverage.covers(4));
	}
}
