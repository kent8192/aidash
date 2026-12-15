//! Evidence for Native prompt caching (ADR 0203). This module accepts measured
//! token intervals only. Serialized lengths and estimates never become tokens.

pub mod report;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

pub const DETAIL_DAYS: i64 = 30;
pub const DAILY_DAYS: i64 = 180;

#[derive(
	Clone,
	Copy,
	Debug,
	Default,
	Eq,
	PartialEq,
	Ord,
	PartialOrd,
	Serialize,
	Deserialize,
	schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "NativeCacheCause")]
pub enum Cause {
	Initial,
	NewInput,
	HeadRebase,
	Compaction,
	ImageCompaction,
	Authorization,
	RouteChange,
	CompatibilityFallback,
	KeyRotation,
	UnexpectedHead,
	UnexpectedHistory,
	UnexpectedRouting,
	ProviderMiss,
	#[default]
	Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Section {
	Instructions,
	Tools,
	CapabilityIndex,
	Skills,
	History,
	Route,
}

/// No free text is permitted in a witness. Key material, prompts, raw routing
/// ids and provider responses never enter this representation.
pub type Mac = [u8; 32];

/// Memory calls share an accounting purpose. Each independent instruction
/// contract has its own chain of cache comparisons within a Run.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryRole {
	Closing,
	Consolidate,
	Extract,
	ExtractVersionedSource,
	Derive,
	Rerank,
	Reflect,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seal {
	pub bytes: u64,
	pub digest: Mac,
}

/// Separate seals let us prove the unaffected head after a justified rewrite.
/// The history seal ends before the mutable tail, even when the tail grows.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
	pub key_version: u32,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub memory_role: Option<MemoryRole>,
	/// Pinned by admission before the adapter constructs the payload.
	#[serde(default)]
	pub input_format: Option<super::InputFormat>,
	pub route: Mac,
	pub session: Mac,
	pub instructions: Seal,
	/// The stable beginning of the instruction text through the Agent and Duty.
	#[serde(default)]
	pub prologue: Seal,
	pub tools: Seal,
	/// On head-rebuild routes the first offload can append Journal
	/// definitions here. No exemption remains after their admission.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub before_journal: Option<Seal>,
	pub capability_index: Mac,
	pub skills: Mac,
	pub initial: Seal,
	pub history: Seal,
	/// End of the text history before its first replayed image or audio item.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub before_media: Option<Seal>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub unavailable_media: Option<Mac>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub unsupported_media: Option<Mac>,
	pub tail_bytes: u64,
	pub tail_digest: Mac,
	pub summary_bytes: u64,
	pub compactions: u64,
	pub generation: u64,
	pub media_epoch: u64,
	pub fallback: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
	pub previous: Option<Uuid>,
	pub elapsed_ms: Option<u64>,
	pub cause: Cause,
	pub divergence: Option<Section>,
	pub required_bytes: Option<u64>,
	pub preserved_bytes: Option<u64>,
	/// An exact mismatch is decisive even when its byte position is unknown.
	pub violation: bool,
	/// The entire submitted input, including its mutable end, matched.
	pub identical_input: bool,
	pub eligible_tokens: Option<u64>,
	pub reused_tokens: Option<u64>,
	pub lost_tokens: Option<u64>,
	pub uncertain_output_tokens: Option<u64>,
	pub input_upper_bound: Option<u64>,
	pub eligible_upper_bound: Option<u64>,
	pub pre_dispatch_rejection: bool,
}

