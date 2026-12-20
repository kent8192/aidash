//! Isolated execution uses a transport that contains no host command capability.
use crate::Result;
use async_trait::async_trait;
use serde_json::Value;
#[async_trait]
pub trait RunnerTransport: Send + Sync {
	async fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value>;
}

/// The migration cleanup endpoint still identifies a legacy volume by Space.
pub fn legacy_purge(space: uuid::Uuid) -> Value {
	serde_json::json!({"scratch_space_id": space})
}

/// Base envelope before dispatch adds optional permission, gateway and file fields.
pub fn external_job(operation: uuid::Uuid, input: &Value) -> Value {
	serde_json::json!({
		"operation_id": operation, "profile_id": input["profile_id"], "job": input["job"]
	})
}
