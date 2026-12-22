//! PostgreSQL integration tests for Pilot Gate `OutsideTx` consumer-authority
//! verification, `ConfirmedDigestMismatch` taint, zero-taint `Unverifiable`
//! bounded Intervention escalation, a person's waiver, #1342 `reference_only`
//! delivery & idempotent retry, and #1344 immutable deliverable resolution
//! (ADR 0253 Sections 4 & 6).

use super::*;
use crate::apps::{
	execution::{
		models::{
			RunInput,
			subnode_journal::{Append, Stream},
		},
		test_database::{DatabaseFixture, database},
	},
	workspaces::{
		models::{Message as MessageRecord, NewMessage, Publisher},
		repositories::{lineage, topology::test_fixtures::FixtureEnv},
	},
};
use aidash_domain::{
	provenance::Audience,
	settlement::{
		AttemptEnd, AttemptId, BoundaryFailure, ContextFailureCode, DeliverableBinding,
		DeliverableId, DeliverableKind, NonEmptyReason, PilotDelivery, PilotEndpoints,
		PilotGateConfig, PilotGateInput, PilotInterventionReason, PilotVerificationOutcome,
		ProducedDeliverable, QueueAdmissionDecision, QueueId, Sha256Digest, TaintTrigger,
		UnverifiableReason, VerificationAuthority,
	},
	topology::{
		QueueItemSpec,
		journal::{Change, Command},
		work_queue::delivery::{Delivery, Destination},
	},
};
use chrono::{Duration, Utc};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use rstest::rstest;
use serde_json::json;
use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
};
use uuid::Uuid;

