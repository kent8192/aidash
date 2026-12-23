//! A Reference file's extraction step by step against a fake Runner (#1168).
use super::*;
use crate::ports::capabilities::{execution_pod::RunnerRefusal, references::Limits};
use aidash_domain::capabilities::extraction::Summary;
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::sync::{Arc, Mutex};

const TEXT: &[u8] = b"[Page 1]\nfirst\n\x0c[Page 2: skipped after 30 s]\n\n";
const ORIGINAL: &[u8] = b"%PDF-1.7 a two page book";
const OUTLINE: &[u8] = br#"[{"title":"Chapter 1","page":1},{"title":"Chapter 2","page":2}]"#;

#[derive(Clone, Copy, PartialEq)]
enum Runner {
	Completes,
	TruncatesSummary,
	DiskFull,
	/// Loses its record of this many extractions after accepting them.
	Loses(u32),
}

struct State {
	record: Record,
	runner: Runner,
	instance: &'static str,
	/// The operation ID of each extraction sent, once per dispatch.
	sent: Vec<String>,
	dispatched: Option<Value>,
	commands: std::collections::BTreeMap<String, Value>,
	staged: Vec<u8>,
	object: Option<(String, u64, Vec<u8>)>,
}

#[derive(Clone)]
struct Shared(Arc<Mutex<State>>);

fn digest(bytes: &[u8]) -> String {
	use sha2::Digest as _;
	format!("{:x}", sha2::Sha256::digest(bytes))
}

fn shared(runner: Runner) -> Shared {
	let original = FileEntry {
		file_id: Uuid::from_u128(11),
		path: "book.pdf".into(),
		digest: digest(ORIGINAL),
		size: ORIGINAL.len() as u64,
		media_type: "application/pdf".into(),
		scope: FileScope::References,
		provenance: json!({}),
	};
	Shared(Arc::new(Mutex::new(State {
		record: Record {
			id: Uuid::from_u128(7),
			tenant: "acme".into(),
			owner: "alice".into(),
			area_id: None,
			kind: "reference".into(),
			state: "extracting".into(),
			revision: 1,
			data: json!({"input":{"idempotency_key":Uuid::from_u128(1),"name":"book.pdf",
				"media_type":"application/pdf","size":ORIGINAL.len(),"digest":digest(ORIGINAL)},
				"original":original,"operation_id":Uuid::from_u128(9),"uploaded_bytes":ORIGINAL.len()}),
			expires_at: None,
		},
		runner,
		instance: "one",
		sent: Vec::new(),
		dispatched: None,
		commands: Default::default(),
		staged: Vec::new(),
		object: None,
	})))
}

