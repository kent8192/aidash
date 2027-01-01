//! Offline evaluation of inspection evidence (ADR 0295). Approval and
//! revocation are separate decisions made by the owner of the registry.
use crate::{Error, Result, capabilities::Digest};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
	pub inspect_before_install: bool,
	pub allowed_sources: Option<BTreeSet<String>>,
	pub banned_licenses: BTreeSet<String>,
	pub banned_packages: Vec<Ban>,
	pub blocked_advisories: BTreeSet<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Ban {
	pub ecosystem: String,
	pub name: String,
	/// None bans every version, including non-SemVer distributions.
	pub version: Option<String>,
	pub semver: Option<String>,
}

impl Policy {
	pub fn parse(text: &str) -> Result<Self> {
		let policy: Self = toml::from_str(text)
			.map_err(|e| Error::Invalid(format!("Invalid dependency policy: {e}")))?;
		for ban in &policy.banned_packages {
			if ban.name.trim().is_empty()
				|| ban.ecosystem.trim().is_empty()
				|| ban.version.as_ref().is_some_and(|s| s.trim().is_empty())
				|| ban
					.semver
					.as_ref()
					.is_some_and(|s| ban.version.is_some() || semver::VersionReq::parse(s).is_err())
			{
				return Err(Error::Invalid(
					"A ban needs an ecosystem, a package and at most one valid version selector"
						.into(),
				));
			}
		}
		Ok(policy)
	}

	pub fn export(&self) -> Result<String> {
		toml::to_string_pretty(self).map_err(|e| Error::Invalid(e.to_string()))
	}

