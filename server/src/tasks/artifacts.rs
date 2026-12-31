//! Immutable Artifact versions use the same generation-fenced blob store as
//! Tus uploads. The caller never chooses a key, a digest or an author.
use super::*;
use aidash_application::ports::blob_store::{FencedBlobs, PutResult, StorageGeneration};
use aidash_domain::{
	Artifact,
	artifact::{ArtifactFile, CompletedRange, NewArtifact},
	capabilities::Digest,
	identity::Principal,
	ids::ArtifactId,
};
use http::HeaderValue;
use sha2::{Digest as _, Sha256};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Publication {
	artifact_id: Option<ArtifactId>,
	name: String,
	input_version: Option<String>,
	completed_range: Option<CompletedRange>,
	#[serde(alias = "hold")]
	claim: Option<ClaimHold>,
	files_manifest: Option<Vec<ArtifactFile>>,
}

impl Publication {
	fn record(
		&self,
		task: &aidash_application::coordination::TaskState,
		digest: Digest,
		size_bytes: i64,
		storage_key: String,
		media_type: &str,
	) -> Result<NewArtifact> {
		if !media_type.contains('/') || HeaderValue::from_str(media_type).is_err() {
			return Err(Error::Invalid("Invalid Artifact media type".into()));
		}
		let id = self
			.artifact_id
			.or_else(|| {
				task.artifacts
					.iter()
					.filter(|a| a.name == self.name)
					.max_by_key(|a| a.version)
					.map(|a| a.id)
			})
			.unwrap_or_else(|| Uuid::new_v4().into());
		Ok(NewArtifact {
			id,
			name: self.name.clone(),
			sha256: digest.to_string(),
			size_bytes,
			storage_key,
			media_type: media_type.into(),
			input_version: self.input_version.clone(),
			completed_range: self.completed_range.clone(),
			files_manifest: self.files_manifest.clone(),
		})
	}
}

/// The Artifacts of a Task that nobody withdrew.
pub(crate) fn listed(task: &aidash_application::coordination::TaskState) -> Vec<Value> {
	task.artifacts
		.iter()
		.filter(|artifact| !task.withdrawn.contains(&artifact.reference()))
		.map(public)
		.collect()
}

pub(crate) fn public(artifact: &Artifact) -> Value {
	json!({
		"id":artifact.id, "workspace_id":artifact.workspace_id, "task_id":artifact.task_id,
		"version":artifact.version, "name":artifact.name, "sha256":artifact.sha256,
		"size_bytes":artifact.size_bytes, "media_type":artifact.media_type,
		"author_run_id":artifact.author_run_id, "author_generation":artifact.author_generation,
		"input_version":artifact.input_version, "completed_range":artifact.completed_range,
		"files_manifest":artifact.files_manifest, "created_at":artifact.created_at,
	})
}

pub(super) fn from_upload(
	state: &mut WorkspaceState,
	auth: RunAuthority,
	mut body: Value,
	now: DateTime<Utc>,
) -> Result<Value> {
	let upload_id = serde_json::from_value(
		body.as_object_mut()
			.and_then(|v| v.remove("upload_id"))
			.ok_or_else(|| Error::Invalid("Missing upload_id".into()))?,
	)?;
	let input: Publication = serde_json::from_value(body)?;
	let task = state.task(auth.task_id)?;
	let upload = state.upload_status(task.task.requester_identity_id, upload_id)?;
	let (blob, _) = upload
		.completed
		.as_ref()
		.ok_or_else(|| Error::Conflict("Upload incomplete".into()))?;
	let held = input.claim;
	let new = input.record(
		task,
		blob.digest,
		upload.total_bytes,
		blob.storage_key(),
		&upload.media_type,
	)?;
	state.publish(auth, new, held, now).map(|a| public(&a))
}

/// What one tool call asks to publish. The invocation id travels unchanged through a recovered
/// call, so a retry finds its own original publication.
struct Request {
	invocation: Uuid,
	media_type: String,
	/// The exact request, including the generation of any Work Claim, stays bound to its invocation
	/// after that grant changes hands.
	fingerprint: String,
	metadata: Publication,
}

impl Request {
	fn parse(mut input: Value) -> Result<Self> {
		let obj = input
			.as_object_mut()
			.ok_or_else(|| Error::Invalid("Expected Artifact metadata".into()))?;
		let invocation = obj
			.remove("invocation_id")
			.map(serde_json::from_value::<Uuid>)
			.transpose()?
			.unwrap_or_else(Uuid::new_v4);
		let media_type = obj
			.remove("media_type")
			.map(serde_json::from_value::<String>)
			.transpose()?
			.unwrap_or_else(|| "application/octet-stream".into());
		input.sort_all_objects();
		Ok(Self {
			invocation,
			media_type,
			fingerprint: aidash_domain::registry::digest(&input),
			metadata: serde_json::from_value(input)?,
		})
	}

