use super::*;
use crate::ports::capabilities::pod_usage::{
	AllocationPage, AllocationReceipt, PodUsageRepository,
};
use crate::ports::capabilities::reconciliation::{
	OperationReconciliationRepository, OperationReconciliationScope,
};
use aidash_domain::capabilities::operations::{processing::Receipt, reconciliation::Snapshot};
use async_trait::async_trait;
use rstest::{fixture, rstest};
use std::{collections::VecDeque, sync::Mutex};
type Row = (Uuid, String, Option<String>);
struct Trace {
	runner_configured: bool,
	allocation_scan_failure: bool,
	allocation_more_pages: bool,
	allocation_scans: usize,
	calls: Vec<String>,
	after: Vec<Uuid>,
	rows: VecDeque<Vec<Row>>,
	health: Value,
	operation: Value,
	ack_failure: bool,
	health_failure: bool,
	mark_failure: bool,
	active_failure: bool,
	block_failure: bool,
	active: Vec<Uuid>,
	quota: bool,
	marked: Vec<Uuid>,
	blocked: Vec<Value>,
	accept_output: bool,
	adopted: Option<(String, Value)>,
}
struct Repository(Mutex<Trace>);
struct OutputScope<'a>(&'a Repository);
#[async_trait]
impl crate::ports::capabilities::processing::ReceiptOutputScope for OutputScope<'_> {
	fn limits(&self) -> aidash_domain::capabilities::operations::reconciliation::Limits {
		aidash_domain::capabilities::operations::reconciliation::Limits {
			admission: true,
			working_bytes: 1024,
			output_bytes: 1024,
			read_bytes: 1024,
			maximum_seconds: 600,
		}
	}
	async fn put(&mut self, kind: &str, bytes: &[u8]) -> Result<(Uuid, String)> {
		self.0.0.lock().unwrap().calls.push(format!("put:{kind}"));
		let digest = aidash_domain::capabilities::transfer::receiver::chunk_digest(bytes);
		Ok((Uuid::new_v4(), digest))
	}
	async fn commit(
		self: Box<Self>,
		_outside: &mut crate::OutsideTx,
		proof: &str,
		output: Value,
	) -> Result<()> {
		self.0.0.lock().unwrap().adopted = Some((proof.into(), output));
		Ok(())
	}
}
#[fixture]
fn repository() -> Repository {
	Repository(Mutex::new(Trace {
		runner_configured: true,
		allocation_scan_failure: false,
		allocation_more_pages: false,
		allocation_scans: 0,
		calls: vec![],
		after: vec![],
		rows: VecDeque::from([vec![(
			Uuid::from_u128(1),
			"digest-one".into(),
			Some("runner".into()),
		)]]),
		health: json!({"instance":"runner"}),
		operation: Value::Null,
		ack_failure: false,
		health_failure: false,
		mark_failure: false,
		active_failure: false,
		block_failure: false,
		active: vec![],
		quota: false,
		marked: vec![],
		blocked: vec![],
		accept_output: false,
		adopted: None,
	}))
}
#[async_trait]
impl OperationReconciliationRepository for Repository {
	fn health_profile(
		&self,
	) -> Result<aidash_domain::capabilities::operations::runner::HealthProfile> {
		Err(Error::Forbidden)
	}
	async fn snapshot(&self, id: Uuid) -> Result<Snapshot> {
		let mut trace = self.0.lock().unwrap();
		trace.calls.push(format!("snapshot:{id}"));
		if trace.quota {
			Err(Error::Domain(aidash_domain::Error::Conflict(
				"runner file quota".into(),
			)))
		} else {
			Err(Error::Internal("snapshot fixture unavailable".into()))
		}
	}
	fn with_scope<'o>(
		&'o self,
		_: &'o mut crate::OutsideTx,
		_: &'o Snapshot,
		_: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn OperationReconciliationScope,
					crate::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		Box::pin(async { Err(Error::Forbidden) })
	}
	async fn withdraw(&self, _outside: &mut crate::OutsideTx, _: &Snapshot) -> Result<()> {
		self.0.lock().unwrap().calls.push("withdraw".into());
		Ok(())
	}
}
#[async_trait]
impl RunnerTransport for Repository {
	async fn request(
		&self,
		outside: &mut crate::OutsideTx,
		method: &str,
		path: &str,
		body: Option<&Value>,
	) -> Result<Value> {
		self.runner_request(outside, method, path, body.cloned())
			.await
	}
}
#[async_trait]
impl OperationProcessingRepository for Repository {
	fn pod_usage(&self) -> Option<&dyn PodUsageRepository> {
		let usage: &dyn PodUsageRepository = self;
		self.0.lock().unwrap().runner_configured.then_some(usage)
	}

