//! Registration example-test gate for Script tools (#1657 d1, d24).
//!
//! Every example runs on the isolated Runner, without a network and with its
//! mocked model answers, so a test costs no inference and no Tenant code runs
//! in this process. Registration is refused unless every example passes.

use super::super::repositories::script_tools::{ScriptToolTestReceipt, record_test_receipt};
use crate::{Error, Result};
use aidash_application::ports::capabilities::runner::RunnerTransport;
use aidash_application::script_tools::{
	self,
	protocol::{ScriptArtifact, ScriptReceipt, ScriptTest, ScriptTestProfile},
};
use aidash_domain::tool::script::{ScriptExampleTest, ScriptToolConfig};
use chrono::Utc;
use reinhardt::db::backends::TransactionExecutor;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::num::NonZeroU32;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// The Deployment's limit for one Script tool command (ADR 0249).
pub(crate) const COMMAND_SECONDS: NonZeroU32 = NonZeroU32::new(600).expect("nonzero limit");

/// Every example's receipt of one Script tool version.
#[derive(Debug, Clone)]
pub(crate) struct ExampleTestReport {
	pub receipts: Vec<ScriptToolTestReceipt>,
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

/// The version under test.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Subject<'a> {
	pub tenant: &'a str,
	pub tool_id: &'a str,
	pub tool_version: &'a str,
}

/// Runs every example of a version on the Runner. The examples share the time of
/// one command, because the registration's request waits for all of them. An
/// example the Runner could not run has no receipt, so the whole registration
/// fails with that error.
pub(crate) async fn run_example_tests(
	outside: &mut aidash_application::OutsideTx,
	runner: &dyn RunnerTransport,
	config: &ScriptToolConfig,
	artifacts: &[ScriptArtifact],
	subject: Subject<'_>,
) -> Result<ExampleTestReport> {
	config.validate()?;
	let schema = |name: &str, schema: &Value| {
		jsonschema::validator_for(schema)
			.map_err(|error| Error::Invalid(format!("invalid {name}: {error}")))
	};
	let input_schema = schema("input_schema", &config.input_schema)?;
	let output_schema = schema("output_schema", &config.output_schema)?;
	// An example that promises an output must be a call the version accepts.
	for example in &config.examples {
		if example.expected_output.is_some() && !input_schema.is_valid(&example.input) {
			return Err(Error::Unprocessable(format!(
				"script example test '{}': the input does not match input_schema",
				example.name
			)));
		}
	}
	let program = script_tools::program(config, artifacts.to_vec());
	let mut receipts = Vec::with_capacity(config.examples.len());
	let started = Instant::now();
	for example in &config.examples {
		let seconds = remaining(started.elapsed()).ok_or_else(|| {
			Error::Unprocessable(format!(
				"the script example tests did not end within {COMMAND_SECONDS} s; '{}' did not run",
				example.name
			))
		})?;
		let ran_at = Utc::now();
		let receipt = script_tools::run_test(
			outside,
			runner,
			&ScriptTest {
				profile: ScriptTestProfile::ScriptExample,
				operation_id: Uuid::new_v4(),
				usage_tenant: subject.tenant.to_owned(),
				program: program.clone(),
				input: example.input.clone(),
				mock_models: example.mock_models.clone(),
				seconds,
			},
		)
		.await?;
		let (output_digest, error) = evaluate(example, &output_schema, &receipt)?;
		receipts.push(ScriptToolTestReceipt {
			tenant: subject.tenant.to_owned(),
			tool_id: subject.tool_id.to_owned(),
			tool_version: subject.tool_version.to_owned(),
			name: example.name.clone(),
			passed: error.is_none(),
			output_digest,
			error,
			// `run_test` returns only receipts that name their image.
			image_digest: receipt
				.image_digest
				.ok_or_else(|| Error::Internal("script receipt names no image".into()))?,
			ran_at,
		});
	}
	Ok(ExampleTestReport { receipts })
}

/// The seconds left for the next example after `elapsed`.
fn remaining(elapsed: Duration) -> Option<NonZeroU32> {
	let elapsed = u32::try_from(elapsed.as_secs()).unwrap_or(u32::MAX);
	NonZeroU32::new(COMMAND_SECONDS.get().saturating_sub(elapsed))
}

/// The output's digest, and why the example failed if it did.
fn evaluate(
	example: &ScriptExampleTest,
	output_schema: &jsonschema::Validator,
	receipt: &ScriptReceipt,
) -> Result<(Option<String>, Option<String>)> {
	let digest = receipt.output.as_ref().map(digest_json).transpose()?;
	let failure = match (
		&example.expected_output,
		&example.expected_error,
		&receipt.output,
	) {
		(Some(expected), None, Some(actual)) => {
			if let Some(error) = output_schema.iter_errors(actual).next() {
				Some(format!("output does not match output_schema: {error}"))
			} else if actual != expected {
				Some(format!(
					"output mismatch: expected {expected}, got {actual}"
				))
			} else {
				None
			}
		}
		(Some(_), None, None) => Some(
			receipt
				.error
				.clone()
				.unwrap_or_else(|| "script exited with failure".into()),
		),
		(None, Some(expected), Some(_)) => Some(format!(
			"expected error containing '{expected}', but script succeeded"
		)),
		(None, Some(expected), None) => {
			let actual = receipt.error.as_deref().unwrap_or_default();
			(!actual.contains(expected.as_str()))
				.then(|| format!("expected error containing '{expected}', got '{actual}'"))
		}
		_ => {
			return Err(Error::Invalid(format!(
				"script example test '{}' must declare exactly one of expected_output or expected_error",
				example.name
			)));
		}
	};
	Ok((digest, failure))
}

/// Stores the receipts of a version whose every example passed, and refuses any
/// other version.
pub(crate) async fn enforce_registration_gate(
	tx: &mut dyn TransactionExecutor,
	report: &ExampleTestReport,
) -> Result<()> {
	refuse_failed(report)?;
	for receipt in &report.receipts {
		record_test_receipt(tx, receipt).await?;
	}
	Ok(())
}

fn refuse_failed(report: &ExampleTestReport) -> Result<()> {
	if report.receipts.is_empty() {
		return Err(Error::Unprocessable(
			"script tool registration refused: no example test receipts recorded".into(),
		));
	}
	let failed: Vec<String> = report
		.receipts
		.iter()
		.filter(|receipt| !receipt.passed)
		.map(|receipt| {
			let reason = receipt.error.as_deref().unwrap_or("failed");
			format!("{}: {reason}", receipt.name)
		})
		.collect();
	if failed.is_empty() {
		Ok(())
	} else {
		Err(Error::Unprocessable(format!(
			"script tool registration refused; failing example tests: {}",
			failed.join("; ")
		)))
	}
}

#[cfg(test)]
mod tests;
