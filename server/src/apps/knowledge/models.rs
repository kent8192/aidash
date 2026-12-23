//! Persistent records owned by the semantic app.
pub(crate) mod cleanup;
mod embedding_attempt;
pub use embedding_attempt::EmbeddingAttempt;
mod index_configuration;
mod memory_decay;
pub(crate) mod memory_documents;
pub use memory_documents::{MemoryDocument, MemoryFactSupersession, MemoryVerifiedCounterEvidence};
mod memory_journal_proof;
pub(crate) mod memory_records;
mod memory_tenant_scope;
pub(crate) mod memory_units;
pub use memory_journal_proof::MemoryJournalProof;
pub use memory_tenant_scope::MemoryTenantScope;
mod read_dependencies;
pub(crate) mod unit_origins;

mod semantic_collections;
pub use semantic_collections::SemanticCollection;
mod semantic_entries;
pub use semantic_entries::SemanticEntry;
mod semantic_history;
pub use semantic_history::SemanticHistory;
mod semantic_image_publications;
pub use semantic_image_publications::SemanticImagePublication;
mod semantic_image_ledgers;
pub use semantic_image_ledgers::SemanticImageLedger;
mod semantic_indexes;
pub use semantic_indexes::SemanticIndexe;
mod semantic_points;
pub use semantic_points::SemanticPoint;
mod semantic_run_reads;
pub use semantic_run_reads::SemanticRunRead;

pub mod states;

pub mod semantic_remote_attempts;

pub mod semantic_remote_operations;

pub mod semantic_remote_reads;

pub mod semantic_remote_receipts;
