//! Evidence collected by Aidash independently of the working model's transcript.

use super::scope::GoalRevision;
use crate::{
	Error, Result,
	deliverable::OutsideVersion,
	scratch::lifecycle::{CheckpointState, Layer, LayerState, Outcome},
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

const LIST_LIMIT: usize = 100;
const BLOCK_BYTES: usize = 16 * 1024;
pub const OUTPUT_EDGE_BYTES: usize = 8 * 1024;

#[derive(Debug, Serialize)]
pub struct PublishedFile {
	pub path: String,
	pub bytes: u64,
	pub version: i64,
	pub digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PublishAttempt {
	pub destination: String,
	pub at: DateTime<Utc>,
	pub failure: Option<PublishFailure>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PublishFailure {
	pub code: String,
	pub message: String,
}

#[derive(Debug, Serialize)]
pub struct Attachment {
	pub name: String,
	pub bytes: u64,
}

/// Internal-only full content digest paired with an [`Attachment`] without
/// changing [`Attachment`]'s struct-literal API or judge JSON wire format.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AttachmentDigest {
	pub name: String,
	pub bytes: u64,
	pub content_digest: String,
}

/// Verified read-back digest included in progress fingerprinting.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VerifiedReadDigest {
	pub path: String,
	pub content_digest: String,
}

/// Verified publication digest included in progress fingerprinting.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VerifiedPublicationDigest {
	pub destination: String,
	pub content_digest: String,
}

/// Distinct fingerprint proving a recorded verdict still applies to the exact
/// judged work. Cannot convert to or from [`ProgressEvidenceFingerprint`].
#[derive(
	Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
pub struct JudgmentValidityFingerprint(String);

impl JudgmentValidityFingerprint {
	pub fn parse(value: impl Into<String>) -> Result<Self> {
		let value = value.into();
		if value.trim().is_empty() {
			return Err(Error::Invalid(
				"JudgmentValidityFingerprint must not be empty".into(),
			));
		}
		Ok(Self(value))
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}

	pub fn compute(input: &ValidityFingerprintInput<'_>) -> Self {
		let mut hasher = Sha256::new();
		feed_bytes(&mut hasher, b"aidash-judgment-validity-v1");
		feed_u64(&mut hasher, input.goal_revision.get());
		feed_u64(&mut hasher, input.generation);
		feed_u64(&mut hasher, input.revision);
		feed_opt_uuid(&mut hasher, input.participant_run_id);
		feed_opt_u32(&mut hasher, input.participant_attempt);
		feed_str(&mut hasher, input.submitted_content);
		feed_evidence_full(&mut hasher, input.evidence, input.attachment_digests);
		Self(finalize_hex(hasher))
	}
}

impl TryFrom<String> for JudgmentValidityFingerprint {
	type Error = Error;

	fn try_from(value: String) -> Result<Self> {
		Self::parse(value)
	}
}

impl From<JudgmentValidityFingerprint> for String {
	fn from(value: JudgmentValidityFingerprint) -> Self {
		value.0
	}
}

/// Distinct fingerprint detecting whether substantive work progressed between
/// `not_yet` rounds. Excludes rounds, generations, timestamps, arbitrary tool
/// calls, unrelated operation IDs, and repeated identical failures.
#[derive(
	Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
pub struct ProgressEvidenceFingerprint(String);

impl ProgressEvidenceFingerprint {
	pub fn parse(value: impl Into<String>) -> Result<Self> {
		let value = value.into();
		if value.trim().is_empty() {
			return Err(Error::Invalid(
				"ProgressEvidenceFingerprint must not be empty".into(),
			));
		}
		Ok(Self(value))
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}

	pub fn compute(input: &ProgressFingerprintInput<'_>) -> Self {
		let mut hasher = Sha256::new();
		feed_bytes(&mut hasher, b"aidash-progress-evidence-v1");
		feed_progress_evidence(&mut hasher, input);
		Self(finalize_hex(hasher))
	}
}

impl TryFrom<String> for ProgressEvidenceFingerprint {
	type Error = Error;

	fn try_from(value: String) -> Result<Self> {
		Self::parse(value)
	}
}

impl From<ProgressEvidenceFingerprint> for String {
	fn from(value: ProgressEvidenceFingerprint) -> Self {
		value.0
	}
}

/// Inputs bound into a [`JudgmentValidityFingerprint`].
pub struct ValidityFingerprintInput<'a> {
	pub goal_revision: GoalRevision,
	pub generation: u64,
	pub revision: u64,
	pub participant_run_id: Option<Uuid>,
	pub participant_attempt: Option<u32>,
	pub evidence: &'a Evidence,
	pub attachment_digests: &'a [AttachmentDigest],
	pub submitted_content: &'a str,
}

