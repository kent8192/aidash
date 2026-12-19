//! Registration example-test gate for Script tools (#1657 d1, d24).
//!
//! Executes every declared example test through the `runner/script_exec.py`
//! stdin/stdout JSON protocol with `AIDASH_SDK_MOCK_MODELS` so mocked model
//! calls are deterministic and incur zero inference cost. Registration is
//! refused unless every example test passes and outputs satisfy `output_schema`.

use super::super::repositories::script_tools::{ScriptToolTestReceipt, record_test_receipt};
use crate::{Error, Result};
use aidash_domain::tool::script::{ScriptExampleTest, ScriptToolConfig};
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

/// Maximum stdout or stderr captured from one example test run (8 MiB, #1657).
const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;

/// Default per-example timeout matching the Deployment script command default (600 s).
pub const DEFAULT_EXAMPLE_TIMEOUT: Duration = Duration::from_secs(600);

/// Configurable runner invoking `runner/script_exec.py`.
#[derive(Debug, Clone)]
pub struct ScriptTestRunner {
	pub python_bin: PathBuf,
	pub runner_script: PathBuf,
	pub timeout: Duration,
}

impl Default for ScriptTestRunner {
	fn default() -> Self {
		Self {
			python_bin: PathBuf::from("python3"),
			runner_script: PathBuf::from("runner/script_exec.py"),
			timeout: DEFAULT_EXAMPLE_TIMEOUT,
		}
	}
}

/// Complete report returned by running every example test of a Script tool version.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExampleTestReport {
	pub all_passed: bool,
	pub receipts: Vec<ScriptToolTestReceipt>,
	pub image_digest: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ScriptExecResponse {
	ok: bool,
	#[serde(default)]
	output: Option<Value>,
	#[serde(default)]
	error: Option<String>,
	#[serde(default)]
	image_digest: Option<String>,
}

fn canonicalize_json(value: &Value) -> Value {
	match value {
		Value::Object(map) => {
			let mut keys: Vec<&String> = map.keys().collect();
			keys.sort();
			let mut sorted = Map::with_capacity(map.len());
			for key in keys {
				sorted.insert(key.clone(), canonicalize_json(&map[key]));
			}
			Value::Object(sorted)
		}
		Value::Array(items) => Value::Array(items.iter().map(canonicalize_json).collect()),
		other => other.clone(),
	}
}

fn digest_json(value: &Value) -> Result<String> {
	let canonical = canonicalize_json(value);
	let bytes = serde_json::to_vec(&canonical)?;
	let digest = Sha256::digest(bytes);
	let mut hex = String::with_capacity(7 + digest.len() * 2);
	hex.push_str("sha256:");
	for byte in digest {
		use std::fmt::Write as _;
		let _ = write!(hex, "{byte:02x}");
	}
	Ok(hex)
}

async fn read_bounded<R: tokio::io::AsyncRead + Unpin>(
	mut reader: R,
	limit: usize,
) -> std::io::Result<Vec<u8>> {
	let mut buf = Vec::new();
	let mut chunk = [0_u8; 8192];
	loop {
		let read = reader.read(&mut chunk).await?;
		if read == 0 {
			break;
		}
		if buf.len().saturating_add(read) > limit {
			return Err(std::io::Error::new(
				std::io::ErrorKind::InvalidData,
				format!("script example output exceeded {limit} bytes"),
			));
		}
		buf.extend_from_slice(&chunk[..read]);
	}
	Ok(buf)
}

