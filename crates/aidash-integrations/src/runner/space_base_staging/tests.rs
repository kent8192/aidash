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

struct ClaimBehavior {
	ttl: Duration,
	renew_override: Option<Duration>,
	take_delay: Duration,
	renew_delay: Duration,
	release_delay: Duration,
}

impl Default for ClaimBehavior {
	fn default() -> Self {
		Self {
			ttl: Duration::from_secs(60),
			renew_override: None,
			take_delay: Duration::ZERO,
			renew_delay: Duration::ZERO,
			release_delay: Duration::ZERO,
		}
	}
}

#[derive(Default)]
struct Leases(
	AtomicUsize,
	Mutex<HashMap<String, (Uuid, Instant)>>,
	Mutex<ClaimBehavior>,
);

#[async_trait::async_trait]
impl TaskPodDirectory for Leases {
	async fn staging_claim(
		&self,
		claim: &StagingClaim,
		action: StagingAction,
	) -> Result<Option<Duration>> {
		let (ttl, renew_override, delay) = {
			let cfg = self.2.lock().unwrap();
			let delay = match action {
				StagingAction::Take => cfg.take_delay,
				StagingAction::Renew => cfg.renew_delay,
				StagingAction::Release => cfg.release_delay,
			};
			(cfg.ttl, cfg.renew_override, delay)
		};
		if !delay.is_zero() {
			tokio::time::sleep(delay).await;
		}
		let mut owners = self.1.lock().unwrap();
		let key = claim.digest.to_string();
		let now = Instant::now();
		let current = owners.get(&key).copied();
		Ok(match action {
			StagingAction::Take => {
				if current.is_none_or(|(_, until)| until <= now) {
					owners.insert(key, (claim.owner, now + ttl));
					Some(ttl)
				} else {
					None
				}
			}
			StagingAction::Renew => {
				if current.is_some_and(|(owner, until)| owner == claim.owner && until > now) {
					let granted = renew_override.unwrap_or(ttl);
					owners.insert(key, (claim.owner, now + granted));
					Some(granted)
				} else {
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
		claim_release_timeout: Duration::from_millis(80),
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

struct DelayedBlobStore {
	inner: Arc<dyn BlobStore>,
	delay: Duration,
	opens: AtomicUsize,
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
		self.opens.fetch_add(1, Ordering::SeqCst);
		tokio::time::sleep(self.delay).await;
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
	let delayed = Arc::new(DelayedBlobStore {
		inner: rig.target.blobs.clone(),
		delay: Duration::from_millis(140),
		opens: AtomicUsize::new(0),
	});
	rig.target.blobs = delayed.clone();
	// Claim expires at 90 ms while a single source open takes 140 ms (still under 1500 ms stall).
	rig.leases.2.lock().unwrap().ttl = Duration::from_millis(90);
	let staging = Staging::new(StagingConfig {
		request_timeout: Duration::from_millis(30),
		stall_after: Duration::from_millis(1500),
		..fast()
	});
	assert_eq!(until_settled(&staging, &rig).await, Status::Complete);
	// Manifest + 1 file = 2 blob opens total (never discarded and reopened on claim expiry).
	assert_eq!(delayed.opens.load(Ordering::SeqCst), 2);
	let file = digest_of(&rig.files[0]);
	assert_eq!(rig.runner.blobs.lock().unwrap()[&file].data, rig.files[0]);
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
	let opens = Arc::new(DelayedBlobStore {
		inner: take_rig.target.blobs.clone(),
		delay: Duration::ZERO,
		opens: AtomicUsize::new(0),
	});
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
	// Only the manifest was opened before Take blocked on the first file.
	assert_eq!(opens.opens.load(Ordering::SeqCst), 1);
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
