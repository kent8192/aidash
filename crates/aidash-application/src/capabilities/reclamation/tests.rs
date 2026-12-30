use super::*;
use crate::ports::capabilities::reclamation::ReclamationScope;
use aidash_domain::ForbiddenReason;
use aidash_domain::capabilities::{operations::FileScope, records::Record};
use async_trait::async_trait;
use rstest::{fixture, rstest};
use std::sync::{Arc, Mutex};

struct State {
	record: Record,
	kind: String,
	calls: Vec<String>,
	scopes: usize,
	quota_failure: bool,
	erased: bool,
	observed: Value,
}
#[derive(Clone)]
struct Repository(Arc<Mutex<State>>);
struct Scope {
	state: Arc<Mutex<State>>,
	pending: Option<Record>,
	pending_erase: bool,
}
impl Drop for Scope {
	fn drop(&mut self) {
		self.state.lock().unwrap().scopes -= 1;
	}
}
fn file() -> FileEntry {
	FileEntry {
		file_id: Uuid::from_u128(2),
		path: "original.txt".into(),
		digest: "a".repeat(64),
		size: 1,
		media_type: "text/plain".into(),
		scope: FileScope::References,
		provenance: json!({}),
	}
}
#[fixture]
fn repository() -> Repository {
	Repository(Arc::new(Mutex::new(State {
		record: Record {
			id: Uuid::from_u128(1),
			tenant: "tenant".into(),
			owner: "revoked-user".into(),
			area_id: None,
			kind: "transfer_out".into(),
			state: "pending".into(),
			revision: 1,
			data: json!({"description":{"files":[file()]} }),
			expires_at: Some(Utc::now() - chrono::Duration::seconds(1)),
		},
		kind: "transfer_snapshot".into(),
		calls: vec![],
		scopes: 0,
		quota_failure: false,
		erased: false,
		observed: json!({"status":"cancelling","termination_confirmed":false}),
	})))
}
impl Repository {
	fn begin_scope(&self) -> Scope {
		self.0.lock().unwrap().scopes += 1;
		Scope {
			state: self.0.clone(),
			pending: None,
			pending_erase: false,
		}
	}
}
#[async_trait]
impl ReclamationRepository for Repository {
	async fn reclaim_or_prepare(
		&self,
		_outside: &mut crate::OutsideTx,
		id: Uuid,
	) -> Result<Option<PendingReferenceRelease>> {
		let mut scope = self.begin_scope();
		let result = reclaim_or_prepare_in(&mut scope, id).await;
		let (changed, release) = match result {
			Ok((changed, release)) => {
				scope.finish(Ok(changed)).await?;
				(changed, release)
			}
			Err(error) => {
				scope.finish(Err(error)).await?;
				unreachable!()
			}
		};
		let _ = changed;
		Ok(release)
	}
	async fn finish_reference_release(
		&self,
		_outside: &mut crate::OutsideTx,
		id: Uuid,
		pending: &PendingReferenceRelease,
	) -> Result<()> {
		let mut scope = self.begin_scope();
		let result = finish_reference_release_in(&mut scope, id, pending).await;
		scope.finish(result).await
	}
	async fn reclaim_working(&self, _outside: &mut crate::OutsideTx, id: Uuid) -> Result<()> {
		let mut scope = self.begin_scope();
		let result = async {
			if let Some(tenant) = scope.working_tenant(id).await? {
				scope.erase(&tenant, id).await?;
			}
			Ok(true)
		}
		.await;
		scope.finish(result).await
	}
	async fn retained(&self, _outside: &mut crate::OutsideTx, _: Uuid) -> Result<Vec<Uuid>> {
		Ok(vec![])
	}
	async fn working(&self, _outside: &mut crate::OutsideTx, _: Uuid) -> Result<Vec<Uuid>> {
		Ok(vec![])
	}
	async fn orphans(&self, _outside: &mut crate::OutsideTx) -> Result<()> {
		Ok(())
	}
	async fn expire_previews(&self, _outside: &mut crate::OutsideTx) -> Result<()> {
		self.0.lock().unwrap().calls.push("expire-previews".into());
		Ok(())
	}
}
#[async_trait]
impl ReclamationScope for Scope {
	async fn load(&mut self, id: Uuid) -> Result<Record> {
		let mut state = self.state.lock().unwrap();
		assert_eq!(id, state.record.id);
		state.calls.push("lock-record".into());
		Ok(state.record.clone())
	}
	async fn release_quota(&mut self, tenant: &str, reserved: i64) -> Result<()> {
		assert_eq!(tenant, "tenant");
		assert_eq!(reserved, 7);
		let mut state = self.state.lock().unwrap();
		state.calls.push("quota".into());
		if state.quota_failure {
			Err(Error::Internal("quota failed".into()))
		} else {
			Ok(())
		}
	}
	async fn release_transfer_refs(&mut self, tenant: &str, id: Uuid) -> Result<()> {
		assert_eq!(tenant, "tenant");
		assert_eq!(id, Uuid::from_u128(1));
		self.state
			.lock()
			.unwrap()
			.calls
			.push("release-transfer-refs".into());
		Ok(())
	}
	async fn object_kind(&mut self, id: Uuid, tenant: &str) -> Result<Option<String>> {
		assert_eq!(id, file().file_id);
		assert_eq!(tenant, "tenant");
		let mut state = self.state.lock().unwrap();
		state.calls.push("object-kind".into());
		Ok(Some(state.kind.clone()))
	}
	async fn object_named(&mut self, _: &str, _: Uuid) -> Result<bool> {
		Ok(false)
	}
	async fn working_tenant(&mut self, _: Uuid) -> Result<Option<String>> {
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	}
	async fn erase(&mut self, tenant: &str, id: Uuid) -> Result<()> {
		assert_eq!(tenant, "tenant");
		assert_eq!(id, file().file_id);
		self.state.lock().unwrap().calls.push("erase".into());
		self.pending_erase = true;
		Ok(())
	}
	async fn update(&mut self, record: &mut Record) -> Result<()> {
		self.state.lock().unwrap().calls.push("update".into());
		record.revision += 1;
		self.pending = Some(record.clone());
		Ok(())
	}
}
impl Scope {
	async fn finish(self, result: Result<bool>) -> Result<()> {
		let mut state = self.state.lock().unwrap();
		match result {
			Ok(true) => {
				state.calls.push("commit".into());
				state.erased |= self.pending_erase;
				if let Some(record) = &self.pending {
					state.record = record.clone();
				}
				Ok(())
			}
			Ok(false) => {
				state.calls.push("no-work".into());
				Ok(())
			}
			Err(error) => {
				state.calls.push("rollback".into());
				Err(error)
			}
		}
	}
}
#[async_trait]
impl RunnerTransport for Repository {
	async fn request(
		&self,
		_outside: &mut crate::OutsideTx,
		method: &str,
		path: &str,
		body: Option<&Value>,
	) -> Result<Value> {
		let mut state = self.0.lock().unwrap();
		assert_eq!(
			state.scopes, 0,
			"Runner called while ReclamationScope is open"
		);
		if method == "GET" {
			assert!(body.is_none());
			state.calls.push(format!("GET {path}"));
			return Ok(state.observed.clone());
		}
		assert_eq!(method, "POST");
		state.calls.push(path.into());
		if path.ends_with("/ack") {
			assert_eq!(body.unwrap(), &json!({"result_digest":"a".repeat(64)}));
			Ok(json!({"acknowledged":true}))
		} else {
			assert!(path.ends_with("/cancel"));
			// The exact committed intent and its Runner instance.
			assert_eq!(
				body.unwrap(),
				&json!({"instance":state.record.data["instance"],"job":state.record.data["document_job"]})
			);
			Ok(state.observed.clone())
		}
	}
}

