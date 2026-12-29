use super::*;
use crate::runner::{RunnerHttp, fixture};
use aidash_application::{
	OutsideTx,
	ports::{
		blob_store::memory::MemoryBlobStore,
		capabilities::{
			execution_pod::{ExecutionPodError, ExecutionPodErrorCode, ExecutionPodRuntime as _},
			runner::ensure_pod,
		},
	},
};
use axum::{
	Json, Router,
	body::Bytes,
	extract::{Path, State},
	http::{HeaderMap, HeaderValue, StatusCode},
	response::{IntoResponse, Response},
	routing::{head, post},
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
	num::NonZeroU64,
	sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
};

#[derive(Default)]
struct Blob {
	data: Vec<u8>,
	length: Option<u64>,
}

/// A Runner stand-in that speaks the receiving half of the contract.
#[derive(Default)]
struct Runner {
	blobs: Mutex<HashMap<String, Blob>>,
	/// (digest, offset, body length, Upload-Length header present)
	patches: Mutex<Vec<(String, u64, usize, bool)>>,
	conflicts: AtomicU32,
	corrupt_once: AtomicBool,
	corrupt_always: AtomicBool,
	lose_replies_for: Mutex<Option<String>>,
	failing: AtomicBool,
	head_delays: Mutex<HashMap<String, std::collections::VecDeque<Duration>>>,
	patch_delay: Mutex<Duration>,
	in_flight_patches: AtomicUsize,
	max_in_flight_patches: AtomicUsize,
	patch_started: Mutex<Option<watch::Sender<bool>>>,
	events: Mutex<Option<Arc<Mutex<Vec<String>>>>>,
}

fn record_event(events: &Mutex<Option<Arc<Mutex<Vec<String>>>>>, entry: String) {
	if let Some(log) = events.lock().unwrap().as_ref() {
		log.lock().unwrap().push(entry);
	}
}

fn tus(mut response: Response) -> Response {
	response
		.headers_mut()
		.insert("tus-resumable", HeaderValue::from_static("1.0.0"));
	response
}

async fn head_blob(
	State(runner): State<Arc<Runner>>,
	Path((_, digest)): Path<(String, String)>,
	headers: HeaderMap,
) -> Response {
	assert!(!headers.contains_key("authorization"));
	assert_eq!(headers["tus-resumable"], "1.0.0");
	let delay = runner
		.head_delays
		.lock()
		.unwrap()
		.get_mut(&digest)
		.and_then(std::collections::VecDeque::pop_front);
	if let Some(delay) = delay
		&& !delay.is_zero()
	{
		tokio::time::sleep(delay).await;
	}
	record_event(&runner.events, format!("head:{digest}"));
	let blobs = runner.blobs.lock().unwrap();
	let mut response = StatusCode::OK.into_response();
	match blobs.get(&digest) {
		Some(blob) => {
			response
				.headers_mut()
				.insert("upload-offset", blob.data.len().into());
			if let Some(length) = blob.length {
				response
					.headers_mut()
					.insert("upload-length", length.into());
			}
		}
		None => {
			response
				.headers_mut()
				.insert("upload-offset", HeaderValue::from_static("0"));
			response
				.headers_mut()
				.insert("upload-defer-length", HeaderValue::from_static("1"));
		}
	}
	tus(response)
}

async fn patch_blob(
	State(runner): State<Arc<Runner>>,
	Path(path): Path<(String, String)>,
	headers: HeaderMap,
	body: Bytes,
) -> Response {
	let lose = runner.lose_replies_for.lock().unwrap().as_ref() == Some(&path.1);
	let reply = receive_patch(State(runner), Path(path), headers, body).await;
	if lose && reply.status() == StatusCode::NO_CONTENT {
		// Simulate a connection that stops delivering replies after the write.
		std::future::pending().await
	} else {
		reply
	}
}

async fn receive_patch(
	State(runner): State<Arc<Runner>>,
	Path((_, digest)): Path<(String, String)>,
	headers: HeaderMap,
	body: Bytes,
) -> Response {
	assert!(!headers.contains_key("authorization"));
	assert_eq!(headers["tus-resumable"], "1.0.0");
	assert_eq!(headers["content-type"], "application/offset+octet-stream");
	if runner.failing.load(Ordering::SeqCst) {
		return StatusCode::INTERNAL_SERVER_ERROR.into_response();
	}
	// The Runner requires a declared segment length even for the final empty PATCH.
	if headers.get("content-length").and_then(|v| v.to_str().ok())
		!= Some(body.len().to_string().as_str())
	{
		return StatusCode::BAD_REQUEST.into_response();
	}
	let offset: u64 = headers["upload-offset"].to_str().unwrap().parse().unwrap();
	let declared = headers
		.get("upload-length")
		.map(|v| v.to_str().unwrap().parse::<u64>().unwrap());
	let active = runner.in_flight_patches.fetch_add(1, Ordering::SeqCst) + 1;
	runner
		.max_in_flight_patches
		.fetch_max(active, Ordering::SeqCst);
	record_event(&runner.events, format!("patch_start:{digest}"));
	if let Some(tx) = runner.patch_started.lock().unwrap().as_ref() {
		let _ = tx.send(true);
	}
	let patch_delay = *runner.patch_delay.lock().unwrap();
	if !patch_delay.is_zero() {
		tokio::time::sleep(patch_delay).await;
	}
	runner.in_flight_patches.fetch_sub(1, Ordering::SeqCst);
	record_event(&runner.events, format!("patch_end:{digest}"));
	runner
		.patches
		.lock()
		.unwrap()
		.push((digest.clone(), offset, body.len(), declared.is_some()));
	if runner
		.conflicts
		.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
		.is_ok()
	{
		return tus(StatusCode::CONFLICT.into_response());
	}
	let mut blobs = runner.blobs.lock().unwrap();
	let blob = blobs.entry(digest.clone()).or_default();
	if blob.data.len() as u64 != offset {
		return tus(StatusCode::CONFLICT.into_response());
	}
	if let Some(declared) = declared
		&& *blob.length.get_or_insert(declared) != declared
	{
		return StatusCode::BAD_REQUEST.into_response();
	}
	blob.data.extend_from_slice(&body);
	if Some(blob.data.len() as u64) == blob.length
		&& (hex(&Sha256::digest(&blob.data)) != digest
			|| runner.corrupt_always.load(Ordering::SeqCst)
			|| runner.corrupt_once.swap(false, Ordering::SeqCst))
	{
		blobs.remove(&digest);
		return tus((
			StatusCode::from_u16(460).unwrap(),
			r#"{"code":"checksum_mismatch"}"#,
		)
			.into_response());
	}
	let mut response = StatusCode::NO_CONTENT.into_response();
	response
		.headers_mut()
		.insert("upload-offset", (offset + body.len() as u64).into());
	tus(response)
}