/// Inputs bound into a [`ProgressEvidenceFingerprint`]. By construction,
/// rounds, generations, timestamps, arbitrary tool calls, and unrelated
/// operation IDs cannot affect the computed fingerprint.
#[derive(Default)]
pub struct ProgressFingerprintInput<'a> {
	pub evidence: Option<&'a Evidence>,
	pub attachment_digests: &'a [AttachmentDigest],
	pub verified_reads: &'a [VerifiedReadDigest],
	pub verified_publications: &'a [VerifiedPublicationDigest],
}

/// Identity-only reference to an upstream prerequisite still settling.
/// Intentionally stores no copy of PR #2051's `SlotWaitResolver`.
#[derive(
	Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EvidencePrerequisiteRef {
	PodTeardown {
		participant_task_id: Uuid,
		generation: u64,
	},
	LayerCheckpoint {
		layer_id: Uuid,
		participant_task_id: Uuid,
		generation: u64,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		target_path: Option<String>,
	},
	DrivePublication {
		job_id: Uuid,
		destination: String,
	},
}

/// Recovery conditions. Only context overflow is a judge execution hold.
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum UnverifiableCause {
	AuthorityRevoked,
	LayerUnsaved,
	LayerOutcomeLost,
	MissingRecoveryOwner,
	CapabilityMismatch,
	ContextOverflow,
}

/// Output status reported by the operation owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", content = "observation", rename_all = "snake_case")]
pub enum EvidenceObservation {
	PrerequisiteInProgress(EvidencePrerequisiteRef),
	ConfirmedOutputGap {
		reason: String,
		#[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
		targets: BTreeSet<String>,
	},
	ConfirmedIrrecoverableInput {
		reason: String,
	},
	Unverifiable(UnverifiableCause),
	VersionChanged {
		new_validity: JudgmentValidityFingerprint,
	},
	Ready {
		validity: JudgmentValidityFingerprint,
		progress: ProgressEvidenceFingerprint,
	},
}

/// Classify a Task Layer's lifecycle state for evidence collection without
/// entering Judgment Hold while `CheckpointState::Missing` still searches
/// alternate copies during recovery.
pub fn observe_layer_state(
	layer: &Layer,
	checkpoint_state: Option<CheckpointState>,
	target_path: Option<String>,
) -> Option<EvidenceObservation> {
	match layer.state {
		LayerState::Unsaved => Some(EvidenceObservation::Unverifiable(
			UnverifiableCause::LayerUnsaved,
		)),
		LayerState::Released
			if matches!(layer.outcome, Some(Outcome::Discarded | Outcome::Missing)) =>
		{
			Some(EvidenceObservation::Unverifiable(
				UnverifiableCause::LayerOutcomeLost,
			))
		}
		LayerState::Saving | LayerState::Recovering => Some(
			EvidenceObservation::PrerequisiteInProgress(EvidencePrerequisiteRef::LayerCheckpoint {
				layer_id: layer.id,
				participant_task_id: layer.task_id,
				generation: layer.task_generation.get(),
				target_path,
			}),
		),
		LayerState::Active | LayerState::Stowed | LayerState::Releasing | LayerState::Released => {
			match checkpoint_state {
				Some(CheckpointState::Pending | CheckpointState::Lost) => {
					Some(EvidenceObservation::PrerequisiteInProgress(
						EvidencePrerequisiteRef::LayerCheckpoint {
							layer_id: layer.id,
							participant_task_id: layer.task_id,
							generation: layer.task_generation.get(),
							target_path,
						},
					))
				}
				Some(CheckpointState::Missing) if layer.state == LayerState::Releasing => {
					Some(EvidenceObservation::PrerequisiteInProgress(
						EvidencePrerequisiteRef::LayerCheckpoint {
							layer_id: layer.id,
							participant_task_id: layer.task_id,
							generation: layer.task_generation.get(),
							target_path,
						},
					))
				}
				Some(CheckpointState::Saved | CheckpointState::Missing) | None => None,
			}
		}
	}
}

#[derive(Debug, Serialize)]
pub struct CommandResult {
	pub command: String,
	pub exit_code: Option<i64>,
	pub output: String,
	/// The head/tail boundary, in bytes, when Aidash omitted output between them.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub cut_after_bytes: Option<usize>,
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub runner_output_incomplete: bool,
}

/// Half-open byte offsets in a single immutable UTF-8 Drive version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ByteRange {
	pub start: u64,
	pub end: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DriveTextCoverage {
	pub node: String,
	pub path: String,
	pub version: i64,
	pub bytes: u64,
	pub covered: Vec<ByteRange>,
	pub gaps: Vec<ByteRange>,
}

