//! Attachment transport inputs adapt to the channel use cases.
//! Media decoding runs in bounded blocking workers: supported pure-Rust codecs
//! have explicit input, image-allocation and decoded-duration limits, unlike
//! the PDF adapter whose unbounded renderer requires a child process. A timeout
//! bounds the response but cannot stop an already running blocking task; the
//! semaphore keeps such tasks from accumulating without limit.
use super::{ChannelAttachment, ChannelAttachmentUploadQuery, access::Lease};
use crate::{Error, Result, apps::uploads::service as uploads, store::Store};
use aidash_application::ports::uploads::UploadedFile;
use aidash_integrations::media::{Measurements, Refusal};
use std::{
	sync::{Arc, OnceLock},
	time::Duration,
};
use tokio::sync::{Semaphore, oneshot};
use uuid::Uuid;

// One decoder per available CPU protects the process from oversubscribing blocking work.
static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
// Bound the queue wait to give the caller a retryable answer under load.
const SLOT_WAIT: Duration = Duration::from_secs(10);
// Bound the response time of a decode once its worker starts.
const DECODE_DEADLINE: Duration = Duration::from_secs(20);

type Decoded<T> = std::result::Result<T, Refusal>;

fn decoder_slots() -> Arc<Semaphore> {
	SLOTS
		.get_or_init(|| {
			Arc::new(Semaphore::new(
				std::thread::available_parallelism().map_or(1, usize::from),
			))
		})
		.clone()
}

async fn decode<T: Send + 'static>(
	work: impl FnOnce() -> Decoded<T> + Send + 'static,
) -> Result<T> {
	decode_bounded(decoder_slots(), DECODE_DEADLINE, work).await
}

async fn decode_bounded<T: Send + 'static>(
	slots: Arc<Semaphore>,
	deadline: Duration,
	work: impl FnOnce() -> Decoded<T> + Send + 'static,
) -> Result<T> {
	Decoder::start(slots, work).await?.finish(deadline).await
}

struct Decoder<T> {
	started_at: tokio::time::Instant,
	worker: tokio::task::JoinHandle<Decoded<T>>,
}

impl<T: Send + 'static> Decoder<T> {
	async fn start(
		slots: Arc<Semaphore>,
		work: impl FnOnce() -> Decoded<T> + Send + 'static,
	) -> Result<Self> {
		let permit = tokio::time::timeout(SLOT_WAIT, slots.acquire_owned())
			.await
			.map_err(|_| Error::MediaDecoderBusy)?
			.map_err(|_| Error::Internal("media decoder semaphore closed".into()))?;
		let (started, ready) = oneshot::channel();
		let worker = tokio::task::spawn_blocking(move || {
			let _permit = permit;
			let _ = started.send(tokio::time::Instant::now());
			work()
		});
		let started_at = ready
			.await
			.map_err(|_| Error::Internal("media decoder worker did not start".into()))?;
		Ok(Self { started_at, worker })
	}

	async fn finish(self, deadline: Duration) -> Result<T> {
		tokio::time::timeout_at(self.started_at + deadline, self.worker)
			.await
			.map_err(|_| Error::MediaDecodeTimeout)?
			.map_err(|error| Error::Internal(format!("media decoder worker failed: {error}")))?
			.map_err(|refusal| match refusal {
				Refusal::Undecodable => Error::Invalid("MEDIA_UNDECODABLE".into()),
				Refusal::TooLarge => Error::Invalid("MEDIA_TOO_LARGE".into()),
			})
	}
}

pub(crate) async fn render_wav(media_type: &str, bytes: &[u8]) -> Result<Vec<u8>> {
	let media_type = media_type.to_owned();
	let bytes = bytes.to_vec();
	decode(move || aidash_integrations::media::render_wav(&media_type, &bytes)).await
}

