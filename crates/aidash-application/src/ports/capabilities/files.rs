//! Verified readers and publication guards keep concrete files and transactions outside use cases.
use crate::{
	Result,
	capabilities::files::stored::{Attempt, StoredAnswer, StoredQuery},
};
use aidash_domain::{
	RunMetadata,
	capabilities::{operations::MountedFile, sessions::Area},
	policy::Resource,
	registry::{EntityRef, Entry},
};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::BTreeSet;
use uuid::Uuid;
/// What one file call of a Run may return (#1168 decisions 9 and 10).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
	/// The most bytes one `file_read` returns, and its default: the Run's
	/// window rule ([`aidash_domain::capabilities::files::window_read_bytes`]).
	pub read_bytes: usize,
	/// The most bytes of results one search page returns, by the same rule.
	pub search_bytes: usize,
	/// How long one search slice runs before it returns what it found so far
	/// with a cursor. A Deployment setting; it never refuses.
	pub search_seconds: u64,
}
pub enum Action<'a> {
	Outbound,
	Skill(&'a str),
	Control {
		kind: &'static str,
		cancel: bool,
	},
	/// Admit a `shell` command or `code_interpreter` cell for the Execution Pod
	/// of the Run's Scratch Space (#745).
	PodCommand {
		kind: &'static str,
		scratch_space_id: String,
	},
}
/// Where a Scratch Space `file_read` or `file_search` goes (#1384 decisions 2
/// to 4).
pub enum ScratchSource {
	/// The Run's own Task Layer, through its Pod; a Pod is placed if needed.
	Own,
	/// Somewhere the Run reads without a Layer of its own: the Space Base, or
	/// the Task Layer of the Task it named. `value` is what the asked read or
	/// search answered, drawn with no transaction open; `read` says where it
	/// came from and goes into the result; `unfolded` lists the Thread's other
	/// Tasks whose work is not in the Space Base yet.
	Elsewhere {
		value: Value,
		read: Value,
		unfolded: Vec<Value>,
	},
}
/// The bytes of stored files, for whoever answers a [`StoredQuery`].
#[async_trait]
pub trait StoredFiles: Send {
	/// Up to `limit` bytes of `file` from `offset`; fewer only at its end.
	async fn read_range(&mut self, file: &MountedFile, offset: u64, limit: u64) -> Result<Vec<u8>>;
}
/// An exact version of a file selected by the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatFile {
	pub id: uuid::Uuid,
	pub path: String,
	pub digest: String,
	pub size: u64,
}
/// The identity of the volume behind a Scratch Space. A recreated or restored
/// volume has another claim UID; a Thread wipe keeps the claim and counts in
/// `clears`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeIdentity {
	pub claim_uid: String,
	pub clears: u64,
}

/// A Scratch patch that is claimed and not settled. It is never sent before
/// `volume` is recorded, so a claim without one was never sent.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingPatch {
	pub claim: Uuid,
	pub volume: Option<VolumeIdentity>,
}

const PENDING_PATCH: &str = "pending_patch";

impl PendingPatch {
	/// The request row of a patch that is not settled.
	pub fn row(&self) -> Value {
		serde_json::json!({ PENDING_PATCH: self })
	}

	/// `None` when the row holds the result of a settled patch.
	pub fn from_row(row: &Value) -> crate::Result<Option<Self>> {
		if let Some(pending) = row.get(PENDING_PATCH) {
			return Ok(Some(serde_json::from_value(pending.clone())?));
		}
		if row.is_object() {
			return Ok(None);
		}
		Err(crate::Error::Conflict("PATCH_CLAIM_CHANGED".into()))
	}
}

/// The volume a claim holds after a dispatch asked to record one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaimVolume {
	/// This dispatch wrote it: nothing was sent under the claim before.
	Recorded(VolumeIdentity),
	/// The claim already held it: the dispatch that wrote it may have sent the patch.
	Found(VolumeIdentity),
}

/// What is written to a pending Scratch patch claim while the patch runs,
/// outside any authority transaction.
#[async_trait::async_trait]
pub trait PatchClaims: Send + Sync {
	/// Record `volume` in the claim if it has none. An earlier dispatch may
	/// have recorded another.
	async fn record_volume(
		&self,
		outside: &mut crate::OutsideTx,
		key: Uuid,
		digest: &str,
		claim: Uuid,
		volume: VolumeIdentity,
	) -> crate::Result<ClaimVolume>;
}

