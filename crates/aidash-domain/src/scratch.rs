//! Scratch Space settings and authority, independent of storage and execution.
pub mod base_update;
pub mod execution_pod;
pub mod fold;
pub mod layer_storage;
pub mod lifecycle;
pub mod space_base;

use std::{collections::BTreeSet, fmt};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{Error, Result, nodes::NodeName};

const GIB: u64 = 1024 * 1024 * 1024;

pub type ScratchSpaceId = Uuid;

/// A missing PATCH field keeps the current override via serde's default.
/// An explicit null clears it and returns the Thread or Duty to inheritance.
pub fn deserialize_completion_review_override<'de, D>(
	deserializer: D,
) -> std::result::Result<Option<Option<bool>>, D::Error>
where
	D: serde::Deserializer<'de>,
{
	Option::<bool>::deserialize(deserializer).map(Some)
}

// Serial verification run against the ephemeral union of the target layer and
// a Task's Fold Scope before committing a Fold (ADR 0271).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FoldVerificationPolicy {
	// Command run via the Runner verification boundary with External service
	// (Tenant Secret) injection blocked.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub command: Option<String>,
	// Criteria evaluated by the Goal judge (`Purpose::GoalJudge`) over the
	// target layer summary and candidate Fold Scope deltas.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub integration_criteria: Option<String>,
}

impl FoldVerificationPolicy {
	pub const MAX_COMMAND_CHARS: usize = 2_000;
	pub const MAX_CRITERIA_CHARS: usize = 4_000;

	/// Valid only when at least one of `command` or `integration_criteria` is
	/// non-empty after trimming, without NUL bytes and within length bounds.
	pub fn is_valid(&self) -> bool {
		let has_command = self
			.command
			.as_deref()
			.is_some_and(|value| !value.trim().is_empty());
		let has_criteria = self
			.integration_criteria
			.as_deref()
			.is_some_and(|value| !value.trim().is_empty());
		if !has_command && !has_criteria {
			return false;
		}
		if self.command.as_deref().is_some_and(|value| {
			value.chars().count() > Self::MAX_COMMAND_CHARS || value.contains('\0')
		}) {
			return false;
		}
		if self.integration_criteria.as_deref().is_some_and(|value| {
			value.chars().count() > Self::MAX_CRITERIA_CHARS || value.contains('\0')
		}) {
			return false;
		}
		true
	}

	/// Return a trimmed copy with whitespace-only fields normalized to `None`.
	pub fn normalized(&self) -> Option<Self> {
		if !self.is_valid() {
			return None;
		}
		Some(Self {
			command: self
				.command
				.as_deref()
				.map(str::trim)
				.filter(|value| !value.is_empty())
				.map(str::to_owned),
			integration_criteria: self
				.integration_criteria
				.as_deref()
				.map(str::trim)
				.filter(|value| !value.is_empty())
				.map(str::to_owned),
		})
	}
}

/// A Run's working directory relative to the Scratch Space root at /work.
pub fn working_directory(thread: Uuid, duty: Option<Uuid>) -> String {
	match duty {
		Some(duty) => format!("duties/{duty}"),
		None => format!("threads/{thread}"),
	}
}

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
	/// Registry identifiers of External services available to users of the space.
	pub external_services: BTreeSet<String>,
	/// Budget in millicores for Task Pods' starting CPU requests.
	pub cpu_millis: u32,
	/// Budget in bytes for Task Pods' starting memory requests.
	pub memory_bytes: u64,
	pub docker_enabled: bool,
	#[serde(default)]
	pub shared_pod: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub daily_sent_bytes: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub daily_received_bytes: Option<u64>,
	/// Serial Fold Verification run before committing a Fold into this Named
	/// Scratch Space's Space Base. Forbidden on a Node's Default Scratch Space.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub fold_verification: Option<FoldVerificationPolicy>,
	/// Opt-in Completion Review gate holding Root Tasks before Fold / Drive
	/// publication until an authorized person approves or requests changes.
	#[serde(default)]
	pub completion_review: bool,
}

