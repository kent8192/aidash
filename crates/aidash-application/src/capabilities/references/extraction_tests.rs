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
	/// Rejects the final staging/start chunk with `runner_disk_full`, simulating ENOSPC at begin_work.
	DiskFullOnFinalChunk,
	/// Reports `running` with `disk_wait_reason` on GET, simulating a poll-only client observing BeginWork wait.
	BeginWorkDiskFullOnPoll,
	/// Reports `finishing` with `disk_wait_reason` on GET, simulating ENOSPC at settle_work.
	SettlingDiskFull,
	/// Refuses document endpoints with `pod_unavailable` (e.g., legacy cutover evidence).
	Unavailable,
	/// Loses its record of this many extractions after accepting them.
	Loses(u32),
	/// Accepted the extraction, but its reply never arrived.
	LosesReply,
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
	text: Option<Vec<u8>>,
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
		text: None,
	})))
}

#[async_trait]
impl ReferenceRepository for Shared {
	async fn snapshot(&self, _outside: &mut crate::OutsideTx, _: Uuid) -> Result<Record> {
		Ok(self.0.lock().unwrap().record.clone())
	}
	async fn read_for_drive(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &Record,
		id: Uuid,
	) -> Result<(Limits, Record)> {
		let mut scope = self.clone();
		let limits = scope.limits()?;
		let record = get(&mut scope, id, "reference.upload").await?;
		Ok((limits, record))
	}
	async fn read_checked_chunk(
		&self,
		_outside: &mut crate::OutsideTx,
		expected: &Record,
		file: &FileEntry,
		offset: u64,
	) -> Result<Vec<u8>> {
		let mut scope = self.clone();
		check_current(&mut scope, expected).await?;
		assert_eq!(file.size, ORIGINAL.len() as u64);
		let offset = offset as usize;
		Ok(ORIGINAL[offset..(offset + 8).min(ORIGINAL.len())].to_vec())
	}
	async fn update_checked(
		&self,
		outside: &mut crate::OutsideTx,
		expected: &Record,
		record: &mut Record,
		output: Option<(Box<dyn StagedText>, u64, String)>,
	) -> Result<()> {
		let mut scope = self.clone();
		check_current(&mut scope, expected).await?;
		let text = match output {
			Some((mut text, size, expected)) => {
				let mut bytes = Vec::new();
				while (bytes.len() as u64) < size {
					bytes.extend(text.read_part(outside, bytes.len() as u64).await?);
				}
				assert_eq!(digest(&bytes), expected);
				self.0.lock().unwrap().text = Some(bytes);
				Some(StoredText {
					file_id: Uuid::from_u128(12),
					size,
					digest: expected,
				})
			}
			None => None,
		};
		record_extraction(&mut scope, record, text).await
	}
	async fn active(&self, _outside: &mut crate::OutsideTx, _: Uuid) -> Result<Vec<Uuid>> {
		Ok(vec![])
	}
	async fn receipts(
		&self,
		_outside: &mut crate::OutsideTx,
		_: Uuid,
	) -> Result<Vec<(Uuid, Value)>> {
		let state = self.0.lock().unwrap();
		Ok(vec![(state.record.id, state.record.data.clone())])
	}
	async fn acknowledge(&self, _outside: &mut crate::OutsideTx, id: Uuid) -> Result<()> {
		let mut state = self.0.lock().unwrap();
		assert_eq!(id, state.record.id);
		state.record.data["receipt_pending"] = json!(false);
		Ok(())
	}
	fn stage_text(&self) -> Result<Box<dyn StagedText>> {
		Ok(Box::new(extraction::Collected::default()))
	}
	async fn verified_health(&self, _outside: &mut crate::OutsideTx) -> Result<Value> {
		let instance = self.0.lock().unwrap().instance;
		Ok(
			json!({"verified":true,"image":"runner@sha256:image","instance":instance,"maximum_seconds":600}),
		)
	}
	async fn request(
		&self,
		_outside: &mut crate::OutsideTx,
		method: &str,
		path: &str,
		body: Option<Value>,
	) -> Result<Value> {
		let mut state = self.0.lock().unwrap();
		if state.runner == Runner::Unavailable && path.starts_with("/v2/document-jobs/") {
			return Err(Error::Runner(Box::new(RunnerRefusal {
				code: ExecutionPodErrorCode::PodUnavailable,
				message: "legacy document record exists".into(),
				call: None,
			})));
		}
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
				if state.runner == Runner::DiskFullOnFinalChunk
					&& body["operation"]["mode"] != "count"
					&& end == ORIGINAL.len() as u64
				{
					return Err(Error::Runner(Box::new(RunnerRefusal {
						code: ExecutionPodErrorCode::RunnerDiskFull,
						message: "the Runner state volume /state has no space left to start work"
							.into(),
						call: None,
					})));
				}
				if state.runner == Runner::LosesReply && body["operation"]["mode"] != "count" {
					state.runner = Runner::Completes;
					return Err(Error::upstream(
						crate::upstream::Service::Runner,
						"call Runner",
						"no reply",
					));
				}
				Ok(
					json!({"profile":"document","operation_id":body["operation_id"],"writer_frozen":false,"acknowledged":false,"termination_confirmed":false,"status":if end==ORIGINAL.len() as u64{"running"}else{"awaiting_files"}}),
				)
			}
			("POST", path) if path.ends_with("/cancel") && state.runner == Runner::DiskFull => {
				// Admission failed before the operation journal was written.
				assert!(state.commands.is_empty());
				Ok(json!({"status":"absent"}))
			}
			("POST", path)
				if path.ends_with("/ack") && matches!(state.runner, Runner::Loses(_)) =>
			{
				Err(Error::Runner(Box::new(RunnerRefusal {
					code: ExecutionPodErrorCode::OperationNotFound,
					message: "the isolated operation is unknown".into(),
					call: None,
				})))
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
			("GET", path) if state.runner == Runner::BeginWorkDiskFullOnPoll => Ok(json!({
				"profile": "document",
				"operation_id": path.rsplit('/').next(),
				"writer_frozen": false,
				"acknowledged": false,
				"status": "running",
				"termination_confirmed": false,
				"disk_wait_reason": "the Runner state volume /state has no space left to start work"
			})),
			("GET", path) if state.runner == Runner::SettlingDiskFull => Ok(json!({
				"profile": "document",
				"operation_id": path.rsplit('/').next(),
				"writer_frozen": false,
				"acknowledged": false,
				"status": "finishing",
				"termination_confirmed": false,
				"disk_wait_reason": "the Runner state volume /state has no space left to settle"
			})),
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
	async fn finish(self: Box<Self>, result: Result<()>) -> Result<()> {
		result
	}
}

async fn drive_until_ready(shared: &Shared) -> Record {
	for _ in 0..4 {
		crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| drive(outside, shared, Uuid::from_u128(7)).await,
		))
		.await
		.unwrap();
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
	assert_eq!(state.text.as_deref(), Some(TEXT));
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
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| drive(outside, &shared, Uuid::from_u128(7)).await,
	))
	.await
	.unwrap();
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

