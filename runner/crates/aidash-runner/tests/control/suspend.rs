use super::{
	task_layers::{Rig, at, pods},
	task_pods::{accepted, refused, send},
	*,
};

fn lifecycle(operation: &str) -> Value {
	let mut case = request("pod_stop");
	case["path"] = json!(
		case["path"]
			.as_str()
			.unwrap()
			.replace("/stop", &format!("/{operation}"))
	);
	if operation == "suspend" {
		case["body"]["run_id"] = case["body"]["placement"]["pod_id"].clone();
	}
	case
}

fn folder(rig: &Rig) -> std::path::PathBuf {
	rig.root.path().join("task-pods").join(
		request("pod_ensure")["body"]["placement"]["pod_id"]
			.as_str()
			.unwrap(),
	)
}

fn stop_path(rig: &Rig) -> std::path::PathBuf {
	let dir = folder(rig);
	let journal = dir.join(format!(
		"task-{}-1",
		dir.file_name().unwrap().to_str().unwrap()
	));
	journal.join("stopped.json")
}

fn stopped(rig: &Rig) -> Value {
	serde_json::from_slice(&fs::read(stop_path(rig)).unwrap()).unwrap()
}

#[tokio::test]
async fn suspension_keeps_only_files_and_results_until_the_next_grant() {
	let rig = Rig::new().await;
	let server = &rig.server;
	let suspend = lifecycle("suspend");
	assert_eq!(
		accepted(server, &suspend).await,
		json!({"outcome":"absent","terminated":0})
	);
	let first = accepted(server, &request("pod_ensure")).await;
	let pod = first["pod"].as_str().unwrap();
	let claim = first["claim"].as_str().unwrap();
	assert_eq!(
		first["pod_uid"],
		json!(rig.cluster.pod(pod).unwrap().metadata.uid)
	);
	assert_eq!(first["node"], "test");
	assert_ne!(first["reused"], true);
	// R2-H1: A second ensure on the same already-admitted Pod within the same
	// execution generation keeps the same UID and reports `reused: true`.
	let again = accepted(server, &request("pod_ensure")).await;
	assert_eq!(again["pod_uid"], first["pod_uid"]);
	assert_eq!(again["reused"], true);
	let command = accepted(server, &request("command_submit")).await;
	assert_eq!(command["status"], "running");
	let interpreter = accepted(server, &request("python_start")).await;
	let result = accepted(server, &suspend).await;
	assert_eq!(result, json!({"outcome":"suspended","terminated":2}));
	assert_eq!(accepted(server, &suspend).await["terminated"], 0);
	assert_eq!(
		rig.cluster.pod(pod).unwrap().metadata.annotations.unwrap()["aidash.run/command-admission"],
		"0"
	);
	for scenario in [
		"command_submit",
		"file_write",
		"file_patch",
		"python_start",
		"python_cell",
		"mcp_start",
		"mcp_call",
		"browser_start",
		"browser_call",
		"preview_start",
		"script_run",
		"pod_ensure",
	] {
		refused(server, &request(scenario), "pod_suspended").await;
	}
	for id in [&command["operation_id"], &interpreter["operation_id"]] {
		let mut query = request("command_result");
		query["body"]["operation_id"] = id.clone();
		let result = accepted(server, &query).await;
		assert_eq!(result["status"], "interrupted");
		assert_eq!(result["outcome"], "unknown");
		assert_eq!(result["stop_reason"], "lease_ended");
	}
	assert_eq!(accepted(server, &request("file_read")).await["size"], 2);
	assert_eq!(
		accepted(server, &request("file_manifest")).await["files"][0]["path"],
		"a"
	);
	let mut usage = request("file_manifest");
	usage["path"] = json!(
		usage["path"]
			.as_str()
			.unwrap()
			.replace("/manifest", "/usage")
	);
	assert_eq!(accepted(server, &usage).await["bytes"], 2048);
	let checkpoint = rig.checkpoint("layer_checkpoint_final", claim);
	let answer = server
		.fetch(
			checkpoint["path"].as_str().unwrap(),
			Some(&checkpoint["body"]),
		)
		.await;
	assert_eq!(answer.status, 200);
	assert!(answer.complete && !answer.body.is_empty());
	assert_eq!(accepted(server, &request("file_read")).await["size"], 2);
	let mut next = at(request("pod_ensure"), 1, 2);
	next["body"]["lease_expires_at"] =
		json!(next["body"]["lease_expires_at"].as_i64().unwrap() - 10);
	let receipt = accepted(server, &next).await;
	assert_eq!(
		fs::read_to_string(folder(&rig).join("lease-1.json")).unwrap(),
		next["body"]["lease_expires_at"].to_string()
	);
	assert_eq!(receipt["pod_uid"], first["pod_uid"]);
	assert_eq!(receipt["claim_uid"], first["claim_uid"]);
	assert_eq!(receipt["reused"], true);
	assert_eq!(receipt["node"], "test");
	assert_eq!(accepted(server, &next).await, receipt);
	let meta = rig.cluster.pod(pod).unwrap().metadata;
	assert_eq!(meta.labels.unwrap()["aidash.run/task-generation"], "2");
	let annotations = meta.annotations.unwrap();
	assert_eq!(annotations["aidash.run/command-admission"], "1");
	assert_eq!(
		serde_json::from_str::<Value>(&annotations["aidash.run/task-placement"]).unwrap(),
		next["body"]["placement"]
	);
	refused(server, &request("pod_ensure"), "stale_generation").await;
	refused(server, &suspend, "stale_generation").await;
	refused(server, &lifecycle("renew"), "stale_generation").await;
	refused(server, &lifecycle("stop"), "stale_generation").await;
	let fresh = accepted(server, &at(request("python_start"), 1, 2)).await;
	assert_ne!(fresh["operation_id"], interpreter["operation_id"]);
	let mut submit = at(request("command_submit"), 1, 2);
	submit["body"]["operation_id"] = json!(Uuid::new_v4());
	assert_eq!(accepted(server, &submit).await["status"], "running");
}