struct ScriptedReader {
	outcome: PilotReadOutcome,
	saw_no_tx: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl ConsumerAuthorityReader for ScriptedReader {
	async fn read_under_consumer_authority(
		&self,
		_deliverable_id: DeliverableId,
		_authority: &VerificationAuthority,
		_destination: &str,
	) -> PilotReadOutcome {
		provider_io::require_no_transaction("scripted consumer read");
		self.saw_no_tx.store(true, Ordering::SeqCst);
		self.outcome.clone()
	}
}

fn test_federation(store: Store) -> Federation {
	let deployment = aidash_domain::nodes::DeploymentId::parse("aidash://topology-test").unwrap();
	let registry = crate::registry::Registry::new(store.pool.clone(), &deployment).unwrap();
	let config = crate::config::Config {
		smtp: None,
		scratch_policy: Default::default(),
		egress_prices: Default::default(),
		credential_max_seconds: 90 * 24 * 60 * 60,
		deployment,
		endpoint: "http://localhost:8080".into(),
		database_url: "postgres://localhost/test".into(),
		nats_url: "nats://localhost:4222".into(),
		web_dir: "web/dist".into(),
		lease_seconds: 30,
		tenancy: aidash_domain::identity::tenancy::TenancyRules::of(
			aidash_domain::offering::Offering::SelfHosted,
		),
		demo_data: false,
		oidc: None,
		sign_in: None,
		marketplace: crate::config::marketplace::MarketplaceSettings {
			endpoint: None,
			connections: Vec::new(),
			poll_seconds: 60,
		},
		common_auth: None,
		common_issuers: None,
		federation: true,
		deployment_key: None,
		tier_limits: std::sync::Arc::new(aidash_application::ports::nodes::NoTierLimits),
		preview: None,
		dashboard_origin: "http://localhost:3000".into(),
		transaction_seed_key: [7; 32],
		upload_expiry_seconds: 86_400,
	};
	Federation {
		sandbox: Default::default(),
		store,
		registry,
		config,
		client: reqwest::Client::new(),
		notify: std::sync::Arc::new(tokio::sync::Notify::new()),
	}
}

fn queue_doc_json(items: usize) -> serde_json::Value {
	let specs: Vec<_> = (1..=items)
		.map(|i| {
			json!({
				"item_id": format!("item-{i:04}"),
				"instruction": format!("Process item {i}")
			})
		})
		.collect();
	json!({
		"participants": [
			{"id": "worker", "agent": "research@1.0.0", "why": "Produces deliverable"},
			{"id": "collector", "agent": "research@1.0.0", "why": "Verifies and collects deliverable"}
		],
		"threads": [
			{"id": "exit", "participants": ["worker", "collector"], "writers": ["worker", "collector"], "ask": [], "pass": [["worker", "collector"]], "why": "Worker passes to collector."},
			{"id": "entry", "participants": ["worker", "collector"], "writers": ["worker", "collector"], "ask": [], "pass": [["collector", "worker"]], "back": [{"pair": ["collector", "worker"], "rounds": 1}], "why": "Collector feeds queue."}
		],
		"load_balancing": [{
			"queue": "bulk-ocr",
			"members": ["worker"],
			"source": {"items": specs},
			"completion_criteria": "Verified output",
			"why": "Pilot gate test queue"
		}],
		"entry_points": ["worker"],
		"exit_points": ["collector"],
		"why_entry_exit": "Worker outputs flow to collector."
	})
}

struct PilotCard {
	federation: Federation,
	card_thread: Uuid,
	root_task: Uuid,
	deliverable_id: DeliverableId,
	digest: Sha256Digest,
	delivery_id: Uuid,
}

impl PilotCard {
	fn request(&self, now: chrono::DateTime<Utc>) -> PilotVerificationRequest {
		PilotVerificationRequest {
			root_thread_id: self.card_thread,
			queue_name: "bulk-ocr".into(),
			delivery_ref: Some(self.delivery_id),
			authority: VerificationAuthority::IntendedConsumerRole {
				role: "collector".into(),
			},
			now,
		}
	}
}

/// A queue above the threshold whose first item is the pilot sample, has
/// succeeded, and has one delivered result that nobody has read yet.
async fn seed_pilot_card(env: &FixtureEnv, bytes: &[u8], item_count: usize) -> PilotCard {
	let mut tx = env.begin().await;
	let (card_thread, root_run) = env.seed_conducted_card(&mut tx, "Pilot Gate").await;
	let root_task = root_run.task_id;
	let doc_json = queue_doc_json(item_count);
	env.seed_saved_topology(&mut tx, card_thread, root_run.id, &doc_json, None)
		.await;

	let items: Vec<QueueItemSpec> = (1..=item_count)
		.map(|i| QueueItemSpec {
			item_id: format!("item-{i:04}"),
			instruction: format!("Process item {i}"),
			inputs: vec![],
			completion_criteria: None,
			evidence_requirements: vec![],
		})
		.collect();
	let stream = Stream {
		tenant: env.tenant.clone(),
		node: env.node.as_str().into(),
		card: card_thread,
		subnode: card_thread,
	};
	let now = Utc::now();
	let command = |expected_sequence, dedup_key: &str, change| Command {
		sender_task: None,
		expected_sequence,
		cause: None,
		dedup_key: dedup_key.into(),
		trace_id: card_thread,
		at: now,
		change,
	};
	let res = stream
		.append(
			tx.as_mut(),
			command(
				1,
				"pilot-seed:enqueue",
				Change::Enqueued {
					queue: "bulk-ocr".into(),
					waiter: None,
					wave: Some("wave-1".into()),
					items,
				},
			),
			None,
		)
		.await
		.unwrap();
	assert!(matches!(
		res,
		Append::Written(ref ev, _, _) if !matches!(ev.change, Change::Refused(_))
	));

	// Register the produced Deliverable with its expected SHA-256 digest.
	let deliverable_id = DeliverableId::new();
	let digest = sha256_digest(bytes).unwrap();
	let attempt_id = AttemptId::new();
	let produced = ProducedDeliverable::new(
		deliverable_id,
		attempt_id,
		"worker",
		DeliverableKind::DriveFile,
		Some(digest.clone()),
		Some(bytes.len() as u64),
	)
	.unwrap();
	lineage::record_produced_in(tx.as_mut(), &env.tenant, root_task, &produced)
		.await
		.unwrap();

	let gate = QueueId::new(env.tenant.clone(), card_thread, "bulk-ocr").unwrap();
	let mut queue = super::super::super::journal::read(tx.as_mut(), card_thread)
		.await
		.unwrap()
		.unwrap()
		.state
		.queues["bulk-ocr"]
		.state
		.clone();
	let mut events = Vec::new();
	for input in [
		PilotGateInput::Activate {
			config: PilotGateConfig {
				bulk_threshold: 10,
				max_repair_attempts: 2,
				unverifiable_deadline_secs: 60,
			},
			endpoints: PilotEndpoints::new("worker", "collector", "tools-v1", "drive://out")
				.unwrap(),
		},
		PilotGateInput::WaveAccepted {
			wave: "wave-1".into(),
			items: item_count as u32,
		},
		PilotGateInput::AttemptStarted {
			item_id: "item-0001".into(),
			attempt_id,
		},
		PilotGateInput::AttemptEnded {
			item_id: "item-0001".into(),
			attempt_id,
			end: AttemptEnd::Succeeded,
		},
		PilotGateInput::DeliveryRecorded(PilotDelivery {
			item_id: "item-0001".into(),
			attempt_id,
			deliverable_id,
			delivery_version: 0,
			digest: digest.clone(),
		}),
	] {
		let step = queue.decide_pilot(&gate, &input, now).unwrap();
		queue.record_pilot(&gate, &step).unwrap();
		events.extend(step);
	}
	let res = stream
		.append(
			tx.as_mut(),
			command(
				2,
				"pilot-seed:gate",
				Change::PilotGateRecorded {
					queue: "bulk-ocr".into(),
					gate,
					events,
				},
			),
			None,
		)
		.await
		.unwrap();
	assert!(matches!(
		res,
		Append::Written(ref ev, _, _) if !matches!(ev.change, Change::Refused(_))
	));

	let mut state = super::super::super::journal::read(tx.as_mut(), card_thread)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(
		state.state.queues["bulk-ocr"].state.pilot_gate, queue.pilot_gate,
		"replaying the journal reaches the decided state"
	);
	state.runtime.conductor = Some(root_run.id);

	// Attach one delivered WorkQueueDelivery on item-0001 so verification binds directly without a wave manifest.
	let delivery_id = Uuid::new_v4();
	state
		.runtime
		.queues
		.get_mut("bulk-ocr")
		.unwrap()
		.ensure_execution_with_progress(
			"item-0001",
			|| super::super::ItemExecution::new("item-0001", 1, BTreeSet::from(["worker".into()])),
			|prog| {
				let mut d = Delivery::new("collector".into(), None);
				d.destination = Destination::Member {
					task: root_task,
					message: Uuid::new_v4(),
				};
				prog.deliveries.insert(delivery_id, d);
			},
		);
	persist_state_in_tx(tx.as_mut(), card_thread, &mut state)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	PilotCard {
		federation: test_federation(env.store.clone()),
		card_thread,
		root_task,
		deliverable_id,
		digest,
		delivery_id,
	}
}

#[rstest]
#[tokio::test]
async fn outside_tx_consumer_verification_clears_pilot_mismatch_taints_and_unverifiable_escalates(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	// Run on a 16 MiB stack to avoid debug-mode stack overflow in nested async verification futures
	// (matching journal_hybrid_cache.rs / tool_batches.rs).
	std::thread::Builder::new()
		.stack_size(16 * 1024 * 1024)
		.spawn(move || {
			tokio::runtime::Builder::new_current_thread()
				.enable_all()
				.build()
				.unwrap()
				.block_on(async move {
					let env = FixtureEnv::new(&database, "pilot-outside-tx").await;
					let expected_bytes = b"pilot deliverable body";
					let now = Utc::now();
					let saw_no_tx = Arc::new(AtomicBool::new(false));
					let unverifiable_reader = ScriptedReader {
						outcome: PilotReadOutcome::Unverifiable {
							reason: UnverifiableReason::PermissionPending,
							detail: "ACL propagation pending".into(),
						},
						saw_no_tx: saw_no_tx.clone(),
					};
					let ok_reader = ScriptedReader {
						outcome: PilotReadOutcome::Bytes(expected_bytes.to_vec()),
						saw_no_tx: Arc::new(AtomicBool::new(false)),
					};

					// 1. A transient Unverifiable creates no taint, and the next check may still pass.
					let card = seed_pilot_card(&env, expected_bytes, 15).await;
					let first = verify_pilot_delivery_outside_tx(
						&card.federation,
						&env.bob,
						&card.request(now),
						&unverifiable_reader,
					)
					.await
					.unwrap();
					assert!(saw_no_tx.load(Ordering::SeqCst));
					assert!(matches!(
						first,
						PilotVerificationStepResult::Unverifiable {
							reason: UnverifiableReason::PermissionPending,
							deadline_at: Some(_),
							intervention: None,
						}
					));
					assert!(taints(&env, &card).await.is_empty());
					let verified = verify_pilot_delivery_outside_tx(
						&card.federation,
						&env.bob,
						&card.request(now + Duration::seconds(1)),
						&ok_reader,
					)
					.await
					.unwrap();
					assert!(matches!(
						verified,
						PilotVerificationStepResult::Verified { .. }
					));
					{
						let mut tx = env.begin().await;
						let refs = lineage::resolve_settled_deliverable_refs_in(
							tx.as_mut(),
							&env.tenant,
							card.root_task,
							&[card.deliverable_id],
							None,
						)
						.await
						.unwrap();
						assert_eq!(refs.len(), 1);
						assert!(
							refs[0]
								.bindings
								.iter()
								.any(|b| matches!(b, DeliverableBinding::ConsumerVerified { .. }))
						);
						assert!(
							refs[0]
								.bindings
								.iter()
								.any(|b| matches!(b, DeliverableBinding::WorkQueueDelivery { .. }))
						);
					}
					{
						let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
						let saved = super::super::super::saved(&mut access, card.card_thread)
							.await
							.unwrap()
							.unwrap();
						let q = &saved.runtime.queues["bulk-ocr"].state;
						assert!(matches!(
							q.pilot_gate.as_ref().and_then(PilotGate::verification),
							Some(PilotVerificationOutcome::Verified { .. })
						));
						assert!(matches!(
							q.pilot_admission("item-0002", now),
							Some(QueueAdmissionDecision::Admit(_))
						));
						access.finish(Ok::<(), Error>(())).await.unwrap();
					}
					// A verified queue has no check to start.
					let again = verify_pilot_delivery_outside_tx(
						&card.federation,
						&env.bob,
						&card.request(now + Duration::seconds(2)),
						&ok_reader,
					)
					.await
					.unwrap();
					assert_eq!(again, PilotVerificationStepResult::Stale);

					// 2. The deadline of the first unverifiable check raises an Intervention.
					let card = seed_pilot_card(&env, expected_bytes, 15).await;
					for (seconds, expected) in [
						(0, None),
						(
							60,
							Some(PilotInterventionReason::UnverifiableDeadlineExceeded),
						),
					] {
						let step = verify_pilot_delivery_outside_tx(
							&card.federation,
							&env.bob,
							&card.request(now + Duration::seconds(seconds)),
							&unverifiable_reader,
						)
						.await
						.unwrap();
						let PilotVerificationStepResult::Unverifiable { intervention, .. } = step
						else {
							panic!("expected an unverifiable step, got {step:?}");
						};
						assert_eq!(intervention, expected);
					}
					assert!(taints(&env, &card).await.is_empty());

					// 3. A confirmed digest mismatch taints the Deliverable and ends the sample.
					let card = seed_pilot_card(&env, expected_bytes, 15).await;
					let mismatch_reader = ScriptedReader {
						outcome: PilotReadOutcome::Bytes(b"corrupted bytes".to_vec()),
						saw_no_tx: Arc::new(AtomicBool::new(false)),
					};
					let mismatch = verify_pilot_delivery_outside_tx(
						&card.federation,
						&env.bob,
						&card.request(now),
						&mismatch_reader,
					)
					.await
					.unwrap();
					assert_eq!(
						mismatch,
						PilotVerificationStepResult::RepairableFailure {
							attempts: 1,
							taint_recorded: true,
							intervention: None,
						}
					);
					let recorded = taints(&env, &card).await;
					assert_eq!(recorded.len(), 1);
					assert!(matches!(
						&recorded[0],
						TaintTrigger::ConfirmedDigestMismatch { expected, .. } if *expected == card.digest
					));
					// The next sample has not run yet, so there is nothing to read.
					let next = verify_pilot_delivery_outside_tx(
						&card.federation,
						&env.bob,
						&card.request(now + Duration::seconds(1)),
						&mismatch_reader,
					)
					.await
					.unwrap();
					assert_eq!(next, PilotVerificationStepResult::Stale);
				});
		})
		.unwrap()
		.join()
		.unwrap();
}

async fn taints(env: &FixtureEnv, card: &PilotCard) -> Vec<TaintTrigger> {
	let mut tx = env.begin().await;
	lineage::load_graph_in(tx.as_mut(), &env.tenant, card.root_task)
		.await
		.unwrap()
		.taints()
		.values()
		.map(|taint| taint.trigger.clone())
		.collect()
}

#[rstest]
#[tokio::test]
async fn a_waiver_needs_the_gate_state_the_person_saw(#[future] database: DatabaseFixture) {
	let database = database.await;
	// Run on a 16 MiB stack to avoid debug-mode stack overflow in nested async waiver futures.
	std::thread::Builder::new()
		.stack_size(16 * 1024 * 1024)
		.spawn(move || {
			tokio::runtime::Builder::new_current_thread()
				.enable_all()
				.build()
				.unwrap()
				.block_on(async move {
					let env = FixtureEnv::new(&database, "pilot-waive").await;
					let card = seed_pilot_card(&env, b"data", 15).await;
					let epoch = verification(&env, &card).await.1;

					let stale = decide_as_person(
						&card.federation,
						Actor::Subject(env.alice.clone()),
						card.card_thread,
						"bulk-ocr",
						epoch + 1,
						&Decision::parse("waive", "Waiver for another state").unwrap(),
					)
					.await;
					assert!(matches!(stale, Err(Error::Conflict(_))), "{stale:?}");

					decide_as_person(
						&card.federation,
						Actor::Subject(env.alice.clone()),
						card.card_thread,
						"bulk-ocr",
						epoch,
						&Decision::parse("waive", "Explicit operator waiver").unwrap(),
					)
					.await
					.unwrap();
					assert!(matches!(
						verification(&env, &card).await.0,
						Some(PilotVerificationOutcome::ExplicitWaiver { waived_by, .. })
							if waived_by == "alice"
					));
				});
		})
		.unwrap()
		.join()
		.unwrap();
}

async fn verification(
	env: &FixtureEnv,
	card: &PilotCard,
) -> (Option<PilotVerificationOutcome>, u64) {
	let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
	let saved = super::super::super::saved(&mut access, card.card_thread)
		.await
		.unwrap()
		.unwrap();
	let gate = saved.runtime.queues["bulk-ocr"]
		.state
		.pilot_gate
		.clone()
		.unwrap();
	access.finish(Ok::<(), Error>(())).await.unwrap();
	(gate.verification(), gate.epoch().unwrap())
}

#[rstest]
#[tokio::test]
async fn conducted_hub_near_budget_stores_reference_only_idempotently_and_maps_recipient_limit(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "handoff-1342").await;
	let mut tx = env.begin().await;
	let (card_thread, hub_run) = env.seed_conducted_card(&mut tx, "Hub Ledger").await;

