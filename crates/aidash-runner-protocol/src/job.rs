//! External Agent jobs and job-local ACP transfers.
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

/// Header sent by `aidash-acp control` on its manifest fetch naming the exact adapter version it
/// is about to spawn (e.g. `claude_code@0.114.0`, ADR 0295 OA7).
pub const ACP_ADAPTER_HEADER: &str = "x-aidash-acp-adapter";
/// HTTP 409 error code returned by the server when `x-aidash-acp-adapter` is missing or does not
/// match `Harness::verified_adapter()` (ADR 0295 OA7).
pub const HARNESS_NOT_ISOLATED_CODE: &str = "HARNESS_NOT_ISOLATED";
/// Structured failure reason posted to `/complete` when the server refuses a manifest with
/// [`HARNESS_NOT_ISOLATED_CODE`] (ADR 0295 OA7).
pub const HARNESS_NOT_ISOLATED_REASON: &str = "harness_not_isolated";

/// Typed OAuth credential uploaded by a Claude Code sign-in or renewal Pod
/// (`PUT /internal/acp/v1/auth-jobs/{op}/auth/credential`, ADR 0295 OA4/OA6).
/// Replaces whole-HOME profile archive uploads so only the four OAuth fields cross the boundary.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OAuthCredentialUpload {
	pub access_token: String,
	pub refresh_token: String,
	pub expires_at_ms: i64,
	#[serde(default)]
	pub scopes: Vec<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub account_label: Option<String>,
}

impl std::fmt::Debug for OAuthCredentialUpload {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("OAuthCredentialUpload")
			.field("access_token", &"[redacted]")
			.field("refresh_token", &"[redacted]")
			.field("expires_at_ms", &self.expires_at_ms)
			.field("scopes", &self.scopes)
			.field("account_label", &self.account_label)
			.finish()
	}
}

/// Single-use refresh token handed once to a Claude Code renewal Pod
/// (`GET /internal/acp/v1/auth-jobs/{op}/auth/refresh`, ADR 0295 OA6).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OAuthRefreshGrant {
	pub refresh_token: String,
	#[serde(default)]
	pub scopes: Vec<String>,
}

impl std::fmt::Debug for OAuthRefreshGrant {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("OAuthRefreshGrant")
			.field("refresh_token", &"[redacted]")
			.field("scopes", &self.scopes)
			.finish()
	}
}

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

/// What the job API of this Runner supports. Older Runners omit it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobCapabilities {
	pub structured_failures: bool,
	#[serde(default)]
	pub direct_control: bool,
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

impl std::fmt::Debug for Gateway {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Gateway")
			.field("base_url", &self.base_url)
			.field("headers", &"[redacted]")
			.finish()
	}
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
	/// The Runner had no record of this job when it was cancelled.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub unknown: Option<bool>,
	/// The job is `accepted` but needs fresh direct-control credentials before dispatch
	/// (for example after Runner leadership failover).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub awaiting_control: Option<bool>,
	/// Structured termination reason when the Execution Pod ended the operation
	/// (for example `pod_oom`, `pod_lost`, `pod_evicted`, `lease_ended`, `cancelled`).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stop_reason: Option<String>,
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
	/// Renew a server-held Claude Code OAuth login inside an isolated renewal Pod (ADR 0295 OA4/OA6).
	Renew {},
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
pub(crate) fn canonical_id<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Uuid, D::Error> {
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

/// Shared Unix domain socket mounted into both `execution` and `acp-auth` containers
/// for delegated Sandbox subprocess execution (ADR 0298).
pub const DELEGATED_EXEC_SOCKET_PATH: &str = "/run/aidash-acp-exec/exec.sock";
/// Shared per-turn authorization token file (`0o600`) inside `/run/aidash-acp-exec`
/// authenticating delegated execution requests for the active ACP turn (ADR 0298).
pub const DELEGATED_EXEC_TOKEN_PATH: &str = "/run/aidash-acp-exec/turn.token";
/// Maximum decoded byte size of a local-credential harness auth bundle (`64 KiB`, ADR 0298).
pub const MAX_AUTH_BUNDLE_BYTES: usize = 64 * 1024;
/// Maximum serialized JSON frame size on [`DELEGATED_EXEC_SOCKET_PATH`] (`1 MiB`).
pub const MAX_DELEGATED_EXEC_FRAME_BYTES: usize = 1 << 20;

/// Minimal encrypted auth bundle uploaded by a local-credential harness (`Antigravity`)
/// sign-in Pod, out-of-band renewal Pod, or monotonic CAS in-turn refresh writeback (ADR 0298).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalAuthBundleUpload {
	pub bundle_b64: String,
	pub expires_at_ms: i64,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub account_label: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub base_generation: Option<i64>,
}

impl std::fmt::Debug for LocalAuthBundleUpload {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("LocalAuthBundleUpload")
			.field("bundle_b64", &"[redacted]")
			.field("expires_at_ms", &self.expires_at_ms)
			.field("account_label", &self.account_label)
			.field("base_generation", &self.base_generation)
			.finish()
	}
}

/// Auth bundle handed to an out-of-band renewal Pod (`Call::Renew`) or delegated turn
/// startup inside the `acp-auth` Authentication environment container (ADR 0298).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalAuthBundleGrant {
	pub bundle_b64: String,
	pub expires_at_ms: i64,
	pub credential_generation: i64,
}

