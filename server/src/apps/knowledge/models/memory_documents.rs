//! Versioned Built-in Memory. Provenance and confirmed amendments outlive snapshots.
use aidash_domain::memory::documents::ProvenanceRef;
use chrono::{DateTime, Utc};
use reinhardt::{
	db::{associations::ForeignKeyField, orm::Json},
	model,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[model(app_label = "knowledge", table_name = "memory_documents")]
#[derive(Serialize, Deserialize)]
pub struct MemoryDocument {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text", null = true)]
	pub node: Option<String>,
	#[field(field_type = "text")]
	pub scope_kind: String,
	#[field(field_type = "text", null = true)]
	pub owner_kind: Option<String>,
	#[field(field_type = "text", null = true)]
	pub owner_id: Option<String>,
	#[field(field_type = "text", null = true)]
	pub home_node: Option<String>,
	#[field(null = true)]
	pub thread_generation: Option<i64>,
	#[field(field_type = "text")]
	pub virtual_path: String,
	#[field(field_type = "text")]
	pub doc_kind: String,
	#[field(field_type = "text")]
	pub title: String,
	#[field(field_type = "text")]
	pub body: String,
	#[field(null = true)]
	pub categories: Option<Json<Value>>,
	#[field(null = true)]
	pub time_from: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub time_through: Option<DateTime<Utc>>,
	#[field(field_type = "text")]
	pub maturity: String,
	#[field(field_type = "text")]
	pub verification: String,
	#[field]
	pub revision: i64,
	#[field]
	pub revoked: bool,
	#[field]
	pub metadata: Json<Value>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}

#[model(app_label = "knowledge", table_name = "memory_document_versions")]
#[derive(Serialize, Deserialize)]
pub struct MemoryDocumentVersion {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "memory_document_versions_document_fkey",
		db_index = false,
		on_delete = Cascade
	)]
	pub document: ForeignKeyField<crate::apps::knowledge::models::memory_documents::MemoryDocument>,
	#[field]
	pub revision: i64,
	#[field(field_type = "text")]
	pub body: String,
	#[field]
	pub metadata: Json<Value>,
	#[field(field_type = "text")]
	pub editor_kind: String,
	#[field(field_type = "text")]
	pub reason: String,
	#[field(field_type = "text")]
	pub idempotency_key: String,
	#[field]
	pub created_at: DateTime<Utc>,
}

#[model(app_label = "knowledge", table_name = "memory_amendments")]
#[derive(Serialize, Deserialize)]
pub struct MemoryAmendment {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "memory_amendments_document_fkey",
		db_index = false,
		on_delete = Cascade
	)]
	pub document: ForeignKeyField<crate::apps::knowledge::models::memory_documents::MemoryDocument>,
	#[field(field_type = "text")]
	pub stable_section_id: String,
	#[field(field_type = "text")]
	pub exact_wording: String,
	#[field(field_type = "text")]
	pub applicability: String,
	#[field(field_type = "text")]
	pub author_subject: String,
	#[field(field_type = "text")]
	pub confirmed_by: String,
	#[field]
	pub confirmed_at: DateTime<Utc>,
	#[field(null = true)]
	pub superseded_by: Option<Uuid>,
	#[field(null = true)]
	pub cleared_at: Option<DateTime<Utc>>,
	#[field(field_type = "text", null = true)]
	pub cleared_by: Option<String>,
	#[field]
	pub inherited_provenance: Json<Vec<ProvenanceRef>>,
	#[field(null = true)]
	pub erased_at: Option<DateTime<Utc>>,
}

#[model(app_label = "knowledge", table_name = "memory_sources")]
#[derive(Serialize, Deserialize)]
pub struct MemorySource {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub source_kind: String,
	#[field(field_type = "text")]
	pub source_key: String,
	#[field]
	pub source_revision: i64,
	#[field(field_type = "text")]
	pub scope_kind: String,
	#[field(field_type = "text")]
	pub status: String,
	#[field(field_type = "text", null = true)]
	pub revocation_kind: Option<String>,
	#[field(null = true)]
	pub grant_id: Option<Uuid>,
	#[field]
	pub do_not_relearn: bool,
	#[field]
	pub fence_epoch: i64,
	#[field(field_type = "text", null = true)]
	pub canonical_source_key: Option<String>,
	#[field(null = true)]
	pub effective_at: Option<DateTime<Utc>>,
	#[field]
	pub metadata: Json<Value>,
}