	// Publish an authorized note from a spoke into the hub Thread.
	let content = "Authorized spoke report: ".to_owned() + &"findings ".repeat(40);
	let message = MessageRecord::publish_message(
		tx.as_mut(),
		NewMessage {
			thread: card_thread,
			sender: "spoke-worker",
			content: &content,
			key: Some("spoke-note-1"),
			publisher: Publisher::System,
			cause: None,
		},
		Audience::Run(hub_run.id),
	)
	.await
	.unwrap();

	let ref_tokens =
		crate::apps::execution::services::input_ledger::reference_size(&message.sender, message.id);
	let full_tokens = crate::apps::execution::services::input_ledger::input_size(
		&message.sender,
		&message.content,
	);
	assert!(full_tokens > ref_tokens);
	let near_limit = ref_tokens;

	// First delivery falls back to reference_only without creating any Thread Attachment spillover.
	RunInput::team_message(
		tx.as_mut(),
		env.node.as_str(),
		hub_run.id,
		&message,
		"team:spoke-note-1",
		near_limit,
	)
	.await
	.unwrap();

	// Idempotent redelivery succeeds without duplicating rows.
	RunInput::team_message(
		tx.as_mut(),
		env.node.as_str(),
		hub_run.id,
		&message,
		"team:spoke-note-1",
		near_limit,
	)
	.await
	.unwrap();

