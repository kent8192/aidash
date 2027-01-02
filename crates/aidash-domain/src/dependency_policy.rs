//! Unified declarative dependency policy model for official and custom base images,
//! Agent Plugins, runtime packages, and Marketplace packages (ADR 0295).
//!
//! Typed policy structs are the source of truth; TOML is only a representation.
//! Deployment sets minimum requirements (optionally marked `mandatory`), and Tenants
//! may tighten them. Evaluation runs each authority's rules separately so mandatory
//! Deployment rules cannot be waived by Tenant administrators.

use crate::capabilities::Digest;
use crate::custom_image::ImageDigest;
use crate::digest::raw_hex_sha256;
use crate::ids::WorkspaceId;
use crate::text::refusals;
use crate::{Error, Result};
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub mod exceptions;
pub mod inventory;
#[cfg(test)]
mod tests;

pub use exceptions::{
	Approver, ExceptionScope, ExceptionTarget, MAX_EXCEPTION_DAYS, NewPolicyException,
	PolicyException,
};
pub use inventory::plugin_inventory;

/// Standard SPDX marker for an unknown or undeclared license (`contracts.md` #3).
pub const UNKNOWN_LICENSE: &str = "NOASSERTION";

/// Evidence is considered stale once it reaches this age (24 hours).
pub const EVIDENCE_MAX_AGE: Duration = Duration::hours(24);

/// Known package registry hosts governed by `allowed_sources` in Egress (`PO.md`).
pub const PACKAGE_HOSTS: &[&str] = &[
	"pypi.org",
	"files.pythonhosted.org",
	"registry.npmjs.org",
	"registry.yarnpkg.com",
	"crates.io",
	"static.crates.io",
	"index.crates.io",
	"proxy.golang.org",
	"sum.golang.org",
	"rubygems.org",
	"repo.maven.apache.org",
	"repo1.maven.org",
	"api.nuget.org",
	"deb.debian.org",
	"security.debian.org",
	"archive.ubuntu.com",
	"security.ubuntu.com",
	"dl-cdn.alpinelinux.org",
	"jsr.io",
	"npm.jsr.io",
];

refusals! {
	/// Why a dependency policy gate refused an artifact or package.
	pub enum DependencyRefusal {
		Blocked => (
			"dependency_policy_blocked", FailsAgain,
			"Blocked by dependency policy."
		),
		ApprovalRequired => (
			"dependency_approval_required", FailsAgain,
			"Explicit approval or exception is required for high-severity findings."
		),
		InspectionPending => (
			"dependency_inspection_pending", MaySucceed,
			"Dependency inspection has not completed yet."
		),
		Malware => (
			"dependency_malware", FailsAgain,
			"Malware was detected; use is permanently rejected."
		),
		EvidenceStale => (
			"dependency_evidence_stale", MaySucceed,
			"Dependency inspection evidence is stale and must be refreshed."
		),
	}
}

/// Normalize a source origin URL to canonical `https://host[:port]` (lowercase, no path,
/// query, fragment, or credentials). Default port `:443` is omitted.
pub fn normalize_source(raw: &str) -> Result<String> {
	let trimmed = raw.trim();
	if trimmed.is_empty() || trimmed != raw {
		return Err(Error::Invalid(
			"Source origin must not have leading or trailing whitespace".into(),
		));
	}
	let parsed = url::Url::parse(trimmed)
		.map_err(|_| Error::Invalid(format!("Invalid source origin: {trimmed}")))?;
	if parsed.scheme() != "https" {
		return Err(Error::Invalid(format!(
			"Source origin must use https://: {trimmed}"
		)));
	}
	if !parsed.username().is_empty() || parsed.password().is_some() {
		return Err(Error::Invalid(
			"Source origin must not contain credentials".into(),
		));
	}
	if parsed.query().is_some() || parsed.fragment().is_some() {
		return Err(Error::Invalid(
			"Source origin must not contain a query or fragment".into(),
		));
	}
	if parsed.path() != "/" && !parsed.path().is_empty() {
		return Err(Error::Invalid(
			"Source origin must not contain a path".into(),
		));
	}
	let host = parsed
		.host_str()
		.filter(|h| !h.is_empty())
		.ok_or_else(|| Error::Invalid("Source origin requires a host".into()))?
		.to_ascii_lowercase();
	let canonical = match parsed.port() {
		Some(port) if port != 443 => format!("https://{host}:{port}"),
		_ => format!("https://{host}"),
	};
	Ok(canonical)
}

/// Extract lowercase host from a canonical `https://host[:port]` source string.
pub fn source_host(source: &str) -> Option<String> {
	let url = url::Url::parse(source).ok()?;
	url.host_str().map(str::to_ascii_lowercase)
}

/// Normalize package names per ecosystem (PEP 503 for PyPI/Python, lowercase for npm/jsr/etc.).
pub fn normalize_package_name(ecosystem: &str, name: &str) -> String {
	let eco = ecosystem.trim().to_ascii_lowercase();
	let trimmed = name.trim().to_ascii_lowercase();
	if matches!(eco.as_str(), "pypi" | "python" | "pip") {
		let mut out = String::with_capacity(trimmed.len());
		let mut prev_sep = false;
		for ch in trimmed.chars() {
			if matches!(ch, '-' | '_' | '.') {
				if !prev_sep {
					out.push('-');
					prev_sep = true;
				}
			} else {
				out.push(ch);
				prev_sep = false;
			}
		}
		out
	} else {
		trimmed
	}
}