	async fn begin_receipt_output(
		&self,
		_: &Receipt,
	) -> Result<Box<dyn crate::ports::capabilities::processing::ReceiptOutputScope + '_>> {
		if self.0.lock().unwrap().accept_output {
			Ok(Box::new(OutputScope(self)))
		} else {
			Err(Error::Forbidden)
		}
	}
	async fn active_operations(&self) -> Result<Vec<Uuid>> {
		let mut trace = self.0.lock().unwrap();
		trace.calls.push("active".into());
		if trace.active_failure {
			Err(Error::Internal("scan failed".into()))
		} else {
			Ok(trace.active.clone())
		}
	}
	async fn receipts(&self, after: Uuid) -> Result<Vec<Receipt>> {
		let mut trace = self.0.lock().unwrap();
		trace.calls.push("receipts".into());
		trace.after.push(after);
		Ok(trace
			.rows
			.pop_front()
			.unwrap_or_default()
			.into_iter()
			.map(|(id, digest, runner_instance)| Receipt {
				id,
				digest,
				runner_instance,
				uncertain: false,
				external_agent: false,
			})
			.collect())
	}
	async fn mark_acknowledged(&self, id: Uuid) -> Result<()> {
		let mut trace = self.0.lock().unwrap();
		trace.calls.push("mark".into());
		if trace.mark_failure {
			Err(Error::Internal("mark failed".into()))
		} else {
			trace.marked.push(id);
			Ok(())
		}
	}
	async fn storage_blocked(&self, id: Uuid, detail: Value) -> Result<()> {
		let mut trace = self.0.lock().unwrap();
		trace.calls.push(format!("blocked:{id}"));
		if trace.block_failure {
			Err(Error::Internal("block failed".into()))
		} else {
			trace.blocked.push(detail);
			Ok(())
		}
	}
	async fn runner_request(
		&self,
		_outside: &mut crate::OutsideTx,
		method: &str,
		path: &str,
		body: Option<Value>,
	) -> Result<Value> {
		let mut trace = self.0.lock().unwrap();
		trace.calls.push(format!("{method}:{path}"));
		if method == "GET" {
			assert!(body.is_none());
			if path != "/v1/health" && !trace.operation.is_null() {
				Ok(trace.operation.clone())
			} else if trace.health_failure {
				Err(Error::Internal("health failed".into()))
			} else {
				Ok(trace.health.clone())
			}
		} else {
			assert_eq!(body.unwrap()["digest"], json!("digest-one"));
			if trace.ack_failure {
				Err(Error::Internal("ack failed".into()))
			} else {
				Ok(json!({"acknowledged":true}))
			}
		}
	}
}
async fn run_acknowledge(
	repository: &dyn OperationProcessingRepository,
	cursor: &mut ReceiptCursor,
) -> Result<()> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| acknowledge(outside, repository, cursor).await,
	))
	.await
}
async fn run_adopt(
	repository: &dyn OperationProcessingRepository,
	receipt: &Receipt,
) -> Result<Option<String>> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::super::stopped_logs::adopt(outside, repository, receipt).await,
	))
	.await
}
#[rstest]
#[tokio::test]
async fn acknowledgement_keeps_health_send_and_database_mark_in_order(repository: Repository) {
	let mut cursor = ReceiptCursor::default();
	run_acknowledge(&repository, &mut cursor).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(
		trace.calls,
		vec![
			"receipts",
			"GET:/v1/health",
			&format!("POST:/v1/operations/{}/ack", Uuid::from_u128(1)),
			"mark"
		]
	);
	assert_eq!(trace.marked, vec![Uuid::from_u128(1)]);
	assert_eq!(cursor.operation, Uuid::from_u128(1));
}
#[rstest]
#[tokio::test]
async fn a_proven_changed_runner_identity_marks_committed_data_without_contacting_the_old_journal(
	repository: Repository,
) {
	repository.0.lock().unwrap().health = json!({"instance":"replacement"});
	run_acknowledge(&repository, &mut ReceiptCursor::default())
		.await
		.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.calls, vec!["receipts", "GET:/v1/health", "mark"]);
	assert_eq!(trace.marked.len(), 1);
}
#[rstest]
#[tokio::test]
async fn failed_acknowledgement_keeps_the_database_receipt_retryable_and_advances_the_scan_cursor(
	repository: Repository,
) {
	repository.0.lock().unwrap().ack_failure = true;
	let mut cursor = ReceiptCursor::default();
	run_acknowledge(&repository, &mut cursor).await.unwrap();
	let trace = repository.0.lock().unwrap();
	assert!(trace.marked.is_empty());
	assert_eq!(cursor.operation, Uuid::from_u128(1));
}
#[rstest]
#[tokio::test]
async fn a_withdrawn_receipt_the_runner_holds_as_uncertain_requires_output_adoption(
	repository: Repository,
) {
	let id = Uuid::from_u128(1);
	{
		let mut trace = repository.0.lock().unwrap();
		trace.ack_failure = true;
		trace.operation = json!({"operation_id":id,"digest":"digest-one","status":"uncertain",
			"termination_confirmed":true,"output_harvested":true});
	}
	run_acknowledge(&repository, &mut ReceiptCursor::default())
		.await
		.unwrap();
	let trace = repository.0.lock().unwrap();
	// The plain ACK is refused, the Runner outcome is read, and adoption is
	// attempted (the fixture refuses the output scope) instead of a false mark.
	assert_eq!(
		trace.calls,
		vec![
			"receipts".to_owned(),
			"GET:/v1/health".to_owned(),
			format!("POST:/v1/operations/{id}/ack"),
			format!("GET:/v1/operations/{id}"),
			format!("GET:/v1/operations/{id}"),
		]
	);
	assert!(trace.marked.is_empty());
}

