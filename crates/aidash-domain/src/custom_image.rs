//! Custom OCI base images, Workspace digest approvals, withdrawals, and standing rules (ADR 0295).
//!
//! Image digests always use the `sha256:<64 lowercase hex>` form (`contracts.md` #5).
//! `ImageChoice` serializes as a single string (`base|office|browser|data-science|custom/<name>`)
//! so Agent and Task DTOs stay backward-compatible with official variants.

use crate::dependency_policy::{Decision, Evaluation, Finding};
use crate::ids::{ConnectionId, IdentityId, TenantId, WorkspaceId};
use crate::run_environment::strip_reference_credentials;
use crate::task::specialist::BaseImage;
use crate::text::text_enum;
use crate::{Error, Result};
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;
use uuid::Uuid;

/// Validated OCI image digest in canonical `sha256:<64 lowercase hex>` format (`contracts.md` #5).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, JsonSchema)]
#[schemars(with = "String")]
pub struct ImageDigest(String);

impl ImageDigest {
	pub fn parse(raw: &str) -> Result<Self> {
		let trimmed = raw.trim();
		let Some(hex) = trimmed.strip_prefix("sha256:") else {
			return Err(Error::Invalid(
				"Image digest must start with sha256:".into(),
			));
		};
		if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
			return Err(Error::Invalid(
				"Image digest must be sha256:<64 lowercase hex>".into(),
			));
		}
		Ok(Self(trimmed.to_owned()))
	}

	pub fn from_bare_hex(hex: &str) -> Result<Self> {
		Self::parse(&format!("sha256:{}", hex.trim().to_ascii_lowercase()))
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}

	pub fn bare_hex(&self) -> &str {
		self.0.strip_prefix("sha256:").unwrap_or(&self.0)
	}
}

impl fmt::Display for ImageDigest {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.0)
	}
}

impl FromStr for ImageDigest {
	type Err = Error;

	fn from_str(s: &str) -> Result<Self> {
		Self::parse(s)
	}
}

impl Serialize for ImageDigest {
	fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
		serializer.serialize_str(&self.0)
	}
}

impl<'de> Deserialize<'de> for ImageDigest {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
		let raw = String::deserialize(deserializer)?;
		Self::parse(&raw).map_err(serde::de::Error::custom)
	}
}

/// Custom image family name: `[a-z0-9][a-z0-9._-]{0,62}`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, JsonSchema)]
#[schemars(with = "String")]
pub struct ImageName(String);

impl ImageName {
	pub fn parse(raw: &str) -> Result<Self> {
		let trimmed = raw.trim();
		let mut chars = trimmed.chars();
		let Some(first) = chars.next() else {
			return Err(Error::Invalid("Image name must not be empty".into()));
		};
		if trimmed.len() > 63
			|| !(first.is_ascii_lowercase() || first.is_ascii_digit())
			|| !chars.all(|c| {
				c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')
			}) {
			return Err(Error::Invalid(
				"Image name must match [a-z0-9][a-z0-9._-]{0,62}".into(),
			));
		}
		Ok(Self(trimmed.to_owned()))
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl fmt::Display for ImageName {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.0)
	}
}

impl FromStr for ImageName {
	type Err = Error;

	fn from_str(s: &str) -> Result<Self> {
		Self::parse(s)
	}
}

impl Serialize for ImageName {
	fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
		serializer.serialize_str(&self.0)
	}
}

impl<'de> Deserialize<'de> for ImageName {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
		let raw = String::deserialize(deserializer)?;
		Self::parse(&raw).map_err(serde::de::Error::custom)
	}
}

/// Official variant or custom image family (`base|office|browser|data-science|custom/<name>`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, JsonSchema)]
#[schemars(with = "String")]
pub enum ImageChoice {
	Official(BaseImage),
	Custom(ImageName),
}

impl Default for ImageChoice {
	fn default() -> Self {
		Self::Official(BaseImage::Base)
	}
}

impl From<BaseImage> for ImageChoice {
	fn from(base: BaseImage) -> Self {
		Self::Official(base)
	}
}