/// Transcode spooled audio into a dedicated disk-backed worker spool file
/// (`AIDASH_WORKER_SPOOL_DIR`, never memory-backed `/tmp`, ADR 0246).
pub(crate) async fn render_wav_to_spool(
	spool: &Arc<aidash_application::worker_budget::WorkerSpool>,
	tenant: &str,
	media_type: &str,
	input: aidash_application::worker_budget::SpoolFile,
) -> Result<(
	aidash_application::worker_budget::SpoolFile,
	aidash_integrations::media::RenderedWav,
)> {
	let output_file = spool
		.try_create(
			tenant,
			aidash_integrations::media::MAX_WAV_BYTES,
			"audio_transcode",
		)
		.map_err(aidash_application::Error::from)?;
	let media_type = media_type.to_owned();
	// The blocking decoder owns both spool files, so their reservations and
	// cleanup last as long as its I/O does: a cancelled or timed-out transcode
	// keeps running detached, and only when it finishes does it release the
	// input and drop (remove) the output.
	decode(move || {
		let rendered = aidash_integrations::media::render_wav_to_spool(
			&media_type,
			input.path(),
			output_file.path(),
		);
		drop(input);
		Ok((output_file, rendered?))
	})
	.await
}
/// Media this large is attached without measuring it. Decoding reads it whole
/// into API memory, whose basis is one tus part per request (ADR 0168); a
/// provider that cannot take it says so when it is sent (decision 12 of #1168).
const MEASURED_MEDIA_BYTES: u64 = aidash_application::capabilities::multipart::PATCH_BYTES as u64;

#[cfg(test)]
type DecodePause = Box<dyn FnOnce() -> tokio::sync::oneshot::Sender<()> + Send>;

#[cfg(test)]
tokio::task_local! {
	// One request can stop its own blocking worker without affecting other decoders.
	pub(crate) static DECODE_PAUSE: std::cell::Cell<Option<DecodePause>>;
}

fn validate_upload(media_type: String, bytes: Vec<u8>) -> impl FnOnce() -> Decoded<Measurements> {
	#[cfg(test)]
	let pause = DECODE_PAUSE.try_with(std::cell::Cell::take).ok().flatten();
	move || {
		#[cfg(test)]
		if let Some(pause) = pause {
			let finished = pause();
			let result = aidash_integrations::media::validate(&media_type, &bytes);
			let _ = finished.send(());
			return result;
		}
		aidash_integrations::media::validate(&media_type, &bytes)
	}
}

pub(crate) enum UploadStep {
	Attached(ChannelAttachment),
	Decoding(Box<PngRead>),
}

/// Only an unclaimed PNG on the original single-Cell route qualifies. The
/// decoder owns just the bytes and their media type. The request retains
/// the version and is the only code that can adopt a result.
pub(crate) struct PngRead {
	input: PngInput,
	committed: std::sync::mpsc::Sender<()>,
	decoder: Decoder<Measurements>,
}

struct PngInput {
	authority: PngAuthority,
	file: UploadedFile,
}

/// The policy generation and direct user that authorized this exact read.
/// Only the user's own ordinary Thread qualifies. A Duty, a conducted
/// Thread or an inherited lease has additional dependencies.
#[derive(PartialEq, Eq)]
struct PngAuthority {
	tenant: String,
	subject: String,
	credential: Uuid,
	session: Option<Uuid>,
	thread: Uuid,
	node: aidash_domain::nodes::NodeName,
	revision: i64,
}

impl PngAuthority {
	fn current(lease: &mut Lease<'_>, thread: Uuid) -> Option<Self> {
		let access = lease.access_mut();
		let identity = &access.identity;
		let owner = access.tx.thread_owner(thread, true)?;
		let subject = access.snapshot.bundle.subjects.get(&identity.subject)?;
		if subject.kind != aidash_domain::policy::SubjectKind::User
			|| subject.delegated_by.is_some()
			|| access.delegated_subject.is_some()
			|| access.snapshot.bundle.evaluation_chain.is_some()
			|| access.inherited_lease
			|| access.subjects.as_slice() != std::slice::from_ref(&identity.subject)
			|| owner.owner != identity.subject
			|| owner.conducted
			|| owner.duty_id.is_some()
		{
			return None;
		}
		Some(Self {
			tenant: identity.tenant.clone(),
			subject: identity.subject.clone(),
			credential: identity.credential_id,
			session: identity.http_session.as_ref().map(|session| session.id),
			thread,
			node: access.node.clone()?,
			revision: access.snapshot.revision,
		})
	}
}

