//! Background Space Base staging over the tus 1.0 core protocol (ADR 0195).
//!
//! The server is the sender and the Runner the receiver of
//! `/v3/spaces/{space}/base/blobs/{digest}`. One job per (endpoint, Tenant,
//! Space, version digest set) runs outside the processing sweep; the sweep only
//! asks for its status. A segment the Runner accepts extends the provisioning
//! leases of the Space's Task Pods, so a large blob never outlasts them.
use aidash_application::{
	Error, Result,
	ports::blob_store::BlobStore,
	scratch::space_base::{StagingAction, StagingClaim, TaskPodDirectory, read_manifest},
};
use aidash_domain::{
	capabilities::Digest,
	scratch::{execution_pod::RENEW_INTERVAL, space_base::SpaceBaseManifest},
};
use std::{
	collections::{BTreeSet, HashMap},
	sync::{Arc, Mutex, OnceLock},
	time::Duration,
};
use tokio::{io::AsyncReadExt as _, sync::watch, time::Instant};
use uuid::Uuid;

const TUS_VERSION: &str = "1.0.0";
const OFFSET_STREAM: &str = "application/offset+octet-stream";

/// Timings of one staging job. Tests shorten them.
#[derive(Clone, Copy, Debug)]
pub(super) struct StagingConfig {
	/// Raw bytes of one PATCH (16 MiB).
	pub segment_bytes: u64,
	/// One request must finish within this (30 s).
	pub request_timeout: Duration,
	/// No accepted byte for this long is a stall: three 30 s windows.
	pub stall_after: Duration,
	/// Pause before the next attempt after a request failed or was refused.
	pub retry_pause: Duration,
	/// At most one lease extension per this interval.
	pub renew_every: Duration,
	/// A new job may finish within this, so an already staged Space Base does not
	/// cost the sweep an extra round.
	pub start_grace: Duration,
	/// Best-effort bound for releasing a Space Base claim once the transfer ends.
	pub claim_release_timeout: Duration,
	/// Safety margin kept between a PATCH request bound and conservative local
	/// claim expiry so no competing replica can take over mid-PATCH.
	pub claim_safety_margin: Duration,
	/// How long a job's outcome counts after the job ended (600 s). The outbox
	/// asks at least once a minute. The Runner drops the files of an unused
	/// Space after 3600 s, more than this and the 1900 s an ensure may take.
	pub finished_ttl: Duration,
}

impl Default for StagingConfig {
	fn default() -> Self {
		Self {
			segment_bytes: 16 << 20,
			request_timeout: Duration::from_secs(30),
			stall_after: Duration::from_secs(90),
			retry_pause: Duration::from_secs(2),
			renew_every: RENEW_INTERVAL.to_std().expect("positive interval"),
			start_grace: Duration::from_secs(1),
			claim_release_timeout: Duration::from_secs(2),
			claim_safety_margin: Duration::from_secs(2),
			finished_ttl: Duration::from_secs(600),
		}
	}
}

/// Where and for whom one Space Base goes.
#[derive(Clone)]
pub(super) struct Target {
	pub endpoint: String,
	pub tls: super::RunnerTls,
	pub tenant: String,
	pub space: Uuid,
	pub blobs: Arc<dyn BlobStore>,
	pub directory: Option<Arc<dyn TaskPodDirectory>>,
}

/// A Space Base version manifest to stage, with its size.
#[derive(Clone, Debug)]
pub(super) struct Version {
	pub digest: String,
	pub size: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Status {
	Complete,
	Running,
	Stalled,
}

/// Why a job ended without staging everything.
#[derive(Clone, Debug)]
enum Stop {
	LostClaim,
	Stalled,
	Failed(String),
}

/// How a job ended, and when.
#[derive(Clone, Debug)]
struct Ended {
	at: Instant,
	result: std::result::Result<(), Stop>,
}

/// The Runner, Tenant, Space and set of versions of one job.
type Key = (String, String, Uuid, BTreeSet<String>);

fn key(target: &Target, versions: &[Version]) -> Key {
	(
		target.endpoint.trim_end_matches('/').to_owned(),
		target.tenant.clone(),
		target.space,
		versions.iter().map(|v| v.digest.clone()).collect(),
	)
}

pub(super) struct Staging {
	config: StagingConfig,
	/// `None` while the job runs.
	jobs: Mutex<HashMap<Key, watch::Receiver<Option<Ended>>>>,
}

/// The process-wide registry: every Runner client of this process shares it.
pub(super) fn global() -> &'static Staging {
	static GLOBAL: OnceLock<Staging> = OnceLock::new();
	GLOBAL.get_or_init(|| Staging::new(StagingConfig::default()))
}

