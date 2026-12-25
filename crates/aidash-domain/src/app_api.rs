//! Shared contracts for the App API (#1655, #1866): unified Declared Effects,
//! Placement-scoped caller authority, token claims, and notification guards.

pub mod effects;
pub mod error_code;
pub mod flows;
pub mod scope;

pub use effects::{AidashDataKind, DeclaredEffect, DeclaredEffects};
pub use error_code::AppApiErrorCode;
pub use scope::{
	AppCallerKind, AppCallerScope, AppTokenClaims, MAX_NOTIFICATION_BODY_CHARS,
	MAX_NOTIFICATION_LINK_BYTES, MAX_NOTIFICATION_TITLE_CHARS, PlacementScope,
	validate_notification_link, validate_notification_text,
};

#[cfg(test)]
mod tests;