#[rstest]
#[tokio::test]
async fn stopped_output_keeps_logs_without_adopting_working_files(repository: Repository) {
	let id = Uuid::from_u128(1);
	let mut observed = json!({
		"operation_id":id, "digest":"digest-one", "status":"uncertain",
		"termination_confirmed":true, "output_harvested":true,
		"stdout":"bG9nCg==", "files":[{"path":"left-behind.txt","size":16}],
	});
	let proof =
		aidash_domain::capabilities::operations::processing::output_digest("runner", &observed)
			.unwrap();
	observed["output_digest"] = json!(proof);
	{
		let mut trace = repository.0.lock().unwrap();
		trace.accept_output = true;
		trace.operation = observed;
	}
	let receipt = Receipt {
		id,
		digest: "digest-one".into(),
		runner_instance: Some("runner".into()),
		uncertain: true,
		external_agent: false,
	};
	let adopted = run_adopt(&repository, &receipt).await.unwrap();
	assert_eq!(adopted.as_deref(), Some(proof.as_str()));
	let trace = repository.0.lock().unwrap();
	let (_, output) = trace.adopted.as_ref().unwrap();
	assert!(output.get("files").is_none());
	assert_eq!(output["output_file"]["size"], 4);
	assert_eq!(
		trace.calls,
		[
			format!("GET:/v1/operations/{id}"),
			"put:output".into(),
			"GET:/v1/health".into()
		]
	);
}

#[rstest]
#[tokio::test]
async fn discarded_output_is_recorded_before_the_runner_acknowledgement(repository: Repository) {
	let id = Uuid::from_u128(1);
	let proof = "a".repeat(64);
	{
		let mut trace = repository.0.lock().unwrap();
		trace.accept_output = true;
		trace.operation = json!({"operation_id":id,"digest":"digest-one","status":"uncertain",
			"termination_confirmed":true,"acknowledged":true,"output_discarded":true,
			"acknowledged_output_digest":proof});
	}
	let receipt = Receipt {
		id,
		digest: "digest-one".into(),
		runner_instance: Some("runner".into()),
		uncertain: true,
		external_agent: false,
	};
	let result = run_adopt(&repository, &receipt).await.unwrap();
	assert_eq!(result.as_deref(), Some(proof.as_str()));
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.adopted.as_ref().unwrap().1, json!({"discarded":true}));
}

