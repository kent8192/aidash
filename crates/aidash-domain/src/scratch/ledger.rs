//! What a Run keeps of its Scratch Space (ADR 0295): the verified checkpoints,
//! the save that failed last and what the last recovery brought back. Storage
//! holds only bytes. Nothing but this ledger says what they are good for.

use crate::{ids::ExecutionGeneration, task::RunKind, text::text_enum};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use std::{fmt::Write as _, time::Duration};
use uuid::Uuid;

/// How many checkpoints with distinct contents a Run keeps.
pub const KEPT_CHECKPOINTS: usize = 2;
/// Maximum character length of [`RecoveryReport::summary`].
pub const MAX_SUMMARY_CHARS: usize = 900;

text_enum! {
	/// Why a checkpoint was taken.
	pub enum CheckpointPurpose {
		/// It commits with a step.
		Step => "step",
		/// Time has passed. It can hold a part of what a step does.
		Periodic => "periodic",
		/// The Run lets go of its environment.
		Release => "release",
	}

	/// Why a Run holds bounded settling authority after execution stops (ADR 0295 CK14/CK15).
	pub enum SettlingReason {
		Pause => "pause",
		Stop => "stop",
	}
}

/// Bounded settling authority permitting only final checkpoint capture, lease heartbeats,
/// and Pod release while refusing tools, model inference, and Egress (ADR 0295 CK14/CK15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScratchSettling {
	pub generation: ExecutionGeneration,
	pub until: DateTime<Utc>,
	pub reason: SettlingReason,
}

impl ScratchSettling {
	/// Default settling margin beyond the checkpoint retry window (`retry + 60 s`).
	pub const MARGIN: Duration = Duration::from_secs(60);

	pub fn active(&self, generation: ExecutionGeneration, now: DateTime<Utc>) -> bool {
		self.generation == generation && now < self.until
	}

	pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
		now >= self.until
	}
}

/// When checkpoints are taken, and how much they may hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointPolicy {
	pub interval: Duration,
	/// How long a transient failure is retried before the environment goes.
	pub retry: Duration,
	/// The most bytes of files in one checkpoint. A Run keeps two and writes a third.
	pub quota_bytes: u64,
}

impl CheckpointPolicy {
	pub const MIN_INTERVAL: Duration = Duration::from_secs(10);
	pub const MAX_INTERVAL: Duration = Duration::from_secs(3600);
	pub const MAX_RETRY: Duration = Duration::from_secs(1800);
	pub const MIN_QUOTA_BYTES: u64 = 1 << 20;
}

impl Default for CheckpointPolicy {
	fn default() -> Self {
		Self {
			interval: Duration::from_secs(60),
			retry: Duration::from_secs(300),
			quota_bytes: 1 << 30,
		}
	}
}

/// One immutable object in the blob store. Its generation is random and used by no other
/// writer, so deleting it cannot remove the same bytes stored by somebody else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredArchive {
	pub sha256: String,
	pub size: u64,
	pub generation: i64,
}

/// A checkpoint that a fenced transaction can commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointRecord {
	pub id: Uuid,
	pub purpose: CheckpointPurpose,
	/// The last step that the files go through.
	pub through_step: u64,
	pub generation: ExecutionGeneration,
	/// The digest of the file tree, measured again before every restore.
	pub sha256: String,
	/// The bytes of the files, before compression.
	pub bytes: u64,
	pub archive: StoredArchive,
	pub saved_at: DateTime<Utc>,
	/// The first paths that the rules left out, and how many more there are.
	pub excluded: Vec<String>,
	pub excluded_more: u32,
	/// Pinned OCI image digest (`sha256:<64 hex>`) on which this checkpoint was captured.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub image_digest: Option<String>,
}

/// Why the files could not be saved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SaveFailureKind {
	InvalidRules {
		line: Option<u32>,
	},
	QuotaExceeded {
		bytes: u64,
		limit: u64,
		/// What takes the most space.
		largest: Vec<(String, u64)>,
	},
	TooManyFiles {
		limit: usize,
	},
	UnsupportedFile {
		path: String,
	},
	/// The files changed all the time.
	Unstable,
	/// Storage did not take them.
	Storage,
}