#[model(app_label = "knowledge", table_name = "memory_sharing_grants")]
#[derive(Serialize, Deserialize)]
pub struct MemorySharingGrant {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "memory_sharing_grants_source_fkey",
		db_index = false
	)]
	pub source: ForeignKeyField<crate::apps::knowledge::models::memory_documents::MemorySource>,
	#[field]
	pub source_revision: i64,
	#[field(field_type = "text")]
	pub scope_kind: String,
	#[field(field_type = "text", null = true)]
	pub node: Option<String>,
	#[field(field_type = "text")]
	pub granted_by: String,
	#[field]
	pub granted_at: DateTime<Utc>,
	#[field(null = true)]
	pub revoked_at: Option<DateTime<Utc>>,
}

#[model(app_label = "knowledge", table_name = "memory_document_sources")]
#[derive(Serialize, Deserialize)]
pub struct MemoryDocumentSource {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "memory_document_sources_document_fkey",
		db_index = false,
		on_delete = Cascade
	)]
	pub document: ForeignKeyField<crate::apps::knowledge::models::memory_documents::MemoryDocument>,
	#[field]
	pub document_revision: i64,
	#[field(field_type = "text", null = true)]
	pub index_entry_key: Option<String>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "memory_document_sources_source_fkey",
		db_index = false
	)]
	pub source: ForeignKeyField<crate::apps::knowledge::models::memory_documents::MemorySource>,
	#[field]
	pub source_revision: i64,
	#[field(null = true)]
	pub grant_id: Option<Uuid>,
}

#[model(app_label = "knowledge", table_name = "memory_revocation_fences")]
#[derive(Serialize, Deserialize)]
pub struct MemoryRevocationFence {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub source_id: Uuid,
	#[field]
	pub source_revision: i64,
	#[field(field_type = "text")]
	pub revocation_kind: String,
	#[field(null = true)]
	pub grant_id: Option<Uuid>,
	#[field(field_type = "text", null = true)]
	pub subject: Option<String>,
	#[field]
	pub fence_epoch: i64,
	#[field]
	pub created_at: DateTime<Utc>,
}

#[model(app_label = "knowledge", table_name = "memory_document_reads")]
#[derive(Serialize, Deserialize)]
pub struct MemoryDocumentRead {
	#[field(primary_key = true, field_type = "text")]
	pub tenant: String,
	#[field(primary_key = true)]
	pub run_id: Uuid,
	#[field(primary_key = true)]
	pub document_id: Uuid,
	#[field(primary_key = true)]
	pub revision: i64,
	#[field]
	pub scope: Json<aidash_domain::memory::documents::MemoryScope>,
	#[field]
	pub provenance: Json<Vec<ProvenanceRef>>,
}

#[model(app_label = "knowledge", table_name = "memory_remote_document_reads")]
#[derive(Serialize, Deserialize)]
pub struct MemoryRemoteDocumentRead {
	#[field(primary_key = true, field_type = "text")]
	pub tenant: String,
	#[field(primary_key = true)]
	pub grant_id: Uuid,
	#[field(primary_key = true)]
	pub document_id: Uuid,
	#[field(primary_key = true)]
	pub revision: i64,
	#[field]
	pub scope: Json<aidash_domain::memory::documents::MemoryScope>,
	#[field]
	pub provenance: Json<Vec<ProvenanceRef>>,
}

#[model(app_label = "knowledge", table_name = "memory_synonyms")]
#[derive(Serialize, Deserialize)]
pub struct MemorySynonym {
	#[field(primary_key = true, field_type = "text")]
	pub tenant: String,
	#[field(primary_key = true, field_type = "text")]
	pub term: String,
	#[field]
	pub synonyms: Vec<String>,
}

