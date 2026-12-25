//! App Pods (#1658 d7): one sandbox for each version of an app a Tenant uses.
//!
//! The server names a Pod by [`AppPodKey`] and repeats [`EnsureAppPod`] until it
//! is [`AppPodState::Ready`]. Kubernetes holds all state, so a repeated request
//! finds the same Pod, also after the Runner started again.
use crate::{EgressCredential, script::ScriptArtifact};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `GET` lists every App Pod as [`AppPodSummary`].
pub const APP_PODS_PATH: &str = "/v3/app-pods";
pub const ENSURE_PATH: &str = "/v3/app-pods/ensure";
pub const STOP_PATH: &str = "/v3/app-pods/stop";
pub const TOOL_PATH: &str = "/v3/app-pods/tools/call";
/// The largest package, as a tar archive.
pub const PACKAGE_BYTES: usize = 64 << 20;
/// The longest a bundled tool may run for a screen.
pub const TOOL_SECONDS: u32 = 60;

/// Where the package an [`AppPodState::NeedsPackage`] asks for goes, as a tar
/// archive in the request body.
pub fn package_path(pod: &str) -> String {
	format!("{APP_PODS_PATH}/{pod}/package")
}

/// One Pod. Placements and viewers share it, and Tenants never do.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AppPodKey {
	pub tenant: String,
	pub app: String,
	pub version: String,
	/// Lowercase hexadecimal SHA-256 of the package archive.
	pub package: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnsureAppPod {
	#[serde(flatten)]
	pub key: AppPodKey,
	/// Reclaimed only after every other App Pod (#1658 d18).
	#[serde(default)]
	pub always_on: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AppPodState {
	/// The Pod runs and waits for its package, sent to [`package_path`].
	NeedsPackage {
		pod: String,
	},
	Starting,
	/// `address` is `<ip>:<port>`, for the Preview gateway only.
	Ready {
		address: String,
	},
	/// No node has room, and every other App Pod is in use.
	NoRoom,
	/// The app does not start. Asking again does not change that by itself.
	Failed {
		reason: String,
	},
}

/// Ends the Pods of a version, or only the one with `package`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopAppPods {
	pub tenant: String,
	pub app: String,
	pub version: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub package: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppPodsStopped {
	/// Pods that are ending now. Zero says that none is left.
	pub ending: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppPackageReceived {
	pub received: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppPodSummary {
	#[serde(flatten)]
	pub key: AppPodKey,
	pub ready: bool,
	/// It is ending: it finishes the requests it has and takes no new ones.
	pub ending: bool,
	/// Why it does not start, when waiting does not help.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub failure: Option<String>,
	/// Unix seconds of the last request, to a minute.
	pub used_at: i64,
}

/// Runs a tool of the app's own package in its Pod, as the viewer (#1658 d22).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CallAppTool {
	#[serde(flatten)]
	pub key: AppPodKey,
	pub tool: String,
	pub input: Value,
	/// The Viewer Token the tool calls the App API with.
	pub token: EgressCredential,
	/// The Node the tool works in, when the caller chose one.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub node: Option<String>,
	/// The verified files of the packages the tool declares.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub dependencies: Vec<ScriptArtifact>,
	pub seconds: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum AppToolReply {
	Succeeded {
		output: Value,
	},
	/// The tool ended without a usable output.
	Failed {
		code: String,
		message: String,
	},
}