impl Default for ScratchSettings {
	fn default() -> Self {
		Self {
			capacity_bytes: 100 * GIB,
			allowed_hosts: HostAllowlist::Hosts(default_public_hosts()),
			execution_image: None,
			external_services: BTreeSet::new(),
			cpu_millis: 4000,
			memory_bytes: 16 * GIB,
			docker_enabled: false,
			shared_pod: false,
			daily_sent_bytes: None,
			daily_received_bytes: None,
			fold_verification: None,
			completion_review: false,
		}
	}
}

/// Effective Deployment ceilings and operator decisions for this Tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ScratchCeilings {
	/// The largest capacity a Tenant may set; `None` is no ceiling (#1168
	/// decision 4). It is checked when settings change and never shrinks a
	/// volume that exists.
	pub capacity_bytes: Option<u64>,
	pub cpu_millis: u32,
	pub memory_bytes: u64,
	pub daily_sent_bytes: u64,
	pub daily_received_bytes: u64,
	pub docker_allowed: bool,
	#[serde(default)]
	pub shared_pod_refusal: SharedPodRefusal,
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
			shared_pod_refusal: SharedPodRefusal::DeploymentDisabled,
			all_hosts_allowed: true,
		}
	}
}

/// Deployment policy and isolation qualification are independent requirements.
#[derive(
	Debug,
	Clone,
	Copy,
	Default,
	PartialEq,
	Eq,
	Serialize,
	Deserialize,
	schemars::JsonSchema,
	thiserror::Error,
)]
#[serde(rename_all = "snake_case")]
pub enum SharedPodRefusal {
	#[default]
	#[error("The Deployment operator has disabled shared Task Pods.")]
	DeploymentDisabled,
	#[error("Task isolation has not been verified for shared Pods.")]
	IsolationUnverified,
	#[error("Docker-mode Scratch Spaces require dedicated Task Pods.")]
	DockerMode,
}

impl ScratchCeilings {
	/// Whether this Tenant may select all hosts for a Scratch Space.
	pub fn allows_all_hosts(&self, tenant_hosts: &HostAllowlist) -> bool {
		self.all_hosts_allowed && matches!(tenant_hosts, HostAllowlist::All)
	}
}

/// Every setting that must change before the request can be accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema, thiserror::Error)]
pub struct ScratchSettingsRefusal {
	/// Whether both the Deployment switch and the Tenant host policy allow all hosts.
	pub all_hosts_allowed: bool,
	pub violations: Vec<ScratchSettingsViolation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScratchSettingsViolation {
	OutsideTenantHosts {
		hosts: BTreeSet<String>,
	},
	InvalidHosts {
		hosts: BTreeSet<String>,
	},
	AllHostsNotAllowed {
		deployment_all_hosts_allowed: bool,
		tenant_policy_allows_all_hosts: bool,
	},
	NumericLimit {
		field: &'static str,
		value: u64,
		min: u64,
		max: u64,
		deployment_admin_can_raise: bool,
	},
	SharedPodUnavailable {
		reason: SharedPodRefusal,
	},
	DockerNotAllowed,
	InvalidExecutionImage,
	InvalidFoldVerification,
	FoldVerificationOnDefaultSpace,
}

impl fmt::Display for ScratchSettingsRefusal {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		use ScratchSettingsViolation as V;
		write!(
			f,
			"Scratch Space settings refused. This Tenant {} choose all hosts.",
			if self.all_hosts_allowed {
				"may"
			} else {
				"may not"
			}
		)?;
		for violation in &self.violations {
			write!(f, " ")?;
			match violation {
				V::OutsideTenantHosts { hosts } => write!(
					f,
					"The Tenant host policy excludes {}. Use hosts permitted by this Tenant or ask a Deployment Administrator to update the Tenant host policy.",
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
					tenant_policy_allows_all_hosts,
				} => write!(
					f,
					"The Deployment all-hosts switch is {deployment_all_hosts_allowed}. The Tenant policy's all-hosts permission is {tenant_policy_allows_all_hosts}. List permitted hosts or ask a Deployment Administrator to enable the missing permission."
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
				V::SharedPodUnavailable { reason } => write!(f, "{reason}")?,
				V::DockerNotAllowed => write!(
					f,
					"Docker is disabled for this Tenant. Turn it off for this Scratch Space or ask a Deployment Administrator to enable it for the Tenant."
				)?,
				V::InvalidExecutionImage => write!(
					f,
					"Use an execution image pinned by its SHA-256 digest or select the default image with null."
				)?,
				V::InvalidFoldVerification => write!(
					f,
					"Fold verification requires at least one non-empty command or integration_criteria."
				)?,
				V::FoldVerificationOnDefaultSpace => write!(
					f,
					"Fold verification cannot be configured on a Node's Default Scratch Space; use a Named Scratch Space, Task Plan task, or Work Queue instead."
				)?,
			}
		}
		Ok(())
	}
}

impl ScratchSettings {
	pub fn shared_pod_refusal(&self, ceilings: &ScratchCeilings) -> Option<SharedPodRefusal> {
		self.shared_pod.then_some(if self.docker_enabled {
			SharedPodRefusal::DockerMode
		} else {
			ceilings.shared_pod_refusal
		})
	}

