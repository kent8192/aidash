//! Exact definition admission and Node operation dispatch share portable contracts.
use crate::Result;
use aidash_domain::{
	Run,
	agent_plugin::LoadedPlugin,
	registry::{
		Entry, Projection,
		bindings::{QualifiedRef, ResolvedBinding},
	},
	tool::{ToolContract, providers::ToolDescriptor},
};
use async_trait::async_trait;
use std::sync::Arc;

/// A stored Agent Plugin copy: the validated plugin and the commit-pinned source it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredAgentPlugin {
	pub source: String,
	pub plugin: LoadedPlugin,
}

/// Implementations retain the caller's current catalog/subject authority scope.
#[async_trait]
pub trait BindingCatalog: Send {
	async fn definition(&mut self, reference: &QualifiedRef) -> Result<Entry>;
	/// The Tenant's copy of the plugin whose tree digest is `digest`, or `None` when it has none.
	/// A catalog that never sees plugins refuses instead of reporting a missing copy.
	async fn agent_plugin(&mut self, _digest: &str) -> Result<Option<StoredAgentPlugin>> {
		Err(crate::Error::Invalid("AGENT_PLUGIN_UNAVAILABLE".into()))
	}
	/// New execution admission requires this revision to be active and approved.
	/// A structural staging preview may check a readable pending revision, but
	/// that preview cannot authorize activation or execution.
	async fn installation(&mut self, projection: &Projection) -> Result<()>;
	async fn source(&mut self, definition: &Entry) -> Result<()>;
}

/// The Node admits implementations and their factual contracts, independently of publishers.
pub trait ProviderCatalog: Send + Sync {
	/// Availability is Node-owned; a declaration cannot manufacture a dispatch adapter.
	fn decision_implementation(
		&self,
		_config: &aidash_domain::decision::DeciderConfig,
	) -> Result<String> {
		Err(crate::Error::Invalid(
			"Node has no supported Decision Provider".into(),
		))
	}
	fn contract(
		&self,
		descriptor: &ToolDescriptor,
		identity: &QualifiedRef,
	) -> Result<ToolContract>;
	fn implementation(&self, descriptor: &ToolDescriptor) -> Result<String>;
}

#[async_trait]
pub trait ProviderSet: ProviderCatalog {
	/// Rechecks availability and binds the exact snapshot; it never selects a new definition.
	async fn bind(
		&self,
		run: &Run,
		binding: &ResolvedBinding,
	) -> Result<Arc<dyn super::execution::ExecutionTool>>;
}

#[async_trait]
pub trait BindingResolver: Send + Sync {
	/// Runtime reconstruction is from a previously persisted complete snapshot.
	async fn tools(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
	) -> Result<super::execution::Tools>;
}

/// What a Run needs of one of its Bindings to go on with its step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingDemand {
	/// Current metadata policy and the exact digest. This grants no invocation and
	/// does not require a dormant Decider's Catalog Approval.
	Metadata,
	/// Current authority. A refusal leaves the Binding out of the step.
	Optional,
	/// Current authority. A refusal fails the step.
	Required,
}

/// Resource policy and retained installation approval are evaluated live. An
/// active pointer is required at admission, but never replaces a retained Run
/// revision or revokes it by itself.
///
/// Bindings come from a snapshot that `BindingSnapshot::validate` accepted, so
/// each one's digest is known to be that of its definition.
#[async_trait]
pub trait BindingAuthority: Send + Sync {
	/// Acquire current authority once per assembly or invocation boundary.
	async fn refresh(&self, _outside: &mut crate::OutsideTx, _run: &Run) -> Result<()> {
		Ok(())
	}
	/// Current authority for one invocation of `binding`.
	async fn check(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
		binding: &ResolvedBinding,
	) -> Result<()>;
	/// Check the Bindings of one step together and return those it may use, in
	/// the order given. Only a [`BindingDemand::Optional`] one can be missing.
	/// An adapter proves the Run's authority once for all of them, not once per
	/// Binding (#2777).
	async fn available<'a>(
		&self,
		outside: &mut crate::OutsideTx,
		run: &Run,
		bindings: Vec<(&'a ResolvedBinding, BindingDemand)>,
	) -> Result<Vec<&'a ResolvedBinding>>;
}
