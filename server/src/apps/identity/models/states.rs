//! Finite domain states shared by business rules and persistence.

use aidash_domain::provenance::ContentKind;
use reinhardt::ModelEnum;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, ModelEnum)]
#[model_enum(repr = "string")]
pub enum AuthorizationRunReadResourceKind {
	#[default]
	#[model_enum(value = "task")]
	#[serde(rename = "task")]
	Task,
	#[model_enum(value = "message")]
	#[serde(rename = "message")]
	Message,
	#[model_enum(value = "run")]
	#[serde(rename = "run")]
	Run,
	#[model_enum(value = "memory")]
	#[serde(rename = "memory")]
	Memory,
	#[model_enum(value = "artifact")]
	#[serde(rename = "artifact")]
	Artifact,
	#[model_enum(value = "conversation")]
	#[serde(rename = "conversation")]
	Conversation,
	#[model_enum(value = "generation")]
	#[serde(rename = "generation")]
	Generation,
	#[model_enum(value = "workspace_events")]
	#[serde(rename = "workspace_events")]
	ThreadEvents,
	#[model_enum(value = "drive_file")]
	#[serde(rename = "drive_file")]
	DriveFile,
	#[model_enum(value = "attachment")]
	#[serde(rename = "attachment")]
	Attachment,
}

impl From<ContentKind> for AuthorizationRunReadResourceKind {
	fn from(kind: ContentKind) -> Self {
		match kind {
			ContentKind::Message => Self::Message,
			ContentKind::Task => Self::Task,
			ContentKind::Run => Self::Run,
			ContentKind::Memory => Self::Memory,
			ContentKind::Artifact => Self::Artifact,
			ContentKind::Generation => Self::Generation,
			ContentKind::Conversation => Self::Conversation,
			ContentKind::WorkspaceEvents => Self::ThreadEvents,
			ContentKind::DriveFile => Self::DriveFile,
			ContentKind::Attachment => Self::Attachment,
		}
	}
}

impl From<AuthorizationRunReadResourceKind> for ContentKind {
	fn from(kind: AuthorizationRunReadResourceKind) -> Self {
		match kind {
			AuthorizationRunReadResourceKind::Task => Self::Task,
			AuthorizationRunReadResourceKind::Message => Self::Message,
			AuthorizationRunReadResourceKind::Run => Self::Run,
			AuthorizationRunReadResourceKind::Memory => Self::Memory,
			AuthorizationRunReadResourceKind::Artifact => Self::Artifact,
			AuthorizationRunReadResourceKind::Conversation => Self::Conversation,
			AuthorizationRunReadResourceKind::Generation => Self::Generation,
			AuthorizationRunReadResourceKind::ThreadEvents => Self::WorkspaceEvents,
			AuthorizationRunReadResourceKind::DriveFile => Self::DriveFile,
			AuthorizationRunReadResourceKind::Attachment => Self::Attachment,
		}
	}
}