	/// Default public destinations narrowed by the Tenant's host policy.
	pub fn for_tenant(tenant_hosts: &HostAllowlist) -> Self {
		let defaults = default_public_hosts();
		let hosts = match tenant_hosts {
			HostAllowlist::All => defaults,
			HostAllowlist::Hosts(hosts) => defaults.intersection(hosts).cloned().collect(),
		};
		Self {
			allowed_hosts: HostAllowlist::Hosts(hosts),
			..Self::default()
		}
	}

	/// Resources reserved by default for a Node's shared space.
	pub fn for_node() -> Self {
		Self {
			capacity_bytes: 500 * GIB,
			cpu_millis: 8000,
			memory_bytes: 32 * GIB,
			..Self::default()
		}
	}

	/// Settings enforced for use under the current operator and Tenant limits.
	pub fn effective_for(&self, ceilings: &ScratchCeilings, tenant_hosts: &HostAllowlist) -> Self {
		let mut effective = self.clone();
		effective.cpu_millis = effective.cpu_millis.min(ceilings.cpu_millis);
		effective.memory_bytes = effective.memory_bytes.min(ceilings.memory_bytes);
		effective.daily_sent_bytes = effective
			.daily_sent_bytes
			.map(|bytes| bytes.min(ceilings.daily_sent_bytes));
		effective.daily_received_bytes = effective
			.daily_received_bytes
			.map(|bytes| bytes.min(ceilings.daily_received_bytes));
		effective.allowed_hosts = effective.allowed_hosts.intersection(tenant_hosts);
		effective.fold_verification = effective
			.fold_verification
			.as_ref()
			.and_then(FoldVerificationPolicy::normalized);
		effective
	}

	/// Default settings restricted to the current operator and Tenant limits.
	/// A new space starts at the 100 GiB default, or at the ceiling when
	/// that is lower.
	pub fn for_policy(ceilings: &ScratchCeilings, tenant_hosts: &HostAllowlist) -> Self {
		let mut settings = Self::for_tenant(tenant_hosts).effective_for(ceilings, tenant_hosts);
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
		tenant_hosts: &HostAllowlist,
	) -> Result<()> {
		let ceilings = ScratchCeilings {
			capacity_bytes: None,
			..ceilings.clone()
		};
		self.validate(&ceilings, tenant_hosts)
	}

	pub fn validate(&self, ceilings: &ScratchCeilings, tenant_hosts: &HostAllowlist) -> Result<()> {
		self.validate_for_space(false, ceilings, tenant_hosts)
	}