impl Staging {
	pub(super) fn new(config: StagingConfig) -> Self {
		Self {
			config,
			jobs: Mutex::new(HashMap::new()),
		}
	}

	/// Start the job for these versions if none runs, and report its state.
	///
	/// A `Complete` job answers every reader until `finished_ttl` after its end.
	/// The command that waits for its Pod asks far more often than the outbox,
	/// which has to place that Pod first (#2794). A `Stalled` or failed job is
	/// forgotten as it is reported, so the next call starts a fresh one.
	pub(super) async fn status(&self, target: &Target, versions: &[Version]) -> Result<Status> {
		target.tls.client(&target.endpoint).await?;
		let key = key(target, versions);
		let (mut job, fresh) = {
			let mut jobs = self.jobs.lock().expect("staging registry");
			jobs.retain(|_, job| {
				job.borrow()
					.as_ref()
					.is_none_or(|ended| ended.at.elapsed() < self.config.finished_ttl)
			});
			if let Some(job) = jobs.get(&key) {
				(job.clone(), false)
			} else {
				let (sender, job) = watch::channel(None);
				let worker = Worker::new(
					self.config,
					target.clone(),
					key.0.clone(),
					versions.to_vec(),
				);
				tokio::spawn(async move {
					let result = worker.run().await;
					let _ = sender.send(Some(Ended {
						at: Instant::now(),
						result,
					}));
				});
				jobs.insert(key.clone(), job.clone());
				(job, true)
			}
		};
		if fresh {
			let _ =
				tokio::time::timeout(self.config.start_grace, job.wait_for(Option::is_some)).await;
		}
		let Some(ended) = job.borrow().clone() else {
			return Ok(Status::Running);
		};
		let outcome = match ended.result {
			Ok(()) => return Ok(Status::Complete),
			Err(Stop::Stalled | Stop::LostClaim) => Ok(Status::Stalled),
			Err(Stop::Failed(message)) => Err(Error::upstream(
				aidash_application::upstream::Service::Runner,
				"stage Space Base",
				message,
			)),
		};
		let mut jobs = self.jobs.lock().expect("staging registry");
		if jobs.get(&key).is_some_and(|known| known.same_channel(&job)) {
			jobs.remove(&key);
		}
		outcome
	}

	/// Forget a `Complete` job, because the Runner may no longer hold its files:
	/// the next call checks every blob again. Any other job stays.
	pub(super) fn invalidate(&self, target: &Target, versions: &[Version]) {
		let key = key(target, versions);
		let mut jobs = self.jobs.lock().expect("staging registry");
		if jobs
			.get(&key)
			.is_some_and(|job| job.borrow().as_ref().is_some_and(|end| end.result.is_ok()))
		{
			jobs.remove(&key);
		}
	}

	#[cfg(test)]
	pub(super) fn running_jobs(&self) -> usize {
		let jobs = self.jobs.lock().expect("staging registry");
		jobs.values().filter(|job| job.borrow().is_none()).count()
	}
}

/// The transport rule of every Runner route: TLS, loopback or a cluster Service.
struct Head {
	offset: u64,
	length: Option<u64>,
}

/// An open blob reader at a known position, with at most one byte read ahead.
struct Source {
	reader: aidash_application::ports::blob_store::BlobReader,
	/// Offset of the next byte this source will hand out.
	position: u64,
	peeked: Option<u8>,
}

struct ClaimLease<'a> {
	directory: &'a dyn TaskPodDirectory,
	claim: &'a StagingClaim,
	renew_at: Instant,
	expires_at: Instant,
}

