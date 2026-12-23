//! Knowledge persistence implements portable semantic ports.
pub(crate) mod access;
pub(crate) mod attachment_images;
pub(crate) mod bindings;
pub(crate) mod closing_prefixes;
pub(crate) mod disclosure;
pub(crate) mod engine_jobs;
pub(crate) mod external_memory;
#[cfg(test)]
use crate::apps::execution::test_database::DatabaseFixture;
#[cfg(test)]
mod contention;
/// One copy of the native-memory fixture for every repository test module.
#[cfg(test)]
#[allow(dead_code)] // Shared fixture includes helpers used only by the integration binary.
#[path = "tests/native_memory/fixture.rs"]
mod fixture;
pub(crate) mod indexing;
pub(crate) mod journal_proofs;
pub(crate) mod learning;
pub(crate) mod memory;
pub(crate) mod memory_documents;
pub(crate) mod memory_edit;
pub(crate) mod memory_enrollment;
pub(crate) mod memory_lookup;
pub(crate) mod memory_promotion;
pub(crate) mod memory_reads;
pub(crate) mod memory_scope;
pub(crate) mod model_results;
pub(crate) mod mutations;
pub(crate) mod native_memory;
#[cfg(test)]
#[path = "tests/native_memory/own_journal_lock.rs"]
mod own_journal_lock_tests;
pub(crate) mod paid;
pub mod postgres_vector;
pub(crate) mod recovery;
pub(crate) mod reembedding;
pub(crate) mod remote_journal;
pub(crate) mod remote_memory_reads;
pub(crate) mod remote_participants;
pub(crate) mod remote_status;
pub(crate) mod retrieval;
pub(crate) mod run_context;
pub(crate) mod sharing;
pub(crate) mod storage;
pub(crate) mod units;
#[cfg(test)]
#[path = "../execution/tests/support/upstream.rs"]
mod upstream;
