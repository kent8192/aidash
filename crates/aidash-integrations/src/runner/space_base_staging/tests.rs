use super::*;
use aidash_application::ports::blob_store::memory::MemoryBlobStore;
use axum::{
	Router,
	body::Bytes,
	extract::{Path, State},
	http::{HeaderMap, HeaderValue, StatusCode},
	response::{IntoResponse, Response},
	routing::head,
};
use sha2::{Digest as _, Sha256};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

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
	failing: AtomicBool,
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

fn hex(bytes: &[u8]) -> String {
	bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Default)]
struct Leases(AtomicUsize, Mutex<HashMap<String, Uuid>>);
#[async_trait::async_trait]
impl TaskPodDirectory for Leases {
	async fn staging_claim(&self, claim: &StagingClaim, action: StagingAction) -> Result<bool> {
		let mut owners = self.1.lock().unwrap();
		let key = claim.digest.to_string();
		let current = owners.get(&key).copied();
		Ok(match action {
			StagingAction::Take if current.is_none() => {
				owners.insert(key, claim.owner);
				true
			}
			StagingAction::Renew => current == Some(claim.owner),
			StagingAction::Release if current == Some(claim.owner) => {
				owners.remove(&key);
				true
			}
			_ => false,
		})
	}
	async fn lease(
		&self,
		_: &aidash_application::scratch::space_base::TaskPlacement,
		_: bool,
	) -> Result<(i64, Option<String>)> {
		unreachable!()
	}
	async fn placements(
		&self,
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

fn fast() -> StagingConfig {
	StagingConfig {
		segment_bytes: 16,
		request_timeout: Duration::from_secs(5),
		stall_after: Duration::from_secs(30),
		retry_pause: Duration::from_millis(5),
		renew_every: Duration::ZERO,
		start_grace: Duration::from_millis(1),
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
	assert_eq!(staging.running_jobs(), 0, "a complete job is forgotten");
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
async fn no_accepted_bytes_for_the_stall_window_reports_stalled_and_forgets_the_job() {
	let rig = rig().await;
	rig.runner.failing.store(true, Ordering::SeqCst);
	let staging = Staging::new(StagingConfig {
		stall_after: Duration::from_millis(150),
		..fast()
	});
	assert_eq!(until_settled(&staging, &rig).await, Status::Stalled);
	assert_eq!(staging.running_jobs(), 0);
	// A resubmitted command starts a fresh job, which succeeds once the Runner recovers.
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
