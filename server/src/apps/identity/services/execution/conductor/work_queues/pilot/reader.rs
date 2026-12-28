//! Read a delivered result as the Run that receives it (ADR 0253 Section 4).
//!
//! The Run's own Grant opens every read, so the host cannot stand in for a
//! consumer that may not see the result. Bytes are hashed while they stream,
//! outside any transaction and never held whole.

use super::super::recipient::Recipient;
use super::{Access, Error, Federation, Result, Sample};
use crate::{
	apps::{
		drives,
		execution::{
			models::{RunInput, task_pods::SpaceBaseVersion},
			repositories::task_pods,
		},
		workspaces::{
			models::ChannelAttachment,
			repositories::{
				lineage::outputs::{ItemFile, item_result_digest, last_space_file_in},
				scratch,
			},
		},
	},
	database::{native, provider_io},
};
use aidash_application::ports::blob_store::BlobStore;
use aidash_domain::{
	nodes::NodeName,
	settlement::{
		DeliverableBinding, DeliverableId, ReadPlaces, Sha256Digest, SpaceBaseRead,
		UnverifiableReason,
	},
};
use reinhardt::db::orm::Model as _;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use tokio::io::AsyncReadExt as _;
use uuid::Uuid;

/// A file whose content at its place is not what the item handed over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mismatch {
	pub deliverable: DeliverableId,
	pub expected: Sha256Digest,
	pub observed: Sha256Digest,
}

/// What reading a delivered result as its consumer showed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PilotReadOutcome {
	/// The digest of the whole result as the consumer sees it.
	Read {
		observed: Sha256Digest,
		mismatched: Vec<Mismatch>,
		/// Where the consumer read each file. `None` when it read none itself.
		places: Option<ReadPlaces>,
	},
	/// A file the item handed over is absent (repairable, no taint).
	MissingExpectedOutput {
		detail: String,
		/// Where the consumer looked for each file, as for a read.
		places: Option<ReadPlaces>,
	},
	/// Nothing is known yet (never creates Deliverable Taint).
	Unverifiable {
		reason: UnverifiableReason,
		detail: String,
	},
}

/// What the consumer's access shows of a result at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Standing {
	/// Every file is where it was handed over, and the consumer may read it.
	Unchanged,
	/// The consumer may not read at least one file.
	Denied,
	/// The consumer may read what is there, but a file is gone or replaced, or
	/// lies at another place than the one that was read.
	Changed,
	/// Somebody is publishing into the Space of the result, or has since the read,
	/// so nothing the read showed about its files is certain.
	Busy,
}

/// Reads one sample as the Run the host resolved from the journaled delivery.
#[async_trait::async_trait]
pub(crate) trait ConsumerReader: Send + Sync {
	async fn read(
		&self,
		outside: &mut aidash_application::OutsideTx,
		sample: &Sample,
		consumer: Uuid,
	) -> PilotReadOutcome;
	/// How the result stands for the consumer in the host's own transaction, after
	/// a read at `places`. It stays so until that transaction ends. Asks the
	/// database only: a Space Base that moved on counts as busy, and a file that is
	/// now found elsewhere as a change. The next read opens both outside the
	/// transaction.
	async fn standing_in(
		&self,
		tx: &mut native::Transaction,
		sample: &Sample,
		consumer: Uuid,
		places: Option<&ReadPlaces>,
	) -> Result<Standing>;
}

/// Whose access opens the read.
enum Authority {
	/// The consumer Run's own Grant.
	Grant,
	/// Fixtures have no Grants. Production cannot name another subject.
	#[cfg(test)]
	Subject(crate::authorization::identity::SubjectIdentity),
}

pub(crate) struct ConsumerRunReader<'a> {
	f: &'a Federation,
	authority: Authority,
}

/// Where the consumer's access found one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Found {
	Blob(String),
	/// A legacy attachment keeps its bytes in its row; this is their digest.
	Inline(String),
	Absent,
}

/// A Space Base at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Base {
	digest: String,
	bytes: u64,
	/// See [`SpaceBaseRead::position`].
	position: Option<i64>,
}

impl Base {
	fn seen(&self) -> Result<SpaceBaseRead> {
		Ok(SpaceBaseRead {
			version: Sha256Digest::parse(&self.digest)?,
			position: self.position,
		})
	}
}