impl std::fmt::Debug for LocalAuthBundleGrant {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("LocalAuthBundleGrant")
			.field("bundle_b64", &"[redacted]")
			.field("expires_at_ms", &self.expires_at_ms)
			.field("credential_generation", &self.credential_generation)
			.finish()
	}
}

/// Token and prompt-cache usage reported by an External Agent turn (ADR 0298).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpTurnUsage {
	pub input_tokens: u64,
	#[serde(default)]
	pub cache_read_tokens: u64,
	#[serde(default)]
	pub cache_write_tokens: u64,
	pub output_tokens: u64,
	#[serde(default)]
	pub thinking_tokens: u64,
}

/// Opening handshake sent from `aidash-acp` (`acp-auth` container) to `aidash-pod-helper`
/// (`execution` Sandbox container) over [`DELEGATED_EXEC_SOCKET_PATH`] (ADR 0298).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegatedExecRequest {
	pub operation_id: String,
	pub token: String,
	pub program: String,
	#[serde(default)]
	pub args: Vec<String>,
	#[serde(default)]
	pub shell: bool,
	pub cwd: String,
	#[serde(default)]
	pub env: std::collections::BTreeMap<String, String>,
}

impl std::fmt::Debug for DelegatedExecRequest {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("DelegatedExecRequest")
			.field("operation_id", &self.operation_id)
			.field("token", &"[redacted]")
			.field("program", &self.program)
			.field("args", &self.args)
			.field("shell", &self.shell)
			.field("cwd", &self.cwd)
			.field("env", &"[redacted]")
			.finish()
	}
}

/// Bidirectional stream frames exchanged after [`DelegatedExecRequest`] over
/// [`DELEGATED_EXEC_SOCKET_PATH`] using 4-byte big-endian length-prefixed JSON (ADR 0298).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DelegatedExecFrame {
	Stdin {
		data: String,
	},
	StdinEof,
	Signal {
		signal: i32,
	},
	Stdout {
		data: String,
	},
	Stderr {
		data: String,
	},
	Exit {
		exit_code: i32,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		error: Option<String>,
	},
}

/// Encode a JSON payload as a 4-byte big-endian length-prefixed frame bounded by
/// [`MAX_DELEGATED_EXEC_FRAME_BYTES`].
pub fn encode_delegated_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, &'static str> {
	let payload = serde_json::to_vec(value).map_err(|_| "failed to serialize delegated frame")?;
	if payload.is_empty() || payload.len() > MAX_DELEGATED_EXEC_FRAME_BYTES {
		return Err("delegated frame exceeds size bound");
	}
	let len = u32::try_from(payload.len()).map_err(|_| "delegated frame length overflow")?;
	let mut out = Vec::with_capacity(4 + payload.len());
	out.extend_from_slice(&len.to_be_bytes());
	out.extend_from_slice(&payload);
	Ok(out)
}

/// Decode a JSON payload from a bounded frame slice.
pub fn decode_delegated_frame<T: for<'de> Deserialize<'de>>(
	bytes: &[u8],
) -> Result<T, &'static str> {
	if bytes.is_empty() || bytes.len() > MAX_DELEGATED_EXEC_FRAME_BYTES {
		return Err("delegated frame exceeds size bound");
	}
	serde_json::from_slice(bytes).map_err(|_| "invalid delegated frame JSON")
}

#[cfg(test)]
mod delegated_protocol_tests {
	use super::*;

	#[test]
	fn delegated_frames_and_bundles_round_trip_and_redact_secrets() {
		let req = DelegatedExecRequest {
			operation_id: Uuid::nil().to_string(),
			token: "secret-turn-token".into(),
			program: "/bin/sh".into(),
			args: vec!["-c".into(), "echo hi".into()],
			shell: true,
			cwd: "/work".into(),
			env: std::collections::BTreeMap::from([("FOO".into(), "bar".into())]),
		};
		assert!(!format!("{req:?}").contains("secret-turn-token"));
		let encoded = encode_delegated_frame(&req).expect("frame encodes");
		let len = u32::from_be_bytes(encoded[..4].try_into().unwrap()) as usize;
		assert_eq!(len, encoded.len() - 4);
		let decoded: DelegatedExecRequest =
			decode_delegated_frame(&encoded[4..]).expect("frame decodes");
		assert_eq!(decoded, req);

		let exit = DelegatedExecFrame::Exit {
			exit_code: 0,
			error: None,
		};
		let frame = encode_delegated_frame(&exit).expect("exit encodes");
		let round: DelegatedExecFrame = decode_delegated_frame(&frame[4..]).expect("exit decodes");
		assert_eq!(round, exit);

		let upload = LocalAuthBundleUpload {
			bundle_b64: "c2VjcmV0".into(),
			expires_at_ms: 1_800_000_000_000,
			account_label: Some("user@example.com".into()),
			base_generation: Some(3),
		};
		assert!(!format!("{upload:?}").contains("c2VjcmV0"));
		let json = serde_json::to_string(&upload).unwrap();
		assert_eq!(
			serde_json::from_str::<LocalAuthBundleUpload>(&json).unwrap(),
			upload
		);
	}
}