async fn run_reclaim(
	repository: &dyn ReclamationRepository,
	runner: &dyn RunnerTransport,
	id: Uuid,
) -> Result<()> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| reclaim(outside, repository, runner, id).await,
	))
	.await
}

async fn run_sweep(
	repository: &dyn ReclamationRepository,
	runner: &dyn RunnerTransport,
	cursor: &mut Cursor,
) -> Result<()> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| sweep(outside, repository, runner, cursor).await,
	))
	.await
}

#[rstest]
#[case::unattempted(false, "expired")]
#[case::attempted(true, "expired_unconfirmed")]
#[tokio::test]
async fn expired_transfer_release_commits_ownership_and_preserves_prior_effect_uncertainty(
	repository: Repository,
	#[case] attempted: bool,
	#[case] final_state: &str,
) {
	repository.0.lock().unwrap().record.data["commit_attempted"] = json!(attempted);
	run_reclaim(&repository, &repository, Uuid::from_u128(1))
		.await
		.unwrap();
	let state = repository.0.lock().unwrap();
	assert_eq!(state.record.state, final_state);
	assert_eq!(state.record.data["objects_released"], true);
	assert_eq!(
		state.calls,
		vec![
			"lock-record",
			"release-transfer-refs",
			"object-kind",
			"erase",
			"update",
			"commit"
		]
	);
	assert_eq!(state.scopes, 0);
}