/// Normalize ecosystem identifier to canonical lowercase form.
pub fn normalize_ecosystem(ecosystem: &str) -> String {
	match ecosystem.trim().to_ascii_lowercase().as_str() {
		"python" | "pip" => "pypi".to_owned(),
		other => other.to_owned(),
	}
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
	pub inspect_before_install: bool,
	pub require_known_licenses: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub allowed_sources: Option<BTreeSet<String>>,
	pub banned_licenses: BTreeSet<String>,
	pub banned_packages: Vec<Ban>,
	pub blocked_advisories: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Ban {
	pub ecosystem: String,
	pub name: String,
	/// `None` bans every version, including non-SemVer distributions.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub version: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub semver: Option<String>,
}

impl Ban {
	pub fn validate(&self) -> Result<()> {
		if self.name.trim().is_empty()
			|| self.name.trim() != self.name
			|| self.ecosystem.trim().is_empty()
			|| self.ecosystem.trim() != self.ecosystem
			|| self
				.version
				.as_ref()
				.is_some_and(|s| s.trim().is_empty() || s.trim() != s)
			|| self
				.semver
				.as_ref()
				.is_some_and(|s| self.version.is_some() || semver::VersionReq::parse(s).is_err())
		{
			return Err(Error::Invalid(
				"A ban needs an ecosystem, a package and at most one valid version selector".into(),
			));
		}
		Ok(())
	}

	pub fn matches_package(&self, ecosystem: &str, name: &str) -> bool {
		normalize_ecosystem(&self.ecosystem) == normalize_ecosystem(ecosystem)
			&& normalize_package_name(&self.ecosystem, &self.name)
				== normalize_package_name(ecosystem, name)
	}

	pub fn to_rule(&self) -> Rule {
		Rule::Package {
			ecosystem: normalize_ecosystem(&self.ecosystem),
			name: normalize_package_name(&self.ecosystem, &self.name),
			version: self.version.clone(),
			semver: self.semver.clone(),
		}
	}
}

impl Policy {
	pub fn validate(&self) -> Result<()> {
		if let Some(sources) = &self.allowed_sources {
			for source in sources {
				let normalized = normalize_source(source)?;
				if normalized != *source {
					return Err(Error::Invalid(format!(
						"Source origin must be canonical lowercase https://host[:port]: expected {normalized}, got {source}"
					)));
				}
			}
		}
		for license in &self.banned_licenses {
			if license.trim().is_empty() || license.trim() != license {
				return Err(Error::Invalid(
					"Banned license identifier must be non-empty without surrounding whitespace"
						.into(),
				));
			}
		}
		for advisory in &self.blocked_advisories {
			if advisory.trim().is_empty() || advisory.trim() != advisory {
				return Err(Error::Invalid(
					"Blocked advisory identifier must be non-empty without surrounding whitespace"
						.into(),
				));
			}
		}
		for ban in &self.banned_packages {
			ban.validate()?;
		}
		Ok(())
	}

	pub fn parse(text: &str) -> Result<Self> {
		let policy: Self = toml::from_str(text)
			.map_err(|e| Error::Invalid(format!("Invalid dependency policy: {e}")))?;
		policy.validate()?;
		Ok(policy)
	}

	pub fn export(&self) -> Result<String> {
		self.validate()?;
		toml::to_string_pretty(self).map_err(|e| Error::Invalid(e.to_string()))
	}

	/// An omitted allowlist leaves the other authority's list unchanged.
	pub fn tighten(mut self, tenant: Self) -> Self {
		self.inspect_before_install |= tenant.inspect_before_install;
		self.require_known_licenses |= tenant.require_known_licenses;
		if let Some(sources) = tenant.allowed_sources {
			match &mut self.allowed_sources {
				Some(allowed) => allowed.retain(|source| sources.contains(source)),
				None => self.allowed_sources = Some(sources),
			}
		}
		self.banned_packages.extend(tenant.banned_packages);
		self.banned_licenses.extend(tenant.banned_licenses);
		self.blocked_advisories.extend(tenant.blocked_advisories);
		self
	}

	/// Convenience helper to pre-screen a standalone `Policy` with no Deployment mandatory
	/// rules and no exceptions.
	pub fn prescreen(
		&self,
		ecosystem: &str,
		name: &str,
		version: Option<&str>,
		source: &str,
	) -> Vec<Finding> {
		let combined = DependencyPolicy {
			deployment: DeploymentPolicy::default(),
			tenant: self.clone(),
			exceptions: BTreeMap::new(),
			revision: 0,
		};
		combined.prescreen(ecosystem, name, version, source)
	}

	/// Convenience helper to evaluate a standalone `Policy` with no Deployment mandatory
	/// rules and no exceptions.
	pub fn evaluate(&self, evidence: &Evidence, now: DateTime<Utc>) -> Evaluation {
		let combined = DependencyPolicy {
			deployment: DeploymentPolicy::default(),
			tenant: self.clone(),
			exceptions: BTreeMap::new(),
			revision: 0,
		};
		combined.evaluate(
			evidence,
			EvalContext {
				workspace: None,
				now,
			},
		)
	}
}

/// Identifies a specific rule in a policy, used for mandatory markers, exceptions,
/// findings, and UI controls.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Rule {
	InspectBeforeInstall,
	RequireKnownLicenses,
	Sources,
	License {
		id: String,
	},
	Package {
		ecosystem: String,
		name: String,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		version: Option<String>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		semver: Option<String>,
	},
	Advisory {
		id: String,
	},
	Severity {
		severity: Severity,
	},
}