/// `pods/ensure` as the Runner answers it: the Pod takes every staged file, and
/// a missing one gets the refusal that the Runner's own test reproduces.
async fn place_pod(State(runner): State<Arc<Runner>>, Json(body): Json<Value>) -> Response {
	let blobs = runner.blobs.lock().unwrap();
	let staged = |digest: &str| {
		blobs
			.get(digest)
			.filter(|blob| blob.length == Some(blob.data.len() as u64))
	};
	let version = body["placement"]["base_manifest"].as_str().unwrap();
	let complete = staged(version).is_some_and(|manifest| {
		let files: HashMap<String, String> = serde_json::from_slice(&manifest.data).unwrap();
		files.values().all(|digest| staged(digest).is_some())
	});
	if !complete {
		let case = crate::runner::tests::shared_refusals()
			.into_iter()
			.find(|case| case["scenario"] == "pod_ensure_space_base_missing")
			.unwrap();
		let status = StatusCode::from_u16(case["status"].as_u64().unwrap() as u16).unwrap();
		return (status, Json(case["body"].clone())).into_response();
	}
	Json(json!({
		"protocol":"aidash-runner/3", "pod":"scratch-1",
		"claim":"scratch-1-scratch", "claim_uid":"claim-1"
	}))
	.into_response()
}

fn hex(bytes: &[u8]) -> String {
	bytes.iter().map(|b| format!("{b:02x}")).collect()
}

struct ClaimBehavior {
	ttl: Duration,
	take_ttls: std::collections::VecDeque<Duration>,
	renew_override: Option<Duration>,
	take_delay: Duration,
	renew_delay: Duration,
	release_delay: Duration,
	take_count: usize,
	take_notify_at: Option<(usize, watch::Sender<bool>)>,
	renew_wait_once: Option<watch::Receiver<bool>>,
	events: Option<Arc<Mutex<Vec<String>>>>,
}

impl Default for ClaimBehavior {
	fn default() -> Self {
		Self {
			ttl: Duration::from_secs(60),
			take_ttls: std::collections::VecDeque::new(),
			renew_override: None,
			take_delay: Duration::ZERO,
			renew_delay: Duration::ZERO,
			release_delay: Duration::ZERO,
			take_count: 0,
			take_notify_at: None,
			renew_wait_once: None,
			events: None,
		}
	}
}

#[derive(Default)]
struct Leases(
	AtomicUsize,
	Mutex<HashMap<String, (Uuid, Instant)>>,
	Mutex<ClaimBehavior>,
	/// The Task Layer claim, known once the Runner answered the first ensure.
	Mutex<Option<String>>,
);

#[async_trait::async_trait]
impl TaskPodDirectory for Leases {
	async fn staging_claim(
		&self,
		claim: &StagingClaim,
		action: StagingAction,
	) -> Result<Option<Duration>> {
		let (ttl, renew_override, delay, events) = {
			let cfg = self.2.lock().unwrap();
			let delay = match action {
				StagingAction::Take => cfg.take_delay,
				StagingAction::Renew => cfg.renew_delay,
				StagingAction::Release => cfg.release_delay,
			};
			(cfg.ttl, cfg.renew_override, delay, cfg.events.clone())
		};
		if !delay.is_zero() {
			tokio::time::sleep(delay).await;
		}
		let key = claim.digest.to_string();
		if matches!(action, StagingAction::Renew) {
			let wait_rx = {
				let now = Instant::now();
				let owns_live = self
					.1
					.lock()
					.unwrap()
					.get(&key)
					.copied()
					.is_some_and(|(owner, until)| owner == claim.owner && until > now);
				if owns_live {
					self.2.lock().unwrap().renew_wait_once.take()
				} else {
					None
				}
			};
			if let Some(mut rx) = wait_rx {
				let _ = rx.wait_for(|started| *started).await;
			}
		}
		let mut owners = self.1.lock().unwrap();
		let now = Instant::now();
		let current = owners.get(&key).copied();
		let outcome = match action {
			StagingAction::Take => {
				if current.is_none_or(|(_, until)| until <= now) {
					let mut cfg = self.2.lock().unwrap();
					let granted = cfg.take_ttls.pop_front().unwrap_or(ttl);
					cfg.take_count += 1;
					if let Some((target, tx)) = &cfg.take_notify_at
						&& cfg.take_count == *target
					{
						let _ = tx.send(true);
					}
					owners.insert(key.clone(), (claim.owner, now + granted));
					if let Some(log) = &events {
						log.lock().unwrap().push(format!("take:{key}"));
					}
					Some(granted)
				} else {
					None
				}
			}
			StagingAction::Renew => {
				if current.is_some_and(|(owner, until)| owner == claim.owner && until > now) {
					let granted = renew_override.unwrap_or(ttl);
					owners.insert(key.clone(), (claim.owner, now + granted));
					if let Some(log) = &events {
						log.lock().unwrap().push(format!("renew:{key}:ok"));
					}
					Some(granted)
				} else {
					if let Some(log) = &events {
						log.lock().unwrap().push(format!("renew:{key}:none"));
					}
					None
				}
			}
			StagingAction::Release => {
				if current.is_some_and(|(owner, _)| owner == claim.owner) {
					owners.remove(&key);
					Some(Duration::ZERO)
				} else {
					None
				}
			}
		};
		Ok(outcome)
	}
	async fn lease(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &aidash_application::scratch::space_base::TaskPlacement,
		_: bool,
	) -> Result<(i64, Option<String>)> {
		let expires = chrono::Utc::now().timestamp() + 30;
		Ok((expires, self.3.lock().unwrap().clone()))
	}
	async fn first_start_refusal(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &aidash_application::scratch::space_base::TaskPlacement,
	) -> Result<Option<aidash_application::ports::capabilities::execution_pod::RunnerRefusal>> {
		Ok(None)
	}
	async fn placements(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Option<Uuid>,
		_: Option<Uuid>,
		_: Option<Uuid>,
	) -> Result<Vec<aidash_application::scratch::space_base::TaskPlacement>> {
		unreachable!()
	}
	async fn extend_staging_leases(&self, _: Uuid) -> Result<()> {
		self.0.fetch_add(1, Ordering::SeqCst);
		Ok(())
	}
}

struct Rig {
	_tls: crate::runner::fixture::Fixture,
	runner: Arc<Runner>,
	leases: Arc<Leases>,
	target: Target,
	versions: Vec<Version>,
	files: Vec<Vec<u8>>,
	_server: tokio::task::JoinHandle<()>,
}
impl Drop for Rig {
	fn drop(&mut self) {
		self._server.abort();
	}
}