#[rstest]
#[tokio::test]
async fn delivered_transfer_receipt_keeps_its_snapshot_until_the_record_is_removed(
	repository: Repository,
) {
	{
		let mut state = repository.0.lock().unwrap();
		state.record.state = "delivered".into();
		state.record.expires_at = None;
		state.record.data["receipt"] = json!({"id":"receipt"});
	}
	run_reclaim(&repository, &repository, Uuid::from_u128(1))
		.await
		.unwrap();
	let state = repository.0.lock().unwrap();
	assert_eq!(state.record.data["receipt_retained"], true);
	assert_eq!(state.calls, vec!["lock-record", "update", "commit"]);
}

#[rstest]
#[tokio::test]
async fn released_records_keep_the_original_no_work_rollback_boundary(repository: Repository) {
	repository.0.lock().unwrap().record.data["objects_released"] = json!(true);
	run_reclaim(&repository, &repository, Uuid::from_u128(1))
		.await
		.unwrap();
	let state = repository.0.lock().unwrap();
	assert_eq!(state.calls, vec!["lock-record", "no-work"]);
	assert_eq!(state.record.revision, 1);
	assert_eq!(state.scopes, 0);
}

#[rstest]
#[tokio::test]
async fn an_unexpired_transfer_cannot_release_its_objects(repository: Repository) {
	repository.0.lock().unwrap().record.expires_at = None;
	run_reclaim(&repository, &repository, Uuid::from_u128(1))
		.await
		.unwrap();
	let state = repository.0.lock().unwrap();
	assert_eq!(state.calls, vec!["lock-record", "no-work"]);
	assert_eq!(state.scopes, 0);
}

#[rstest]
#[tokio::test]
async fn a_foreign_object_namespace_rolls_back_the_release_marker(repository: Repository) {
	inbound(&repository);
	repository.0.lock().unwrap().kind = "working".into();
	assert!(matches!(
		run_reclaim(&repository, &repository, Uuid::from_u128(1)).await,
		Err(Error::Internal(_))
	));
	let state = repository.0.lock().unwrap();
	assert_eq!(state.calls, vec!["lock-record", "object-kind", "rollback"]);
	assert!(state.record.data["objects_released"].is_null());
	assert_eq!(state.scopes, 0);
}

fn inbound(repository: &Repository) {
	let mut state = repository.0.lock().unwrap();
	state.record.kind = "transfer_in".into();
	state.record.data = json!({"chunks":{"one":file()},"reserved":7});
	state.kind = "transfer_staging".into();
}
#[rstest]
#[tokio::test]
async fn inbound_quota_release_follows_object_deletion_and_commits_with_the_record(
	repository: Repository,
) {
	inbound(&repository);
	run_reclaim(&repository, &repository, Uuid::from_u128(1))
		.await
		.unwrap();
	let state = repository.0.lock().unwrap();
	assert_eq!(
		state.calls,
		vec![
			"lock-record",
			"object-kind",
			"erase",
			"update",
			"quota",
			"commit"
		]
	);
	assert_eq!(state.record.state, "expired");
	assert_eq!(state.record.data["reserved"], 0);
	assert_eq!(state.record.data["chunks"], json!({}));
	assert!(state.erased);
	assert_eq!(state.scopes, 0);
}

#[rstest]
#[tokio::test]
async fn quota_failure_preserves_the_reservation_and_does_not_delete_bytes(repository: Repository) {
	inbound(&repository);
	repository.0.lock().unwrap().quota_failure = true;
	assert!(
		matches!(run_reclaim(&repository,&repository,Uuid::from_u128(1)).await,Err(Error::Internal(message)) if message=="quota failed")
	);
	let state = repository.0.lock().unwrap();
	assert_eq!(
		state.calls,
		vec![
			"lock-record",
			"object-kind",
			"erase",
			"update",
			"quota",
			"rollback"
		]
	);
	assert_eq!(state.record.data["reserved"], 7);
	assert!(!state.erased);
	assert_eq!(state.scopes, 0);
}

