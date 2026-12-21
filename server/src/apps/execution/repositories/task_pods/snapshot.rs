//! A read-only view of a Task's upper: the archive the Runner streams in its
//! checkpoint answer while the Layer holds its volume, else the saved copy of
//! that archive in the blob store (#1731, ADR 0180).
use super::*;
use crate::apps::execution::models::task_pods::LayerCheckpoint;
use aidash_application::ports::blob_store::BlobStore;
use aidash_domain::capabilities::Digest;
use aidash_domain::scratch::lifecycle::CheckpointState;
use aidash_integrations::runner::RunnerHttp;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

#[derive(Clone, Copy, Deserialize, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Entry {
	File { offset: u64, size: u64 },
	Deleted,
	Opaque,
	Directory,
	Unsupported,
}

pub(super) struct Snapshot {
	source: Source,
	pub binding: TaskPlacement,
	pub id: Uuid,
	/// The archive, read once: its length and a temporary file holding it.
	archive: tokio::sync::OnceCell<(u64, std::fs::File)>,
}

/// Only the blob-backed constructors below can produce a saved copy.
/// Locked Fold and Stint callers cannot pass a live volume reader.
pub(super) struct SavedSnapshot(Snapshot);

impl std::ops::Deref for SavedSnapshot {
	type Target = Snapshot;

	fn deref(&self) -> &Snapshot {
		&self.0
	}
}

/// Where a Snapshot reads the Layer's upper.
enum Source {
	/// The Runner streams it from the Layer's volume. Boxed: the client is
	/// several times the size of the stored variant.
	Runner(Box<RunnerHttp>),
	/// The immutable archive streamed when the copy was taken.
	Stored {
		blobs: std::sync::Arc<dyn BlobStore>,
		tenant: String,
		digest: Digest,
	},
}

/// Keeps the Runner's error typed so a caller can tell a Runner-side failure from a database one.
fn external(
	error: aidash_application::ports::capabilities::execution_pod::ExecutionPodError,
) -> Error {
	Error::from(error)
}

#[derive(Deserialize)]
pub(super) struct Member {
	#[serde(flatten)]
	pub entry: Entry,
	pub metadata: serde_json::Value,
}

impl Snapshot {
	fn with(source: Source, binding: TaskPlacement) -> Self {
		Self {
			source,
			binding,
			id: Uuid::new_v4(),
			archive: tokio::sync::OnceCell::new(),
		}
	}

	/// The upper on a volume the caller has placed, through the Runner.
	pub fn from_volume(runner: RunnerHttp, binding: TaskPlacement) -> Self {
		Self::with(Source::Runner(Box::new(runner)), binding)
	}

	/// The saved copy of a Layer without a volume; `None` while it holds
	/// one, has no copy, or was discarded.
	pub async fn of_copy(
		store: &Store,
		tx: &mut dyn TransactionExecutor,
		pod: &TaskPod,
	) -> Result<Option<Self>> {
		let (layer, binding) = super::pinned_layer(tx, pod).await?;
		if layer.has_volume {
			return Ok(None);
		}
		Self::copy_of(store, tx, &layer, binding).await
	}

	/// The saved copy of a Layer with a known digest, read from the blob store
	/// without contacting the Runner (#1735).
	pub(super) async fn saved_of_digest(
		blobs: std::sync::Arc<dyn BlobStore>,
		tx: &mut dyn TransactionExecutor,
		layer: &TaskLayer,
		digest: Digest,
	) -> Result<SavedSnapshot> {
		Ok(SavedSnapshot(Self::with(
			Source::Stored {
				blobs,
				tenant: layer.tenant.clone(),
				digest,
			},
			stored_placement(tx, layer).await?,
		)))
	}