/// Who asks the Runner for the Pod.
#[derive(Clone, Copy, Debug)]
enum Caller {
	/// A command that waits for its Pod. It asks about once a second.
	Command,
	/// The server's outbox. It asks again after 5 to 40 s, and only it may
	/// create the Pod's first volume.
	Outbox,
}

impl Rig {
	/// One ensure of a Task Pod that starts from this Space Base, and the code
	/// of its refusal. All clients of a process share [`global`], where this
	/// rig's endpoint keeps its jobs apart.
	async fn ensure(
		&self,
		outside: &mut OutsideTx,
		caller: Caller,
	) -> Option<ExecutionPodErrorCode> {
		let mut pod = fixture::task_pod(self.target.space);
		pod.tenant = self.target.tenant.clone();
		pod.blobs = self.target.blobs.clone();
		pod.placement.base_manifest = self.versions[0].digest.clone();
		pod.placement.manifest_bytes = self.versions[0].size;
		let runner = RunnerHttp {
			directory: self.target.directory.clone(),
			placement: Some(pod),
			endpoint: self.target.endpoint.clone(),
			tls: self.target.tls.clone(),
		};
		let settings = json!({
			"scratch_space_id":self.target.space,
			"image":format!("test/image@sha256:{}","a".repeat(64)),
			"command_slots":2, "cpu":1, "memory_bytes":2147483648_u64,
			"capacity_bytes":10737418240_u64, "docker_enabled":false
		});
		let one = NonZeroU64::MIN;
		let answer = match caller {
			Caller::Command => {
				let settings = serde_json::from_value(settings).unwrap();
				runner.try_ensure(outside, &settings).await.map(drop)
			}
			Caller::Outbox => {
				let body = ensure_pod(settings, one, one, None, None, true).unwrap();
				runner.ensure_at_placement(outside, &body).await.map(drop)
			}
		};
		match answer {
			Ok(()) => None,
			Err(ExecutionPodError::Remote { code, .. }) => Some(code),
			Err(other) => panic!("{other}"),
		}
	}

	/// The first answer that is not a wait for the transfer.
	async fn ensure_once_staged(
		&self,
		outside: &mut OutsideTx,
		caller: Caller,
	) -> Option<ExecutionPodErrorCode> {
		loop {
			let answer = self.ensure(outside, caller).await;
			if answer != Some(ExecutionPodErrorCode::SpaceBaseStaging) {
				return answer;
			}
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	}
}

fn fast() -> StagingConfig {
	StagingConfig {
		segment_bytes: 16,
		request_timeout: Duration::from_secs(5),
		stall_after: Duration::from_secs(30),
		retry_pause: Duration::from_millis(5),
		renew_every: Duration::ZERO,
		start_grace: Duration::from_millis(1),
		claim_release_timeout: Duration::from_millis(80),
		claim_safety_margin: Duration::from_millis(20),
		finished_ttl: Duration::from_secs(600),
	}
}

/// A Space Base whose manifest references two files of 40 and 16 bytes.
async fn rig() -> Rig {
	rig_with_files(vec![(0..40).collect(), vec![7; 16]]).await
}

async fn rig_with_files(files: Vec<Vec<u8>>) -> Rig {
	let runner = Arc::new(Runner::default());
	let app = Router::new()
		.route(
			"/v3/spaces/{space}/base/blobs/{digest}",
			head(head_blob).patch(patch_blob),
		)
		.route("/v3/tasks/{task}/pods/ensure", post(place_pod))
		.with_state(runner.clone());
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}/", listener.local_addr().unwrap());
	let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	let blobs = Arc::new(MemoryBlobStore::default());
	let mut entries = std::collections::BTreeMap::new();
	for (index, bytes) in files.iter().enumerate() {
		let digest = Digest::from_bytes(Sha256::digest(bytes).into());
		blobs
			.put_if_absent(
				"acme",
				digest,
				bytes.len() as u64,
				Box::pin(std::io::Cursor::new(bytes.clone())),
			)
			.await
			.unwrap();
		entries.insert(format!("file{index}"), digest);
	}
	let manifest = SpaceBaseManifest::new(entries).unwrap();
	let (digest, size) =
		aidash_application::scratch::space_base::put_manifest(blobs.as_ref(), "acme", &manifest)
			.await
			.unwrap();
	let leases = Arc::new(Leases::default());
	let tls = crate::runner::fixture::Fixture::new(&endpoint).await;
	Rig {
		runner,
		leases: leases.clone(),
		target: Target {
			endpoint: tls.endpoint.clone(),
			tls: tls.tls(),
			tenant: "acme".into(),
			space: Uuid::from_u128(1),
			blobs,
			directory: Some(leases),
		},
		versions: vec![Version {
			digest: digest.to_string(),
			size,
		}],
		files,
		_server: server,
		_tls: tls,
	}
}

async fn until_settled(staging: &Staging, rig: &Rig) -> Status {
	for _ in 0..400 {
		let status = staging.status(&rig.target, &rig.versions).await.unwrap();
		if status != Status::Running {
			return status;
		}
		tokio::time::sleep(Duration::from_millis(10)).await;
	}
	panic!("staging never settled");
}

fn digest_of(bytes: &[u8]) -> String {
	hex(&Sha256::digest(bytes))
}

#[tokio::test]
async fn staging_sends_every_blob_in_segments_declaring_the_length_on_the_last_patch() {
	let rig = rig().await;
	let staging = Staging::new(fast());
	assert_eq!(until_settled(&staging, &rig).await, Status::Complete);
	{
		let blobs = rig.runner.blobs.lock().unwrap();
		for file in &rig.files {
			assert_eq!(blobs[&digest_of(file)].data, *file);
		}
		assert_eq!(blobs.len(), 3, "two files and the manifest");
	}
	let patches = rig.runner.patches.lock().unwrap();
	let file = digest_of(&rig.files[0]);
	let mine: Vec<_> = patches.iter().filter(|p| p.0 == file).collect();
	assert_eq!(
		mine.iter().map(|p| (p.1, p.2, p.3)).collect::<Vec<_>>(),
		vec![(0, 16, false), (16, 16, false), (32, 8, true)]
	);
	assert_eq!(staging.running_jobs(), 0);
}