impl Source {
	/// Up to `want` bytes, and whether the end of the blob was reached. With
	/// `look_ahead`, one byte beyond a full segment tells an exact boundary.
	async fn segment(
		&mut self,
		want: u64,
		look_ahead: bool,
		worker: &Worker,
		lease: &mut Option<ClaimLease<'_>>,
	) -> std::result::Result<(Vec<u8>, bool), Stop> {
		let want = usize::try_from(want).map_err(|_| Stop::Failed("segment too large".into()))?;
		let mut body = Vec::with_capacity(want);
		body.extend(self.peeked.take());
		let mut chunk = vec![0; 1 << 20];
		while body.len() < want {
			worker.maybe_renew_claim(lease).await?;
			let room = (want - body.len()).min(chunk.len());
			let count = tokio::time::timeout_at(
				worker.stall_deadline(),
				self.reader.read(&mut chunk[..room]),
			)
			.await
			.map_err(|_| Stop::Stalled)?
			.map_err(|e| Stop::Failed(e.to_string()))?;
			if count == 0 {
				self.position += body.len() as u64;
				return Ok((body, true));
			}
			body.extend_from_slice(&chunk[..count]);
		}
		let mut end = false;
		if look_ahead {
			worker.maybe_renew_claim(lease).await?;
			let mut one = [0u8; 1];
			match tokio::time::timeout_at(worker.stall_deadline(), self.reader.read(&mut one))
				.await
				.map_err(|_| Stop::Stalled)?
				.map_err(|e| Stop::Failed(e.to_string()))?
			{
				0 => end = true,
				_ => self.peeked = Some(one[0]),
			}
		}
		self.position += body.len() as u64;
		Ok((body, end))
	}
}

struct Worker {
	config: StagingConfig,
	target: Target,
	base: String,
	versions: Vec<Version>,

	last_progress: Instant,
	furthest_offset: Option<u64>,
	last_extend: Option<Instant>,
}

impl Worker {
	fn new(config: StagingConfig, target: Target, base: String, versions: Vec<Version>) -> Self {
		Self {
			config,
			target,
			base,
			versions,
			last_progress: Instant::now(),
			furthest_offset: None,
			last_extend: None,
		}
	}

	async fn run(mut self) -> std::result::Result<(), Stop> {
		let mut blobs = BTreeSet::new();
		for version in self.versions.clone() {
			let digest: Digest = version
				.digest
				.parse()
				.map_err(|_| Stop::Failed("invalid Space Base digest".into()))?;
			if version.size == 2 {
				// The canonical empty manifest has no files. Validate its content address.
				SpaceBaseManifest::read(b"{}", digest).map_err(|e| Stop::Failed(e.to_string()))?;
				continue;
			}
			let manifest = tokio::time::timeout_at(
				self.last_progress + self.config.stall_after,
				read_manifest(
					self.target.blobs.as_ref(),
					&self.target.tenant,
					digest,
					version.size,
				),
			)
			.await
			.map_err(|_| Stop::Stalled)?
			.map_err(|e| Stop::Failed(e.to_string()))?;
			blobs.insert(digest.to_string());
			blobs.extend(manifest.files().map(|(_, d)| d.to_string()));
		}
		for hash in blobs {
			let digest = hash
				.parse()
				.map_err(|_| Stop::Failed("invalid file digest".into()))?;
			self.upload(digest).await?;
		}
		Ok(())
	}

	fn stall_deadline(&self) -> Instant {
		self.last_progress + self.config.stall_after
	}

	/// Minimum conservative lease duration required before starting one bounded
	/// PATCH request so no competing replica can take over mid-request.
	fn min_patch_lease(&self) -> Duration {
		self.config.request_timeout + self.config.claim_safety_margin
	}

	fn check_stall(&self) -> std::result::Result<(), Stop> {
		if self.last_progress.elapsed() >= self.config.stall_after {
			return Err(Stop::Stalled);
		}
		Ok(())
	}

	async fn claim_action(
		&self,
		directory: &dyn TaskPodDirectory,
		claim: &StagingClaim,
		action: StagingAction,
	) -> std::result::Result<Option<Duration>, Stop> {
		self.check_stall()?;
		tokio::time::timeout_at(
			self.stall_deadline(),
			directory.staging_claim(claim, action),
		)
		.await
		.map_err(|_| Stop::Stalled)?
		.map_err(|e| Stop::Failed(e.to_string()))
	}