	/// The Layer's newest saved copy, if any, read from the blob store without
	/// contacting the Runner (#1735). `None` when the Layer has no saved copy
	/// or was discarded.
	pub(super) async fn saved_of(
		blobs: std::sync::Arc<dyn BlobStore>,
		tx: &mut dyn TransactionExecutor,
		layer: &TaskLayer,
	) -> Result<Option<SavedSnapshot>> {
		if layer.discarded {
			return Ok(None);
		}
		let Some(digest) = saved_copy(tx, layer).await? else {
			return Ok(None);
		};
		Ok(Some(Self::saved_of_digest(blobs, tx, layer, digest).await?))
	}

	async fn copy_of(
		store: &Store,
		tx: &mut dyn TransactionExecutor,
		layer: &TaskLayer,
		binding: TaskPlacement,
	) -> Result<Option<Self>> {
		if layer.discarded {
			return Ok(None);
		}
		let Some(digest) = saved_copy(tx, layer).await? else {
			return Ok(None);
		};
		Ok(Some(Self::with(
			Source::Stored {
				blobs: store.capabilities.blob_store().await?,
				tenant: layer.tenant.clone(),
				digest,
			},
			binding,
		)))
	}

	pub async fn entries(&self) -> Result<BTreeMap<String, Entry>> {
		Ok(self
			.members()
			.await?
			.into_iter()
			.map(|(p, m)| (p, m.entry))
			.collect())
	}

	pub async fn members(&self) -> Result<BTreeMap<String, Member>> {
		let (len, file) = self.archive().await?;
		read_tar_members(file, *len)
	}

	/// The members a volume reclamation reads. The Runner streams the
	/// archive from the volume itself, so it is always local.
	pub async fn members_for_release(&self) -> Result<BTreeMap<String, Member>> {
		self.members().await
	}

	/// The Layer's upper as the Runner streams it in the checkpoint answer
	/// (#1731), or its saved copy: the Runner stages no copy, so the server
	/// reads the archive once into a temporary file and reads members from
	/// there.
	async fn archive(&self) -> Result<&(u64, std::fs::File)> {
		self.archive
			.get_or_try_init(|| async {
				let runner = match &self.source {
					Source::Runner(runner) => runner,
					Source::Stored {
						blobs,
						tenant,
						digest,
					} => return download_verified_blob(blobs.as_ref(), tenant, *digest).await,
				};
				let mut reader = runner
					.snapshot_stream(&serde_json::json!({"stint_id": self.id}), &self.binding)
					.await
					.map_err(external)?;
				let mut file = tokio::fs::File::from_std(tempfile::tempfile()?);
				let total = tokio::io::copy(&mut reader, &mut file).await?;
				file.flush().await?;
				let mut file = file.into_std().await;
				file.seek(SeekFrom::Start(0))?;
				Ok::<_, Error>((total, file))
			})
			.await
	}

	pub async fn file(&self, offset: u64, size: u64) -> Result<(Digest, tokio::fs::File)> {
		let (len, archive) = self.archive().await?;
		if offset.checked_add(size).is_none_or(|end| end > *len) {
			return Err(Error::Invalid("invalid snapshot range".into()));
		}
		let (digest, file) = extract_tar_file(archive, offset, size)?;
		Ok((digest, tokio::fs::File::from_std(file)))
	}
}

async fn stored_placement(
	tx: &mut dyn TransactionExecutor,
	layer: &TaskLayer,
) -> Result<TaskPlacement> {
	let version = SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_id().eq(layer.base_version_id))
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or(Error::Forbidden)?;
	let pod = TaskPod::objects()
		.filter(TaskPod::field_layer_id().eq(Some(layer.id)))
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or(Error::Forbidden)?;
	to_binding(&pod, layer, version)
}

/// A Stowed Layer restores its selected copy. A live Layer uses the newest
/// saved checkpoint even if its Pod originally restored an older one.
pub(super) async fn saved_copy(
	tx: &mut dyn TransactionExecutor,
	layer: &TaskLayer,
) -> Result<Option<Digest>> {
	let digest = match layer.restore.as_ref().filter(|_| !layer.has_volume) {
		Some(digest) => Some(digest.clone()),
		None => LayerCheckpoint::objects()
			.filter(LayerCheckpoint::field_layer_id().eq(layer.id))
			.filter(LayerCheckpoint::field_state().eq(CheckpointState::Saved.as_str().to_owned()))
			.all_with_executor(tx)
			.await
			.map_err(DbError::from)?
			.into_iter()
			.filter(|c| c.digest.is_some())
			.max_by_key(|c| c.position)
			.and_then(|c| c.digest),
	};
	digest
		.map(|d| {
			d.parse()
				.map_err(|_| Error::Invalid("invalid Task Layer copy digest".into()))
		})
		.transpose()
}

