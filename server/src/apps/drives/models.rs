//! Reinhardt records for Drive metadata and background work.
use chrono::{DateTime, Utc};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::{db::orm::Json, model};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[model(app_label = "execution", table_name = "drives")]
#[derive(Serialize, Deserialize)]
pub struct DrivesRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub node: String,
	#[field]
	pub closed: bool,
	#[field]
	pub head: i64,
}

#[model(app_label = "execution", table_name = "drive_versions")]
#[derive(Serialize, Deserialize)]
pub struct DriveVersionsRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "drive_versions_drives_fkey",
		db_index = false
	)]
	pub drive: ForeignKeyField<DrivesRow>,
	#[field]
	pub version: i64,
	#[field(field_type = "text")]
	pub author: String,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub change_count: i64,
	#[field(null = true)]
	pub task_id: Option<Uuid>,
	#[field(null = true)]
	pub run_id: Option<Uuid>,
	#[field(null = true)]
	pub operation_id: Option<Uuid>,
}

#[model(app_label = "execution", table_name = "drive_entries")]
#[derive(Serialize, Deserialize)]
pub struct DriveEntriesRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "drive_entries_drives_fkey",
		db_index = false
	)]
	pub drive: ForeignKeyField<DrivesRow>,
	#[field(field_type = "text")]
	pub path: String,
	#[field(field_type = "text")]
	pub digest: String,
	#[field]
	pub size: i64,
	#[field(field_type = "text")]
	pub media_type: String,
	#[field]
	pub added_in_version: i64,
	#[field(null = true)]
	pub removed_in_version: Option<i64>,
	#[field]
	pub indexed: bool,
	#[field(null = true)]
	pub owner_departed_at: Option<DateTime<Utc>>,
}

#[model(app_label = "execution", table_name = "drive_trash")]
#[derive(Serialize, Deserialize)]
pub struct DriveTrashRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "drive_trash_drives_fkey",
		db_index = false
	)]
	pub drive: ForeignKeyField<DrivesRow>,
	#[field(field_type = "text")]
	pub path: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "drive_trash_drive_entries_fkey",
		db_index = false
	)]
	pub entry: ForeignKeyField<DriveEntriesRow>,
	#[field]
	pub removed_in_version: i64,
	#[field]
	pub expires_at: DateTime<Utc>,
}

#[model(app_label = "execution", table_name = "drive_jobs")]
#[derive(Serialize, Deserialize)]
pub struct DriveJobsRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "drive_jobs_drives_fkey",
		db_index = false
	)]
	pub drive: ForeignKeyField<DrivesRow>,
	#[field]
	pub run_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field(field_type = "text")]
	pub author: String,
	#[field]
	pub plan: Json<Value>,
	#[field(field_type = "text", max_length = 64)]
	pub state: PublicationState,
	#[field(field_type = "text", null = true)]
	pub result: Option<String>,
	#[field]
	pub created_at: DateTime<Utc>,
	/// Failed attempts since the last success; the next try waits for `retry_at`.
	#[field(default = 0)]
	pub attempts: i64,
	#[field(null = true)]
	pub retry_at: Option<DateTime<Utc>>,
	/// Immutable token generated per job claim so staging reservations and
	/// renewals stay fenced to one claim generation across lease extensions.
	#[field(null = true)]
	pub owner_token: Option<Uuid>,
}

#[model(app_label = "execution", table_name = "drive_job_staging")]
#[derive(Serialize, Deserialize)]
pub struct DriveJobStagingRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "drive_job_staging_drive_jobs_fkey",
		db_index = false
	)]
	pub job: ForeignKeyField<DriveJobsRow>,
	#[field]
	pub owner_token: Uuid,
	#[field(field_type = "text")]
	pub digest: String,
	#[field]
	pub size: i64,
	#[field(field_type = "text", max_length = 64)]
	pub state: StagingState,
	#[field]
	pub lease_until: DateTime<Utc>,
	#[field]
	pub created_at: DateTime<Utc>,
}

#[model(app_label = "execution", table_name = "drive_job_blobs")]
#[derive(Serialize, Deserialize)]
pub struct DriveJobBlobsRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "drive_job_blobs_drive_jobs_fkey",
		db_index = false
	)]
	pub job: ForeignKeyField<DriveJobsRow>,
	#[field(field_type = "text")]
	pub digest: String,
}