	let inputs = RunInput::for_run(tx.as_mut(), hub_run.id).await.unwrap();
	assert_eq!(inputs.len(), 1);
	assert!(inputs[0].reference_only);
	assert_eq!(inputs[0].message_id, Some(message.id));

	// Recipient can still read the full message content back directly from messages.
	let stored_content: String = native::query_scalar(
		&Query::select()
			.column(Alias::new("content"))
			.from(Alias::new("messages"))
			.and_where(Expr::col("id").eq(Expr::value(message.id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(tx.as_mut())
	.await
	.unwrap();
	assert_eq!(stored_content, content);

	// Completely full recipient (cannot fit even the reference token footprint) returns typed RecipientInputLimit.
	let second_message = MessageRecord::publish_message(
		tx.as_mut(),
		NewMessage {
			thread: card_thread,
			sender: "spoke-worker",
			content: "Second authorized note",
			key: Some("spoke-note-2"),
			publisher: Publisher::System,
			cause: None,
		},
		Audience::Run(hub_run.id),
	)
	.await
	.unwrap();
	let err = RunInput::team_message(
		tx.as_mut(),
		env.node.as_str(),
		hub_run.id,
		&second_message,
		"team:spoke-note-2",
		ref_tokens.saturating_sub(1),
	)
	.await
	.expect_err("limit below reference footprint must fail");
	assert!(matches!(err, Error::RecipientInputLimit(_)), "{err:?}");
	let app_err: aidash_application::Error = err.into();
	assert_eq!(
		aidash_application::settlement_mappers::map_application_error(&app_err),
		BoundaryFailure::Context(ContextFailureCode::RecipientInputLimit)
	);
}

#[rstest]
#[tokio::test]
async fn drive_consumer_authority_reader_handles_missing_and_authorized_files(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	std::thread::Builder::new()
		.stack_size(16 * 1024 * 1024)
		.spawn(move || {
			tokio::runtime::Builder::new_current_thread()
				.enable_all()
				.build()
				.unwrap()
				.block_on(async move {
					use aidash_application::ports::blob_store::BlobStore as _;
					use aidash_integrations::blob_store::LocalBlobStore;
					use reinhardt::db::{
						backends::TransactionExecutor as _, orm::execution::convert_values,
					};

					let mut env = FixtureEnv::new(&database, "pilot-drive-reader").await;
					let tempdir = tempfile::tempdir().unwrap();
					let blobs = Arc::new(LocalBlobStore::new(tempdir.path()).unwrap());
					env.store.capabilities = env
						.store
						.capabilities
						.clone()
						.with_blob_store(blobs.clone());

					let expected_bytes = b"authorized drive deliverable bytes";
					let streamed = blobs
						.put_stream(
							&env.tenant,
							Box::pin(std::io::Cursor::new(expected_bytes.to_vec())),
						)
						.await
						.unwrap();
					assert_eq!(streamed.size, expected_bytes.len() as u64);

					let missing_card = seed_pilot_card(&env, expected_bytes, 15).await;
					let card = seed_pilot_card(&env, expected_bytes, 15).await;

					// Reuse the tenant Node's Drive (created on tenant setup) or insert one,
					// seed a version with no run_id (so consumer read passes producer_readable),
					// and add "out/result.txt" while leaving "out/missing.txt" absent.
					let now = Utc::now();
					let mut tx = env.begin().await;
					use crate::apps::drives::models::DrivesRow;
					use reinhardt::db::orm::Model as _;
					let (drive_id, version) = match DrivesRow::objects()
						.filter(DrivesRow::field_tenant().eq(env.tenant.clone()))
						.filter(DrivesRow::field_node().eq(env.node.as_str().to_owned()))
						.all_with_executor(tx.as_mut())
						.await
						.unwrap()
						.pop()
					{
						Some(row) => {
							let next_version = row.head + 1;
							let (sql, values) = Query::update()
								.table(Alias::new("drives"))
								.value_expr(Alias::new("closed"), Expr::value(false))
								.value_expr(Alias::new("head"), Expr::value(next_version))
								.and_where(Expr::col("tenant").eq(env.tenant.as_str()))
								.and_where(Expr::col("id").eq(Expr::value(row.id)))
								.build(PostgresQueryBuilder);
							tx.execute(&sql, convert_values(values)).await.unwrap();
							(row.id, next_version)
						}
						None => {
							let id = Uuid::new_v4();
							let (sql, values) = Query::insert()
								.into_table(Alias::new("drives"))
								.columns(["id", "tenant", "node", "closed", "head"].map(Alias::new))
								.values_panic([
									reinhardt::query::Value::from(id),
									env.tenant.clone().into(),
									env.node.as_str().into(),
									false.into(),
									1_i64.into(),
								])
								.build(PostgresQueryBuilder);
							tx.execute(&sql, convert_values(values)).await.unwrap();
							(id, 1_i64)
						}
					};
					let (sql, values) = Query::insert()
						.into_table(Alias::new("drive_versions"))
						.columns(
							[
								"id",
								"tenant",
								"drive_id",
								"version",
								"author",
								"created_at",
								"change_count",
							]
							.map(Alias::new),
						)
						.values_panic([
							reinhardt::query::Value::from(Uuid::new_v4()),
							env.tenant.clone().into(),
							drive_id.into(),
							version.into(),
							"alice".into(),
							now.into(),
							1_i64.into(),
						])
						.build(PostgresQueryBuilder);
					tx.execute(&sql, convert_values(values)).await.unwrap();
					let (sql, values) = Query::insert()
						.into_table(Alias::new("core_blobs"))
						.columns(["tenant", "digest", "size"].map(Alias::new))
						.values_panic([
							reinhardt::query::Value::from(env.tenant.clone()),
							streamed.digest.to_string().into(),
							(expected_bytes.len() as i64).into(),
						])
						.build(PostgresQueryBuilder);
					tx.execute(&sql, convert_values(values)).await.unwrap();
					let (sql, values) = Query::insert()
						.into_table(Alias::new("drive_entries"))
						.columns(
							[
								"id",
								"tenant",
								"drive_id",
								"path",
								"digest",
								"size",
								"media_type",
								"added_in_version",
								"indexed",
							]
							.map(Alias::new),
						)
						.values_panic([
							reinhardt::query::Value::from(Uuid::new_v4()),
							env.tenant.clone().into(),
							drive_id.into(),
							"out/result.txt".into(),
							streamed.digest.to_string().into(),
							(expected_bytes.len() as i64).into(),
							"text/plain".into(),
							version.into(),
							false.into(),
						])
						.build(PostgresQueryBuilder);
					tx.execute(&sql, convert_values(values)).await.unwrap();
					tx.commit().await.unwrap();

					// 1. Missing Drive path -> MissingExpectedOutput -> RepairableFailure (no taint).
					let missing_reader = DriveConsumerAuthorityReader::new(
						env.store.clone(),
						env.bob.clone(),
						env.node.clone(),
						"out/missing.txt",
						Some(version),
					);
					let missing = verify_pilot_delivery_outside_tx(
						&missing_card.federation,
						&env.bob,
						&missing_card.request(now),
						&missing_reader,
					)
					.await
					.unwrap();
					assert_eq!(
						missing,
						PilotVerificationStepResult::RepairableFailure {
							attempts: 1,
							taint_recorded: false,
							intervention: None,
						}
					);
					assert!(
						taints(&env, &missing_card).await.is_empty(),
						"MissingExpectedOutput must not record Deliverable Taint"
					);

					// 2. Authorized Drive file read -> Bytes -> Verified with ConsumerVerified binding.
					let ok_reader = DriveConsumerAuthorityReader::new(
						env.store.clone(),
						env.bob.clone(),
						env.node.clone(),
						"out/result.txt",
						Some(version),
					);
					let verified = verify_pilot_delivery_outside_tx(
						&card.federation,
						&env.bob,
						&card.request(now + Duration::seconds(1)),
						&ok_reader,
					)
					.await
					.unwrap();
					assert!(matches!(
						verified,
						PilotVerificationStepResult::Verified { .. }
					));
				});
		})
		.unwrap()
		.join()
		.unwrap();
}