#[rstest]
#[tokio::test]
async fn discarded_output_from_a_replacement_runner_is_not_adopted(repository: Repository) {
	let id = Uuid::from_u128(1);
	{
		let mut trace = repository.0.lock().unwrap();
		trace.accept_output = true;
		trace.health = json!({"instance":"replacement"});
		trace.operation = json!({"operation_id":id,"digest":"digest-one","status":"uncertain",
			"termination_confirmed":true,"acknowledged":true,"output_discarded":true,
			"acknowledged_output_digest":"a".repeat(64)});
	}
	let receipt = Receipt {
		id,
		digest: "digest-one".into(),
		runner_instance: Some("runner".into()),
		uncertain: true,
		external_agent: false,
	};
	assert!(matches!(
		run_adopt(&repository, &receipt).await,
		Err(Error::Forbidden)
	));
	assert!(repository.0.lock().unwrap().adopted.is_none());
}
#[rstest]
#[case::health("health")]
#[case::mark("mark")]
#[tokio::test]
async fn failed_health_or_mark_preserves_the_error_and_cursor_without_a_false_receipt(
	repository: Repository,
	#[case] failure: &str,
) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.health_failure = failure == "health";
		trace.mark_failure = failure == "mark";
	}
	let mut cursor = ReceiptCursor::default();
	assert!(
		matches!(run_acknowledge(&repository,&mut cursor).await,Err(Error::Internal(message)) if message==format!("{failure} failed"))
	);
	let trace = repository.0.lock().unwrap();
	assert!(trace.marked.is_empty());
	assert_eq!(cursor.operation, Uuid::from_u128(1));
}
#[rstest]
#[tokio::test]
async fn an_empty_receipt_page_wraps_the_cursor_back_to_nil(repository: Repository) {
	let mut cursor = ReceiptCursor::default();
	run_acknowledge(&repository, &mut cursor).await.unwrap();
	run_acknowledge(&repository, &mut cursor).await.unwrap();
	run_acknowledge(&repository, &mut cursor).await.unwrap();
	assert_eq!(
		repository.0.lock().unwrap().after,
		vec![Uuid::nil(), Uuid::from_u128(1), Uuid::nil()]
	);
}
async fn run_sweep(
	repository: &dyn OperationProcessingRepository,
	runner: &dyn RunnerTransport,
	cursor: &mut ReceiptCursor,
) -> Result<()> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| sweep(outside, repository, runner, cursor).await,
	))
	.await
}

#[rstest]
#[tokio::test]
async fn receipt_failure_does_not_terminate_a_reconciliation_batch(repository: Repository) {
	repository.0.lock().unwrap().health_failure = true;
	assert!(
		run_sweep(&repository, &repository, &mut ReceiptCursor::default())
			.await
			.is_ok()
	);
	assert!(repository.0.lock().unwrap().marked.is_empty());
}
#[rstest]
#[tokio::test]
async fn failed_operation_reconciliation_does_not_starve_following_ids_or_receipts(
	repository: Repository,
) {
	repository.0.lock().unwrap().active = vec![Uuid::from_u128(2), Uuid::from_u128(3)];
	run_sweep(&repository, &repository, &mut ReceiptCursor::default())
		.await
		.unwrap();
	let trace = repository.0.lock().unwrap();
	assert!(
		trace
			.calls
			.contains(&format!("snapshot:{}", Uuid::from_u128(2)))
	);
	assert!(
		trace
			.calls
			.contains(&format!("snapshot:{}", Uuid::from_u128(3)))
	);
	assert_eq!(trace.marked.len(), 1);
}
#[rstest]
#[tokio::test]
async fn domain_quota_failures_retain_the_same_blocked_publication_disclosure(
	repository: Repository,
) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.active = vec![Uuid::from_u128(2)];
		trace.quota = true;
	}
	run_sweep(&repository, &repository, &mut ReceiptCursor::default())
		.await
		.unwrap();
	let trace = repository.0.lock().unwrap();
	assert_eq!(trace.blocked.len(), 1);
	assert_eq!(trace.blocked[0]["code"], json!("STORAGE_QUOTA"));
	assert_eq!(trace.marked.len(), 1);
}
#[rstest]
#[case::scan("scan")]
#[case::blocked_update("block")]
#[tokio::test]
async fn fatal_scan_and_blocked_update_errors_stop_the_batch_before_receipt_work(
	repository: Repository,
	#[case] failure: &str,
) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.active_failure = failure == "scan";
		trace.block_failure = failure == "block";
		trace.quota = true;
		trace.active = vec![Uuid::from_u128(2)];
	}
	assert!(
		matches!(run_sweep(&repository,&repository,&mut ReceiptCursor::default()).await,Err(Error::Internal(message)) if message==format!("{failure} failed"))
	);
	assert!(
		!repository
			.0
			.lock()
			.unwrap()
			.calls
			.contains(&"receipts".into())
	);
}
#[rstest]
#[case::native_conflict(Error::Conflict("STORAGE_QUOTA: tenant".into()),true)]
#[case::domain_conflict(Error::Domain(aidash_domain::Error::Conflict("runner output quota".into())),true)]
#[case::external(
	Error::upstream(crate::upstream::Service::Runner, "call Runner", "runner output quota"),
	false
)]
#[case::other_conflict(Error::Conflict("AREA_BUSY".into()),false)]
fn publication_disclosure_preserves_conflict_classification_across_the_domain_boundary(
	#[case] error: Error,
	#[case] blocked: bool,
) {
	assert_eq!(blocked_publication(&error).is_some(), blocked);
}