	async fn maybe_renew_claim(
		&self,
		lease: &mut Option<ClaimLease<'_>>,
	) -> std::result::Result<(), Stop> {
		let Some(active) = lease.as_mut() else {
			return Ok(());
		};
		if Instant::now() < active.renew_at {
			return Ok(());
		}
		if let Some(remaining) = self
			.claim_action(active.directory, active.claim, StagingAction::Renew)
			.await?
		{
			let now = Instant::now();
			active.expires_at = now + remaining;
			active.renew_at = now + remaining / 2;
		} else {
			// Defer ownership resolution to the pre-PATCH gate so any bytes
			// already prepared can still be revalidated if no peer took over.
			active.expires_at = Instant::now();
			active.renew_at = self.stall_deadline();
		}
		Ok(())
	}

	async fn release_claim_best_effort(
		&self,
		directory: &dyn TaskPodDirectory,
		claim: &StagingClaim,
		transfer_succeeded: bool,
	) {
		let budget = if transfer_succeeded {
			self.config.claim_release_timeout
		} else {
			self.stall_deadline()
				.saturating_duration_since(Instant::now())
				.min(self.config.claim_release_timeout)
		};
		if budget.is_zero() {
			tracing::warn!(space = %claim.space, "Space Base claim left to expire");
			return;
		}
		match tokio::time::timeout(
			budget,
			directory.staging_claim(claim, StagingAction::Release),
		)
		.await
		{
			Ok(Ok(_)) => {}
			Ok(Err(error)) => {
				tracing::warn!(%error, space = %claim.space, "Space Base claim left to expire");
			}
			Err(_) => {
				tracing::warn!(space = %claim.space, "Space Base claim release timed out; left to expire");
			}
		}
	}

	/// A refused or failed attempt made no progress: wait, then let the stall
	/// rule decide whether to try again.
	async fn retry_later(&self) -> std::result::Result<(), Stop> {
		let remaining = self
			.stall_deadline()
			.saturating_duration_since(Instant::now());
		if remaining.is_zero() {
			return Err(Stop::Stalled);
		}
		tokio::time::sleep(self.config.retry_pause.min(remaining)).await;
		self.check_stall()
	}

	/// HEAD can confirm a PATCH whose reply was lost. Keep the greatest
	/// confirmed offset across retries and claim changes so replaying a
	/// discarded prefix after a checksum failure cannot mask a stall.
	fn observe_offset(&mut self, offset: u64, complete: bool) {
		let furthest = self.furthest_offset.get_or_insert(offset);
		if complete || offset > *furthest {
			self.last_progress = Instant::now();
			*furthest = offset;
		}
	}

	async fn upload(&mut self, digest: Digest) -> std::result::Result<(), Stop> {
		self.furthest_offset = None;
		let Some(directory) = self.target.directory.clone() else {
			return self.send_blob(digest, None).await;
		};
		let claim = StagingClaim {
			tenant: self.target.tenant.clone(),
			space: self.target.space,
			endpoint: self.base.clone(),
			digest,
			owner: Uuid::new_v4(),
		};
		loop {
			self.check_stall()?;
			// Another replica may already have finished, or may still be
			// making progress. A follower never opens its own source reader.
			if let Some(head) = self.head(digest).await {
				self.observe_offset(head.offset, head.length == Some(head.offset));
				if head.length == Some(head.offset) {
					return Ok(());
				}
			}
			let Some(remaining) = self
				.claim_action(&*directory, &claim, StagingAction::Take)
				.await?
			else {
				self.retry_later().await?;
				continue;
			};
			// Read HEAD again under the claim, since another replica may
			// have advanced the offset before our transaction committed.
			let now = Instant::now();
			let lease = ClaimLease {
				directory: &*directory,
				claim: &claim,
				renew_at: now + remaining / 2,
				expires_at: now + remaining,
			};
			let result = self.send_blob(digest, Some(lease)).await;
			self.release_claim_best_effort(&*directory, &claim, result.is_ok())
				.await;
			match result {
				Err(Stop::LostClaim) => self.retry_later().await?,
				other => return other,
			}
		}
	}

