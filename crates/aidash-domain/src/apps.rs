//! Tenant Apps: package manifests, CDN pinning, Placement scope narrowing,
//! JSON Schema settings validation, and Serving Version transitions (#1658).
//!
//! # Stage 3 Configurator Tool Wiring
//!
//! This module exports [`APP_TOOLS`] (`["app_find", "app_request", "app_place"]`)
//! without modifying `crates/aidash-domain/src/tool/configurator.rs` or
//! `crates/aidash-application/src/registry/system/configurator.rs`. When wiring
//! Stage 3 integration:
//! 1. Append `"app_find"`, `"app_request"`, `"app_place"` to
//!    `aidash_domain::tool::configurator::TOOLS` (or extend it from `APP_TOOLS`).
//! 2. Register tool schemas/dispatchers for those three tools in the Configurator
//!    system catalog (`crates/aidash-application/src/registry/system/configurator.rs`).
//! 3. Keep Serving Version selection out of Configurator tools (decision 12).

pub mod agents;
pub mod cdn;
pub mod duty_template;
pub mod listing;
pub mod manifest;
pub mod merge;
pub mod package;
pub mod placement;
pub mod settings;

#[cfg(test)]
mod tests;

pub use agents::{AppAgent, ChosenAgents, choose_agents};
pub use cdn::{
	CdnDependency, DEFAULT_CDN_ALLOWLIST, normalize_cdn_host, validate_cdn_dependency,
	validate_cdn_host,
};
pub use duty_template::{AppDutyTemplate, DutyDraft, TemplateParameter, TemplateTrigger};
pub use listing::{
	AppListing, ListingOrigin, files_digest, is_later, parse_lineage, refuse_manifest_secrets,
	refuse_secrets, same_place,
};
pub use manifest::{
	AppManifest, AppSource, BundledToolManifest, BundledToolRuntime, DutyTemplateRef,
	MANIFEST_SCHEMA_VERSION,
};
pub use merge::{Conflict, MANIFEST_FILE, Merged, merge_upstream};
pub use package::{
	BUILTIN_APP_PREFIX, is_safe_relative_path, validate_app_manifest, validate_package_files,
};
pub use placement::{
	DRAIN_TIMEOUT_SECONDS, PlacementScopeKind, PlacementSpec, ServingVersionDecision,
	ServingVersionState, ViewerAccess, decide_serving_switch, decide_serving_withdrawal,
	narrow_allowed_nodes, narrow_viewer_access,
};
pub use settings::{
	SettingsValidationError, validate_placement_settings, validate_settings_schema,
};

/// The Registry kind of an app version.
pub const REGISTRY_KIND: &str = "app";
/// What a stored app version records about its own approval. All else in it is
/// what an approver decides on, a withdrawal included.
pub const LIFECYCLE_FIELDS: &[&str] = &["approved", "approved_at", "chosen_agents"];

/// Reserved path prefix served by the Preview gateway for every Tenant App.
pub const APP_RESERVED_PREFIX: &str = "/_aidash/";
/// Gateway-hosted SSE endpoint carrying pointer-only notices without waking the App Pod.
pub const APP_EVENTS_PATH: &str = "/_aidash/events";
/// Configurator tools introduced for Tenant Apps (#1658 decision 34).
pub const APP_TOOLS: &[&str] = &[
	"app_find",
	"app_request",
	"app_place",
	"app_scaffold",
	"app_validate",
	"app_register",
];
