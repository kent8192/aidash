//! Fenced reads of the guest's work tree and installed packages (ADR 0295).
use super::*;
use crate::kube_transport::Execution;
use aidash_runner_protocol::task::{
	PackageInventoryResponse, ScratchArchiveFacts, ScratchArchiveReadRequest,
	ScratchArchiveWriteRequest, ScratchArchiveWritten, ScratchFingerprint,
	scratch_archive_stream_limit,
};
use axum::body::{Body, Bytes};
use futures::{StreamExt, stream};
use serde::de::DeserializeOwned;
use tokio::{
	fs::File,
	io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
	sync::mpsc,
};

const HELPER: &str = "/opt/aidash/aidash-pod-helper";
const ROOTFS: &str = "/scratch-system/image-root/rootfs";
// Use the mount as seen by guest writers, including in /proc/*/fd.
const WORK: &str = "/scratch-system/image-root/rootfs/work";
const FRAME_LIMIT: usize = 2 << 20;
const COPY_LIMIT: Duration = Duration::from_secs(1800);

fn completed(done: Execution) -> Reply<Vec<u8>> {
	match done.outcome {
		Outcome::Remote(status)
			if status.status.as_deref() == Some("Success") && !done.stdout.truncated =>
		{
			Ok(done.stdout.data)
		}
		Outcome::Remote(status)
			if status.status.as_deref() == Some("Failure") && !done.stderr.truncated =>
		{
			Err(match done.stderr.data.trim_ascii() {
				b"stale Task Pod generation" => stale(),
				b"Pod suspended" => refusal(
					StatusCode::CONFLICT,
					Code::PodSuspended,
					"Execution Pod is suspended",
				),
				data => serde_json::from_slice(data)
					.map(Failure::scratch)
					.unwrap_or_else(|_| unavailable()),
			})
		}
		_ => Err(unavailable()),
	}
}

fn decode<T: DeserializeOwned>(done: Execution) -> Reply<T> {
	serde_json::from_slice(&completed(done)?).map_err(|_| unavailable())
}

impl Bound {
	async fn scratch_exec(&self, args: &[&str]) -> Reply<Exec> {
		self.target().await?;
		let command = std::iter::once(HELPER)
			.chain(args.iter().copied())
			.map(String::from)
			.collect();
		Ok(Exec {
			pod: self.pod.clone(),
			container: "execution".into(),
			command: self.scope.fence_exec(command)?,
			input: vec![],
			cap: FRAME_LIMIT,
			deadline: COPY_LIMIT,
		})
	}

	pub(crate) async fn scratch_fingerprint(&self, quota: u64) -> Reply<ScratchFingerprint> {
		let request = self
			.scratch_exec(&["scratch-fingerprint", WORK, &quota.to_string()])
			.await?;
		decode(self.scope.kube.exec(request).await)
	}

	pub(crate) async fn packages(&self) -> Reply<PackageInventoryResponse> {
		let mut request = self.scratch_exec(&["packages", ROOTFS]).await?;
		request.cap = 64 << 20;
		request.deadline = Duration::from_secs(45);
		decode(self.scope.kube.exec(request).await)
	}

	fn spool(&self) -> Reply<File> {
		tempfile::tempfile_in(&self.scope.global_root)
			.map(File::from_std)
			.map_err(unwritten)
	}