	/// The end of the storage key of what this request publishes.
	fn binding(&self) -> String {
		format!("/{}/{}", self.fingerprint, self.invocation)
	}

	/// What this invocation has published already. `digest` is of the bytes to publish, where they
	/// are at hand.
	fn published(
		&self,
		state: &WorkspaceState,
		auth: RunAuthority,
		digest: Option<Digest>,
		now: DateTime<Utc>,
	) -> Result<Option<Artifact>> {
		state.participant(auth, now)?;
		let task = state.task(auth.task_id)?;
		let suffix = format!("/{}", self.invocation);
		let saved = task
			.artifacts
			.iter()
			.find(|a| a.author_run_id == auth.run_id && a.storage_key.ends_with(&suffix));
		if let Some(a) = saved
			&& (digest.is_some_and(|digest| a.sha256 != digest.to_string())
				|| !a.storage_key.ends_with(&self.binding())
				|| a.media_type != self.media_type
				|| task.withdrawn.contains(&a.reference()))
		{
			return Err(Error::Conflict(
				"Publication already used or withdrawn".into(),
			));
		}
		Ok(saved.cloned())
	}
}

impl Store {
	/// What a tool call published before its Worker lost the lease. The version is final, so it
	/// counts also when the private file it came from is gone or has changed since.
	pub(crate) async fn published_before(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		input: Value,
	) -> Result<Option<Artifact>> {
		let request = Request::parse(input)?;
		self.read_workspace(outside, auth.workspace_id, |state, now| {
			request.published(state, auth, None, now)
		})
		.await
	}
}

pub(crate) async fn publish(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	input: Value,
	bytes: Vec<u8>,
) -> Result<Artifact> {
	let request = Request::parse(input)?;
	let (metadata, binding) = (&request.metadata, request.binding());
	let ws = auth.workspace_id;
	let digest = Digest::from_bytes(Sha256::digest(&bytes).into());
	let size = bytes.len() as u64;
	let previous = |state: &WorkspaceState, now| request.published(state, auth, Some(digest), now);
	if let Some(artifact) = store
		.read_workspace(outside, ws, |state, now| previous(state, now))
		.await?
	{
		return Ok(artifact);
	}
	// Each writer owns a fresh generation, even when two retries compete
	// to publish the same invocation. Only the winner's key is adopted.
	let generation =
		StorageGeneration::from_column(((Uuid::new_v4().as_u128() >> 65) as i64).max(2))?;
	let put = store
		.blobs
		.put_generation(
			outside,
			ws,
			digest,
			size,
			generation,
			Box::pin(std::io::Cursor::new(bytes)),
		)
		.await?;
	if put == PutResult::AlreadyPresent {
		return Err(Error::Conflict("Artifact generation already exists".into()));
	}
	let key = format!("{digest}/{generation}{binding}");
	let result = store
		.transact(outside, ws, |state, now| {
			if let Some(artifact) = previous(state, now)? {
				return Ok(artifact);
			}
			let new = metadata.record(
				state.task(auth.task_id)?,
				digest,
				size as i64,
				key.clone(),
				&request.media_type,
			)?;
			state.publish(auth, new, metadata.claim, now)
		})
		.await;
	// An ambiguous commit can leave the reference live. Re-read behind the
	// Workspace lock before removing a generation after an adapter failure.
	let unused = match &result {
		Ok(saved) => saved.storage_key != key,
		Err(Error::TemporaryDatabase(_) | Error::Port(_)) => store
			.transact(outside, ws, |state, _| {
				Ok(!state
					.task(auth.task_id)?
					.artifacts
					.iter()
					.any(|a| a.storage_key == key))
			})
			.await
			.unwrap_or(false),
		Err(_) => true,
	};
	if unused {
		store
			.blobs
			.delete_generation(outside, ws, digest, generation)
			.await?;
	}
	result
}

async fn content(store: &Store, outside: &mut OutsideTx, artifact: &Artifact) -> Result<Vec<u8>> {
	let damaged =
		|| Error::Conflict("Artifact content does not match its published version".into());
	let mut parts = artifact.storage_key.split('/');
	let digest = parts
		.next()
		.and_then(|s| s.parse::<Digest>().ok())
		.ok_or_else(damaged)?;
	let generation = parts
		.next()
		.and_then(|s| s.strip_prefix('g'))
		.and_then(|s| s.parse().ok())
		.and_then(StorageGeneration::new)
		.ok_or_else(damaged)?;
	if digest.to_string() != artifact.sha256 {
		return Err(damaged());
	}
	let mut bytes = Vec::new();
	let length = store
		.blobs
		.read_generation(
			outside,
			artifact.workspace_id,
			digest,
			generation,
			None,
			&mut bytes,
		)
		.await?
		.ok_or_else(|| Error::NotFound("Artifact content".into()))?;
	if length != artifact.size_bytes as u64
		|| Digest::from_bytes(Sha256::digest(&bytes).into()) != digest
	{
		return Err(damaged());
	}
	Ok(bytes)
}