impl DriveTextCoverage {
	/// The caller groups authorized reads by pin. Omit ambiguous or oversized
	/// observations instead of presenting a truncated range as complete.
	pub fn from_reads(
		node: String,
		path: String,
		version: i64,
		bytes: u64,
		mut reads: Vec<ByteRange>,
	) -> Option<Self> {
		if node.trim().is_empty() || path.trim().is_empty() || reads.is_empty() {
			return None;
		}
		reads.sort_unstable_by_key(|r| r.start);
		let mut covered: Vec<ByteRange> = Vec::new();
		let mut gaps = Vec::new();
		let mut cursor = 0;
		for r in reads {
			if r.start >= r.end || r.end > bytes {
				return None;
			}
			if r.start > cursor {
				gaps.push(ByteRange {
					start: cursor,
					end: r.start,
				});
			}
			if let Some(last) = covered.last_mut()
				&& r.start <= cursor
			{
				last.end = last.end.max(r.end);
			} else {
				covered.push(r);
				if covered.len() > LIST_LIMIT {
					return None;
				}
			}
			cursor = cursor.max(r.end);
		}
		if cursor < bytes {
			gaps.push(ByteRange {
				start: cursor,
				end: bytes,
			});
		}
		Some(Self {
			node,
			path,
			version,
			bytes,
			covered,
			gaps,
		})
	}
}

/// A recipient's advisory view, built only from observations the recipient
/// may currently read. Command output and Drive source bytes never cross it.
#[derive(Debug, Serialize, Default)]
pub struct ItemEvidence<'a> {
	pub drive_text_coverage: Vec<&'a DriveTextCoverage>,
	pub publications: Vec<&'a PublishAttempt>,
	pub commands: Vec<CommandExit<'a>>,
	pub ask_replies: Vec<&'a crate::topology::work_queue::delivery::Reply>,
	pub omitted: usize,
}

#[derive(Debug, Serialize)]
pub struct CommandExit<'a> {
	pub command: &'a str,
	pub exit_code: Option<i64>,
}

#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PathChangeKind {
	Added,
	Modified,
	Deleted,
}

#[derive(
	Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct ChangedPath {
	pub path: String,
	pub change: PathChangeKind,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub added_lines: Option<u64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub deleted_lines: Option<u64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub byte_delta: Option<i64>,
}

#[derive(Default)]
pub struct Evidence {
	pub drive_text_coverage: Vec<DriveTextCoverage>,
	pub files: Vec<PublishedFile>,
	pub publishes: Vec<PublishAttempt>,
	pub attachments: Vec<Attachment>,
	pub attachment_digests: Vec<AttachmentDigest>,
	pub verified_reads: Vec<VerifiedReadDigest>,
	pub verified_publications: Vec<VerifiedPublicationDigest>,
	pub outside_versions: Vec<OutsideVersion>,
	/// Advisory shell observations. Missing calls have no verdict semantics.
	pub commands: Vec<(String, Option<CommandResult>)>,
	pub changed_paths: Vec<ChangedPath>,
	pub omitted_changed_paths: usize,
	/// Internal observed `(old_digest, new_digest)` content identity for each
	/// changed path (including paths beyond the judge-facing display cap).
	/// Never rendered in the judge-facing deliverable summary.
	pub changed_path_digests: BTreeMap<String, (Option<String>, Option<String>)>,
}

impl Evidence {
	pub fn item_evidence<'a>(
		&'a self,
		asks: &'a crate::topology::work_queue::delivery::Evidence,
	) -> ItemEvidence<'a> {
		let mut view = ItemEvidence {
			omitted: self.drive_text_coverage.len()
				+ self.publishes.len()
				+ self.commands.iter().filter(|(_, c)| c.is_some()).count()
				+ asks.replies.len(),
			..Default::default()
		};
		// Count the exact encoded entries, including a comma. The empty view
		// reserves space for the largest possible omission count.
		let mut left =
			BLOCK_BYTES.saturating_sub(serde_json::to_vec(&view).map_or(BLOCK_BYTES, |v| v.len()));
		fn bounded<T: Serialize>(
			left: &mut usize,
			omitted: &mut usize,
			entries: impl Iterator<Item = T>,
		) -> Vec<T> {
			entries
				.take(LIST_LIMIT)
				.filter(|entry| {
					let Ok(bytes) = serde_json::to_vec(entry) else {
						return false;
					};
					let Some(remaining) = left.checked_sub(bytes.len() + 1) else {
						return false;
					};
					*left = remaining;
					*omitted -= 1;
					true
				})
				.collect()
		}
		view.publications = bounded(&mut left, &mut view.omitted, self.publishes.iter());
		view.commands = bounded(
			&mut left,
			&mut view.omitted,
			self.commands
				.iter()
				.filter_map(|(_, c)| c.as_ref())
				.map(|c| CommandExit {
					command: &c.command,
					exit_code: c.exit_code,
				}),
		);
		view.ask_replies = bounded(&mut left, &mut view.omitted, asks.replies.iter());
		view.drive_text_coverage = bounded(
			&mut left,
			&mut view.omitted,
			self.drive_text_coverage.iter(),
		);
		view
	}

	pub fn unresolved_publish(&self) -> Option<String> {
		let mut seen = BTreeSet::new();
		self.publishes.iter().find_map(|attempt| {
			if !seen.insert(&attempt.destination) {
				return None;
			}
			attempt.failure.as_ref().map(|failure| {
				format!(
					"Publish to {:?} failed ({}): {}. Publish again to the same destination.",
					attempt.destination, failure.code, failure.message
				)
			})
		})
	}

	pub fn command_block(&self) -> Vec<&CommandResult> {
		self.commands
			.iter()
			.filter_map(|(_, result)| result.as_ref())
			.take(8)
			.collect()
	}

	/// The serialized block (including omission text) must fit the byte budget.
	pub fn deliverable_block(&self) -> crate::Result<Value> {
		let failures: Vec<_> = self
			.publishes
			.iter()
			.filter_map(|attempt| {
				let failure = attempt.failure.as_ref()?;
				Some(
					json!({"destination": attempt.destination, "code": failure.code, "message": failure.message}),
				)
			})
			.collect();
		let lists = [
			("drive_files", serialize(&self.files)?),
			("failed_publishes", failures),
			("completion_attachments", serialize(&self.attachments)?),
			("outside_versions", serialize(&self.outside_versions)?),
			("drive_text_coverage", serialize(&self.drive_text_coverage)?),
			("changed_paths", serialize(&self.changed_paths)?),
		];
		let total: usize = lists
			.iter()
			.map(|(_, entries)| entries.len())
			.sum::<usize>()
			.saturating_add(self.omitted_changed_paths);
		let mut block = json!({"and_more": format!("and {total} more")});
		for (key, _) in &lists {
			block[*key] = json!([]);
		}
		if self.omitted_changed_paths > 0 {
			block["omitted_changed_paths"] = json!(self.omitted_changed_paths);
		}
		let mut included = 0;
		'lists: for (key, entries) in lists {
			for entry in entries.into_iter().take(LIST_LIMIT) {
				block[key]
					.as_array_mut()
					.expect("initialized list")
					.push(entry);
				if serde_json::to_vec(&block)?.len() > BLOCK_BYTES {
					block[key].as_array_mut().expect("initialized list").pop();
					break 'lists;
				}
				included += 1;
			}
		}
		if included == total {
			block
				.as_object_mut()
				.expect("evidence object")
				.remove("and_more");
		} else {
			block["and_more"] = json!(format!("and {} more", total - included));
		}
		Ok(block)
	}
}