fn reference(repository: &Repository) {
	let mut state = repository.0.lock().unwrap();
	state.record.kind = "reference".into();
	state.record.state = "revoked".into();
	state.record.data = json!({"operation_id":Uuid::from_u128(3),"instance":Uuid::from_u128(9),
		"document_job":{"profile":"document","operation_id":Uuid::from_u128(3),"usage_tenant":"",
			"operation":{"kind":"extract","mode":30},
			"input":{"path":"original","size":1,"digest":"a".repeat(64)},
			"seconds":60,"output_bytes":1024,"disk_bytes":4096},"original":file(),"extraction":null,"chunks":[]});
	state.kind = "reference_original".into();
}
#[rstest]
#[tokio::test]
async fn an_unconfirmed_parser_stop_cannot_delete_the_reference_original(repository: Repository) {
	reference(&repository);
	assert!(
		matches!(run_reclaim(&repository,&repository,Uuid::from_u128(1)).await,Err(Error::Conflict(message)) if message=="EXTRACTOR_STOP_PENDING")
	);
	let state = repository.0.lock().unwrap();
	assert_eq!(
		state.calls,
		vec![
			"lock-record".to_owned(),
			"commit".to_owned(),
			format!("/v2/document-jobs/{}/cancel", Uuid::from_u128(3)),
		]
	);
	assert_eq!(state.record.data["original"], json!(file()));
	assert_eq!(state.scopes, 0);
}

#[rstest]
#[case::absent(json!({"status":"absent"}), true)]
#[case::still_held(json!({"status":"cancelling","termination_confirmed":false}), false)]
#[tokio::test]
async fn a_pre_cutover_row_settles_only_on_a_verified_absence(
	repository: Repository,
	#[case] observed: Value,
	#[case] released: bool,
) {
	reference(&repository);
	{
		let mut state = repository.0.lock().unwrap();
		state.record.data.as_object_mut().unwrap().remove("chunks");
		// Committed before #2054, so it names no isolated Document job.
		state
			.record
			.data
			.as_object_mut()
			.unwrap()
			.remove("document_job");
		state.observed = observed;
	}
	let result = run_reclaim(&repository, &repository, Uuid::from_u128(1)).await;
	let state = repository.0.lock().unwrap();
	let get = format!("GET /v2/document-jobs/{}", Uuid::from_u128(3));
	assert!(state.calls.contains(&get));
	assert!(
		!state
			.calls
			.iter()
			.any(|path| path.ends_with("/cancel") || path.ends_with("/ack"))
	);
	if released {
		result.unwrap();
		assert_eq!(state.record.data["runner_released"], true);
		assert!(state.record.data["original"].is_null());
	} else {
		assert!(
			matches!(result, Err(Error::Conflict(message)) if message == "EXTRACTOR_STOP_PENDING")
		);
		assert_eq!(state.record.data["original"], json!(file()));
	}
	assert_eq!(state.scopes, 0);
}

#[rstest]
#[case::never_sent(true)]
#[case::lost_after_it_started(false)]
#[tokio::test]
async fn an_absent_extraction_releases_its_storage_without_an_acknowledgement(
	repository: Repository,
	#[case] dispatch_pending: bool,
) {
	reference(&repository);
	{
		let mut state = repository.0.lock().unwrap();
		state.record.data.as_object_mut().unwrap().remove("chunks");
		state.record.data["dispatch_pending"] = json!(dispatch_pending);
		state.observed = json!({"status":"absent"});
	}
	run_reclaim(&repository, &repository, Uuid::from_u128(1))
		.await
		.unwrap();
	let state = repository.0.lock().unwrap();
	assert_eq!(
		state
			.calls
			.iter()
			.filter(|path| path.ends_with("/ack"))
			.count(),
		0
	);
	assert_eq!(state.record.data["runner_released"], true);
	assert_eq!(state.record.data["dispatch_pending"], false);
	assert!(state.record.data["original"].is_null());
	assert_eq!(state.scopes, 0);
}

#[rstest]
#[tokio::test]
async fn an_undispatched_isolated_intent_settles_through_a_bound_cancellation(
	repository: Repository,
) {
	reference(&repository);
	let operation = Uuid::from_u128(3);
	{
		let mut state = repository.0.lock().unwrap();
		state.record.data.as_object_mut().unwrap().remove("chunks");
		state.record.data["dispatch_pending"] = json!(true);
		// The Runner recorded the cancellation for the absent operation.
		state.observed = json!({"profile":"document","operation_id":operation,"status":"cancelled",
			"termination_confirmed":true,"writer_frozen":false,"acknowledged":false,
			"result_digest":"a".repeat(64),"stdout":"","truncated":false,"files":[],"error":null});
	}
	run_reclaim(&repository, &repository, Uuid::from_u128(1))
		.await
		.unwrap();
	let state = repository.0.lock().unwrap();
	let cancel = format!("/v2/document-jobs/{operation}/cancel");
	let ack = format!("/v2/document-jobs/{operation}/ack");
	assert_eq!(
		state
			.calls
			.iter()
			.filter(|path| [&cancel, &ack].contains(path))
			.collect::<Vec<_>>(),
		[&cancel, &ack]
	);
	assert_eq!(state.record.data["runner_released"], true);
	assert!(state.record.data["original"].is_null());
	assert_eq!(state.scopes, 0);
}