pub(crate) struct DecodedPng {
	input: PngInput,
	result: Result<Measurements>,
}

impl PngRead {
	/// Start the worker under the read lease so that no queued job can be
	/// admitted under retired authority. Dropping the sender cancels the
	/// handoff, including on a failed or uncertain read commit. A read whose
	/// settlement stalls frees the decoder slot at the decode deadline.
	async fn start(input: PngInput, bytes: Vec<u8>) -> Result<Self> {
		Self::start_within(input, bytes, DECODE_DEADLINE).await
	}

	async fn start_within(input: PngInput, bytes: Vec<u8>, settle: Duration) -> Result<Self> {
		if crate::capabilities::objects::digest(&bytes) != input.file.digest {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		let validate = validate_upload("image/png".into(), bytes);
		let (committed, released) = std::sync::mpsc::channel();
		let decoder = Decoder::start(decoder_slots(), move || {
			released
				.recv_timeout(settle)
				.map_err(|_| Refusal::Undecodable)?;
			validate()
		})
		.await?;
		Ok(Self {
			input,
			committed,
			decoder,
		})
	}

	pub(crate) async fn measure(self) -> Result<DecodedPng> {
		let deadline = self.decoder.started_at + DECODE_DEADLINE;
		if tokio::time::Instant::now() >= deadline {
			return Err(Error::MediaDecodeTimeout);
		}
		// The worker stops waiting for this only at its own deadline.
		self.committed
			.send(())
			.map_err(|_| Error::MediaDecodeTimeout)?;
		// Even a format refusal is private until the second check.
		let result = self.decoder.finish(DECODE_DEADLINE).await;
		if tokio::time::Instant::now() >= deadline {
			return Err(Error::MediaDecodeTimeout);
		}
		Ok(DecodedPng {
			input: self.input,
			result,
		})
	}
}

impl DecodedPng {
	pub(crate) async fn attach(
		self,
		store: &Store,
		lease: &mut Lease<'_>,
		thread: Uuid,
		input: &super::ChannelAttachmentFromUpload,
	) -> Result<ChannelAttachment> {
		if input.upload_id != self.input.file.id
			|| PngAuthority::current(lease, thread).as_ref() != Some(&self.input.authority)
		{
			return Err(Error::Conflict("attachment authority changed".into()));
		}
		crate::apps::workspaces::repositories::conducted::require_open(lease.tx(), thread).await?;
		let file = self.input.file;
		if let Some(claim) = uploads::recheck_attachment(lease.access_mut(), &file).await? {
			// A concurrent identical request may have won. Discard this decode
			// and answer only from the winner's receipt under current authority.
			if claim != serde_json::json!({"thread_id": thread}) {
				return Err(Error::Conflict("UPLOAD_CLAIMED".into()));
			}
			let mut scope = crate::bootstrap::channel_scope(store, lease);
			return aidash_application::threads::channels::replayed(&mut scope, thread, file.id)
				.await
				.map_err(Into::into);
		}
		publish_upload(store, lease, None, thread, input, &file, self.result?).await
	}
}

/// Attach a finished upload (ADR 0168). Its bytes become the attachment's
/// object as they are; an image or audio file small enough is decoded first,
/// as an Agent's attachment is, to measure it and refuse one that does not
/// decode. Taking the same upload again answers with the same attachment.
pub(crate) async fn from_upload(
	store: &Store,
	lease: &mut Lease<'_>,
	mut source: Option<&mut crate::authorization::access::Access>,
	thread: Uuid,
	input: &super::ChannelAttachmentFromUpload,
	original_home: bool,
) -> Result<UploadStep> {
	use crate::apps::workspaces::repositories::channels::lock_attachment_key;
	use aidash_application::threads::channels::replayed;
	crate::apps::workspaces::repositories::conducted::require_open(lease.tx(), thread).await?;
	let owner = source.as_deref_mut().unwrap_or_else(|| lease.access_mut());
	let mut file = uploads::uploaded(store, owner, input.upload_id).await?;
	let claim = serde_json::json!({"thread_id": thread});
	let principal = lease.principal();
	if let Some(previous) = &file.claim {
		if previous["thread_id"] != claim["thread_id"] {
			return Err(crate::Error::Conflict("UPLOAD_CLAIMED".into()));
		}
		if *previous == claim || lock_attachment_key(lease, thread, &principal, file.id).await? {
			let mut scope = crate::bootstrap::channel_scope(store, lease);
			return replayed(&mut scope, thread, file.id)
				.await
				.map(UploadStep::Attached)
				.map_err(Into::into);
		}
		// The home commit survived but the Node commit did not. Only the
		// original owner and Thread may resume from this verified digest.
		file.digest = previous["cell_blob"]
			.as_str()
			.ok_or_else(|| crate::Error::Conflict("UPLOAD_CLAIMED".into()))?
			.to_owned();
	} else if source.is_some() && lock_attachment_key(lease, thread, &principal, file.id).await? {
		return Err(crate::Error::Conflict("attachment key already used".into()));
	}
	let measured = if measured(&file.media_type, file.size) {
		let bytes = read_upload(store, lease, &file).await?;
		if original_home
			&& source.is_none()
			&& file.claim.is_none()
			&& file.media_type == "image/png"
			&& let Some(authority) = PngAuthority::current(lease, thread)
		{
			let input = PngInput { authority, file };
			return Ok(UploadStep::Decoding(Box::new(
				PngRead::start(input, bytes).await?,
			)));
		}
		decode(validate_upload(file.media_type.clone(), bytes)).await?
	} else {
		aidash_integrations::media::Measurements::default()
	};
	publish_upload(store, lease, source, thread, input, &file, measured)
		.await
		.map(UploadStep::Attached)
}

async fn publish_upload(
	store: &Store,
	lease: &mut Lease<'_>,
	source: Option<&mut crate::authorization::access::Access>,
	thread: Uuid,
	input: &super::ChannelAttachmentFromUpload,
	file: &UploadedFile,
	measured: Measurements,
) -> Result<ChannelAttachment> {
	use aidash_application::threads::channels::{
		AttachmentUpload, MediaMeasurements, upload_stored,
	};
	let (object_id, digest) = if source.is_some() || file.claim.is_some() {
		let shared = match source {
			Some(home) => {
				if file.claim.is_none() {
					uploads::claim_attachment(home, file, thread).await?;
				}
				Some(uploads::shared_generation(home, &file.digest).await?)
			}
			None => None,
		};
		let id = uploads::receive_attachment(store, lease.access_mut(), file, shared).await?;
		(id, file.digest.clone())
	} else {
		uploads::adopt(
			store,
			lease.access_mut(),
			file.id,
			"thread_attachment",
			&serde_json::json!({"thread_id": thread}),
		)
		.await?
	};
	let mut scope = crate::bootstrap::channel_scope(store, lease);
	upload_stored(
		&mut scope,
		thread,
		AttachmentUpload {
			filename: &file.filename,
			media_type: &file.media_type,
			idempotency_key: file.id,
			measurements: MediaMeasurements {
				width: measured.width,
				height: measured.height,
				duration_ms: measured.duration_ms,
			},
			description: input.description.as_deref(),
		},
		&digest,
		object_id,
		file.size,
	)
	.await
	.map_err(Into::into)
}

async fn read_upload(
	store: &Store,
	lease: &mut Lease<'_>,
	file: &aidash_application::ports::uploads::UploadedFile,
) -> Result<Vec<u8>> {
	use tokio::io::AsyncReadExt as _;
	let digest = file
		.digest
		.parse()
		.map_err(|_| crate::Error::Conflict("OBJECT_INTEGRITY".into()))?;
	let reader = store
		.capabilities
		.blob_store()
		.await?
		.get(&lease.access_mut().identity.tenant, digest, None)
		.await?
		.ok_or_else(|| crate::Error::NotFound("upload unavailable".into()))?;
	let mut bytes = Vec::new();
	reader.take(file.size + 1).read_to_end(&mut bytes).await?;
	if bytes.len() as u64 != file.size {
		return Err(crate::Error::Conflict("OBJECT_INTEGRITY".into()));
	}
	Ok(bytes)
}
/// Attach a Scratch Space file an Agent's message names, from the file it
/// was staged in after it streamed from the Execution Pod (#1168). The file
/// is copied into the attachment's object a part at a time, so no file is held
/// whole; small media is kept as it is copied so it can be measured, as an
/// upload's is. What is stored must match the digest the file was named by.
#[allow(clippy::too_many_arguments)] // the call's identity and the staged file
pub(crate) async fn attach_file_for_run(
	store: &Store,
	lease: &mut Lease<'_>,
	thread: Uuid,
	input: ChannelAttachmentUploadQuery,
	staged: &std::path::Path,
	size: u64,
	digest: &str,
	run_id: Uuid,
) -> Result<ChannelAttachment> {
	use tokio::io::AsyncReadExt as _;
	aidash_domain::threads::channels::validate_attachment_metadata(
		&input.filename,
		&input.media_type,
	)?;
	if size == 0 {
		return Err(crate::Error::Invalid("attachment must not be empty".into()));
	}
	let keep = measured(&input.media_type, size);
	let mut kept = Vec::new();
	let mut object = store
		.capabilities
		.begin_object(lease.access_mut(), None, "thread_attachment", size)
		.await?;
	let mut file = tokio::fs::File::open(staged).await?;
	let mut buffer = vec![0_u8; 1 << 20];
	loop {
		let read = file.read(&mut buffer).await?;
		if read == 0 {
			break;
		}
		object.write_block(&buffer[..read]).await?;
		if keep {
			kept.extend_from_slice(&buffer[..read]);
		}
	}
	let (object_id, digest) = object.finish(lease.access_mut(), Some(digest)).await?;
	attach_stored(
		store,
		lease,
		thread,
		input,
		StoredAttachment {
			object_id,
			digest,
			size,
			kept: keep.then_some(kept),
		},
		Some(run_id),
	)
	.await
}

/// An attachment's bytes, already written to an object of kind
/// `thread_attachment`, with the bytes of small media kept to measure them.
pub(crate) struct StoredAttachment {
	pub(crate) object_id: Uuid,
	pub(crate) digest: String,
	pub(crate) size: u64,
	pub(crate) kept: Option<Vec<u8>>,
}

/// Whether media of this type and size is kept while it streams, so it can be
/// decoded and measured like an upload.
pub(crate) fn measured(media_type: &str, size: u64) -> bool {
	(media_type.starts_with("image/") || media_type.starts_with("audio/"))
		&& size <= MEASURED_MEDIA_BYTES
}

/// Attach bytes already stored as an object, measuring media that was kept.
pub(crate) async fn attach_stored(
	store: &Store,
	lease: &mut Lease<'_>,
	thread: Uuid,
	input: ChannelAttachmentUploadQuery,
	stored: StoredAttachment,
	run_id: Option<Uuid>,
) -> Result<ChannelAttachment> {
	use aidash_application::threads::channels::{
		AttachmentUpload, MediaMeasurements, upload_stored,
	};
	let measured = match stored.kept {
		Some(bytes) => {
			let media_type = input.media_type.clone();
			decode(move || aidash_integrations::media::validate(&media_type, &bytes)).await?
		}
		None => aidash_integrations::media::Measurements::default(),
	};
	let mut scope = crate::bootstrap::channel_scope(store, lease);
	scope.run_id = run_id;
	upload_stored(
		&mut scope,
		thread,
		AttachmentUpload {
			filename: &input.filename,
			media_type: &input.media_type,
			idempotency_key: input.idempotency_key,
			measurements: MediaMeasurements {
				width: measured.width,
				height: measured.height,
				duration_ms: measured.duration_ms,
			},
			description: input.description.as_deref(),
		},
		&stored.digest,
		stored.object_id,
		stored.size,
	)
	.await
	.map_err(Into::into)
}
/// Replace an image's Image Description as the person who posted it (#622).
pub(crate) async fn describe(
	store: &Store,
	lease: &mut Lease<'_>,
	thread: Uuid,
	attachment: Uuid,
	description: &str,
) -> Result<ChannelAttachment> {
	crate::apps::workspaces::repositories::conducted::require_open(lease.tx(), thread).await?;
	aidash_application::threads::channels::describe(
		&mut crate::bootstrap::channel_scope(store, lease),
		thread,
		attachment,
		description,
	)
	.await
	.map_err(Into::into)
}
pub(crate) enum Download {
	Buffered(Vec<u8>),
	Blob(aidash_application::ports::blob_store::BlobReader),
}

pub(crate) async fn download(
	store: &Store,
	lease: &mut Lease<'_>,
	thread: Uuid,
	id: Uuid,
) -> Result<(ChannelAttachment, Download)> {
	use aidash_application::threads::channels::{attachment_bytes, authorize_download};
	let mut scope = crate::bootstrap::channel_scope(store, lease);
	let (attachment, completion) = authorize_download(&mut scope, thread, id).await?;
	if !completion {
		let bytes = attachment_bytes(&mut scope, &attachment).await?;
		return Ok((attachment.metadata(), Download::Buffered(bytes)));
	}
	let entry = crate::apps::execution::capabilities::contracts::FileEntry {
		file_id: attachment.object_id.ok_or(crate::Error::Internal(
			"a completion attachment has no stored object".into(),
		))?,
		path: String::new(),
		digest: attachment.sha256.clone(),
		size: u64::try_from(attachment.size_bytes)
			.map_err(|_| crate::Error::Conflict("OBJECT_INTEGRITY".into()))?,
		media_type: attachment.media_type.clone(),
		scope: crate::apps::execution::capabilities::contracts::FileScope::Working,
		provenance: serde_json::Value::Null,
	};
	let reader = store
		.capabilities
		.verified(lease.access_mut(), &entry)
		.await?;
	Ok((attachment.metadata(), Download::Blob(reader)))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[rstest::rstest]
	#[tokio::test]
	async fn uncommitted_read_cannot_start_png_validation() {
		let bytes = include_bytes!("../../execution/tests/support/media/pixel.png");
		let input = || PngInput {
			authority: PngAuthority {
				tenant: "acme".into(),
				subject: "alice".into(),
				credential: Uuid::new_v4(),
				session: None,
				thread: Uuid::new_v4(),
				node: aidash_domain::nodes::NodeName::derived("acme"),
				revision: 1,
			},
			file: UploadedFile {
				id: Uuid::new_v4(),
				filename: "pixel.png".into(),
				media_type: "image/png".into(),
				size: bytes.len() as u64,
				digest: crate::capabilities::objects::digest(bytes),
				prefix: bytes.to_vec(),
				claim: None,
			},
		};
		let mut corrupt = bytes.to_vec();
		corrupt[0] ^= 1;
		assert!(matches!(
			PngRead::start(input(), corrupt).await,
			Err(Error::Conflict(reason)) if reason == "OBJECT_INTEGRITY"
		));
		let job = DECODE_PAUSE
			.scope(
				std::cell::Cell::new(Some(Box::new(|| {
					panic!("uncommitted input reached validation")
				}))),
				PngRead::start(input(), bytes.to_vec()),
			)
			.await
			.unwrap();
		drop(job.committed);
		assert_eq!(job.decoder.worker.await.unwrap(), Err(Refusal::Undecodable));

		// A read whose settlement stalls frees the decoder slot at its limit.
		let stalled = DECODE_PAUSE
			.scope(
				std::cell::Cell::new(Some(Box::new(|| {
					panic!("a stalled read reached validation")
				}))),
				PngRead::start_within(input(), bytes.to_vec(), Duration::from_millis(1)),
			)
			.await
			.unwrap();
		let PngRead {
			committed, decoder, ..
		} = stalled;
		assert_eq!(decoder.worker.await.unwrap(), Err(Refusal::Undecodable));
		assert!(committed.send(()).is_err());
	}

	#[tokio::test(start_paused = true)]
	async fn slot_wait_times_out_as_decoder_busy_without_starting_work() {
		let result = decode_bounded::<()>(Arc::new(Semaphore::new(0)), DECODE_DEADLINE, || {
			panic!("no decoder slot was granted")
		})
		.await;
		let response = result.unwrap_err().http_response();
		assert_eq!(response.status.as_u16(), 503);
		let body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
		assert_eq!(body["code"], "media_decoder_busy");
		assert!(body["error"].as_str().unwrap().contains("10 seconds"));
	}

	/// A timed-out decode keeps running detached, so the spool files it owns
	/// stay reserved until it exits, and are released exactly once.
	#[tokio::test]
	async fn a_timed_out_decoder_keeps_its_spool_reservations_until_it_exits() {
		use aidash_application::worker_budget::WorkerSpool;
		let dir = std::env::temp_dir().join(format!("aidash-decode-spool-{}", Uuid::new_v4()));
		std::fs::create_dir_all(&dir).unwrap();
		let spool = WorkerSpool::new(dir.clone(), 1024).unwrap();
		let input = spool.try_create("tenant", 300, "test_input").unwrap();
		let output = spool.try_create("tenant", 700, "test_output").unwrap();
		let (release, parked) = std::sync::mpsc::channel::<()>();
		let result = decode_bounded(
			Arc::new(Semaphore::new(1)),
			Duration::from_millis(50),
			move || {
				let _ = parked.recv();
				drop(input);
				Ok(output)
			},
		)
		.await;
		assert!(matches!(result, Err(crate::Error::MediaDecodeTimeout)));
		assert_eq!(
			spool.snapshot().used_bytes,
			1000,
			"the parked decoder still owns both files"
		);
		release.send(()).unwrap();
		tokio::time::timeout(Duration::from_secs(5), async {
			while spool.snapshot().used_bytes != 0 {
				tokio::time::sleep(Duration::from_millis(10)).await;
			}
		})
		.await
		.expect("both reservations return when the decoder exits");
		let _ = std::fs::remove_dir_all(dir);
	}

	#[tokio::test]
	async fn decoder_distinguishes_worker_failures_from_invalid_media() {
		let closed = Arc::new(Semaphore::new(1));
		closed.close();
		let closed_error = decode_bounded::<()>(closed, DECODE_DEADLINE, || unreachable!())
			.await
			.unwrap_err();
		assert_eq!(closed_error.http_response().status.as_u16(), 500);

		let crash = decode::<()>(|| panic!("decoder panic")).await.unwrap_err();
		assert_eq!(crash.http_response().status.as_u16(), 500);

		let malformed =
			decode::<()>(|| Err(aidash_integrations::media::Refusal::Undecodable)).await;
		assert!(
			matches!(malformed, Err(crate::Error::Invalid(code)) if code == "MEDIA_UNDECODABLE")
		);

		let slow = decode_bounded(
			Arc::new(Semaphore::new(1)),
			Duration::from_millis(10),
			|| {
				std::thread::sleep(Duration::from_millis(100));
				Ok(())
			},
		)
		.await;
		assert!(matches!(slow, Err(crate::Error::MediaDecodeTimeout)));
	}
}