/// One pass of the sweep over the Reference.
async fn pass(shared: &Shared) -> Result<()> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| drive(outside, shared, Uuid::from_u128(7)).await,
	))
	.await
}

/// Drive until the extraction leaves `extracting`, keeping what each step shows.
async fn shown_until_settled(shared: &Shared) -> (Record, Vec<Option<u32>>) {
	let mut shown = Vec::new();
	for _ in 0..12 {
		pass(shared).await.unwrap();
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
		pass(&shared).await.unwrap();
	}
	{
		// Another Runner does not know what the first one accepted.
		let mut state = shared.0.lock().unwrap();
		state.instance = "two";
		state.runner = Runner::Loses(1);
	}
	let (record, shown) = shown_until_settled(&shared).await;
	assert_eq!(record.data["extraction_state"], "ready");
	assert_eq!(shown, [Some(2)]);
	assert_eq!(record.data["instance"], "two");
	assert_eq!(shared.0.lock().unwrap().sent.len(), 2);
}

#[tokio::test]
async fn a_runner_replaced_before_the_first_request_loses_nothing() {
	let shared = shared(Runner::Completes);
	pass(&shared).await.unwrap();
	assert_eq!(
		shared.0.lock().unwrap().record.data["dispatch_pending"],
		true
	);
	shared.0.lock().unwrap().instance = "two";
	let (record, shown) = shown_until_settled(&shared).await;
	assert_eq!(record.data["extraction_state"], "ready");
	assert_eq!(shown, [None]);
	assert_eq!(record.data["extraction_losses"], Value::Null);
	assert_eq!(shared.0.lock().unwrap().sent.len(), 1);
}

#[tokio::test]
async fn an_extraction_the_new_runner_accepted_without_a_reply_is_found_again() {
	let shared = shared(Runner::LosesReply);
	pass(&shared).await.unwrap();
	let operation = shared.0.lock().unwrap().record.data["operation_id"].clone();
	pass(&shared).await.unwrap_err();
	shared.0.lock().unwrap().instance = "two";
	let (record, shown) = shown_until_settled(&shared).await;
	assert_eq!(record.data["extraction_state"], "ready");
	assert_eq!(record.data["operation_id"], operation);
	assert!(shown.iter().all(Option::is_none), "{shown:?}");
}

