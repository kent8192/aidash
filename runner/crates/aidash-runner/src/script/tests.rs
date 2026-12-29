use super::*;
use aidash_runner_protocol::script::{ScriptRun, ScriptTest};
use serde_json::json;

fn golden() -> Value {
	serde_json::from_str(include_str!("../../../../fixtures/script-launch.json")).unwrap()
}

fn launch(program: &ScriptProgram) -> Launch<'_> {
	Launch {
		language: program.language,
		source: &program.source,
		effects: &program.effects,
		bundled_app: program.bundled_app,
		node: None,
		input: &Value::Null,
		mock_models: None,
		seconds: 1,
		artifacts: &program.artifacts,
	}
}

/// `test_script_launch.py` runs these payloads.
#[test]
fn the_launcher_gets_the_payload_it_is_tested_with() -> anyhow::Result<()> {
	let golden = golden();
	let run: ScriptRun = serde_json::from_value(golden["run"].clone())?;
	let test: ScriptTest = serde_json::from_value(golden["test"].clone())?;
	for (payload, expected) in [
		(
			Launch {
				node: Some(&run.node),
				input: &run.input,
				seconds: run.seconds.get(),
				..launch(&run.program)
			}
			.payload(),
			&golden["run_payload"],
		),
		(
			Launch {
				input: &test.input,
				mock_models: Some(&test.mock_models),
				seconds: test.seconds.get(),
				..launch(&test.program)
			}
			.payload(),
			&golden["test_payload"],
		),
	] {
		let Ok(payload) = payload else {
			panic!("no payload")
		};
		assert_eq!(std::str::from_utf8(&payload.bytes)?, *expected);
		assert_eq!(payload.digest, hex::encode(Sha256::digest(&payload.bytes)));
	}
	Ok(())
}

/// `test_script_launch.py` builds these frames with `script_exec.py`.
#[test]
fn the_launchers_frames_become_receipts() {
	for frame in golden()["frames"].as_array().unwrap() {
		let stdout = frame["stdout"].as_str().unwrap().as_bytes();
		let end = conclude(frame["exit"].as_i64(), stdout, b"", true);
		let receipt = ended(Uuid::nil(), end, &format!("sha256:{}", "a".repeat(64)));
		assert_eq!(receipt.check(Uuid::nil()), Ok(()));
		assert_eq!(json!(receipt.status), frame["status"]);
		assert_eq!(receipt.output.as_ref(), frame.get("output"));
		assert_eq!(receipt.error.as_deref(), frame["error"].as_str());
	}
}

#[test]
fn output_without_a_whole_frame_is_a_failure() {
	let frame = b"\x1eaidash-duty-script-output\n{}";
	for (exit, stdout, whole, expected) in [
		(Some(0), &frame[..], false, "did not arrive whole"),
		(Some(0), &b"{}"[..], true, "no frame"),
		(Some(0), &frame[..frame.len() - 1], true, "one JSON value"),
		(Some(137), &frame[..], true, "could not be run: killed"),
		(None, &frame[..], true, "could not be run: killed"),
	] {
		let (status, result) = conclude(exit, stdout, b"killed\n", whole);
		assert_eq!(status, ScriptStatus::Failed);
		assert!(result.unwrap_err().contains(expected), "{expected}");
	}
	let long = "é".repeat(REASON_CHARS + 5);
	assert_eq!(tail(&long).chars().count(), REASON_CHARS);
}

#[test]
fn dependencies_are_checked_against_their_digest() -> anyhow::Result<()> {
	let run: ScriptRun = serde_json::from_value(golden()["run"].clone())?;
	assert!(verify(&run.program).is_ok());
	let changes: [fn(&mut ScriptProgram); 6] = [
		|p| p.artifacts[0].digest = "0".repeat(64),
		|p| p.artifacts[0].digest = p.artifacts[0].digest.to_uppercase(),
		|p| p.artifacts[0].size += 1,
		|p| p.artifacts[0].data.push('!'),
		|p| p.artifacts[0].ecosystem = "npm".into(),
		|p| p.language = ScriptRunLanguage::Shell,
	];
	for (index, change) in changes.iter().enumerate() {
		let mut program = run.program.clone();
		change(&mut program);
		let refusal = verify(&program).err().map(|failure| failure.code().clone());
		assert_eq!(
			refusal,
			Some(ExecutionPodErrorCode::InvalidRequest),
			"change {index}"
		);
	}
	let mut bundled = run.program;
	bundled.artifacts.clear();
	bundled.language = ScriptRunLanguage::Shell;
	assert!(verify(&bundled).is_ok());
	bundled.bundled_app = true;
	assert!(verify(&bundled).is_err());
	Ok(())
}

#[test]
fn only_an_observed_digest_is_reported() -> anyhow::Result<()> {
	let digest = format!("sha256:{}", "a".repeat(64));
	let pod = |id: &str| -> anyhow::Result<Pod> {
		Ok(serde_json::from_value(json!({
			"spec":{"containers":[{"name":"execution","image":format!("runner@{digest}")}]},
			"status":{"containerStatuses":[{"name":"execution","image":"runner","imageID":id,
				"ready":true,"restartCount":0}]}
		}))?)
	};
	for id in [&digest, &format!("docker.io/library/runner@{digest}")] {
		assert_eq!(image_digest(&pod(id)?, "execution"), Some(digest.clone()));
	}
	assert_eq!(image_digest(&pod(&digest)?, "image-root"), None);
	// The digest the Pod asked for is not what it was seen to run.
	for id in ["", "runner", "runner:latest", "sha256:pending"] {
		assert_eq!(image_digest(&pod(id)?, "execution"), None, "{id}");
	}
	assert_eq!(pin(&format!("runner@{digest}")), Some(digest.as_str()));
	assert_eq!(pin("runner:latest"), None);
	Ok(())
}

#[tokio::test]
async fn the_same_work_is_joined_and_other_work_is_refused() {
	let works = Works::default();
	let key = (KIND, Uuid::nil());
	let soon = || tokio::time::Instant::now() + Duration::from_millis(20);
	let (finish, finished) = tokio::sync::oneshot::channel::<()>();
	let first = async move {
		let _ = finished.await;
		Err(refused("no"))
	};
	async fn never() -> Reply<ScriptReceipt> {
		panic!("a second script started")
	}
	assert!(matches!(
		works.join(key, "a", soon(), first).await,
		Ok(None)
	));
	assert!(matches!(
		works.join(key, "a", soon(), never()).await,
		Ok(None)
	));
	let Err(other) = works.join(key, "b", soon(), never()).await else {
		panic!("another request joined")
	};
	assert_eq!(*other.code(), ExecutionPodErrorCode::CommandConflict);
	finish.send(()).unwrap();
	let later = tokio::time::Instant::now() + Duration::from_secs(5);
	let Err(refusal) = works.join(key, "a", later, never()).await else {
		panic!("the refusal was lost")
	};
	assert_eq!(*refusal.code(), ExecutionPodErrorCode::InvalidRequest);
	// A delivered answer does not keep the ID from beginning again.
	let again = works
		.join(key, "a", later, async { Ok(running(Uuid::nil())) })
		.await;
	assert!(matches!(again, Ok(Some(_))));
}