	async fn send_blob(
		&mut self,
		digest: Digest,
		mut lease: Option<ClaimLease<'_>>,
	) -> std::result::Result<(), Stop> {
		// One reader serves the segments of an attempt, so a blob is read once.
		let mut source: Option<Source> = None;
		loop {
			self.check_stall()?;
			let Some(head) = self.head(digest).await else {
				source = None;
				self.retry_later().await?;
				continue;
			};
			self.observe_offset(head.offset, head.length == Some(head.offset));
			if head.length == Some(head.offset) {
				return Ok(());
			}
			if source.as_ref().is_none_or(|s| s.position != head.offset) {
				source = Some(self.open_at(digest, head.offset, &mut lease).await?);
			}
			let reader = source.as_mut().expect("opened above");
			let want = head.length.map_or(self.config.segment_bytes, |l| {
				self.config.segment_bytes.min(l.saturating_sub(head.offset))
			});
			let (body, end) = reader
				.segment(want, head.length.is_none(), self, &mut lease)
				.await?;
			if head.length.is_some() && end && (body.len() as u64) < want {
				return Err(Stop::Failed(
					"Space Base blob is shorter than the Runner expects".into(),
				));
			}
			// The length is declared once the end of the blob is seen.
			let declared = head.length.or(end.then(|| head.offset + body.len() as u64));
			let next_offset = head.offset + body.len() as u64;
			let finished = declared == Some(next_offset);
			// Prepare the TLS client before verifying the final lease budget so
			// client setup cannot consume the verified PATCH window.
			self.check_stall()?;
			let client = match tokio::time::timeout_at(
				self.stall_deadline(),
				self.target.tls.client(&self.target.endpoint),
			)
			.await
			{
				Ok(Ok(client)) => client,
				Ok(Err(_)) => {
					source = None;
					self.retry_later().await?;
					continue;
				}
				Err(_) => return Err(Stop::Stalled),
			};
			// Before sending the bounded PATCH, prove a fresh remaining lease
			// that covers request_timeout plus safety margin. If a slow single
			// read outlived the claim, reacquire and revalidate HEAD before
			// discarding the already-prepared segment, then recheck/refresh the
			// remaining local lease budget immediately before PATCH.
			let mut patch_head = head;
			let patch_timeout = if let Some(active) = lease.as_mut() {
				let renewed = self
					.claim_action(active.directory, active.claim, StagingAction::Renew)
					.await?;
				if let Some(remaining) = renewed {
					let now = Instant::now();
					active.expires_at = now + remaining;
					active.renew_at = now + remaining / 2;
					if remaining < self.min_patch_lease() {
						return Err(Stop::LostClaim);
					}
				} else {
					let Some(remaining) = self
						.claim_action(active.directory, active.claim, StagingAction::Take)
						.await?
					else {
						return Err(Stop::LostClaim);
					};
					let now = Instant::now();
					active.expires_at = now + remaining;
					active.renew_at = now + remaining / 2;
					let Some(fresh_head) = self.head_with(&client, digest).await else {
						source = None;
						self.retry_later().await?;
						continue;
					};
					self.observe_offset(
						fresh_head.offset,
						fresh_head.length == Some(fresh_head.offset),
					);
					if fresh_head.length == Some(fresh_head.offset) {
						return Ok(());
					}
					if fresh_head.offset != patch_head.offset {
						source = None;
						continue;
					}
					patch_head = fresh_head;
					let remaining_after_head =
						active.expires_at.saturating_duration_since(Instant::now());
					if remaining_after_head < self.min_patch_lease() {
						let Some(refreshed) = self
							.claim_action(active.directory, active.claim, StagingAction::Renew)
							.await?
							.filter(|rem| *rem >= self.min_patch_lease())
						else {
							return Err(Stop::LostClaim);
						};
						let now = Instant::now();
						active.expires_at = now + refreshed;
						active.renew_at = now + refreshed / 2;
					}
				}
				self.check_stall()?;
				let Some(budget) = active
					.expires_at
					.saturating_duration_since(Instant::now())
					.checked_sub(self.config.claim_safety_margin)
				else {
					return Err(Stop::LostClaim);
				};
				if budget.is_zero() {
					return Err(Stop::LostClaim);
				}
				self.config.request_timeout.min(budget)
			} else {
				self.check_stall()?;
				self.config.request_timeout
			};
			match self
				.patch(&client, digest, &patch_head, declared, body, patch_timeout)
				.await
			{
				Some(204) => {
					self.observe_offset(next_offset, finished);
					self.extend_leases().await;
					if finished {
						return Ok(());
					}
				}
				// An offset mismatch: read HEAD again and resume where the Runner is.
				Some(409) => source = None,
				// 460: the Runner dropped a partial that failed its digest check.
				// The next HEAD starts the blob over, and nothing counts as progress.
				_ => {
					source = None;
					self.retry_later().await?;
				}
			}
		}
	}