/// One published version and its bytes, for whoever may read it before and after the bytes are read:
/// a withdrawal, membership loss or lease takeover meanwhile must keep them from the caller.
async fn fetch(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	authorize: impl Fn(&WorkspaceState, DateTime<Utc>) -> Result<Artifact> + Send + Sync,
) -> Result<(Artifact, Vec<u8>)> {
	let artifact = store.read_workspace(outside, ws, &authorize).await?;
	let bytes = content(store, outside, &artifact).await?;
	store.read_workspace(outside, ws, &authorize).await?;
	Ok((artifact, bytes))
}

pub(crate) async fn read_version(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	by: Principal,
	reference: ArtifactVersionRef,
) -> Result<(Artifact, Vec<u8>)> {
	fetch(store, outside, ws, move |state, now| {
		state.readable_artifact(by, reference, now).cloned()
	})
	.await
}

pub(crate) async fn read(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	reference: ArtifactVersionRef,
) -> Result<Vec<u8>> {
	let by = Principal::Run(auth);
	let (_, bytes) = read_version(store, outside, auth.workspace_id, by, reference).await?;
	Ok(bytes)
}

pub(super) async fn download(
	store: &Store,
	outside: &mut OutsideTx,
	actor: &Actor,
	ws: WorkspaceId,
	reference: ArtifactVersionRef,
) -> crate::Result<Reply> {
	let (person, by) = (
		actor.person,
		actor
			.run
			.map_or(Principal::Person(actor.person), Principal::Run),
	);
	let (artifact, bytes) = fetch(store, outside, ws, move |state, now| {
		state.access(person)?;
		state.readable_artifact(by, reference, now).cloned()
	})
	.await?;
	let mut reply = Reply::empty(StatusCode::OK);
	reply.body = bytes.into();
	reply.headers.insert(
		"content-type",
		HeaderValue::from_str(&artifact.media_type)
			.unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
	);
	reply.headers.insert(
		"content-disposition",
		HeaderValue::from_static("attachment"),
	);
	reply.headers.insert(
		"x-content-type-options",
		HeaderValue::from_static("nosniff"),
	);
	reply.headers.insert(
		"cache-control",
		HeaderValue::from_static("private, no-store"),
	);
	Ok(reply)
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_application::test_support::participants;

	/// Regression: a recovered call read its private file first, and was refused when that was gone
	/// though the version had been published.
	#[test]
	fn a_recovered_call_finds_its_publication_without_the_bytes() {
		let now = Utc::now();
		let (mut state, runs) = participants(2, now);
		let (auth, peer) = (runs[0], runs[1]);
		let input = json!({
			"invocation_id": Uuid::new_v4(), "name": "routed-skills.json",
			"media_type": "application/json",
		});
		let request = |input: &Value| Request::parse(input.clone()).unwrap();
		let first = request(&input);
		let find = |state: &WorkspaceState, input: &Value, auth, digest| {
			request(input).published(state, auth, digest, now)
		};
		assert!(find(&state, &input, auth, None).unwrap().is_none());

		let digest = Digest::from_bytes(Sha256::digest(b"[]").into());
		let key = format!("{digest}/g2{}", first.binding());
		let task = state.task(auth.task_id).unwrap();
		let new = first
			.metadata
			.record(task, digest, 2, key, &first.media_type)
			.unwrap();
		let version = state.publish(auth, new, None, now).unwrap();
		let found = find(&state, &input, auth, None).unwrap().unwrap();
		assert_eq!(found.reference(), version.reference());
		assert!(find(&state, &input, peer, None).unwrap().is_none());

		let mut other_call = input.clone();
		other_call["invocation_id"] = json!(Uuid::new_v4());
		assert!(find(&state, &other_call, auth, None).unwrap().is_none());
		let mut other_request = input.clone();
		other_request["name"] = json!("other.json");
		let other_bytes = Digest::from_bytes(Sha256::digest(b"{}").into());
		for refused in [
			find(&state, &other_request, auth, None),
			find(&state, &input, auth, Some(other_bytes)),
		] {
			assert!(matches!(refused, Err(Error::Conflict(_))));
		}
	}
}