impl ImageChoice {
	pub fn parse(raw: &str) -> Result<Self> {
		match raw {
			"base" => Ok(Self::Official(BaseImage::Base)),
			"office" => Ok(Self::Official(BaseImage::Office)),
			"browser" => Ok(Self::Official(BaseImage::Browser)),
			"data-science" => Ok(Self::Official(BaseImage::DataScience)),
			other => {
				if let Some(name) = other.strip_prefix("custom/") {
					Ok(Self::Custom(ImageName::parse(name)?))
				} else {
					Err(Error::Invalid(format!(
						"Invalid base image choice: {other} (expected base, office, browser, data-science, or custom/<name>)"
					)))
				}
			}
		}
	}

	pub fn as_choice_string(&self) -> String {
		match self {
			Self::Official(BaseImage::Base) => "base".into(),
			Self::Official(BaseImage::Office) => "office".into(),
			Self::Official(BaseImage::Browser) => "browser".into(),
			Self::Official(BaseImage::DataScience) => "data-science".into(),
			Self::Custom(name) => format!("custom/{name}"),
		}
	}
}

impl fmt::Display for ImageChoice {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.as_choice_string())
	}
}

impl FromStr for ImageChoice {
	type Err = Error;

	fn from_str(s: &str) -> Result<Self> {
		Self::parse(s)
	}
}

impl Serialize for ImageChoice {
	fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
		serializer.serialize_str(&self.as_choice_string())
	}
}

impl<'de> Deserialize<'de> for ImageChoice {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
		let raw = String::deserialize(deserializer)?;
		Self::parse(&raw).map_err(serde::de::Error::custom)
	}
}

text_enum! {
	pub enum Architecture {
		Amd64 => "amd64",
		Arm64 => "arm64",
	}

	pub enum HoldReason {
		MonthlyVolume => "monthly_volume",
		NewDigests => "new_digests",
		ConcurrentInspections => "concurrent_inspections",
		StorageQuota => "storage_quota",
	}

	pub enum WithdrawalKind {
		Retired => "retired",
		Emergency => "emergency",
		Malware => "malware",
	}
}

/// Where a custom image came from. Tagged enum leaves room for future Marketplace distribution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ImageSource {
	Registry {
		reference: String,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		connection_id: Option<ConnectionId>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		username: Option<String>,
	},
}