impl Evidence {
	/// An aggregate hit count does not identify the cached range. It proves
	/// attribution for a repeated identical input, or when all input (or
	/// none of it) was read from cache. Partial reads on a changed request
	/// still require provider range evidence.
	pub fn with_usage(&mut self, input: Option<u64>, read: Option<u64>) {
		let Some(read) = read else {
			return;
		};
		if input.is_some_and(|input| read > input) {
			return;
		}
		if read == 0 {
			self.reused_tokens = Some(0);
		} else if !self.violation
			&& self.cause == Cause::NewInput
			&& self.preserved_bytes.is_some()
			&& self.preserved_bytes == self.required_bytes
			&& let (Some(eligible), Some(input)) = (self.eligible_tokens, input)
		{
			if self.identical_input && eligible == input {
				self.reused_tokens = Some(read);
			} else if input == read && eligible <= input {
				self.reused_tokens = Some(eligible);
			}
		}
		if self.cause == Cause::NewInput
			&& !self.violation
			&& self.required_bytes.is_some_and(|n| n > 0)
			&& self.required_bytes == self.preserved_bytes
			&& matches!((self.reused_tokens,self.eligible_tokens),(Some(read),Some(eligible)) if read<eligible)
		{
			self.cause = Cause::ProviderMiss;
		}
	}
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Diagnostic {
	pub snapshot: Snapshot,
	pub evidence: Evidence,
}

/// Always selected through the Usage Record. A missing detail is a gap,
/// including when a lease was lost between dispatch and writing a diagnostic.
#[derive(Clone, Debug, Default)]
pub enum Previous {
	First,
	#[default]
	Gap,
	Known(Box<Baseline>),
}

#[derive(Clone, Debug)]
pub struct Baseline {
	pub attempt: Uuid,
	pub elapsed_ms: u64,
	pub snapshot: Snapshot,
	pub input: Option<u64>,
	pub output: Option<u64>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Counter {
	numerator: u64,
	denominator: u64,
	allowance: u64,
	unknown: u64,
	unbounded: bool,
	violation: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "NativeCacheVerdict")]
pub enum Verdict {
	Pass,
	Miss,
	Insufficient,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(rename = "NativeCacheRate")]
pub struct Rate {
	pub numerator: u64,
	pub denominator: u64,
	pub unknown: u64,
	pub rate: Option<f64>,
	pub lower_bound: Option<f64>,
	pub upper_bound: Option<f64>,
	pub verdict: Verdict,
}

impl Counter {
	fn observe(&mut self, numerator: Option<u64>, denominator: Option<u64>, bound: Option<u64>) {
		match (numerator, denominator) {
			(Some(n), Some(d)) if n <= d => {
				if let (Some(total_n), Some(total_d)) = (
					self.numerator.checked_add(n),
					self.denominator.checked_add(d),
				) {
					self.numerator = total_n;
					self.denominator = total_d;
				} else {
					self.unbounded = true;
					self.unknown += 1;
				}
			}
			(None, Some(0)) => (),
			_ => {
				self.unknown += 1;
				match denominator
					.or(bound)
					.and_then(|v| self.allowance.checked_add(v))
				{
					Some(value) => self.allowance = value,
					None => self.unbounded = true,
				}
			}
		}
	}

	fn merge(&mut self, other: &Self) {
		self.observe(Some(other.numerator), Some(other.denominator), None);
		self.unknown += other.unknown;
		self.unbounded |= other.unbounded;
		self.violation |= other.violation;
		if let Some(value) = self.allowance.checked_add(other.allowance) {
			self.allowance = value;
		} else {
			self.unbounded = true;
		}
	}

	pub fn report(&self, threshold: u8) -> Rate {
		let n = u128::from(self.numerator);
		let d = u128::from(self.denominator);
		let allowance = u128::from(self.allowance);
		let total = d + allowance;
		let target = total * u128::from(threshold);
		let bounded = !self.unbounded && total > 0;
		let verdict = if self.violation
			|| threshold == 100 && n < d
			|| bounded && (n + allowance) * 100 < target
		{
			Verdict::Miss
		} else if bounded && d > 0 && n * 100 >= target {
			Verdict::Pass
		} else {
			Verdict::Insufficient
		};
		Rate {
			numerator: self.numerator,
			denominator: self.denominator,
			unknown: self.unknown,
			rate: (self.unknown == 0 && d > 0).then(|| n as f64 / d as f64),
			lower_bound: bounded.then(|| n as f64 / total as f64),
			upper_bound: bounded.then(|| (n + allowance) as f64 / total as f64),
			verdict,
		}
	}
}

/// Additive counters for both live detail and expired daily groups. A caller
/// supplies each attempt exactly once, with the latest settled provider usage.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Totals {
	pub attempts: u64,
	pub diagnostics: u64,
	pub pre_dispatch_rejections: u64,
	pub hit: Counter,
	pub reuse: Counter,
	pub preservation: Counter,
	pub causes: BTreeMap<Cause, u64>,
	pub lost_tokens: BTreeMap<Cause, u64>,
	pub unknown_loss: u64,
	pub uncertain_output_tokens: u64,
	pub summary_bytes: u64,
}