	pub(crate) async fn scratch_archive(
		&self,
		request: ScratchArchiveReadRequest,
	) -> Reply<(ScratchArchiveFacts, Body)> {
		if let Some(expected) = request.expected_fingerprint.as_deref()
			&& (expected.len() != 64
				|| !expected
					.bytes()
					.all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
		{
			return Err(bad());
		}
		let _copy = self
			.scope
			.session_lock(format!("checkpoint:{}", self.pod))?
			.lock_owned()
			.await;
		let quota = request.quota_bytes.to_string();
		let mut args = vec!["scratch-archive", WORK, &quota];
		if request.unfiltered {
			args.push("--unfiltered");
		}
		if request.require_quiet {
			args.push("--require-quiet");
		}
		if let Some(expected) = request.expected_fingerprint.as_deref() {
			args.push("--expected-fingerprint");
			args.push(expected);
		}
		let exec = self.scratch_exec(&args).await?;
		let (tx, rx) = mpsc::channel(4);
		// Do not release even the headers until both the helper's final status
		// and the transfer of the verified file have been confirmed.
		let pod_storage_bytes = self
			.scope
			.placement
			.as_ref()
			.and_then(|p| p["capacity"]["storage_bytes"].as_u64());
		let stream_limit = scratch_archive_stream_limit(request.quota_bytes, pod_storage_bytes);
		let mut file = self.spool()?;
		let (done, received) = tokio::join!(
			self.scope.kube.exec_output(exec, tx),
			receive(rx, &mut file, request.quota_bytes, stream_limit)
		);
		completed(done)?;
		let facts = received?;
		file.flush().await.map_err(unwritten)?;
		file.rewind().await.map_err(unwritten)?;
		let stream = stream::try_unfold(file, |mut file| async move {
			let mut chunk = vec![0; 64 << 10];
			let n = file.read(&mut chunk).await?;
			chunk.truncate(n);
			Ok::<_, std::io::Error>((n != 0).then_some((chunk, file)))
		});
		Ok((facts, Body::from_stream(stream)))
	}

	pub(crate) async fn scratch_restore(
		&self,
		controller: &Controller,
		request: ScratchArchiveWriteRequest,
		body: Body,
	) -> Reply<ScratchArchiveWritten> {
		let p = self.scope.placement.as_ref().ok_or_else(bad)?;
		let pod_storage_bytes = p["capacity"]["storage_bytes"].as_u64();
		let stream_limit = scratch_archive_stream_limit(request.quota_bytes, pod_storage_bytes);
		// An interrupted HTTP upload must not start a destructive replacement.
		// Do not hold the checkpoint lock while waiting for a slow client.
		let mut file = self.spool()?;
		let mut chunks = body.into_data_stream();
		let mut received_bytes = 0u64;
		while let Some(chunk) = chunks.next().await {
			let chunk = chunk.map_err(|_| {
				crate::too_large("Scratch archive upload exceeded its limit or was interrupted")
			})?;
			received_bytes = received_bytes.saturating_add(chunk.len() as u64);
			if received_bytes > stream_limit {
				return Err(crate::too_large(
					"Scratch archive upload exceeded Pod storage/quota stream limit",
				));
			}
			file.write_all(&chunk).await.map_err(unwritten)?;
		}
		file.flush().await.map_err(unwritten)?;
		file.rewind().await.map_err(unwritten)?;
		let _copy = self
			.scope
			.session_lock(format!("checkpoint:{}", self.pod))?
			.lock_owned()
			.await;
		controller.confirm_live_restore(p).await?;
		let quota = request.quota_bytes.to_string();
		let mut args = vec!["scratch-restore", WORK, &quota];
		if request.replace {
			args.push("--replace");
		}
		let exec = self.scratch_exec(&args).await?;
		decode(self.scope.kube.exec_stream(exec, Box::new(file)).await)
	}
}

/// The helper writes one JSON line (facts and compressed digest) followed by
/// the gzip stream. Kubernetes may split that line at any byte.
async fn receive(
	mut chunks: mpsc::Receiver<Bytes>,
	file: &mut File,
	quota: u64,
	stream_limit: u64,
) -> Reply<ScratchArchiveFacts> {
	#[derive(serde::Deserialize)]
	struct Frame {
		#[serde(flatten)]
		facts: ScratchArchiveFacts,
		gzip_sha256: String,
	}
	let mut line = Vec::new();
	let mut frame: Option<Frame> = None;
	let mut hash = Sha256::new();
	let mut size = 0u64;
	while let Some(chunk) = chunks.recv().await {
		let mut data = chunk.as_ref();
		if frame.is_none() {
			let end = data.iter().position(|b| *b == b'\n').unwrap_or(data.len());
			if line.len() + end > FRAME_LIMIT {
				return Err(unavailable());
			}
			line.extend_from_slice(&data[..end]);
			if end == data.len() {
				continue;
			}
			frame = Some(serde_json::from_slice(&line).map_err(|_| unavailable())?);
			data = &data[end + 1..];
		}
		size = size.saturating_add(data.len() as u64);
		if size > stream_limit {
			return Err(unavailable());
		}
		hash.update(data);
		file.write_all(data).await.map_err(unwritten)?;
	}
	let frame = frame.ok_or_else(unavailable)?;
	if size == 0 || frame.facts.bytes > quota || hex::encode(hash.finalize()) != frame.gzip_sha256 {
		return Err(unavailable());
	}
	Ok(frame.facts)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn archive_stream_limit_scales_beyond_2gib_with_quota_and_bounds_by_pod_storage() {
		let four_gib = 4u64 << 30;
		let ten_gib = 10u64 << 30;
		// R2-M4 & R3-L1: 4 GiB quota on a 10 GiB Pod allows >4 GiB compressed stream + overhead.
		let limit = scratch_archive_stream_limit(four_gib, Some(ten_gib));
		assert!(limit > four_gib);
		assert!(limit < ten_gib);
		// Requested quota above Pod storage is still bounded by Pod storage + overhead.
		let bounded = scratch_archive_stream_limit(100u64 << 30, Some(ten_gib));
		assert_eq!(
			bounded,
			scratch_archive_stream_limit(ten_gib, Some(ten_gib))
		);
		// Hard ceiling protects against absurd quota without Pod storage info.
		assert_eq!(
			scratch_archive_stream_limit(u64::MAX, None),
			aidash_runner_protocol::task::ARCHIVE_STREAM_CEILING_BYTES
		);
	}
}
