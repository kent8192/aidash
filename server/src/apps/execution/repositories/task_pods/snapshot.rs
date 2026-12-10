//! A read-only view of a live or stopped Task's upper, backed by a Runner archive.
use super::*;
use aidash_domain::capabilities::Digest;
use aidash_integrations::runner::RunnerHttp;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _};

#[derive(Clone, Copy, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Entry {
	File { offset: u64, size: u64 },
	Deleted,
	Opaque,
	Directory,
	Unsupported,
}

pub(super) struct Snapshot {
	pub runner: RunnerHttp,
	pub binding: TaskPlacement,
	pub id: Uuid,
}

/// Keeps the Runner's error typed so a caller can tell a Runner-side failure from a database one.
fn external(
	error: aidash_application::ports::capabilities::execution_pod::ExecutionPodError,
) -> Error {
	Error::Runner(error)
}

#[derive(Deserialize)]
pub(super) struct Member {
	pub path: String,
	#[serde(flatten)]
	pub entry: Entry,
	pub metadata: serde_json::Value,
}

impl Snapshot {
	pub async fn entries(&self) -> Result<BTreeMap<String, Entry>> {
		Ok(self
			.members()
			.await?
			.into_iter()
			.map(|(p, m)| (p, m.entry))
			.collect())
	}

	pub async fn members(&self) -> Result<BTreeMap<String, Member>> {
		#[derive(Deserialize)]
		struct Page {
			entries: Vec<Member>,
			next: Option<u64>,
		}
		self.runner
			.layer_snapshot(&self.binding, self.id)
			.await
			.map_err(external)?;
		let mut offset = 0;
		let mut entries = BTreeMap::new();
		loop {
			let page: Page = serde_json::from_value(
				self.runner
					.layer_manifest(&self.binding, self.id, offset)
					.await
					.map_err(external)?,
			)?;
			for member in page.entries {
				if entries.insert(member.path.clone(), member).is_some() {
					return Err(Error::Invalid("duplicate Task Layer path".into()));
				}
			}
			let Some(next) = page.next else { break };
			if next <= offset {
				return Err(Error::Invalid("invalid snapshot cursor".into()));
			}
			offset = next;
		}
		Ok(entries)
	}

	pub async fn file(&self, offset: u64, size: u64) -> Result<(Digest, tokio::fs::File)> {
		let mut file = tokio::fs::File::from_std(tempfile::tempfile()?);
		let mut hashed = Sha256::new();
		let mut received = 0;
		while received < size {
			let limit = (size - received).min(1 << 20);
			let position = offset
				.checked_add(received)
				.ok_or_else(|| Error::Invalid("invalid snapshot range".into()))?;
			let bytes = self
				.runner
				.layer_chunk(&self.binding, self.id, position, limit)
				.await
				.map_err(external)?;
			if bytes.len() as u64 != limit {
				return Err(Error::Invalid("truncated snapshot member".into()));
			}
			hashed.update(&bytes);
			file.write_all(&bytes).await?;
			received += limit;
		}
		file.rewind().await?;
		Ok((Digest::from_bytes(hashed.finalize().into()), file))
	}

	pub async fn release(&self) -> Result<()> {
		self.runner
			.release_checkpoint(&self.binding, self.id)
			.await
			.map_err(external)
	}
}