#[model(app_label = "knowledge", table_name = "memory_dreaming_routes")]
#[derive(Serialize, Deserialize)]
pub struct MemoryDreamingRoutes {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub owner: String,
	#[field]
	pub revision: i64,
	#[field]
	pub enabled: bool,
	#[field(null = true)]
	pub selection: Option<Json<Value>>,
	#[field(null = true)]
	pub payer: Option<Json<Value>>,
	#[field]
	pub daily_calls: i64,
	#[field(field_type = "text", null = true)]
	pub deferral: Option<String>,
	#[field(field_type = "text", null = true)]
	pub configured_by: Option<String>,
	/// The Node on which the person configured a route that has no Node of its
	/// own. Requests of a Personal or Tenant scope run there.
	#[field(field_type = "text", null = true)]
	pub configured_node: Option<String>,
	#[field(field_type = "text")]
	pub reconciliation_mode: String,
	/// When the scope of this route is compared again.
	#[field(null = true)]
	pub next_reconciliation: Option<DateTime<Utc>>,
}

#[model(app_label = "knowledge", table_name = "memory_dreaming_usage")]
#[derive(Serialize, Deserialize)]
pub struct MemoryDreamingUsage {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub owner: String,
	#[field]
	pub day_number: i64,
	#[field]
	pub calls: i64,
}

#[model(app_label = "knowledge", table_name = "memory_distilled_candidates")]
#[derive(Serialize, Deserialize)]
pub struct MemoryDistilledCandidate {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub candidate_key: String,
	#[field(field_type = "text")]
	pub entry_kind: String,
	#[field(field_type = "text")]
	pub entry_id: String,
	#[field(field_type = "text")]
	pub entry_version: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "memory_distilled_candidates_document_fkey",
		db_index = false,
		on_delete = Cascade
	)]
	pub document: ForeignKeyField<crate::apps::knowledge::models::memory_documents::MemoryDocument>,
	#[field]
	pub document_revision: i64,
	#[field(field_type = "text")]
	pub maturity: String,
	#[field(field_type = "text")]
	pub verification: String,
	#[field(field_type = "text")]
	pub state: String,
	#[field(field_type = "text", null = true)]
	pub revocation_kind: Option<String>,
	#[field(field_type = "text", null = true)]
	pub suspended_reason: Option<String>,
	#[field]
	pub admin_notice_required: bool,
	#[field(field_type = "text", null = true)]
	pub notice: Option<String>,
	#[field]
	pub contributing_nodes: Json<Value>,
	#[field(field_type = "text")]
	pub content_digest: String,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}

#[model(
	app_label = "knowledge",
	table_name = "memory_distilled_candidate_sources"
)]
#[derive(Serialize, Deserialize)]
pub struct MemoryDistilledCandidateSource {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "memory_distilled_candidate_sources_candidate_fkey",
		db_index = false,
		on_delete = Cascade
	)]
	pub candidate:
		ForeignKeyField<crate::apps::knowledge::models::memory_documents::MemoryDistilledCandidate>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "memory_distilled_candidate_sources_source_fkey",
		db_index = false
	)]
	pub source: ForeignKeyField<crate::apps::knowledge::models::memory_documents::MemorySource>,
	#[field]
	pub source_revision: i64,
	#[field(null = true)]
	pub grant_id: Option<Uuid>,
}

#[model(app_label = "knowledge", table_name = "memory_fact_supersessions")]
#[derive(Serialize, Deserialize)]
pub struct MemoryFactSupersession {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub scope_kind: String,
	#[field(field_type = "text", null = true)]
	pub node: Option<String>,
	#[field(field_type = "text", null = true)]
	pub owner_kind: Option<String>,
	#[field(field_type = "text", null = true)]
	pub owner_id: Option<String>,
	#[field(field_type = "text", null = true)]
	pub home_node: Option<String>,
	#[field(null = true)]
	pub thread_generation: Option<i64>,
	#[field]
	pub winner_fact_id: Uuid,
	#[field]
	pub winner_document_id: Uuid,
	#[field(field_type = "text")]
	pub winner_topic: String,
	#[field]
	pub loser_fact_id: Uuid,
	#[field]
	pub loser_document_id: Uuid,
	#[field(field_type = "text")]
	pub loser_topic: String,
	#[field(field_type = "text")]
	pub verdict_kind: String,
	#[field(field_type = "text")]
	pub reason_code: String,
	#[field]
	pub stage: i32,
	#[field]
	pub confidence_millionths: i32,
	#[field]
	pub shadow: bool,
	#[field(null = true)]
	pub undone_at: Option<DateTime<Utc>>,
	#[field(field_type = "text", null = true)]
	pub undone_by: Option<String>,
	#[field]
	pub created_at: DateTime<Utc>,
}

