//! Current definitions and private context are read before resolving prompt contracts.
use crate::{Result, registry::DefinitionValidation};
use aidash_domain::{RunMetadata, registry::Entry};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;

/// What sizing one Run's prompt reads. A caller that already holds a
/// transaction answers these from it (ADR 0260).
#[async_trait]
pub trait PromptSources: Send + Sync {
	async fn snapshot(
		&self,
		outside: &mut crate::OutsideTx,
		run: &RunMetadata,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot>;
	/// The `reference_documents` value of these private Sources under
	/// `budget`: their documents, or their table of contents (#624).
	async fn documents(
		&self,
		outside: &mut crate::OutsideTx,
		run: &RunMetadata,
		sources: &[Entry],
		budget: &aidash_domain::registry::knowledge::delivery::Budget,
	) -> Result<Value>;
	/// Resolve the current capability profile after definition and knowledge reads.
	fn validation(&self) -> DefinitionValidation;
	async fn pinned_headroom(&self, run: Uuid) -> Result<usize>;
	/// The Tenant and Node Instructions the Run pinned at claim (#1010).
	async fn standing_instructions(
		&self,
		outside: &mut crate::OutsideTx,
		_run: &RunMetadata,
	) -> Result<aidash_domain::standing_instructions::StandingInstructions> {
		Ok(Default::default())
	}
}

#[async_trait]
pub trait Definitions: PromptSources {
	fn node(&self) -> &str;
	async fn definition(
		&self,
		outside: &mut crate::OutsideTx,
		run: &RunMetadata,
		id: &str,
		version: &str,
	) -> Result<Entry>;
}