/// The Space the consumer's sandbox mounts. One pass over the files reads it
/// once, so no two files can come from different versions of its Base.
pub(super) struct ThreadSpace {
	id: Uuid,
	base: Option<Base>,
}

impl ThreadSpace {
	/// `None` when no file lies in a Space.
	pub(super) async fn of(
		access: &mut Access,
		tenant: &str,
		thread: Uuid,
		files: &[ItemFile],
	) -> Result<Option<Self>> {
		match Self::id(access, tenant, thread, files).await? {
			Some(id) => Self::at(access, tenant, id).await.map(Some),
			None => Ok(None),
		}
	}

	/// As [`Self::of`], and the Base stays that version until the transaction of
	/// `access` ends: whoever publishes one holds the Space first.
	async fn held(
		access: &mut Access,
		tenant: &str,
		thread: Uuid,
		files: &[ItemFile],
	) -> Result<Held> {
		let Some(id) = Self::id(access, tenant, thread, files).await? else {
			return Ok(Held::Free(None));
		};
		if !task_pods::try_lock_space(&mut **access.tx, tenant, id).await? {
			return Ok(Held::Busy);
		}
		Self::at(access, tenant, id)
			.await
			.map(|space| Held::Free(Some(space)))
	}

	async fn id(
		access: &mut Access,
		tenant: &str,
		thread: Uuid,
		files: &[ItemFile],
	) -> Result<Option<Uuid>> {
		if !files
			.iter()
			.flat_map(|file| &file.places)
			.any(|place| matches!(place, DeliverableBinding::SpaceFile { .. }))
		{
			return Ok(None);
		}
		scratch::thread_space_id(&mut **access.tx, tenant, thread)
			.await
			.map(Some)
	}

	/// Without the lock a publication can come between the two queries. The pair is
	/// then one that never was, and no later look finds it again.
	async fn at(access: &mut Access, tenant: &str, id: Uuid) -> Result<Self> {
		let position = last_space_file_in(&mut **access.tx, tenant, id).await?;
		let base = SpaceBaseVersion::objects()
			.filter(SpaceBaseVersion::field_scratch_space_id().eq(id))
			.filter(SpaceBaseVersion::field_is_current().eq(true))
			.all_with_executor(&mut **access.tx)
			.await
			.map_err(reinhardt::core::exception::Error::from)?
			.pop()
			.map(|version| Base {
				digest: version.digest,
				bytes: version.manifest_bytes as u64,
				position,
			});
		Ok(Self { id, base })
	}

	/// The Space Base every file of the pass is looked up in.
	pub(super) fn seen(&self) -> Result<Option<SpaceBaseRead>> {
		self.base.as_ref().map(Base::seen).transpose()
	}
}

enum Held {
	/// No file lies in a Space, or its Base stays as it is.
	Free(Option<ThreadSpace>),
	/// Somebody else holds the Space, as a Fold does that publishes into it.
	Busy,
}

/// What a lookup found, and at which place. A file that is nowhere has none.
type Sighting<'f> = (Lookup, Option<&'f DeliverableBinding>);

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Lookup {
	Found(Found),
	/// The path is looked up in the manifest of the pass's Space Base, outside
	/// the transaction.
	InSpace(String),
}

impl<'a> ConsumerRunReader<'a> {
	pub(crate) fn new(f: &'a Federation) -> Self {
		Self {
			f,
			authority: Authority::Grant,
		}
	}

	#[cfg(test)]
	pub(crate) fn as_subject(
		f: &'a Federation,
		subject: crate::authorization::identity::SubjectIdentity,
	) -> Self {
		Self {
			f,
			authority: Authority::Subject(subject),
		}
	}