#[tokio::test]
async fn staging_resumes_a_partial_blob_at_the_offset_the_runner_reports() {
	let rig = rig().await;
	let file = digest_of(&rig.files[0]);
	rig.runner.blobs.lock().unwrap().insert(
		file.clone(),
		Blob {
			data: rig.files[0][..20].to_vec(),
			length: None,
		},
	);
	let staging = Staging::new(fast());
	assert_eq!(until_settled(&staging, &rig).await, Status::Complete);
	let patches = rig.runner.patches.lock().unwrap();
	let offsets: Vec<u64> = patches
		.iter()
		.filter(|p| p.0 == file)
		.map(|p| p.1)
		.collect();
	assert_eq!(offsets, vec![20, 36]);
	assert_eq!(rig.runner.blobs.lock().unwrap()[&file].data, rig.files[0]);
}

#[tokio::test]
async fn head_confirms_progress_after_lost_patch_replies() {
	let rig = rig_with_files(vec![vec![7; 96]]).await;
	let file = digest_of(&rig.files[0]);
	*rig.runner.lose_replies_for.lock().unwrap() = Some(file.clone());
	let staging = Staging::new(StagingConfig {
		request_timeout: Duration::from_millis(250),
		stall_after: Duration::from_millis(1100),
		..fast()
	});
	assert_eq!(until_settled(&staging, &rig).await, Status::Complete);
	let patches = rig.runner.patches.lock().unwrap();
	let offsets: Vec<_> = patches
		.iter()
		.filter(|p| p.0 == file)
		.map(|p| p.1)
		.collect();
	assert_eq!(offsets, [0, 16, 32, 48, 64, 80]);
	assert_eq!(rig.runner.blobs.lock().unwrap()[&file].data, rig.files[0]);
}

#[tokio::test]
async fn an_offset_conflict_rereads_head_and_continues() {
	let rig = rig().await;
	rig.runner.conflicts.store(2, Ordering::SeqCst);
	let staging = Staging::new(fast());
	assert_eq!(until_settled(&staging, &rig).await, Status::Complete);
	let blobs = rig.runner.blobs.lock().unwrap();
	assert_eq!(blobs[&digest_of(&rig.files[0])].data, rig.files[0]);
}