#[model(
	app_label = "knowledge",
	table_name = "memory_fact_supersession_sources"
)]
#[derive(Serialize, Deserialize)]
pub struct MemoryFactSupersessionSource {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "memory_fact_supersession_sources_parent_fkey",
		db_index = false,
		on_delete = Cascade
	)]
	pub supersession:
		ForeignKeyField<crate::apps::knowledge::models::memory_documents::MemoryFactSupersession>,
	#[field(field_type = "text")]
	pub role: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "memory_fact_supersession_sources_source_fkey",
		db_index = false
	)]
	pub source: ForeignKeyField<crate::apps::knowledge::models::memory_documents::MemorySource>,
	#[field]
	pub source_revision: i64,
	#[field(null = true)]
	pub grant_id: Option<Uuid>,
}

#[model(app_label = "knowledge", table_name = "memory_fact_undo_pins")]
#[derive(Serialize, Deserialize)]
pub struct MemoryFactUndoPin {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub scope_kind: String,
	#[field(field_type = "text", null = true)]
	pub node: Option<String>,
	#[field(field_type = "text", null = true)]
	pub owner_kind: Option<String>,
	#[field(field_type = "text", null = true)]
	pub owner_id: Option<String>,
	#[field(field_type = "text", null = true)]
	pub home_node: Option<String>,
	#[field(null = true)]
	pub thread_generation: Option<i64>,
	#[field]
	pub fact_id: Uuid,
	#[field]
	pub document_id: Uuid,
	#[field(field_type = "text")]
	pub topic: String,
	#[field(field_type = "text")]
	pub pinned_by: String,
	#[field]
	pub pinned_at: DateTime<Utc>,
	#[field(null = true)]
	pub cleared_at: Option<DateTime<Utc>>,
}

#[model(app_label = "knowledge", table_name = "memory_reconciliation_states")]
#[derive(Serialize, Deserialize)]
pub struct MemoryReconciliationState {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub scope_kind: String,
	#[field(field_type = "text", null = true)]
	pub node: Option<String>,
	#[field(field_type = "text", null = true)]
	pub owner_kind: Option<String>,
	#[field(field_type = "text", null = true)]
	pub owner_id: Option<String>,
	#[field(field_type = "text", null = true)]
	pub home_node: Option<String>,
	#[field(null = true)]
	pub thread_generation: Option<i64>,
	#[field(field_type = "text")]
	pub pair_key: String,
	#[field(field_type = "text")]
	pub state: String,
	#[field(field_type = "text")]
	pub reason_code: String,
	#[field]
	pub max_stage: i32,
	#[field(field_type = "text")]
	pub evaluated_fingerprint: String,
	#[field(field_type = "text")]
	pub first_topic: String,
	#[field(field_type = "text")]
	pub second_topic: String,
	#[field]
	pub first_document_id: Uuid,
	#[field]
	pub second_document_id: Uuid,
	#[field]
	pub updated_at: DateTime<Utc>,
}

#[model(
	app_label = "knowledge",
	table_name = "memory_verified_counter_evidence"
)]
#[derive(Serialize, Deserialize)]
pub struct MemoryVerifiedCounterEvidence {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub amendment_id: Uuid,
	#[field]
	pub document_id: Uuid,
	#[field]
	pub fact_id: Uuid,
	#[field]
	pub fact_document_id: Uuid,
	#[field(field_type = "text")]
	pub reason_code: String,
	#[field]
	pub stage: i32,
	#[field]
	pub confidence_millionths: i32,
	#[field]
	pub shadow: bool,
	#[field(null = true)]
	pub acknowledged_at: Option<DateTime<Utc>>,
	#[field(field_type = "text", null = true)]
	pub acknowledged_by: Option<String>,
	#[field]
	pub created_at: DateTime<Utc>,
}