	/// Open the consumer's access and the Thread it works in.
	async fn access<'o>(
		&self,
		outside: &'o mut aidash_application::OutsideTx,
		tenant: &str,
		consumer: Uuid,
	) -> Result<(native::Open<'o, Access>, Uuid)> {
		let scope = aidash_application::tenancy::TenancyScope::tenant(tenant)?;
		let run = self.f.store.run(outside, &scope, consumer).await?;
		let access = match &self.authority {
			Authority::Grant => super::super::super::super::access_for_run(
				outside,
				&self.f.store,
				&run.metadata(),
				false,
			)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::CrossNodeGrantRevoked,
			))?,
			#[cfg(test)]
			Authority::Subject(subject) => {
				native::Open::with(outside, async |opening| {
					Access::open(&opening, &self.f.store, subject).await
				})
				.await?
			}
		};
		Ok((access, run.thread_id))
	}

	/// Find every file and its place through the consumer's current access, with
	/// the places as a proof names them. All of them were looked up in one Space Base.
	async fn locate<'f>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		consumer: Uuid,
		files: &'f [ItemFile],
	) -> Result<(Vec<(Found, Option<&'f DeliverableBinding>)>, ReadPlaces)> {
		let (mut access, thread) = self.access(outside, tenant, consumer).await?;
		let looked: Result<(Option<ThreadSpace>, Vec<Sighting<'f>>)> = async {
			let space = ThreadSpace::of(&mut access, tenant, thread, files).await?;
			let mut lookups = Vec::with_capacity(files.len());
			for file in files {
				lookups.push(look_up(&mut access, tenant, space.as_ref(), file).await?);
			}
			Ok((space, lookups))
		}
		.await;
		let (space, lookups) = access.finish(looked).await?;

		let base = space.and_then(|space| space.base);
		let manifest = match &base {
			Some(base) => self.manifest(tenant, base).await?,
			None => BTreeMap::new(),
		};
		let seen = base.as_ref().map(Base::seen).transpose()?;
		let places = read_places(lookups.iter().map(|(_, place)| *place), seen.as_ref())?;
		let found = lookups
			.into_iter()
			.map(|(lookup, place)| {
				let found = match lookup {
					Lookup::Found(found) => found,
					Lookup::InSpace(path) => manifest
						.get(&path)
						.map_or(Found::Absent, |digest| Found::Blob(digest.clone())),
				};
				(found, place)
			})
			.collect();
		Ok((found, places))
	}

	async fn manifest(&self, tenant: &str, space: &Base) -> Result<BTreeMap<String, String>> {
		crate::database::provider_io::require_no_transaction("pilot sample manifest read");
		let blobs = self.f.store.capabilities.blob_store().await?;
		let digest = space
			.digest
			.parse()
			.map_err(|_| Error::Invalid("Invalid Space Base digest.".into()))?;
		let manifest = aidash_application::scratch::space_base::read_manifest(
			blobs.as_ref(),
			tenant,
			digest,
			space.bytes,
		)
		.await?;
		Ok(manifest
			.files()
			.map(|(path, digest)| (path.to_owned(), digest.to_string()))
			.collect())
	}

	async fn read_files(
		&self,
		outside: &mut aidash_application::OutsideTx,
		sample: &Sample,
		consumer: Uuid,
	) -> Result<PilotReadOutcome> {
		let tenant = sample.check.route.queue.tenant();
		let Some(result) = &sample.result else {
			return Ok(PilotReadOutcome::Unverifiable {
				reason: UnverifiableReason::Undelivered,
				detail: "The pilot sample has no recorded result yet.".into(),
			});
		};
		let (found, before) = self
			.locate(outside, tenant, consumer, &result.files)
			.await?;
		let blobs = self.f.store.capabilities.blob_store().await?;
		let mut observed: Vec<(DeliverableId, Sha256Digest)> = Vec::with_capacity(found.len());
		let mut expected_places = BTreeMap::new();
		let mut observed_places = BTreeMap::new();
		let mut mismatched = Vec::new();
		// Look at every file before concluding: what is wrong with one must not
		// depend on which file came first.
		let mut missing = None;
		let mut pending = None;
		for (file, (found, _)) in result.files.iter().zip(&found) {
			let label = place_name(file);
			expected_places.insert(label.clone(), file.digest.clone());
			let digest = match found {
				Found::Absent => {
					missing.get_or_insert(label);
					continue;
				}
				// Other content lies at the place; its bytes prove nothing more.
				Found::Blob(digest) if digest != file.digest.as_str() => digest.clone(),
				Found::Blob(digest) => match hash(blobs.as_ref(), tenant, digest).await? {
					Some(read) => read,
					None => {
						pending.get_or_insert(label);
						continue;
					}
				},
				Found::Inline(digest) => digest.clone(),
			};
			let digest = Sha256Digest::parse(&digest)?;
			observed_places.insert(label, digest.clone());
			if digest != file.digest {
				mismatched.push(Mismatch {
					deliverable: file.deliverable,
					expected: file.digest.clone(),
					observed: digest.clone(),
				});
			}
			observed.push((file.deliverable, digest));
		}
		// The read took time. What counts is what the consumer may read now.
		// The same content again does not mean that nobody published in between.
		let (current, mut places) = self
			.locate(outside, tenant, consumer, &result.files)
			.await?;
		if current != found || places != before {
			return Ok(PilotReadOutcome::Unverifiable {
				reason: UnverifiableReason::DestinationChanged,
				detail: "The delivered result changed while the consumer read it.".into(),
			});
		}
		places.expected = expected_places;
		places.observed = observed_places;
		let places = Some(places);
		// Changed content is a fact about a file and taints it. It outweighs a
		// file that is gone, which a repair can still bring, and both outweigh
		// one that is only late.
		if mismatched.is_empty() {
			if let Some(place) = missing {
				return Ok(PilotReadOutcome::MissingExpectedOutput {
					detail: format!("The consumer found no {place}."),
					places,
				});
			}
			if let Some(place) = pending {
				return Ok(PilotReadOutcome::Unverifiable {
					reason: UnverifiableReason::PublicationInProgress,
					detail: format!("The content of {place} is not in storage yet."),
				});
			}
		}
		Ok(PilotReadOutcome::Read {
			observed: if mismatched.is_empty() {
				result.digest.clone()
			} else {
				item_result_digest(
					&sample.text,
					observed.iter().map(|(id, digest)| (*id, digest)),
				)?
			},
			mismatched,
			places,
		})
	}
}