#[tokio::test]
async fn a_crashed_worker_and_lost_placement_patch_do_not_reset_the_volume() {
	let rig = Rig::new().await;
	let first = accepted(&rig.server, &request("pod_ensure")).await;
	let next = at(request("pod_ensure"), 1, 4);
	let mut wrong = next.clone();
	wrong["body"]["placement"]["base_manifest"] = json!("a".repeat(64));
	refused(&rig.server, &wrong, "stale_generation").await;
	rig.cluster.fail_binding_patch.store(true, Ordering::SeqCst);
	assert_unavailable(&rig, &next).await;
	refused(&rig.server, &request("command_submit"), "pod_suspended").await;
	let receipt = accepted(&rig.server, &next).await;
	assert_eq!(receipt["pod_uid"], first["pod_uid"]);
	assert_eq!(receipt["reused"], true);
	let commands = rig.cluster.commands.lock().unwrap();
	let ops: Vec<_> = commands
		.iter()
		.filter_map(|cmd| cmd.get(1).map(String::as_str))
		.filter(|op| matches!(*op, "terminate-all" | "claim-task" | "rebind-task"))
		.collect();
	assert_eq!(
		ops,
		["claim-task", "terminate-all", "rebind-task", "rebind-task"]
	);
}

#[tokio::test]
async fn only_confirmed_termination_permits_reuse() {
	for broken in [
		b"not json".to_vec(),
		br#"{"confirmed":true}"#.to_vec(),
		br#"{"confirmed":false,"terminated":3}"#.to_vec(),
	] {
		let rig = Rig::new().await;
		let (name, _) = rig.running().await;
		*rig.cluster.termination.lock().unwrap() = Some(broken);
		let result = accepted(&rig.server, &lifecycle("suspend")).await;
		assert_eq!(result["outcome"], "discarded");
		assert_eq!(result["reason"], "termination_unconfirmed");
		assert!(rig.cluster.pod(&name).is_none());
		assert_eq!(stopped(&rig)["reason"], "termination_unconfirmed");
		assert_eq!(
			accepted(&rig.server, &lifecycle("suspend")).await["outcome"],
			"discarded"
		);
		for call in [
			request("pod_ensure"),
			at(request("pod_ensure"), 1, 2),
			lifecycle("renew"),
		] {
			refused(&rig.server, &call, "pod_discarded").await;
		}
	}
}

