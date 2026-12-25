use super::*;
use crate::ports::capabilities::references::Limits;
use aidash_domain::ForbiddenReason;
use async_trait::async_trait;
use serde_json::json;
use std::sync::Mutex;

struct Receipts {
	rows: Vec<(Uuid, Value)>,
	acknowledged: Mutex<Vec<Uuid>>,
}
#[async_trait]
impl ReferenceRepository for Receipts {
	fn stage_text(&self) -> Result<Box<dyn StagedText>> {
		unreachable!()
	}
	async fn verified_health(&self, _outside: &mut crate::OutsideTx) -> Result<Value> {
		unreachable!()
	}
	async fn snapshot(&self, _outside: &mut crate::OutsideTx, _: Uuid) -> Result<Record> {
		unreachable!("no active reference work")
	}
	async fn read_for_drive(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &Record,
		_: Uuid,
	) -> Result<(Limits, Record)> {
		unreachable!("no active reference work")
	}
	async fn read_checked_chunk(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &Record,
		_: &FileEntry,
		_: u64,
	) -> Result<Vec<u8>> {
		unreachable!("no active reference work")
	}
	async fn update_checked(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &Record,
		_: &mut Record,
		_: Option<(Box<dyn StagedText>, u64, String)>,
	) -> Result<()> {
		unreachable!("no active reference work")
	}
	async fn active(&self, _outside: &mut crate::OutsideTx, _: Uuid) -> Result<Vec<Uuid>> {
		Ok(vec![])
	}
	async fn receipts(
		&self,
		_outside: &mut crate::OutsideTx,
		_: Uuid,
	) -> Result<Vec<(Uuid, Value)>> {
		Ok(self.rows.clone())
	}
	async fn acknowledge(&self, _outside: &mut crate::OutsideTx, id: Uuid) -> Result<()> {
		self.acknowledged.lock().unwrap().push(id);
		Ok(())
	}
	async fn request(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
		_: &str,
		_: Option<Value>,
	) -> Result<Value> {
		Ok(json!({"acknowledged":true}))
	}
}

async fn sweep_once(repository: &dyn ReferenceRepository) -> Result<()> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| sweep(outside, repository, &mut Cursor::default()).await,
	))
	.await
}

/// #728: this row stopped the process, and again after each restart.
#[tokio::test]
async fn a_receipt_that_cannot_be_read_does_not_hold_back_the_rest_of_the_batch() {
	// Arrange
	let (unreadable, readable) = (Uuid::from_u128(1), Uuid::from_u128(2));
	let repository = Receipts {
		rows: vec![
			(unreadable, json!({"operation_id": "not a uuid"})),
			(
				readable,
				json!({"operation_id": Uuid::from_u128(3), "result_digest": "a".repeat(64)}),
			),
		],
		acknowledged: Mutex::default(),
	};
	// Act
	sweep_once(&repository).await.unwrap();
	// Assert
	assert_eq!(*repository.acknowledged.lock().unwrap(), [readable]);
}