/// Stream a blob from the durable store and verify its SHA-256 digest without
/// buffering the entire object in memory.
pub(super) async fn stream_verified_blob(
	blobs: &dyn BlobStore,
	tenant: &str,
	digest: Digest,
) -> Result<u64> {
	let mut reader = blobs
		.get(tenant, digest, None)
		.await?
		.ok_or_else(|| Error::NotFound(format!("missing Task Layer object {digest}")))?;
	let mut sha = Sha256::new();
	let mut buf = vec![0u8; 64 * 1024];
	let mut total = 0u64;
	loop {
		let n = reader.read(&mut buf).await?;
		if n == 0 {
			break;
		}
		sha.update(&buf[..n]);
		total = total
			.checked_add(n as u64)
			.ok_or_else(|| Error::Invalid("blob size overflow".into()))?;
	}
	if Digest::from_bytes(sha.finalize().into()) != digest {
		return Err(Error::Conflict(format!(
			"Task Layer object {digest} digest mismatch"
		)));
	}
	Ok(total)
}

/// Download a durable blob into a temporary file while verifying its SHA-256 digest.
pub(super) async fn download_verified_blob(
	blobs: &dyn BlobStore,
	tenant: &str,
	digest: Digest,
) -> Result<(u64, std::fs::File)> {
	let mut reader = blobs
		.get(tenant, digest, None)
		.await?
		.ok_or_else(|| Error::NotFound(format!("missing Task Layer archive {digest}")))?;
	let mut file = tokio::fs::File::from_std(tempfile::tempfile()?);
	let mut sha = Sha256::new();
	let mut buf = vec![0u8; 64 * 1024];
	let mut total = 0u64;
	loop {
		let n = reader.read(&mut buf).await?;
		if n == 0 {
			break;
		}
		sha.update(&buf[..n]);
		file.write_all(&buf[..n]).await?;
		total = total
			.checked_add(n as u64)
			.ok_or_else(|| Error::Invalid("archive size overflow".into()))?;
	}
	if Digest::from_bytes(sha.finalize().into()) != digest {
		return Err(Error::Conflict(format!(
			"Task Layer archive {digest} digest mismatch"
		)));
	}
	file.flush().await?;
	let mut std_file = file.into_std().await;
	std_file.seek(SeekFrom::Start(0))?;
	Ok((total, std_file))
}

fn parse_tar_number(field: &[u8]) -> Result<u64> {
	if field.first().is_some_and(|&b| b & 0x80 != 0) {
		// GNU/PAX base-256 positive integer encoding.
		if field[0] & 0x40 != 0 {
			return Err(Error::Invalid("negative tar base-256 number".into()));
		}
		let mut val = u64::from(field[0] & 0x3f);
		for &b in &field[1..] {
			val = val
				.checked_shl(8)
				.and_then(|v| v.checked_add(u64::from(b)))
				.ok_or_else(|| Error::Invalid("tar base-256 overflow".into()))?;
		}
		return Ok(val);
	}
	let trimmed = field.split(|&b| b == 0).next().unwrap_or(&[]);
	let s = std::str::from_utf8(trimmed)
		.map_err(|_| Error::Invalid("invalid tar octal field".into()))?
		.trim();
	if s.is_empty() {
		return Ok(0);
	}
	u64::from_str_radix(s, 8).map_err(|_| Error::Invalid("invalid tar octal number".into()))
}