impl SaveFailureKind {
	/// Whether a later try can succeed without anybody changing the files.
	pub fn is_transient(&self) -> bool {
		matches!(self, Self::Unstable | Self::Storage)
	}

	/// Whether `other` represents the same actionable failure cause (ignoring fluctuating byte
	/// counts or largest-entry listings on repeated quota failures).
	pub fn same_cause(&self, other: &Self) -> bool {
		match (self, other) {
			(Self::InvalidRules { line: a }, Self::InvalidRules { line: b }) => a == b,
			(Self::QuotaExceeded { limit: a, .. }, Self::QuotaExceeded { limit: b, .. }) => a == b,
			(Self::TooManyFiles { limit: a }, Self::TooManyFiles { limit: b }) => a == b,
			(Self::UnsupportedFile { path: a }, Self::UnsupportedFile { path: b }) => a == b,
			(Self::Unstable, Self::Unstable) | (Self::Storage, Self::Storage) => true,
			_ => false,
		}
	}

	pub fn code(&self) -> &'static str {
		match self {
			Self::InvalidRules { .. } => "invalid_rules",
			Self::QuotaExceeded { .. } => "quota_exceeded",
			Self::TooManyFiles { .. } => "too_many_files",
			Self::UnsupportedFile { .. } => "unsupported_file",
			Self::Unstable => "unstable",
			Self::Storage => "storage",
		}
	}

	/// What the Agent is told, and what it can do about it.
	pub fn advice(&self) -> String {
		match self {
			Self::InvalidRules { line } => {
				let place = line.map_or_else(
					|| "/.archiveignore is not a readable text file of at most 64 KiB.".to_owned(),
					|line| format!("Line {line} of /.archiveignore is invalid."),
				);
				format!("{place} Correct it. Nothing is being saved until then.")
			}
			Self::QuotaExceeded {
				bytes,
				limit,
				largest,
			} => {
				let mut words = format!(
					"The Scratch Space holds {bytes} bytes and a checkpoint may hold {limit}. Nothing is being saved. Delete files, or exclude directories that you can rebuild in /.archiveignore."
				);
				let places: Vec<_> = largest
					.iter()
					.map(|(path, bytes)| format!("{path} ({bytes} bytes)"))
					.collect();
				if !places.is_empty() {
					let _ = write!(words, " The largest: {}.", places.join(", "));
				}
				words
			}
			Self::TooManyFiles { limit } => format!(
				"The Scratch Space holds more than {limit} files. Nothing is being saved. Delete files, or exclude directories that you can rebuild in /.archiveignore."
			),
			Self::UnsupportedFile { path } => format!(
				"{path} is a pipe or a device, is nested too deeply, or cannot be read. Nothing is being saved. Delete it, or exclude it in /.archiveignore."
			),
			Self::Unstable => "Files changed all the time while they were being saved, so the latest changes are not saved. Let commands that write end before you wait or finish.".to_owned(),
			Self::Storage => "Storage did not take the latest changes, so they are not saved. Aidash tries again.".to_owned(),
		}
	}
}

/// Changes that no checkpoint holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveFailure {
	#[serde(flatten)]
	pub kind: SaveFailureKind,
	pub first_at: DateTime<Utc>,
	pub last_at: DateTime<Utc>,
	pub purpose: CheckpointPurpose,
	/// Whether the Agent knows of it.
	pub told: bool,
	/// Whether the environment was let go of without these changes.
	pub expired: bool,
	/// When the current attention-needing cause began, so acknowledging one failure does not hide
	/// a different failure later.
	#[serde(default)]
	pub attention_at: Option<DateTime<Utc>>,
	/// When bounded retries of a transient `Release` save began, independent of earlier `Step`
	/// failures, so stall reclamation does not cut an active release retry window short.
	#[serde(default)]
	pub retrying_since: Option<DateTime<Utc>>,
}

impl SaveFailure {
	/// Whether waiting does not help, so that a person should know at once.
	pub fn needs_attention(&self) -> bool {
		self.expired || !self.kind.is_transient()
	}
}