impl Rule {
	/// Stable human- and UI-friendly identifier for this rule.
	pub fn stable_id(&self) -> String {
		match self {
			Self::InspectBeforeInstall => "inspect_before_install".into(),
			Self::RequireKnownLicenses => "require_known_licenses".into(),
			Self::Sources => "sources".into(),
			Self::License { id } => format!("license:{id}"),
			Self::Package {
				ecosystem,
				name,
				version,
				semver,
			} => match (version, semver) {
				(Some(v), _) => format!("package:{ecosystem}:{name}@{v}"),
				(None, Some(s)) => format!("package:{ecosystem}:{name}@{s}"),
				(None, None) => format!("package:{ecosystem}:{name}"),
			},
			Self::Advisory { id } => format!("advisory:{id}"),
			Self::Severity { severity } => format!("severity:{}", severity.as_str()),
		}
	}

	pub fn validate(&self) -> Result<()> {
		match self {
			Self::InspectBeforeInstall | Self::RequireKnownLicenses | Self::Sources => Ok(()),
			Self::License { id } | Self::Advisory { id } => {
				if id.trim().is_empty() || id.trim() != id {
					return Err(Error::Invalid("Rule id must be non-empty".into()));
				}
				Ok(())
			}
			Self::Package {
				ecosystem,
				name,
				version,
				semver,
			} => Ban {
				ecosystem: ecosystem.clone(),
				name: name.clone(),
				version: version.clone(),
				semver: semver.clone(),
			}
			.validate(),
			Self::Severity { severity } => match severity {
				Severity::High | Severity::Critical | Severity::Unknown => Ok(()),
				_ => Err(Error::Invalid(
					"Severity rules only apply to high, critical, or unknown severity".into(),
				)),
			},
		}
	}
}

/// Deployment-wide minimum policy with mandatory rule markers and custom image toggle.
///
/// Uses a flat wire struct with `deny_unknown_fields` because `serde(flatten)` does not
/// combine with `deny_unknown_fields`.
#[derive(Clone, Debug, PartialEq, Eq, JsonSchema)]
#[schemars(with = "DeploymentPolicyWire")]
pub struct DeploymentPolicy {
	pub rules: Policy,
	pub mandatory: BTreeSet<Rule>,
	pub custom_images: bool,
}

impl Default for DeploymentPolicy {
	fn default() -> Self {
		Self {
			rules: Policy::default(),
			mandatory: BTreeSet::new(),
			custom_images: true,
		}
	}
}

fn default_custom_images() -> bool {
	true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
struct DeploymentPolicyWire {
	inspect_before_install: bool,
	require_known_licenses: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	allowed_sources: Option<BTreeSet<String>>,
	banned_licenses: BTreeSet<String>,
	banned_packages: Vec<Ban>,
	blocked_advisories: BTreeSet<String>,
	mandatory: BTreeSet<Rule>,
	#[serde(default = "default_custom_images")]
	custom_images: bool,
}

impl Default for DeploymentPolicyWire {
	fn default() -> Self {
		Self {
			inspect_before_install: false,
			require_known_licenses: false,
			allowed_sources: None,
			banned_licenses: BTreeSet::new(),
			banned_packages: Vec::new(),
			blocked_advisories: BTreeSet::new(),
			mandatory: BTreeSet::new(),
			custom_images: true,
		}
	}
}

impl From<&DeploymentPolicy> for DeploymentPolicyWire {
	fn from(policy: &DeploymentPolicy) -> Self {
		Self {
			inspect_before_install: policy.rules.inspect_before_install,
			require_known_licenses: policy.rules.require_known_licenses,
			allowed_sources: policy.rules.allowed_sources.clone(),
			banned_licenses: policy.rules.banned_licenses.clone(),
			banned_packages: policy.rules.banned_packages.clone(),
			blocked_advisories: policy.rules.blocked_advisories.clone(),
			mandatory: policy.mandatory.clone(),
			custom_images: policy.custom_images,
		}
	}
}

impl From<DeploymentPolicyWire> for DeploymentPolicy {
	fn from(wire: DeploymentPolicyWire) -> Self {
		Self {
			rules: Policy {
				inspect_before_install: wire.inspect_before_install,
				require_known_licenses: wire.require_known_licenses,
				allowed_sources: wire.allowed_sources,
				banned_licenses: wire.banned_licenses,
				banned_packages: wire.banned_packages,
				blocked_advisories: wire.blocked_advisories,
			},
			mandatory: wire.mandatory,
			custom_images: wire.custom_images,
		}
	}
}

impl Serialize for DeploymentPolicy {
	fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
		DeploymentPolicyWire::from(self).serialize(serializer)
	}
}

impl<'de> Deserialize<'de> for DeploymentPolicy {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
		DeploymentPolicyWire::deserialize(deserializer).map(Self::from)
	}
}

impl DeploymentPolicy {
	pub fn validate(&self) -> Result<()> {
		self.rules.validate()?;
		for rule in &self.mandatory {
			rule.validate()?;
			let present = match rule {
				Rule::InspectBeforeInstall => self.rules.inspect_before_install,
				Rule::RequireKnownLicenses => self.rules.require_known_licenses,
				Rule::Sources => self.rules.allowed_sources.is_some(),
				Rule::License { id } => self.rules.banned_licenses.contains(id),
				Rule::Package {
					ecosystem,
					name,
					version,
					semver,
				} => self.rules.banned_packages.iter().any(|ban| {
					ban.matches_package(ecosystem, name)
						&& ban.version == *version
						&& ban.semver == *semver
				}),
				Rule::Advisory { id } => self.rules.blocked_advisories.contains(id),
				Rule::Severity { severity } => {
					matches!(severity, Severity::High | Severity::Critical)
				}
			};
			if !present {
				return Err(Error::Invalid(format!(
					"Mandatory rule {} must be active in deployment rules or be Severity High/Critical",
					rule.stable_id()
				)));
			}
		}
		Ok(())
	}