/// Where the bytes of a [`SeatFile`] are.
pub enum SeatPart {
	/// The asked part itself.
	Ready(Vec<u8>),
	/// An object of `tenant`, to be read with no transaction open.
	Stored {
		tenant: String,
		digest: String,
		size: u64,
	},
}
#[async_trait]
pub trait FileScopePort: Send {
	fn local_node(&self) -> &str;
	fn binding_snapshot(&self) -> Result<&aidash_domain::registry::bindings::BindingSnapshot> {
		Err(crate::Error::Invalid(
			"Run has no admitted Binding snapshot".into(),
		))
	}
	fn limits(&self) -> Result<Limits>;
	fn policy_revision(&self) -> i64;
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource;
	async fn entry(&mut self, reference: &EntityRef, action: &str) -> Result<Entry>;
	async fn check_pinned(&mut self, entry: &Entry) -> Result<()>;
	async fn effective(&mut self, reference: &EntityRef) -> Result<Entry>;
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()>;
	async fn for_run(&mut self, run: &RunMetadata) -> Result<Area>;
	/// The Execution Pod of the Run's Scratch Space, when this Deployment runs
	/// Agent tools there (#745). None keeps the tools on the Runner's
	/// per-command path.
	async fn pod(
		&mut self,
		_run: &RunMetadata,
	) -> Result<Option<super::pod_operations::PodContext>> {
		Ok(None)
	}
	/// Where a Scratch Space read of the Run goes, and its answer when that is
	/// not the Run's own Layer. `task` is the Card number or Task id the call
	/// named. Without Execution Pods every read is the Run's own.
	async fn scratch_source(
		&mut self,
		_run: &RunMetadata,
		_task: Option<&str>,
		_query: &crate::capabilities::files::ScratchQuery,
	) -> Result<ScratchSource> {
		Ok(ScratchSource::Own)
	}
	/// Recheck Scratch Space access and retain it through detached file settlement.
	async fn recheck_pod(
		&mut self,
		run: &RunMetadata,
	) -> Result<Option<super::pod_operations::PodContext>> {
		self.pod(run).await
	}
	/// Return the pending reason when writes to this Task's Layer are on hold.
	async fn storage_write_hold(
		&mut self,
		_run: &RunMetadata,
	) -> Result<Option<crate::CapacityPending>> {
		Ok(None)
	}
	/// Recheck and locate a file the host selected for a direct External Agent seat.
	async fn seat_file(
		&mut self,
		_run: &RunMetadata,
		_source: &aidash_domain::external_agent::Material,
	) -> Result<SeatFile> {
		Err(crate::Error::NotFound(
			"External Agent material unavailable".into(),
		))
	}
	/// Recheck a [`Self::seat_file`] and say where at most `limit` of its bytes
	/// from `offset` are.
	async fn seat_file_part(
		&mut self,
		_run: &RunMetadata,
		_source: &aidash_domain::external_agent::Material,
		_offset: u64,
		_limit: u64,
	) -> Result<SeatPart> {
		Err(crate::Error::NotFound(
			"External Agent material unavailable".into(),
		))
	}
	async fn authorize(&mut self, area: &Area, action: &str) -> Result<()>;
	async fn execute(
		&mut self,
		action: Action<'_>,
		area: &mut Area,
		input: Value,
		key: &str,
	) -> Result<Attempt<Value>>;
	async fn output(&mut self, area: &Area, id: Uuid) -> Result<Option<(String, i64, String)>>;
	/// What the owner of this authority's transaction drew for `query` after
	/// this call asked for it before. None when it drew nothing, or drew it for
	/// another query.
	fn stored(&mut self, _query: &StoredQuery) -> Result<Option<StoredAnswer>> {
		Ok(None)
	}
	/// A Reference Document's whole text, for a search of every line of it.
	async fn reference_document_text(&mut self, _file: &MountedFile) -> Result<Vec<u8>> {
		Err(crate::Error::NotFound("file unavailable".into()))
	}
	/// Of these Reference records, the ids that can no longer be used because the
	/// file was revoked, expired or removed (ADR 0114). One query however many ids.
	async fn bound_references(
		&mut self,
		_config: &aidash_domain::registry::AgentConfig,
	) -> Result<Vec<MountedFile>> {
		Ok(Vec::new())
	}
	async fn unusable_references(&mut self, ids: &[Uuid]) -> Result<BTreeSet<Uuid>>;
	/// A missing page result asks the caller to draw the staged document
	/// after commit and repeat admission with the answer.
	/// Read a location in an attachment under the Run's Thread authority.
	async fn attachment_page(
		&mut self,
		_id: Uuid,
		_expected: Option<&str>,
		_target: &aidash_domain::capabilities::extraction::PageTarget,
	) -> Result<Option<Value>> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// Read a location in a Reference file.
	async fn render_page(
		&mut self,
		_file: &MountedFile,
		_page: &aidash_domain::capabilities::extraction::PageTarget,
	) -> Result<Option<aidash_domain::capabilities::extraction::PageView>> {
		Err(crate::Error::Conflict(
			"RUNTIME_UNAVAILABLE: page images need the Runner".into(),
		))
	}
	/// Read a location in an original registered with the Run's Agent version.
	async fn render_reference_document_page(
		&mut self,
		_file: &MountedFile,
		_page: &aidash_domain::capabilities::extraction::PageTarget,
	) -> Result<
		Option<(
			aidash_domain::registry::DocumentOriginal,
			aidash_domain::capabilities::extraction::PageView,
		)>,
	> {
		Err(crate::Error::Conflict(
			"RUNTIME_UNAVAILABLE: page images need the Runner".into(),
		))
	}
	/// The Reference Documents of the Run's own Agent version, as files in
	/// scope `reference_documents` (#624). Images are not listed.
	async fn reference_documents(&mut self, _run: &RunMetadata) -> Result<Vec<MountedFile>> {
		Ok(Vec::new())
	}
	/// Up to `limit` bytes of a Reference Document's text from `offset`,
	/// without reading the rest of it.
	async fn reference_document_range(
		&mut self,
		_file: &MountedFile,
		_offset: u64,
		_limit: u64,
	) -> Result<Vec<u8>> {
		Err(crate::Error::NotFound("file unavailable".into()))
	}
	async fn cached(&mut self, key: Uuid, digest: &str) -> Result<Option<Value>>;
	async fn cache(&mut self, key: Uuid, digest: &str, result: &Value) -> Result<()>;
	/// Replace a pending Scratch patch claim while holding the request lock.
	async fn complete_patch(
		&mut self,
		_key: Uuid,
		_digest: &str,
		_claim: &PendingPatch,
		_result: &Value,
	) -> Result<()> {
		Err(crate::Error::Unavailable(
			"Scratch patch settlement unavailable".into(),
		))
	}
}
