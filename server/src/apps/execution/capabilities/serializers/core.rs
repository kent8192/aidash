use serde::{Deserialize, Serialize};
// Serializable core contracts.
use std::path::PathBuf;

/// Backend for Tenant-owned content-addressed blobs. `storage` remains the
/// local staging directory and the local backend root.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum BlobStorage {
	#[default]
	Local,
	S3 {
		bucket: String,
	},
	Gcs {
		bucket: String,
	},
}

/// The Node's execution profile. Agents can never raise these ceilings.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, reinhardt::Validate)]
#[serde(default, deny_unknown_fields)]
pub struct Profile {
	pub mcp: aidash_domain::agent_plugin::interaction::InteractionLimits,
	pub egress: Option<EgressSettings>,
	/// `ContentLimits`, removed by #1168 (decision 11): its limits follow the
	/// model's window, the kernel or storage now. An old profile still parses
	/// and startup warns once that the key is ignored.
	#[serde(rename = "limits", skip_serializing)]
	#[schemars(skip)]
	pub legacy_limits: Option<serde_json::Value>,
	pub admission: bool,
	pub outbound_origins: Vec<String>,
	pub storage: PathBuf,
	pub blob_storage: BlobStorage,
	pub working_bytes: u64,
	/// Tenant storage, removed by #1168 (decision 2): it is a Deployment
	/// setting with per-Tenant overrides (`/api/capacity-limits`) now.
	#[serde(rename = "retained_bytes", skip_serializing)]
	#[schemars(skip)]
	pub legacy_retained_bytes: Option<serde_json::Value>,
	pub temporary_bytes: u64,
	pub cpu: u32,
	pub memory_bytes: u64,
	pub processes: u32,
	pub operation_seconds: u64,
	pub maximum_seconds: u64,
	pub background_maximum_seconds: u64,
	pub idle_seconds: u64,
	pub recovery_seconds: u64,
	pub grant_seconds: u64,
	pub approval_seconds: u64,
	pub output_bytes: u64,
	pub staging_seconds: u64,
	/// The only Pod port the Preview NetworkPolicy admits, and the absolute
	/// lifetime the Runner allows a `serve` operation (ADR 0070).
	pub preview_port: Option<u16>,
	pub preview_maximum_seconds: Option<i64>,
	pub runner: Option<RunnerProfile>,
}

/// The application's view of the isolated Runner. Fields after `namespace` are
/// read only by the Runner itself; a shared profile file may carry them.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, reinhardt::Validate)]
#[serde(deny_unknown_fields)]
pub struct RunnerProfile {
	pub endpoint: String,
	pub image: String,
	pub runtime_class: String,
	pub namespace: String,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub external_agent_jobs: bool,
	/// Cluster-internal base URL of Aidash's direct ACP control API
	/// (`http://aidash-server:8000` or mTLS origin) injected into trusted ACP
	/// Pods when direct control is active (ADR 0279).
	#[serde(default)]
	pub acp_control_url: Option<String>,
	#[serde(default)]
	pub node_guard: Option<Vec<String>>,
	#[serde(default)]
	pub journal: Option<PathBuf>,
	#[serde(default)]
	pub kubectl: Option<PathBuf>,
	#[serde(default)]
	pub kubeconfig: Option<PathBuf>,
	#[serde(default)]
	pub listen_host: Option<String>,
	#[serde(default)]
	pub listen_port: Option<u16>,
}

pub use aidash_domain::capabilities::CoreCapabilities;

#[cfg(test)]
#[path = "../tests/serializers_core_tests.rs"]
mod tests;

/// The self-hosted internal gateway: it serves the Execution Pod proxy, and its
/// address is never published by Ingress.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, reinhardt::Validate)]
#[serde(deny_unknown_fields)]
pub struct EgressSettings {
	#[serde(default)]
	pub namespace: Option<String>,
	#[serde(default)]
	pub pod_selector: std::collections::BTreeMap<String, String>,
	/// Cluster-internal origin (`http://<clusterIP>:<port>`) when running out-of-process.
	#[serde(default)]
	pub endpoint: Option<String>,
	/// Optional per-Tenant gateway origins when dedicated Egress IP groups are configured.
	#[serde(default)]
	pub tenant_endpoints: std::collections::HashMap<String, String>,
	pub listen: std::net::SocketAddr,
	#[serde(default = "default_egress_in_process")]
	pub in_process: bool,
	#[serde(default)]
	pub memory_limit_bytes: Option<u64>,
	#[serde(default)]
	pub tenant_groups: std::collections::HashMap<String, String>,
	#[serde(default)]
	pub limits: aidash_domain::egress::Limits,
}

fn default_egress_in_process() -> bool {
	true
}