#[tokio::test]
async fn a_runner_with_room_again_clears_the_reason_it_waited_for() {
	let shared = shared(Runner::Completes);
	pass(&shared).await.unwrap();
	shared.0.lock().unwrap().runner = Runner::DiskFull;
	pass(&shared).await.unwrap();
	{
		let mut state = shared.0.lock().unwrap();
		assert_eq!(state.record.data["extraction_state"], "runner_disk_full");
		assert!(state.record.data["disk_retry_at"].as_i64().unwrap() > Utc::now().timestamp());
		state.runner = Runner::Completes;
	}
	pass(&shared).await.unwrap();
	{
		let mut state = shared.0.lock().unwrap();
		assert!(state.sent.is_empty());
		state.record.data["disk_retry_at"] = json!(0);
	}
	let record = drive_until_ready(&shared).await;
	assert_eq!(
		shared.0.lock().unwrap().sent,
		vec![Uuid::from_u128(9).to_string()]
	);
	assert!(record.data["disk_retry_at"].is_null());
	assert_eq!(record.data["extraction_state"], "ready");
	assert_eq!(record.data["extraction_reason"], Value::Null);
}

#[tokio::test]
async fn disk_full_at_begin_work_and_settle_work_backs_off_and_completes_once() {
	// Pass 1 counts pages and commits the immutable DocumentJob intent.
	let shared = shared(Runner::Completes);
	pass(&shared).await.unwrap();
	assert_eq!(
		shared.0.lock().unwrap().record.data["dispatch_pending"],
		true
	);

	// Pass 2 hits RunnerDiskFull on the final chunk (verifying -> running begin_work ENOSPC).
	shared.0.lock().unwrap().runner = Runner::DiskFullOnFinalChunk;
	pass(&shared).await.unwrap();
	{
		let mut state = shared.0.lock().unwrap();
		assert_eq!(state.record.data["extraction_state"], "runner_disk_full");
		assert_eq!(state.record.data["dispatch_pending"], true);
		assert!(state.record.data["disk_retry_at"].as_i64().unwrap() > Utc::now().timestamp());
		assert!(
			state.record.data["extraction_reason"]
				.as_str()
				.unwrap()
				.contains("/state has no space left to start work")
		);
		// Re-enable dispatch and expire the backoff timer, but keep settlement disk-full.
		state.runner = Runner::SettlingDiskFull;
		state.record.data["disk_retry_at"] = json!(0);
	}

	// Pass 3 dispatches cleanly (`running`), clearing runner_disk_full and setting dispatch_pending=false.
	pass(&shared).await.unwrap();
	assert_eq!(
		shared.0.lock().unwrap().record.data["dispatch_pending"],
		false
	);

	// Pass 4 polls GET and observes status="finishing" with disk_wait_reason -> persists backoff.
	pass(&shared).await.unwrap();
	{
		let mut state = shared.0.lock().unwrap();
		assert_eq!(state.record.state, "extracting");
		assert_eq!(state.record.data["extraction_state"], "runner_disk_full");
		assert_eq!(state.record.data["dispatch_pending"], false);
		assert!(state.record.data["disk_retry_at"].as_i64().unwrap() > Utc::now().timestamp());
		assert!(
			state.record.data["extraction_reason"]
				.as_str()
				.unwrap()
				.contains("/state has no space left to settle")
		);
		// While disk_retry_at is in the future, another sweep pass stays backed off.
		state.runner = Runner::Completes;
	}
	pass(&shared).await.unwrap();
	assert_eq!(shared.0.lock().unwrap().record.state, "extracting");

	// Expire backoff: GET now returns the confirmed completed receipt and clears disk wait state.
	shared.0.lock().unwrap().record.data["disk_retry_at"] = json!(0);
	let record = drive_until_ready(&shared).await;
	assert_eq!(record.state, "ready");
	assert_eq!(record.data["extraction_state"], "ready");
	assert_eq!(record.data["extraction_reason"], Value::Null);
	assert!(record.data["disk_retry_at"].is_null());
	assert_eq!(record.data["result_digest"], "proof");
	assert_eq!(
		shared.0.lock().unwrap().record.data["operation_id"],
		json!(Uuid::from_u128(9))
	);
}