#[async_trait::async_trait]
impl ConsumerReader for ConsumerRunReader<'_> {
	async fn read(
		&self,
		outside: &mut aidash_application::OutsideTx,
		sample: &Sample,
		consumer: Uuid,
	) -> PilotReadOutcome {
		provider_io::require_no_transaction("pilot gate consumer read");
		match self.read_files(outside, sample, consumer).await {
			Ok(outcome) => outcome,
			Err(error) => unverifiable(&error),
		}
	}

	async fn standing_in(
		&self,
		tx: &mut native::Transaction,
		sample: &Sample,
		consumer: Uuid,
		places: Option<&ReadPlaces>,
	) -> Result<Standing> {
		let files = sample.result.as_ref().map_or(&[][..], |r| &r.files);
		let tenant = sample.check.route.queue.tenant();
		let run = RunInput::read_run(&mut **tx, consumer).await?;
		let opened = match &self.authority {
			Authority::Grant => Recipient::Proof(tx).bind(&self.f.store, &run).await,
			#[cfg(test)]
			Authority::Subject(subject) => {
				let snapshot = crate::authorization::Authorization::load(tx, tenant).await?;
				let node = self.f.store.deployment.as_str();
				Ok(Some(Access::borrow(tx, node, None, subject, snapshot)))
			}
		};
		let mut access = match opened {
			Ok(Some(access)) => access,
			Ok(None) => return Ok(Standing::Denied),
			Err(error) if error.is_forbidden() => return Ok(Standing::Denied),
			Err(error) => return Err(error),
		};
		let standing = standing_of(&mut access, tenant, run.thread_id, files, places).await;
		access.finish_borrow().await?;
		standing
	}
}

fn unverifiable(error: &Error) -> PilotReadOutcome {
	let (reason, detail) = match error {
		error if error.is_forbidden() => (
			UnverifiableReason::PermissionPending,
			"The consumer may not read the delivered result.".to_owned(),
		),
		Error::NodeUnreachable { .. } => (
			UnverifiableReason::SilentNode,
			"The Node that holds the delivered result did not answer.".to_owned(),
		),
		Error::NotFound(_) => (
			UnverifiableReason::Undelivered,
			"The delivered result is not visible to the consumer yet.".to_owned(),
		),
		error => {
			tracing::warn!(%error, "reading a pilot sample as its consumer failed");
			(
				UnverifiableReason::TemporaryStorageUnavailable,
				"The delivered result could not be read just now.".to_owned(),
			)
		}
	};
	PilotReadOutcome::Unverifiable { reason, detail }
}