impl Totals {
	pub fn observe(&mut self, input: Option<u64>, read: Option<u64>, evidence: Option<&Evidence>) {
		self.attempts += 1;
		self.diagnostics += u64::from(evidence.is_some());
		let mut measurement = evidence.cloned().unwrap_or_default();
		if evidence.is_some() {
			measurement.with_usage(input, read);
		}
		let e = &measurement;
		if e.pre_dispatch_rejection && input.is_none() && read.is_none() {
			self.pre_dispatch_rejections += 1;
			return;
		}
		self.hit.observe(read, input, e.input_upper_bound);
		self.reuse
			.observe(e.reused_tokens, e.eligible_tokens, e.eligible_upper_bound);
		self.preservation
			.observe(e.preserved_bytes, e.required_bytes, None);
		self.preservation.violation |= e.violation;
		*self.causes.entry(e.cause).or_default() += 1;
		self.uncertain_output_tokens = self
			.uncertain_output_tokens
			.saturating_add(e.uncertain_output_tokens.unwrap_or_default());
		if let Some(lost) = e.lost_tokens {
			let n = self.lost_tokens.entry(e.cause).or_default();
			*n = n.saturating_add(lost);
		} else if matches!(
			e.cause,
			Cause::Compaction | Cause::HeadRebase | Cause::ImageCompaction
		) {
			self.unknown_loss += 1;
		}
	}