impl ScriptTestRunner {
	/// Runs all declared example tests for a Script tool version with zero-cost
	/// deterministic model mocks passed via `AIDASH_SDK_MOCK_MODELS`.
	pub async fn run_all(
		&self,
		config: &ScriptToolConfig,
		tenant: &str,
		tool_id: &str,
		tool_version: &str,
	) -> Result<ExampleTestReport> {
		config.validate()?;
		if !self.runner_script.exists() {
			return Err(Error::Unavailable(format!(
				"script test runner '{}' is not available",
				self.runner_script.display()
			)));
		}
		let input_validator = jsonschema::validator_for(&config.input_schema)
			.map_err(|error| Error::Invalid(format!("invalid input_schema: {error}")))?;
		let output_validator = jsonschema::validator_for(&config.output_schema)
			.map_err(|error| Error::Invalid(format!("invalid output_schema: {error}")))?;

		let mut receipts = Vec::with_capacity(config.examples.len());
		let mut all_passed = true;
		let mut image_digest: Option<String> = None;

		for example in &config.examples {
			let ran_at = Utc::now();
			let outcome = self
				.run_one(
					config,
					example,
					&input_validator,
					&output_validator,
					tenant,
					tool_id,
					tool_version,
					ran_at,
				)
				.await;
			match outcome {
				Ok((receipt, digest)) => {
					if !receipt.passed {
						all_passed = false;
					}
					if image_digest.is_none() {
						image_digest = digest;
					}
					receipts.push(receipt);
				}
				Err(error) => {
					all_passed = false;
					receipts.push(ScriptToolTestReceipt {
						tenant: tenant.to_owned(),
						tool_id: tool_id.to_owned(),
						tool_version: tool_version.to_owned(),
						name: example.name.clone(),
						passed: false,
						output_digest: None,
						error: Some(error.to_string()),
						ran_at,
					});
				}
			}
		}

		Ok(ExampleTestReport {
			all_passed,
			receipts,
			image_digest,
		})
	}

	#[allow(clippy::too_many_arguments)]
	async fn run_one(
		&self,
		config: &ScriptToolConfig,
		example: &ScriptExampleTest,
		input_validator: &jsonschema::Validator,
		output_validator: &jsonschema::Validator,
		tenant: &str,
		tool_id: &str,
		tool_version: &str,
		ran_at: DateTime<Utc>,
	) -> Result<(ScriptToolTestReceipt, Option<String>)> {
		if example.expected_output.is_some() && !input_validator.is_valid(&example.input) {
			return Ok((
				ScriptToolTestReceipt {
					tenant: tenant.to_owned(),
					tool_id: tool_id.to_owned(),
					tool_version: tool_version.to_owned(),
					name: example.name.clone(),
					passed: false,
					output_digest: None,
					error: Some("example input does not conform to input_schema".into()),
					ran_at,
				},
				None,
			));
		}

		let mock_models_json = serde_json::to_string(&example.mock_models)?;
		let request_payload = serde_json::to_vec(&json!({
			"language": config.language.as_str(),
			"source": config.source,
			"input": example.input,
			"declared_effects": config.declared_effects,
			"dependencies": config.dependencies,
			"mock_models": example.mock_models,
			"image": config.image,
		}))?;

		let mut cmd = Command::new(&self.python_bin);
		cmd.arg(&self.runner_script)
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.kill_on_drop(true)
			.env_clear();
		for var in ["PATH", "HOME", "TMPDIR", "LANG", "LC_ALL"] {
			if let Ok(value) = std::env::var(var) {
				cmd.env(var, value);
			}
		}
		cmd.env("AIDASH_SDK_MOCK_MODELS", mock_models_json);

		let mut child = cmd.spawn().map_err(|error| {
			Error::Unavailable(format!("failed to start script test runner: {error}"))
		})?;
		let mut stdin = child
			.stdin
			.take()
			.ok_or_else(|| Error::Internal("script test runner stdin unavailable".into()))?;
		let stdout = child
			.stdout
			.take()
			.ok_or_else(|| Error::Internal("script test runner stdout unavailable".into()))?;
		let stderr = child
			.stderr
			.take()
			.ok_or_else(|| Error::Internal("script test runner stderr unavailable".into()))?;

		let io_task = async {
			stdin.write_all(&request_payload).await?;
			stdin.shutdown().await?;
			drop(stdin);
			let (stdout_res, stderr_res, status_res) = tokio::join!(
				read_bounded(stdout, MAX_OUTPUT_BYTES),
				read_bounded(stderr, MAX_OUTPUT_BYTES),
				child.wait(),
			);
			Ok::<_, std::io::Error>((stdout_res?, stderr_res?, status_res?))
		};

		let (stdout_bytes, stderr_bytes, status) =
			match tokio::time::timeout(self.timeout, io_task).await {
				Ok(Ok(output)) => output,
				Ok(Err(error)) => {
					return Ok((
						ScriptToolTestReceipt {
							tenant: tenant.to_owned(),
							tool_id: tool_id.to_owned(),
							tool_version: tool_version.to_owned(),
							name: example.name.clone(),
							passed: false,
							output_digest: None,
							error: Some(format!("script test I/O failed: {error}")),
							ran_at,
						},
						None,
					));
				}
				Err(_) => {
					let _ = child.kill().await;
					return Ok((
						ScriptToolTestReceipt {
							tenant: tenant.to_owned(),
							tool_id: tool_id.to_owned(),
							tool_version: tool_version.to_owned(),
							name: example.name.clone(),
							passed: false,
							output_digest: None,
							error: Some(format!(
								"script example test exceeded {}s timeout",
								self.timeout.as_secs()
							)),
							ran_at,
						},
						None,
					));
				}
			};

		let exec: ScriptExecResponse = match serde_json::from_slice(&stdout_bytes) {
			Ok(parsed) => parsed,
			Err(error) => {
				let stderr_text = String::from_utf8_lossy(&stderr_bytes);
				let stderr_excerpt: String = stderr_text.chars().take(1024).collect();
				return Ok((
					ScriptToolTestReceipt {
						tenant: tenant.to_owned(),
						tool_id: tool_id.to_owned(),
						tool_version: tool_version.to_owned(),
						name: example.name.clone(),
						passed: false,
						output_digest: None,
						error: Some(format!(
							"script runner exited {status} with invalid JSON response ({error}): {stderr_excerpt}"
						)),
						ran_at,
					},
					None,
				));
			}
		};

		let image_digest = exec.image_digest.clone();
		let receipt = evaluate_example_outcome(
			tenant,
			tool_id,
			tool_version,
			example,
			output_validator,
			status.success(),
			exec,
			ran_at,
		)?;
		Ok((receipt, image_digest))
	}
}

