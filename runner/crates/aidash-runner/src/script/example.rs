//! Example tests of a Script tool (`/v2/script-tests`), each in an isolated Pod
//! of its own: no network, no credential, mocked models.
//!
//! A test has no effects, so one whose Runner stopped is run again once its old
//! Pod is confirmed gone.
use super::{
	Launch, blocking, conflict, hold, identity, now, operator_image, pin, prune, refused, running,
	verify,
};
use crate::{
	Controller, Reply,
	admission::Profile,
	allocation::Origin,
	bad,
	journal::{read, save},
	refusal::unwritten,
	unavailable,
};
use aidash_runner_protocol::{
	ExecutionPodErrorCode,
	script::{ScriptReceipt, ScriptTest},
};
use axum::http::StatusCode;
use serde_json::json;
use std::{
	path::{Path, PathBuf},
	time::Duration,
};
use uuid::Uuid;

/// How long a finished test answers a repeated request.
const KEPT: Duration = Duration::from_secs(86400);

fn is_finished_test(path: &Path) -> bool {
	path.file_name()
		.and_then(|name| name.to_str())
		.is_some_and(|name| name.starts_with("script-") && name.ends_with(".json"))
		&& read(path).is_ok_and(|record| record["termination_confirmed"] == true)
}

impl Controller {
	fn example_path(&self, operation: Uuid) -> PathBuf {
		self.isolated_root()
			.join(format!("script-{operation}.json"))
	}

	/// The receipt of a test that ended. Another request's ID is a conflict.
	fn tested(&self, operation: Uuid, digest: &str) -> Reply<Option<ScriptReceipt>> {
		let record = match read(&self.example_path(operation)) {
			Ok(record) => record,
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
			Err(_) => return Err(unavailable()),
		};
		if record["digest"] != digest {
			return Err(conflict());
		}
		if record["termination_confirmed"] != true {
			return Ok(None);
		}
		serde_json::from_value(record["receipt"].clone())
			.map(Some)
			.map_err(|_| unavailable())
	}

	pub(crate) async fn example_test(&self, test: ScriptTest) -> Reply<ScriptReceipt> {
		let until = hold(&self.config);
		if test.seconds.get() > super::MAX_SECONDS || test.usage_tenant.is_empty() {
			return Err(bad());
		}
		let (test, digest) = blocking(move || {
			let digest = identity(&test)?;
			Ok((test, digest))
		})
		.await?;
		let operation = test.operation_id;
		if let Some(receipt) = self.tested(operation, &digest)? {
			return Ok(receipt);
		}
		let (controller, same) = (self.clone(), digest.clone());
		let receipt = self
			.scripts
			.join(("script_test", operation), &digest, until, async move {
				controller.run_example(test, &same).await
			})
			.await?;
		Ok(receipt.unwrap_or_else(|| running(operation)))
	}

	async fn run_example(&self, test: ScriptTest, digest: &str) -> Reply<ScriptReceipt> {
		let operation = test.operation_id;
		// Another request may have finished it since the caller looked.
		if let Some(receipt) = self.tested(operation, digest)? {
			return Ok(receipt);
		}
		self.require_admission()?;
		let image = match test.program.image.as_deref() {
			None => None,
			Some(wanted) => {
				let digest =
					pin(wanted).ok_or_else(|| refused("the image is not pinned to a digest"))?;
				let image = operator_image(&self.config, digest).ok_or_else(|| {
					crate::refusal(
						StatusCode::CONFLICT,
						ExecutionPodErrorCode::SettingsMismatch,
						"the image is not one this Runner is configured with",
					)
				})?;
				Some(image.to_owned())
			}
		};
		let origin = Origin {
			tenant: test.usage_tenant.clone(),
			digest: digest.to_owned(),
		};
		let (payload, seconds) = blocking(move || {
			verify(&test.program)?;
			let seconds = test.seconds.get();
			let payload = Launch {
				language: test.program.language,
				source: &test.program.source,
				effects: &test.program.effects,
				bundled_app: test.program.bundled_app,
				node: None,
				input: &test.input,
				mock_models: Some(&test.mock_models),
				seconds,
				artifacts: &test.program.artifacts,
			}
			.payload()?;
			Ok((payload, seconds))
		})
		.await?;
		let path = self.example_path(operation);
		if path.try_exists().map_err(|_| unavailable())? {
			self.retire_isolated(operation).await?;
		}
		prune(&self.isolated_root(), KEPT, is_finished_test);
		save(
			&path,
			&json!({"operation_id":operation,"digest":digest,"status":"running","started_at":now()}),
		)
		.map_err(unwritten)?;
		let profile = Profile::Script {
			operation,
			payload,
			image,
			seconds: seconds.into(),
		};
		// `ephemeral` answers only after the Node guard confirmed that the
		// container's processes are gone and the Pod is deleted.
		let ran = self
			.ephemeral(operation, profile, Some(origin), None, None)
			.await;
		let outcome = ran.and_then(|seen| {
			let mut receipt: ScriptReceipt = serde_json::from_value(seen)?;
			receipt.termination_confirmed = true;
			receipt.check(operation).map_err(anyhow::Error::msg)?;
			Ok(receipt)
		});
		match outcome {
			Ok(receipt) => {
				save(
					&path,
					&json!({"operation_id":operation,"digest":digest,"status":receipt.status,
						"termination_confirmed":true,"receipt":receipt,"completed_at":now()}),
				)
				.map_err(unwritten)?;
				Ok(receipt)
			}
			Err(error) => {
				tracing::warn!(%operation, %error, "a Script example test did not run");
				// An unconfirmed Pod keeps its record, so that it is retired first.
				if self.retire_isolated(operation).await.is_ok() {
					let _ = std::fs::remove_file(&path);
				}
				Err(unavailable())
			}
		}
	}
}