fn serialize<T: Serialize>(entries: &[T]) -> crate::Result<Vec<Value>> {
	entries
		.iter()
		.map(|entry| serde_json::to_value(entry).map_err(Into::into))
		.collect()
}

pub(crate) fn feed_bytes(hasher: &mut Sha256, bytes: &[u8]) {
	hasher.update((bytes.len() as u64).to_be_bytes());
	hasher.update(bytes);
}

pub(crate) fn feed_str(hasher: &mut Sha256, value: &str) {
	feed_bytes(hasher, value.as_bytes());
}

pub(crate) fn feed_u64(hasher: &mut Sha256, value: u64) {
	hasher.update(value.to_be_bytes());
}

pub(crate) fn feed_i64(hasher: &mut Sha256, value: i64) {
	hasher.update(value.to_be_bytes());
}

pub(crate) fn feed_opt_uuid(hasher: &mut Sha256, value: Option<Uuid>) {
	match value {
		Some(id) => {
			hasher.update([1]);
			hasher.update(id.as_bytes());
		}
		None => hasher.update([0]),
	}
}

fn feed_opt_u32(hasher: &mut Sha256, value: Option<u32>) {
	match value {
		Some(n) => {
			hasher.update([1]);
			hasher.update(n.to_be_bytes());
		}
		None => hasher.update([0]),
	}
}

fn feed_opt_i64(hasher: &mut Sha256, value: Option<i64>) {
	match value {
		Some(n) => {
			hasher.update([1]);
			hasher.update(n.to_be_bytes());
		}
		None => hasher.update([0]),
	}
}

fn feed_opt_usize(hasher: &mut Sha256, value: Option<usize>) {
	match value {
		Some(n) => {
			hasher.update([1]);
			hasher.update((n as u64).to_be_bytes());
		}
		None => hasher.update([0]),
	}
}

fn feed_opt_str(hasher: &mut Sha256, value: Option<&str>) {
	match value {
		Some(s) => {
			hasher.update([1]);
			feed_str(hasher, s);
		}
		None => hasher.update([0]),
	}
}

pub(crate) fn finalize_hex(hasher: Sha256) -> String {
	use std::fmt::Write;
	let digest = hasher.finalize();
	let mut out = String::with_capacity(digest.len() * 2);
	for byte in digest {
		let _ = write!(&mut out, "{byte:02x}");
	}
	out
}

