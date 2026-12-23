//! Reference operations borrow HTTP authority or own the same worker transaction.
use crate::Result;
use aidash_domain::capabilities::{operations::MountedFile, records::Record};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;
/// What the Runner and the Deployment allow a Reference upload and its
/// extraction. A Reference file itself has no size, page, text or count cap:
/// the Tenant's storage bounds it (#1168 decision 5).
pub struct Limits {
	pub admission: bool,
	pub staging_seconds: u64,
	pub runner_image: Option<String>,
}
#[async_trait]
pub trait ReferenceScope: Send {
	fn principal(&self) -> &str;
	fn identity(&self) -> Value;
	fn limits(&self) -> Result<Limits>;
	async fn load(&mut self, id: Uuid) -> Result<Record>;
	/// Every listed reference that exists, without excluding concurrent readers.
	async fn load_many(&mut self, ids: &[Uuid]) -> Result<Vec<Record>>;
	/// This subject's usable reference with this exact content, if any.
	async fn find_existing(&mut self, digest: &str) -> Result<Option<Record>>;
	async fn require(&mut self, id: Uuid, owner: &str, action: &str) -> Result<()>;
	async fn require_upload(&mut self) -> Result<()>;
	/// This subject's finished upload, assembled and verified.
	async fn uploaded(&mut self, upload: Uuid) -> Result<crate::ports::uploads::UploadedFile>;
	/// Records that a Reference took this upload without storing its bytes again.
	async fn claim_upload(&mut self, upload: Uuid, claim: &Value) -> Result<()>;
	/// Makes the upload's bytes a Reference original and records the claim in
	/// the same transaction. Returns the original's object id and digest.
	async fn adopt_upload(&mut self, upload: Uuid, claim: &Value) -> Result<(Uuid, String)>;
	async fn insert(
		&mut self,
		id: Uuid,
		state: &str,
		data: Value,
		expires: Option<DateTime<Utc>>,
	) -> Result<Record>;
	async fn update(&mut self, record: &mut Record) -> Result<()>;
	async fn put(&mut self, kind: &str, bytes: &[u8]) -> Result<(Uuid, String)>;
	async fn read(&mut self, file: &MountedFile) -> Result<Vec<u8>>;
	async fn read_chunk(&mut self, file: &MountedFile, offset: u64) -> Result<Vec<u8>>;
	/// Start writing one stored object of `kind` and exactly `size` bytes, in
	/// parts; `write_original` and `finish_original` then write and seal it.
	async fn begin_object(&mut self, kind: &str, size: u64) -> Result<()>;
	async fn begin_original(&mut self, size: u64) -> Result<()> {
		self.begin_object("reference_original", size).await
	}
	async fn write_original(&mut self, bytes: &[u8]) -> Result<()>;
	async fn finish_original(&mut self, digest: &str) -> Result<(Uuid, String)>;
	async fn finish(self: Box<Self>, result: Result<()>) -> Result<()>;
}
/// Private, bounded-memory staging between Runner download and publication.
pub trait StagedText:
	Sync + crate::capabilities::extraction::OutputSink + crate::capabilities::extraction::OriginalSource
{
}
impl<
	T: Sync
		+ crate::capabilities::extraction::OutputSink
		+ crate::capabilities::extraction::OriginalSource,
> StagedText for T
{
}

#[async_trait]
pub trait ReferenceRepository: Send + Sync {
	fn stage_text(&self) -> Result<Box<dyn StagedText>>;
	async fn verified_health(&self, outside: &mut crate::OutsideTx) -> Result<Value>;
	async fn snapshot(&self, id: Uuid) -> Result<Record>;
	async fn read_for_drive(
		&self,
		outside: &mut crate::OutsideTx,
		snapshot: &Record,
		id: Uuid,
	) -> Result<(Limits, Record)>;
	async fn read_checked_chunk(
		&self,
		outside: &mut crate::OutsideTx,
		expected: &Record,
		file: &MountedFile,
		offset: u64,
	) -> Result<Vec<u8>>;
	async fn update_checked(
		&self,
		outside: &mut crate::OutsideTx,
		expected: &Record,
		record: &mut Record,
		output: Option<(Box<dyn StagedText>, u64, String)>,
	) -> Result<()>;
	async fn active(&self, after: Uuid) -> Result<Vec<Uuid>>;
	async fn receipts(&self, after: Uuid) -> Result<Vec<(Uuid, Value)>>;
	async fn acknowledge(&self, id: Uuid) -> Result<()>;
	async fn request(
		&self,
		outside: &mut crate::OutsideTx,
		method: &str,
		path: &str,
		body: Option<Value>,
	) -> Result<Value>;
}
