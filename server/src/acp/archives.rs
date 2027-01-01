//! What a Run's turns leave for each other: the harness's session and the Agent's `/work`. Every
//! turn saves archives of its own, so that a turn that got lost can be taken again from the ones
//! before it. The Run's context says where they are.
use super::*;
use aidash_application::ports::blob_store::{FencedBlobs, StorageGeneration};
use aidash_domain::capabilities::Digest;

const CONTEXT: &str = "acp_archives";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
	Session,
	Work,
}

impl Kind {
	pub fn parse(name: &str) -> Option<Self> {
		match name {
			"session" => Some(Self::Session),
			"work" => Some(Self::Work),
			_ => None,
		}
	}

	fn limit(self) -> u64 {
		match self {
			Self::Session => 256 << 20,
			Self::Work => 1 << 30,
		}
	}
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Saved {
	operation: OperationId,
	kind: Kind,
	#[serde(with = "super::digest_text")]
	digest: Digest,
	generation: i64,
	size: u64,
}

type Index = Vec<Saved>;

pub(super) fn new_generation() -> app::Result<StorageGeneration> {
	StorageGeneration::from_column(((Uuid::new_v4().as_u128() >> 65) as i64).max(2))
}

fn index(state: &WorkspaceState, auth: RunAuthority) -> app::Result<Index> {
	let kept = state.task(auth.task_id)?.kept(auth.run_id, CONTEXT)?;
	Ok(kept.unwrap_or_default())
}

async fn discard(store: &Store, outside: &mut OutsideTx, ws: WorkspaceId, unused: Index) {
	for old in unused {
		let deleted = match StorageGeneration::from_column(old.generation) {
			Ok(generation) => {
				store
					.blobs
					.delete_generation(outside, ws, old.digest, generation)
					.await
			}
			Err(error) => Err(error),
		};
		if let Err(error) = deleted {
			tracing::warn!(%error, workspace = %ws, "Could not delete an External Agent archive");
		}
	}
}

/// The archive that `turn` goes on from, if there is one.
/// Verify only committed work. A transient storage error must not discard a checkpoint.
pub(super) async fn verified_turn(
	store: &Store,
	outside: &mut OutsideTx,
	turn: aidash_harness::acp::Turn,
) -> app::Result<aidash_harness::acp::Turn> {
	let Some(expected) = turn.work else {
		return Ok(turn);
	};
	let auth = turn.authority;
	let operation = turn.operation;
	let (saved, copies) = store
		.read_task(
			outside,
			auth.workspace_id,
			auth.task_id,
			move |state, now| {
				aidash_harness::acp::turn(state, auth, operation, now)?;
				Ok((
					index(state, auth)?,
					aidash_harness::acp::WorkCheckpoints::load(
						state.task(auth.task_id)?,
						auth.run_id,
					)?,
				))
			},
		)
		.await?;
	let Some(latest) = copies.latest else {
		return Ok(turn);
	};
	if latest.operation != expected {
		return Err(app::Error::Conflict("Work checkpoint changed".into()));
	}
	let mut fallback = None;
	for copy in std::iter::once(latest).chain(copies.fallback) {
		let Some(file) = saved
			.iter()
			.find(|entry| entry.kind == Kind::Work && entry.operation == copy.operation)
		else {
			continue;
		};
		let generation = StorageGeneration::from_column(file.generation)?;
		match store
			.blobs
			.verify_generation(
				outside,
				auth.workspace_id,
				file.digest,
				generation,
				file.size,
			)
			.await
		{
			Ok(true) if copy.operation == expected => {
				let mut turn = turn;
				turn.prompt.push_str(&format!("\n\nA new Pod restores /work from {}. Check .archiveignore and rebuild excluded dependencies only as needed. Respect pinned versions.",copy.saved_at));
				return Ok(turn);
			}
			Ok(true) => {
				fallback = Some(copy.operation);
				break;
			}
			Ok(false) => (),
			Err(app::Error::Conflict(reason)) if reason == "OBJECT_INTEGRITY" => (),
			Err(error) => return Err(error),
		}
	}
	let quota_bytes = crate::worker::checkpoint_quota()
		.unwrap_or_else(|_| aidash_domain::CheckpointPolicy::default().quota_bytes);
	store
		.transact_task(
			outside,
			auth.workspace_id,
			auth.task_id,
			move |state, now| {
				aidash_harness::acp::recover_work_with_quota(
					state,
					auth,
					operation,
					expected,
					fallback,
					quota_bytes,
					now,
				)
			},
		)
		.await
}

pub(super) async fn restore(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	operation: OperationId,
	kind: Kind,
) -> app::Result<Option<ResponseBody>> {
	let saved = store
		.read_workspace(outside, auth.workspace_id, move |state, now| {
			let turn = aidash_harness::acp::turn(state, auth, operation, now)?;
			let from = match kind {
				Kind::Session => turn.session.map(|(_, saved_by)| saved_by),
				Kind::Work => turn.work,
			};
			Ok(index(state, auth)?
				.into_iter()
				.find(|saved| Some(saved.operation) == from && saved.kind == kind))
		})
		.await?;
	let Some(saved) = saved else {
		return Ok(None);
	};
	let generation = StorageGeneration::from_column(saved.generation)?;
	Ok(Some(stream(
		store.clone(),
		auth.workspace_id,
		saved.digest,
		generation,
		saved.size,
	)))
}

/// Send a blob while it is read. A read that breaks off ends the connection before the announced
/// length, so nobody takes the part for the whole.
fn stream(
	store: Store,
	ws: WorkspaceId,
	digest: Digest,
	generation: StorageGeneration,
	size: u64,
) -> ResponseBody {
	let (mut sink, mut source) = tokio::io::duplex(256 << 10);
	tokio::spawn(async move {
		let read = try_isolated_root(move |outside| {
			Box::pin(async move {
				store
					.blobs
					.read_generation(outside, ws, digest, generation, None, &mut sink)
					.await
			})
		})
		.await;
		if !matches!(read, Ok(Ok(Some(_)))) {
			tracing::warn!(workspace = %ws, "An External Agent archive could not be read");
		}
	});
	let frames = async_stream::stream! {
		loop {
			let mut chunk = BytesMut::with_capacity(64 << 10);
			match source.read_buf(&mut chunk).await {
				Ok(count) if count > 0 => yield Ok(Frame::data(chunk.freeze())),
				_ => break,
			}
		}
	};
	let mut response = http::Response::new(StreamBody::new(frames).boxed_unsync());
	let headers = response.headers_mut();
	headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/gzip"));
	headers.insert(CONTENT_LENGTH, size.into());
	response
}

/// Take the archive that a turn leaves. A turn that was stopped still sends it. Once the Run is
/// over nobody goes on from it, and it is not kept.
pub(super) async fn save<B: Upload>(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	operation: OperationId,
	kind: Kind,
	body: B,
) -> app::Result<()> {
	let ws = auth.workspace_id;
	let is_over = store
		.read_workspace(outside, ws, move |state, _| over(state, auth))
		.await?;
	let mut input = BodyReader::new(body, kind.limit());
	if is_over {
		tokio::io::copy(&mut input, &mut tokio::io::sink())
			.await
			.map_err(unreadable)?;
		return Ok(());
	}
	let staged = store
		.blobs
		.stage_stream(outside, ws, Box::pin(input))
		.await?;
	let (digest, size, generation) = (staged.digest(), staged.size(), new_generation()?);
	store
		.blobs
		.publish_staged(outside, staged, generation)
		.await?;
	let new = Saved {
		operation,
		kind,
		digest,
		generation: generation.get(),
		size,
	};
	let kept = new.clone();
	let unused = store
		.transact(outside, ws, move |state, now| {
			if over(state, auth)? {
				return Ok(vec![kept]);
			}
			if kind == Kind::Work {
				aidash_harness::acp::stage_work(state, auth, operation, size, digest, now)?;
			}
			let is_old = |saved: &Saved| saved.operation == operation && saved.kind == kind;
			let (old, mut saved): (Index, Index) =
				index(state, auth)?.into_iter().partition(is_old);
			saved.push(kept);
			state
				.task_mut(auth.task_id)?
				.keep(auth.run_id, CONTEXT, &saved)?;
			Ok(old)
		})
		.await;
	match unused {
		Ok(unused) => {
			discard(store, outside, ws, unused).await;
			Ok(())
		}
		Err(error) => {
			discard(store, outside, ws, vec![new]).await;
			Err(error)
		}
	}
}

fn over(state: &WorkspaceState, auth: RunAuthority) -> app::Result<bool> {
	let phase = state.task(auth.task_id)?.run(auth.run_id)?.phase;
	Ok(phase.has_ended())
}

/// Delete what no later turn can go on from. The next one starts with the archives of `turn`, or
/// with those that `turn` itself saves.
pub(super) async fn prune(
	store: &Store,
	outside: &mut OutsideTx,
	turn: &aidash_harness::acp::Turn,
) -> app::Result<()> {
	let auth = turn.authority;
	let session = turn.session.as_ref().map(|(_, saved_by)| *saved_by);
	let (operation, work) = (turn.operation, turn.work);
	let split = move |state: &WorkspaceState| -> app::Result<(Index, Index)> {
		let copies =
			aidash_harness::acp::WorkCheckpoints::load(state.task(auth.task_id)?, auth.run_id)?;
		let fallback = copies.fallback.map(|copy| copy.operation);
		let is_used = |saved: &Saved| {
			saved.operation == operation
				|| match saved.kind {
					Kind::Session => Some(saved.operation) == session,
					Kind::Work => {
						Some(saved.operation) == work || Some(saved.operation) == fallback
					}
				}
		};
		Ok(index(state, auth)?.into_iter().partition(is_used))
	};
	let is_clean = store
		.read_workspace(outside, auth.workspace_id, move |state, _| {
			Ok(split(state)?.1.is_empty())
		})
		.await?;
	if is_clean {
		return Ok(());
	}
	let unused = store
		.transact(outside, auth.workspace_id, move |state, _| {
			let (used, unused) = split(state)?;
			if !unused.is_empty() {
				state
					.task_mut(auth.task_id)?
					.keep(auth.run_id, CONTEXT, &used)?;
			}
			Ok(unused)
		})
		.await?;
	discard(store, outside, auth.workspace_id, unused).await;
	Ok(())
}

/// Delete every archive of a Run whose Scratch Space goes.
pub(crate) async fn purge(
	store: &Store,
	outside: &mut OutsideTx,
	space: aidash_domain::ScratchSpace,
) -> app::Result<()> {
	let unused = store
		.transact(outside, space.workspace_id, move |state, _| {
			let task = state.task_mut(space.task_id)?;
			let removed = task
				.contexts
				.get_mut(&space.run_id)
				.and_then(Value::as_object_mut)
				.and_then(|context| context.remove(CONTEXT));
			let index: Index = removed.map_or_else(|| Ok(Vec::new()), serde_json::from_value)?;
			Ok(index)
		})
		.await?;
	discard(store, outside, space.workspace_id, unused).await;
	Ok(())
}

/// How many bytes are kept for a Run, by the operation that saved them.
#[cfg(test)]
pub(super) fn sizes(
	state: &WorkspaceState,
	auth: RunAuthority,
) -> app::Result<std::collections::BTreeMap<(OperationId, Kind), u64>> {
	Ok(index(state, auth)?
		.into_iter()
		.map(|saved| ((saved.operation, saved.kind), saved.size))
		.collect())
}