fn feed_evidence_full(
	hasher: &mut Sha256,
	evidence: &Evidence,
	attachment_digests: &[AttachmentDigest],
) {
	feed_deliverables(hasher, evidence, attachment_digests);
	feed_u64(hasher, evidence.publishes.len() as u64);
	for attempt in &evidence.publishes {
		feed_str(hasher, &attempt.destination);
		feed_i64(hasher, attempt.at.timestamp());
		feed_u64(hasher, u64::from(attempt.at.timestamp_subsec_nanos()));
		match &attempt.failure {
			Some(failure) => {
				hasher.update([1]);
				feed_str(hasher, &failure.code);
				feed_str(hasher, &failure.message);
			}
			None => hasher.update([0]),
		}
	}
	feed_commands(hasher, &evidence.commands);
	for pin in &evidence.drive_text_coverage {
		feed_str(hasher, &pin.node);
		feed_str(hasher, &pin.path);
		feed_i64(hasher, pin.version);
		feed_u64(hasher, pin.bytes);
		for ranges in [&pin.covered, &pin.gaps] {
			feed_u64(hasher, ranges.len() as u64);
			for range in ranges {
				feed_u64(hasher, range.start);
				feed_u64(hasher, range.end);
			}
		}
	}
	feed_changed_paths(
		hasher,
		&evidence.changed_paths,
		evidence.omitted_changed_paths,
		&evidence.changed_path_digests,
	);
}

fn feed_progress_evidence(hasher: &mut Sha256, input: &ProgressFingerprintInput<'_>) {
	if let Some(evidence) = input.evidence {
		hasher.update([1]);
		let mut current = BTreeMap::new();
		for file in &evidence.files {
			let entry = current.entry(&file.path).or_insert(file);
			if file.version > entry.version {
				*entry = file;
			}
		}
		feed_u64(hasher, current.len() as u64);
		for (path, file) in current {
			feed_str(hasher, path);
			feed_str(hasher, &file.digest);
		}
		feed_commands(hasher, &evidence.commands);
		for pin in &evidence.drive_text_coverage {
			feed_str(hasher, &pin.node);
			feed_str(hasher, &pin.path);
			feed_i64(hasher, pin.version);
			feed_u64(hasher, pin.bytes);
			for ranges in [&pin.covered, &pin.gaps] {
				feed_u64(hasher, ranges.len() as u64);
				for range in ranges {
					feed_u64(hasher, range.start);
					feed_u64(hasher, range.end);
				}
			}
		}
		feed_changed_paths(
			hasher,
			&evidence.changed_paths,
			evidence.omitted_changed_paths,
			&evidence.changed_path_digests,
		);
	} else {
		hasher.update([0]);
	}
	let mut digests: BTreeSet<_> = input.attachment_digests.iter().collect();
	if let Some(evidence) = input.evidence {
		digests.extend(evidence.attachment_digests.iter());
	}
	feed_u64(hasher, digests.len() as u64);
	for digest in digests {
		feed_str(hasher, &digest.name);
		feed_u64(hasher, digest.bytes);
		feed_str(hasher, &digest.content_digest);
	}
	let mut reads: Vec<_> = input.verified_reads.iter().collect();
	if let Some(evidence) = input.evidence {
		reads.extend(evidence.verified_reads.iter());
	}
	reads.sort();
	reads.dedup();
	feed_u64(hasher, reads.len() as u64);
	for read in reads {
		feed_str(hasher, &read.path);
		feed_str(hasher, &read.content_digest);
	}

	let mut pubs: Vec<_> = input.verified_publications.iter().collect();
	if let Some(evidence) = input.evidence {
		pubs.extend(evidence.verified_publications.iter());
	}
	pubs.sort();
	pubs.dedup();
	feed_u64(hasher, pubs.len() as u64);
	for publication in pubs {
		feed_str(hasher, &publication.destination);
		feed_str(hasher, &publication.content_digest);
	}
}

fn feed_deliverables(
	hasher: &mut Sha256,
	evidence: &Evidence,
	attachment_digests: &[AttachmentDigest],
) {
	let mut files: Vec<_> = evidence
		.files
		.iter()
		.map(|f| (f.path.as_str(), f.bytes, f.version, f.digest.as_str()))
		.collect();
	files.sort();
	feed_u64(hasher, files.len() as u64);
	for (path, bytes, version, digest) in files {
		feed_str(hasher, path);
		feed_u64(hasher, bytes);
		feed_i64(hasher, version);
		feed_str(hasher, digest);
	}

	let mut attachments: Vec<_> = evidence
		.attachments
		.iter()
		.map(|a| (a.name.as_str(), a.bytes))
		.collect();
	attachments.sort();
	feed_u64(hasher, attachments.len() as u64);
	for (name, bytes) in attachments {
		feed_str(hasher, name);
		feed_u64(hasher, bytes);
	}

	let mut digests: Vec<_> = attachment_digests.iter().collect();
	digests.sort();
	feed_u64(hasher, digests.len() as u64);
	for digest in digests {
		feed_str(hasher, &digest.name);
		feed_u64(hasher, digest.bytes);
		feed_str(hasher, &digest.content_digest);
	}

	let mut outside: Vec<_> = evidence
		.outside_versions
		.iter()
		.map(|o| {
			(
				o.system.as_str(),
				o.item.as_str(),
				o.version.as_str(),
				o.url.as_deref(),
			)
		})
		.collect();
	outside.sort();
	feed_u64(hasher, outside.len() as u64);
	for (system, item, version, url) in outside {
		feed_str(hasher, system);
		feed_str(hasher, item);
		feed_str(hasher, version);
		feed_opt_str(hasher, url);
	}
}