fn parse_tar_string(field: &[u8]) -> Result<String> {
	let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
	std::str::from_utf8(&field[..end])
		.map(str::to_owned)
		.map_err(|_| Error::Invalid("non-UTF8 path in Task Layer checkpoint".into()))
}

fn parse_pax_records(data: &[u8], out: &mut BTreeMap<String, String>) -> Result<()> {
	let mut pos = 0;
	while pos < data.len() {
		let rest = &data[pos..];
		let Some(space) = rest.iter().position(|&b| b == b' ') else {
			return Err(Error::Invalid("malformed PAX header length".into()));
		};
		let len_str = std::str::from_utf8(&rest[..space])
			.map_err(|_| Error::Invalid("invalid PAX length".into()))?;
		let rec_len: usize = len_str
			.parse()
			.map_err(|_| Error::Invalid("invalid PAX length integer".into()))?;
		if rec_len < space + 3 || pos + rec_len > data.len() {
			return Err(Error::Invalid("truncated PAX record".into()));
		}
		let record = &rest[space + 1..rec_len];
		if !record.ends_with(b"\n") {
			return Err(Error::Invalid("PAX record missing newline".into()));
		}
		let body = &record[..record.len() - 1];
		let Some(eq) = body.iter().position(|&b| b == b'=') else {
			return Err(Error::Invalid("PAX record missing equals".into()));
		};
		let key = std::str::from_utf8(&body[..eq])
			.map_err(|_| Error::Invalid("invalid PAX key".into()))?;
		let val = std::str::from_utf8(&body[eq + 1..])
			.map_err(|_| Error::Invalid("invalid PAX value".into()))?;
		out.insert(key.to_owned(), val.to_owned());
		pos += rec_len;
	}
	Ok(())
}