/// A Runner whose first acknowledgement of a stopped Document job harvests
/// output it had not collected, which changes the job's result digest. With
/// `lose_reply`, the acknowledgement that succeeds loses its reply once.
struct Harvesting {
	operation: Uuid,
	digest: Mutex<&'static str>,
	acked: Mutex<bool>,
	lose_reply: Mutex<bool>,
	calls: Mutex<Vec<(String, String, Option<Value>)>>,
	acknowledged: Mutex<Vec<Uuid>>,
}
impl Harvesting {
	fn new(lose_reply: bool) -> Self {
		Self {
			operation: Uuid::from_u128(3),
			digest: Mutex::new("a"),
			acked: Mutex::new(false),
			lose_reply: Mutex::new(lose_reply),
			calls: Mutex::default(),
			acknowledged: Mutex::default(),
		}
	}
	fn path(&self) -> String {
		format!("/v2/document-jobs/{}", self.operation)
	}
	fn ack(&self, digest: &str) -> (String, String, Option<Value>) {
		(
			"POST".into(),
			format!("{}/ack", self.path()),
			Some(json!({"result_digest": digest.repeat(64)})),
		)
	}
	fn get(&self) -> (String, String, Option<Value>) {
		("GET".into(), self.path(), None)
	}
}
#[async_trait]
impl ReferenceRepository for Harvesting {
	fn stage_text(&self) -> Result<Box<dyn StagedText>> {
		unreachable!()
	}
	async fn verified_health(&self, _outside: &mut crate::OutsideTx) -> Result<Value> {
		unreachable!()
	}
	async fn snapshot(&self, _outside: &mut crate::OutsideTx, _: Uuid) -> Result<Record> {
		unreachable!("no active reference work")
	}
	async fn read_for_drive(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &Record,
		_: Uuid,
	) -> Result<(Limits, Record)> {
		unreachable!("no active reference work")
	}
	async fn read_checked_chunk(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &Record,
		_: &FileEntry,
		_: u64,
	) -> Result<Vec<u8>> {
		unreachable!("no active reference work")
	}
	async fn update_checked(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &Record,
		_: &mut Record,
		_: Option<(Box<dyn StagedText>, u64, String)>,
	) -> Result<()> {
		unreachable!("no active reference work")
	}
	async fn active(&self, _outside: &mut crate::OutsideTx, _: Uuid) -> Result<Vec<Uuid>> {
		Ok(vec![])
	}
	async fn receipts(
		&self,
		_outside: &mut crate::OutsideTx,
		_: Uuid,
	) -> Result<Vec<(Uuid, Value)>> {
		// The settled Reference keeps the proof it persisted before the harvest.
		Ok(vec![(
			Uuid::from_u128(1),
			json!({"operation_id": self.operation, "document_job": {}, "result_digest": "a".repeat(64)}),
		)])
	}
	async fn acknowledge(&self, _outside: &mut crate::OutsideTx, id: Uuid) -> Result<()> {
		self.acknowledged.lock().unwrap().push(id);
		Ok(())
	}
	async fn request(
		&self,
		_outside: &mut crate::OutsideTx,
		method: &str,
		path: &str,
		body: Option<Value>,
	) -> Result<Value> {
		self.calls
			.lock()
			.unwrap()
			.push((method.into(), path.into(), body.clone()));
		let mut digest = self.digest.lock().unwrap();
		let mut acked = self.acked.lock().unwrap();
		if method == "GET" {
			// The Runner's receipt drops the proof once it is acknowledged.
			let mut receipt = json!({"profile": "document", "operation_id": self.operation,
				"status": "uncertain", "termination_confirmed": true, "writer_frozen": false,
				"acknowledged": *acked, "error": null});
			if !*acked {
				receipt["result_digest"] = json!(digest.repeat(64));
			}
			return Ok(receipt);
		}
		if body != Some(json!({"result_digest": digest.repeat(64)})) {
			return Err(Error::Conflict("document receipt mismatch".into()));
		}
		if *digest == "a" {
			*digest = "b";
			return Err(Error::Conflict(
				"harvested output must be persisted before acknowledgement".into(),
			));
		}
		*acked = true;
		let mut lose_reply = self.lose_reply.lock().unwrap();
		if *lose_reply {
			*lose_reply = false;
			return Err(Error::Conflict("connection reset".into()));
		}
		Ok(json!({"acknowledged": true}))
	}
}

#[tokio::test]
async fn a_receipt_changed_by_harvest_at_acknowledgement_is_refreshed_and_acknowledged() {
	// Arrange
	let repository = Harvesting::new(false);
	// Act
	sweep_once(&repository).await.unwrap();
	// Assert
	assert_eq!(
		*repository.calls.lock().unwrap(),
		[repository.ack("a"), repository.get(), repository.ack("b")]
	);
	assert_eq!(
		*repository.acknowledged.lock().unwrap(),
		[Uuid::from_u128(1)]
	);
}

#[tokio::test]
async fn a_lost_reply_to_the_refreshed_acknowledgement_clears_at_the_next_sweep() {
	// Arrange
	let repository = Harvesting::new(true);
	sweep_once(&repository).await.unwrap();
	assert!(repository.acknowledged.lock().unwrap().is_empty());
	repository.calls.lock().unwrap().clear();
	// Act: the process restarted, and the Reference still holds the old proof.
	sweep_once(&repository).await.unwrap();
	// Assert: the same operation's acknowledged receipt clears it, with no
	// further harvest or acknowledgement.
	assert_eq!(
		*repository.calls.lock().unwrap(),
		[repository.ack("a"), repository.get()]
	);
	assert_eq!(*repository.digest.lock().unwrap(), "b");
	assert_eq!(
		*repository.acknowledged.lock().unwrap(),
		[Uuid::from_u128(1)]
	);
}