#[tokio::test]
async fn renew_only_extends_the_active_placement_and_watchdog_revokes_it() {
	let rig = Rig::new().await;
	let mut renew = lifecycle("renew");
	refused(&rig.server, &renew, "pod_unavailable").await;
	let mut ensure = request("pod_ensure");
	ensure["body"]["lease_expires_at"] =
		json!(renew["body"]["lease_expires_at"].as_i64().unwrap() - 15);
	let receipt = accepted(&rig.server, &ensure).await;
	let path = folder(&rig).join("lease-1.json");
	assert_eq!(
		fs::read_to_string(&path).unwrap(),
		ensure["body"]["lease_expires_at"].to_string()
	);
	assert_eq!(
		accepted(&rig.server, &renew).await["lease_expires_at"],
		renew["body"]["lease_expires_at"]
	);
	assert_eq!(
		fs::read_to_string(&path).unwrap(),
		renew["body"]["lease_expires_at"].to_string()
	);
	refused(&rig.server, &at(renew.clone(), 1, 2), "stale_generation").await;
	renew["body"]["lease_expires_at"] = json!(1);
	refused(&rig.server, &renew, "stale_generation").await;
	fs::write(&path, "1").unwrap();
	rig.server.monitor();
	let pod = receipt["pod"].as_str().unwrap();
	timeout(Duration::from_secs(7), async {
		while rig.cluster.pod(pod).unwrap().metadata.annotations.unwrap()["aidash.run/command-admission"]
			!= "0"
		{
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.unwrap();
	refused(&rig.server, &lifecycle("renew"), "pod_suspended").await;
	refused(&rig.server, &request("command_submit"), "pod_suspended").await;
	assert_eq!(
		accepted(&rig.server, &request("file_read")).await["size"],
		2
	);
	assert_eq!(fs::read_to_string(&path).unwrap(), "1");
}

#[tokio::test]
async fn runtime_requirements_precede_creation_and_control_memory_is_checked() {
	let rig = Rig::new().await;
	for (field, value, code) in [
		("runtime", json!("micro_vm"), "runtime_unavailable"),
		(
			"accelerators",
			json!([{"resource":"example.org/gpu","count":1}]),
			"accelerator_unavailable",
		),
	] {
		let mut case = request("pod_ensure");
		case["body"][field] = value;
		refused(&rig.server, &case, code).await;
	}
	assert!(pods(&rig.cluster, "aidash.run/task-layer").await.is_empty());
	rig.cluster.control_readable.store(true, Ordering::SeqCst);
	refused(&rig.server, &request("pod_ensure"), "admission_failed").await;
}

#[tokio::test]
async fn a_tenant_pod_leaves_one_receipt_and_no_finalizer_after_stop() {
	let rig = Rig::new().await;
	let mut ensure = request("pod_ensure");
	ensure["body"]["tenant_id"] = json!("test-tenant");
	let pod = accepted(&rig.server, &ensure).await;
	accepted(&rig.server, &at(ensure, 1, 2)).await;
	let mut stop = at(lifecycle("stop"), 1, 2);
	stop["body"]["reason"] = json!("paused");
	accepted(&rig.server, &stop).await;
	assert_eq!(stopped(&rig)["reason"], "paused");
	assert!(rig.cluster.pod(pod["pod"].as_str().unwrap()).is_none());
	assert!(rig.cluster.claim(pod["claim"].as_str().unwrap()).is_none());
	let page = rig.server.call("/v1/allocations/receipts", None).await;
	assert_eq!(page["receipts"].as_array().unwrap().len(), 1);
	assert_eq!(page["receipts"][0]["tenant"], "test-tenant");
	assert_eq!(page["receipts"][0]["allocation_id"], pod["pod_uid"]);
}

#[tokio::test]
async fn rebind_discards_survivors_and_requires_another_pod_generation() {
	let rig = Rig::new().await;
	let (pod, claim) = rig.running().await;
	*rig.cluster.termination.lock().unwrap() =
		Some(br#"{"confirmed":false,"terminated":1}"#.to_vec());
	refused(
		&rig.server,
		&at(request("pod_ensure"), 1, 2),
		"pod_discarded",
	)
	.await;
	assert!(rig.cluster.pod(&pod).is_none());
	assert!(rig.cluster.claim(&claim).is_none());
	let next = accepted(&rig.server, &at(request("pod_ensure"), 2, 2)).await;
	assert_ne!(next["pod"], pod);
	assert_ne!(next["reused"], true);
}

#[tokio::test]
async fn delete_and_retire_preserve_the_reason_while_suspended() {
	for scenario in ["pod_delete", "pod_retire"] {
		let rig = Rig::new().await;
		rig.running().await;
		accepted(&rig.server, &lifecycle("suspend")).await;
		let mut call = request(scenario);
		call["body"]["reason"] = json!("idle_expired");
		accepted(&rig.server, &call).await;
		assert_eq!(stopped(&rig)["reason"], "idle_expired");
	}
}

#[tokio::test]
async fn rebind_after_a_failed_guest_probe_remains_closed_until_reverified() {
	let rig = Rig::new().await;
	let (pod, _) = rig.running().await;
	let next = at(request("pod_ensure"), 1, 2);
	rig.cluster.control_readable.store(true, Ordering::SeqCst);
	refused(&rig.server, &next, "admission_failed").await;
	assert_eq!(
		rig.cluster.pod(&pod).unwrap().metadata.annotations.unwrap()["aidash.run/command-admission"],
		"0"
	);
	refused(
		&rig.server,
		&at(request("file_write"), 1, 2),
		"pod_suspended",
	)
	.await;
	rig.cluster.control_readable.store(false, Ordering::SeqCst);
	assert_eq!(accepted(&rig.server, &next).await["reused"], true);
	assert_eq!(
		accepted(&rig.server, &at(request("file_write"), 1, 2)).await["size"],
		2
	);
}

async fn assert_unavailable(rig: &Rig, call: &Value) {
	let (status, body) = send(&rig.server, call).await;
	assert_eq!(status, 503, "{body}");
	assert_eq!(body["code"], "pod_unavailable");
}

#[tokio::test]
async fn ensure_distinguishes_pod_loss_from_a_temporary_read_failure() {
	for loss in ["oom", "failed", "succeeded", "missing"] {
		let rig = Rig::new().await;
		let (pod, _) = rig.running().await;
		let ensure = request("pod_ensure");
		*rig.cluster.fail_read.lock().unwrap() = Some("get");
		for call in [&ensure, &lifecycle("suspend")] {
			assert_unavailable(&rig, call).await;
		}
		*rig.cluster.fail_read.lock().unwrap() = None;
		assert_eq!(accepted(&rig.server, &ensure).await["pod"], pod);
		match loss {
			"oom" => rig.cluster.exhaust_memory(&pod),
			"failed" => rig.cluster.finish_task(&pod, "Failed"),
			"succeeded" => rig.cluster.finish_task(&pod, "Succeeded"),
			_ => rig.cluster.evict(&pod),
		}
		for generation in [1, 2] {
			refused(
				&rig.server,
				&at(ensure.clone(), 1, generation),
				"pod_discarded",
			)
			.await;
		}
	}
}

async fn terminal_task(rig: &Rig, phase: &str) -> Value {
	let mut ensure = request("pod_ensure");
	ensure["body"]["tenant_id"] = json!("test-tenant");
	let receipt = accepted(&rig.server, &ensure).await;
	let name = receipt["pod"].as_str().unwrap();
	assert!(
		rig.cluster
			.pod(name)
			.unwrap()
			.metadata
			.finalizers
			.unwrap()
			.contains(&"aidash.dev/allocation-receipt".into())
	);
	rig.cluster.finish_task(name, phase);
	receipt
}

async fn assert_released(rig: &Rig, pod: &Value) {
	assert!(rig.cluster.pod(pod["pod"].as_str().unwrap()).is_none());
	assert!(rig.cluster.claim(pod["claim"].as_str().unwrap()).is_none());
	let page = rig.server.call("/v1/allocations/receipts", None).await;
	assert_eq!(page["receipts"].as_array().unwrap().len(), 1);
	assert_eq!(page["receipts"][0]["allocation_id"], pod["pod_uid"]);
	assert_eq!(stopped(rig)["reason"], "pod_lost");
	refused(&rig.server, &request("pod_ensure"), "pod_discarded").await;
}

#[tokio::test]
async fn suspend_discards_a_terminal_pod_only_after_receipt_and_deletion() {
	for phase in ["Failed", "Succeeded"] {
		let rig = Rig::new().await;
		let pod = terminal_task(&rig, phase).await;
		let answer = accepted(&rig.server, &lifecycle("suspend")).await;
		assert_eq!(answer["outcome"], "discarded");
		assert_eq!(answer["reason"], "pod_lost");
		assert_released(&rig, &pod).await;
	}
}

#[tokio::test]
async fn monitor_reclaims_spontaneous_exits_without_a_stop_request() {
	for phase in ["Failed", "Succeeded"] {
		let rig = Rig::new().await;
		let pod = terminal_task(&rig, phase).await;
		rig.server.monitor();
		timeout(Duration::from_secs(4), async {
			while rig.cluster.pod(pod["pod"].as_str().unwrap()).is_some()
				|| !stop_path(&rig).is_file()
			{
				tokio::time::sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("monitor did not settle the Pod");
		assert_released(&rig, &pod).await;
	}
}

#[tokio::test]
async fn suspend_keeps_the_finalizer_until_the_receipt_can_be_saved() {
	let rig = Rig::new().await;
	let pod = terminal_task(&rig, "Succeeded").await;
	let name = pod["pod"].as_str().unwrap();
	rig.cluster.finish_time(name, None);
	let suspend = lifecycle("suspend");
	assert_unavailable(&rig, &suspend).await;
	let held = rig.cluster.pod(name).unwrap();
	assert!(
		held.metadata
			.finalizers
			.unwrap()
			.contains(&"aidash.dev/allocation-receipt".into())
	);
	assert!(!stop_path(&rig).is_file());
	let page = rig.server.call("/v1/allocations/receipts", None).await;
	assert_eq!(page["receipts"], json!([]));
	rig.cluster.finish_time(name, Some("2026-12-01T00:00:07Z"));
	assert_eq!(
		accepted(&rig.server, &suspend).await["outcome"],
		"discarded"
	);
	assert_released(&rig, &pod).await;
}

#[tokio::test]
async fn suspend_retries_an_incomplete_finalizer_release() {
	let rig = Rig::new().await;
	let pod = terminal_task(&rig, "Failed").await;
	rig.cluster
		.fail_finalizer_patch
		.store(true, Ordering::SeqCst);
	let suspend = lifecycle("suspend");
	assert_unavailable(&rig, &suspend).await;
	assert!(rig.cluster.pod(pod["pod"].as_str().unwrap()).is_some());
	assert!(!stop_path(&rig).is_file());
	let page = rig.server.call("/v1/allocations/receipts", None).await;
	assert_eq!(page["receipts"][0]["allocation_id"], pod["pod_uid"]);
	rig.cluster
		.fail_finalizer_patch
		.store(false, Ordering::SeqCst);
	assert_eq!(
		accepted(&rig.server, &suspend).await["outcome"],
		"discarded"
	);
	assert_released(&rig, &pod).await;
}

#[tokio::test]
async fn admission_requires_the_entire_package_probe() {
	let rig = Rig::new().await;
	for field in ["installed", "user_created", "user_switch"] {
		let mut report = json!({"installed":true, "user_created":true, "user_switch":true});
		report[field] = json!(false);
		*rig.cluster.package_report.lock().unwrap() = Some(report);
		refused(&rig.server, &request("pod_ensure"), "admission_failed").await;
	}
	*rig.cluster.package_report.lock().unwrap() = None;
	accepted(&rig.server, &request("pod_ensure")).await;

	// An admission saved before the Runner restarted is not package evidence.
	rig.server.shutdown().await;
	let server = Server::start(&rig.cluster, rig.root.path()).await;
	*rig.cluster.package_report.lock().unwrap() =
		Some(json!({"installed":true,"user_switch":true}));
	refused(&server, &request("pod_ensure"), "admission_failed").await;
	*rig.cluster.package_report.lock().unwrap() = None;
	accepted(&server, &request("pod_ensure")).await;
}

#[tokio::test]
async fn a_vanished_tenant_pod_still_needs_stop_proof_and_billing_reconciliation() {
	let rig = Rig::new().await;
	let mut ensure = request("pod_ensure");
	ensure["body"]["tenant_id"] = json!("test-tenant");
	let pod = accepted(&rig.server, &ensure).await;
	let uid = pod["pod_uid"].as_str().unwrap();
	rig.cluster.evict(pod["pod"].as_str().unwrap());
	let suspend = lifecycle("suspend");
	rig.cluster.lose_guard.store(true, Ordering::SeqCst);
	assert_unavailable(&rig, &suspend).await;
	rig.cluster.lose_guard.store(false, Ordering::SeqCst);
	assert_eq!(accepted(&rig.server, &suspend).await["outcome"], "absent");
	let allocation = rig
		.root
		.path()
		.join("allocations")
		.join(format!("{uid}.json"));
	let state: Value = serde_json::from_slice(&fs::read(&allocation).unwrap()).unwrap();
	for field in [
		"cleanup_ready",
		"writer_stopped",
		"released",
		"evidence_lost",
	] {
		assert_eq!(state[field], true, "{field}");
	}
	let page = rig.server.call("/v1/allocations/receipts", None).await;
	assert_eq!(page["pending_evidence"], 1);
	assert_eq!(page["receipts"], json!([]));

	// A Runner that wrote the stop before reconciling the allocation may
	// leave a stale record across an upgrade.
	let mut before = state;
	before["released"] = json!(false);
	before["cleanup_ready"] = json!(false);
	fs::write(&allocation, before.to_string()).unwrap();
	assert_eq!(accepted(&rig.server, &suspend).await["outcome"], "absent");
	let after: Value = serde_json::from_slice(&fs::read(allocation).unwrap()).unwrap();
	assert_eq!(after["released"], true);
	assert_eq!(after["cleanup_ready"], true);
}

#[tokio::test]
async fn a_cached_admission_cannot_issue_a_receipt_without_uid_and_node() {
	let rig = Rig::new().await;
	let ensure = request("pod_ensure");
	let pod = accepted(&rig.server, &ensure).await;
	for missing in [None, Some(String::new())] {
		for (uid, node) in [
			(missing.clone(), Some("test".into())),
			(Some(pod["pod_uid"].as_str().unwrap().into()), missing),
		] {
			rig.cluster
				.set_identity(pod["pod"].as_str().unwrap(), uid, node);
			assert_unavailable(&rig, &ensure).await;
		}
	}
}

#[tokio::test]
async fn restarting_runner_with_a_live_execution_pod_keeps_admission_open() {
	let rig = Rig::new().await;
	let ensure = request("pod_ensure");
	let pod = accepted(&rig.server, &ensure).await;
	let uid = pod["pod_uid"].as_str().unwrap().to_owned();
	assert!(
		rig.root
			.path()
			.join("allocations")
			.join(format!("{uid}.json"))
			.is_file(),
		"billed Execution Pod must register an allocation record"
	);

	rig.server.shutdown().await;
	let restarted = Server::start(&rig.cluster, rig.root.path()).await;
	assert_eq!(restarted.call("/v3/health", None).await["verified"], true);
	let again = accepted(&restarted, &ensure).await;
	assert_eq!(again["pod_uid"], uid);
	restarted.shutdown().await;
}

#[tokio::test]
async fn claiming_a_warm_pod_records_tenant_allocation_and_refuses_another_tenant() {
	let rig = Rig::new().await;
	let warm = request("warm_pod_ensure");
	accepted(&rig.server, &warm).await;

	let mut claim = request("pod_ensure");
	claim["body"]["placement"]["pod_id"] = warm["body"]["pod_id"].clone();
	claim["body"]["placement"]["layer_id"] = warm["body"]["pod_id"].clone();
	let claimed = accepted(&rig.server, &claim).await;
	let uid = claimed["pod_uid"].as_str().unwrap();
	let alloc = rig
		.root
		.path()
		.join("allocations")
		.join(format!("{uid}.json"));
	let record: Value = serde_json::from_slice(&fs::read(&alloc).unwrap()).unwrap();
	assert_eq!(record["tenant"], claim["body"]["tenant_id"]);

	let mut foreign = claim;
	foreign["body"]["tenant_id"] = json!("00000000-0000-0000-0000-000000000099");
	refused(&rig.server, &foreign, "settings_mismatch").await;
}

#[tokio::test]
async fn a_rebind_crash_before_kube_patch_recovers_for_a_later_generation() {
	let rig = Rig::new().await;
	let first = accepted(&rig.server, &request("pod_ensure")).await;

	// G1 -> G2 updates helper BINDING, then fails before Kubernetes placement patch.
	let gen2 = at(request("pod_ensure"), 1, 2);
	rig.cluster.fail_binding_patch.store(true, Ordering::SeqCst);
	assert_unavailable(&rig, &gen2).await;

	// G3 takes over while Kubernetes still holds G1 and the helper holds G2 (H2-4).
	let gen3 = at(request("pod_ensure"), 1, 3);
	let receipt = accepted(&rig.server, &gen3).await;
	assert_eq!(receipt["pod_uid"], first["pod_uid"]);
	assert_eq!(receipt["reused"], true);

	let mut submit = at(request("command_submit"), 1, 3);
	submit["body"]["operation_id"] = json!(Uuid::new_v4());
	assert_eq!(accepted(&rig.server, &submit).await["status"], "running");
}

#[tokio::test]
async fn settled_script_and_preview_stop_succeed_after_suspend_and_rebind() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server =
		Server::start_with(&cluster, root.path(), json!({"script_answer_seconds": 1})).await;
	accepted(&server, &request("pod_ensure")).await;

	// Start a preview and a script in G1.
	let preview = request("preview_start");
	accepted(&server, &preview).await;
	let script = request("script_run");
	let op = script["body"]["operation_id"].as_str().unwrap().to_owned();
	accepted(&server, &script).await;
	cluster.finish(&op);

	// Suspend G1 and rebind the Pod to G2.
	assert_eq!(
		accepted(&server, &lifecycle("suspend")).await["outcome"],
		"suspended"
	);

	// Settled preview_stop and script_stop for G1 both succeed after suspension (M2-2, M2-4).
	let stopped_preview = accepted(&server, &request("preview_stop")).await;
	assert_eq!(stopped_preview["status"], "stopped");
	let script_receipt = accepted(&server, &request("script_stop")).await;
	assert_eq!(script_receipt["operation_id"], op);
	assert_ne!(script_receipt["status"], "running");

	// Even after G2 rebinds the Pod, G1's settled script receipt remains readable.
	accepted(&server, &at(request("pod_ensure"), 1, 2)).await;
	let after_rebind = accepted(&server, &request("script_stop")).await;
	assert_eq!(after_rebind["operation_id"], op);
	assert_ne!(after_rebind["status"], "running");

	// While an interrupted preview or script lacks `pod_stop_confirmed` (mid-suspend
	// crash before `terminate-all` or `stop_pod` confirmed), neither `preview_stop`
	// nor `script_stop` may confirm termination early (M2-2, M3-2, H3-3).
	let ensure_req = request("pod_ensure");
	let pod_id = ensure_req["body"]["placement"]["pod_id"].as_str().unwrap();
	let preview_op = preview["body"]["operation_id"].as_str().unwrap();
	let preview_path = root.path().join(format!(
		"task-pods/{pod_id}/task-{pod_id}-1/execution-v2/{preview_op}.json"
	));
	let mut preview_rec: Value = serde_json::from_slice(&fs::read(&preview_path).unwrap()).unwrap();
	assert_eq!(preview_rec["pod_stop_confirmed"], true);
	preview_rec["pod_stop_confirmed"] = json!(false);
	fs::write(&preview_path, preview_rec.to_string()).unwrap();
	let (status, refusal) = send(&server, &request("preview_stop")).await;
	assert_eq!(status, 503, "{refusal}");
	assert_eq!(refusal["code"], "pod_unavailable", "{refusal}");

	// Also mark a script as suspend-interrupted without `pod_stop_confirmed`:
	// `scripts/stop` must refuse instead of reporting `termination_confirmed: true`.
	let script_path = root.path().join(format!(
		"task-pods/{pod_id}/task-{pod_id}-1/execution-v2/{op}.json"
	));
	let mut script_rec: Value = serde_json::from_slice(&fs::read(&script_path).unwrap()).unwrap();
	script_rec["status"] = json!("interrupted");
	script_rec["stop_reason"] = json!("lease_ended");
	script_rec["pod_stop_confirmed"] = json!(false);
	fs::write(&script_path, script_rec.to_string()).unwrap();
	let (script_status, script_refusal) = send(&server, &request("script_stop")).await;
	assert_eq!(script_status, 503, "{script_refusal}");
	assert_eq!(
		script_refusal["code"], "pod_unavailable",
		"{script_refusal}"
	);

	// H4-1: Even when the parent script is `completed`, an unconfirmed `interrupted`
	// `left_running` child record MUST block `termination_confirmed: true` until confirmed.
	let left_id = format!("{op}.left");
	let left_path = root.path().join(format!(
		"task-pods/{pod_id}/task-{pod_id}-1/execution-v2/{left_id}.json"
	));
	let mut left_rec = script_rec.clone();
	left_rec["operation_id"] = json!(left_id);
	left_rec["status"] = json!("interrupted");
	left_rec["stop_reason"] = json!("lease_ended");
	left_rec["pod_stop_confirmed"] = json!(false);
	fs::write(&left_path, left_rec.to_string()).unwrap();
	script_rec["status"] = json!("completed");
	script_rec["pod_stop_confirmed"] = json!(true);
	script_rec["left_running"] = json!(left_id);
	fs::write(&script_path, script_rec.to_string()).unwrap();
	let (left_status, left_refusal) = send(&server, &request("script_stop")).await;
	assert_eq!(left_status, 503, "{left_refusal}");
	assert_eq!(left_refusal["code"], "pod_unavailable", "{left_refusal}");

	left_rec["pod_stop_confirmed"] = json!(true);
	fs::write(&left_path, left_rec.to_string()).unwrap();
	let confirmed_with_left = accepted(&server, &request("script_stop")).await;
	assert_eq!(confirmed_with_left["operation_id"], op);
	assert_eq!(confirmed_with_left["termination_confirmed"], true);
	server.shutdown().await;
}

#[tokio::test]
async fn newer_generation_can_suspend_unrebound_older_binding_but_stale_generation_cannot() {
	let rig = Rig::new().await;
	accepted(&rig.server, &request("pod_ensure")).await;
	let command = accepted(&rig.server, &request("command_submit")).await;
	assert_eq!(command["status"], "running");

	// G2 suspends G1's Pod directly (e.g. G2 crashed mid-rebind before Kube patch, H3-1).
	let suspend_g2 = at(lifecycle("suspend"), 1, 2);
	let result = accepted(&rig.server, &suspend_g2).await;
	assert_eq!(result["outcome"], "suspended");
	assert_eq!(result["terminated"], 1);

	// Rebind to G2, then verify stale G1 STILL cannot suspend G2.
	accepted(&rig.server, &at(request("pod_ensure"), 1, 2)).await;
	refused(&rig.server, &lifecycle("suspend"), "stale_generation").await;
}

#[tokio::test]
async fn suspend_preserves_persisted_oom_reason_after_monitor_removes_pod() {
	let rig = Rig::new().await;
	let pod = accepted(&rig.server, &request("pod_ensure")).await;
	let name = pod["pod"].as_str().unwrap();
	rig.cluster.exhaust_memory(name);
	// Monitor stops and deletes the OOM Pod before Worker calls `pods/suspend`.
	rig.server.monitor();
	timeout(Duration::from_secs(5), async {
		while rig.cluster.pod(name).is_some() {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("monitor must remove the OOM Pod");
	let reply = accepted(&rig.server, &lifecycle("suspend")).await;
	assert_eq!(reply["outcome"], "absent");
	assert_eq!(reply["reason"], "pod_oom");
}