#[async_trait]
impl PodUsageRepository for Repository {
	async fn pending_allocations(
		&self,
		_outside: &mut crate::OutsideTx,
		_: Option<Uuid>,
	) -> Result<AllocationPage> {
		let mut trace = self.0.lock().unwrap();
		trace.allocation_scans += 1;
		if !trace.runner_configured || trace.allocation_scan_failure {
			return Err(Error::upstream(
				crate::upstream::Service::Runner,
				"call Runner",
				"Runner unavailable",
			));
		}
		// A further page stands for a full page: the scan continues past it
		// while other allocations (for example quarantined ones) stay incomplete.
		let more = trace.allocation_more_pages;
		Ok(AllocationPage {
			instance: Uuid::nil(),
			receipts: vec![],
			next_after: more.then(|| Uuid::from_u128(trace.allocation_scans as u128)),
			pending_evidence: u64::from(more),
		})
	}
	async fn deliver_allocation(&self, _: crate::usage::PodTime) -> Result<()> {
		Err(Error::Forbidden)
	}
	async fn acknowledge_allocation(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &AllocationReceipt,
	) -> Result<()> {
		Err(Error::Forbidden)
	}
}

#[rstest]
#[case::configured(true, 2)]
#[case::runnerless(false, 0)]
#[tokio::test]
async fn allocation_polling_depends_on_runner_configuration(
	repository: Repository,
	#[case] runner_configured: bool,
	#[case] expected_scans: usize,
) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.runner_configured = runner_configured;
		trace.rows.clear();
	}
	let mut cursor = ReceiptCursor::default();
	run_sweep(&repository, &repository, &mut cursor)
		.await
		.unwrap();
	run_sweep(&repository, &repository, &mut cursor)
		.await
		.unwrap();
	assert_eq!(
		repository.0.lock().unwrap().allocation_scans,
		expected_scans
	);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn unavailable_runner_delays_only_allocation_polling_for_sixty_seconds(
	repository: Repository,
) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.allocation_scan_failure = true;
		trace.rows.clear();
	}
	let mut cursor = ReceiptCursor::default();
	run_sweep(&repository, &repository, &mut cursor)
		.await
		.unwrap();
	tokio::time::advance(Duration::from_millis(59_999)).await;
	run_sweep(&repository, &repository, &mut cursor)
		.await
		.unwrap();
	{
		let mut trace = repository.0.lock().unwrap();
		assert_eq!(trace.allocation_scans, 1);
		assert_eq!(trace.calls, ["active", "receipts", "active", "receipts"]);
		trace.allocation_scan_failure = false;
	}

	tokio::time::advance(Duration::from_millis(1)).await;
	run_sweep(&repository, &repository, &mut cursor)
		.await
		.unwrap();
	assert_eq!(repository.0.lock().unwrap().allocation_scans, 2);
	run_sweep(&repository, &repository, &mut cursor)
		.await
		.unwrap();
	assert_eq!(repository.0.lock().unwrap().allocation_scans, 3);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn pending_evidence_does_not_delay_the_next_page_of_a_scan(repository: Repository) {
	{
		let mut trace = repository.0.lock().unwrap();
		trace.allocation_more_pages = true;
		trace.rows.clear();
	}
	let mut cursor = ReceiptCursor::default();
	run_sweep(&repository, &repository, &mut cursor)
		.await
		.unwrap();
	run_sweep(&repository, &repository, &mut cursor)
		.await
		.unwrap();
	assert_eq!(repository.0.lock().unwrap().allocation_scans, 2);
	assert!(cursor.allocation_retry_at.is_none());
}
