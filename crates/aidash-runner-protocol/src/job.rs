//! External Agent jobs and job-local ACP transfers.
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

/// A job is journaled and compared by its digest, so no part of it may be
/// dropped without notice: unknown fields are refused.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobRequest {
	#[serde(deserialize_with = "canonical_id")]
	pub operation_id: Uuid,
	pub profile_id: String,
	/// Owning Tenant identity propagated into allocation billing receipts
	/// (ADR 0278/0279). Distinct from the hashed `profile_id` / `profile` key.
	#[serde(
		default,
		deserialize_with = "present",
		skip_serializing_if = "Option::is_none"
	)]
	pub tenant: Option<String>,
	pub job: Job,
	#[serde(
		default,
		deserialize_with = "present",
		skip_serializing_if = "Option::is_none"
	)]
	pub files: Option<Manifest>,
	#[serde(
		default,
		deserialize_with = "present",
		skip_serializing_if = "Option::is_none"
	)]
	pub profile_mode: Option<ProfileMode>,
	#[serde(
		default,
		deserialize_with = "present",
		skip_serializing_if = "Option::is_none"
	)]
	pub credential_generation: Option<u64>,
	/// The Runner instance that may run the job. Another one refuses it, because
	/// the first may have run it already (#2197).
	#[serde(
		default,
		deserialize_with = "present",
		skip_serializing_if = "Option::is_none"
	)]
	pub instance: Option<Uuid>,
	/// Direct internal Aidash ACP control API endpoint and short-lived single-Operation
	/// bearer token (ADR 0279). Never persisted to the Runner journal.
	#[serde(
		default,
		deserialize_with = "present",
		skip_serializing_if = "Option::is_none"
	)]
	pub control: Option<AcpControl>,
}

/// Direct internal Aidash ACP control connection injected into the trusted ACP Pod
/// (ADR 0279). The token is redacted from debug output and excluded from journals.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpControl {
	pub url: String,
	pub token: String,
	#[serde(
		default,
		deserialize_with = "present",
		skip_serializing_if = "Option::is_none"
	)]
	pub egress_ip: Option<String>,
	#[serde(
		default,
		deserialize_with = "present",
		skip_serializing_if = "Option::is_none"
	)]
	pub egress_port: Option<u16>,
}

impl std::fmt::Debug for AcpControl {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("AcpControl")
			.field("url", &self.url)
			.field("token", &"[redacted]")
			.field("egress_ip", &self.egress_ip)
			.field("egress_port", &self.egress_port)
			.finish()
	}
}

/// How a job mounts the person's profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileMode {
	/// A private copy that is deleted with the job and never written back.
	EphemeralSnapshot,
	/// The master profile, one job at a time.
	MasterSerialized,
}

/// How the Runner handles externalized profile and session storage (ADR 0279).
/// CSI volume clones (`csi_clone`) and snapshotter Pods (`snapshotter_pod`) are
/// retired; every ACP Pod mounts bounded `emptyDir` volumes and loads encrypted
/// profile bundles and session archives from external storage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotStrategy {
	Serialized,
	#[default]
	ExternalStorage,
}

/// What the job API of this Runner supports. Older Runners omit it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobCapabilities {
	pub profile_modes: Vec<ProfileMode>,
	pub snapshot_strategy: SnapshotStrategy,
	pub structured_failures: bool,
	pub credential_generation: bool,
	pub gateway_ephemeral_profile: bool,
	#[serde(default)]
	pub direct_control: bool,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub snapshot_harnesses: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
	pub harness: String,
	pub timeout_seconds: u32,
	pub request: Call,
	#[serde(
		default,
		deserialize_with = "present",
		skip_serializing_if = "Option::is_none"
	)]
	pub permission_wait_seconds: Option<u32>,
	#[serde(
		default,
		deserialize_with = "present",
		skip_serializing_if = "Option::is_none"
	)]
	pub gateway: Option<Gateway>,
}