#[tokio::test]
async fn a_460_restarts_that_blob_from_zero() {
	let rig = rig().await;
	rig.runner.corrupt_once.store(true, Ordering::SeqCst);
	let staging = Staging::new(fast());
	assert_eq!(until_settled(&staging, &rig).await, Status::Complete);
	let patches = rig.runner.patches.lock().unwrap();
	// The first blob finished (and was refused) once, so some blob has two offset-0 PATCHes.
	let mut zero_starts: HashMap<&str, usize> = HashMap::new();
	for patch in patches.iter().filter(|p| p.1 == 0) {
		*zero_starts.entry(&patch.0).or_default() += 1;
	}
	assert!(zero_starts.values().any(|n| *n == 2), "{zero_starts:?}");
	assert_eq!(rig.runner.blobs.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn replaying_a_discarded_prefix_does_not_mask_a_stall() {
	let rig = rig_with_files(vec![vec![7; 96]]).await;
	rig.runner.corrupt_always.store(true, Ordering::SeqCst);
	let staging = Staging::new(StagingConfig {
		stall_after: Duration::from_millis(800),
		retry_pause: Duration::from_millis(100),
		..fast()
	});
	assert_eq!(until_settled(&staging, &rig).await, Status::Stalled);
	let patches = rig.runner.patches.lock().unwrap();
	assert!(patches.iter().filter(|p| p.1 == 16).count() > 1);
}

#[tokio::test]
async fn no_accepted_bytes_for_the_stall_window_reports_stalled_and_forgets_the_job() {
	let rig = rig().await;
	rig.runner.failing.store(true, Ordering::SeqCst);
	// A stalled job may leave its claim to expire rather than release it.
	// Keep the claim window shorter than the fresh job's no-progress budget.
	rig.leases.2.lock().unwrap().ttl = Duration::from_millis(300);
	let staging = Staging::new(StagingConfig {
		request_timeout: Duration::from_millis(100),
		stall_after: Duration::from_millis(800),
		..fast()
	});
	assert_eq!(until_settled(&staging, &rig).await, Status::Stalled);
	assert_eq!(staging.running_jobs(), 0);
	assert!(rig.runner.blobs.lock().unwrap().is_empty());
	// A resubmitted command starts a fresh job, which succeeds after the old claim expires.
	rig.runner.failing.store(false, Ordering::SeqCst);
	assert_eq!(until_settled(&staging, &rig).await, Status::Complete);
}

#[tokio::test]
async fn progress_resets_the_stall_window() {
	let rig = rig().await;
	// Every PATCH is accepted, but a window shorter than the whole transfer still passes.
	let staging = Staging::new(StagingConfig {
		stall_after: Duration::from_secs(2),
		..fast()
	});
	assert_eq!(until_settled(&staging, &rig).await, Status::Complete);
}

#[tokio::test]
async fn lease_extension_is_throttled_to_the_renew_interval() {
	let rig = rig().await;
	let staging = Staging::new(StagingConfig {
		renew_every: Duration::from_secs(3600),
		..fast()
	});
	assert_eq!(until_settled(&staging, &rig).await, Status::Complete);
	assert!(rig.runner.patches.lock().unwrap().len() > 1);
	assert_eq!(rig.leases.0.load(Ordering::SeqCst), 1);

	let every = rig_again().await;
	let staging = Staging::new(fast());
	assert_eq!(until_settled(&staging, &every).await, Status::Complete);
	assert_eq!(
		every.leases.0.load(Ordering::SeqCst),
		every.runner.patches.lock().unwrap().len(),
		"an interval of zero extends after every accepted segment"
	);
}

async fn rig_again() -> Rig {
	rig().await
}

#[tokio::test]
async fn the_same_versions_share_one_job() {
	let rig = rig().await;
	rig.runner.failing.store(true, Ordering::SeqCst);
	let staging = Staging::new(StagingConfig {
		start_grace: Duration::ZERO,
		..fast()
	});
	let (a, b) = tokio::join!(
		staging.status(&rig.target, &rig.versions),
		staging.status(&rig.target, &rig.versions)
	);
	assert_eq!((a.unwrap(), b.unwrap()), (Status::Running, Status::Running));
	assert_eq!(staging.running_jobs(), 1);
	let other = Target {
		space: Uuid::from_u128(2),
		..rig.target.clone()
	};
	staging.status(&other, &rig.versions).await.unwrap();
	assert_eq!(staging.running_jobs(), 2, "another Space is another job");
}

#[tokio::test]
async fn a_finished_job_is_reported_to_every_reader() {
	let rig = rig().await;
	let staging = Staging::new(StagingConfig {
		start_grace: Duration::ZERO,
		..fast()
	});
	assert_eq!(until_settled(&staging, &rig).await, Status::Complete);
	let events = Arc::new(Mutex::new(Vec::new()));
	*rig.runner.events.lock().unwrap() = Some(events.clone());
	for reader in 1..=5 {
		assert_eq!(
			staging.status(&rig.target, &rig.versions).await.unwrap(),
			Status::Complete,
			"reader {reader} after the first"
		);
	}
	assert!(events.lock().unwrap().is_empty(), "{events:?}");
}

/// Reads must not keep an outcome: the Runner drops the files of an unused
/// Space in the end (#2794).
#[tokio::test]
async fn a_finished_job_expires_after_its_end_however_often_it_is_read() {
	let rig = rig().await;
	let staging = Staging::new(StagingConfig {
		finished_ttl: Duration::from_millis(300),
		..fast()
	});
	assert_eq!(until_settled(&staging, &rig).await, Status::Complete);
	rig.runner.blobs.lock().unwrap().clear();
	let lost = Instant::now();
	while rig.runner.blobs.lock().unwrap().len() < 3 {
		assert!(lost.elapsed() < Duration::from_secs(20), "never expired");
		staging.status(&rig.target, &rig.versions).await.unwrap();
		tokio::time::sleep(Duration::from_millis(10)).await;
	}
}

#[tokio::test]
async fn invalidating_reruns_a_finished_job_and_leaves_a_running_one_alone() {
	let rig = rig().await;
	let staging = Staging::new(fast());
	assert_eq!(until_settled(&staging, &rig).await, Status::Complete);
	rig.runner.blobs.lock().unwrap().clear();
	rig.runner.failing.store(true, Ordering::SeqCst);
	staging.invalidate(&rig.target, &rig.versions);
	let again = staging.status(&rig.target, &rig.versions).await.unwrap();
	assert_eq!(again, Status::Running);
	staging.invalidate(&rig.target, &rig.versions);
	assert_eq!(staging.running_jobs(), 1);
	rig.runner.failing.store(false, Ordering::SeqCst);
	assert_eq!(until_settled(&staging, &rig).await, Status::Complete);
	assert_eq!(rig.runner.blobs.lock().unwrap().len(), 3);
}

/// The waiting command learns the claim of its volume only after the outbox
/// placed the Pod, so its polls must leave the finished transfer to the outbox
/// (#2794).
#[tokio::test]
async fn a_command_waiting_for_its_claim_leaves_the_staged_base_to_the_outbox() {
	let rig = rig().await;
	let unclaimed = Some(ExecutionPodErrorCode::UnconfirmedLayerVolume);
	OutsideTx::test_root(async |outside| {
		let answer = rig.ensure_once_staged(outside, Caller::Command).await;
		assert_eq!(answer, unclaimed);
		// From here a second pass over the blobs takes longer than the grace of
		// a fresh job, as it does for a Space Base with many files.
		let events = Arc::new(Mutex::new(Vec::new()));
		*rig.runner.events.lock().unwrap() = Some(events.clone());
		for digest in rig.runner.blobs.lock().unwrap().keys() {
			let slow = [Duration::from_millis(1500); 2].into();
			let mut delays = rig.runner.head_delays.lock().unwrap();
			delays.insert(digest.clone(), slow);
		}
		let mut polls = Vec::new();
		for _ in 0..3 {
			polls.push(rig.ensure(outside, Caller::Command).await);
		}
		assert_eq!(
			rig.ensure(outside, Caller::Outbox).await,
			None,
			"the outbox places the Pod after the polls {polls:?}"
		);
		assert_eq!(polls, vec![unclaimed; 3]);
		assert!(events.lock().unwrap().is_empty(), "{events:?}");
		// The answer names the claim, and the command goes on.
		*rig.leases.3.lock().unwrap() = Some("claim-1".into());
		assert_eq!(rig.ensure(outside, Caller::Command).await, None);
	})
	.await;
}

/// Nobody asks the Runner about the files again while a finished job counts, so
/// the Runner's own refusal has to bring back the ones it lost (#2794).
#[tokio::test]
async fn an_ensure_refused_for_lost_files_makes_the_next_one_send_them_again() {
	let rig = rig().await;
	*rig.leases.3.lock().unwrap() = Some("claim-1".into());
	OutsideTx::test_root(async |outside| {
		for caller in [Caller::Command, Caller::Outbox] {
			assert_eq!(rig.ensure_once_staged(outside, caller).await, None);
			rig.runner.blobs.lock().unwrap().clear();
			assert_eq!(
				rig.ensure(outside, caller).await,
				Some(ExecutionPodErrorCode::PodUnavailable),
				"{caller:?}"
			);
			assert_eq!(rig.ensure_once_staged(outside, caller).await, None);
			assert_eq!(rig.runner.blobs.lock().unwrap().len(), 3, "{caller:?}");
		}
	})
	.await;
}

#[tokio::test]
async fn a_missing_blob_fails_the_job_with_its_cause() {
	let rig = rig().await;
	let staging = Staging::new(fast());
	let versions = vec![Version {
		digest: "a".repeat(64),
		size: 10,
	}];
	let mut outcome = None;
	for _ in 0..200 {
		match staging.status(&rig.target, &versions).await {
			Ok(Status::Running) => tokio::time::sleep(Duration::from_millis(10)).await,
			other => {
				outcome = Some(other);
				break;
			}
		}
	}
	assert!(
		matches!(outcome, Some(Err(Error::Upstream(_)))),
		"{outcome:?}"
	);
	assert_eq!(staging.running_jobs(), 0);
}

#[tokio::test]
async fn a_remote_endpoint_without_tls_is_refused() {
	let rig = rig().await;
	let staging = Staging::new(fast());
	let target = Target {
		endpoint: "http://runner.example.com".into(),
		..rig.target.clone()
	};
	assert!(matches!(
		staging.status(&target, &rig.versions).await,
		Err(Error::Invalid(_))
	));
}

#[tokio::test]
async fn a_blob_ending_on_a_segment_boundary_declares_its_length_with_the_last_full_segment() {
	let rig = rig().await;
	// The 16-byte file is exactly one segment.
	let file = digest_of(&rig.files[1]);
	let staging = Staging::new(fast());
	assert_eq!(until_settled(&staging, &rig).await, Status::Complete);
	let patches = rig.runner.patches.lock().unwrap();
	let mine: Vec<_> = patches.iter().filter(|p| p.0 == file).collect();
	assert_eq!(mine.len(), 1);
	assert_eq!((mine[0].1, mine[0].2, mine[0].3), (0, 16, true));
}

#[tokio::test]
async fn a_full_partial_with_no_declared_length_is_finished_by_an_empty_patch() {
	let rig = rig().await;
	let file = digest_of(&rig.files[0]);
	rig.runner.blobs.lock().unwrap().insert(
		file.clone(),
		Blob {
			data: rig.files[0].clone(),
			length: None,
		},
	);
	let staging = Staging::new(fast());
	assert_eq!(until_settled(&staging, &rig).await, Status::Complete);
	let patches = rig.runner.patches.lock().unwrap();
	let mine: Vec<_> = patches.iter().filter(|p| p.0 == file).collect();
	assert_eq!(mine.len(), 1);
	assert_eq!((mine[0].1, mine[0].2, mine[0].3), (40, 0, true));
}

#[tokio::test]
async fn zero_byte_file_is_staged_with_an_explicit_segment_length() {
	let rig = rig_with_files(vec![Vec::new()]).await;
	let staging = Staging::new(fast());
	assert_eq!(until_settled(&staging, &rig).await, Status::Complete);
	let file = digest_of(&[]);
	let blobs = rig.runner.blobs.lock().unwrap();
	assert_eq!(blobs[&file].length, Some(0));
	assert!(blobs[&file].data.is_empty());
}

#[tokio::test]
async fn a_verified_cache_hit_restarts_the_stall_window_without_a_patch() {
	let rig = rig().await;
	let file = digest_of(&rig.files[0]);
	rig.runner.blobs.lock().unwrap().insert(
		file.clone(),
		Blob {
			data: rig.files[0].clone(),
			length: Some(rig.files[0].len() as u64),
		},
	);
	let mut worker = Worker::new(
		fast(),
		rig.target.clone(),
		rig.target.endpoint.trim_end_matches('/').to_owned(),
		rig.versions.clone(),
	);
	worker.last_progress = Instant::now() - Duration::from_secs(10);
	let before = Instant::now();
	assert!(worker.upload(file.parse().unwrap()).await.is_ok());
	assert!(worker.last_progress >= before);
	assert!(rig.runner.patches.lock().unwrap().is_empty());
}

#[tokio::test]
async fn independent_registries_send_each_blob_offset_only_once() {
	let rig = rig().await;
	let a = Staging::new(fast());
	let b = Staging::new(fast());
	let outcomes = tokio::join!(until_settled(&a, &rig), until_settled(&b, &rig));
	assert_eq!(outcomes, (Status::Complete, Status::Complete));
	let patches = rig.runner.patches.lock().unwrap();
	assert!(!patches.is_empty());
	let mut seen = BTreeSet::new();
	for (digest, offset, _, _) in patches.iter() {
		assert!(
			seen.insert((digest, offset)),
			"duplicate PATCH at {digest}:{offset}"
		);
	}
	assert!(rig.leases.1.lock().unwrap().is_empty());
}

struct DelayedBlobStore {
	inner: Arc<dyn BlobStore>,
	delay: Duration,
	delay_digest: Option<String>,
	opens_by_digest: Mutex<HashMap<String, usize>>,
}

impl DelayedBlobStore {
	fn new(inner: Arc<dyn BlobStore>, delay: Duration, delay_digest: Option<String>) -> Self {
		Self {
			inner,
			delay,
			delay_digest,
			opens_by_digest: Mutex::new(HashMap::new()),
		}
	}

	fn opens(&self, digest: &str) -> usize {
		self.opens_by_digest
			.lock()
			.unwrap()
			.get(digest)
			.copied()
			.unwrap_or(0)
	}
}

#[async_trait::async_trait]
impl BlobStore for DelayedBlobStore {
	async fn put_if_absent(
		&self,
		tenant: &str,
		digest: Digest,
		size: u64,
		data: aidash_application::ports::blob_store::BlobReader,
	) -> Result<aidash_application::ports::blob_store::PutResult> {
		self.inner.put_if_absent(tenant, digest, size, data).await
	}

	async fn get(
		&self,
		tenant: &str,
		digest: Digest,
		range: Option<std::ops::Range<u64>>,
	) -> Result<Option<aidash_application::ports::blob_store::BlobReader>> {
		let key = digest.to_string();
		*self
			.opens_by_digest
			.lock()
			.unwrap()
			.entry(key.clone())
			.or_default() += 1;
		if !self.delay.is_zero()
			&& self
				.delay_digest
				.as_ref()
				.is_none_or(|target| target == &key)
		{
			tokio::time::sleep(self.delay).await;
		}
		self.inner.get(tenant, digest, range).await
	}

	async fn exists(&self, tenant: &str, digest: Digest) -> Result<bool> {
		self.inner.exists(tenant, digest).await
	}

	async fn delete(&self, tenant: &str, digest: Digest) -> Result<()> {
		self.inner.delete(tenant, digest).await
	}

	async fn delete_tenant(&self, tenant: &str) -> Result<()> {
		self.inner.delete_tenant(tenant).await
	}

	async fn put_if_absent_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		size: u64,
		generation: aidash_application::ports::blob_store::StorageGeneration,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> Result<aidash_application::ports::blob_store::PutResult> {
		self.inner
			.put_if_absent_at(io, tenant, digest, size, generation, input)
			.await
	}

	async fn get_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: aidash_application::ports::blob_store::StorageGeneration,
		range: Option<std::ops::Range<u64>>,
	) -> Result<Option<aidash_application::ports::blob_store::BlobReader>> {
		self.inner
			.get_at(io, tenant, digest, generation, range)
			.await
	}

	async fn exists_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: aidash_application::ports::blob_store::StorageGeneration,
	) -> Result<bool> {
		self.inner.exists_at(io, tenant, digest, generation).await
	}

	async fn delete_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: aidash_application::ports::blob_store::StorageGeneration,
	) -> Result<()> {
		self.inner.delete_at(io, tenant, digest, generation).await
	}

	async fn stage_stream_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> Result<aidash_application::ports::blob_store::StagedBlob> {
		self.inner.stage_stream_at(io, tenant, input).await
	}

	async fn publish_staged_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		staged: aidash_application::ports::blob_store::StagedBlob,
		generation: aidash_application::ports::blob_store::StorageGeneration,
	) -> Result<aidash_application::ports::blob_store::PutResult> {
		self.inner.publish_staged_at(io, staged, generation).await
	}

	async fn abort_staged_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		staged: aidash_application::ports::blob_store::StagedBlob,
	) -> Result<()> {
		self.inner.abort_staged_at(io, staged).await
	}
}

