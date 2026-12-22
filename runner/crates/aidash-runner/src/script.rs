//! Script tools (#1657, ADR 0249): what a call in a Task Pod
//! (`execution_pod/script.rs`) and an isolated example test (`example`) share.
//!
//! The Runner checks each dependency file, hands the script to
//! `script_launch.py` as one payload and turns the launcher's output into a
//! [`ScriptReceipt`].
mod example;

use crate::{Failure, Reply, bad, refusal, unavailable};
use aidash_runner_protocol::{
	ExecutionPodErrorCode,
	canonical::canonical_json,
	control::Refusal,
	script::{
		ANSWER_SECONDS, ScriptArtifact, ScriptProgram, ScriptReceipt, ScriptRunLanguage,
		ScriptStatus, is_image_digest,
	},
};
use axum::http::StatusCode;
use base64::{Engine, engine::general_purpose::STANDARD};
use k8s_openapi::api::core::v1::Pod;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
	collections::{BTreeMap, HashMap},
	path::Path,
	sync::Mutex,
	time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;
use uuid::Uuid;

/// A tool's dependency files take up to 16 MiB, 22 MiB as base64, beside its
/// source and input.
pub(crate) const BODY_BYTES: usize = 32 << 20;
/// `script_exec.py` prints at most 8 MiB of the script's output and its marks.
pub(crate) const OUTPUT_BYTES: usize = (8 << 20) + (64 << 10);
/// The kind of a script's command record.
pub(crate) const KIND: &str = "script";
pub(crate) const LAUNCHER: &str = "/opt/aidash/script_launch.py";
pub(crate) const MAX_SECONDS: u32 = 86400;
/// How long a request waits for the script, and then for one last look at it.
const HOLD_SECONDS: u64 = 15;
pub(crate) const LAST_LOOK: Duration = Duration::from_secs(3);
const _: () = assert!(HOLD_SECONDS + LAST_LOOK.as_secs() < ANSWER_SECONDS);
/// How long an answer nobody asked for is kept.
const KEPT: Duration = Duration::from_secs(600);

// The frame of `script_exec.py` and the exit code of `script_launch.py`.
const OUTPUT_MARK: &[u8] = b"\x1eaidash-duty-script-output\n";
const ERROR_MARK: &[u8] = b"\n\x1eaidash-duty-script-error ";
const TIMED_OUT: i64 = 124;
const REASON_CHARS: usize = 4000;

pub(crate) fn now() -> f64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_secs_f64()
}

/// Until when one request may wait. `script_answer_seconds` only shortens it.
pub(crate) fn hold(config: &Value) -> tokio::time::Instant {
	let seconds = config["script_answer_seconds"]
		.as_u64()
		.unwrap_or(HOLD_SECONDS)
		.min(HOLD_SECONDS);
	tokio::time::Instant::now() + Duration::from_secs(seconds)
}

/// Decoding and hashing a body of this size would hold up other requests.
pub(crate) async fn blocking<T: Send + 'static>(
	work: impl FnOnce() -> Reply<T> + Send + 'static,
) -> Reply<T> {
	tokio::task::spawn_blocking(work)
		.await
		.map_err(|_| unavailable())?
}

/// What makes two requests the same. The caller takes the credential out first.
pub(crate) fn identity(request: &impl Serialize) -> Reply<String> {
	let request = serde_json::to_value(request).map_err(|_| bad())?;
	Ok(hex::encode(Sha256::digest(canonical_json(&request, false))))
}

fn refused(message: &str) -> Failure {
	refusal(
		StatusCode::BAD_REQUEST,
		ExecutionPodErrorCode::InvalidRequest,
		message,
	)
}

fn verify_artifact(language: ScriptRunLanguage, artifact: &ScriptArtifact) -> Reply<()> {
	let named = format!("dependency {}@{}", artifact.name, artifact.version);
	let known = match language {
		ScriptRunLanguage::Python => artifact.ecosystem == "pypi",
		ScriptRunLanguage::TypeScript => matches!(artifact.ecosystem.as_str(), "npm" | "jsr"),
		ScriptRunLanguage::Shell => false,
	};
	if !known {
		return Err(refused(&format!("{named} does not fit the language")));
	}
	let data = STANDARD
		.decode(&artifact.data)
		.map_err(|_| refused(&format!("{named} is not base64")))?;
	if data.len() as u64 != artifact.size || hex::encode(Sha256::digest(&data)) != artifact.digest {
		return Err(refused(&format!("{named} does not match its digest")));
	}
	Ok(())
}

