//! Authorized use cases and ports for Tenant Apps: Placement management,
//! Serving Version switching/withdrawal, and Marketplace package validation (#1658).

pub mod bundled_tools;
pub mod package;
pub mod placement;
pub mod serving;

#[cfg(test)]
mod tests;

pub use bundled_tools::bundled_tool_entries;
pub use package::{
	PackageStore, ValidatedPackage, validate_marketplace_package, validate_package_bundle,
};
pub use placement::{
	AppApproval, CreatePlacementInput, PlacementAuditAction, PlacementAuditDelta, PlacementRecord,
	PlacementRepository, RemovePlacementInput, UpdatePlacementInput, create_placement,
	format_settings_errors, remove_placement, update_placement,
};
pub use serving::{
	AppVersionRecord, ServingAuditAction, ServingAuditEvent, ServingVersionRepository,
	SwitchServingVersionInput, WithdrawVersionInput, switch_serving_version, withdraw_version,
};