	pub fn parse(text: &str) -> Result<Self> {
		let policy: Self = toml::from_str(text)
			.map_err(|e| Error::Invalid(format!("Invalid deployment dependency policy: {e}")))?;
		policy.validate()?;
		Ok(policy)
	}

	pub fn export(&self) -> Result<String> {
		self.validate()?;
		toml::to_string_pretty(self).map_err(|e| Error::Invalid(e.to_string()))
	}
}

#[derive(
	Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Subject {
	OfficialImage,
	CustomImage,
	AgentPlugin,
	RuntimePackage,
	Marketplace,
}

impl Subject {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::OfficialImage => "official_image",
			Self::CustomImage => "custom_image",
			Self::AgentPlugin => "agent_plugin",
			Self::RuntimePackage => "runtime_package",
			Self::Marketplace => "marketplace",
		}
	}

	pub fn is_image(self) -> bool {
		matches!(self, Self::OfficialImage | Self::CustomImage)
	}
}

impl std::fmt::Display for Subject {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(self.as_str())
	}
}

impl std::str::FromStr for Subject {
	type Err = Error;

	fn from_str(s: &str) -> Result<Self> {
		match s {
			"official_image" => Ok(Self::OfficialImage),
			"custom_image" => Ok(Self::CustomImage),
			"agent_plugin" => Ok(Self::AgentPlugin),
			"runtime_package" => Ok(Self::RuntimePackage),
			"marketplace" => Ok(Self::Marketplace),
			_ => Err(Error::Invalid(format!("Unknown dependency subject: {s}"))),
		}
	}
}

#[derive(
	Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
	Negligible,
	Low,
	Medium,
	High,
	Critical,
	Unknown,
}

impl Severity {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Negligible => "negligible",
			Self::Low => "low",
			Self::Medium => "medium",
			Self::High => "high",
			Self::Critical => "critical",
			Self::Unknown => "unknown",
		}
	}
}

/// One component in an artifact's inventory (`contracts.md` #3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Component {
	pub ecosystem: String,
	pub name: String,
	pub version: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub purl: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub source: Option<String>,
	#[serde(default)]
	pub licenses: BTreeSet<String>,
}

/// Software inventory produced by inspection or lockfile extraction (`contracts.md` #3).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Inventory {
	pub components: Vec<Component>,
	pub complete: bool,
}

/// One vulnerability advisory match against a component (`contracts.md` #3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AdvisoryMatch {
	pub id: String,
	pub severity: Severity,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub component_purl: Option<String>,
	pub component_name: String,
	pub component_version: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub fixed_in: Option<String>,
}

/// Outcome of scanning actual artifact bytes for malware (`IN6`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum FileVerdict {
	NotScanned,
	Clean,
	Malware {
		#[serde(default)]
		signatures: Vec<String>,
	},
	Incomplete {
		reason: String,
	},
}

/// File-level malware scan metadata (`IN6`, `IN7`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FileScan {
	pub verdict: FileVerdict,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub rules_version: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub scanned_at: Option<DateTime<Utc>>,
	#[serde(default)]
	pub files: u64,
	#[serde(default)]
	pub bytes: u64,
}

/// Policy-free inspection evidence evaluated per Tenant (`contracts.md` #3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
	pub subject: Subject,
	/// `sha256:<64 hex>` for image subjects; bare 64 lowercase hex for files/plugins/packages.
	pub sha256: String,
	pub inventory: Inventory,
	#[serde(default)]
	pub matches: Vec<AdvisoryMatch>,
	#[serde(default)]
	pub malware: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub scan: Option<FileScan>,
	pub evaluated_at: DateTime<Utc>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub recalled: Option<String>,
}

impl Evidence {
	pub fn digest_valid(&self) -> bool {
		if self.subject.is_image() {
			ImageDigest::parse(&self.sha256).is_ok()
		} else {
			self.sha256.parse::<Digest>().is_ok()
		}
	}

	pub fn is_malware(&self) -> bool {
		self.malware
			|| matches!(
				self.scan,
				Some(FileScan {
					verdict: FileVerdict::Malware { .. },
					..
				})
			)
	}
}

#[derive(
	Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
	Allow,
	ApprovalRequired,
	Block,
	RejectMalware,
}

impl Decision {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Allow => "allow",
			Self::ApprovalRequired => "approval_required",
			Self::Block => "block",
			Self::RejectMalware => "reject_malware",
		}
	}
}

#[derive(
	Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
	Deployment,
	Tenant,
	Builtin,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FindingReason {
	Malware {
		#[serde(default)]
		signatures: Vec<String>,
	},
	Recalled {
		reason: String,
	},
	IncompleteEvidence {
		detail: String,
	},
	EvidenceStale,
	IncompleteInventory {
		detail: String,
	},
	UnknownLicense,
	SourceNotAllowed {
		source: String,
	},
	ProhibitedLicense {
		license: String,
	},
	ProhibitedPackage {
		ecosystem: String,
		name: String,
		version: String,
	},
	UnparseableVersion {
		ecosystem: String,
		name: String,
		version: String,
		semver: String,
	},
	BlockedAdvisory {
		id: String,
		severity: Severity,
	},
	AdvisorySeverity {
		id: String,
		severity: Severity,
	},
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Finding {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub package_index: Option<usize>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub component: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub version: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub id: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub severity: Option<Severity>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub rule: Option<Rule>,
	pub origin: Origin,
	pub decision: Decision,
	pub reason: FindingReason,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub waived_by: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Evaluation {
	pub decision: Decision,
	pub inspect_before_install: bool,
	pub findings: Vec<Finding>,
	#[serde(default)]
	pub high_ids: BTreeSet<String>,
	pub valid_until: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug)]
pub struct EvalContext {
	pub workspace: Option<WorkspaceId>,
	pub now: DateTime<Utc>,
}

/// Complete policy context for one Tenant: Deployment minimum + Tenant tightening + exceptions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DependencyPolicy {
	pub deployment: DeploymentPolicy,
	pub tenant: Policy,
	#[serde(default)]
	pub exceptions: BTreeMap<Uuid, PolicyException>,
	#[serde(default)]
	pub revision: i64,
}