/// How the consumer knows a file: by the first place it was handed over at.
fn place_name(file: &ItemFile) -> String {
	let Some(place) = file.places.first() else {
		return "delivered file".into();
	};
	match place {
		DeliverableBinding::DriveVersion {
			normalized_path,
			version,
			..
		} => format!("Drive file {normalized_path:?} at version {version}"),
		DeliverableBinding::SpaceFile { path, .. } => format!("file {path:?} in the Space Base"),
		DeliverableBinding::ThreadAttachment { attachment_id, .. } => {
			format!("Thread Attachment {attachment_id}")
		}
		_ => "delivered file".into(),
	}
}

/// The places of a read. `space_base` is the one its Space files came from.
pub(super) fn read_places<'f>(
	places: impl IntoIterator<Item = Option<&'f DeliverableBinding>>,
	space_base: Option<&SpaceBaseRead>,
) -> Result<ReadPlaces> {
	let mut hasher = Sha256::new();
	let mut in_space = false;
	for place in places {
		in_space |= matches!(place, Some(DeliverableBinding::SpaceFile { .. }));
		hasher.update(serde_json::to_vec(&place)?);
		hasher.update(b"\n");
	}
	Ok(ReadPlaces {
		expected: BTreeMap::new(),
		observed: BTreeMap::new(),
		files: Sha256Digest::parse(&format!("{:x}", hasher.finalize()))?,
		space_base: space_base.filter(|_| in_space).cloned(),
	})
}

/// Look at every file: a missing one never hides that another is denied, and a
/// file at another place than the one that was read has to be read there.
async fn standing_of(
	access: &mut Access,
	tenant: &str,
	thread: Uuid,
	files: &[ItemFile],
	read: Option<&ReadPlaces>,
) -> Result<Standing> {
	let space = match ThreadSpace::held(access, tenant, thread, files).await? {
		Held::Free(space) => space,
		Held::Busy => return Ok(Standing::Busy),
	};
	let base = match &space {
		Some(space) => space.seen()?,
		None => None,
	};
	if let Some(read) = read.and_then(|read| read.space_base.as_ref())
		&& base.as_ref() != Some(read)
	{
		return Ok(Standing::Busy);
	}
	let mut same = true;
	let mut places = Vec::with_capacity(files.len());
	for file in files {
		let (there, place) = match look_up(access, tenant, space.as_ref(), file).await {
			Ok((Lookup::Found(Found::Blob(digest) | Found::Inline(digest)), place)) => {
				(digest == file.digest.as_str(), place)
			}
			// The Base below stands for what lies at the path.
			Ok((Lookup::InSpace(_), place)) => (true, place),
			Ok((Lookup::Found(Found::Absent), _)) | Err(Error::NotFound(_)) => (false, None),
			Err(error) if error.is_forbidden() => return Ok(Standing::Denied),
			Err(error) => return Err(error),
		};
		same &= there;
		places.push(place);
	}
	let now = read_places(places, base.as_ref())?;
	let same_places = read.is_some_and(|seen| {
		seen.files == now.files
			&& seen.space_base == now.space_base
			&& (seen.expected.is_empty() || seen.expected == seen.observed)
	});
	Ok(if same && same_places {
		Standing::Unchanged
	} else {
		Standing::Changed
	})
}

/// Find one file under the consumer's access, at the first of its places the
/// consumer may read. `space` is what its Thread mounts. A file that is gone
/// from one place while another is denied counts as denied: it still exists.
pub(super) async fn look_up<'f>(
	access: &mut Access,
	tenant: &str,
	space: Option<&ThreadSpace>,
	file: &'f ItemFile,
) -> Result<Sighting<'f>> {
	let mut denied = None;
	let mut unknown = None;
	for place in &file.places {
		match look_up_at(access, tenant, space, place).await {
			Ok(Lookup::Found(Found::Absent)) => {}
			Ok(found) => return Ok((found, Some(place))),
			Err(error) if error.is_forbidden() => denied = denied.or(Some(error)),
			Err(error @ Error::NotFound(_)) => unknown = unknown.or(Some(error)),
			Err(error) => return Err(error),
		}
	}
	match denied.or(unknown) {
		Some(error) => Err(error),
		None => Ok((Lookup::Found(Found::Absent), None)),
	}
}

