//! Evidence for Native prompt caching (ADR 0203). This module accepts measured
//! token intervals only. Serialized lengths and estimates never become tokens.

pub mod report;
pub use crate::projection::PromptCacheTtl;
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
	#[serde(with = "digest")]
	pub digest: Mac,
}

// A snapshot contains several full HMACs. Keep the 4 KiB limit without
// truncating any of them, and accept seals persisted before this encoding.
mod digest {
	use super::Mac;
	use base64::{Engine, engine::general_purpose::STANDARD};
	use serde::{Deserialize, Deserializer, Serializer, de::Error};

	pub fn serialize<S: Serializer>(mac: &Mac, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.serialize_str(&STANDARD.encode(mac))
	}

	pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Mac, D::Error> {
		#[derive(Deserialize)]
		#[serde(untagged)]
		enum Stored {
			Encoded(String),
			Legacy(Mac),
		}
		match Stored::deserialize(deserializer)? {
			Stored::Legacy(mac) => Ok(mac),
			Stored::Encoded(text) => {
				let mut mac = [0; 32];
				if STANDARD.decode_slice(text, &mut mac) != Ok(mac.len()) {
					return Err(D::Error::custom("invalid cache seal"));
				}
				Ok(mac)
			}
		}
	}
}

/// One proof per retained image or audio anchor, up to the largest pilot.
/// A group sharing one wire item can prove only its first boundary.
pub type MediaBoundaries = [Option<MediaBoundary>; 8];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaState {
	Visible,
	Unavailable,
	Unsupported,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct MediaBoundary {
	pub anchor: Mac,
	pub state: MediaState,
	pub before: Option<Seal>,
}

// State tag, anchor HMAC, then an optional (big-endian length, prefix HMAC).
// The two lengths distinguish an unknown boundary from a zero-byte prefix.
// Base64 keeps all eight pairs of full HMACs inside the 4 KiB detail budget.
impl From<MediaBoundary> for String {
	fn from(value: MediaBoundary) -> Self {
		use base64::{Engine, engine::general_purpose::STANDARD};
		let mut data = [0; 73];
		data[0] = match value.state {
			MediaState::Visible => 0,
			MediaState::Unavailable => 1,
			MediaState::Unsupported => 2,
		};
		data[1..33].copy_from_slice(&value.anchor);
		if let Some(before) = value.before {
			data[33..41].copy_from_slice(&before.bytes.to_be_bytes());
			data[41..].copy_from_slice(&before.digest);
			STANDARD.encode(data)
		} else {
			STANDARD.encode(&data[..33])
		}
	}
}

impl TryFrom<String> for MediaBoundary {
	type Error = &'static str;

	fn try_from(encoded: String) -> Result<Self, Self::Error> {
		use base64::{Engine, engine::general_purpose::STANDARD};
		const INVALID: &str = "invalid cache media boundary";
		let mut data = [0; 73];
		let len = STANDARD
			.decode_slice(encoded, &mut data)
			.map_err(|_| INVALID)?;
		let before = match len {
			33 => None,
			73 => Some(Seal {
				bytes: u64::from_be_bytes(data[33..41].try_into().map_err(|_| INVALID)?),
				digest: data[41..].try_into().map_err(|_| INVALID)?,
			}),
			_ => return Err(INVALID),
		};
		let state = match data[0] {
			0 => MediaState::Visible,
			1 => MediaState::Unavailable,
			2 => MediaState::Unsupported,
			_ => return Err(INVALID),
		};
		Ok(Self {
			anchor: data[1..33].try_into().map_err(|_| INVALID)?,
			state,
			before,
		})
	}
}

/// Only the authorized selection can move the comparison boundary. These
/// fields come from the planner, never from content supplied to a judge.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum HistoryWindow {
	StandaloneSummary,
	ContinuedSummary { through: u64 },
	Goal { messages: u64, attachments: u64 },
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
	pub media: Option<Box<MediaBoundaries>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub unavailable_media: Option<Mac>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub unsupported_media: Option<Mac>,
	pub tail_bytes: u64,
	pub tail_digest: Mac,
	pub summary_bytes: u64,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub window: Option<HistoryWindow>,
	/// Whether this request ran under ADR 0211 isolated Independent Reading.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub isolated_reading: bool,
	pub compactions: u64,
	#[serde(default, skip_serializing_if = "is_zero_u64")]
	pub authorization_rewrites: u64,
	pub generation: u64,
	pub media_epoch: u64,
	pub fallback: bool,
	/// Skill source envelopes leave out their integrity pins (#2014). A
	/// witness written before then sealed the pinned rendering instead.
	#[serde(default)]
	pub public_skill_sources: bool,
}

