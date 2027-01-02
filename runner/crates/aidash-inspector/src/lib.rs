//! Bundled OCI image and package inspection service (`aidash-inspection/1`, ADR 0295).
pub mod archive;
pub mod auth;
pub mod clamd;
pub mod config;
pub mod feeds;
pub mod server;
pub mod tools;

pub use auth::Auth;
pub use config::{FeedsConfig, InspectorConfig};
pub use feeds::{FeedsService, serve_feeds};
pub use server::{InspectorService, serve_inspector};

use aidash_runner_protocol::inspection::INSPECTION_PROTOCOL;

pub fn inspector_manifest() -> serde_json::Value {
	serde_json::json!({
		"protocol_version": INSPECTION_PROTOCOL,
		"capabilities": [
			"image_inspect",
			"file_inspect",
			"sbom_rematch",
			"feeds_mirror",
		],
	})
}