	async fn extend_leases(&mut self) {
		let Some(directory) = &self.target.directory else {
			return;
		};
		if self
			.last_extend
			.is_some_and(|at| at.elapsed() < self.config.renew_every)
		{
			return;
		}
		self.last_extend = Some(Instant::now());
		if let Err(error) = directory.extend_staging_leases(self.target.space).await {
			tracing::warn!(%error, space = %self.target.space, "could not extend staging leases");
		}
	}

	fn url(&self, digest: Digest) -> String {
		format!(
			"{}/v3/spaces/{}/base/blobs/{digest}",
			self.base, self.target.space
		)
	}

	async fn head(&self, digest: Digest) -> Option<Head> {
		let client = self.target.tls.client(&self.target.endpoint).await.ok()?;
		self.head_with(&client, digest).await
	}

	async fn head_with(&self, client: &reqwest::Client, digest: Digest) -> Option<Head> {
		let response = tokio::time::timeout(
			self.config.request_timeout,
			client
				.head(self.url(digest))
				.header("Tus-Resumable", TUS_VERSION)
				.timeout(self.config.request_timeout)
				.send(),
		)
		.await
		.ok()?
		.ok()?;
		if response.status() != reqwest::StatusCode::OK {
			return None;
		}
		let number = |name: &str| {
			response
				.headers()
				.get(name)?
				.to_str()
				.ok()?
				.parse::<u64>()
				.ok()
		};
		Some(Head {
			offset: number("upload-offset")?,
			length: number("upload-length"),
		})
	}

	/// The status of one PATCH, or `None` when it could not be sent.
	async fn patch(
		&self,
		client: &reqwest::Client,
		digest: Digest,
		head: &Head,
		declared: Option<u64>,
		body: Vec<u8>,
		timeout: Duration,
	) -> Option<u16> {
		let mut request = client
			.patch(self.url(digest))
			.header("Tus-Resumable", TUS_VERSION)
			.header("Content-Type", OFFSET_STREAM)
			// The Runner also requires the segment length for an empty final PATCH.
			.header("Content-Length", body.len())
			.header("Upload-Offset", head.offset)
			.timeout(timeout);
		// While the Runner does not know the length, it is declared on the PATCH
		// that reaches the end of the blob.
		if head.length.is_none()
			&& let Some(total) = declared
		{
			request = request.header("Upload-Length", total);
		}
		let response = tokio::time::timeout(timeout, request.body(body).send())
			.await
			.ok()?
			.ok()?;
		Some(response.status().as_u16())
	}

	/// Open the blob and skip what the Runner already holds. A range past the
	/// end of the blob is an error in the stores, so a bounded range cannot
	/// find the end; one reader for the whole attempt can.
	async fn open_at(
		&self,
		digest: Digest,
		offset: u64,
		lease: &mut Option<ClaimLease<'_>>,
	) -> std::result::Result<Source, Stop> {
		let reader = tokio::time::timeout_at(self.stall_deadline(), self.open(digest, None))
			.await
			.map_err(|_| Stop::Stalled)??;
		let mut source = Source {
			reader,
			position: 0,
			peeked: None,
		};
		let mut skip = offset;
		while skip > 0 {
			self.maybe_renew_claim(lease).await?;
			let step = skip.min(1 << 20) as usize;
			let mut buffer = vec![0; step];
			let count =
				tokio::time::timeout_at(self.stall_deadline(), source.reader.read(&mut buffer))
					.await
					.map_err(|_| Stop::Stalled)?
					.map_err(|e| Stop::Failed(e.to_string()))?;
			if count == 0 {
				break;
			}
			source.position += count as u64;
			skip -= count as u64;
		}
		Ok(source)
	}

	async fn open(
		&self,
		digest: Digest,
		range: Option<std::ops::Range<u64>>,
	) -> std::result::Result<aidash_application::ports::blob_store::BlobReader, Stop> {
		self.target
			.blobs
			.get(&self.target.tenant, digest, range)
			.await
			.map_err(|e| Stop::Failed(e.to_string()))?
			.ok_or_else(|| Stop::Failed("Space Base blob not found".into()))
	}
}

#[cfg(test)]
mod tests;
