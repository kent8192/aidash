//! Replay the Runner's pre- and post-reconciliation replies through the server transport.
use super::*;
use aidash_application::{
	OutsideTx,
	capabilities::references::drive,
	ports::capabilities::references::{Limits, ReferenceRepository, StagedText},
};
use aidash_domain::capabilities::{operations::MountedFile, records::Record};
use std::sync::Mutex;
use uuid::Uuid;

struct LegacyReference {
	record: Mutex<Record>,
	client: RunnerHttp,
}

#[async_trait]
impl ReferenceRepository for LegacyReference {
	async fn snapshot(&self, _: &mut OutsideTx, id: Uuid) -> Result<Record> {
		let record = self.record.lock().unwrap();
		assert_eq!(record.id, id);
		Ok(record.clone())
	}
	async fn read_for_drive(
		&self,
		_: &mut OutsideTx,
		snapshot: &Record,
		_: Uuid,
	) -> Result<(Limits, Record)> {
		Ok((
			Limits {
				admission: true,
				staging_seconds: 600,
				runner_image: Some("runner".into()),
			},
			snapshot.clone(),
		))
	}
	async fn verified_health(&self, _: &mut OutsideTx) -> Result<Value> {
		Ok(json!({"verified":true,"image":"runner","instance":"replacement"}))
	}
	async fn request(
		&self,
		outside: &mut OutsideTx,
		method: &str,
		path: &str,
		body: Option<Value>,
	) -> Result<Value> {
		assert_eq!(method, "GET");
		self.client
			.request(outside, method, path, body.as_ref())
			.await
	}
	async fn update_checked(
		&self,
		_: &mut OutsideTx,
		expected: &Record,
		record: &mut Record,
		output: Option<(Box<dyn StagedText>, u64, String)>,
	) -> Result<()> {
		assert!(output.is_none());
		let mut stored = self.record.lock().unwrap();
		assert_eq!(stored.data, expected.data);
		*stored = record.clone();
		Ok(())
	}
	fn stage_text(&self) -> Result<Box<dyn StagedText>> {
		unreachable!()
	}
	async fn read_checked_chunk(
		&self,
		_: &mut OutsideTx,
		_: &Record,
		_: &MountedFile,
		_: u64,
	) -> Result<Vec<u8>> {
		unreachable!()
	}
	async fn active(&self, _: &mut OutsideTx, _: Uuid) -> Result<Vec<Uuid>> {
		unreachable!()
	}
	async fn receipts(&self, _: &mut OutsideTx, _: Uuid) -> Result<Vec<(Uuid, Value)>> {
		unreachable!()
	}
	async fn acknowledge(&self, _: &mut OutsideTx, _: Uuid) -> Result<()> {
		unreachable!()
	}
}

#[tokio::test]
async fn a_replaced_runner_must_confirm_absence_before_a_sent_legacy_reference_is_requeued() {
	let refusal = |name: &str| {
		let case = shared_refusals()
			.into_iter()
			.find(|case| case["scenario"] == name)
			.unwrap();
		(
			StatusCode::from_u16(case["status"].as_u64().unwrap() as u16).unwrap(),
			Json(case["body"].clone()),
		)
	};
	let path = shared_refusals()
		.into_iter()
		.find(|case| case["scenario"] == "document_job_legacy")
		.unwrap()["path"]
		.as_str()
		.unwrap()
		.to_owned();
	let replies = Arc::new(Mutex::new(
		[
			refusal("document_job_legacy"),
			(StatusCode::OK, Json(json!({"status":"absent"}))),
			refusal("document_job_unknown"),
		]
		.into_iter(),
	));
	let app = Router::new().route(
		&path,
		get(move || {
			let reply = replies.lock().unwrap().next().unwrap();
			async move { reply }
		}),
	);
	let (_server, client, _keys) = serve(app).await;
	let id = Uuid::new_v4();
	let data = json!({
		"instance":"old","operation_id":path.rsplit('/').next().unwrap(),
		"dispatch_pending":false,"extraction_sent":true,
		"original":{"file_id":Uuid::new_v4(),"path":"book.pdf","size":12,"digest":"a".repeat(64),
			"scope":"references","media_type":"application/pdf","provenance":{}}
	});
	let repository = LegacyReference {
		client,
		record: Mutex::new(Record {
			id,
			tenant: "acme".into(),
			owner: "alice".into(),
			area_id: None,
			kind: "reference".into(),
			state: "extracting".into(),
			revision: 1,
			data: data.clone(),
			expires_at: None,
		}),
	};
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			for expected in [Some(ExecutionPodErrorCode::PodUnavailable), None] {
				let error = drive(outside, &repository, id).await.unwrap_err();
				assert_eq!(error.runner_code(), expected.as_ref());
				let stored = repository.snapshot(outside, id).await.unwrap();
				assert_eq!(stored.state, "extracting");
				assert_eq!(stored.data, data);
			}
			drive(outside, &repository, id).await.unwrap();
			let stored = repository.snapshot(outside, id).await.unwrap();
			assert_eq!(stored.state, "extracting");
			assert_eq!(stored.data["original"], data["original"]);
			assert_eq!(stored.data["extraction_losses"], 1);
			assert!(stored.data["instance"].is_null());
			Uuid::parse_str(stored.data["operation_id"].as_str().unwrap()).unwrap();
			assert_ne!(stored.data["operation_id"], data["operation_id"]);
		},
	))
	.await;
}