impl DependencyPolicy {
	/// Effective tightened policy for display, TOML export, host enforcement, and inspect flag.
	/// Never use `effective()` to decide mandatory authority — use [`Self::evaluate`].
	pub fn effective(&self) -> Policy {
		self.deployment.rules.clone().tighten(self.tenant.clone())
	}

	/// Deterministic SHA-256 hex digest of the Deployment policy, Tenant policy, and active exceptions.
	pub fn policy_sha256(&self) -> String {
		let bytes = serde_json::to_vec(self).unwrap_or_default();
		raw_hex_sha256(&bytes)
	}

	/// Whether `host` is a known package registry host forbidden by the effective `allowed_sources`.
	pub fn package_host_denied(&self, host: &str) -> bool {
		let host = host.trim().to_ascii_lowercase();
		if !PACKAGE_HOSTS.contains(&host.as_str()) {
			return false;
		}
		let effective = self.effective();
		let Some(allowed) = effective.allowed_sources else {
			return false;
		};
		!allowed
			.iter()
			.any(|source| source_host(source).as_deref() == Some(host.as_str()))
	}

	/// Package-gateway pre-screen with active exception evaluation (`Subject::RuntimePackage`).
	#[allow(clippy::too_many_arguments)]
	pub fn prescreen_at(
		&self,
		subject: Subject,
		ecosystem: &str,
		name: &str,
		version: Option<&str>,
		source: &str,
		sha256: Option<&str>,
		at: EvalContext,
	) -> Vec<Finding> {
		let mut findings = self.prescreen(ecosystem, name, version, source);
		let normalized_eco = normalize_ecosystem(ecosystem);
		let normalized_name = normalize_package_name(&normalized_eco, name);
		let canonical_source = normalize_source(source).ok();

		for finding in &mut findings {
			if finding.decision == Decision::Allow {
				continue;
			}
			let Some(rule) = &finding.rule else {
				continue;
			};
			let is_mandatory = self.is_mandatory_for(finding.origin, rule);
			let matched = self.exceptions.values().find(|ex| {
				ex.is_live(at.now)
					&& ex.rule == *rule
					&& ex.scope.subject == subject
					&& ex.scope.covers_workspace(at.workspace)
					&& (!is_mandatory || matches!(ex.approved_by, Approver::Deployment { .. }))
					&& match &ex.scope.target {
						ExceptionTarget::Digest { sha256: target_sha } => {
							sha256.is_some_and(|s| s == target_sha)
						}
						ExceptionTarget::Package {
							ecosystem: ex_eco,
							name: ex_name,
							version: ex_ver,
						} => {
							normalize_ecosystem(ex_eco) == normalized_eco
								&& normalize_package_name(ex_eco, ex_name) == normalized_name
								&& match (ex_ver.as_deref(), version) {
									(None, _) => true,
									(Some(ev), Some(v)) => ev == v,
									(Some(_), None) => false,
								}
						}
						ExceptionTarget::Source { url } => {
							canonical_source.as_deref() == Some(url.as_str())
						}
					}
			});
			if let Some(ex) = matched {
				finding.waived_by = Some(ex.id);
				finding.decision = Decision::Allow;
			}
		}
		findings
	}