#[rstest]
#[tokio::test]
async fn positive_termination_is_acknowledged_before_reference_bytes_are_reclaimed(
	repository: Repository,
) {
	reference(&repository);
	repository.0.lock().unwrap().observed = json!({"status":"cancelled","termination_confirmed":true,"operation_id":Uuid::from_u128(3),"profile":"document","writer_frozen":false,"acknowledged":false,"result_digest":"a".repeat(64)});
	run_reclaim(&repository, &repository, Uuid::from_u128(1))
		.await
		.unwrap();
	let state = repository.0.lock().unwrap();
	let ack = state
		.calls
		.iter()
		.position(|path| path.ends_with("/ack"))
		.unwrap();
	let erase = state.calls.iter().position(|call| call == "erase").unwrap();
	assert!(ack < erase);
	assert_eq!(state.record.data["runner_released"], true);
	assert_eq!(state.record.data["objects_released"], true);
	assert_eq!(state.record.state, "revoked");
	assert_eq!(state.scopes, 0);
}

#[rstest]
#[tokio::test]
async fn sweep_marks_expired_preview_tickets_and_sessions(
	#[from(repository)] repository: Repository,
) {
	let mut cursor = Cursor::default();
	run_sweep(&repository, &repository, &mut cursor)
		.await
		.unwrap();
	assert!(
		repository
			.0
			.lock()
			.unwrap()
			.calls
			.contains(&"expire-previews".into()),
		"the periodic sweep removes expired Preview tickets and sessions"
	);
}

fn page_images(repository: &Repository) {
	let mut state = repository.0.lock().unwrap();
	state.record.kind = "page_images".into();
	state.record.state = "ready".into();
	state.record.data = json!({"source":"b".repeat(64),"images":{"3@150":file()}});
	state.kind = "page_image".into();
}

#[rstest]
#[tokio::test]
async fn an_unused_page_image_cache_releases_its_images_once_expired(repository: Repository) {
	page_images(&repository);
	run_reclaim(&repository, &repository, Uuid::from_u128(1))
		.await
		.unwrap();
	let state = repository.0.lock().unwrap();
	assert_eq!(state.record.state, "expired");
	assert_eq!(state.record.data["images"], json!({}));
	assert_eq!(state.record.data["objects_released"], true);
	assert!(state.record.expires_at.is_none());
	assert_eq!(
		state.calls,
		vec!["lock-record", "object-kind", "erase", "update", "commit"]
	);
}

#[rstest]
#[tokio::test]
async fn a_page_image_cache_in_use_keeps_its_images(repository: Repository) {
	page_images(&repository);
	repository.0.lock().unwrap().record.expires_at = Some(Utc::now() + chrono::Duration::days(1));
	run_reclaim(&repository, &repository, Uuid::from_u128(1))
		.await
		.unwrap();
	let state = repository.0.lock().unwrap();
	assert_eq!(state.calls, vec!["lock-record", "no-work"]);
	assert_eq!(state.record.state, "ready");
}

#[rstest]
#[tokio::test]
async fn a_reference_changed_during_runner_release_skips_reclamation_for_next_pass(
	repository: Repository,
) {
	struct MutatingRunner(Repository);
	#[async_trait]
	impl RunnerTransport for MutatingRunner {
		async fn request(
			&self,
			_outside: &mut crate::OutsideTx,
			_method: &str,
			path: &str,
			_body: Option<&Value>,
		) -> Result<Value> {
			let mut state = self.0.0.lock().unwrap();
			assert_eq!(state.scopes, 0);
			state.calls.push(path.into());
			if path.ends_with("/cancel") {
				Ok(
					json!({"status":"cancelled","termination_confirmed":true,"operation_id":Uuid::from_u128(3),"profile":"document","writer_frozen":false,"acknowledged":false,"result_digest":"a".repeat(64)}),
				)
			} else {
				// The new revision still needs release under the same operation id.
				state.record.revision += 1;
				state.record.data["instance"] = json!("replacement");
				Ok(json!({"acknowledged":true}))
			}
		}
	}
	reference(&repository);
	run_reclaim(
		&repository,
		&MutatingRunner(repository.clone()),
		Uuid::from_u128(1),
	)
	.await
	.unwrap();
	let state = repository.0.lock().unwrap();
	assert!(!state.erased);
	assert_eq!(state.calls.last().unwrap(), "no-work");
	assert_eq!(state.scopes, 0);
}
