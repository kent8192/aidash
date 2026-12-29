//! End-to-end capability-runtime checks for server-owned Task Layer state
//! machines and the stateless Runner (#1731, R4-Q4).
use super::task_layer_room_tests::{end_task, shell, space_capacity};
use super::*;
use aidash_application::ports::blob_store::BlobStore;
use aidash_application::ports::capabilities::runner::RunnerTransport as _;
use aidash_domain::capabilities::Digest;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::native::{Pool, query_as};
use reinhardt::query::{Alias, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt as _;

const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
const LIFECYCLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);
const RUNNER_HEALTH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

const FORBIDDEN_JOURNAL_ENTRIES: &[&str] = &[
	"placement.json",
	"incarnation",
	"claim.json",
	"storage.json",
	"execution-v2-spaces",
	"waiting-release",
];

#[derive(Debug)]
struct LayerRow {
	id: Uuid,
	state: String,
	outcome: Option<String>,
	has_volume: bool,
	claim_uid: Option<String>,
}

#[derive(Debug)]
struct CheckpointRow {
	kind: String,
	state: String,
	digest: Option<String>,
}

struct ClusterProfile {
	profile_dir: PathBuf,
	runner: aidash_server::capabilities::RunnerProfile,
}

fn load_cluster_profile() -> ClusterProfile {
	let profile_path = PathBuf::from(
		std::env::var("AIDASH_CAPABILITY_PROFILE").expect("AIDASH_CAPABILITY_PROFILE must be set"),
	);
	let profile_dir = profile_path
		.parent()
		.expect("AIDASH_CAPABILITY_PROFILE must have a parent directory")
		.to_path_buf();
	let runtime = Runtime::from_env().expect("load Runtime from AIDASH_CAPABILITY_PROFILE");
	let runner = runtime
		.0
		.runner
		.clone()
		.expect("capability profile must configure runner");
	ClusterProfile {
		profile_dir,
		runner,
	}
}

fn server_blob_store(c: &CoreFixture) -> Arc<dyn BlobStore> {
	use aidash_integrations::blob_store::{LocalBlobStore, ObjectBlobStore};
	use aidash_server::capabilities::serializers::core::BlobStorage;
	match &c.f.store.capabilities.0.blob_storage {
		BlobStorage::Local => {
			Arc::new(LocalBlobStore::new(&c.f.store.capabilities.0.storage).unwrap())
		}
		BlobStorage::S3 { bucket } => Arc::new(ObjectBlobStore::s3(bucket).unwrap()),
		BlobStorage::Gcs { bucket } => Arc::new(ObjectBlobStore::gcs(bucket).unwrap()),
	}
}

fn kubectl_command(runner: &aidash_server::capabilities::RunnerProfile) -> std::process::Command {
	let kubectl = runner
		.kubectl
		.as_deref()
		.unwrap_or_else(|| Path::new("kubectl"));
	let kubeconfig = runner
		.kubeconfig
		.as_ref()
		.expect("runner.kubeconfig must be set");
	let mut command = std::process::Command::new(kubectl);
	command
		.arg("--kubeconfig")
		.arg(kubeconfig)
		.arg("--namespace")
		.arg(&runner.namespace);
	command
}

fn cluster_layer_pvcs(
	runner: &aidash_server::capabilities::RunnerProfile,
	layer_id: Uuid,
) -> Vec<Value> {
	let output = kubectl_command(runner)
		.args([
			"get",
			"pvc",
			"-l",
			&format!("aidash.run/task-layer={layer_id}"),
			"-o",
			"json",
		])
		.output()
		.expect("run runner.kubectl to list Task Layer PVCs");
	assert!(
		output.status.success(),
		"kubectl get pvc -l aidash.run/task-layer={layer_id} failed: {}",
		String::from_utf8_lossy(&output.stderr)
	);
	let listing: Value =
		serde_json::from_slice(&output.stdout).expect("parse kubectl pvc list JSON");
	listing["items"]
		.as_array()
		.expect("kubectl pvc list must have items")
		.clone()
}