async fn look_up_at(
	access: &mut Access,
	tenant: &str,
	space: Option<&ThreadSpace>,
	place: &DeliverableBinding,
) -> Result<Lookup> {
	Ok(match place {
		DeliverableBinding::DriveVersion {
			drive_id,
			version,
			normalized_path,
			..
		} => {
			let node: Option<String> = native::query_scalar(
				&Query::select()
					.column(Alias::new("node"))
					.from(Alias::new("drives"))
					.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
					.and_where(Expr::col("id").eq(Expr::value(*drive_id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **access.tx)
			.await?;
			let Some(node) = node else {
				return Ok(Lookup::Found(Found::Absent));
			};
			let node = NodeName::parse(&node)?;
			let digest = drives::repository::authorize_drive_file_digest(
				access,
				&node,
				normalized_path,
				Some(*version),
			)
			.await?;
			Lookup::Found(digest.map_or(Found::Absent, Found::Blob))
		}
		DeliverableBinding::SpaceFile { space_id, path, .. } => {
			// The consumer's sandbox mounts the Space of its own Thread.
			if space.is_none_or(|space| space.id != *space_id) {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ThreadVisibilityDenied,
				));
			}
			Lookup::InSpace(path.clone())
		}
		DeliverableBinding::ThreadAttachment {
			thread_id,
			attachment_id,
			..
		} => {
			if attachment_of(access, *thread_id, *attachment_id)
				.await?
				.is_none()
			{
				return Ok(Lookup::Found(Found::Absent));
			}
			// A legacy attachment has its bytes in the row, not in storage.
			let attachment = ChannelAttachment::objects()
				.filter(ChannelAttachment::field_tenant().eq(tenant.to_owned()))
				.filter(ChannelAttachment::field_thread_id().eq(*thread_id))
				.filter(ChannelAttachment::field_id().eq(*attachment_id))
				.all_with_executor(&mut **access.tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)?
				.pop();
			Lookup::Found(match attachment {
				None => Found::Absent,
				Some(ChannelAttachment {
					content: Some(content),
					..
				}) => Found::Inline(format!("{:x}", Sha256::digest(&content))),
				Some(attachment) => Found::Blob(attachment.sha256),
			})
		}
		DeliverableBinding::Folded { .. }
		| DeliverableBinding::WorkQueueDelivery { .. }
		| DeliverableBinding::ConsumerVerified { .. }
		| DeliverableBinding::OutsideVersion { .. } => {
			// `ItemFile` is only built for the places above. An unknown place is
			// not a confirmed absence.
			return Err(Error::Internal(
				"a delivered file has no place a consumer can read".into(),
			));
		}
	})
}

/// The attachment as the ordinary read shows it to the consumer: with its
/// Message, its Run Input and what was delivered to it from another team.
async fn attachment_of(
	access: &mut Access,
	thread: Uuid,
	id: Uuid,
) -> Result<Option<aidash_domain::media::AttachmentRecord>> {
	let context = access.context.clone();
	let read = async {
		if let Some(run) = access.read_run {
			super::super::super::super::open_delivered_attachment(access, run, id).await?;
		}
		access.readable_attachment(thread, id).await
	}
	.await;
	// What was opened for this file must not widen the read of the next one.
	access.context = context;
	read
}

/// The SHA-256 of a stored object, computed while it streams. `None` when it is
/// not stored.
async fn hash(blobs: &dyn BlobStore, tenant: &str, digest: &str) -> Result<Option<String>> {
	crate::database::provider_io::require_no_transaction("pilot sample read");
	const CHUNK: usize = 64 * 1024;
	let digest = digest
		.parse()
		.map_err(|_| Error::Invalid("Invalid content digest.".into()))?;
	let Some(mut reader) = blobs.get(tenant, digest, None).await? else {
		return Ok(None);
	};
	let mut hasher = Sha256::new();
	let mut chunk = vec![0; CHUNK];
	loop {
		let read = reader.read(&mut chunk).await?;
		if read == 0 {
			return Ok(Some(format!("{:x}", hasher.finalize())));
		}
		hasher.update(&chunk[..read]);
	}
}
