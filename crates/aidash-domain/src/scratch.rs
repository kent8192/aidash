//! Scratch Space settings and authority, independent of storage and execution.
pub mod execution_pod;
pub mod ledger;
pub mod lifecycle;
pub mod storage;

use std::{collections::BTreeSet, fmt};

use crate::{Error, Result};
pub use ledger::{
	CheckpointLedger, CheckpointPolicy, CheckpointPurpose, CheckpointRecord, RecoveryReport,
	RestoredCheckpoint, SaveFailure, SaveFailureKind, ScratchSettling, SettlingReason,
	StoredArchive,
};
pub use lifecycle::ScratchSpace;
use serde::{Deserialize, Serialize};

const GIB: u64 = 1024 * 1024 * 1024;

/// All hosts, or an explicit set of canonical DNS names or IP addresses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", content = "hosts", rename_all = "snake_case")]
pub enum HostAllowlist {
	All,
	Hosts(BTreeSet<String>),
}

/// Public package and source registries enabled for a new Scratch Space by default.
pub fn default_public_hosts() -> BTreeSet<String> {
	crate::egress::DEFAULT_ALLOWED_HOSTS
		.iter()
		.map(|host| (*host).to_owned())
		.collect()
}

impl HostAllowlist {
	/// Restrict destinations to those permitted by both policies.
	pub fn intersection(&self, other: &Self) -> Self {
		match (self, other) {
			(Self::All, value) | (value, Self::All) => value.clone(),
			(Self::Hosts(left), Self::Hosts(right)) => {
				Self::Hosts(left.intersection(right).cloned().collect())
			}
		}
	}
}

