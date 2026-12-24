//! Tenant Apps: built-in and Marketplace app packages, App Placements,
//! stable per-Placement Preview origins, `/_aidash/events` notices, and
//! Configurator tools (#1658).
//!
//! Stage 3 wiring (outside this module's owned paths):
//! - Export `pub mod tenant_apps;` in `server/src/apps.rs` and register
//!   `tenant_apps::urls::url_patterns()` in `server/src/routes.rs` and
//!   `tenant_apps::openapi::register(...)` in `server/src/config/openapi.rs`.
//! - Add `DefinitionKind::App` to `server/src/apps/registry/models/states.rs`.
//! - Add `placement_id: Option<Uuid>` to `CorePreviews` and route
//!   `Gateway::app` / `Gateway::app_events` to `preview_authority`.
//! - Resolve GraphQL `placementSettings` via `repository::load_live_placement_settings`.
//! - Wire `tools::execute` for `app_find`, `app_request`, and `app_place`.

pub mod agents;
pub(crate) mod builtin_placements;
pub mod builtins;
pub mod duty_drafts;
pub mod events_sse;
pub mod listings;
pub mod models;
pub mod openapi;
pub mod pod_runtime;
pub mod preview_authority;
pub(crate) mod reach;
pub mod repository;
pub mod service;
pub mod tools;
pub mod trials;
pub mod urls;
pub mod views;