/// What the last recovery brought back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryReport {
	pub at: DateTime<Utc>,
	/// The checkpoint that the files come from. `None` if the Scratch Space started empty.
	pub checkpoint: Option<RestoredCheckpoint>,
	pub last_step: u64,
	/// Whether the newest checkpoint was damaged.
	pub fallback_used: bool,
	/// Why the changes after the checkpoint were not saved, if a save had failed.
	pub failure: Option<SaveFailureKind>,
	/// Earliest time when `/work` had unsaved changes (e.g., periodic checkpoint deferred
	/// while a writer stayed active) before recovery ran.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub unsaved_since: Option<DateTime<Utc>>,
	/// Whether the Run received a replacement Execution Pod (so OS filesystem changes expired).
	#[serde(default)]
	pub pod_replaced: bool,
	/// Why the prior Execution Pod was replaced, when known.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub pod_replacement_reason: Option<String>,
	/// Base image pinned before replacement, if it changed.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub image_before: Option<String>,
	/// Base image pinned after replacement.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub image_after: Option<String>,
	/// Count of OS package installations/upgrades/removals recorded before replacement.
	#[serde(default)]
	pub os_packages_changed: u32,
	/// Derived decision: whether excluded directories, OS packages, or base image changes
	/// likely require rebuilding dependencies (ADR 0295 CK39).
	#[serde(default)]
	pub rebuild_needed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoredCheckpoint {
	pub saved_at: DateTime<Utc>,
	pub purpose: CheckpointPurpose,
	pub through_step: u64,
	pub excluded: Vec<String>,
	pub excluded_more: u32,
}

impl RecoveryReport {
	/// Whether files of completed steps can be missing.
	pub fn has_gap(&self) -> bool {
		let through = self.checkpoint.as_ref().map_or(0, |copy| copy.through_step);
		self.fallback_used
			|| self.failure.is_some()
			|| self.unsaved_since.is_some()
			|| self.last_step > through
	}

	/// Whether the files can differ from what the last step left.
	pub fn may_have_lost_changes(&self) -> bool {
		self.has_gap()
			|| self
				.checkpoint
				.as_ref()
				.is_some_and(|copy| copy.purpose == CheckpointPurpose::Periodic)
	}

	/// Attach Pod/image/OS-package facts to this recovery report and compute `rebuild_needed`.
	pub fn apply_environment_facts(
		&mut self,
		pod_replaced: bool,
		pod_replacement_reason: Option<String>,
		image_before: Option<String>,
		image_after: Option<String>,
		os_packages_changed: u32,
	) {
		let has_excluded = self
			.checkpoint
			.as_ref()
			.is_some_and(|c| !c.excluded.is_empty() || c.excluded_more > 0);
		let image_changed =
			image_before.is_some() && image_after.is_some() && image_before != image_after;
		self.pod_replaced = pod_replaced;
		self.pod_replacement_reason = pod_replacement_reason;
		self.image_before = image_before;
		self.image_after = image_after;
		self.os_packages_changed = os_packages_changed;
		self.rebuild_needed =
			pod_replaced && (has_excluded || os_packages_changed > 0 || image_changed);
	}

