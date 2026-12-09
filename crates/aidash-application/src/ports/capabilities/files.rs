//! Verified readers and publication guards keep concrete files and transactions outside use cases.
use crate::Result;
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
	/// the Task Layer of the Task it named. `read` says which and goes into the
	/// result; `unfolded` lists the Thread's other Tasks whose work is not in
	/// the Space Base yet.
	Elsewhere {
		// Boxed: a Pod context is much larger than `Own`.
		context: Box<super::pod_operations::PodContext>,
		read: Value,
		unfolded: Vec<Value>,
	},
}
#[async_trait]
pub trait VerifiedFile: Send {
	async fn read_range(&mut self, offset: u64, limit: u64) -> Result<Vec<u8>>;
	async fn fill_buf(&mut self) -> Result<&[u8]>;
	fn consume(&mut self, count: usize);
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
	/// Where a Scratch Space read of the Run goes. `task` is the Card number or
	/// Task id the call named. Without Execution Pods every read is the Run's own.
	async fn scratch_source(
		&mut self,
		_run: &RunMetadata,
		_task: Option<&str>,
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
	async fn authorize(&mut self, area: &Area, action: &str) -> Result<()>;
	async fn execute(
		&mut self,
		action: Action<'_>,
		area: &mut Area,
		input: Value,
		key: &str,
	) -> Result<Value>;
	async fn output(&mut self, area: &Area, id: Uuid) -> Result<Option<(String, i64, String)>>;
	async fn open(&mut self, file: &MountedFile) -> Result<Box<dyn VerifiedFile>>;
	/// Authorize an immutable object before a detached range transfer.
	async fn open_ranges(&mut self, file: &MountedFile) -> Result<Box<dyn VerifiedFile>> {
		self.open(file).await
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
	/// Draw `page` of a Reference PDF on the Runner and keep the PNG by its
	/// digest for the next inference (#1168 decision 8).
	async fn render_page(
		&mut self,
		_file: &MountedFile,
		_page: u32,
	) -> Result<aidash_domain::capabilities::extraction::RenderedPage> {
		Err(crate::Error::Conflict(
			"RUNTIME_UNAVAILABLE: page images need the Runner".into(),
		))
	}
	/// Draw `page` of the stored original of a Reference Document of the
	/// Run's own Agent version (#1168 decisions 8, 15).
	async fn render_reference_document_page(
		&mut self,
		_file: &MountedFile,
		_page: u32,
	) -> Result<(
		aidash_domain::registry::DocumentOriginal,
		aidash_domain::capabilities::extraction::RenderedPage,
	)> {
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
		_claim: Uuid,
		_result: &Value,
	) -> Result<()> {
		Err(crate::Error::Unavailable(
			"Scratch patch settlement unavailable".into(),
		))
	}
}