	/// Package-gateway pre-screen called by S5 before downloading or serving cached packages.
	/// Evaluates both Deployment and Tenant rules for allowed sources and banned packages/versions.
	pub fn prescreen(
		&self,
		ecosystem: &str,
		name: &str,
		version: Option<&str>,
		source: &str,
	) -> Vec<Finding> {
		let mut findings = Vec::new();
		let canonical_source = normalize_source(source).ok();
		let normalized_eco = normalize_ecosystem(ecosystem);
		let normalized_name = normalize_package_name(&normalized_eco, name);

		for (origin, policy) in [
			(Origin::Deployment, &self.deployment.rules),
			(Origin::Tenant, &self.tenant),
		] {
			if let Some(allowed) = &policy.allowed_sources {
				let ok = canonical_source
					.as_ref()
					.is_some_and(|src| allowed.contains(src));
				if !ok {
					findings.push(Finding {
						package_index: Some(0),
						component: Some(normalized_name.clone()),
						version: version.map(str::to_owned),
						id: None,
						severity: None,
						rule: Some(Rule::Sources),
						origin,
						decision: Decision::Block,
						reason: FindingReason::SourceNotAllowed {
							source: canonical_source
								.clone()
								.unwrap_or_else(|| source.to_owned()),
						},
						waived_by: None,
					});
				}
			}

			for ban in policy
				.banned_packages
				.iter()
				.filter(|b| b.matches_package(&normalized_eco, &normalized_name))
			{
				let rule = ban.to_rule();
				match (version, &ban.version, &ban.semver) {
					(None, None, None) => {
						findings.push(Finding {
							package_index: Some(0),
							component: Some(normalized_name.clone()),
							version: None,
							id: None,
							severity: None,
							rule: Some(rule),
							origin,
							decision: Decision::Block,
							reason: FindingReason::ProhibitedPackage {
								ecosystem: normalized_eco.clone(),
								name: normalized_name.clone(),
								version: "*".into(),
							},
							waived_by: None,
						});
					}
					(None, Some(_), _) | (None, _, Some(_)) => {
						// Version-specific ban cannot be evaluated until a version is known.
					}
					(Some(ver), _, Some(range)) => {
						match (
							semver::VersionReq::parse(range),
							semver::Version::parse(ver),
						) {
							(Ok(req), Ok(parsed)) if !req.matches(&parsed) => {}
							(Ok(_), Ok(_)) => findings.push(Finding {
								package_index: Some(0),
								component: Some(normalized_name.clone()),
								version: Some(ver.to_owned()),
								id: None,
								severity: None,
								rule: Some(rule),
								origin,
								decision: Decision::Block,
								reason: FindingReason::ProhibitedPackage {
									ecosystem: normalized_eco.clone(),
									name: normalized_name.clone(),
									version: ver.to_owned(),
								},
								waived_by: None,
							}),
							_ => findings.push(Finding {
								package_index: Some(0),
								component: Some(normalized_name.clone()),
								version: Some(ver.to_owned()),
								id: None,
								severity: None,
								rule: Some(rule),
								origin,
								decision: Decision::Block,
								reason: FindingReason::UnparseableVersion {
									ecosystem: normalized_eco.clone(),
									name: normalized_name.clone(),
									version: ver.to_owned(),
									semver: range.clone(),
								},
								waived_by: None,
							}),
						}
					}
					(Some(ver), exact, None) => {
						if exact.as_ref().is_none_or(|v| v == ver) {
							findings.push(Finding {
								package_index: Some(0),
								component: Some(normalized_name.clone()),
								version: Some(ver.to_owned()),
								id: None,
								severity: None,
								rule: Some(rule),
								origin,
								decision: Decision::Block,
								reason: FindingReason::ProhibitedPackage {
									ecosystem: normalized_eco.clone(),
									name: normalized_name.clone(),
									version: ver.to_owned(),
								},
								waived_by: None,
							});
						}
					}
				}
			}
		}

		findings
	}