#[allow(clippy::too_many_arguments)]
fn evaluate_example_outcome(
	tenant: &str,
	tool_id: &str,
	tool_version: &str,
	example: &ScriptExampleTest,
	output_validator: &jsonschema::Validator,
	exit_ok: bool,
	exec: ScriptExecResponse,
	ran_at: DateTime<Utc>,
) -> Result<ScriptToolTestReceipt> {
	match (&example.expected_output, &example.expected_error) {
		(Some(expected), None) => {
			if !exit_ok || !exec.ok {
				return Ok(ScriptToolTestReceipt {
					tenant: tenant.to_owned(),
					tool_id: tool_id.to_owned(),
					tool_version: tool_version.to_owned(),
					name: example.name.clone(),
					passed: false,
					output_digest: None,
					error: Some(
						exec.error
							.unwrap_or_else(|| "script exited with failure".into()),
					),
					ran_at,
				});
			}
			let Some(actual) = exec.output else {
				return Ok(ScriptToolTestReceipt {
					tenant: tenant.to_owned(),
					tool_id: tool_id.to_owned(),
					tool_version: tool_version.to_owned(),
					name: example.name.clone(),
					passed: false,
					output_digest: None,
					error: Some("script runner returned ok=true without output".into()),
					ran_at,
				});
			};
			let digest = digest_json(&actual)?;
			if !output_validator.is_valid(&actual) {
				let detail = output_validator
					.iter_errors(&actual)
					.next()
					.map(|err| err.to_string())
					.unwrap_or_else(|| "schema validation failed".into());
				return Ok(ScriptToolTestReceipt {
					tenant: tenant.to_owned(),
					tool_id: tool_id.to_owned(),
					tool_version: tool_version.to_owned(),
					name: example.name.clone(),
					passed: false,
					output_digest: Some(digest),
					error: Some(format!("output does not match output_schema: {detail}")),
					ran_at,
				});
			}
			if actual != *expected {
				return Ok(ScriptToolTestReceipt {
					tenant: tenant.to_owned(),
					tool_id: tool_id.to_owned(),
					tool_version: tool_version.to_owned(),
					name: example.name.clone(),
					passed: false,
					output_digest: Some(digest),
					error: Some(format!(
						"output mismatch: expected {expected}, got {actual}"
					)),
					ran_at,
				});
			}
			Ok(ScriptToolTestReceipt {
				tenant: tenant.to_owned(),
				tool_id: tool_id.to_owned(),
				tool_version: tool_version.to_owned(),
				name: example.name.clone(),
				passed: true,
				output_digest: Some(digest),
				error: None,
				ran_at,
			})
		}
		(None, Some(expected_error)) => {
			if exec.ok && exit_ok {
				let digest = exec.output.as_ref().map(digest_json).transpose()?;
				return Ok(ScriptToolTestReceipt {
					tenant: tenant.to_owned(),
					tool_id: tool_id.to_owned(),
					tool_version: tool_version.to_owned(),
					name: example.name.clone(),
					passed: false,
					output_digest: digest,
					error: Some(format!(
						"expected error containing '{expected_error}', but script succeeded"
					)),
					ran_at,
				});
			}
			let actual_error = exec.error.unwrap_or_default();
			if !actual_error.contains(expected_error) {
				return Ok(ScriptToolTestReceipt {
					tenant: tenant.to_owned(),
					tool_id: tool_id.to_owned(),
					tool_version: tool_version.to_owned(),
					name: example.name.clone(),
					passed: false,
					output_digest: None,
					error: Some(format!(
						"expected error containing '{expected_error}', got '{actual_error}'"
					)),
					ran_at,
				});
			}
			Ok(ScriptToolTestReceipt {
				tenant: tenant.to_owned(),
				tool_id: tool_id.to_owned(),
				tool_version: tool_version.to_owned(),
				name: example.name.clone(),
				passed: true,
				output_digest: None,
				error: None,
				ran_at,
			})
		}
		_ => Err(Error::Invalid(format!(
			"script example test '{}' must declare exactly one of expected_output or expected_error",
			example.name
		))),
	}
}