	/// What the Agent is told when it goes on (bounded to [`MAX_SUMMARY_CHARS`] characters).
	pub fn summary(&self, role: RunKind) -> String {
		let mut words = match &self.checkpoint {
			Some(copy) => format!(
				"The Scratch Space was restored from the checkpoint of {}.",
				copy.saved_at.to_rfc3339_opts(SecondsFormat::Secs, true)
			),
			None => "No verified checkpoint exists, so the Scratch Space is empty.".to_owned(),
		};
		if self.pod_replaced {
			match &self.pod_replacement_reason {
				Some(reason) if !reason.is_empty() => {
					let _ = write!(
						words,
						" Execution Pod replaced ({reason}); OS changes expired."
					);
				}
				_ => words.push_str(" Execution Pod replaced; OS changes expired."),
			}
		}
		if self.image_before.is_some()
			&& self.image_after.is_some()
			&& self.image_before != self.image_after
		{
			words.push_str(" Base image changed.");
		}
		if self.os_packages_changed > 0 {
			let _ = write!(
				words,
				" {} prior OS package changes recorded.",
				self.os_packages_changed
			);
		}
		if self.fallback_used {
			words.push_str(" A newer checkpoint failed verification and was not used.");
		}
		if self.may_have_lost_changes() {
			words.push_str(
				" Files changed after the checkpoint may be missing. Recheck them before you use them.",
			);
		}
		if self.rebuild_needed {
			words.push_str(" Dependencies may need rebuilding.");
		}
		let constraint = if role == RunKind::GoalJudge {
			"state it in your verdict"
		} else {
			"ask with human_request first"
		};
		let tail = format!(
			" You decide what to rebuild and when. Use another version or library only if it satisfies the Task and its reproducibility requirements. If that would break a constraint such as a pinned version, {constraint}. Call recovery_details for the full lists."
		);
		let mut budget =
			MAX_SUMMARY_CHARS.saturating_sub(words.chars().count() + tail.chars().count());
		if let Some(failure) = &self.failure
			&& budget > 32
		{
			let full = format!(
				" Last save failed ({}): {}",
				failure.code(),
				failure.advice()
			);
			let piece = fit_chars(&full, budget);
			budget = budget.saturating_sub(piece.chars().count());
			words.push_str(&piece);
		} else if let Some(since) = self.unsaved_since
			&& budget > 32
		{
			let full = format!(
				" Unsaved changes were pending since {}.",
				since.to_rfc3339_opts(SecondsFormat::Secs, true)
			);
			let piece = fit_chars(&full, budget);
			budget = budget.saturating_sub(piece.chars().count());
			words.push_str(&piece);
		}
		if let Some(copy) = &self.checkpoint
			&& !copy.excluded.is_empty()
		{
			append_excluded(&mut words, &copy.excluded, copy.excluded_more, budget);
		}
		words.push_str(&tail);
		words
	}
}

fn fit_chars(text: &str, max_chars: usize) -> String {
	if text.chars().count() <= max_chars {
		return text.to_owned();
	}
	if max_chars <= 1 {
		return String::new();
	}
	let mut out: String = text.chars().take(max_chars - 1).collect();
	out.push('…');
	out
}

fn append_excluded(words: &mut String, excluded: &[String], excluded_more: u32, budget: usize) {
	let prefix = " Not in the checkpoint: ";
	let total = excluded.len() + excluded_more as usize;
	let mut shown: Vec<String> = Vec::new();
	for path in excluded.iter().take(10) {
		let candidate = fit_chars(path, 60);
		shown.push(candidate);
		let more = total - shown.len();
		let trial = format_excluded(prefix, &shown, more);
		if trial.chars().count() > budget {
			shown.pop();
			break;
		}
	}
	if !shown.is_empty() {
		let more = total - shown.len();
		words.push_str(&format_excluded(prefix, &shown, more));
	} else {
		let fallback = format!(" {total} excluded paths were not in the checkpoint.");
		if fallback.chars().count() <= budget {
			words.push_str(&fallback);
		}
	}
}

fn format_excluded(prefix: &str, shown: &[String], more: usize) -> String {
	let mut text = format!("{prefix}{}", shown.join(", "));
	if more > 0 {
		let _ = write!(text, " and {more} more");
	}
	text.push('.');
	text
}

/// The checkpoints of one Run and the state of its saves.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CheckpointLedger {
	/// The newest first. Only these may be restored.
	records: Vec<CheckpointRecord>,
	/// Objects that no record uses: uploads that nobody has committed yet, and what was replaced.
	/// The next save deletes them first, so a Run never stores more than one pending save besides
	/// its records.
	loose: Vec<StoredArchive>,
	failure: Option<SaveFailure>,
	recovery: Option<RecoveryReport>,
	/// Execution generation in which `recovery` was recorded; cleared when a newer
	/// checkpoint is committed so later Pod replacements never reuse a stale report (R2-M7).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	recovery_generation: Option<ExecutionGeneration>,
	/// Set when malware is detected on the Run's base image; permanently bars automatic restore.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	quarantined: Option<String>,
}