fn cluster_pvc_by_name(
	runner: &aidash_server::capabilities::RunnerProfile,
	claim_name: &str,
) -> Option<Value> {
	let output = kubectl_command(runner)
		.args(["get", "pvc", claim_name, "--ignore-not-found", "-o", "json"])
		.output()
		.expect("run runner.kubectl to inspect PVC by name");
	assert!(
		output.status.success(),
		"kubectl get pvc {claim_name} failed: {}",
		String::from_utf8_lossy(&output.stderr)
	);
	let text = String::from_utf8_lossy(&output.stdout);
	if text.trim().is_empty() {
		None
	} else {
		Some(serde_json::from_slice(&output.stdout).expect("parse kubectl single pvc JSON"))
	}
}

async fn fetch_layer(pool: &Pool, task_id: Uuid) -> LayerRow {
	find_layer(pool, task_id)
		.await
		.expect("expected a Task Layer")
}

async fn find_layer(pool: &Pool, task_id: Uuid) -> Option<LayerRow> {
	let (id, state, outcome, has_volume, claim_uid): (
		Uuid,
		String,
		Option<String>,
		bool,
		Option<String>,
	) = query_as(
		&Query::select()
			.columns(["id", "state", "outcome", "has_volume", "claim_uid"])
			.from("execution_task_layers")
			.and_where(Expr::col("task_id").eq(Expr::value(task_id)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["id", "state", "outcome", "has_volume", "claim_uid"])
	.fetch_optional(pool.in_scope(&TEST_FIXTURE))
	.await
	.expect("query execution_task_layers")?;
	Some(LayerRow {
		id,
		state,
		outcome,
		has_volume,
		claim_uid,
	})
}

pub(super) async fn verify_no_layer(c: &CoreFixture, task_id: Uuid) {
	let layer = find_layer(&c.f.store.pool, task_id).await;
	assert!(layer.is_none(), "CSI refusal created a Layer: {layer:?}");
}

pub(super) async fn verify_stowed(c: &CoreFixture, task_id: Uuid) {
	let cluster = load_cluster_profile();
	let deadline = tokio::time::Instant::now() + LIFECYCLE_TIMEOUT;
	loop {
		let layer = fetch_layer(&c.f.store.pool, task_id).await;
		if layer.state == "stowed"
			&& !layer.has_volume
			&& layer.claim_uid.is_none()
			&& cluster_layer_pvcs(&cluster.runner, layer.id).is_empty()
		{
			return;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"Pending volume never returned its reservation: {layer:?}"
		);
		tokio::time::sleep(POLL_INTERVAL).await;
	}
}

async fn fetch_checkpoints(pool: &Pool, layer_id: Uuid) -> Vec<CheckpointRow> {
	let rows: Vec<(String, String, Option<String>)> = query_as(
		&Query::select()
			.columns(["kind", "state", "digest"])
			.from("execution_layer_checkpoints")
			.and_where(Expr::col("layer_id").eq(Expr::value(layer_id)))
			.order_by("position", Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["kind", "state", "digest"])
	.fetch_all(pool.in_scope(&TEST_FIXTURE))
	.await
	.expect("query execution_layer_checkpoints");
	rows.into_iter()
		.map(|(kind, state, digest)| CheckpointRow {
			kind,
			state,
			digest,
		})
		.collect()
}

async fn wait_active_layer_with_claim(pool: &Pool, task_id: Uuid) -> LayerRow {
	let deadline = tokio::time::Instant::now() + LIFECYCLE_TIMEOUT;
	loop {
		let layer = fetch_layer(pool, task_id).await;
		eprintln!(
			"active layer check: id={} state={} has_volume={} claim_uid={:?}",
			layer.id, layer.state, layer.has_volume, layer.claim_uid
		);
		if layer.has_volume && layer.claim_uid.is_some() {
			return layer;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"Task Layer did not record its claim_uid in time: {layer:?}"
		);
		tokio::time::sleep(POLL_INTERVAL).await;
	}
}

async fn wait_layer_released(pool: &Pool, task_id: Uuid) -> (LayerRow, Vec<CheckpointRow>) {
	let deadline = tokio::time::Instant::now() + LIFECYCLE_TIMEOUT;
	loop {
		let layer = fetch_layer(pool, task_id).await;
		let checkpoints = fetch_checkpoints(pool, layer.id).await;
		let summary: Vec<String> = checkpoints
			.iter()
			.map(|cp| {
				format!(
					"{}:{}:{}",
					cp.kind,
					cp.state,
					cp.digest.as_deref().unwrap_or("-")
				)
			})
			.collect();
		eprintln!(
			"layer release poll: id={} state={} outcome={:?} has_volume={} claim_uid={:?} checkpoints=[{}]",
			layer.id,
			layer.state,
			layer.outcome,
			layer.has_volume,
			layer.claim_uid,
			summary.join(", ")
		);
		if layer.state == "released" {
			return (layer, checkpoints);
		}
		if tokio::time::Instant::now() >= deadline {
			let pods: Vec<(i64, String, Option<String>)> = query_as(
				&Query::select()
					.columns(["generation", "state", "uid"])
					.from("execution_task_pods")
					.and_where(Expr::col("task_id").eq(Expr::value(task_id)))
					.to_string(PostgresQueryBuilder),
			)
			.columns(&["generation", "state", "uid"])
			.fetch_all(pool.in_scope(&TEST_FIXTURE))
			.await
			.unwrap();
			let task: (String,) = query_as(
				&Query::select()
					.expr_as(
						Expr::col("status").cast_as(Alias::new("text")),
						Alias::new("status"),
					)
					.from("tasks")
					.and_where(Expr::col("id").eq(Expr::value(task_id)))
					.to_string(PostgresQueryBuilder),
			)
			.columns(&["status"])
			.fetch_one(pool.in_scope(&TEST_FIXTURE))
			.await
			.unwrap();
			panic!(
				"Task Layer did not reach state=released within 10 minutes: {layer:?}, task={task:?}, pods={pods:?}, checkpoints={checkpoints:?}"
			);
		}
		tokio::time::sleep(POLL_INTERVAL).await;
	}
}

fn find_forbidden_journal_entries(journal: &Path) -> Vec<PathBuf> {
	let mut found = Vec::new();
	// Only scan the Task Pod subtree (`task-pods`); non-Task-Pod sandbox tests
	// in the same Runner process legitimately write `execution-v2-spaces`.
	let task_pods = journal.join("task-pods");
	if !task_pods.exists() {
		return found;
	}
	let mut stack = vec![task_pods];
	while let Some(dir) = stack.pop() {
		let entries = std::fs::read_dir(&dir)
			.unwrap_or_else(|e| panic!("read Runner journal directory {}: {e}", dir.display()));
		for entry in entries {
			let entry = entry.expect("read Runner journal entry");
			let path = entry.path();
			let name = entry.file_name();
			if FORBIDDEN_JOURNAL_ENTRIES
				.iter()
				.any(|forbidden| name == std::ffi::OsStr::new(forbidden))
			{
				found.push(path.clone());
			}
			if entry.file_type().expect("journal entry file_type").is_dir() {
				stack.push(path);
			}
		}
	}
	found.sort();
	found
}

async fn read_saved_copy(c: &CoreFixture, checkpoint: &CheckpointRow) -> Vec<u8> {
	let digest_hex = checkpoint
		.digest
		.as_deref()
		.expect("saved checkpoint must record a digest");
	let expected_digest: Digest = digest_hex
		.parse()
		.unwrap_or_else(|e| panic!("invalid checkpoint digest {digest_hex:?}: {e}"));

	let blobs = server_blob_store(c);
	let mut reader = blobs
		.get("acme", expected_digest, None)
		.await
		.expect("query blob store for saved Task Layer copy")
		.unwrap_or_else(|| panic!("blob {digest_hex} missing from server blob store"));
	let mut bytes = Vec::new();
	reader
		.read_to_end(&mut bytes)
		.await
		.expect("read saved copy bytes from blob store");
	let actual_digest = Digest::from_bytes(Sha256::digest(&bytes).into());
	assert_eq!(
		actual_digest, expected_digest,
		"SHA-256 of blob bytes ({actual_digest}) must match DB digest ({expected_digest})"
	);

	bytes
}

/// Decision 15 in #1384 checks the saved contents and volume reclamation.
/// The lifecycle scenarios below also check the Runner journal (#1731).
pub(super) async fn verify_volume_release(
	c: &CoreFixture,
	task_id: Uuid,
) -> BTreeMap<String, Vec<u8>> {
	let cluster = load_cluster_profile();
	let bytes = read_released_volume(c, &cluster.runner, task_id).await;
	extract_tar_files(&bytes)
}

async fn read_released_volume(
	c: &CoreFixture,
	runner: &aidash_server::capabilities::RunnerProfile,
	task_id: Uuid,
) -> Vec<u8> {
	let (layer, checkpoints) = wait_layer_released(&c.f.store.pool, task_id).await;
	assert_eq!(layer.state, "released", "{layer:?}");
	assert_eq!(layer.outcome.as_deref(), Some("saved"), "{layer:?}");
	assert!(
		!layer.has_volume,
		"released Layer still has_volume: {layer:?}"
	);
	assert!(
		layer.claim_uid.is_none(),
		"released Layer still holds claim_uid: {layer:?}"
	);

	let final_cp = checkpoints
		.iter()
		.rev()
		.find(|cp| cp.kind == "final")
		.expect("released Layer must have a final checkpoint");
	assert_eq!(final_cp.state, "saved", "{final_cp:?}");
	let pvcs = cluster_layer_pvcs(runner, layer.id);
	assert!(
		pvcs.is_empty(),
		"Task Layer PVC still present in cluster after release: {pvcs:?}"
	);
	let named_pvc = cluster_pvc_by_name(runner, &format!("task-layer-{}", layer.id));
	assert!(
		named_pvc.is_none(),
		"Task Layer claim task-layer-{} still present in cluster: {named_pvc:?}",
		layer.id
	);

	read_saved_copy(c, final_cp).await
}

async fn verify_released_layer_and_read_blob(
	c: &CoreFixture,
	runner: &aidash_server::capabilities::RunnerProfile,
	task_id: Uuid,
) -> Vec<u8> {
	let bytes = read_released_volume(c, runner, task_id).await;
	let journal = runner
		.journal
		.as_ref()
		.expect("runner.journal must be configured");
	let forbidden = find_forbidden_journal_entries(journal);
	assert!(
		forbidden.is_empty(),
		"Task Pod journal {} must not contain Task Pod state files, found: {forbidden:?}",
		journal.join("task-pods").display()
	);

	bytes
}

async fn restart_runner(c: &CoreFixture, profile_dir: &Path) {
	let pid_path = profile_dir.join("runner.pid");
	let pid_raw = std::fs::read_to_string(&pid_path)
		.unwrap_or_else(|e| panic!("read {}: {e}", pid_path.display()));
	let pid: u32 = pid_raw
		.trim()
		.parse()
		.unwrap_or_else(|e| panic!("invalid runner PID {pid_raw:?}: {e}"));
	assert!(pid > 1, "refusing to kill invalid runner PID {pid}");

	let ps = std::process::Command::new("ps")
		.args(["-p", &pid.to_string(), "-o", "command="])
		.output()
		.expect("inspect runner PID with ps");
	assert!(
		ps.status.success(),
		"ps failed for PID {pid}: {}",
		String::from_utf8_lossy(&ps.stderr)
	);
	let command = String::from_utf8_lossy(&ps.stdout);
	assert!(
		command.contains("runner/control.py"),
		"PID {pid} is not runner/control.py: {command}"
	);

	eprintln!("SIGKILL Runner PID {pid}");
	let kill = std::process::Command::new("kill")
		.args(["-KILL", &pid.to_string()])
		.status()
		.expect("send SIGKILL to runner PID");
	assert!(kill.success(), "kill -KILL {pid} failed: {kill}");

	let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
		.parent()
		.expect("workspace root");
	let start_script = repo_root.join("scripts/start-capability-runner.py");
	let log_path = profile_dir.join("runner-restarted.log");
	let stdout_log = std::fs::OpenOptions::new()
		.create(true)
		.write(true)
		.truncate(true)
		.open(&log_path)
		.unwrap_or_else(|e| panic!("open {}: {e}", log_path.display()));
	let stderr_log = stdout_log.try_clone().expect("clone runner log fd");

	let mut child = std::process::Command::new("python3")
		.arg(&start_script)
		.arg(profile_dir)
		.stdin(std::process::Stdio::null())
		.stdout(std::process::Stdio::from(stdout_log))
		.stderr(std::process::Stdio::from(stderr_log))
		.spawn()
		.unwrap_or_else(|e| panic!("spawn {}: {e}", start_script.display()));

	let new_pid = child.id();
	std::fs::write(&pid_path, format!("{new_pid}\n"))
		.unwrap_or_else(|e| panic!("write new PID {new_pid} to {}: {e}", pid_path.display()));
	eprintln!("Started replacement Runner PID {new_pid}");

	let runner = c.task_pod_runner();
	let deadline = tokio::time::Instant::now() + RUNNER_HEALTH_TIMEOUT;
	loop {
		if let Some(status) = child.try_wait().expect("poll replacement Runner process") {
			let log = std::fs::read_to_string(&log_path).unwrap_or_default();
			panic!("restarted Runner PID {new_pid} exited early ({status}):\n{log}");
		}
		let (v1, v3) = aidash_server::database::run_owner(aidash_server::database::run_root(
			async |outside| {
				let v1 = runner.request(outside, "GET", "/v1/health", None).await;
				let v3 = runner.request(outside, "GET", "/v3/health", None).await;
				(v1, v3)
			},
		))
		.await;
		if let (Ok(v1), Ok(v3)) = (&v1, &v3)
			&& v1["verified"] == true
			&& v1["python_verified"] == true
			&& v3["verified"] == true
		{
			eprintln!("Replacement Runner PID {new_pid} verified (/v1/health and /v3/health)");
			break;
		}
		if tokio::time::Instant::now() >= deadline {
			let log = std::fs::read_to_string(&log_path).unwrap_or_default();
			panic!(
				"restarted Runner PID {new_pid} did not become verified in time: v1={v1:?} v3={v3:?}\n{log}"
			);
		}
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
	}
}

async fn shell_once_placed(c: &CoreFixture, run: Uuid, revision: &Value, command: &str) -> Value {
	submit_once_placed(
		c,
		run,
		"shell",
		json!({"idempotency_key":Uuid::new_v4(),"expected_revision":revision,"command":command}),
	)
	.await
}

/// Retry the same call while placement waits for a parent copy, for the tree of
/// the copy a Stowed Layer starts from, or for recovery after a Runner restart.
/// A restart longer than a lease loses the Pod, because the lease is the
/// server's only proof that it runs. Until the server has retired the lost
/// generation and placed a new one on the same Layer, it answers a retryable
/// 503, and a client retries. E2E run 9: the replacement Runner needed about
/// 90 s to pass its isolation checks.
pub(super) async fn submit_once_placed(
	c: &CoreFixture,
	run: Uuid,
	kind: &str,
	body: Value,
) -> Value {
	let deadline = tokio::time::Instant::now() + LIFECYCLE_TIMEOUT;
	loop {
		let (status, op) = c
			.app
			.post_as(
				&c.token,
				&format!("/api/executions/{run}/{kind}"),
				body.clone(),
			)
			.await;
		if status == 200 {
			return op;
		}
		assert!(
			status == 503
				&& op["error"]["retryable"] == true
				&& tokio::time::Instant::now() < deadline,
			"{kind} for Run {run}: {status} {op}"
		);
		eprintln!("{kind} for Run {run} waits for placement: {op}");
		tokio::time::sleep(POLL_INTERVAL * 5).await;
	}
}

fn parse_tar_number(field: &[u8]) -> u64 {
	if field.first().is_some_and(|&b| b & 0x80 != 0) {
		assert_eq!(
			field[0] & 0x40,
			0,
			"unexpected negative tar base-256 number"
		);
		let mut val = u64::from(field[0] & 0x3f);
		for &b in &field[1..] {
			val = (val << 8) | u64::from(b);
		}
		return val;
	}
	let trimmed = field.split(|&b| b == 0).next().unwrap_or(&[]);
	let text = std::str::from_utf8(trimmed)
		.expect("valid UTF-8 tar octal field")
		.trim();
	if text.is_empty() {
		0
	} else {
		u64::from_str_radix(text, 8).expect("valid octal tar number")
	}
}

fn parse_tar_string(field: &[u8]) -> String {
	let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
	std::str::from_utf8(&field[..end])
		.expect("valid UTF-8 tar header string")
		.to_owned()
}

fn parse_pax_records(data: &[u8], out: &mut BTreeMap<String, String>) {
	let mut pos = 0;
	while pos < data.len() {
		let rest = &data[pos..];
		let space = rest
			.iter()
			.position(|&b| b == b' ')
			.expect("PAX length delimiter");
		let rec_len: usize = std::str::from_utf8(&rest[..space])
			.expect("PAX length UTF-8")
			.parse()
			.expect("PAX length integer");
		let body = &rest[space + 1..rec_len - 1];
		let eq = body
			.iter()
			.position(|&b| b == b'=')
			.expect("PAX equals delimiter");
		let key = std::str::from_utf8(&body[..eq]).expect("PAX key UTF-8");
		let val = std::str::from_utf8(&body[eq + 1..]).expect("PAX value UTF-8");
		out.insert(key.to_owned(), val.to_owned());
		pos += rec_len;
	}
}

fn extract_tar_files(archive: &[u8]) -> BTreeMap<String, Vec<u8>> {
	let mut files = BTreeMap::new();
	let mut global_pax = BTreeMap::<String, String>::new();
	let mut next_pax = BTreeMap::<String, String>::new();
	let mut gnu_long_name: Option<String> = None;
	let mut offset = 0usize;

	while offset + 512 <= archive.len() {
		let header = &archive[offset..offset + 512];
		if header.iter().all(|&b| b == 0) {
			break;
		}
		let typeflag = header[156];
		let mut pax = global_pax.clone();
		pax.extend(std::mem::take(&mut next_pax));
		let size = match pax.get("size") {
			Some(v) => v.parse::<usize>().expect("valid PAX file size"),
			None => parse_tar_number(&header[124..136]) as usize,
		};
		let data_start = offset + 512;
		let padded = size.div_ceil(512) * 512;
		let next_offset = data_start + padded;
		assert!(
			next_offset <= archive.len(),
			"truncated tar entry at offset {offset}"
		);

		match typeflag {
			b'x' => parse_pax_records(&archive[data_start..data_start + size], &mut next_pax),
			b'g' => parse_pax_records(&archive[data_start..data_start + size], &mut global_pax),
			b'L' => {
				gnu_long_name = Some(parse_tar_string(&archive[data_start..data_start + size]));
			}
			b'K' => {}
			_ => {
				let raw_name = if let Some(path) = pax.get("path") {
					path.clone()
				} else if let Some(path) = gnu_long_name.take() {
					path
				} else {
					let name = parse_tar_string(&header[0..100]);
					let prefix = parse_tar_string(&header[345..500]);
					if prefix.is_empty() {
						name
					} else {
						format!("{prefix}/{name}")
					}
				};
				let path = raw_name.strip_prefix("./").unwrap_or(&raw_name);
				if matches!(typeflag, b'0' | b'\0') && !path.is_empty() && path != "." {
					files.insert(
						path.to_owned(),
						archive[data_start..data_start + size].to_vec(),
					);
				}
			}
		}

		offset = next_offset;
	}
	files
}

/// R4-Q4 scenario 1: one Task writes a file and completes -> Task Layer ends
/// `released` with outcome `saved`, its cluster volume is gone, the saved
/// copy's digest matches the blob bytes, and the Runner journal holds no
/// Task Pod state files.
#[cfg(feature = "capability-runtime-tests")]
#[rstest::rstest]
#[tokio::test]
async fn completed_task_saves_copy_releases_volume_and_leaves_no_pod_state_in_journal(
	#[future]
	#[from(running_runtime)]
	runtime_fixture: (CoreFixture, aidash_server::domain::Run, CapabilityWorker),
) {
	let (c, run, worker) = Box::pin(runtime_fixture).await;
	let stop = worker.stop.clone();
	let cluster = load_cluster_profile();

	let op = shell(
		&c,
		run.id,
		&json!(1),
		"printf 'saved-work\\n' > saved-work.txt",
	)
	.await;
	let done = operation_until(&c, run.id, "shell", &op["operation_id"], &["completed"]).await;
	assert_eq!(done["termination_confirmed"], true, "{done}");

	let pool = &c.f.store.pool;
	let active = wait_active_layer_with_claim(pool, run.task_id).await;
	let claim_uid = active.claim_uid.as_deref().expect("claim_uid");
	let pvcs = cluster_layer_pvcs(&cluster.runner, active.id);
	assert_eq!(pvcs.len(), 1, "expected 1 PVC before Task end: {pvcs:?}");
	assert_eq!(pvcs[0]["metadata"]["uid"].as_str(), Some(claim_uid));

	end_task(&c, &run).await;
	let bytes = verify_released_layer_and_read_blob(&c, &cluster.runner, run.task_id).await;
	let entries = extract_tar_files(&bytes);
	let expected_path = format!("work/threads/{}/saved-work.txt", run.thread_id);
	assert_eq!(
		entries.get(&expected_path).map(Vec::as_slice),
		Some(b"saved-work\n".as_slice()),
		"missing {expected_path} in saved copy; entries: {:?}",
		entries.keys().collect::<Vec<_>>()
	);

	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	c.close().await;
}

/// R4-Q4 scenario 2: the Runner is killed (SIGKILL) and recreated mid-Task ->
/// the Task Layer still releases `saved` with its volume gone, valid blob
/// digest, no Task Pod state files in the Runner journal, and both the files
/// written before and after the restart in the saved copy.
#[cfg(feature = "capability-runtime-tests")]
#[rstest::rstest]
#[tokio::test]
async fn task_survives_runner_sigkill_and_restart_and_saves_both_writes(
	#[future]
	#[from(running_runtime)]
	runtime_fixture: (CoreFixture, aidash_server::domain::Run, CapabilityWorker),
) {
	let (c, run, worker) = Box::pin(runtime_fixture).await;
	let stop = worker.stop.clone();
	let cluster = load_cluster_profile();

	let first_op = shell(
		&c,
		run.id,
		&json!(1),
		"printf 'before-restart\\n' > before-restart.txt",
	)
	.await;
	let first_done = operation_until(
		&c,
		run.id,
		"shell",
		&first_op["operation_id"],
		&["completed"],
	)
	.await;
	assert_eq!(first_done["termination_confirmed"], true, "{first_done}");

	let pool = &c.f.store.pool;
	let active = wait_active_layer_with_claim(pool, run.task_id).await;
	let claim_uid = active.claim_uid.as_deref().expect("claim_uid");
	let pvcs = cluster_layer_pvcs(&cluster.runner, active.id);
	assert_eq!(
		pvcs.len(),
		1,
		"expected 1 PVC before Runner restart: {pvcs:?}"
	);
	assert_eq!(pvcs[0]["metadata"]["uid"].as_str(), Some(claim_uid));

	restart_runner(&c, &cluster.profile_dir).await;

	let second_op = shell_once_placed(
		&c,
		run.id,
		&first_done["revision"],
		"printf 'after-restart\\n' > after-restart.txt",
	)
	.await;
	let second_done = operation_until(
		&c,
		run.id,
		"shell",
		&second_op["operation_id"],
		&["completed"],
	)
	.await;
	assert_eq!(second_done["termination_confirmed"], true, "{second_done}");

	end_task(&c, &run).await;
	let bytes = verify_released_layer_and_read_blob(&c, &cluster.runner, run.task_id).await;
	let entries = extract_tar_files(&bytes);
	let before_path = format!("work/threads/{}/before-restart.txt", run.thread_id);
	let after_path = format!("work/threads/{}/after-restart.txt", run.thread_id);
	assert_eq!(
		entries.get(&before_path).map(Vec::as_slice),
		Some(b"before-restart\n".as_slice()),
		"missing pre-restart file {before_path} in saved copy; entries: {:?}",
		entries.keys().collect::<Vec<_>>()
	);
	assert_eq!(
		entries.get(&after_path).map(Vec::as_slice),
		Some(b"after-restart\n".as_slice()),
		"missing post-restart file {after_path} in saved copy; entries: {:?}",
		entries.keys().collect::<Vec<_>>()
	);

	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	c.close().await;
}

/// #1735 (Q12): a child Task starts from its parent's saved copy and sees the
/// file the parent wrote.
#[cfg(feature = "capability-runtime-tests")]
#[rstest::rstest]
#[tokio::test]
async fn child_task_starts_from_parents_saved_copy(
	#[future]
	#[from(running_runtime)]
	runtime_fixture: (CoreFixture, aidash_server::domain::Run, CapabilityWorker),
) {
	let (c, parent_run, worker) = Box::pin(runtime_fixture).await;
	let stop = worker.stop.clone();
	let cluster = load_cluster_profile();
	let pool = &c.f.store.pool;

	// Keep both default Task volumes in budget until the child has read
	// its own Layer. The parent has not ended or folded into the Space Base.
	space_capacity(
		&c,
		2 * aidash_domain::scratch::execution_pod::PodCapacity::default().storage_bytes,
	)
	.await;
	let parent_op = shell(
		&c,
		parent_run.id,
		&json!(1),
		"printf 'from-parent-copy\\n' > from-parent.txt",
	)
	.await;
	let parent_done = operation_until(
		&c,
		parent_run.id,
		"shell",
		&parent_op["operation_id"],
		&["completed"],
	)
	.await;
	assert_eq!(parent_done["termination_confirmed"], true, "{parent_done}");
	let parent_layer = wait_active_layer_with_claim(pool, parent_run.task_id).await;

	let (status, child_task) = common::post(
		&c.app,
		&c.token,
		&format!("/api/threads/{}/tasks", parent_run.thread_id),
		json!({
			"title": "Child reads parent copy",
			"description": "Start from parent saved copy and read parent file",
			"parent_id": parent_run.task_id,
		}),
	)
	.await;
	assert_eq!(status, 200, "{child_task}");
	let child_task_id: Uuid = serde_json::from_value(child_task["id"].clone()).unwrap();
	let (status, delegated) = common::post(
		&c.app,
		&c.token,
		&format!("/api/tasks/{child_task_id}/delegate"),
		json!({
			"node_id": c.f.config.deployment,
			"agent": {"id": "research", "version": "1.1.0"},
		}),
	)
	.await;
	assert_eq!(status, 200, "{delegated}");
	let child_run = aidash_server::database::test_root(async |outside| {
		c.f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|r| r.task_id == child_task_id)
	.expect("delegated child Run");

	let child_op = shell_once_placed(&c, child_run.id, &json!(1), "cat from-parent.txt").await;
	let child_done = operation_until(
		&c,
		child_run.id,
		"shell",
		&child_op["operation_id"],
		&["completed"],
	)
	.await;
	assert_eq!(child_done["termination_confirmed"], true, "{child_done}");
	assert_eq!(
		child_done["output"], "from-parent-copy\n",
		"child Task must see the file its parent wrote: {child_done}"
	);

	let child_layer = wait_active_layer_with_claim(pool, child_task_id).await;
	assert_ne!(child_layer.id, parent_layer.id);
	assert_ne!(child_layer.claim_uid, parent_layer.claim_uid);

	let parent_checkpoints = fetch_checkpoints(pool, parent_layer.id).await;
	let saved_cp = parent_checkpoints
		.iter()
		.rev()
		.find(|cp| cp.state == "saved")
		.expect("parent Task Layer must have a saved copy checkpoint");
	let parent_bytes = read_saved_copy(&c, saved_cp).await;
	let parent_entries = extract_tar_files(&parent_bytes);
	let expected_path = format!("work/threads/{}/from-parent.txt", parent_run.thread_id);
	assert_eq!(
		parent_entries.get(&expected_path).map(Vec::as_slice),
		Some(b"from-parent-copy\n".as_slice()),
		"missing {expected_path} in parent saved copy; entries: {:?}",
		parent_entries.keys().collect::<Vec<_>>()
	);

	end_task(&c, &child_run).await;
	verify_released_layer_and_read_blob(&c, &cluster.runner, child_run.task_id).await;
	end_task(&c, &parent_run).await;
	verify_released_layer_and_read_blob(&c, &cluster.runner, parent_run.task_id).await;

	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	c.close().await;
}