/// Checks every dependency file against its digest. `script_launch.py` checks
/// them again where it unpacks them, and limits what they unpack to.
pub(crate) fn verify(program: &ScriptProgram) -> Reply<()> {
	if program.bundled_app && program.language == ScriptRunLanguage::Shell {
		return Err(refused("an App's own script is not written in shell"));
	}
	program
		.artifacts
		.iter()
		.try_for_each(|artifact| verify_artifact(program.language, artifact))
}

/// What `script_launch.py` reads. It holds no credential.
#[derive(Serialize)]
pub(crate) struct Launch<'a> {
	pub language: ScriptRunLanguage,
	pub source: &'a str,
	pub effects: &'a [String],
	pub bundled_app: bool,
	pub node: Option<&'a str>,
	pub input: &'a Value,
	pub mock_models: Option<&'a BTreeMap<String, Vec<Value>>>,
	pub seconds: u32,
	pub artifacts: &'a [ScriptArtifact],
}

pub(crate) struct Payload {
	pub bytes: Vec<u8>,
	pub digest: String,
}

impl Launch<'_> {
	pub fn payload(&self) -> Reply<Payload> {
		let bytes = serde_json::to_vec(self).map_err(|_| bad())?;
		if bytes.len() > BODY_BYTES {
			return Err(bad());
		}
		let digest = hex::encode(Sha256::digest(&bytes));
		Ok(Payload { bytes, digest })
	}
}

/// The digest of the image a container runs, as the container runtime reports it.
pub(crate) fn image_digest(pod: &Pod, container: &str) -> Option<String> {
	let status = pod.status.as_ref()?;
	let mut containers = status
		.init_container_statuses
		.iter()
		.chain(&status.container_statuses)
		.flatten();
	crate::task_pods::extract_sha256_digest(&containers.find(|c| c.name == container)?.image_id)
		.filter(|digest| is_image_digest(digest))
}

/// The `sha256:` digest an image reference is pinned to.
pub(crate) fn pin(image: &str) -> Option<&str> {
	image
		.rsplit_once('@')
		.map(|(_, digest)| digest)
		.filter(|digest| is_image_digest(digest))
}

/// The operator's reference to the image with this digest. A version's own
/// reference never reaches a Pod: the node would pull it from whatever registry
/// the Tenant wrote.
pub(crate) fn operator_image<'a>(config: &'a Value, digest: &str) -> Option<&'a str> {
	["image", "pod_image", "helper_image"]
		.into_iter()
		.filter_map(|key| config[key].as_str())
		.find(|image| pin(image) == Some(digest))
}

/// How a script ended, with its value or the reason it has none.
pub(crate) type End = (ScriptStatus, Result<Value, String>);

pub(crate) fn failed(reason: impl Into<String>) -> End {
	(ScriptStatus::Failed, Err(reason.into()))
}
pub(crate) fn timed_out() -> End {
	let reason = "the script did not end within its time limit";
	(ScriptStatus::TimedOut, Err(reason.into()))
}
pub(crate) fn cancelled() -> End {
	(
		ScriptStatus::Cancelled,
		Err("the script was stopped".into()),
	)
}

/// The end of a program's error output, where its reason is.
fn tail(text: &str) -> String {
	let text = text.trim();
	let skipped = text.chars().count().saturating_sub(REASON_CHARS);
	text.chars().skip(skipped).collect()
}

/// Reads what `script_launch.py` left behind.
pub(crate) fn conclude(exit: Option<i64>, stdout: &[u8], stderr: &[u8], whole: bool) -> End {
	match exit {
		Some(0) => {}
		Some(TIMED_OUT) => return timed_out(),
		_ => {
			let reason = tail(&String::from_utf8_lossy(stderr));
			return failed(format!("the script could not be run: {reason}"));
		}
	}
	if !whole {
		return failed("the script's output did not arrive whole");
	}
	let Some(output) = stdout.strip_prefix(OUTPUT_MARK) else {
		return failed("the script could not be run: its output has no frame");
	};
	// JSON never holds a raw record separator, so a value never holds the mark.
	let error = output
		.windows(ERROR_MARK.len())
		.rposition(|part| part == ERROR_MARK);
	if let Some(at) = error {
		let error = String::from_utf8_lossy(&output[at + ERROR_MARK.len()..]);
		let (code, reason) = error.split_once('\n').unwrap_or((&*error, ""));
		return failed(match tail(reason) {
			reason if reason.is_empty() => format!("the script exited with {code}"),
			reason => format!("the script exited with {code}: {reason}"),
		});
	}
	match serde_json::from_slice(output) {
		Ok(value) => (ScriptStatus::Completed, Ok(value)),
		Err(error) => failed(format!("the script did not print one JSON value: {error}")),
	}
}