#[tokio::test]
async fn poll_only_reference_recovers_from_begin_work_disk_wait_without_redispatch() {
	// Pass 1 plans the operation; Pass 2 simulates an overlapping replay receiving
	// status="running" which persists dispatch_pending=false (poll-only mode).
	let shared = shared(Runner::Completes);
	pass(&shared).await.unwrap();
	pass(&shared).await.unwrap();
	assert_eq!(
		shared.0.lock().unwrap().record.data["dispatch_pending"],
		false
	);
	assert_eq!(shared.0.lock().unwrap().sent.len(), 1);

	// The Runner then enters BeginWork disk wait; GET reports running + disk_wait_reason.
	shared.0.lock().unwrap().runner = Runner::BeginWorkDiskFullOnPoll;
	pass(&shared).await.unwrap();
	{
		let mut state = shared.0.lock().unwrap();
		assert_eq!(state.record.state, "extracting");
		assert_eq!(state.record.data["extraction_state"], "runner_disk_full");
		assert_eq!(state.record.data["dispatch_pending"], false);
		assert!(state.record.data["disk_retry_at"].as_i64().unwrap() > Utc::now().timestamp());
		assert!(
			state.record.data["extraction_reason"]
				.as_str()
				.unwrap()
				.contains("/state has no space left to start work")
		);
		// Disk frees and Runner's own background continuation completes the job.
		state.runner = Runner::Completes;
		state.record.data["disk_retry_at"] = json!(0);
	}

	let record = drive_until_ready(&shared).await;
	assert_eq!(record.state, "ready");
	assert_eq!(record.data["extraction_state"], "ready");
	assert_eq!(record.data["extraction_reason"], Value::Null);
	assert!(record.data["disk_retry_at"].is_null());
	assert_eq!(shared.0.lock().unwrap().sent.len(), 1);
}

#[tokio::test]
async fn an_unavailable_document_retains_reference_bytes_and_operation_identity() {
	let shared = shared(Runner::Completes);
	// Pass 1 plans and persists the operation/document_job; pass 2 dispatches it.
	for _ in 0..2 {
		pass(&shared).await.unwrap();
	}
	let (initial_op, initial_original) = {
		let state = shared.0.lock().unwrap();
		assert_eq!(state.sent.len(), 1);
		(
			state.record.data["operation_id"].clone(),
			state.record.data["original"].clone(),
		)
	};

	// When the Runner refuses with PodUnavailable (e.g., legacy cutover evidence),
	// driving the Reference fails transiently without rotating operation_id,
	// recording a loss, dispatching new work, or dropping original bytes.
	shared.0.lock().unwrap().runner = Runner::Unavailable;
	let err = pass(&shared).await.unwrap_err();
	assert_eq!(
		err.runner_code(),
		Some(&ExecutionPodErrorCode::PodUnavailable)
	);
	{
		let state = shared.0.lock().unwrap();
		assert_eq!(state.record.state, "extracting");
		assert_eq!(state.record.data["operation_id"], initial_op);
		assert_eq!(state.record.data["original"], initial_original);
		assert_eq!(state.record.data["extraction_losses"], Value::Null);
		assert_eq!(state.sent.len(), 1);
	}

	// Once available again, the same operation completes cleanly without re-sending.
	shared.0.lock().unwrap().runner = Runner::Completes;
	let record = drive_until_ready(&shared).await;
	assert_eq!(record.state, "ready");
	assert_eq!(record.data["operation_id"], initial_op);
	assert_eq!(record.data["original"], initial_original);
	assert_eq!(shared.0.lock().unwrap().sent.len(), 1);
}

#[tokio::test]
async fn a_receipt_of_a_job_the_runner_lost_is_settled() {
	let shared = shared(Runner::Completes);
	drive_until_ready(&shared).await;
	shared.0.lock().unwrap().runner = Runner::Loses(1);
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| sweep(outside, &shared, &mut Cursor::default()).await,
	))
	.await
	.unwrap();
	assert_eq!(
		shared.0.lock().unwrap().record.data["receipt_pending"],
		false
	);
}

#[tokio::test]
async fn committed_reference_receipt_releases_only_the_proven_result() {
	let shared = shared(Runner::Completes);
	let record = drive_until_ready(&shared).await;
	assert_eq!(record.data["receipt_pending"], true);
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| sweep(outside, &shared, &mut Cursor::default()).await,
	))
	.await
	.unwrap();
	assert_eq!(
		shared.0.lock().unwrap().record.data["receipt_pending"],
		false
	);
}

#[async_trait]
impl extraction::OriginalSource for extraction::Collected {
	async fn read_part(&mut self, _: &mut crate::OutsideTx, offset: u64) -> Result<Vec<u8>> {
		let start = offset as usize;
		Ok(self.bytes[start..(start + 8).min(self.bytes.len())].to_vec())
	}
}