	pub fn merge(&mut self, other: &Self) {
		self.attempts += other.attempts;
		self.diagnostics += other.diagnostics;
		self.pre_dispatch_rejections += other.pre_dispatch_rejections;
		self.hit.merge(&other.hit);
		self.reuse.merge(&other.reuse);
		self.preservation.merge(&other.preservation);
		self.unknown_loss += other.unknown_loss;
		self.uncertain_output_tokens = self
			.uncertain_output_tokens
			.saturating_add(other.uncertain_output_tokens);
		self.summary_bytes = self.summary_bytes.saturating_add(other.summary_bytes);
		for (cause, count) in &other.causes {
			*self.causes.entry(*cause).or_default() += count;
		}
		for (cause, count) in &other.lost_tokens {
			let n = self.lost_tokens.entry(*cause).or_default();
			*n = n.saturating_add(*count);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	fn widest_attempt_witness_fits_the_four_kib_detail_budget() {
		let digest = [u8::MAX; 32];
		let seal = Seal {
			bytes: u64::MAX,
			digest,
		};
		let maximum = Some(u64::MAX);
		let diagnostic = Diagnostic {
			snapshot: Snapshot {
				key_version: u32::MAX,
				memory_role: Some(MemoryRole::ExtractVersionedSource),
				input_format: Some(super::super::InputFormat::Responses),
				route: digest,
				session: digest,
				instructions: seal.clone(),
				prologue: seal.clone(),
				tools: seal.clone(),
				before_journal: Some(seal.clone()),
				capability_index: digest,
				skills: digest,
				initial: seal.clone(),
				history: seal.clone(),
				before_media: Some(seal),
				unavailable_media: Some(digest),
				unsupported_media: Some(digest),
				tail_bytes: u64::MAX,
				tail_digest: digest,
				summary_bytes: u64::MAX,
				compactions: u64::MAX,
				generation: u64::MAX,
				media_epoch: u64::MAX,
				fallback: false,
			},
			evidence: Evidence {
				previous: Some(Uuid::nil()),
				elapsed_ms: maximum,
				cause: Cause::CompatibilityFallback,
				divergence: Some(Section::CapabilityIndex),
				required_bytes: maximum,
				preserved_bytes: maximum,
				violation: false,
				identical_input: false,
				eligible_tokens: maximum,
				reused_tokens: maximum,
				lost_tokens: maximum,
				uncertain_output_tokens: maximum,
				input_upper_bound: maximum,
				eligible_upper_bound: maximum,
				pre_dispatch_rejection: false,
			},
		};
		let bytes = serde_json::to_vec(&diagnostic).unwrap().len();
		assert!(bytes <= 4096, "diagnostic grew to {bytes} bytes");
	}

	#[rstest]
	#[case(true, 20000, 6000, Some(6000), Cause::ProviderMiss)]
	#[case(false, 22000, 6000, None, Cause::NewInput)]
	#[case(false, 22000, 22000, Some(20000), Cause::NewInput)]
	#[case(false, 22000, 0, Some(0), Cause::ProviderMiss)]
	fn reads_are_attributed_only_with_range_evidence(
		#[case] identical_input: bool,
		#[case] input: u64,
		#[case] read: u64,
		#[case] expected: Option<u64>,
		#[case] cause: Cause,
	) {
		let mut e = Evidence {
			cause: Cause::NewInput,
			required_bytes: Some(100),
			preserved_bytes: Some(100),
			eligible_tokens: Some(20000),
			identical_input,
			..Default::default()
		};
		e.with_usage(Some(input), Some(read));
		assert_eq!((e.reused_tokens, e.cause), (expected, cause));
	}

	#[rstest]
	#[case(20_000, 6_000, 0.30)]
	#[case(12_000, 6_000, 0.50)]
	fn eligible_tokens_survive_an_unexpected_rewrite(
		#[case] eligible: u64,
		#[case] reads: u64,
		#[case] expected: f64,
	) {
		let mut totals = Totals::default();
		totals.observe(
			Some(21_000),
			Some(reads),
			Some(&Evidence {
				eligible_tokens: Some(eligible),
				reused_tokens: Some(reads),
				required_bytes: Some(90),
				preserved_bytes: Some(90),
				..Default::default()
			}),
		);
		assert_eq!(totals.reuse.report(99).rate, Some(expected));
		assert_eq!(totals.preservation.report(100).verdict, Verdict::Pass);
		assert_eq!(totals.hit.report(95).denominator, 21_000);
	}

	#[rstest]
	fn missing_usage_and_missing_diagnostics_do_not_pass() {
		let mut totals = Totals::default();
		assert_eq!(totals.hit.report(95).verdict, Verdict::Insufficient);
		assert_eq!(totals.hit.report(95).upper_bound, None);
		totals.observe(
			Some(100_000),
			Some(95_000),
			Some(&Evidence {
				required_bytes: Some(9_000_000),
				preserved_bytes: Some(8_999_999),
				..Default::default()
			}),
		);
		totals.observe(
			None,
			None,
			Some(&Evidence {
				input_upper_bound: Some(1_000),
				..Default::default()
			}),
		);
		assert_eq!(
			totals.hit.report(95).lower_bound,
			Some(95_000.0 / 101_000.0)
		);
		assert_eq!(totals.hit.report(95).verdict, Verdict::Insufficient);
		assert_eq!(
			totals.hit.report(95).upper_bound,
			Some(96_000.0 / 101_000.0)
		);
		totals.observe(None, None, None);
		assert_eq!(totals.hit.report(95).lower_bound, None);
		assert_eq!(totals.hit.report(95).upper_bound, None);
		assert_eq!(totals.preservation.report(100).verdict, Verdict::Miss);
		assert_eq!(totals.diagnostics, 2);
	}

	#[rstest]
	fn zero_reads_are_observed_and_rejection_needs_proof() {
		let mut totals = Totals::default();
		totals.observe(Some(20), Some(0), None);
		totals.observe(
			None,
			None,
			Some(&Evidence {
				pre_dispatch_rejection: true,
				..Default::default()
			}),
		);
		assert_eq!(totals.hit.report(95).rate, Some(0.0));
		assert_eq!(totals.attempts, 2);
		assert_eq!(totals.pre_dispatch_rejections, 1);
		assert_eq!(totals.reuse.report(99).verdict, Verdict::Insufficient);
	}
}