#[model(app_label = "execution", table_name = "drive_run_reads")]
#[derive(Serialize, Deserialize)]
pub struct DriveRunReadsRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub thread_id: Uuid,
	#[field]
	pub run_id: Uuid,
	#[field]
	pub entry_id: Uuid,
}

#[model(app_label = "knowledge", table_name = "drive_index_requests")]
#[derive(Serialize, Deserialize)]
pub struct DriveIndexRequestsRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "drive_index_requests_drives_fkey",
		db_index = false
	)]
	pub drive: ForeignKeyField<DrivesRow>,
	#[field]
	pub version: i64,
	#[field(field_type = "text")]
	pub requester: String,
	#[field(null = true)]
	pub estimated_micros: Option<i64>,
	#[field(field_type = "text", max_length = 64)]
	pub state: IndexState,
	/// Failed attempts since the last success; the next try waits for `retry_at`.
	#[field(default = 0)]
	pub attempts: i64,
	#[field(null = true)]
	pub retry_at: Option<DateTime<Utc>>,
}

/// Why a Drive file's content is or is not indexed under an embedding model:
/// `indexed`, `waiting` (for example for a Runner) or `not_indexed` (#1168).
#[model(app_label = "knowledge", table_name = "drive_index_files")]
#[derive(Serialize, Deserialize)]
pub struct DriveIndexFilesRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub digest: String,
	#[field(field_type = "text")]
	pub embedding_key: String,
	#[field(field_type = "text", max_length = 64)]
	pub state: FileState,
	#[field(field_type = "text", null = true)]
	pub reason: Option<String>,
}

#[model(app_label = "knowledge", table_name = "drive_passages")]
#[derive(Serialize, Deserialize)]
pub struct DrivePassagesRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub digest: String,
	#[field(field_type = "text")]
	pub embedding_key: String,
	#[field]
	pub ordinal: i64,
	#[field(null = true)]
	pub start_line: Option<i64>,
	#[field(null = true)]
	pub end_line: Option<i64>,
	#[field(field_type = "text", null = true)]
	pub body: Option<String>,
	#[field]
	pub vector: Json<Value>,
}

#[model(app_label = "execution", table_name = "drive_read_dependencies")]
#[derive(Serialize, Deserialize)]
pub struct DriveReadDependenciesRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "drive_read_dependencies_run_id_fk",
		db_index = false,
		on_delete = Cascade
	)]
	pub run: ForeignKeyField<crate::apps::execution::models::Run>,
	#[field]
	pub drive_id: Uuid,
	#[field]
	pub version: i64,
	#[field(field_type = "text")]
	pub path: String,
	#[field]
	pub prefix: bool,
	#[field(field_type = "text")]
	pub observation_hash: String,
	#[field]
	pub members: Json<Value>,
}

#[model(app_label = "execution", table_name = "drive_snapshot_pins")]
#[derive(Serialize, Deserialize)]
pub struct DriveSnapshotPinsRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "drive_snapshot_pins_run_id_fk",
		db_index = false,
		on_delete = Cascade
	)]
	pub run: ForeignKeyField<crate::apps::execution::models::Run>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "drive_snapshot_pins_drive_id_fk",
		db_index = false,
		on_delete = Cascade
	)]
	pub drive: ForeignKeyField<DrivesRow>,
	#[field]
	pub version: i64,
}

#[model(app_label = "execution", table_name = "drive_csv_keys")]
#[derive(Serialize, Deserialize)]
pub struct DriveCsvKeysRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "drive_csv_keys_drive_id_fk",
		db_index = false,
		on_delete = Cascade
	)]
	pub drive: ForeignKeyField<DrivesRow>,
	#[field(field_type = "text")]
	pub path: String,
	#[field(field_type = "text")]
	pub key_column: String,
}

#[model(app_label = "knowledge", table_name = "drive_index_builds")]
#[derive(Serialize, Deserialize)]
pub struct DriveIndexBuild {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(null = true)]
	pub request_id: Option<Uuid>,
	#[field]
	pub revision: i64,
	#[field(field_type = "text")]
	pub target: String,
	#[field(null = true)]
	pub owner: Option<Uuid>,
	#[field]
	pub lease_until: DateTime<Utc>,
}