/// Persists all example test receipts and refuses registration if any failed
/// or if no receipts were produced.
pub(crate) async fn enforce_registration_gate(
	tx: &mut dyn TransactionExecutor,
	report: &ExampleTestReport,
) -> Result<()> {
	if report.receipts.is_empty() {
		return Err(Error::Unprocessable(
			"script tool registration refused: no example test receipts recorded".into(),
		));
	}
	for receipt in &report.receipts {
		record_test_receipt(tx, receipt).await?;
	}
	if !report.all_passed || report.receipts.iter().any(|receipt| !receipt.passed) {
		let failed: Vec<String> = report
			.receipts
			.iter()
			.filter(|receipt| !receipt.passed)
			.map(|receipt| {
				let reason = receipt.error.as_deref().unwrap_or("failed");
				format!("{}: {reason}", receipt.name)
			})
			.collect();
		return Err(Error::Unprocessable(format!(
			"script tool registration refused; failing example tests: {}",
			failed.join("; ")
		)));
	}
	Ok(())
}

/// Convenience entry point using the default [`ScriptTestRunner`] configuration.
pub async fn run_example_tests(
	config: &ScriptToolConfig,
	tenant: &str,
	tool_id: &str,
	tool_version: &str,
) -> Result<ExampleTestReport> {
	ScriptTestRunner::default()
		.run_all(config, tenant, tool_id, tool_version)
		.await
}