#[tokio::test]
async fn slow_source_preparation_past_claim_ttl_completes_without_discarding_segment() {
	let mut rig = rig_with_files(vec![vec![5; 12]]).await;
	let manifest_digest = rig.versions[0].digest.clone();
	let file_digest = digest_of(&rig.files[0]);
	let delayed = Arc::new(DelayedBlobStore::new(
		rig.target.blobs.clone(),
		Duration::from_millis(800),
		None,
	));
	rig.target.blobs = delayed.clone();
	let events = Arc::new(Mutex::new(Vec::new()));
	*rig.runner.events.lock().unwrap() = Some(events.clone());
	{
		let mut cfg = rig.leases.2.lock().unwrap();
		// Open still outlives the claim; leave room for real loopback HTTP requests.
		cfg.ttl = Duration::from_millis(600);
		cfg.events = Some(events.clone());
	}
	let staging = Staging::new(StagingConfig {
		request_timeout: Duration::from_millis(300),
		stall_after: Duration::from_secs(4),
		..fast()
	});
	assert_eq!(
		until_settled(&staging, &rig).await,
		Status::Complete,
		"claim events: {:?}",
		events.lock().unwrap()
	);
	// Prove actual expiry and reacquisition rather than merely allowing slower I/O.
	let log = events.lock().unwrap();
	for digest in [&manifest_digest, &file_digest] {
		assert!(log.contains(&format!("renew:{digest}:none")), "{log:?}");
		let take = format!("take:{digest}");
		assert!(log.iter().filter(|e| *e == &take).count() >= 2, "{log:?}");
	}
	drop(log);
	// Manifest is opened once for `read_manifest` discovery and once for staging transfer;
	// the file blob is opened once for staging transfer (neither is reopened after claim expiry).
	assert_eq!(
		delayed.opens(&manifest_digest),
		2,
		"{:?}",
		events.lock().unwrap()
	);
	assert_eq!(
		delayed.opens(&file_digest),
		1,
		"{:?}",
		events.lock().unwrap()
	);
	let blobs = rig.runner.blobs.lock().unwrap();
	let staged_manifest = &blobs[&manifest_digest];
	assert_eq!(staged_manifest.length, Some(rig.versions[0].size));
	assert_eq!(digest_of(&staged_manifest.data), manifest_digest);
	assert_eq!(blobs[&file_digest].data, rig.files[0]);
}