pub(crate) fn running(operation_id: Uuid) -> ScriptReceipt {
	ScriptReceipt {
		operation_id,
		status: ScriptStatus::Running,
		ok: false,
		output: None,
		error: None,
		image_digest: None,
		termination_confirmed: false,
	}
}

/// The receipt of a script whose end the caller has seen.
pub(crate) fn ended(operation_id: Uuid, (status, result): End, image: &str) -> ScriptReceipt {
	let (output, error) = match result {
		Ok(value) => (Some(value), None),
		Err(reason) => (None, Some(reason)),
	};
	ScriptReceipt {
		operation_id,
		status,
		ok: output.is_some(),
		output,
		error,
		image_digest: Some(image.to_owned()),
		termination_confirmed: true,
	}
}

pub(crate) fn conflict() -> Failure {
	refusal(
		StatusCode::CONFLICT,
		ExecutionPodErrorCode::CommandConflict,
		"the operation ID was used for another request",
	)
}

/// Removes records in `dir` that nobody changed for `age` and that `done` accepts.
pub(crate) fn prune(dir: &Path, age: Duration, done: impl Fn(&Path) -> bool) {
	for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
		let old = entry
			.metadata()
			.and_then(|m| m.modified())
			.is_ok_and(|at| at.elapsed().is_ok_and(|past| past > age));
		if old && done(&entry.path()) {
			let _ = std::fs::remove_file(entry.path());
		}
	}
}

type Answer = Result<ScriptReceipt, (StatusCode, Refusal)>;
/// The kind of work and its operation ID.
type Key = (&'static str, Uuid);

struct Work {
	digest: String,
	began: Instant,
	answer: watch::Receiver<Option<Answer>>,
}

/// Work that goes on after the request that began it was answered.
#[derive(Default)]
pub(crate) struct Works(Mutex<HashMap<Key, Work>>);

impl Works {
	/// Begins `work` unless the same work is going on, and waits for its answer.
	/// `None` means that it still goes on at `until`.
	pub async fn join(
		&self,
		key: Key,
		digest: &str,
		until: tokio::time::Instant,
		work: impl Future<Output = Reply<ScriptReceipt>> + Send + 'static,
	) -> Reply<Option<ScriptReceipt>> {
		let mut answer = self.begin(key, digest, work)?;
		let Ok(answer) = tokio::time::timeout_at(until, answer.wait_for(Option::is_some))
			.await
			.map(|seen| seen.ok().and_then(|answer| answer.clone()))
		else {
			return Ok(None);
		};
		// Whoever asks again finds the durable record, or may begin again.
		if let Ok(mut works) = self.0.lock()
			&& works
				.get(&key)
				.is_some_and(|w| w.answer.borrow().is_some() || w.answer.has_changed().is_err())
		{
			works.remove(&key);
		}
		answer
			.ok_or_else(unavailable)?
			.map(Some)
			.map_err(|(status, refusal)| Failure(status, Box::new(refusal)))
	}

	fn begin(
		&self,
		key: Key,
		digest: &str,
		work: impl Future<Output = Reply<ScriptReceipt>> + Send + 'static,
	) -> Reply<watch::Receiver<Option<Answer>>> {
		let mut works = self.0.lock().map_err(|_| unavailable())?;
		works.retain(|_, w| w.answer.borrow().is_none() || w.began.elapsed() < KEPT);
		if let Some(known) = works.get(&key) {
			if known.digest != digest {
				return Err(conflict());
			}
			return Ok(known.answer.clone());
		}
		let (send, answer) = watch::channel(None);
		works.insert(
			key,
			Work {
				digest: digest.to_owned(),
				began: Instant::now(),
				answer: answer.clone(),
			},
		);
		tokio::spawn(async move {
			let done = work
				.await
				.map_err(|Failure(status, refusal)| (status, *refusal));
			let _ = send.send(Some(done));
		});
		Ok(answer)
	}
}

#[cfg(test)]
mod tests;