/// A scope for one Reference whose uploader is "alice". `principal` is the
/// caller and `granted` the actions the Tenant's policy gives that caller on it.
struct One {
	principal: &'static str,
	granted: &'static [&'static str],
	record: Record,
	updated: Option<Record>,
	/// The finished upload `uploaded` answers with, and its first bytes. The
	/// rest of it is spaces.
	upload: Option<crate::ports::uploads::UploadedFile>,
	start: Vec<u8>,
	/// The size of every read of the upload's bytes.
	reads: Vec<u64>,
	/// The subject's Reference with the same content, if any.
	existing: Option<Record>,
	/// Claims recorded on the upload, and whether its bytes were adopted.
	claims: Vec<(Value, bool)>,
}
impl One {
	fn new(principal: &'static str, granted: &'static [&'static str]) -> Self {
		Self {
			principal,
			granted,
			record: Record {
				id: Uuid::from_u128(7),
				tenant: "acme".into(),
				owner: "alice".into(),
				area_id: None,
				kind: "reference".into(),
				state: "ready".into(),
				revision: 3,
				data: json!({}),
				expires_at: None,
			},
			updated: None,
			upload: None,
			start: Vec::new(),
			reads: Vec::new(),
			existing: None,
			claims: Vec::new(),
		}
	}
	fn uploading(start: &[u8], media_type: &str) -> Self {
		let mut scope = Self::new("alice", &["reference.read"]);
		scope.upload = Some(crate::ports::uploads::UploadedFile {
			id: Uuid::from_u128(9),
			filename: "plan.pdf".into(),
			media_type: media_type.into(),
			size: 182 * 1024 * 1024,
			digest: "d".repeat(64),
			claim: None,
		});
		scope.start = start.to_vec();
		scope
	}
	/// Take the upload as the endpoint does: look at its bytes between two
	/// transactions, if they are needed.
	async fn take(&mut self, input: FromUpload) -> Result<Added> {
		let examined = match to_examine(self, input.upload_id).await? {
			Some(file) => Some(examine(self, &file).await?),
			None => None,
		};
		from_upload(self, input, examined).await
	}
}
#[async_trait]
impl ReferenceScope for One {
	fn principal(&self) -> &str {
		self.principal
	}
	fn identity(&self) -> Value {
		json!({"subject": self.principal})
	}
	fn limits(&self) -> Result<crate::ports::capabilities::references::Limits> {
		Ok(crate::ports::capabilities::references::Limits {
			admission: true,
			staging_seconds: 0,
			runner_image: None,
		})
	}
	async fn load(&mut self, _: Uuid) -> Result<Record> {
		Ok(self.record.clone())
	}
	async fn load_many(&mut self, _: &[Uuid]) -> Result<Vec<Record>> {
		Ok(vec![self.record.clone()])
	}
	async fn find_existing(&mut self, _: &str) -> Result<Option<Record>> {
		Ok(self.existing.clone())
	}
	async fn require(&mut self, _: Uuid, owner: &str, action: &str) -> Result<()> {
		assert_eq!(owner, "alice", "the policy sees who uploaded the file");
		if self.granted.contains(&action) {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		}
	}
	async fn require_upload(&mut self) -> Result<()> {
		Ok(())
	}
	async fn uploaded(&mut self, upload: Uuid) -> Result<crate::ports::uploads::UploadedFile> {
		self.upload
			.clone()
			.filter(|file| file.id == upload)
			.ok_or_else(|| Error::NotFound("upload unavailable".into()))
	}
	async fn claim_upload(&mut self, _: Uuid, claim: &Value) -> Result<()> {
		self.claims.push((claim.clone(), false));
		Ok(())
	}
	async fn adopt_upload(&mut self, _: Uuid, claim: &Value) -> Result<(Uuid, String)> {
		self.claims.push((claim.clone(), true));
		Ok((Uuid::from_u128(11), "d".repeat(64)))
	}
	async fn insert(
		&mut self,
		id: Uuid,
		state: &str,
		data: Value,
		expires_at: Option<chrono::DateTime<Utc>>,
	) -> Result<Record> {
		Ok(Record {
			id,
			tenant: "acme".into(),
			owner: self.principal.into(),
			area_id: None,
			kind: "reference".into(),
			state: state.into(),
			revision: 1,
			data,
			expires_at,
		})
	}
	async fn update(&mut self, record: &mut Record) -> Result<()> {
		self.updated = Some(record.clone());
		Ok(())
	}
	async fn finish(self: Box<Self>, _: Result<()>) -> Result<()> {
		unreachable!()
	}
}

#[async_trait]
impl UploadBytes for One {
	async fn read(&mut self, offset: u64, limit: u64) -> Result<Vec<u8>> {
		let size = self.upload.as_ref().unwrap().size;
		let mut part = vec![b' '; size.saturating_sub(offset).min(limit) as usize];
		if offset == 0 {
			part[..self.start.len()].copy_from_slice(&self.start);
		}
		self.reads.push(part.len() as u64);
		Ok(part)
	}
}

/// #826: the uploader may be gone, so the Tenant's policy decides who revokes.
#[tokio::test]
async fn a_subject_granted_reference_delete_revokes_a_file_it_did_not_upload() {
	// Arrange
	let mut scope = One::new("bob", &["reference.delete"]);
	// Act
	revoke(&mut scope, Uuid::from_u128(7), 3).await.unwrap();
	// Assert
	let updated = scope.updated.unwrap();
	assert_eq!(updated.state, "revoked");
	assert!(updated.expires_at.is_some());
}

#[tokio::test]
async fn a_subject_without_reference_delete_gets_not_found_for_a_file_it_did_not_upload() {
	// Arrange
	let mut scope = One::new("bob", &["reference.read"]);
	// Act
	let refused = revoke(&mut scope, Uuid::from_u128(7), 3).await;
	// Assert
	assert!(matches!(refused, Err(Error::NotFound(_))), "{refused:?}");
	assert!(scope.updated.is_none());
}

#[tokio::test]
async fn a_subject_granted_only_reference_delete_cannot_read_the_file() {
	// Arrange
	let mut scope = One::new("bob", &["reference.delete", "reference.read"]);
	// Act
	let read = inspect(&mut scope, Uuid::from_u128(7)).await;
	// Assert: even a read grant stops at the uploader.
	assert!(matches!(read, Err(Error::NotFound(_))), "{read:?}");
}

#[tokio::test]
async fn revoking_with_a_stale_revision_conflicts() {
	let mut scope = One::new("bob", &["reference.delete"]);
	let stale = revoke(&mut scope, Uuid::from_u128(7), 2).await;
	assert!(matches!(stale, Err(Error::Conflict(_))), "{stale:?}");
}

#[tokio::test]
async fn a_revoked_file_cannot_be_revoked_again() {
	let mut scope = One::new("bob", &["reference.delete"]);
	scope.record.state = "revoked".into();
	let again = revoke(&mut scope, Uuid::from_u128(7), 3).await;
	assert!(matches!(again, Err(Error::NotFound(_))), "{again:?}");
}

#[tokio::test]
async fn the_revocation_view_needs_reference_delete_and_names_the_revision() {
	let mut allowed = One::new("bob", &["reference.delete"]);
	let record = revocation(&mut allowed, Uuid::from_u128(7)).await.unwrap();
	assert_eq!((record.revision, record.state.as_str()), (3, "ready"));
	let mut refused = One::new("bob", &["reference.read"]);
	let refused = revocation(&mut refused, Uuid::from_u128(7)).await;
	assert!(matches!(refused, Err(Error::NotFound(_))), "{refused:?}");
}

fn from(path: Option<&str>) -> FromUpload {
	FromUpload {
		upload_id: Uuid::from_u128(9),
		path: path.map(str::to_owned),
	}
}

/// ADR 0168: a 182 MB book becomes a Reference file without a cap on its size,
/// and its type is judged by its first bytes, not by reading it whole.
#[tokio::test]
async fn a_finished_upload_becomes_a_reference_whose_bytes_are_adopted_once() {
	// Arrange
	let mut scope = One::uploading(b"%PDF-1.7 ...", "application/octet-stream");
	// Act
	let added = scope.take(from(Some("books/plan.pdf"))).await.unwrap();
	// Assert
	assert!(!added.reused);
	assert_eq!(added.reference.state, "extracting");
	assert_eq!(added.reference.media_type, "application/pdf");
	assert_eq!(added.reference.size, 182 * 1024 * 1024);
	assert_eq!(added.attachment.path, "books/plan.pdf");
	assert_eq!(added.attachment.reference_id, added.reference.reference_id);
	assert_eq!(
		scope.claims,
		[(
			json!({"reference_id": added.reference.reference_id, "reused": false}),
			true
		)]
	);
	let original = &scope.updated.as_ref().unwrap().data["original"];
	assert_eq!(original["file_id"], json!(Uuid::from_u128(11)));
	assert_eq!(scope.reads, [SNIFF_BYTES as u64]);
}

#[tokio::test]
async fn a_text_upload_is_ready_at_once_and_defaults_its_path_to_the_file_name() {
	let mut scope = One::uploading("# 計画\n".as_bytes(), "text/plain");
	let added = scope.take(from(None)).await.unwrap();
	assert_eq!(added.reference.state, "ready");
	assert_eq!(added.reference.extraction_state.as_deref(), Some("ready"));
	assert_eq!(added.attachment.path, "plan.pdf");
	assert_eq!(scope.reads.iter().sum::<u64>(), 182 * 1024 * 1024);
	assert!(scope.reads.iter().all(|read| *read <= EXAMINED_PART));
}

#[tokio::test]
async fn an_upload_is_not_taken_for_bytes_that_were_not_examined() {
	let mut scope = One::uploading(b"%PDF-1.7", "application/pdf");
	let refused = from_upload(&mut scope, from(None), None).await;
	assert!(matches!(refused, Err(Error::Conflict(code)) if code == "UPLOAD_CHANGED"));

	let file = to_examine(&mut scope, Uuid::from_u128(9))
		.await
		.unwrap()
		.unwrap();
	let examined = examine(&mut scope, &file).await.unwrap();
	scope.upload.as_mut().unwrap().digest = "e".repeat(64);
	let refused = from_upload(&mut scope, from(None), Some(examined)).await;
	assert!(matches!(refused, Err(Error::Conflict(code)) if code == "UPLOAD_CHANGED"));
	assert!(scope.claims.is_empty());
}

#[tokio::test]
async fn the_same_content_returns_the_existing_reference_without_storing_it_again() {
	let mut scope = One::uploading(b"%PDF-1.7", "application/pdf");
	let mut existing = scope.record.clone();
	existing.id = Uuid::from_u128(21);
	existing.data = json!({"input": {"idempotency_key": Uuid::nil(), "name": "old.pdf",
		"media_type": "application/pdf", "size": 1, "digest": "d".repeat(64)},
		"uploaded_bytes": 1});
	scope.existing = Some(existing);
	let added = scope.take(from(Some("plan.pdf"))).await.unwrap();
	assert!(added.reused);
	assert_eq!(added.reference.reference_id, Uuid::from_u128(21));
	assert_eq!(
		scope.claims,
		[(
			json!({"reference_id": Uuid::from_u128(21), "reused": true}),
			false
		)]
	);
	assert!(scope.reads.is_empty(), "known content is not read again");
}

#[tokio::test]
async fn taking_a_claimed_upload_again_answers_with_its_reference() {
	let mut scope = One::uploading(b"%PDF-1.7", "application/pdf");
	scope.record.data = json!({"input": {"idempotency_key": Uuid::nil(), "name": "plan.pdf",
		"media_type": "application/pdf", "size": 1, "digest": "d".repeat(64)},
		"uploaded_bytes": 1});
	scope.upload.as_mut().unwrap().claim =
		Some(json!({"reference_id": scope.record.id, "reused": false}));
	let added = scope.take(from(None)).await.unwrap();
	assert_eq!(added.reference.reference_id, scope.record.id);
	assert!(scope.claims.is_empty(), "a replay records nothing new");

	scope.upload.as_mut().unwrap().claim = Some(json!({"attachment_id": Uuid::nil()}));
	let other = scope.take(from(None)).await;
	assert!(matches!(other, Err(Error::Conflict(code)) if code == "UPLOAD_CLAIMED"));
}

#[tokio::test]
async fn a_path_a_source_would_refuse_is_refused_before_the_upload_is_taken() {
	let mut scope = One::uploading(b"notes", "text/plain");
	let refused = scope.take(from(Some("plan/api.md.extracted.txt"))).await;
	assert!(matches!(refused, Err(Error::Invalid(code)) if code == "INVALID_PATH"));
	assert!(scope.claims.is_empty());
}