#[model(app_label = "knowledge", table_name = "drive_index_inputs")]
#[derive(Serialize, Deserialize)]
pub struct DriveIndexInput {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_column = "build_id",
		db_constraint = "drive_index_inputs_build_id_fkey",
		db_index = false,
		on_delete = Cascade
	)]
	pub index_build: ForeignKeyField<DriveIndexBuild>,
	#[field]
	pub entry_id: Uuid,
	#[field]
	pub version: i64,
	#[field(field_type = "text")]
	pub digest: String,
	#[field(field_type = "text")]
	pub embedding_key: String,
	#[field(field_type = "text", max_length = 64)]
	pub state: FileState,
	#[field(field_type = "text", null = true)]
	pub reason: Option<String>,
	#[field(null = true)]
	pub passage_count: Option<i64>,
}

#[model(app_label = "knowledge", table_name = "drive_index_parts")]
#[derive(Serialize, Deserialize)]
pub struct DriveIndexPart {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "drive_index_parts_input_id_fkey",
		db_index = false,
		on_delete = Cascade
	)]
	pub input: ForeignKeyField<DriveIndexInput>,
	#[field]
	pub ordinal: i64,
	#[field(null = true)]
	pub start_line: Option<i64>,
	#[field(null = true)]
	pub end_line: Option<i64>,
	#[field(field_type = "text", null = true)]
	pub body: Option<String>,
	#[field]
	pub vector: Json<Value>,
}

#[derive(
	Clone,
	Copy,
	Debug,
	PartialEq,
	Eq,
	Hash,
	serde::Serialize,
	serde::Deserialize,
	Default,
	reinhardt::ModelEnum,
)]
#[model_enum(repr = "string")]
pub enum PublicationState {
	#[default]
	#[model_enum(value = "pending")]
	#[serde(rename = "pending")]
	Pending,
	#[model_enum(value = "awaiting_review")]
	#[serde(rename = "awaiting_review")]
	AwaitingReview,
	/// A review asked for changes, so the Run's proposal was withdrawn.
	#[model_enum(value = "superseded")]
	#[serde(rename = "superseded")]
	Superseded,
	#[model_enum(value = "finished")]
	#[serde(rename = "finished")]
	Finished,
	#[model_enum(value = "failed")]
	#[serde(rename = "failed")]
	Failed,
}

#[derive(
	Clone,
	Copy,
	Debug,
	PartialEq,
	Eq,
	Hash,
	serde::Serialize,
	serde::Deserialize,
	Default,
	reinhardt::ModelEnum,
)]
#[model_enum(repr = "string")]
pub enum StagingState {
	#[default]
	#[model_enum(value = "reserved")]
	#[serde(rename = "reserved")]
	Reserved,
	#[model_enum(value = "uploaded")]
	#[serde(rename = "uploaded")]
	Uploaded,
}

#[derive(
	Clone,
	Copy,
	Debug,
	PartialEq,
	Eq,
	Hash,
	serde::Serialize,
	serde::Deserialize,
	Default,
	reinhardt::ModelEnum,
)]
#[model_enum(repr = "string")]
pub enum IndexState {
	#[default]
	#[model_enum(value = "pending")]
	#[serde(rename = "pending")]
	Pending,
	#[model_enum(value = "confirmed")]
	#[serde(rename = "confirmed")]
	Confirmed,
	#[model_enum(value = "awaiting_confirmation")]
	#[serde(rename = "awaiting_confirmation")]
	AwaitingConfirmation,
	#[model_enum(value = "ready")]
	#[serde(rename = "ready")]
	Ready,
	#[model_enum(value = "declined")]
	#[serde(rename = "declined")]
	Declined,
	#[model_enum(value = "access_lost")]
	#[serde(rename = "access_lost")]
	AccessLost,
	#[model_enum(value = "failed")]
	#[serde(rename = "failed")]
	Failed,
}

#[derive(
	Clone,
	Copy,
	Debug,
	PartialEq,
	Eq,
	Hash,
	serde::Serialize,
	serde::Deserialize,
	Default,
	reinhardt::ModelEnum,
)]
#[model_enum(repr = "string")]
pub enum FileState {
	#[default]
	#[model_enum(value = "pending")]
	#[serde(rename = "pending")]
	Pending,
	#[model_enum(value = "waiting")]
	#[serde(rename = "waiting")]
	Waiting,
	#[model_enum(value = "indexed")]
	#[serde(rename = "indexed")]
	Indexed,
	#[model_enum(value = "not_indexed")]
	#[serde(rename = "not_indexed")]
	NotIndexed,
}