fn feed_commands(hasher: &mut Sha256, commands: &[(String, Option<CommandResult>)]) {
	let mut sorted: Vec<_> = commands.iter().collect();
	sorted.sort_by(|(a, _), (b, _)| a.cmp(b));
	feed_u64(hasher, sorted.len() as u64);
	for (span, result) in sorted {
		feed_str(hasher, span);
		match result {
			Some(result) => {
				hasher.update([1]);
				feed_str(hasher, &result.command);
				feed_opt_i64(hasher, result.exit_code);
				feed_str(hasher, &result.output);
				feed_opt_usize(hasher, result.cut_after_bytes);
				hasher.update([u8::from(result.runner_output_incomplete)]);
			}
			None => hasher.update([0]),
		}
	}
}

impl CommandResult {
	pub fn new(command: String, exit_code: Option<i64>, output: &str) -> Self {
		if output.len() <= 2 * OUTPUT_EDGE_BYTES {
			return Self {
				command,
				exit_code,
				output: output.to_owned(),
				cut_after_bytes: None,
				runner_output_incomplete: false,
			};
		}
		let head = output.floor_char_boundary(OUTPUT_EDGE_BYTES);
		let tail = output.ceil_char_boundary(output.len() - OUTPUT_EDGE_BYTES);
		Self::with_cut(command, exit_code, &output[..head], &output[tail..])
	}

	pub fn with_cut(command: String, exit_code: Option<i64>, head: &str, tail: &str) -> Self {
		let head = &head[..head.floor_char_boundary(OUTPUT_EDGE_BYTES.min(head.len()))];
		let tail = &tail[tail.ceil_char_boundary(tail.len().saturating_sub(OUTPUT_EDGE_BYTES))..];
		Self {
			command,
			exit_code,
			output: format!("{head}{tail}"),
			cut_after_bytes: Some(head.len()),
			runner_output_incomplete: false,
		}
	}
}

fn feed_changed_paths(
	hasher: &mut Sha256,
	changed_paths: &[ChangedPath],
	omitted: usize,
	digests: &BTreeMap<String, (Option<String>, Option<String>)>,
) {
	// Keep empty pre-upgrade evidence fingerprints unchanged.
	if changed_paths.is_empty() && omitted == 0 && digests.is_empty() {
		return;
	}
	let mut sorted: Vec<_> = changed_paths.iter().collect();
	sorted.sort();
	feed_u64(hasher, sorted.len() as u64);
	feed_u64(hasher, omitted as u64);
	for entry in sorted {
		feed_str(hasher, &entry.path);
		hasher.update([match entry.change {
			PathChangeKind::Added => 0,
			PathChangeKind::Modified => 1,
			PathChangeKind::Deleted => 2,
		}]);
		match entry.added_lines {
			Some(n) => {
				hasher.update([1]);
				feed_u64(hasher, n);
			}
			None => hasher.update([0]),
		}
		match entry.deleted_lines {
			Some(n) => {
				hasher.update([1]);
				feed_u64(hasher, n);
			}
			None => hasher.update([0]),
		}
		feed_opt_i64(hasher, entry.byte_delta);
	}
	if !digests.is_empty() {
		feed_u64(hasher, digests.len() as u64);
		for (path, (old_digest, new_digest)) in digests {
			feed_str(hasher, path);
			match old_digest {
				Some(value) => {
					hasher.update([1]);
					feed_str(hasher, value);
				}
				None => hasher.update([0]),
			}
			match new_digest {
				Some(value) => {
					hasher.update([1]);
					feed_str(hasher, value);
				}
				None => hasher.update([0]),
			}
		}
	}
}

