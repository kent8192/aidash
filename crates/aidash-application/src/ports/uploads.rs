//! A finished resumable upload (tus 1.0, ADR 0168) as its consumers see it.
use crate::Result;
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;

/// An upload whose bytes are assembled and verified against its digest.
#[derive(Clone, Debug)]
pub struct UploadedFile {
	pub id: Uuid,
	pub filename: String,
	pub media_type: String,
	pub size: u64,
	/// The verified SHA-256 of the assembled bytes.
	pub digest: String,
	/// What a consumer recorded when it took this upload, if one did. A
	/// consumer that finds its own record answers a replay with it.
	pub claim: Option<Value>,
}

/// Reads a finished upload's bytes with no transaction open (ADR 0234).
#[async_trait]
pub trait UploadBytes: Send {
	/// Up to `limit` bytes from `offset`; fewer only at the end of the file.
	async fn read(&mut self, offset: u64, limit: u64) -> Result<Vec<u8>>;
}
