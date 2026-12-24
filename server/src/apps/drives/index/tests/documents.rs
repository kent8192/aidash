//! Exercise the private download, paid dispatch and final cache as one path.
use super::*;
use crate::database::test_root;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reinhardt_test::msw::{InterceptedRequest, MockResponse, MockServiceWorker, UrlMatcher, rest};

struct Documents {
	_tls: aidash_integrations::runner::fixture::Fixture,
	_worker: MockServiceWorker,
	events: Arc<Mutex<Vec<&'static str>>>,
}

impl Documents {
	async fn start(f: &mut Fixture, corrupt: bool) -> Self {
		let worker = MockServiceWorker::new();
		let events = Arc::new(Mutex::new(Vec::new()));
		let profile = &f.store.capabilities.0;
		let image = format!("sandbox@sha256:{}", "a".repeat(64));
		let health = json!({
			"protocol":"aidash-runner/1", "verified":true, "image":image, "runtime_class":"fixture",
			"probe":{"resources":{"cpu":profile.cpu,"memory_bytes":profile.memory_bytes,
			"swap_bytes":0,"processes":profile.processes,"working_bytes":profile.working_bytes,
			"temporary_bytes":profile.temporary_bytes}}
		});
		worker.handle(
			rest::get("/v1/health")
				.respond_with(move |_: &InterceptedRequest| MockResponse::json(health.clone())),
		);
		// Two overlapping passages. Serve a terminal response to each new
		// operation, as when a one-shot operation finishes before the POST returns.
		let text = format!("{}{}", "a".repeat(1800), "b".repeat(500));
		let digest = format!("{:x}", sha2::Sha256::digest(text.as_bytes()));
		let size = text.len();
		let declared = digest.clone();
		worker.handle(rest::get("/v2/document-jobs/limits").respond_with(
			|_: &InterceptedRequest| {
				MockResponse::json(json!({"output_bytes": 8_388_608, "disk_bytes": 16_777_216}))
			},
		));
		let log = events.clone();
		worker.handle(rest::post("/v2/document-jobs").respond_with(
			move |request: &InterceptedRequest| {
				let input = request.body_json::<Value>().unwrap();
				assert_eq!(input["usage_tenant"], TENANT);
				assert_eq!(input["release_on_ack"], true);
				let (operation, summary, files) = if input["operation"]["mode"] == "count" {
					("count", json!({"state":"counted","units":1}), json!([]))
				} else {
					(
						"extract",
						json!({"state":"ready","output":"extracted.txt","bytes":size,"page_count":1}),
						json!([{"path":"extracted.txt","size":size,"object_id":digest,"digest":digest}]),
					)
				};
				log.lock().unwrap().push(operation);
				MockResponse::json(
					json!({"profile":"document","operation_id":input["operation_id"],
				"status":"completed","termination_confirmed":true,"writer_frozen":false,
				"acknowledged":false,"result_digest":"proof",
				"stdout":STANDARD.encode(summary.to_string()),"truncated":false,"files":files}),
				)
			},
		));
		let log = events.clone();
		let mut bytes = text.into_bytes();
		if corrupt {
			bytes[0] = b'x';
		}
		worker.handle(
			rest::get(UrlMatcher::regex(r"^/v2/document-jobs/[0-9a-f-]+/files/")).respond_with(
				move |_: &InterceptedRequest| {
					log.lock().unwrap().push("download");
					MockResponse::json(json!({"offset":0,"size":size,"digest":declared,
					"data":STANDARD.encode(&bytes)}))
				},
			),
		);
		let log = events.clone();
		worker.handle(
			rest::post(UrlMatcher::regex(r"^/v2/document-jobs/[0-9a-f-]+/ack$")).respond_with(
				move |request: &InterceptedRequest| {
					let proof = request.body_json::<Value>().unwrap();
					assert_eq!(proof["result_digest"], "proof");
					log.lock().unwrap().push("ack");
					MockResponse::json(json!({"acknowledged": true}))
				},
			),
		);
		worker.start().await;
		let tls = aidash_integrations::runner::fixture::Fixture::new(&worker.url()).await;
		f.store.capabilities = f.store.capabilities.clone().with_runner_tls(tls.tls());
		let profile = Arc::make_mut(&mut f.store.capabilities.0);
		profile.admission = true;
		profile.runner = Some(
			serde_json::from_value(json!({
				"endpoint":tls.endpoint,"image":image,"runtime_class":"fixture","namespace":"fixture"
			}))
			.unwrap(),
		);
		Self {
			_tls: tls,
			_worker: worker,
			events,
		}
	}
}

impl Fixture {
	async fn document(&self) -> Pending {
		let mut access = self.access("alice").await;
		let (drive, grant) = db::drive(&mut access, &NodeName::derived(TENANT), true)
			.await
			.unwrap();
		let mut change = self
			.put(&mut access, "book.pdf".into(), "%PDF-1.7 fixture".into())
			.await;
		let Change::Put { media_type, .. } = &mut change else {
			unreachable!()
		};
		*media_type = "application/pdf".into();
		self.commit_files(access, drive, grant, vec![change]).await
	}
}

#[derive(Debug, Clone, Copy)]
enum Outcome {
	Corrupt,
	Revoke,
	Replace,
	Retry,
}