#[async_trait]
impl ReferenceRepository for Shared {
	async fn snapshot(&self, _: Uuid) -> Result<Record> {
		Ok(self.0.lock().unwrap().record.clone())
	}
	async fn begin(&self, _: &Record) -> Result<Box<dyn ReferenceScope + '_>> {
		Ok(Box::new(self.clone()))
	}
	async fn active(&self, _: Uuid) -> Result<Vec<Uuid>> {
		Ok(vec![])
	}
	async fn receipts(&self, _: Uuid) -> Result<Vec<(Uuid, Value)>> {
		let state = self.0.lock().unwrap();
		Ok(vec![(state.record.id, state.record.data.clone())])
	}
	async fn acknowledge(&self, id: Uuid) -> Result<()> {
		let mut state = self.0.lock().unwrap();
		assert_eq!(id, state.record.id);
		state.record.data["receipt_pending"] = json!(false);
		Ok(())
	}
	fn stage_text(&self) -> Result<Box<dyn StagedText>> {
		Ok(Box::new(extraction::Collected::default()))
	}
	async fn verified_health(&self) -> Result<Value> {
		let instance = self.0.lock().unwrap().instance;
		Ok(
			json!({"verified":true,"image":"runner@sha256:image","instance":instance,"maximum_seconds":600}),
		)
	}
	async fn request(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
		let mut state = self.0.lock().unwrap();
		match (method, path) {
			("GET", "/v2/document-jobs/limits") => {
				Ok(json!({"output_bytes":8388608,"disk_bytes":16777216}))
			}
			("POST", "/v2/document-jobs") => {
				if state.runner == Runner::DiskFull {
					return Err(Error::Runner(Box::new(RunnerRefusal {
						code: ExecutionPodErrorCode::RunnerDiskFull,
						message: "the Runner state volume /state would be 91.00% used (limit 90%)"
							.into(),
						call: None,
					})));
				}
				let body = body.unwrap();
				// The authorized transport charges the uploader's Tenant.
				assert_eq!(body["usage_tenant"], "acme");
				if body["operation"]["mode"] != "count" {
					state.dispatched = Some(body.clone());
					if body["chunk"]["offset"] == 0 {
						state
							.sent
							.push(body["operation_id"].as_str().unwrap().into());
					}
				}
				let data = STANDARD
					.decode(body["chunk"]["data"].as_str().unwrap())
					.unwrap();
				let end = body["chunk"]["offset"].as_u64().unwrap() + data.len() as u64;
				state.staged.extend(data);
				state.commands.insert(
					body["operation_id"].as_str().unwrap().to_owned(),
					body.clone(),
				);
				Ok(
					json!({"profile":"document","operation_id":body["operation_id"],"writer_frozen":false,"acknowledged":false,"termination_confirmed":false,"status":if end==ORIGINAL.len() as u64{"running"}else{"awaiting_files"}}),
				)
			}
			("POST", path) if path.ends_with("/cancel") && state.runner == Runner::DiskFull => {
				// Admission failed before the operation journal was written.
				assert!(state.commands.is_empty());
				Ok(json!({"status":"absent"}))
			}
			("POST", path) if path.ends_with("/ack") => {
				assert!(path.starts_with("/v2/document-jobs/"));
				assert_eq!(body, Some(json!({"result_digest":"proof"})));
				Ok(json!({"acknowledged":true}))
			}
			("GET", path) if path.contains("/files/") => {
				let (path, offset) = path.rsplit_once("?offset=").unwrap();
				let bytes = if path.ends_with("outline.json") {
					OUTLINE
				} else {
					TEXT
				};
				let offset: usize = offset.parse().unwrap();
				let end = (offset + 5).min(bytes.len());
				Ok(
					json!({"offset":offset,"size":bytes.len(),"digest":digest(bytes),"data":STANDARD.encode(&bytes[offset..end])}),
				)
			}
			("GET", path)
				if state
					.commands
					.get(path.rsplit('/').next().unwrap())
					.is_some_and(|body| body["operation"]["mode"] == "count") =>
			{
				Ok(
					json!({"profile":"document","operation_id":path.rsplit('/').next(),"writer_frozen":false,"acknowledged":false,"result_digest":"proof","status":"completed","termination_confirmed":true,
					"stdout":STANDARD.encode(r#"{"state":"counted","units":2}"#),"truncated":false,"files":[]}),
				)
			}
			("GET", _) if matches!(state.runner, Runner::Loses(times) if state.sent.len() <= times as usize) => {
				Ok(json!({"status":"absent"}))
			}
			("GET", _) => {
				let summary = Summary {
					state: "ready".into(),
					output: Some("extracted.txt".into()),
					bytes: TEXT.len() as u64,
					page_count: Some(2),
					pages_without_text: vec![],
					skipped_pages: vec![2],
					outline: Some("outline.json".into()),
				};
				Ok(
					json!({"profile":"document","operation_id":path.rsplit('/').next(),"writer_frozen":false,"acknowledged":false,"result_digest":"proof","status":"completed","termination_confirmed":true,
					"stdout":STANDARD.encode(serde_json::to_vec(&summary).unwrap()),
					"truncated":state.runner == Runner::TruncatesSummary,
					"files":[{"path":"extracted.txt","size":TEXT.len(),"object_id":digest(TEXT),"digest":digest(TEXT)},
						{"path":"outline.json","size":OUTLINE.len(),"object_id":digest(OUTLINE),"digest":digest(OUTLINE)}]}),
				)
			}
			other => unreachable!("{other:?}"),
		}
	}
}

#[async_trait]
impl ReferenceScope for Shared {
	fn principal(&self) -> &str {
		"alice"
	}
	fn identity(&self) -> Value {
		json!({"tenant":"acme","subject":"alice"})
	}
	fn limits(&self) -> Result<Limits> {
		Ok(Limits {
			admission: true,
			staging_seconds: 86400,
			runner_image: Some("runner@sha256:image".into()),
		})
	}
	async fn load(&mut self, _: Uuid) -> Result<Record> {
		Ok(self.0.lock().unwrap().record.clone())
	}
	async fn load_many(&mut self, _: &[Uuid]) -> Result<Vec<Record>> {
		Ok(vec![self.0.lock().unwrap().record.clone()])
	}
	async fn find_existing(&mut self, _: &str) -> Result<Option<Record>> {
		unreachable!()
	}
	async fn require(&mut self, _: Uuid, _: &str, _: &str) -> Result<()> {
		Ok(())
	}
	async fn require_upload(&mut self) -> Result<()> {
		unreachable!()
	}
	async fn uploaded(&mut self, _: Uuid) -> Result<crate::ports::uploads::UploadedFile> {
		unreachable!()
	}
	async fn claim_upload(&mut self, _: Uuid, _: &Value) -> Result<()> {
		unreachable!()
	}
	async fn adopt_upload(&mut self, _: Uuid, _: &Value) -> Result<(Uuid, String)> {
		unreachable!()
	}
	async fn insert(
		&mut self,
		_: Uuid,
		_: &str,
		_: Value,
		_: Option<chrono::DateTime<Utc>>,
	) -> Result<Record> {
		unreachable!()
	}
	async fn update(&mut self, record: &mut Record) -> Result<()> {
		record.revision += 1;
		self.0.lock().unwrap().record = record.clone();
		Ok(())
	}
	async fn put(&mut self, _: &str, _: &[u8]) -> Result<(Uuid, String)> {
		unreachable!("the text is written in parts")
	}
	async fn read(&mut self, _: &FileEntry) -> Result<Vec<u8>> {
		unreachable!("the original is read in parts")
	}
	async fn read_chunk(&mut self, _: &FileEntry, offset: u64) -> Result<Vec<u8>> {
		let offset = offset as usize;
		Ok(ORIGINAL[offset..(offset + 8).min(ORIGINAL.len())].to_vec())
	}
	async fn begin_object(&mut self, kind: &str, size: u64) -> Result<()> {
		self.0.lock().unwrap().object = Some((kind.into(), size, Vec::new()));
		Ok(())
	}
	async fn write_original(&mut self, bytes: &[u8]) -> Result<()> {
		let mut state = self.0.lock().unwrap();
		state.object.as_mut().unwrap().2.extend_from_slice(bytes);
		Ok(())
	}
	async fn finish_original(&mut self, expected: &str) -> Result<(Uuid, String)> {
		let state = self.0.lock().unwrap();
		let (_, size, bytes) = state.object.as_ref().unwrap();
		assert_eq!(*size, bytes.len() as u64);
		assert_eq!(digest(bytes), expected);
		Ok((Uuid::from_u128(12), expected.to_owned()))
	}
	async fn finish(self: Box<Self>, result: Result<()>) -> Result<()> {
		result
	}
}

async fn drive_until_ready(shared: &Shared) -> Record {
	for _ in 0..4 {
		drive(shared, Uuid::from_u128(7)).await.unwrap();
		let record = shared.0.lock().unwrap().record.clone();
		if record.state == "ready" {
			return record;
		}
	}
	panic!("extraction did not settle");
}

#[tokio::test]
async fn a_book_is_dispatched_with_its_output_staged_in_parts_and_its_text_stored_in_parts() {
	// Arrange
	let shared = shared(Runner::Completes);

	// Act
	let record = drive_until_ready(&shared).await;

	// Assert: the pages were counted first; the dispatch gets 30 s for each.
	let state = shared.0.lock().unwrap();
	let dispatched = state.dispatched.clone().unwrap();
	assert_eq!(
		dispatched["operation"],
		json!({"kind":"extract","mode":150})
	);
	assert_eq!(dispatched["seconds"], 180);
	assert_eq!(record.data["result_digest"], "proof");
	assert_eq!(state.staged, [ORIGINAL, ORIGINAL].concat());
	let (kind, size, bytes) = state.object.clone().unwrap();
	assert_eq!(
		(kind.as_str(), size, bytes.as_slice()),
		("reference_extraction", TEXT.len() as u64, TEXT)
	);
	assert_eq!(record.data["extraction_state"], "ready");
	assert_eq!(record.data["extraction"]["size"], TEXT.len());
	assert_eq!(record.data["skipped_pages"], json!([2]));
	assert_eq!(record.data["page_count"], 2);
	assert_eq!(
		record.data["bookmarks"],
		json!([{"title":"Chapter 1","page":1},{"title":"Chapter 2","page":2}])
	);
	assert_eq!(record.data["receipt_pending"], true);
}

#[tokio::test]
async fn a_truncated_summary_settles_as_a_failed_extraction() {
	let shared = shared(Runner::TruncatesSummary);
	let record = drive_until_ready(&shared).await;
	assert_eq!(record.data["extraction_state"], "extraction_failed");
	assert!(record.data["extraction"].is_null());
}

#[tokio::test]
async fn a_runner_without_disk_room_names_the_volume_and_retries() {
	let shared = shared(Runner::DiskFull);
	drive(&shared, Uuid::from_u128(7)).await.unwrap();
	let record = shared.0.lock().unwrap().record.clone();
	assert_eq!(record.state, "extracting");
	assert_eq!(record.data["extraction_state"], "runner_disk_full");
	assert!(
		record.data["extraction_reason"]
			.as_str()
			.unwrap()
			.contains("/state would be 91.00% used")
	);
}

/// Drive until the extraction leaves `extracting`, keeping what each step shows.
async fn shown_until_settled(shared: &Shared) -> (Record, Vec<Option<u32>>) {
	let mut shown = Vec::new();
	for _ in 0..12 {
		drive(shared, Uuid::from_u128(7)).await.unwrap();
		let record = shared.0.lock().unwrap().record.clone();
		let attempt = lifecycle::view(&record).unwrap().extraction_attempt;
		if record.state != "extracting" {
			assert_eq!(attempt, None);
			return (record, shown);
		}
		if shown.last() != Some(&attempt) {
			shown.push(attempt);
		}
	}
	panic!("extraction did not settle");
}

#[tokio::test]
async fn an_extraction_the_runner_lost_is_sent_again_and_shows_its_attempt() {
	let shared = shared(Runner::Loses(2));
	let (record, shown) = shown_until_settled(&shared).await;
	assert_eq!(record.state, "ready");
	assert_eq!(record.data["extraction_state"], "ready");
	assert_eq!(shown, [None, Some(2), Some(3)]);
	let sent = shared.0.lock().unwrap().sent.clone();
	let distinct: std::collections::BTreeSet<_> = sent.iter().collect();
	assert_eq!((sent.len(), distinct.len()), (3, 3), "{sent:?}");
}

#[tokio::test]
async fn an_extraction_lost_three_times_fails_with_the_loss() {
	let shared = shared(Runner::Loses(3));
	let (record, shown) = shown_until_settled(&shared).await;
	assert_eq!(record.state, "failed");
	assert_eq!(record.data["extraction_state"], "runtime_lost");
	assert_eq!(shown, [None, Some(2), Some(3)]);
	assert_eq!(shared.0.lock().unwrap().sent.len(), 3);
	assert!(record.data["original"].is_object());
}

#[tokio::test]
async fn an_extraction_of_a_replaced_runner_is_sent_again() {
	let shared = shared(Runner::Completes);
	for _ in 0..2 {
		drive(&shared, Uuid::from_u128(7)).await.unwrap();
	}
	shared.0.lock().unwrap().instance = "two";
	let (record, shown) = shown_until_settled(&shared).await;
	assert_eq!(record.data["extraction_state"], "ready");
	assert_eq!(shown, [Some(2)]);
	assert_eq!(record.data["instance"], "two");
	assert_eq!(shared.0.lock().unwrap().sent.len(), 2);
}

#[tokio::test]
async fn committed_reference_receipt_releases_only_the_proven_result() {
	let shared = shared(Runner::Completes);
	let record = drive_until_ready(&shared).await;
	assert_eq!(record.data["receipt_pending"], true);
	sweep(&shared, &mut Cursor::default()).await.unwrap();
	assert_eq!(
		shared.0.lock().unwrap().record.data["receipt_pending"],
		false
	);
}

#[async_trait]
impl extraction::OriginalSource for extraction::Collected {
	async fn read_part(&mut self, offset: u64) -> Result<Vec<u8>> {
		let start = offset as usize;
		Ok(self.bytes[start..(start + 8).min(self.bytes.len())].to_vec())
	}
}