/// Collect distinct Markdown inline code spans in their order in the Goal
/// for advisory command-result observation (never as a mechanical veto).
pub fn named_commands(goal: &str) -> Vec<String> {
	use pulldown_cmark::{Event, Parser};
	let mut seen = BTreeSet::new();
	Parser::new(goal)
		.filter_map(|event| match event {
			Event::Code(span) if !span.trim().is_empty() => Some(span.into_string()),
			_ => None,
		})
		.filter(|command| seen.insert(command.clone()))
		.collect()
}
#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn record_reports_entries_omitted_by_the_byte_and_list_caps() {
		let evidence = Evidence {
			files: (0..150)
				.map(|version| PublishedFile {
					path: format!("{version}/{}", "a".repeat(512)),
					bytes: 1,
					version,
					digest: "0123456789ab".into(),
				})
				.collect(),
			..Default::default()
		};
		let block = evidence.deliverable_block().unwrap();
		let count = block["drive_files"].as_array().unwrap().len();
		assert!(serde_json::to_vec(&block).unwrap().len() <= 16 * 1024);
		assert!(count > 0 && count < 100);
		assert_eq!(block["and_more"], format!("and {} more", 150 - count));
	}

	#[test]
	fn command_output_keeps_both_edges_and_marks_the_gap() {
		let head = "a".repeat(8192);
		let tail = "b".repeat(8192);
		let result = CommandResult::new(
			"cargo test".into(),
			Some(0),
			&format!("{head}omitted{tail}"),
		);
		assert_eq!(result.output, head + &tail);
		assert_eq!(result.cut_after_bytes, Some(8192));
		assert_eq!(result.exit_code, Some(0));
	}

	#[test]
	fn later_success_clears_only_the_matching_destination() {
		let attempt = |destination: &str, failed: bool| PublishAttempt {
			destination: destination.into(),
			at: Utc::now(),
			failure: failed.then(|| PublishFailure {
				code: "conflict".into(),
				message: "Path changed".into(),
			}),
		};
		let mut evidence = Evidence {
			publishes: vec![attempt("other", false), attempt("reports", true)],
			..Default::default()
		};
		assert!(evidence.unresolved_publish().unwrap().contains("reports"));
		evidence.publishes.insert(0, attempt("reports", false));
		assert!(evidence.unresolved_publish().is_none());
	}

	#[test]
	fn attachment_wire_format_stays_name_and_bytes_only() {
		let attachment = Attachment {
			name: "summary.md".into(),
			bytes: 42,
		};
		assert_eq!(
			serde_json::to_value(&attachment).unwrap(),
			json!({"name": "summary.md", "bytes": 42})
		);
	}

	#[test]
	fn progress_fingerprint_ignores_timestamps_and_repeated_failures_but_tracks_attachment_digest()
	{
		let earlier = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();
		let later = DateTime::<Utc>::from_timestamp(1_700_000_999, 0).unwrap();
		let failure = || PublishFailure {
			code: "conflict".into(),
			message: "same failure".into(),
		};
		let evidence_one = Evidence {
			attachments: vec![Attachment {
				name: "out.txt".into(),
				bytes: 5,
			}],
			publishes: vec![PublishAttempt {
				destination: "reports".into(),
				at: earlier,
				failure: Some(failure()),
			}],
			..Default::default()
		};
		let evidence_two = Evidence {
			attachments: vec![Attachment {
				name: "out.txt".into(),
				bytes: 5,
			}],
			publishes: vec![
				PublishAttempt {
					destination: "reports".into(),
					at: later,
					failure: Some(failure()),
				},
				PublishAttempt {
					destination: "reports".into(),
					at: earlier,
					failure: Some(failure()),
				},
			],
			..Default::default()
		};
		let digest_a = [AttachmentDigest {
			name: "out.txt".into(),
			bytes: 5,
			content_digest: "aaa".into(),
		}];
		let digest_b = [AttachmentDigest {
			name: "out.txt".into(),
			bytes: 5,
			content_digest: "bbb".into(),
		}];
		let fp1 = ProgressEvidenceFingerprint::compute(&ProgressFingerprintInput {
			evidence: Some(&evidence_one),
			attachment_digests: &digest_a,
			..Default::default()
		});
		let fp2 = ProgressEvidenceFingerprint::compute(&ProgressFingerprintInput {
			evidence: Some(&evidence_two),
			attachment_digests: &digest_a,
			..Default::default()
		});
		let fp3 = ProgressEvidenceFingerprint::compute(&ProgressFingerprintInput {
			evidence: Some(&evidence_two),
			attachment_digests: &digest_b,
			..Default::default()
		});
		assert_eq!(fp1, fp2);
		assert_ne!(fp2, fp3);

		let val1 = JudgmentValidityFingerprint::compute(&ValidityFingerprintInput {
			goal_revision: GoalRevision(1),
			generation: 1,
			revision: 1,
			participant_run_id: None,
			participant_attempt: None,
			evidence: &evidence_one,
			attachment_digests: &digest_a,
			submitted_content: "draft",
		});
		let val2 = JudgmentValidityFingerprint::compute(&ValidityFingerprintInput {
			goal_revision: GoalRevision(3),
			generation: 1,
			revision: 1,
			participant_run_id: None,
			participant_attempt: None,
			evidence: &evidence_one,
			attachment_digests: &digest_a,
			submitted_content: "draft",
		});
		assert_ne!(val1, val2);
	}

	#[test]
	fn changed_paths_fit_deliverable_block_and_affect_fingerprints() {
		let evidence = Evidence {
			changed_paths: (0..120)
				.map(|i| ChangedPath {
					path: format!("src/very/long/module/path/number_{i}/implementation.rs"),
					change: PathChangeKind::Modified,
					added_lines: Some(10),
					deleted_lines: Some(2),
					byte_delta: Some(42),
				})
				.collect(),
			omitted_changed_paths: 5,
			..Default::default()
		};
		let block = evidence.deliverable_block().unwrap();
		assert!(serde_json::to_vec(&block).unwrap().len() <= 16 * 1024);
		assert_eq!(block["omitted_changed_paths"], 5);
		assert!(block["changed_paths"].as_array().unwrap().len() < 120);
		assert!(block["and_more"].as_str().is_some());

		let mut modified_evidence = Evidence {
			changed_paths: vec![ChangedPath {
				path: "src/lib.rs".into(),
				change: PathChangeKind::Added,
				added_lines: None,
				deleted_lines: None,
				byte_delta: Some(12),
			}],
			omitted_changed_paths: 0,
			..Default::default()
		};
		let fp_added = ProgressEvidenceFingerprint::compute(&ProgressFingerprintInput {
			evidence: Some(&modified_evidence),
			attachment_digests: &[],
			..Default::default()
		});
		modified_evidence.changed_paths[0].byte_delta = Some(99);
		let fp_edited = ProgressEvidenceFingerprint::compute(&ProgressFingerprintInput {
			evidence: Some(&modified_evidence),
			attachment_digests: &[],
			..Default::default()
		});
		assert_ne!(fp_added, fp_edited);

		// Same byte_delta with a different observed content digest must still
		// advance the progress fingerprint even though the summary is identical.
		let mut same_size_a = Evidence {
			changed_paths: vec![ChangedPath {
				path: "src/lib.rs".into(),
				change: PathChangeKind::Modified,
				added_lines: None,
				deleted_lines: None,
				byte_delta: Some(0),
			}],
			omitted_changed_paths: 0,
			changed_path_digests: BTreeMap::from([(
				"src/lib.rs".into(),
				(Some("a".repeat(64)), Some("b".repeat(64))),
			)]),
			..Default::default()
		};
		let fp_same_size_a = ProgressEvidenceFingerprint::compute(&ProgressFingerprintInput {
			evidence: Some(&same_size_a),
			attachment_digests: &[],
			..Default::default()
		});
		same_size_a.changed_path_digests.insert(
			"src/lib.rs".into(),
			(Some("a".repeat(64)), Some("c".repeat(64))),
		);
		let fp_same_size_b = ProgressEvidenceFingerprint::compute(&ProgressFingerprintInput {
			evidence: Some(&same_size_a),
			attachment_digests: &[],
			..Default::default()
		});
		assert_ne!(fp_same_size_a, fp_same_size_b);
	}
}

