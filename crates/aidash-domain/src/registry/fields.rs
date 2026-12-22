//! How registration and Marketplace installation treat every field of an Agent,
//! a Model and a Context Source declaration (ADR 0249).
//!
//! Each table destructures its struct without `..`, so a new field does not
//! compile until both boundaries say what they do with it.
use super::bindings::AgentBindings;
use crate::{
	context::source::{RefreshPolicy, SourceDeclaration},
	harness_contract::HarnessContract,
	model::ModelConfig,
	projection::ProjectionFamily,
};
use serde_json::{Value, json};

/// What registration does with a field that a new definition omits.
#[derive(Debug, Clone, Copy)]
pub enum OnRegister {
	/// Not a versioned policy. Omission is the author's own choice.
	Authored,
	/// A versioned policy. Registration writes the returned value, so a later
	/// version never changes what the stored definition means.
	Pinned(fn() -> Value),
	/// Registration computes the value from the rest of the definition.
	Derived,
	/// A versioned policy that registration still leaves out. The guard test
	/// of the registration defaults names the Issue that ends this.
	Unpinned,
}

/// What an installer's configuration may do with a field of the package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnInstall {
	/// The installer may replace it.
	Overridable,
	/// It stays as published.
	Protected,
	/// Only a verified dependency binding rewrites it.
	Dependency,
}

macro_rules! classify {
	($type:ident { $($field:ident: $class:expr,)* }) => {{
		const _: fn($type) = |$type { $($field: _),* }| {};
		&[$((stringify!($field), $class)),*]
	}};
}

pub const AGENT_REGISTRATION: &[(&str, OnRegister)] = classify!(AgentBindings {
	model: OnRegister::Derived,
	reference_embedding: OnRegister::Authored,
	instructions: OnRegister::Authored,
	bindings: OnRegister::Authored,
	remove_default: OnRegister::Authored,
	exposure: OnRegister::Unpinned,
	projection_version: OnRegister::Pinned(|| json!(ProjectionFamily::latest())),
	harness_contract: OnRegister::Pinned(|| json!(HarnessContract::latest())),
	prompt_cache: OnRegister::Derived,
	agent_plugins: OnRegister::Authored,
	agent_plugin_settings: OnRegister::Authored,
});

pub const MODEL_REGISTRATION: &[(&str, OnRegister)] = classify!(ModelConfig {
	provider: OnRegister::Authored,
	model_id: OnRegister::Authored,
	endpoint: OnRegister::Authored,
	provider_credential: OnRegister::Authored,
	plan_connection: OnRegister::Authored,
	wire_api: OnRegister::Unpinned,
	request_timeout_secs: OnRegister::Authored,
	streaming: OnRegister::Authored,
	stream_stall_timeout_secs: OnRegister::Authored,
	reasoning_effort: OnRegister::Authored,
	reasoning_passback: OnRegister::Authored,
	context_window: OnRegister::Authored,
	compaction_threshold: OnRegister::Authored,
	provider_max_output_tokens: OnRegister::Authored,
	modalities: OnRegister::Authored,
	max_images_per_request: OnRegister::Authored,
	media_routes: OnRegister::Authored,
	provider_route: OnRegister::Authored,
	cost: OnRegister::Authored,
	cache_mode: OnRegister::Derived,
});

/// Fields of the `context_source` declaration a Source may carry. A Source
/// without one keeps its adapter's own bounded behavior and gains none here.
pub const SOURCE_REGISTRATION: &[(&str, OnRegister)] = classify!(SourceDeclaration {
	provider: OnRegister::Authored,
	operation: OnRegister::Authored,
	tools: OnRegister::Authored,
	pin: OnRegister::Authored,
	volatility: OnRegister::Authored,
	// All semantic Sources of an Agent share one Query Policy, and a Source
	// that declares none already uses the omitted one (#2135).
	query: OnRegister::Unpinned,
	refresh: OnRegister::Pinned(|| json!(RefreshPolicy::latest())),
	disclosure: OnRegister::Authored,
	required_home: OnRegister::Authored,
});

pub const AGENT_INSTALLATION: &[(&str, OnInstall)] = classify!(AgentBindings {
	model: OnInstall::Dependency,
	reference_embedding: OnInstall::Protected,
	instructions: OnInstall::Overridable,
	bindings: OnInstall::Dependency,
	remove_default: OnInstall::Protected,
	exposure: OnInstall::Overridable,
	projection_version: OnInstall::Overridable,
	harness_contract: OnInstall::Overridable,
	prompt_cache: OnInstall::Overridable,
	agent_plugins: OnInstall::Overridable,
	agent_plugin_settings: OnInstall::Overridable,
});

/// A Model references no other definition, so an installer may fit all of it
/// to the receiving Tenant. The result is validated like a new Model.
pub const MODEL_INSTALLATION: &[(&str, OnInstall)] = classify!(ModelConfig {
	provider: OnInstall::Overridable,
	model_id: OnInstall::Overridable,
	endpoint: OnInstall::Overridable,
	provider_credential: OnInstall::Overridable,
	plan_connection: OnInstall::Overridable,
	wire_api: OnInstall::Overridable,
	request_timeout_secs: OnInstall::Overridable,
	streaming: OnInstall::Overridable,
	stream_stall_timeout_secs: OnInstall::Overridable,
	reasoning_effort: OnInstall::Overridable,
	reasoning_passback: OnInstall::Overridable,
	context_window: OnInstall::Overridable,
	compaction_threshold: OnInstall::Overridable,
	provider_max_output_tokens: OnInstall::Overridable,
	modalities: OnInstall::Overridable,
	max_images_per_request: OnInstall::Overridable,
	media_routes: OnInstall::Overridable,
	provider_route: OnInstall::Overridable,
	cost: OnInstall::Overridable,
	cache_mode: OnInstall::Overridable,
});

#[cfg(test)]
mod tests;
