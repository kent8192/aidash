use super::*;
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Clone, Default)]
struct PatchDispatch {
	entered: Arc<Notify>,
	release: Arc<Notify>,
}

#[rstest::fixture]
fn patch_dispatch() -> PatchDispatch {
	PatchDispatch::default()
}

// Registry provider availability reads the Deployment profile and settings from
// the process environment. Give this test its own, so that the Registry is seeded
// with the Scratch tools and Live previews.
pub(super) async fn with_runner_profile() {
	let root = tempfile::tempdir().unwrap();
	let profile = root.path().join("profile.json");
	std::fs::write(
		&profile,
		json!({
			"admission":true, "storage":root.path().join("storage"),
			"runner":{"endpoint":"http://127.0.0.1:19999",
				"image":"stub","runtime_class":"stub","namespace":"stub"},
		})
		.to_string(),
	)
	.unwrap();
	let mut settings = common::settings_for("postgres://fixture@127.0.0.1:5432/unused");
	settings.preview.domain = Some("preview-fixture.example".into());
	std::fs::write(
		root.path().join("base.toml"),
		common::process_settings(&settings),
	)
	.unwrap();
	let thread = std::thread::current();
	let test = thread.name().expect("libtest names its test thread");
	let output = tokio::process::Command::new(std::env::current_exe().unwrap())
		.args(["--exact", test])
		.env("AIDASH_CAPABILITY_PROFILE", profile)
		// The Registry offers Live previews only with a preview domain.
		.env("REINHARDT_SETTINGS_DIR", root.path())
		.env("REINHARDT_ENV", "test")
		.env("AIDASH_SCRATCH_PATCH_TEST_CHILD", "1")
		.env("AIDASH_POLICY_WAIT_SECONDS", "10")
		.env(
			"AIDASH_COMMAND_CLEANUP_TEST_TOKEN",
			"aidash-command-cleanup-fixture",
		)
		.output()
		.await
		.unwrap();
	let stdout = String::from_utf8_lossy(&output.stdout);
	let stderr = String::from_utf8_lossy(&output.stderr);
	assert!(
		output.status.success() && stdout.contains("1 passed"),
		"{stdout}{stderr}"
	);
}

#[rstest::fixture]
fn patch_runner(patch_dispatch: PatchDispatch) -> Arc<reinhardt::ServerRouter> {
	let PatchDispatch { entered, release } = patch_dispatch;
	let receipt = std::sync::Mutex::new(None);
	let pod = ObservedPod::new("volume-1");
	let observed = pod.clone();
	Arc::new(
		reinhardt::test::stub::StubRouter::new()
			// The patch is claimed for the volume this receipt names.
			.get("/v3/task-pods/observations", move |_| {
				let observations = observed.observations();
				async move {
					Ok(reinhardt::Response::ok()
						.with_json(&observations)
						.unwrap())
				}
			})
			.post(
				"/v3/tasks/{task}/pods/ensure",
				move |request: reinhardt::Request| {
					let accepted = pod.ensure(&request.json::<Value>().unwrap());
					async move { Ok(reinhardt::Response::ok().with_json(&accepted).unwrap()) }
				},
			)
			.post(
				"/v3/tasks/{task}/files/patch",
				move |request: reinhardt::Request| {
					let input = request.json::<Value>().unwrap();
					assert_eq!(
						request.uri.path(),
						format!(
							"/v3/tasks/{}/files/patch",
							input["placement"]["task_id"].as_str().unwrap()
						)
					);
					assert_eq!(input["apply"], true);
					assert_eq!(input["claim_uid"], "volume-1");
					let claim: Uuid = serde_json::from_value(input["claim_id"].clone()).unwrap();
					// Like the helper, a claim with a receipt is answered from it.
					let first = receipt.lock().unwrap().replace(claim).is_none_or(|saved| {
						assert_eq!(saved, claim, "the retry names another claim");
						false
					});
					let (entered, release) = (entered.clone(), release.clone());
					async move {
						if first {
							entered.notify_one();
							release.notified().await;
							// The helper applied the patch and retained its receipt, but
							// the original exec lost its response.
							Ok(reinhardt::Response::new(reinhardt::StatusCode::CONFLICT)
								.with_json(
									&json!({"code":"file_helper_failed","message":"lost reply"}),
								)
								.unwrap())
						} else {
							Ok(reinhardt::Response::ok()
								.with_json(&json!({"changed":["notes.txt"]}))
								.unwrap())
						}
					}
				},
			)
			.into_server_router(),
	)
}

#[rstest::rstest]
#[tokio::test]
async fn scratch_patch_claim_survives_runner_reply_loss(
	patch_dispatch: PatchDispatch,
	#[from(patch_runner)]
	#[with(patch_dispatch.clone())]
	_runner: Arc<reinhardt::ServerRouter>,
	#[from(upstream_fixtures::provider_transport)]
	#[with(_runner.clone())]
	_transport: upstream_fixtures::UpstreamFuture,
	#[from(provider_endpoint)]
	#[with(_transport.clone())]
	_endpoint: EndpointFuture,
	#[from(capability_fixture)]
	#[with("aidash://execution-test",_endpoint.clone(),FixtureRunner::Stub(_endpoint.clone()))]
	core: CoreFuture,
	worker_control: WorkerControl,
) {
	if std::env::var_os("AIDASH_SCRATCH_PATCH_TEST_CHILD").is_none() {
		with_runner_profile().await;
		return;
	}
	let c = core.await;
	let run = admit(&c).await;
	let _worker = start_capability_worker(&c.f.store, worker_control);
	let path = format!("/api/executions/{}/patch", run.id);
	let input = json!({
		"idempotency_key":Uuid::new_v4(),
		"patch":"*** Begin Patch\n*** Add File: notes.txt\n+once\n*** End Patch",
	});
	{
		let first = c.app.post_as(&c.token, &path, input.clone());
		tokio::pin!(first);
		tokio::select! {
			result = &mut first => panic!("patch ended before dispatch: {result:?}"),
			result = tokio::time::timeout(Duration::from_secs(15), patch_dispatch.entered.notified()) => {
				result.expect("patch did not reach the Runner");
			}
		}
		let mut different = input.clone();
		different["patch"] =
			json!("*** Begin Patch\n*** Add File: notes.txt\n+different\n*** End Patch");
		let (status, conflict) = tokio::time::timeout(
			Duration::from_secs(10),
			c.app.post_as(&c.token, &path, different),
		)
		.await
		.unwrap();
		assert_eq!(status, 409, "{conflict}");
		assert_eq!(conflict["error"]["code"], "IDEMPOTENCY_CONFLICT");

		patch_dispatch.release.notify_one();
		let (status, lost) = first.as_mut().await;
		assert_eq!(status, 409, "{lost}");
		assert_eq!(lost["error"]["code"], "FILE_HELPER_FAILED");
	}
	let (status, recovered) = c.app.post_as(&c.token, &path, input.clone()).await;
	assert_eq!(status, 200, "{recovered}");
	assert_eq!(recovered["changed"], json!(["notes.txt"]));
	let (status, replayed) = c.app.post_as(&c.token, &path, input).await;
	assert_eq!(status, 200, "{replayed}");
	assert_eq!(replayed["changed"], recovered["changed"]);
	c.close().await;
}