fn valid_host(host: &str) -> bool {
	match url::Host::parse(host) {
		Ok(url::Host::Domain(value)) => {
			value == host
				&& value.len() <= 253
				&& value.split('.').all(|label| {
					!label.is_empty()
						&& label.len() <= 63
						&& !label.starts_with('-')
						&& !label.ends_with('-')
						&& label
							.bytes()
							.all(|b| b.is_ascii_alphanumeric() || b == b'-')
				})
		}
		Ok(url::Host::Ipv4(address)) => address.to_string() == host,
		Ok(url::Host::Ipv6(address)) => format!("[{address}]") == host,
		Err(_) => false,
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScratchSettings {
	pub capacity_bytes: u64,
	pub allowed_hosts: HostAllowlist,
	pub execution_image: Option<String>,
	/// Budget in millicores for Execution Pods' starting CPU requests.
	pub cpu_millis: u32,
	/// Budget in bytes for Execution Pods' starting memory requests.
	pub memory_bytes: u64,
	pub docker_enabled: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub daily_sent_bytes: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub daily_received_bytes: Option<u64>,
}

impl Default for ScratchSettings {
	fn default() -> Self {
		Self {
			capacity_bytes: 100 * GIB,
			allowed_hosts: HostAllowlist::Hosts(default_public_hosts()),
			execution_image: None,
			cpu_millis: 4000,
			memory_bytes: 16 * GIB,
			docker_enabled: false,
			daily_sent_bytes: None,
			daily_received_bytes: None,
		}
	}
}

/// Effective Deployment ceilings and operator decisions for this Workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ScratchCeilings {
	/// The largest capacity a Workspace may set; `None` is no ceiling (#1168
	/// decision 4). It is checked when settings change and never shrinks a
	/// volume that exists.
	pub capacity_bytes: Option<u64>,
	pub cpu_millis: u32,
	pub memory_bytes: u64,
	pub daily_sent_bytes: u64,
	pub daily_received_bytes: u64,
	pub docker_allowed: bool,
	pub all_hosts_allowed: bool,
}

impl Default for ScratchCeilings {
	fn default() -> Self {
		Self {
			capacity_bytes: None,
			cpu_millis: 8000,
			memory_bytes: 32 * GIB,
			daily_sent_bytes: 1024 * GIB,
			daily_received_bytes: 1024 * GIB,
			docker_allowed: false,
			all_hosts_allowed: true,
		}
	}
}

impl ScratchCeilings {
	/// Whether this Workspace may select all hosts for a Scratch Space.
	pub fn allows_all_hosts(&self, workspace_hosts: &HostAllowlist) -> bool {
		self.all_hosts_allowed && matches!(workspace_hosts, HostAllowlist::All)
	}
}

/// Every setting that must change before the request can be accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema, thiserror::Error)]
pub struct ScratchSettingsRefusal {
	/// Whether both the Deployment switch and the Workspace host policy allow all hosts.
	pub all_hosts_allowed: bool,
	pub violations: Vec<ScratchSettingsViolation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScratchSettingsViolation {
	OutsideWorkspaceHosts {
		hosts: BTreeSet<String>,
	},
	InvalidHosts {
		hosts: BTreeSet<String>,
	},
	AllHostsNotAllowed {
		deployment_all_hosts_allowed: bool,
		workspace_policy_allows_all_hosts: bool,
	},
	NumericLimit {
		field: &'static str,
		value: u64,
		min: u64,
		max: u64,
		deployment_admin_can_raise: bool,
	},
	DockerNotAllowed,
	InvalidExecutionImage,
}

impl fmt::Display for ScratchSettingsRefusal {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		use ScratchSettingsViolation as V;
		write!(
			f,
			"Scratch Space settings refused. This Workspace {} choose all hosts.",
			if self.all_hosts_allowed {
				"may"
			} else {
				"may not"
			}
		)?;
		for violation in &self.violations {
			write!(f, " ")?;
			match violation {
				V::OutsideWorkspaceHosts { hosts } => write!(
					f,
					"The Workspace host policy excludes {}. Ask a Tenant Administrator to allow those destinations.",
					hosts
						.iter()
						.map(String::as_str)
						.collect::<Vec<_>>()
						.join(", ")
				)?,
				V::InvalidHosts { hosts } => write!(
					f,
					"{hosts:?} contains invalid host entries. Use canonical DNS names or IP addresses without a URL scheme, port, path or wildcard."
				)?,
				V::AllHostsNotAllowed {
					deployment_all_hosts_allowed,
					workspace_policy_allows_all_hosts,
				} => write!(
					f,
					"The Deployment all-hosts switch is {deployment_all_hosts_allowed}. The Workspace policy's all-hosts permission is {workspace_policy_allows_all_hosts}. List permitted hosts."
				)?,
				V::NumericLimit {
					field,
					value,
					min,
					max,
					deployment_admin_can_raise,
				} => {
					write!(f, "{field} is {value}. Choose a value from {min} to {max}.")?;
					if *deployment_admin_can_raise {
						write!(
							f,
							" A higher value requires a Deployment Administrator to raise this ceiling."
						)?;
					}
				}
				V::DockerNotAllowed => write!(
					f,
					"Docker is disabled for this Workspace. Use an execution image without Docker."
				)?,
				V::InvalidExecutionImage => write!(
					f,
					"Use an execution image pinned by its SHA-256 digest or select the default image with null."
				)?,
			}
		}
		Ok(())
	}
}

impl ScratchSettings {
	/// Default public destinations narrowed by the Workspace's host policy.
	pub fn for_workspace(workspace_hosts: &HostAllowlist) -> Self {
		let defaults = default_public_hosts();
		let hosts = match workspace_hosts {
			HostAllowlist::All => defaults,
			HostAllowlist::Hosts(hosts) => defaults.intersection(hosts).cloned().collect(),
		};
		Self {
			allowed_hosts: HostAllowlist::Hosts(hosts),
			..Self::default()
		}
	}

	/// Settings enforced for use under the current operator and Workspace limits.
	pub fn effective_for(
		&self,
		ceilings: &ScratchCeilings,
		workspace_hosts: &HostAllowlist,
	) -> Self {
		let mut effective = self.clone();
		effective.cpu_millis = effective.cpu_millis.min(ceilings.cpu_millis);
		effective.memory_bytes = effective.memory_bytes.min(ceilings.memory_bytes);
		effective.daily_sent_bytes = effective
			.daily_sent_bytes
			.map(|bytes| bytes.min(ceilings.daily_sent_bytes));
		effective.daily_received_bytes = effective
			.daily_received_bytes
			.map(|bytes| bytes.min(ceilings.daily_received_bytes));
		effective.allowed_hosts = effective.allowed_hosts.intersection(workspace_hosts);
		effective
	}

	/// Default settings restricted to the current operator and Workspace limits.
	/// A new space starts at the 100 GiB default, or at the ceiling when
	/// that is lower.
	pub fn for_policy(ceilings: &ScratchCeilings, workspace_hosts: &HostAllowlist) -> Self {
		let mut settings =
			Self::for_workspace(workspace_hosts).effective_for(ceilings, workspace_hosts);
		if let Some(ceiling) = ceilings.capacity_bytes {
			settings.capacity_bytes = settings.capacity_bytes.min(ceiling);
		}
		settings
	}

	/// Recheck a space that exists against the current limits. A capacity
	/// ceiling lowered after the space was made never shrinks its volume, so
	/// only the other limits apply (#1168 decision 4).
	pub fn validate_existing(
		&self,
		ceilings: &ScratchCeilings,
		workspace_hosts: &HostAllowlist,
	) -> Result<()> {
		let ceilings = ScratchCeilings {
			capacity_bytes: None,
			..ceilings.clone()
		};
		self.validate(&ceilings, workspace_hosts)
	}

	pub fn validate(
		&self,
		ceilings: &ScratchCeilings,
		workspace_hosts: &HostAllowlist,
	) -> Result<()> {
		use ScratchSettingsViolation as V;
		let mut violations = Vec::new();
		let all_hosts_allowed = ceilings.allows_all_hosts(workspace_hosts);
		match &self.allowed_hosts {
			HostAllowlist::All if !all_hosts_allowed => violations.push(V::AllHostsNotAllowed {
				deployment_all_hosts_allowed: ceilings.all_hosts_allowed,
				workspace_policy_allows_all_hosts: matches!(workspace_hosts, HostAllowlist::All),
			}),
			HostAllowlist::All => {}
			HostAllowlist::Hosts(hosts) => {
				let invalid: BTreeSet<_> = hosts
					.iter()
					.filter(|host| !valid_host(host))
					.cloned()
					.collect();
				if let HostAllowlist::Hosts(allowed) = workspace_hosts {
					let outside: BTreeSet<_> = hosts
						.difference(allowed)
						.filter(|host| !invalid.contains(*host))
						.cloned()
						.collect();
					if !outside.is_empty() {
						violations.push(V::OutsideWorkspaceHosts { hosts: outside });
					}
				}
				if !invalid.is_empty() {
					violations.push(V::InvalidHosts { hosts: invalid });
				}
			}
		}
		// The daily Egress byte limits are optional: an unset limit means the
		// Scratch Space has no daily cap of its own, so there is nothing to check.
		for (field, value, ceiling, hard_max) in [
			// An unset capacity ceiling is no ceiling (#1168).
			(
				"capacity_bytes",
				Some(self.capacity_bytes),
				ceilings.capacity_bytes.unwrap_or(u64::MAX),
				u64::MAX,
			),
			(
				"cpu_millis",
				Some(self.cpu_millis.into()),
				ceilings.cpu_millis.into(),
				u32::MAX.into(),
			),
			(
				"memory_bytes",
				Some(self.memory_bytes),
				ceilings.memory_bytes,
				u64::MAX,
			),
			(
				"daily_sent_bytes",
				self.daily_sent_bytes,
				ceilings.daily_sent_bytes,
				u64::MAX,
			),
			(
				"daily_received_bytes",
				self.daily_received_bytes,
				ceilings.daily_received_bytes,
				u64::MAX,
			),
		] {
			let Some(value) = value else {
				continue;
			};
			let max = ceiling.min(hard_max);
			if !(1..=max).contains(&value) {
				violations.push(V::NumericLimit {
					field,
					value,
					min: 1,
					max,
					deployment_admin_can_raise: value > max && value <= hard_max,
				});
			}
		}
		if self.docker_enabled && !ceilings.docker_allowed {
			violations.push(V::DockerNotAllowed);
		}
		if self.execution_image.as_ref().is_some_and(|s| {
			let Some((name, digest)) = s.rsplit_once("@sha256:") else {
				return true;
			};
			name.trim().is_empty()
				|| name != name.trim()
				|| digest.len() != 64
				|| !digest
					.bytes()
					.all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
		}) {
			violations.push(V::InvalidExecutionImage);
		}
		if violations.is_empty() {
			Ok(())
		} else {
			Err(Error::ScratchSettings(Box::new(ScratchSettingsRefusal {
				all_hosts_allowed,
				violations,
			})))
		}
	}
}

#[cfg(test)]
mod tests;