impl ImageSource {
	pub fn sanitized_reference(&self) -> String {
		match self {
			Self::Registry { reference, .. } => strip_reference_credentials(reference),
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ImagePlatform {
	#[serde(default = "default_linux")]
	pub os: String,
	pub architecture: Architecture,
	pub digest: String,
	#[serde(default)]
	pub layer_digests: Vec<String>,
	pub size_bytes: u64,
	pub has_python: bool,
}

fn default_linux() -> String {
	"linux".into()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ImageStatus {
	Importing,
	Held { reason: HoldReason },
	Inspecting,
	Ready,
	Rejected { reason: String },
	Failed { reason: String },
}

impl ImageStatus {
	pub const fn kind_name(&self) -> &'static str {
		match self {
			Self::Importing => "importing",
			Self::Held { .. } => "held",
			Self::Inspecting => "inspecting",
			Self::Ready => "ready",
			Self::Rejected { .. } => "rejected",
			Self::Failed { .. } => "failed",
		}
	}

	pub fn reason(&self) -> Option<&str> {
		match self {
			Self::Held { reason } => Some(reason.as_str()),
			Self::Rejected { reason } | Self::Failed { reason } => Some(reason.as_str()),
			Self::Importing | Self::Inspecting | Self::Ready => None,
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Withdrawal {
	pub kind: WithdrawalKind,
	pub reason: String,
	pub at: DateTime<Utc>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub grace_until: Option<DateTime<Utc>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub successor_digest: Option<String>,
}

impl Withdrawal {
	/// Whether live Runs pinned to this digest must stop executing right now.
	pub fn stops_runs(&self, now: DateTime<Utc>) -> bool {
		match self.kind {
			WithdrawalKind::Malware | WithdrawalKind::Emergency => true,
			WithdrawalKind::Retired => self.grace_until.is_none_or(|until| until <= now),
		}
	}
}

/// Compact decision summary kept on `tenant_images` (full SBOM and evidence live separately).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ImageDecisionSummary {
	pub decision: Decision,
	#[serde(default)]
	pub high_ids: BTreeSet<String>,
	#[serde(default)]
	pub findings: Vec<Finding>,
	pub valid_until: DateTime<Utc>,
}

impl From<&Evaluation> for ImageDecisionSummary {
	fn from(eval: &Evaluation) -> Self {
		Self {
			decision: eval.decision,
			high_ids: eval.high_ids.clone(),
			findings: eval.findings.clone(),
			valid_until: eval.valid_until,
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TenantImage {
	pub id: Uuid,
	pub tenant_id: TenantId,
	pub name: ImageName,
	pub source: ImageSource,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub digest: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stored_reference: Option<String>,
	#[serde(default)]
	pub platforms: Vec<ImagePlatform>,
	#[serde(default)]
	pub size_bytes: u64,
	#[serde(default)]
	pub is_public: bool,
	pub status: ImageStatus,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub decision: Option<ImageDecisionSummary>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub evaluated_at: Option<DateTime<Utc>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub withdrawal: Option<Withdrawal>,
	#[serde(default)]
	pub approve_for: BTreeSet<WorkspaceId>,
	pub registered_by: IdentityId,
	pub created_at: DateTime<Utc>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub last_used_at: Option<DateTime<Utc>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub removed_at: Option<DateTime<Utc>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub bytes_deleted_at: Option<DateTime<Utc>>,
}

impl TenantImage {
	pub fn has_python(&self) -> bool {
		self.platforms.iter().any(|p| p.has_python)
	}

	pub fn architectures(&self) -> Vec<Architecture> {
		self.platforms.iter().map(|p| p.architecture).collect()
	}

	pub fn is_dormant(&self, now: DateTime<Utc>, dormant_days: i64, has_live_run: bool) -> bool {
		if has_live_run {
			return false;
		}
		let reference_time = self.last_used_at.unwrap_or(self.created_at);
		now - reference_time >= Duration::days(dormant_days)
	}
}

/// Per-Workspace approval bound to one exact digest and acknowledged High finding IDs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ImageApproval {
	pub workspace_id: WorkspaceId,
	pub tenant_id: TenantId,
	pub image_id: Uuid,
	pub digest: String,
	pub approved_by: IdentityId,
	#[serde(default)]
	pub acknowledged: BTreeSet<String>,
	pub approved_at: DateTime<Utc>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub withdrawn_at: Option<DateTime<Utc>>,
}

impl ImageApproval {
	pub fn is_active_for(&self, digest: &str) -> bool {
		self.withdrawn_at.is_none() && self.digest == digest
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReplacedImage {
	pub digest: String,
	pub reason: String,
	pub at: DateTime<Utc>,
}

/// Structured record pinned on a Run when its first lease begins (all engines).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PinnedImage {
	pub choice: ImageChoice,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub image_id: Option<Uuid>,
	pub reference: String,
	pub digest: String,
	#[serde(default)]
	pub architectures: Vec<Architecture>,
	#[serde(default = "default_true")]
	pub has_python: bool,
	pub pinned_at: DateTime<Utc>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub replaced: Option<ReplacedImage>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stopped_at: Option<DateTime<Utc>>,
}

fn default_true() -> bool {
	true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageUse {
	NewRun,
	ExistingRun,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "standing", rename_all = "snake_case")]
pub enum ImageStanding {
	Usable,
	NeedsAcknowledgement { high_ids: BTreeSet<String> },
	NeedsEvaluation,
	Blocked { reason: String },
	Withdrawn { withdrawal: Withdrawal },
}

/// Effective standing of a custom image for a Workspace, combining withdrawals,
/// import/inspection status, freshness, policy decision, and Workspace approval.
pub fn standing(
	image: &TenantImage,
	approval: Option<&ImageApproval>,
	deployment_withdrawal: Option<&Withdrawal>,
	dormant: bool,
	use_kind: ImageUse,
	now: DateTime<Utc>,
) -> ImageStanding {
	let effective_withdrawal = match (&image.withdrawal, deployment_withdrawal) {
		(Some(a), Some(b)) => {
			if a.kind == WithdrawalKind::Malware
				|| b.kind != WithdrawalKind::Malware && a.kind == WithdrawalKind::Emergency
			{
				Some(a.clone())
			} else {
				Some(b.clone())
			}
		}
		(Some(w), None) | (None, Some(w)) => Some(w.clone()),
		(None, None) => None,
	};

	if let Some(w) = effective_withdrawal {
		match use_kind {
			ImageUse::NewRun => return ImageStanding::Withdrawn { withdrawal: w },
			ImageUse::ExistingRun => {
				if w.stops_runs(now) {
					return ImageStanding::Withdrawn { withdrawal: w };
				}
				return ImageStanding::Usable;
			}
		}
	}

	if use_kind == ImageUse::ExistingRun {
		return ImageStanding::Usable;
	}

	if image.removed_at.is_some() {
		return ImageStanding::Blocked {
			reason: "Image was removed from selection".into(),
		};
	}

	match &image.status {
		ImageStatus::Importing => {
			return ImageStanding::NeedsEvaluation;
		}
		ImageStatus::Inspecting => {
			return ImageStanding::NeedsEvaluation;
		}
		ImageStatus::Held { reason } => {
			return ImageStanding::Blocked {
				reason: format!("Inspection held ({reason})"),
			};
		}
		ImageStatus::Rejected { reason } | ImageStatus::Failed { reason } => {
			return ImageStanding::Blocked {
				reason: reason.clone(),
			};
		}
		ImageStatus::Ready => {}
	}

	let Some(digest) = &image.digest else {
		return ImageStanding::NeedsEvaluation;
	};
	if dormant {
		return ImageStanding::NeedsEvaluation;
	}
	let Some(decision) = &image.decision else {
		return ImageStanding::NeedsEvaluation;
	};
	if now >= decision.valid_until
		|| image
			.evaluated_at
			.is_none_or(|at| now - at >= Duration::hours(24))
	{
		return ImageStanding::NeedsEvaluation;
	}

	match decision.decision {
		Decision::RejectMalware => ImageStanding::Withdrawn {
			withdrawal: Withdrawal {
				kind: WithdrawalKind::Malware,
				reason: "Malware detected".into(),
				at: image.evaluated_at.unwrap_or(now),
				grace_until: None,
				successor_digest: None,
			},
		},
		Decision::Block => ImageStanding::Blocked {
			reason: "Blocked by dependency policy".into(),
		},
		Decision::ApprovalRequired => {
			let missing: BTreeSet<String> = match approval.filter(|a| a.is_active_for(digest)) {
				Some(active) => decision
					.high_ids
					.difference(&active.acknowledged)
					.cloned()
					.collect(),
				None => decision.high_ids.clone(),
			};
			if missing.is_empty() && approval.is_some_and(|a| a.is_active_for(digest)) {
				ImageStanding::Usable
			} else {
				ImageStanding::NeedsAcknowledgement { high_ids: missing }
			}
		}
		Decision::Allow => {
			if approval.is_some_and(|a| a.is_active_for(digest)) {
				ImageStanding::Usable
			} else {
				ImageStanding::Blocked {
					reason: "Image digest is not approved for this Workspace".into(),
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn sample_image(now: DateTime<Utc>) -> TenantImage {
		TenantImage {
			id: Uuid::new_v4(),
			tenant_id: Uuid::new_v4().into(),
			name: ImageName::parse("analytics-py").unwrap(),
			source: ImageSource::Registry {
				reference: "ghcr.io/org/analytics:v1".into(),
				connection_id: None,
				username: None,
			},
			digest: Some(format!("sha256:{}", "b".repeat(64))),
			stored_reference: Some(format!("registry.local/img@sha256:{}", "b".repeat(64))),
			platforms: vec![ImagePlatform {
				os: "linux".into(),
				architecture: Architecture::Amd64,
				digest: format!("sha256:{}", "c".repeat(64)),
				layer_digests: vec![],
				size_bytes: 1024,
				has_python: true,
			}],
			size_bytes: 1024,
			is_public: true,
			status: ImageStatus::Ready,
			decision: Some(ImageDecisionSummary {
				decision: Decision::Allow,
				high_ids: BTreeSet::new(),
				findings: Vec::new(),
				valid_until: now + Duration::hours(24),
			}),
			evaluated_at: Some(now),
			withdrawal: None,
			approve_for: BTreeSet::new(),
			registered_by: Uuid::new_v4().into(),
			created_at: now,
			last_used_at: Some(now),
			removed_at: None,
			bytes_deleted_at: None,
		}
	}

	#[test]
	fn image_choice_round_trips_official_and_custom_strings() {
		for raw in [
			"base",
			"office",
			"browser",
			"data-science",
			"custom/py-3.13_a",
		] {
			let choice: ImageChoice = serde_json::from_str(&format!("\"{raw}\"")).unwrap();
			assert_eq!(choice.as_choice_string(), raw);
			assert_eq!(
				serde_json::to_string(&choice).unwrap(),
				format!("\"{raw}\"")
			);
		}
		assert!(ImageChoice::parse("custom/BadUpper").is_err());
		assert!(ImageChoice::parse("custom/").is_err());
		assert!(ImageChoice::parse("unknown").is_err());
	}

	#[test]
	fn standing_enforces_withdrawal_grace_stale_and_high_acknowledgement() {
		let now = Utc::now();
		let mut img = sample_image(now);
		let digest = img.digest.clone().unwrap();
		let approval = ImageApproval {
			workspace_id: Uuid::new_v4().into(),
			tenant_id: img.tenant_id,
			image_id: img.id,
			digest: digest.clone(),
			approved_by: Uuid::new_v4().into(),
			acknowledged: BTreeSet::new(),
			approved_at: now,
			withdrawn_at: None,
		};

		// Unapproved custom image is blocked for NewRun.
		assert!(matches!(
			standing(&img, None, None, false, ImageUse::NewRun, now),
			ImageStanding::Blocked { .. }
		));
		// Approved Allow image is Usable.
		assert_eq!(
			standing(&img, Some(&approval), None, false, ImageUse::NewRun, now),
			ImageStanding::Usable
		);
		// Stale (>24h) requires evaluation.
		assert_eq!(
			standing(
				&img,
				Some(&approval),
				None,
				false,
				ImageUse::NewRun,
				now + Duration::hours(24)
			),
			ImageStanding::NeedsEvaluation
		);
		// High vulnerability needs explicit acknowledgement of IDs.
		img.decision.as_mut().unwrap().decision = Decision::ApprovalRequired;
		img.decision
			.as_mut()
			.unwrap()
			.high_ids
			.insert("CVE-2026-1".into());
		assert_eq!(
			standing(&img, Some(&approval), None, false, ImageUse::NewRun, now),
			ImageStanding::NeedsAcknowledgement {
				high_ids: BTreeSet::from(["CVE-2026-1".into()])
			}
		);
		let mut ack = approval.clone();
		ack.acknowledged.insert("CVE-2026-1".into());
		assert_eq!(
			standing(&img, Some(&ack), None, false, ImageUse::NewRun, now),
			ImageStanding::Usable
		);

		// Routine retirement blocks NewRun immediately but allows ExistingRun during grace.
		let retired = Withdrawal {
			kind: WithdrawalKind::Retired,
			reason: "EOL".into(),
			at: now,
			grace_until: Some(now + Duration::days(7)),
			successor_digest: None,
		};
		assert!(matches!(
			standing(
				&img,
				Some(&ack),
				Some(&retired),
				false,
				ImageUse::NewRun,
				now
			),
			ImageStanding::Withdrawn { .. }
		));
		assert_eq!(
			standing(
				&img,
				Some(&ack),
				Some(&retired),
				false,
				ImageUse::ExistingRun,
				now + Duration::days(6)
			),
			ImageStanding::Usable
		);
		assert!(matches!(
			standing(
				&img,
				Some(&ack),
				Some(&retired),
				false,
				ImageUse::ExistingRun,
				now + Duration::days(7)
			),
			ImageStanding::Withdrawn { .. }
		));
	}
}
