//! Service functions for semantic.
//!
//! Adapt application use cases for views, commands, and inherited worker scopes.

pub use super::models::states;

pub mod entries;
pub(crate) mod keyless_embedding_backfill;
pub(crate) mod memory_learning;
pub(crate) mod memory_lookup;
pub(crate) mod memory_models;
pub(crate) mod memory_promotion;
pub mod memory_recovery;
pub mod native_memory;

pub mod core;
pub use core::*;

pub(crate) mod remote;

pub(crate) mod memory_context;
pub use memory_context::corpus_digest;

pub(crate) mod memory_administration;

pub mod memory_impact;

pub(crate) mod remote_memory;
pub(crate) mod remote_memory_models;

pub(crate) mod memory_edit;

#[cfg(test)]
mod memory_acceptance_tests;