	/// Evaluate policy-free evidence against Deployment rules, Tenant rules, builtin
	/// severity/integrity checks, and active exceptions.
	pub fn evaluate(&self, evidence: &Evidence, at: EvalContext) -> Evaluation {
		use Decision::*;
		let inspect_before_install =
			self.deployment.rules.inspect_before_install || self.tenant.inspect_before_install;
		let mut findings = Vec::new();

		// 1. Non-waivable integrity, malware, recall, and freshness checks.
		if evidence.is_malware() {
			let signatures = match &evidence.scan {
				Some(FileScan {
					verdict: FileVerdict::Malware { signatures },
					..
				}) => signatures.clone(),
				_ => Vec::new(),
			};
			findings.push(Finding {
				package_index: None,
				component: None,
				version: None,
				id: None,
				severity: None,
				rule: None,
				origin: Origin::Builtin,
				decision: RejectMalware,
				reason: FindingReason::Malware { signatures },
				waived_by: None,
			});
		}

		if let Some(reason) = &evidence.recalled {
			findings.push(Finding {
				package_index: None,
				component: None,
				version: None,
				id: None,
				severity: None,
				rule: None,
				origin: Origin::Builtin,
				decision: Block,
				reason: FindingReason::Recalled {
					reason: reason.clone(),
				},
				waived_by: None,
			});
		}

		match &evidence.scan {
			Some(FileScan {
				verdict: FileVerdict::NotScanned,
				..
			}) => findings.push(Finding {
				package_index: None,
				component: None,
				version: None,
				id: None,
				severity: None,
				rule: None,
				origin: Origin::Builtin,
				decision: Block,
				reason: FindingReason::IncompleteEvidence {
					detail: "file malware scan not performed".into(),
				},
				waived_by: None,
			}),
			Some(FileScan {
				verdict: FileVerdict::Incomplete { reason },
				..
			}) => findings.push(Finding {
				package_index: None,
				component: None,
				version: None,
				id: None,
				severity: None,
				rule: None,
				origin: Origin::Builtin,
				decision: Block,
				reason: FindingReason::IncompleteEvidence {
					detail: format!("incomplete file scan: {reason}"),
				},
				waived_by: None,
			}),
			None if evidence.subject.is_image() => findings.push(Finding {
				package_index: None,
				component: None,
				version: None,
				id: None,
				severity: None,
				rule: None,
				origin: Origin::Builtin,
				decision: Block,
				reason: FindingReason::IncompleteEvidence {
					detail: "image file malware scan missing".into(),
				},
				waived_by: None,
			}),
			_ => {}
		}

		if !evidence.inventory.complete {
			findings.push(Finding {
				package_index: None,
				component: None,
				version: None,
				id: None,
				severity: None,
				rule: None,
				origin: Origin::Builtin,
				decision: Block,
				reason: FindingReason::IncompleteEvidence {
					detail: "inventory is incomplete".into(),
				},
				waived_by: None,
			});
		}
		if !evidence.digest_valid() {
			findings.push(Finding {
				package_index: None,
				component: None,
				version: None,
				id: None,
				severity: None,
				rule: None,
				origin: Origin::Builtin,
				decision: Block,
				reason: FindingReason::IncompleteEvidence {
					detail: "invalid artifact digest".into(),
				},
				waived_by: None,
			});
		}
		if evidence.inventory.components.is_empty() {
			findings.push(Finding {
				package_index: None,
				component: None,
				version: None,
				id: None,
				severity: None,
				rule: None,
				origin: Origin::Builtin,
				decision: Block,
				reason: FindingReason::IncompleteEvidence {
					detail: "inventory has no components".into(),
				},
				waived_by: None,
			});
		}
		if evidence.evaluated_at > at.now || at.now - evidence.evaluated_at >= EVIDENCE_MAX_AGE {
			findings.push(Finding {
				package_index: None,
				component: None,
				version: None,
				id: None,
				severity: None,
				rule: None,
				origin: Origin::Builtin,
				decision: Block,
				reason: FindingReason::EvidenceStale,
				waived_by: None,
			});
		}

		// 2. Per-component checks against each authority separately.
		for (index, comp) in evidence.inventory.components.iter().enumerate() {
			let at_idx = Some(index);
			let invalid_fields = [&comp.ecosystem, &comp.name, &comp.version]
				.iter()
				.any(|s| s.trim().is_empty() || s.trim() != s.as_str())
				|| comp
					.licenses
					.iter()
					.any(|s| s.trim().is_empty() || s.trim() != s);
			if invalid_fields {
				findings.push(Finding {
					package_index: at_idx,
					component: Some(comp.name.clone()),
					version: Some(comp.version.clone()),
					id: None,
					severity: None,
					rule: None,
					origin: Origin::Builtin,
					decision: Block,
					reason: FindingReason::IncompleteInventory {
						detail: "component has empty or malformed fields".into(),
					},
					waived_by: None,
				});
			}

			let has_unknown_license =
				comp.licenses.is_empty() || comp.licenses.contains(UNKNOWN_LICENSE);
			if has_unknown_license {
				let mut blocked_by_authority = false;
				for (origin, policy) in [
					(Origin::Deployment, &self.deployment.rules),
					(Origin::Tenant, &self.tenant),
				] {
					if policy.require_known_licenses {
						blocked_by_authority = true;
						findings.push(Finding {
							package_index: at_idx,
							component: Some(comp.name.clone()),
							version: Some(comp.version.clone()),
							id: None,
							severity: None,
							rule: Some(Rule::RequireKnownLicenses),
							origin,
							decision: Block,
							reason: FindingReason::UnknownLicense,
							waived_by: None,
						});
					}
				}
				if !blocked_by_authority {
					findings.push(Finding {
						package_index: at_idx,
						component: Some(comp.name.clone()),
						version: Some(comp.version.clone()),
						id: None,
						severity: None,
						rule: None,
						origin: Origin::Builtin,
						decision: Allow,
						reason: FindingReason::UnknownLicense,
						waived_by: None,
					});
				}
			}

			let normalized_eco = normalize_ecosystem(&comp.ecosystem);
			let normalized_name = normalize_package_name(&normalized_eco, &comp.name);

			for (origin, policy) in [
				(Origin::Deployment, &self.deployment.rules),
				(Origin::Tenant, &self.tenant),
			] {
				if let Some(allowed) = &policy.allowed_sources {
					let first_party_plugin =
						normalized_eco == "agent-plugin" && comp.source.is_none();
					let source_ok = first_party_plugin
						|| comp
							.source
							.as_deref()
							.and_then(|s| normalize_source(s).ok())
							.is_some_and(|norm| allowed.contains(&norm));
					if !source_ok {
						findings.push(Finding {
							package_index: at_idx,
							component: Some(comp.name.clone()),
							version: Some(comp.version.clone()),
							id: None,
							severity: None,
							rule: Some(Rule::Sources),
							origin,
							decision: Block,
							reason: FindingReason::SourceNotAllowed {
								source: comp.source.clone().unwrap_or_default(),
							},
							waived_by: None,
						});
					}
				}

				for license in policy.banned_licenses.intersection(&comp.licenses) {
					findings.push(Finding {
						package_index: at_idx,
						component: Some(comp.name.clone()),
						version: Some(comp.version.clone()),
						id: None,
						severity: None,
						rule: Some(Rule::License {
							id: license.clone(),
						}),
						origin,
						decision: Block,
						reason: FindingReason::ProhibitedLicense {
							license: license.clone(),
						},
						waived_by: None,
					});
				}

				for ban in policy
					.banned_packages
					.iter()
					.filter(|b| b.matches_package(&normalized_eco, &normalized_name))
				{
					let rule = ban.to_rule();
					if let Some(range) = &ban.semver {
						match (
							semver::VersionReq::parse(range),
							semver::Version::parse(&comp.version),
						) {
							(Ok(req), Ok(ver)) if !req.matches(&ver) => continue,
							(Ok(_), Ok(_)) => {}
							_ => {
								findings.push(Finding {
									package_index: at_idx,
									component: Some(comp.name.clone()),
									version: Some(comp.version.clone()),
									id: None,
									severity: None,
									rule: Some(rule),
									origin,
									decision: Block,
									reason: FindingReason::UnparseableVersion {
										ecosystem: normalized_eco.clone(),
										name: normalized_name.clone(),
										version: comp.version.clone(),
										semver: range.clone(),
									},
									waived_by: None,
								});
								continue;
							}
						}
					}
					if ban.version.as_ref().is_none_or(|v| *v == comp.version) {
						findings.push(Finding {
							package_index: at_idx,
							component: Some(comp.name.clone()),
							version: Some(comp.version.clone()),
							id: None,
							severity: None,
							rule: Some(rule),
							origin,
							decision: Block,
							reason: FindingReason::ProhibitedPackage {
								ecosystem: normalized_eco.clone(),
								name: normalized_name.clone(),
								version: comp.version.clone(),
							},
							waived_by: None,
						});
					}
				}
			}
		}

		// 3. Advisory matches across components.
		for adv in &evidence.matches {
			let pkg_idx = evidence.inventory.components.iter().position(|c| {
				if let (Some(ap), Some(cp)) = (&adv.component_purl, &c.purl)
					&& ap == cp
				{
					return true;
				}
				normalize_package_name(&c.ecosystem, &c.name)
					== normalize_package_name(&c.ecosystem, &adv.component_name)
					&& c.version == adv.component_version
			});

			let malformed_id = adv.id.trim().is_empty() || adv.id.trim() != adv.id;
			if malformed_id {
				findings.push(Finding {
					package_index: pkg_idx,
					component: Some(adv.component_name.clone()),
					version: Some(adv.component_version.clone()),
					id: Some(adv.id.clone()),
					severity: Some(adv.severity),
					rule: None,
					origin: Origin::Builtin,
					decision: Block,
					reason: FindingReason::IncompleteInventory {
						detail: "advisory identifier is empty or malformed".into(),
					},
					waived_by: None,
				});
				continue;
			}

			let mut explicitly_blocked = false;
			for (origin, policy) in [
				(Origin::Deployment, &self.deployment.rules),
				(Origin::Tenant, &self.tenant),
			] {
				if policy.blocked_advisories.contains(&adv.id) {
					explicitly_blocked = true;
					findings.push(Finding {
						package_index: pkg_idx,
						component: Some(adv.component_name.clone()),
						version: Some(adv.component_version.clone()),
						id: Some(adv.id.clone()),
						severity: Some(adv.severity),
						rule: Some(Rule::Advisory { id: adv.id.clone() }),
						origin,
						decision: Block,
						reason: FindingReason::BlockedAdvisory {
							id: adv.id.clone(),
							severity: adv.severity,
						},
						waived_by: None,
					});
				}
			}

			if !explicitly_blocked {
				let (decision, rule) = match adv.severity {
					Severity::Critical => (
						Block,
						Some(Rule::Severity {
							severity: Severity::Critical,
						}),
					),
					Severity::High => (
						ApprovalRequired,
						Some(Rule::Severity {
							severity: Severity::High,
						}),
					),
					Severity::Unknown => (
						ApprovalRequired,
						Some(Rule::Severity {
							severity: Severity::Unknown,
						}),
					),
					Severity::Medium | Severity::Low | Severity::Negligible => (Allow, None),
				};
				findings.push(Finding {
					package_index: pkg_idx,
					component: Some(adv.component_name.clone()),
					version: Some(adv.component_version.clone()),
					id: Some(adv.id.clone()),
					severity: Some(adv.severity),
					rule,
					origin: Origin::Builtin,
					decision,
					reason: FindingReason::AdvisorySeverity {
						id: adv.id.clone(),
						severity: adv.severity,
					},
					waived_by: None,
				});
			}
		}

		// 4. Apply live exceptions to waivable findings.
		for finding in &mut findings {
			if finding.decision == Allow {
				continue;
			}
			let Some(rule) = &finding.rule else {
				// Malware, recall, incomplete evidence/inventory, and stale evidence have no rule
				// and are never waivable.
				continue;
			};
			let is_mandatory = self.is_mandatory_for(finding.origin, rule);
			let matched = self.exceptions.values().find(|ex| {
				ex.is_live(at.now)
					&& ex.rule == *rule
					&& ex.scope.subject == evidence.subject
					&& ex.scope.covers_workspace(at.workspace)
					&& ex.scope.matches_target(evidence, finding)
					&& (!is_mandatory || matches!(ex.approved_by, Approver::Deployment { .. }))
			});
			if let Some(ex) = matched {
				finding.waived_by = Some(ex.id);
				finding.decision = Allow;
			}
		}

		let decision = findings.iter().map(|f| f.decision).max().unwrap_or(Allow);
		let high_ids = findings
			.iter()
			.filter(|f| f.decision == ApprovalRequired)
			.filter_map(|f| {
				f.id.clone()
					.or_else(|| f.rule.as_ref().map(Rule::stable_id))
			})
			.collect();

		Evaluation {
			decision,
			inspect_before_install,
			findings,
			high_ids,
			valid_until: evidence.evaluated_at + EVIDENCE_MAX_AGE,
		}
	}

