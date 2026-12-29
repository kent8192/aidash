//! The checks of ADRs 0280 to 0287, run against the public domain API alone: no database, no model
//! and no clock but the one each check moves.
mod claims;
mod connections;
mod fixtures;
mod judgments;
mod memory;
mod notices;
mod operations;
mod plugins;
mod scaling;
mod side_effects;
mod spending;
mod tasks;