#[test]
fn pinned_drive_reads_coalesce_adjacent_utf8_offsets_and_report_gaps() {
	let range = |start, end| ByteRange { start, end };
	let pin = |reads| DriveTextCoverage::from_reads("node".into(), "book".into(), 7, 552864, reads);
	let full = pin(vec![range(6, 552864), range(0, 6), range(3, 9)]).unwrap();
	assert_eq!(full.covered, [range(0, 552864)]);
	assert!(full.gaps.is_empty());
	let partial = pin(vec![range(3, 6), range(9, 12)]).unwrap();
	assert_eq!(partial.gaps, [range(0, 3), range(6, 9), range(12, 552864)]);
	assert!(pin(vec![range(0, 552865)]).is_none());
	let evidence = Evidence {
		drive_text_coverage: vec![full],
		..Default::default()
	};
	assert_eq!(
		evidence.deliverable_block().unwrap()["drive_text_coverage"][0]["version"],
		7
	);
}

#[test]
fn item_observations_keep_real_outcomes_and_omit_oversized_records_and_source_text() {
	use crate::topology::work_queue::delivery;
	let asks = delivery::Evidence {
		status: delivery::EvidenceStatus::Verified,
		replies: vec![delivery::Reply {
			ask: 8,
			responder: "analyst".into(),
			method: "work_return".into(),
		}],
	};
	let mut e = Evidence::default();
	e.commands.push((
		"check".into(),
		Some(CommandResult::new("check".into(), Some(2), "private bytes")),
	));
	e.publishes.push(PublishAttempt {
		destination: "report".into(),
		at: Utc::now(),
		failure: Some(PublishFailure {
			code: "conflict".into(),
			message: "version changed".into(),
		}),
	});
	let mut pin = DriveTextCoverage::from_reads(
		"home".into(),
		"report".into(),
		7,
		4,
		vec![ByteRange { start: 0, end: 3 }],
	)
	.unwrap();
	e.drive_text_coverage.push(pin.clone());
	pin.path = "x".repeat(BLOCK_BYTES);
	e.drive_text_coverage.push(pin);
	let result = e.item_evidence(&asks);
	let wire = serde_json::to_string(&result).unwrap();
	assert!(wire.len() <= BLOCK_BYTES && !wire.contains("private bytes"));
	assert_eq!(result.commands[0].exit_code, Some(2));
	assert_eq!(
		result.publications[0].failure.as_ref().unwrap().code,
		"conflict"
	);
	assert_eq!(result.ask_replies[0].ask, 8);
	assert_eq!(
		result.drive_text_coverage[0].gaps,
		[ByteRange { start: 3, end: 4 }]
	);
	assert_eq!(result.omitted, 1);
}