/// Parse a PAX/ustar Task Layer archive into its members; a file member
/// names its byte range in the archive.
pub(super) fn read_tar_members(
	mut file: &std::fs::File,
	total_len: u64,
) -> Result<BTreeMap<String, Member>> {
	file.seek(SeekFrom::Start(0))?;
	let mut entries = BTreeMap::new();
	let mut seen_files: BTreeMap<String, (u64, u64)> = BTreeMap::new();
	let mut global_pax = BTreeMap::<String, String>::new();
	let mut next_pax = BTreeMap::<String, String>::new();
	let mut gnu_long_name: Option<String> = None;
	let mut gnu_long_link: Option<String> = None;
	let mut offset = 0u64;
	let mut header = [0u8; 512];

	while offset + 512 <= total_len {
		file.read_exact(&mut header)?;
		if header.iter().all(|&b| b == 0) {
			break;
		}
		let expected_sum = parse_tar_number(&header[148..156])?;
		let actual_sum: u64 = header
			.iter()
			.enumerate()
			.map(|(i, &b)| {
				if (148..156).contains(&i) {
					b' ' as u64
				} else {
					b as u64
				}
			})
			.sum();
		if expected_sum != actual_sum {
			return Err(Error::Invalid("corrupted tar header checksum".into()));
		}
		let typeflag = header[156];
		let mut pax = global_pax.clone();
		pax.extend(std::mem::take(&mut next_pax));
		let size = match pax.get("size") {
			Some(v) => v
				.parse::<u64>()
				.map_err(|_| Error::Invalid("invalid PAX size".into()))?,
			None => parse_tar_number(&header[124..136])?,
		};
		let data_offset = offset
			.checked_add(512)
			.ok_or_else(|| Error::Invalid("tar offset overflow".into()))?;
		let padded = size
			.checked_add(511)
			.map(|n| (n / 512) * 512)
			.ok_or_else(|| Error::Invalid("tar size overflow".into()))?;
		let next_offset = data_offset
			.checked_add(padded)
			.ok_or_else(|| Error::Invalid("tar next offset overflow".into()))?;
		if data_offset
			.checked_add(size)
			.is_none_or(|end| end > total_len)
			|| next_offset > total_len
		{
			return Err(Error::Invalid("truncated tar member in checkpoint".into()));
		}

		if matches!(typeflag, b'x' | b'g' | b'L' | b'K') {
			if size > 16 * 1024 * 1024 {
				return Err(Error::Invalid("oversized tar metadata header".into()));
			}
			let mut buf = vec![0u8; size as usize];
			file.read_exact(&mut buf)?;
			match typeflag {
				b'x' => parse_pax_records(&buf, &mut next_pax)?,
				b'g' => parse_pax_records(&buf, &mut global_pax)?,
				b'L' => {
					let s = parse_tar_string(&buf)?;
					gnu_long_name = Some(s);
				}
				b'K' => {
					let s = parse_tar_string(&buf)?;
					gnu_long_link = Some(s);
				}
				_ => {}
			}
			file.seek(SeekFrom::Start(next_offset))?;
			offset = next_offset;
			continue;
		}

		let raw_name = if let Some(p) = pax.get("path") {
			p.clone()
		} else if let Some(p) = gnu_long_name.take() {
			p
		} else {
			let name = parse_tar_string(&header[0..100])?;
			let prefix = parse_tar_string(&header[345..500])?;
			if prefix.is_empty() {
				name
			} else {
				format!("{prefix}/{name}")
			}
		};
		let raw_link = if let Some(l) = pax.get("linkpath") {
			l.clone()
		} else if let Some(l) = gnu_long_link.take() {
			l
		} else {
			parse_tar_string(&header[157..257])?
		};

		let path = raw_name.strip_prefix("./").unwrap_or(&raw_name);
		if path != "." && !path.is_empty() {
			// Runner tar directories can end in one slash. Keep empty components
			// elsewhere invalid and detect duplicate names after normalization.
			let path = if typeflag == b'5' {
				path.strip_suffix('/').unwrap_or(path)
			} else {
				path
			};
			aidash_domain::registry::rules::validate_path(path)?;
			let path = path.to_owned();
			let mode = parse_tar_number(&header[100..108])?;
			let uid = match pax.get("uid") {
				Some(v) => v
					.parse::<u64>()
					.map_err(|_| Error::Invalid("invalid PAX uid".into()))?,
				None => parse_tar_number(&header[108..116])?,
			};
			let gid = match pax.get("gid") {
				Some(v) => v
					.parse::<u64>()
					.map_err(|_| Error::Invalid("invalid PAX gid".into()))?,
				None => parse_tar_number(&header[116..124])?,
			};
			let mtime = match pax.get("mtime") {
				Some(v) => v
					.parse::<f64>()
					.map_err(|_| Error::Invalid("invalid PAX mtime".into()))?,
				None => parse_tar_number(&header[136..148])? as f64,
			};
			let ctime_ns = pax
				.get("AIDASH.ctime_ns")
				.and_then(|v| v.parse::<i64>().ok())
				.filter(|&n| n != 0);
			let devmajor = parse_tar_number(&header[329..337])?;
			let devminor = parse_tar_number(&header[337..345])?;

			let mut xattrs = serde_json::Map::new();
			let mut opaque = false;
			for (k, v) in &pax {
				if let Some(attr) = k.strip_prefix("AIDASH.xattr.") {
					if matches!(attr, "trusted.overlay.opaque" | "user.overlay.opaque")
						&& v == "eQ=="
					{
						opaque = true;
					}
					if attr.starts_with("user.") && !attr.starts_with("user.overlay.") {
						xattrs.insert(attr.to_owned(), serde_json::Value::String(v.clone()));
					}
				}
			}

			let entry = match typeflag {
				b'0' | b'\0' => {
					seen_files.insert(path.clone(), (data_offset, size));
					Entry::File {
						offset: data_offset,
						size,
					}
				}
				b'1' => {
					let link_target = raw_link.strip_prefix("./").unwrap_or(&raw_link);
					let (file_off, file_sz) = if let (Some(off), Some(sz)) =
						(pax.get("AIDASH.file_offset"), pax.get("AIDASH.file_size"))
					{
						let off = off
							.parse::<u64>()
							.map_err(|_| Error::Invalid("invalid hardlink offset".into()))?;
						let sz = sz
							.parse::<u64>()
							.map_err(|_| Error::Invalid("invalid hardlink size".into()))?;
						(off, sz)
					} else if let Some(&(off, sz)) = seen_files.get(link_target) {
						(off, sz)
					} else {
						return Err(Error::Invalid("unresolvable hardlink in checkpoint".into()));
					};
					if file_off.checked_add(file_sz).is_none_or(|end| end > offset) {
						return Err(Error::Invalid(
							"invalid hardlink range in checkpoint".into(),
						));
					}
					Entry::File {
						offset: file_off,
						size: file_sz,
					}
				}
				b'3' if devmajor == 0 && devminor == 0 => Entry::Deleted,
				b'5' => {
					if opaque {
						Entry::Opaque
					} else {
						Entry::Directory
					}
				}
				_ => Entry::Unsupported,
			};

			let symlink = (typeflag == b'2').then_some(raw_link.as_str());
			let hardlink =
				(typeflag == b'1').then(|| raw_link.strip_prefix("./").unwrap_or(&raw_link));
			let fifo = typeflag == b'6';
			let metadata = serde_json::json!({
				"mode": mode,
				"uid": uid,
				"gid": gid,
				"ctime_ns": ctime_ns,
				"mtime": mtime,
				"symlink": symlink,
				"hardlink": hardlink,
				"fifo": fifo,
				"xattrs": xattrs,
			});
			let member = Member { entry, metadata };
			if entries.insert(path, member).is_some() {
				return Err(Error::Invalid(
					"duplicate Task Layer path in checkpoint".into(),
				));
			}
		}

		file.seek(SeekFrom::Start(next_offset))?;
		offset = next_offset;
	}
	Ok(entries)
}