#[rstest::rstest]
#[case::corrupt(Outcome::Corrupt)]
#[case::revoked(Outcome::Revoke)]
#[case::model_replaced(Outcome::Replace)]
#[case::lost_reply(Outcome::Retry)]
#[tokio::test]
async fn drive_document_is_released_before_estimation_and_paid_admission(
	#[case] outcome: Outcome,
	#[from(test_database::database)] database: test_database::DatabaseFuture,
) {
	let (provider, log) = provider_losing_reply(2).await;
	let mut f = Fixture::new(database.await, &provider.url).await;
	let runner = Documents::start(&mut f, matches!(outcome, Outcome::Corrupt)).await;
	let request = f.document().await;
	let plan = f.claim(&request).await;
	let tenant = TenancyScope::tenant(TENANT).unwrap();
	let mut tx = f.store.pool.begin(&tenant).await.unwrap();
	let (_, embedding) = config(tx.as_mut(), TENANT).await.unwrap();
	tx.commit().await.unwrap();
	let prepared = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			prepare_all(
				&f.store,
				outside,
				TENANT,
				&plan.claim,
				plan.missing,
				&embedding,
			)
			.await
		},
	))
	.await;
	let one_read = ["count", "ack", "extract", "download", "ack"];
	assert_eq!(runner.events.lock().unwrap().as_slice(), &one_read);
	assert_idle(&f.store).await;
	if matches!(outcome, Outcome::Corrupt) {
		assert!(
			matches!(prepared, Err(Error::Conflict(ref message)) if message == "EXTRACTION_OUTPUT_CHANGED")
		);
		crate::database::test_root(async |outside| {
			crate::database::test_root(outside, async |outside| {
				plan.claim.release(outside, &f.store, TENANT).await
			})
			.await
		})
		.await
		.unwrap();
		assert!(log.lock().unwrap().is_empty());
		assert!(f.records("embedding_attempts").await.is_empty());
		assert!(f.records("drive_index_parts").await.is_empty());
		assert!(f.hits("alice").await.is_empty());
		return;
	}
	let prepared = prepared.unwrap();
	assert!(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| confirmed(&f.store, outside, &request, &plan.claim, &prepared).await
		))
		.await
		.unwrap()
	);
	match outcome {
		Outcome::Revoke => {
			Authorization {
				pool: f.store.pool.clone(),
			}
			.replace(
				TENANT,
				1,
				serde_json::from_value(policy(false)).unwrap(),
				"fixture",
			)
			.await
			.unwrap();
		}
		Outcome::Replace => {
			test_root(async |outside| {
				embedding_settings_command::set(outside, &f.store.pool, TENANT, reference("2.0.0"))
					.await
			})
			.await
			.unwrap();
			test_root(async |outside| {
				crate::apps::knowledge::repositories::reembedding::sweep(outside, &f.store).await
			})
			.await
			.unwrap();
			assert_eq!(
				f.records("tenant_embedding_settings").await[0]["active"]["version"],
				"2.0.0"
			);
		}
		Outcome::Retry => {}
		Outcome::Corrupt => unreachable!(),
	}
	let result = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			populate(
				&f.store,
				outside,
				TENANT,
				&plan.claim,
				&embedding,
				&prepared,
				IndexWork::Personal(&request),
				&Arc::new(std::sync::atomic::AtomicBool::new(false)),
			)
			.await
		},
	))
	.await;
	drop(prepared);
	crate::database::test_root(async |outside| plan.claim.release(outside, &f.store, TENANT).await)
		.await
		.unwrap();
	assert!(result.is_err());
	assert_eq!(runner.events.lock().unwrap().as_slice(), &one_read);
	assert!(f.records("drive_passages").await.is_empty());
	if !matches!(outcome, Outcome::Retry) {
		assert!(log.lock().unwrap().is_empty());
		assert!(f.records("embedding_attempts").await.is_empty());
		let state = if matches!(outcome, Outcome::Revoke) {
			"access_lost"
		} else {
			"pending"
		};
		assert_eq!(f.request(request.version).await.state, state);
		return;
	}

	let first = format!("{}{}", "a".repeat(1800), "b".repeat(200));
	let last = "b".repeat(500);
	assert_eq!(*log.lock().unwrap(), [first.clone(), last.clone()]);
	let prompts = f.prompts("alice").await;
	assert_eq!(prompts.len(), 1);
	assert_eq!(prompts[0].retry.ordinal, 1);
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| process(&f.store, outside, &request).await,
	))
	.await
	.unwrap();
	assert_eq!(runner.events.lock().unwrap().as_slice(), &one_read);
	assert_eq!(log.lock().unwrap().len(), 2);
	assert!(f.hits("alice").await.is_empty());
	f.answer(
		"alice",
		request.id,
		prompts[0].retry.attempt,
		paid::Decision::Approve,
	)
	.await
	.unwrap();
	crate::database::test_root(async |outside| tick(outside, &f.store).await)
		.await
		.unwrap();
	assert_eq!(f.request(request.version).await.state, "ready");
	assert_eq!(*runner.events.lock().unwrap(), one_read.repeat(2));
	assert_eq!(
		*log.lock().unwrap(),
		[first.clone(), last.clone(), last.clone()]
	);
	let entry = f.entry(&request).await;
	let key = staging::cache_key(TARGET, &entry.file);
	let mut tx = f.store.pool.begin(&tenant).await.unwrap();
	let visible = passages(tx.as_mut(), TENANT, &entry.file.digest, &key)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(visible.len(), 2);
	assert_eq!(visible[0].body.as_deref(), Some(first.as_str()));
	assert_eq!(visible[1].body.as_deref(), Some(last.as_str()));
	assert_eq!(f.records("budget_spend").await[0]["unpriced_calls"], 3);
	assert!(f.prompts("alice").await.is_empty());
}