	/// An omitted allowlist leaves the other authority's list unchanged.
	pub fn tighten(mut self, tenant: Self) -> Self {
		self.inspect_before_install |= tenant.inspect_before_install;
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
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Subject {
	OfficialImage,
	CustomImage,
	AgentPlugin,
	RuntimePackage,
	Marketplace,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
	pub subject: Subject,
	pub sha256: String,
	pub evaluated_at: DateTime<Utc>,
	pub complete: bool,
	pub malware: bool,
	pub packages: Vec<Package>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Package {
	pub ecosystem: String,
	pub name: String,
	pub version: String,
	pub source: String,
	pub licenses: BTreeSet<String>,
	pub advisories: Vec<Advisory>,
}

#[derive(Deserialize, Serialize, Clone, Copy, Debug, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
	Low,
	Medium,
	High,
	Critical,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Advisory {
	pub id: String,
	pub severity: Severity,
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
	Allow,
	ApprovalRequired,
	Block,
	RejectMalware,
}

#[derive(Serialize)]
pub struct Evaluation {
	pub decision: Decision,
	pub inspect_before_install: bool,
	pub findings: Vec<Finding>,
}

#[derive(Serialize)]
pub struct Finding {
	pub package_index: Option<usize>,
	pub reason: String,
	pub decision: Decision,
}

impl Evaluation {
	fn record(
		&mut self,
		package_index: Option<usize>,
		decision: Decision,
		reason: impl Into<String>,
	) {
		self.decision = self.decision.max(decision);
		self.findings.push(Finding {
			package_index,
			decision,
			reason: reason.into(),
		});
	}
}

impl Policy {
	pub fn evaluate(&self, evidence: &Evidence, now: DateTime<Utc>) -> Evaluation {
		use Decision::*;
		let mut report = Evaluation {
			decision: Allow,
			inspect_before_install: self.inspect_before_install,
			findings: vec![],
		};
		if evidence.malware {
			report.record(None, RejectMalware, "malware");
		}
		if !evidence.complete
			|| evidence.sha256.parse::<Digest>().is_err()
			|| evidence.packages.is_empty()
		{
			report.record(None, Block, "incomplete evidence");
		}
		if evidence.evaluated_at > now || now - evidence.evaluated_at >= Duration::hours(24) {
			report.record(None, Block, "refresh evidence");
		}
		for (index, p) in evidence.packages.iter().enumerate() {
			let at = Some(index);
			if [&p.ecosystem, &p.name, &p.version, &p.source]
				.iter()
				.any(|s| s.trim().is_empty() || s.trim() != s.as_str())
				|| p.licenses.is_empty()
				|| p.licenses
					.iter()
					.any(|s| s.trim().is_empty() || s.trim() != s)
			{
				report.record(at, Block, "incomplete inventory");
			}
			if self
				.allowed_sources
				.as_ref()
				.is_some_and(|s| !s.contains(&p.source))
			{
				report.record(at, Block, "source not allowed");
			}
			for license in self.banned_licenses.intersection(&p.licenses) {
				report.record(at, Block, format!("prohibited license {license}"));
			}
			for ban in self
				.banned_packages
				.iter()
				.filter(|b| b.ecosystem == p.ecosystem && b.name == p.name)
			{
				if let Some(range) = &ban.semver {
					match (
						semver::VersionReq::parse(range),
						semver::Version::parse(&p.version),
					) {
						(Ok(req), Ok(version)) if !req.matches(&version) => continue,
						(Ok(_), Ok(_)) => (),
						_ => {
							report.record(at, Block, "cannot evaluate version");
							continue;
						}
					}
				}
				if ban.version.as_ref().is_none_or(|v| *v == p.version) {
					report.record(at, Block, "prohibited package version");
				}
			}
			for advisory in &p.advisories {
				let decision = if advisory.id.trim().is_empty()
					|| advisory.id.trim() != advisory.id
					|| self.blocked_advisories.contains(&advisory.id)
				{
					Block
				} else {
					match advisory.severity {
						Severity::Critical => Block,
						Severity::High => ApprovalRequired,
						Severity::Low | Severity::Medium => Allow,
					}
				};
				report.record(
					at,
					decision,
					format!("{} ({:?})", advisory.id, advisory.severity),
				);
			}
		}
		report
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn reevaluation_preserves_minimums_and_exposes_each_finding() {
		let minimum = Policy::parse(
			r#"
inspect_before_install = true
allowed_sources = ["public", "mirror"]
banned_licenses = ["restricted"]
[[banned_packages]]
ecosystem = "npm"
name = "renderer"
semver = "<2.0.0"
"#,
		)
		.unwrap();
		let tenant = Policy::parse("allowed_sources = ['mirror', 'private']").unwrap();
		let policy = Policy::parse(&minimum.tighten(tenant).export().unwrap()).unwrap();
		assert_eq!(
			policy.allowed_sources.as_ref().unwrap(),
			&BTreeSet::from(["mirror".into()])
		);
		assert!(Policy::parse("banned_license = []").is_err());
		let now = Utc::now();
		let mut evidence = Evidence {
			subject: Subject::CustomImage,
			sha256: "a".repeat(64),
			complete: true,
			malware: false,
			evaluated_at: now,
			packages: vec![Package {
				ecosystem: "npm".into(),
				name: "renderer".into(),
				version: "2.0.0".into(),
				source: "mirror".into(),
				licenses: BTreeSet::from(["MIT".into()]),
				advisories: vec![Advisory {
					id: "example".into(),
					severity: Severity::Medium,
				}],
			}],
		};
		let result = policy.evaluate(&evidence, now);
		assert!(result.inspect_before_install);
		assert_eq!(result.decision, Decision::Allow);
		assert_eq!(result.findings.len(), 1);
		evidence.packages[0].advisories[0].severity = Severity::High;
		assert_eq!(
			policy.evaluate(&evidence, now).decision,
			Decision::ApprovalRequired
		);
		evidence.packages[0].version = "1.3.0".into();
		assert_eq!(policy.evaluate(&evidence, now).decision, Decision::Block);
		evidence.packages[0].version = "2.0.0".into();
		assert_eq!(
			policy
				.evaluate(&evidence, now + Duration::hours(24))
				.decision,
			Decision::Block
		);
		evidence.packages[0].licenses.insert("restricted".into());
		assert_eq!(policy.evaluate(&evidence, now).decision, Decision::Block);
		evidence.packages[0].licenses.remove("restricted");
		evidence.packages[0].advisories[0].severity = Severity::Critical;
		assert_eq!(policy.evaluate(&evidence, now).decision, Decision::Block);
		evidence.complete = false;
		evidence.malware = true;
		assert_eq!(
			policy.evaluate(&evidence, now).decision,
			Decision::RejectMalware
		);
	}
}