#[tokio::test]
async fn reacquisition_head_consuming_lease_requires_post_head_renew_before_patch() {
	let mut rig = rig_with_files(vec![vec![11; 12]]).await;
	let manifest_digest = rig.versions[0].digest.clone();
	let file_digest = digest_of(&rig.files[0]);
	// Pre-stage the manifest so only the file blob exercises the claim lifecycle.
	let mut manifest_bytes = Vec::new();
	rig.target
		.blobs
		.get("acme", manifest_digest.parse().unwrap(), None)
		.await
		.unwrap()
		.unwrap()
		.read_to_end(&mut manifest_bytes)
		.await
		.unwrap();
	rig.runner.blobs.lock().unwrap().insert(
		manifest_digest.clone(),
		Blob {
			data: manifest_bytes,
			length: Some(rig.versions[0].size),
		},
	);
	let events = Arc::new(Mutex::new(Vec::new()));
	*rig.runner.events.lock().unwrap() = Some(events.clone());
	// Initial upload HEAD (0 ms), send_blob HEAD (0 ms), reacquisition HEAD (200 ms).
	rig.runner.head_delays.lock().unwrap().insert(
		file_digest.clone(),
		std::collections::VecDeque::from([
			Duration::ZERO,
			Duration::ZERO,
			Duration::from_millis(200),
		]),
	);
	rig.target.blobs = Arc::new(DelayedBlobStore::new(
		rig.target.blobs.clone(),
		Duration::from_millis(250),
		Some(file_digest.clone()),
	));
	{
		let mut cfg = rig.leases.2.lock().unwrap();
		// First Take (100 ms) expires during the 250 ms open; reacquisition Take returns 450 ms,
		// leaving ~250 ms (< 420 ms min_patch_lease) after the 200 ms HEAD.
		cfg.take_ttls = std::collections::VecDeque::from([
			Duration::from_millis(100),
			Duration::from_millis(450),
		]);
		cfg.ttl = Duration::from_millis(600);
		cfg.events = Some(events.clone());
	}
	let staging = Staging::new(StagingConfig {
		request_timeout: Duration::from_millis(400),
		claim_safety_margin: Duration::from_millis(20),
		stall_after: Duration::from_secs(3),
		..fast()
	});
	assert_eq!(until_settled(&staging, &rig).await, Status::Complete);
	assert_eq!(
		rig.runner.blobs.lock().unwrap()[&file_digest].data,
		rig.files[0]
	);
	let log = events.lock().unwrap().clone();
	let take_event = format!("take:{file_digest}");
	let head_event = format!("head:{file_digest}");
	let renew_ok_event = format!("renew:{file_digest}:ok");
	let patch_start_event = format!("patch_start:{file_digest}");
	let take_positions: Vec<usize> = log
		.iter()
		.enumerate()
		.filter_map(|(idx, entry)| (entry == &take_event).then_some(idx))
		.collect();
	assert!(
		take_positions.len() >= 2,
		"expected initial + reacquisition Take: {log:?}"
	);
	let reacquire_take = take_positions[1];
	let tail = &log[reacquire_take..];
	let head_idx = tail
		.iter()
		.position(|entry| entry == &head_event)
		.expect("reacquisition HEAD recorded");
	let renew_idx = tail
		.iter()
		.enumerate()
		.skip(head_idx + 1)
		.find_map(|(idx, entry)| (entry == &renew_ok_event).then_some(idx))
		.unwrap_or_else(|| panic!("post-HEAD Renew must succeed before PATCH: {log:?}"));
	let patch_idx = tail
		.iter()
		.position(|entry| entry == &patch_start_event)
		.expect("PATCH recorded");
	assert!(
		head_idx < renew_idx && renew_idx < patch_idx,
		"PATCH must wait for a fresh full Renew after slow HEAD: {tail:?}"
	);
}