	/// Whether a Tenant administrator is prohibited from waiving `rule` when raised by `origin`.
	pub fn is_mandatory_for(&self, origin: Origin, rule: &Rule) -> bool {
		match origin {
			Origin::Deployment => self.deployment.mandatory.contains(rule),
			Origin::Builtin => {
				matches!(rule, Rule::Severity { .. }) && self.deployment.mandatory.contains(rule)
			}
			Origin::Tenant => false,
		}
	}

	/// Whether `rule` is marked mandatory by the Deployment (used to refuse Tenant exception grants).
	pub fn is_mandatory_rule(&self, rule: &Rule) -> bool {
		self.deployment.mandatory.contains(rule)
	}

	/// Enforce policy decision as a structured refusal.
	pub fn require(
		&self,
		evidence: &Evidence,
		at: EvalContext,
	) -> std::result::Result<Evaluation, DependencyRefusal> {
		let evaluation = self.evaluate(evidence, at);
		match evaluation.decision {
			Decision::Allow => Ok(evaluation),
			Decision::ApprovalRequired => Err(DependencyRefusal::ApprovalRequired),
			Decision::RejectMalware => Err(DependencyRefusal::Malware),
			Decision::Block => {
				let only_stale = evaluation
					.findings
					.iter()
					.filter(|f| f.decision == Decision::Block)
					.all(|f| matches!(f.reason, FindingReason::EvidenceStale));
				if only_stale {
					Err(DependencyRefusal::EvidenceStale)
				} else {
					Err(DependencyRefusal::Blocked)
				}
			}
		}
	}
}