/// How prompt caching applies to an Agent's requests on one model (ADR 0115).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheResolution {
	/// The route takes breakpoints and Aidash places them.
	Markers,
	/// The provider caches matching prefixes without breakpoints.
	ProviderAutomatic,
	/// The route is not known to cache this request.
	Unsupported,
	/// The Agent or the model definition turned Aidash's breakpoints off.
	Off,
}

/// The effective explicit prompt-cache TTL resolved for one attempt (ADR 0267).
#[derive(
	Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema,
)]
pub enum ResolvedCacheTtl {
	#[default]
	#[serde(rename = "5m")]
	FiveMinutes,
	#[serde(rename = "1h")]
	OneHour,
}

/// The caching decision of one attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheDecision {
	pub resolution: CacheResolution,
	/// Whether this request carried breakpoints. A `markers` attempt can go
	/// without them, as catch-up and media-deferral steps do.
	pub breakpoints: bool,
	/// Resolved explicit TTL when `breakpoints` is active (ADR 0267).
	/// Absent on non-marker routes, unmarked attempts, and legacy rows.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub cache_ttl: Option<ResolvedCacheTtl>,
}

fn is_zero_u64(value: &u64) -> bool {
	*value == 0
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
	/// Operating choices pinned by this Run. No Workspace, key or prompt material.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub features: Option<crate::projection::rollout::Features>,
	/// Absent on attempts no Agent made and on rows written before #2133.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub prompt_cache: Option<CacheDecision>,
	pub previous: Option<Uuid>,
	/// Settled input of the linked attempt at dispatch. Includes the mutable
	/// suffix and any later displaced input. Never includes prior output.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub previous_input_tokens: Option<u64>,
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
	/// A diagnostic can fill a missing rejection class, but a conflicting
	/// Usage Record invalidates the witness and its proposed token bounds.
	pub fn agrees_with_dispatch(
		&self,
		outcome: Option<&str>,
		class: Option<&str>,
		input: Option<u64>,
		read: Option<u64>,
	) -> bool {
		!self.pre_dispatch_rejection
			|| (outcome == Some("rejected")
				&& matches!(class, None | Some("not_dispatched"))
				&& input.is_none()
				&& read.is_none())
	}

	/// An aggregate hit count does not identify the cached range. It proves
	/// attribution for a repeated identical input, or when all input (or
	/// none of it) was read from cache. Partial reads on a changed request
	/// still require provider range evidence.
	pub fn with_usage(&mut self, input: Option<u64>, read: Option<u64>) {
		// An inconsistent attribution invalidates the reuse evidence. A
		// missing attribution alone still leaves a usable upper bound.
		if self
			.reused_tokens
			.is_some_and(|n| n > read.unwrap_or_default())
			|| matches!((input, read), (Some(size), Some(n)) if n > size)
		{
			self.reused_tokens = None;
			self.eligible_tokens = None;
			self.eligible_upper_bound = None;
			if self.cause == Cause::ProviderMiss {
				self.cause = Cause::Unknown;
			}
			return;
		}
		let Some(read) = read else {
			return;
		};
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
	/// Part of the allowance that could not have been read, even with
	/// perfect attribution. Older daily rows have no such proof.
	#[serde(default)]
	unread: u64,
	/// Of those unread tokens, the portion only bounded above. It need
	/// not occur in the denominator of the most optimistic observation.
	#[serde(default)]
	optional: u64,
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
		self.observe_capped(numerator, denominator, bound, None);
	}

	fn observe_capped(
		&mut self,
		numerator: Option<u64>,
		denominator: Option<u64>,
		bound: Option<u64>,
		read_cap: Option<u64>,
	) {
		if matches!((numerator, denominator), (Some(n), Some(d)) if n > d)
			|| bound.is_some_and(|limit| {
				numerator.is_some_and(|n| n > limit) || denominator.is_some_and(|d| d > limit)
			}) {
			// Conflicting measurements invalidate the proposed bound itself.
			self.unbounded = true;
			self.unknown += 1;
			return;
		}
		match (numerator, denominator) {
			(Some(n), Some(d)) => {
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
				let Some(size) = denominator.or(bound) else {
					self.unbounded = true;
					return;
				};
				let unread = size.saturating_sub(read_cap.unwrap_or(size));
				self.add_allowance(size, unread, if denominator.is_none() { unread } else { 0 });
			}
		}
	}

	fn add_allowance(&mut self, size: u64, unread: u64, optional: u64) {
		if optional > unread || unread > size {
			self.unbounded = true;
		} else if let Some(total) = self.allowance.checked_add(size) {
			// Both subsets fit whenever their combined enclosing allowance fits.
			self.allowance = total;
			self.unread += unread;
			self.optional += optional;
		} else {
			self.unbounded = true;
		}
	}

	fn merge(&mut self, other: &Self) {
		self.observe(Some(other.numerator), Some(other.denominator), None);
		self.unknown += other.unknown;
		self.unbounded |= other.unbounded;
		self.violation |= other.violation;
		self.add_allowance(other.allowance, other.unread, other.optional);
	}

	pub fn report(&self, threshold: u8) -> Rate {
		self.report_basis_points(u16::from(threshold) * 100)
	}

	fn report_basis_points(&self, threshold: u16) -> Rate {
		let n = u128::from(self.numerator);
		let d = u128::from(self.denominator);
		let allowance = u128::from(self.allowance);
		let total = d + allowance;
		let best_reads = n + allowance - u128::from(self.unread);
		let best_total = total - u128::from(self.optional);
		let target = total * u128::from(threshold);
		let bounded = !self.unbounded && total > 0;
		let verdict = if self.violation
			|| threshold == 10_000 && n < d
			|| bounded && best_reads * 10_000 < best_total * u128::from(threshold)
		{
			Verdict::Miss
		} else if bounded && d > 0 && n * 10_000 >= target {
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
			upper_bound: (bounded && best_total > 0).then(|| best_reads as f64 / best_total as f64),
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
	#[serde(default)]
	paired_reads: Option<Counter>,
	pub reuse: Counter,
	pub preservation: Counter,
	pub causes: BTreeMap<Cause, u64>,
	pub lost_tokens: BTreeMap<Cause, u64>,
	pub unknown_loss: u64,
	pub uncertain_output_tokens: u64,
	pub summary_bytes: u64,
	// Earlier rollups carried partial sums without their coverage. They
	// cannot certify a complete total when replayed by a newer reader.
	#[serde(default)]
	output_observations: u64,
	#[serde(default)]
	summary_observations: u64,
}

impl Totals {
	// A legacy rollup predates this counter. Even if its other rates are
	// complete, it cannot silently contribute zero to the new denominator.
	fn previous_input(&self) -> Counter {
		self.paired_reads
			.clone()
			.unwrap_or_else(|| self.legacy_pairs())
	}

	fn legacy_pairs(&self) -> Counter {
		let unknown = self.attempts.saturating_sub(self.pre_dispatch_rejections);
		Counter {
			unknown,
			unbounded: unknown != 0,
			..Default::default()
		}
	}

	pub fn observe(
		&mut self,
		input: Option<u64>,
		read: Option<u64>,
		evidence: Option<&Evidence>,
		summary_bytes: Option<u64>,
	) {
		let legacy = self.legacy_pairs();
		let pairs = self.paired_reads.get_or_insert(legacy);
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
		// A surplus on a single request cannot erase another pair's loss.
		// Reads are provider aggregates, not proof of which tokens were read.
		match (e.cause, e.previous, e.previous_input_tokens) {
			(Cause::Initial, None, None) => {}
			(Cause::Initial, _, _) | (_, None, _) | (_, _, None) => pairs.observe(None, None, None),
			(_, Some(_), Some(prior)) if !matches!((read,input),(Some(r), Some(i)) if r > i) => {
				// Even without a read count, the current input bounds how much
				// could have survived a rewrite.
				pairs.observe_capped(read.map(|n| n.min(prior)), Some(prior), None, input);
			}
			_ => pairs.observe(None, None, None),
		}
		self.reuse.observe_capped(
			e.reused_tokens,
			e.eligible_tokens,
			e.eligible_upper_bound,
			read,
		);
		self.preservation
			.observe(e.preserved_bytes, e.required_bytes, None);
		self.preservation.violation |= e.violation;
		*self.causes.entry(e.cause).or_default() += 1;
		// The first request has no preceding output. Every other request
		// needs an explicit count, including a measured zero.
		if e.cause == Cause::Initial {
			self.output_observations += 1;
		} else if let Some(tokens) = e.uncertain_output_tokens
			&& let Some(total) = self.uncertain_output_tokens.checked_add(tokens)
		{
			self.uncertain_output_tokens = total;
			self.output_observations += 1;
		}
		if let Some(bytes) = summary_bytes
			&& evidence.is_some()
			&& let Some(total) = self.summary_bytes.checked_add(bytes)
		{
			self.summary_bytes = total;
			self.summary_observations += 1;
		}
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
		let mut pairs = self.previous_input();
		pairs.merge(&other.previous_input());
		self.paired_reads = Some(pairs);
		self.attempts += other.attempts;
		self.diagnostics += other.diagnostics;
		self.pre_dispatch_rejections += other.pre_dispatch_rejections;
		self.hit.merge(&other.hit);
		self.reuse.merge(&other.reuse);
		self.preservation.merge(&other.preservation);
		self.unknown_loss += other.unknown_loss;
		if let Some(total) = self
			.uncertain_output_tokens
			.checked_add(other.uncertain_output_tokens)
		{
			self.uncertain_output_tokens = total;
			self.output_observations += other.output_observations;
		}
		if let Some(total) = self.summary_bytes.checked_add(other.summary_bytes) {
			self.summary_bytes = total;
			self.summary_observations += other.summary_observations;
		}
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
	fn daily_aggregates_store_counters_without_attempt_links() {
		let mut totals = Totals::default();
		let mut evidence = Evidence {
			previous: Some(Uuid::from_u128(42)),
			eligible_tokens: Some(10_000),
			reused_tokens: Some(9_600),
			required_bytes: Some(40_000),
			preserved_bytes: Some(40_000),
			uncertain_output_tokens: Some(100),
			..Default::default()
		};
		for i in 0..512 {
			evidence.cause = [Cause::NewInput, Cause::Compaction, Cause::HeadRebase][i % 3];
			evidence.lost_tokens = (evidence.cause != Cause::NewInput).then_some(200);
			totals.observe(Some(12_000), Some(9_600), Some(&evidence), Some(80));
		}
		let encoded = serde_json::to_string(&totals).unwrap();
		assert!(encoded.len() <= 4096);
		assert!(!encoded.contains(&evidence.previous.unwrap().to_string()));
		assert_eq!(serde_json::from_str::<Totals>(&encoded).unwrap(), totals);
		assert_eq!(totals.causes.values().sum::<u64>(), 512);
		assert_eq!(totals.lost_tokens[&Cause::Compaction], 171 * 200);
		assert_eq!(totals.summary_bytes, 512 * 80);
	}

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
				before_media: Some(seal.clone()),
				media: Some(Box::new(std::array::from_fn(|_| {
					Some(MediaBoundary {
						anchor: digest,
						state: MediaState::Unavailable,
						before: Some(seal.clone()),
					})
				}))),
				unavailable_media: Some(digest),
				unsupported_media: Some(digest),
				tail_bytes: u64::MAX,
				tail_digest: digest,
				summary_bytes: u64::MAX,
				window: Some(HistoryWindow::Goal {
					messages: u64::MAX,
					attachments: u64::MAX,
				}),
				isolated_reading: true,
				compactions: u64::MAX,
				authorization_rewrites: u64::MAX,
				generation: u64::MAX,
				media_epoch: u64::MAX,
				fallback: false,
				public_skill_sources: true,
			},
			evidence: Evidence {
				features: Some(crate::projection::rollout::Features {
					rendering: true,
					images: Some(crate::projection::rollout::ImageCap::Eight),
					on_demand_service_guidance: true,
					batch_image_eviction: true,
					compaction_tokens: std::num::NonZeroU32::new(u32::MAX),
					..Default::default()
				}),
				prompt_cache: Some(CacheDecision {
					resolution: CacheResolution::ProviderAutomatic,
					breakpoints: false,
					cache_ttl: Some(ResolvedCacheTtl::OneHour),
				}),
				previous: Some(Uuid::nil()),
				previous_input_tokens: maximum,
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
		let mut encoded = serde_json::to_value(&diagnostic).unwrap();
		assert_eq!(
			serde_json::from_value::<Diagnostic>(encoded.clone()).unwrap(),
			diagnostic
		);
		let mut legacy = encoded.clone();
		legacy["snapshot"].as_object_mut().unwrap().remove("media");
		legacy["snapshot"]
			.as_object_mut()
			.unwrap()
			.remove("authorization_rewrites");
		legacy["snapshot"]
			.as_object_mut()
			.unwrap()
			.remove("isolated_reading");
		legacy["snapshot"]["history"]["digest"] = serde_json::json!(digest);
		let restored = serde_json::from_value::<Diagnostic>(legacy.clone()).unwrap();
		assert!(restored.snapshot.media.is_none());
		assert_eq!(restored.snapshot.authorization_rewrites, 0);
		assert!(!restored.snapshot.isolated_reading);
		assert_eq!(restored.snapshot.history, diagnostic.snapshot.history);
		for invalid in ["AQI=", "invalid", &"A".repeat(44)] {
			legacy["snapshot"]["history"]["digest"] = serde_json::json!(invalid);
			assert!(serde_json::from_value::<Diagnostic>(legacy.clone()).is_err());
		}
		encoded["snapshot"]["media"][0] = serde_json::json!("c2VjcmV0");
		assert!(serde_json::from_value::<Diagnostic>(encoded).is_err());
		let unproven = MediaBoundary {
			anchor: digest,
			state: MediaState::Unsupported,
			before: None,
		};
		assert_eq!(
			MediaBoundary::try_from(String::from(unproven.clone())).unwrap(),
			unproven
		);
		let malformed =
			base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [255u8; 33]);
		assert!(MediaBoundary::try_from(malformed).is_err());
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
			None,
		);
		assert_eq!(totals.reuse.report(99).rate, Some(expected));
		assert_eq!(totals.preservation.report(100).verdict, Verdict::Pass);
		assert_eq!(totals.hit.report(95).denominator, 21_000);
	}

	#[rstest]
	fn observed_reads_bound_unknown_reuse_even_after_daily_rollup() {
		let mut day = Totals::default();
		day.observe(
			Some(21_000),
			Some(6_000),
			Some(&Evidence {
				eligible_tokens: Some(20_000),
				required_bytes: Some(40_000),
				preserved_bytes: Some(40_000),
				cause: Cause::NewInput,
				..Default::default()
			}),
			None,
		);
		let observed = day.reuse.report(99);
		assert_eq!(observed.rate, None);
		assert_eq!(observed.unknown, 1);
		assert_eq!(observed.lower_bound, Some(0.0));
		assert_eq!(observed.upper_bound, Some(0.3));
		assert_eq!(observed.verdict, Verdict::Miss);
		assert_eq!(day.preservation.report(100).verdict, Verdict::Pass);

		let saved = serde_json::to_vec(&day).unwrap();
		let mut combined = Totals::default();
		combined.merge(&serde_json::from_slice(&saved).unwrap());
		combined.observe(
			Some(5_000),
			Some(5_000),
			Some(&Evidence {
				eligible_tokens: Some(5_000),
				reused_tokens: Some(5_000),
				..Default::default()
			}),
			None,
		);
		let report = combined.reuse.report(99);
		assert_eq!(report.lower_bound, Some(5_000.0 / 25_000.0));
		assert_eq!(report.upper_bound, Some(11_000.0 / 25_000.0));
		assert_eq!(report.verdict, Verdict::Miss);
	}

	#[rstest]
	fn an_eligibility_limit_does_not_require_all_unread_tokens_to_be_eligible() {
		let mut bounded = Counter::default();
		bounded.observe_capped(None, None, Some(20_000), Some(6_000));
		let mut pooled = Counter::default();
		pooled.observe(Some(5_000), Some(10_000), None);
		pooled.merge(&bounded);
		let rate = pooled.report(99);
		assert_eq!(rate.lower_bound, Some(5_000.0 / 30_000.0));
		assert_eq!(rate.upper_bound, Some(11_000.0 / 16_000.0));
		assert_eq!(rate.verdict, Verdict::Miss);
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
			None,
		);
		totals.observe(
			None,
			None,
			Some(&Evidence {
				input_upper_bound: Some(1_000),
				..Default::default()
			}),
			None,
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
		totals.observe(None, None, None, None);
		assert_eq!(totals.hit.report(95).lower_bound, None);
		assert_eq!(totals.hit.report(95).upper_bound, None);
		assert_eq!(totals.preservation.report(100).verdict, Verdict::Miss);
		assert_eq!(totals.diagnostics, 2);
	}

	#[rstest]
	#[case::read_exceeds_input(Some(2), Some(1), None)]
	#[case::read_exceeds_upper_bound(Some(2), None, Some(1))]
	#[case::input_exceeds_upper_bound(Some(2), Some(2), Some(1))]
	fn contradictory_counts_cannot_certify_a_pass(
		#[case] read: Option<u64>,
		#[case] input: Option<u64>,
		#[case] bound: Option<u64>,
	) {
		let mut counter = Counter::default();
		counter.observe(Some(100_000), Some(100_000), None);
		counter.observe(read, input, bound);
		let rate = counter.report(95);
		assert_eq!(rate.verdict, Verdict::Insufficient);
		assert_eq!(rate.unknown, 1);
		assert_eq!(rate.lower_bound, None);
		assert_eq!(rate.rate, None);
	}

	#[rstest]
	#[case::too_many_attributed_reads(3)]
	#[case::too_many_total_reads(101)]
	fn contradictory_attribution_never_certifies_reuse(#[case] read: u64) {
		let mut totals = Totals::default();
		totals.observe(
			Some(100),
			Some(read),
			Some(&Evidence {
				eligible_tokens: Some(100),
				reused_tokens: Some(100),
				..Default::default()
			}),
			Some(0),
		);
		assert_eq!(totals.reuse.report(99).verdict, Verdict::Insufficient);
	}

	#[rstest]
	fn zero_reads_are_observed_and_rejection_needs_proof() {
		let mut totals = Totals::default();
		totals.observe(Some(20), Some(0), None, None);
		totals.observe(
			None,
			None,
			Some(&Evidence {
				pre_dispatch_rejection: true,
				..Default::default()
			}),
			None,
		);
		assert_eq!(totals.hit.report(95).rate, Some(0.0));
		assert_eq!(totals.attempts, 2);
		assert_eq!(totals.pre_dispatch_rejections, 1);
		assert_eq!(totals.reuse.report(99).verdict, Verdict::Insufficient);
	}

	#[rstest]
	fn cache_decision_preserves_legacy_rows_and_records_optional_ttl() {
		let legacy = serde_json::json!({
			"resolution": "markers",
			"breakpoints": true
		});
		let decoded: CacheDecision = serde_json::from_value(legacy.clone()).unwrap();
		assert_eq!(
			decoded,
			CacheDecision {
				resolution: CacheResolution::Markers,
				breakpoints: true,
				cache_ttl: None,
			}
		);
		assert_eq!(serde_json::to_value(decoded).unwrap(), legacy);

		let one_hour = CacheDecision {
			resolution: CacheResolution::Markers,
			breakpoints: true,
			cache_ttl: Some(ResolvedCacheTtl::OneHour),
		};
		let encoded = serde_json::to_value(one_hour).unwrap();
		assert_eq!(encoded["cache_ttl"], "1h");
		assert_eq!(
			serde_json::from_value::<CacheDecision>(encoded).unwrap(),
			one_hour
		);
	}
}