#[tokio::test]
async fn reacquisition_head_expiry_with_competing_owner_emits_no_simultaneous_patch() {
	let mut rig = rig_with_files(vec![vec![13; 12]]).await;
	let manifest_digest = rig.versions[0].digest.clone();
	let file_digest = digest_of(&rig.files[0]);
	let fast_blobs = rig.target.blobs.clone();
	let mut manifest_bytes = Vec::new();
	fast_blobs
		.get("acme", manifest_digest.parse().unwrap(), None)
		.await
		.unwrap()
		.unwrap()
		.read_to_end(&mut manifest_bytes)
		.await
		.unwrap();
	rig.runner.blobs.lock().unwrap().insert(
		manifest_digest.clone(),
		Blob {
			data: manifest_bytes,
			length: Some(rig.versions[0].size),
		},
	);
	let (reacquired_tx, mut reacquired_rx) = watch::channel(false);
	let (patch_started_tx, patch_started_rx) = watch::channel(false);
	*rig.runner.patch_started.lock().unwrap() = Some(patch_started_tx);
	*rig.runner.patch_delay.lock().unwrap() = Duration::from_millis(100);
	rig.runner.head_delays.lock().unwrap().insert(
		file_digest.clone(),
		std::collections::VecDeque::from([
			Duration::ZERO,
			Duration::ZERO,
			Duration::from_millis(290),
		]),
	);
	rig.target.blobs = Arc::new(DelayedBlobStore::new(
		fast_blobs.clone(),
		Duration::from_millis(110),
		Some(file_digest.clone()),
	));
	{
		let mut cfg = rig.leases.2.lock().unwrap();
		// Worker A takes 70 ms (expires during 110 ms open), then reacquires for 350 ms;
		// after its 290 ms HEAD, its post-HEAD Renew waits until competitor B takes over
		// upon expiry and enters PATCH, proving A does not emit a simultaneous body.
		cfg.take_ttls = std::collections::VecDeque::from([
			Duration::from_millis(70),
			Duration::from_millis(350),
		]);
		cfg.ttl = Duration::from_millis(600);
		cfg.take_notify_at = Some((2, reacquired_tx));
		cfg.renew_wait_once = Some(patch_started_rx);
	}
	let competitor_target = Target {
		blobs: fast_blobs,
		..rig.target.clone()
	};
	let competitor_versions = rig.versions.clone();
	let competitor = tokio::spawn(async move {
		reacquired_rx.wait_for(|taken| *taken).await.unwrap();
		// Wait until worker A's 350 ms reacquisition claim expires, then take and PATCH.
		tokio::time::sleep(Duration::from_millis(370)).await;
		let staging = Staging::new(StagingConfig {
			request_timeout: Duration::from_millis(300),
			claim_safety_margin: Duration::from_millis(20),
			stall_after: Duration::from_secs(3),
			..fast()
		});
		for _ in 0..400 {
			let status = staging
				.status(&competitor_target, &competitor_versions)
				.await
				.unwrap();
			if status != Status::Running {
				return status;
			}
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
		panic!("competitor staging never settled");
	});
	let staging = Staging::new(StagingConfig {
		request_timeout: Duration::from_millis(300),
		claim_safety_margin: Duration::from_millis(20),
		stall_after: Duration::from_secs(3),
		..fast()
	});
	let (status_a, status_b) = tokio::join!(until_settled(&staging, &rig), competitor);
	assert_eq!(status_a, Status::Complete);
	assert_eq!(status_b.unwrap(), Status::Complete);
	assert_eq!(
		rig.runner.max_in_flight_patches.load(Ordering::SeqCst),
		1,
		"competing replicas must never send PATCH bodies simultaneously"
	);
	let file_patches: Vec<_> = rig
		.runner
		.patches
		.lock()
		.unwrap()
		.iter()
		.filter(|p| p.0 == file_digest)
		.cloned()
		.collect();
	assert_eq!(file_patches.len(), 1, "only the winning owner sends PATCH");
	assert_eq!(
		rig.runner.blobs.lock().unwrap()[&file_digest].data,
		rig.files[0]
	);
}

#[tokio::test]
async fn insufficient_remaining_lease_refuses_patch_before_sending() {
	let rig = rig_with_files(vec![vec![9; 12]]).await;
	{
		let mut cfg = rig.leases.2.lock().unwrap();
		// Claim stays valid (60 s), so Take cannot replace it, while Renew returns only 20 ms
		// (< request_timeout 100 ms + safety margin).
		cfg.ttl = Duration::from_secs(60);
		cfg.renew_override = Some(Duration::from_millis(20));
	}
	let staging = Staging::new(StagingConfig {
		request_timeout: Duration::from_millis(100),
		stall_after: Duration::from_millis(120),
		..fast()
	});
	assert_eq!(until_settled(&staging, &rig).await, Status::Stalled);
	assert!(rig.runner.patches.lock().unwrap().is_empty());
}

#[tokio::test]
async fn blocked_claim_take_renew_and_release_respect_progress_deadline() {
	// 1. Blocked Take stalls within stall_after with zero source opens / PATCHes.
	let mut take_rig = rig_with_files(vec![vec![3; 12]]).await;
	let opens = Arc::new(DelayedBlobStore::new(
		take_rig.target.blobs.clone(),
		Duration::ZERO,
		None,
	));
	take_rig.target.blobs = opens.clone();
	take_rig.leases.2.lock().unwrap().take_delay = Duration::from_secs(5);
	let staging = Staging::new(StagingConfig {
		request_timeout: Duration::from_millis(50),
		stall_after: Duration::from_millis(120),
		..fast()
	});
	let started = Instant::now();
	assert_eq!(until_settled(&staging, &take_rig).await, Status::Stalled);
	assert!(started.elapsed() < Duration::from_secs(2));
	// Only the manifest was opened for discovery before Take blocked on the first blob.
	assert_eq!(opens.opens(&take_rig.versions[0].digest), 1);
	assert_eq!(opens.opens(&digest_of(&take_rig.files[0])), 0);
	assert!(take_rig.runner.patches.lock().unwrap().is_empty());

	// 2. Blocked Renew stalls within stall_after with zero PATCHes.
	let renew_rig = rig_with_files(vec![vec![4; 12]]).await;
	renew_rig.leases.2.lock().unwrap().renew_delay = Duration::from_secs(5);
	let staging = Staging::new(StagingConfig {
		request_timeout: Duration::from_millis(50),
		stall_after: Duration::from_millis(120),
		..fast()
	});
	let started = Instant::now();
	assert_eq!(until_settled(&staging, &renew_rig).await, Status::Stalled);
	assert!(started.elapsed() < Duration::from_secs(2));
	assert!(renew_rig.runner.patches.lock().unwrap().is_empty());

	// 3. Blocked Release after confirmed final PATCH still completes promptly with verified bytes.
	let release_rig = rig_with_files(vec![vec![6; 12]]).await;
	release_rig.leases.2.lock().unwrap().release_delay = Duration::from_secs(5);
	let staging = Staging::new(StagingConfig {
		request_timeout: Duration::from_millis(50),
		stall_after: Duration::from_secs(2),
		claim_release_timeout: Duration::from_millis(60),
		..fast()
	});
	let started = Instant::now();
	assert_eq!(
		until_settled(&staging, &release_rig).await,
		Status::Complete
	);
	assert!(started.elapsed() < Duration::from_secs(2));
	let file = digest_of(&release_rig.files[0]);
	assert_eq!(
		release_rig.runner.blobs.lock().unwrap()[&file].data,
		release_rig.files[0]
	);
}