/// An optional field that must have a value when it is there.
fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
	field: D,
) -> Result<Option<T>, D::Error> {
	T::deserialize(field).map(Some)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gateway {
	pub base_url: String,
	pub headers: std::collections::BTreeMap<String, String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct JobResponse {
	pub operation_id: Uuid,
	pub status: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub reply: Option<serde_json::Value>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub error: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub artifacts: Option<Manifest>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub artifacts_error: Option<String>,
	/// `collected`, `absent` or `not_collected`: what became of the job's files.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub artifacts_state: Option<String>,
	/// The exit code of the ACP process, when its end was observed.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub exit_code: Option<i64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub permissions: Option<Vec<Permission>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub effective_profile_mode: Option<ProfileMode>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub credential_generation: Option<u64>,
	/// The Runner had no record of this job when it was cancelled.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub unknown: Option<bool>,
	/// The job is `accepted` but needs fresh direct-control credentials before dispatch
	/// (for example after Runner leadership failover).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub awaiting_control: Option<bool>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Permission {
	pub id: String,
	pub state: String,
	pub kind: Option<String>,
	pub title: Option<String>,
	pub locations: Vec<String>,
	pub wait_seconds: u32,
	pub raised_at: f64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PermissionAnswer {
	pub answer: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct AuthCallback {
	pub callback_url: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Acknowledged {
	pub acknowledged: bool,
}

/// `POST {job}/inputs/{file}?offset=`: up to `CHUNK_BYTES` in Base64.
#[derive(Clone, Serialize, Deserialize)]
pub struct InputData {
	pub data: String,
}

/// `GET {job}/artifacts/{file}?offset=`.
#[derive(Clone, Serialize, Deserialize)]
pub struct Chunk {
	pub data: String,
	pub offset: u64,
	pub size: u64,
	pub digest: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Call {
	// Serde ignores the unknown fields of a tagged variant without braces.
	InspectAuthentication {},
	Authenticate {},
	Prompt {
		text: String,
		/// The server sends null when the Agent chose no model. The digest of an
		/// accepted job covers that null, so it is never left out.
		model: Option<String>,
		#[serde(skip_serializing_if = "Option::is_none")]
		session: Option<String>,
	},
	RecoverHistory {
		session: String,
	},
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct File {
	#[serde(deserialize_with = "canonical_id")]
	pub id: Uuid,
	pub path: String,
	pub size: u64,
	pub digest: String,
}

// These IDs also name journal and staging paths. Require canonical IDs
// without depending on storage or accepting alternative UUID spellings.
fn canonical_id<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Uuid, D::Error> {
	use serde::de::Error;
	let raw = String::deserialize(deserializer)?;
	let id = Uuid::parse_str(&raw).map_err(D::Error::custom)?;
	if id.to_string() != raw {
		return Err(D::Error::custom("canonical UUID required"));
	}
	Ok(id)
}

pub const CHUNK_BYTES: u64 = 4 << 20;
pub const WORK_BYTES: u64 = 1 << 30;

pub fn valid_path(path: &str) -> bool {
	path.len() <= 1024
		&& !path.contains('\\')
		&& !path.chars().any(char::is_control)
		&& path
			.split('/')
			.all(|part| !matches!(part, "" | "." | "..") && part.len() <= 255)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "Vec<File>")]
pub struct Manifest(Vec<File>);

impl Manifest {
	pub fn files(&self) -> &[File] {
		&self.0
	}
}
impl TryFrom<Vec<File>> for Manifest {
	type Error = &'static str;
	fn try_from(files: Vec<File>) -> Result<Self, Self::Error> {
		use std::collections::HashSet;
		let mut ids = HashSet::new();
		let mut paths = HashSet::new();
		let mut remaining = WORK_BYTES;
		if files.len() > 1024 {
			return Err("too many files");
		}
		for file in &files {
			if !valid_path(&file.path)
				|| file.digest.len() != 64
				|| !file
					.digest
					.bytes()
					.all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
			{
				return Err("invalid file path or digest");
			}
			if !ids.insert(file.id) || !paths.insert(file.path.as_str()) {
				return Err("duplicate file");
			}
			remaining = remaining
				.checked_sub(file.size)
				.ok_or("workspace byte limit")?;
		}
		for path in &paths {
			if path
				.match_indices('/')
				.any(|(i, _)| paths.contains(&path[..i]))
			{
				return Err("overlapping file paths");
			}
		}
		Ok(Self(files))
	}
}
impl Chunk {
	/// Check against the selected manifest entry after base64 decoding.
	pub fn matches(&self, file: &File, decoded_len: u64) -> bool {
		self.digest == file.digest
			&& self.size == file.size
			&& decoded_len <= CHUNK_BYTES
			&& self.offset <= self.size
			&& decoded_len <= self.size - self.offset
	}
}

#[derive(Serialize, Deserialize)]
pub struct Received {
	pub received: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct JobHealth {
	pub protocol: String,
	pub verified: bool,
	pub sign_in: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub capabilities: Option<JobCapabilities>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct AuthChallenge {
	pub flow: String,
	pub harness: String,
	pub authorization_url: String,
	pub callback_host: String,
	pub callback_port: u16,
	pub callback_path: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Delivered {
	pub delivered: bool,
}