	/// Validate settings with Scratch Space kind awareness: Default Scratch
	/// Spaces cannot configure `fold_verification` so unrelated users' Cards
	/// are never serialized against one another (ADR 0271).
	pub fn validate_for_space(
		&self,
		is_default_space: bool,
		ceilings: &ScratchCeilings,
		tenant_hosts: &HostAllowlist,
	) -> Result<()> {
		use ScratchSettingsViolation as V;
		let mut violations = Vec::new();
		let all_hosts_allowed = ceilings.allows_all_hosts(tenant_hosts);
		match &self.allowed_hosts {
			HostAllowlist::All if !all_hosts_allowed => violations.push(V::AllHostsNotAllowed {
				deployment_all_hosts_allowed: ceilings.all_hosts_allowed,
				tenant_policy_allows_all_hosts: matches!(tenant_hosts, HostAllowlist::All),
			}),
			HostAllowlist::All => {}
			HostAllowlist::Hosts(hosts) => {
				let invalid: BTreeSet<_> = hosts
					.iter()
					.filter(|host| !valid_host(host))
					.cloned()
					.collect();
				if let HostAllowlist::Hosts(allowed) = tenant_hosts {
					let outside: BTreeSet<_> = hosts
						.difference(allowed)
						.filter(|host| !invalid.contains(*host))
						.cloned()
						.collect();
					if !outside.is_empty() {
						violations.push(V::OutsideTenantHosts { hosts: outside });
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
		if let Some(reason) = self.shared_pod_refusal(ceilings) {
			violations.push(V::SharedPodUnavailable { reason });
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
		if let Some(policy) = &self.fold_verification {
			if is_default_space {
				violations.push(V::FoldVerificationOnDefaultSpace);
			} else if !policy.is_valid() {
				violations.push(V::InvalidFoldVerification);
			}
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScratchState {
	Active,
	/// Contents were wiped while the space stayed in service, such as the
	/// one-time wipe of the named spaces that predate Node default spaces
	/// (`workspaces/0071_node_scratch_spaces`). It is not a deletion.
	Cleared,
	/// The creator deleted the space. The row stays as a tombstone so the
	/// Threads bound to it can still report that their space is gone (#724).
	Deleted,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ScratchSpace {
	/// Access follows Node policy for the default space.
	pub is_default: bool,
	pub id: ScratchSpaceId,
	pub node: NodeName,
	pub name: String,
	pub creator: String,
	pub members: BTreeSet<String>,
	pub state: ScratchState,
	pub revision: i64,
	/// Monotonic wipe request observed by the Execution Pod runtime.
	pub wipe_generation: i64,
	#[serde(skip)]
	pub wipe_completed_generation: i64,
	pub settings: ScratchSettings,
	pub created_at: DateTime<Utc>,
	pub last_used_at: DateTime<Utc>,
}

impl ScratchSpace {
	pub fn may_use(&self, person: &str) -> bool {
		self.state == ScratchState::Active
			&& (self.is_default || self.creator == person || self.members.contains(person))
	}

	/// Why a Duty whose Requester is `requester` can no longer work in this
	/// named space, naming it, or None while it can (#1377). Node access and
	/// execution policy are checked where the Duty starts work.
	pub fn duty_refusal(&self, requester: &str) -> Option<String> {
		let name = &self.name;
		match self.state {
			ScratchState::Deleted => {
				Some(format!("the Duty's Scratch Space \"{name}\" was deleted"))
			}
			ScratchState::Cleared => Some(format!(
				"the Duty's Scratch Space \"{name}\" was cleared and can no longer be used"
			)),
			ScratchState::Active if !self.may_use(requester) => Some(format!(
				"the Requester is no longer a member of the Duty's Scratch Space \"{name}\""
			)),
			ScratchState::Active => None,
		}
	}

	/// Agents inherit the authority of the person who started their conversation.
	pub fn agent_may_use(&self, conversation_starter: &str) -> bool {
		self.may_use(conversation_starter)
	}

	pub fn wipe_pending(&self) -> bool {
		self.wipe_generation > self.wipe_completed_generation
	}

	pub fn tombstone(&mut self) {
		self.state = ScratchState::Deleted;
	}
}

#[cfg(test)]
mod tests;