impl CheckpointLedger {
	pub fn records(&self) -> &[CheckpointRecord] {
		&self.records
	}

	/// Sum of distinct retained archive sizes currently kept by this ledger (ADR 0295 UI6).
	pub fn retained_bytes(&self) -> u64 {
		let mut seen = std::collections::BTreeSet::new();
		self.records
			.iter()
			.filter(|record| seen.insert((&record.archive.sha256, record.archive.generation)))
			.map(|record| record.archive.size)
			.sum()
	}

	pub fn newest(&self) -> Option<&CheckpointRecord> {
		self.records.first()
	}

	pub fn loose(&self) -> &[StoredArchive] {
		&self.loose
	}

	pub fn failure(&self) -> Option<&SaveFailure> {
		self.failure.as_ref()
	}

	pub fn recovery(&self) -> Option<&RecoveryReport> {
		self.recovery.as_ref()
	}

	pub fn recovery_generation(&self) -> Option<ExecutionGeneration> {
		self.recovery_generation
	}

	/// Permanently quarantine this Run's checkpoints (e.g., after malware detection).
	pub fn quarantine(&mut self, reason: impl Into<String>) {
		if self.quarantined.is_none() {
			self.quarantined = Some(reason.into());
		}
	}

	pub fn quarantined_reason(&self) -> Option<&str> {
		self.quarantined.as_deref()
	}

	pub fn is_quarantined(&self) -> bool {
		self.quarantined.is_some()
	}

	/// Whether a verified, non-quarantined recovery point exists for automatic successor resume.
	pub fn is_recovery_verified(&self) -> bool {
		!self.is_quarantined() && self.records.first().is_some_and(|r| !r.sha256.is_empty())
	}

	/// Every image digest referenced by retained checkpoints of this Run.
	pub fn referenced_image_digests(&self) -> std::collections::BTreeSet<String> {
		self.records
			.iter()
			.filter_map(|r| r.image_digest.clone())
			.collect()
	}

	/// Replace the kept recovery report after enriching it with Pod/image/OS-package facts.
	pub fn set_recovery(&mut self, report: RecoveryReport) {
		self.recovery = Some(report);
	}

	/// Replace the kept recovery report and bind it to `generation`.
	pub fn set_recovery_for_generation(
		&mut self,
		report: RecoveryReport,
		generation: ExecutionGeneration,
	) {
		self.recovery = Some(report);
		self.recovery_generation = Some(generation);
	}

	pub fn is_empty(&self) -> bool {
		*self == Self::default()
	}

	/// Every object that can exist.
	pub fn objects(&self) -> impl Iterator<Item = &StoredArchive> {
		self.records
			.iter()
			.map(|record| &record.archive)
			.chain(&self.loose)
	}

	/// Name an object before its upload starts, and forget those that were deleted.
	pub fn stage(&mut self, archive: StoredArchive, deleted: &[StoredArchive]) {
		self.loose
			.retain(|old| *old != archive && !deleted.contains(old));
		self.loose.push(archive);
	}

	/// Take a stored checkpoint as the newest one.
	pub fn commit(&mut self, mut record: CheckpointRecord) {
		let before = std::mem::take(&mut self.records);
		let replaced: Vec<_> = before.iter().map(|old| old.archive.clone()).collect();
		if let Some(existing) = before.iter().find(|old| old.sha256 == record.sha256) {
			// The same files: what the older record guaranteed stays true even if it was second.
			record.through_step = record.through_step.max(existing.through_step);
			if record.purpose == CheckpointPurpose::Periodic {
				record.purpose = existing.purpose;
			}
		}
		let mut others = before
			.into_iter()
			.filter(|old| old.sha256 != record.sha256)
			.collect::<Vec<_>>();
		// A periodic copy can hold half a step, so it never costs the last whole one.
		let second = others
			.iter()
			.position(|old| {
				record.purpose != CheckpointPurpose::Periodic
					|| old.purpose != CheckpointPurpose::Periodic
			})
			.unwrap_or(0);
		self.records.push(record);
		if second < others.len() {
			self.records.push(others.swap_remove(second));
		}
		debug_assert!(self.records.len() <= KEPT_CHECKPOINTS);
		self.loosen(replaced);
		self.failure = None;
		self.recovery_generation = None;
	}