/// Compute the SHA-256 digest of one file slice in a verified tar archive without
/// copying it to a second temporary file.
pub(super) fn hash_tar_file(
	mut tar_file: &std::fs::File,
	offset: u64,
	size: u64,
) -> Result<Digest> {
	tar_file.seek(SeekFrom::Start(offset))?;
	let mut sha = Sha256::new();
	let mut remaining = size;
	let mut buf = vec![0u8; 64 * 1024];
	while remaining > 0 {
		let want = (remaining as usize).min(buf.len());
		tar_file.read_exact(&mut buf[..want])?;
		sha.update(&buf[..want]);
		remaining -= want as u64;
	}
	Ok(Digest::from_bytes(sha.finalize().into()))
}

/// Extract one file slice from a verified tar file into a temporary file and return its digest.
pub(super) fn extract_tar_file(
	mut tar_file: &std::fs::File,
	offset: u64,
	size: u64,
) -> Result<(Digest, std::fs::File)> {
	tar_file.seek(SeekFrom::Start(offset))?;
	let mut out = tempfile::tempfile()?;
	let mut sha = Sha256::new();
	let mut remaining = size;
	let mut buf = vec![0u8; 64 * 1024];
	while remaining > 0 {
		let want = (remaining as usize).min(buf.len());
		tar_file.read_exact(&mut buf[..want])?;
		sha.update(&buf[..want]);
		out.write_all(&buf[..want])?;
		remaining -= want as u64;
	}
	out.flush()?;
	out.seek(SeekFrom::Start(0))?;
	Ok((Digest::from_bytes(sha.finalize().into()), out))
}

/// Compute uncompressed file bytes stored in a verified PAX tar archive.
pub(super) fn tar_uncompressed_bytes(tar_file: &std::fs::File, total_len: u64) -> Result<u64> {
	let members = read_tar_members(tar_file, total_len)?;
	let mut seen_ranges = BTreeSet::new();
	let mut total = 0u64;
	for member in members.values() {
		if let Entry::File { offset, size } = member.entry
			&& seen_ranges.insert((offset, size))
		{
			total = total
				.checked_add(size)
				.ok_or_else(|| Error::Invalid("restore size overflow".into()))?;
		}
	}
	Ok(total)
}