	/// Note that the files could not be saved.
	pub fn fail(
		&mut self,
		kind: SaveFailureKind,
		purpose: CheckpointPurpose,
		expired: bool,
		now: DateTime<Utc>,
	) {
		let known = self.failure.take();
		let first_at = known.as_ref().map_or(now, |known| known.first_at);
		let same_cause = known
			.as_ref()
			.is_some_and(|known| known.kind.same_cause(&kind));
		let told = same_cause && known.as_ref().is_some_and(|known| known.told);
		let needs_attention = expired || !kind.is_transient();
		let attention_at = if !needs_attention {
			None
		} else if same_cause {
			known
				.as_ref()
				.and_then(|known| known.attention_at)
				.or(Some(now))
		} else {
			Some(now)
		};
		let retrying_since =
			if purpose == CheckpointPurpose::Release && !expired && kind.is_transient() {
				known
					.as_ref()
					.and_then(|known| known.retrying_since)
					.or(Some(now))
			} else {
				None
			};
		self.failure = Some(SaveFailure {
			kind,
			first_at,
			last_at: now,
			purpose,
			told,
			expired,
			attention_at,
			retrying_since,
		});
	}

	/// The failure that the Agent has not been told of yet. It is told once.
	pub fn tell(&mut self) -> Option<SaveFailureKind> {
		let failure = self.failure.as_mut().filter(|failure| !failure.told)?;
		failure.told = true;
		Some(failure.kind.clone())
	}

	/// Go back to the record `intact`, which storage has verified, or to an empty Scratch Space.
	/// Newer records are damaged and are of no use any more. `None` if there was nothing to lose.
	pub fn recover(
		&mut self,
		intact: Option<Uuid>,
		last_step: u64,
		now: DateTime<Utc>,
	) -> Option<RecoveryReport> {
		self.recover_with_unsaved(intact, last_step, None, now)
	}

	/// Same as [`Self::recover`], also carrying any deferred unsaved-change timestamp (`unsaved_since`)
	/// from before recovery so pending periodic saves are reported as a recovery gap.
	pub fn recover_with_unsaved(
		&mut self,
		intact: Option<Uuid>,
		last_step: u64,
		unsaved_since: Option<DateTime<Utc>>,
		now: DateTime<Utc>,
	) -> Option<RecoveryReport> {
		let place = self
			.records
			.iter()
			.position(|record| Some(record.id) == intact)
			.unwrap_or(self.records.len());
		let damaged: Vec<_> = self
			.records
			.drain(..place)
			.map(|record| record.archive)
			.collect();
		let fallback_used = !damaged.is_empty();
		self.loosen(damaged);
		let failure = self.failure.take().map(|failure| failure.kind);
		let checkpoint = self.newest().map(|record| RestoredCheckpoint {
			saved_at: record.saved_at,
			purpose: record.purpose,
			through_step: record.through_step,
			excluded: record.excluded.clone(),
			excluded_more: record.excluded_more,
		});
		if checkpoint.is_none()
			&& !fallback_used
			&& failure.is_none()
			&& unsaved_since.is_none()
			&& last_step == 0
		{
			return None;
		}
		let report = RecoveryReport {
			at: now,
			checkpoint,
			last_step,
			fallback_used,
			failure,
			unsaved_since,
			pod_replaced: false,
			pod_replacement_reason: None,
			image_before: None,
			image_after: None,
			os_packages_changed: 0,
			rebuild_needed: false,
		};
		self.recovery = Some(report.clone());
		Some(report)
	}

	fn loosen(&mut self, archives: Vec<StoredArchive>) {
		for archive in archives {
			if !self.loose.contains(&archive) {
				self.loose.push(archive);
			}
		}
		let records = &self.records;
		self.loose
			.retain(|archive| records.iter().all(|record| record.archive != *archive));
	}
}

#[cfg(test)]
mod tests;
