//! PostgreSQL integration tests of the Pilot Gate: the consumer's own read, the
//! taint of exactly the files that changed, the deadline, what voids a proof, the
//! races between readers, dispatch and operators, and the #1342 `reference_only`
//! delivery (ADR 0253 Sections 4 and 6).

use super::*;
use crate::apps::{
	drives::models::DrivesRow,
	execution::{
		models::{
			RunInput,
			subnode_journal::{Append, Stream},
		},
		repositories::work_queue_signals,
		test_database::{DatabaseFixture, DatabaseFuture, database},
	},
	workspaces::{
		models::{Message as MessageRecord, NewMessage, Publisher},
		repositories::{
			lineage::{
				self,
				outputs::{Output, Place},
			},
			topology::test_fixtures::FixtureEnv,
		},
	},
};
use crate::database::fixture::AccessFixture as _;
use aidash_application::ports::blob_store::BlobStore as _;
use aidash_domain::coordination::call::CallRefusal;
use aidash_domain::{
	NewTask,
	provenance::Audience,
	settlement::{
		AttemptId, BoundaryFailure, ContextFailureCode, DeliverableBinding, DeliverableId,
		QueueAdmissionDecision, ReadPlaces, SpaceBaseRead, TaintTrigger,
	},
	topology::{
		ALL_PARTICIPANTS, QueueItemSpec,
		journal::{AppliedTopology, Change, Command, Outcome, ParticipantBinding},
		work_queue::delivery::{Action, Decision as RecipientDecision, Delivery},
	},
};
use aidash_integrations::blob_store::LocalBlobStore;
use chrono::Duration;
use reinhardt::{
	db::{backends::TransactionExecutor as _, orm::Model as _, orm::execution::convert_values},
	query::{Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder},
};
use rstest::rstest;
use std::{
	collections::{BTreeMap, BTreeSet},
	future::Future,
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
};

const QUEUE: &str = "bulk-ocr";
const TEXT: &str = "The page is transcribed.";

/// Debug builds need more stack for these futures than a test thread has. The
/// one runtime on the deeper thread owns the fixture, its pools and the test.
fn on_deep_stack<F>(
	database: DatabaseFuture,
	test: impl FnOnce(DatabaseFixture) -> F + Send + 'static,
) where
	F: Future<Output = ()>,
{
	let ran = std::thread::Builder::new()
		.stack_size(16 * 1024 * 1024)
		.spawn(move || {
			tokio::runtime::Builder::new_current_thread()
				.enable_all()
				.build()
				.unwrap()
				.block_on(async move { test(database.await).await });
		})
		.unwrap()
		.join();
	if let Err(panic) = ran {
		std::panic::resume_unwind(panic);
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

/// The team of `thread` takes up the queue, through the journal as in production.
async fn apply_topology(
	env: &FixtureEnv,
	tx: &mut native::Transaction,
	thread: Uuid,
	conductor: Uuid,
) {
	let applied = Stream {
		tenant: env.tenant.clone(),
		node: env.node.as_str().into(),
		card: thread,
		subnode: thread,
	}
	.append(
		tx.as_mut(),
		Command {
			sender_task: None,
			expected_sequence: 0,
			cause: None,
			dedup_key: "apply".into(),
			trace_id: thread,
			at: Utc::now(),
			change: Change::TopologyApplied(Box::new(AppliedTopology {
				document: aidash_domain::topology::parse(
					&queue_doc_json(1).to_string(),
					&ALL_PARTICIPANTS,
				)
				.unwrap(),
				conductor,
				links: BTreeMap::new(),
				limits: BTreeMap::from([(QUEUE.to_owned(), 1)]),
				bindings: ["worker", "collector"]
					.map(|member| (member.to_owned(), binding()))
					.into(),
				confirmed_inputs: vec![],
			})),
		},
		None,
	)
	.await
	.unwrap();
	assert!(matches!(applied, Append::Written(ref event, ..)
		if !matches!(event.change, Change::Refused(_))));
}

/// `items` pages arrive as one wave.
fn enqueued(items: usize) -> Change {
	Change::Enqueued {
		queue: QUEUE.into(),
		waiter: None,
		wave: Some("pages".into()),
		items: (1..=items)
			.map(|n| QueueItemSpec {
				item_id: item(n),
				instruction: format!("Process item {n}"),
				inputs: vec![],
				completion_criteria: None,
				evidence_requirements: vec![],
			})
			.collect(),
	}
}

/// A conducted Card whose queue accepted its items through the journal, as in
/// production, so its gate came to be there.
struct PilotCard {
	env: FixtureEnv,
	federation: Federation,
	blobs: Arc<LocalBlobStore>,
	_root: tempfile::TempDir,
	thread: Uuid,
	root_task: Uuid,
	conductor: Uuid,
	collector_task: Uuid,
}

impl PilotCard {
	async fn new(database: &DatabaseFixture, tenant: &str, items: usize) -> Self {
		let mut env = FixtureEnv::new(database, tenant).await;
		let root = tempfile::tempdir().unwrap();
		let blobs = Arc::new(LocalBlobStore::new(root.path()).unwrap());
		env.store.capabilities = env
			.store
			.capabilities
			.clone()
			.with_blob_store(blobs.clone());
		let mut tx = env.begin().await;
		let (thread, conductor) = env.seed_conducted_card(&mut tx, "Pilot Gate").await;
		apply_topology(&env, &mut tx, thread, conductor.id).await;
		let collector_task = task(&env, &mut tx, thread, conductor.task_id, "Collect").await;
		let collector = env
			.seed_agent_run(&mut tx, thread, collector_task, "research")
			.await;
		let mut state = read(&mut tx, thread).await;
		for (key, change) in [
			(
				"join",
				Change::ParticipantJoined {
					participant: "collector".into(),
					task: collector_task,
				},
			),
			(
				"run",
				Change::RunBound {
					participant: "collector".into(),
					run: collector.id,
				},
			),
			("enqueue", enqueued(items)),
		] {
			state
				.change_in(&env.store, tx.as_mut(), change, key.into())
				.await
				.unwrap();
		}
		tx.commit().await.unwrap();
		Self {
			federation: Federation::fixture(env.store.clone()),
			env,
			blobs,
			_root: root,
			thread,
			root_task: conductor.task_id,
			conductor: conductor.id,
			collector_task,
		}
	}

	fn at(&self, now: DateTime<Utc>) -> GateAt {
		GateAt {
			root_thread_id: self.thread,
			queue_name: QUEUE.into(),
			now,
		}
	}

	async fn step(
		&self,
		now: DateTime<Utc>,
		reader: &dyn ConsumerReader,
	) -> PilotVerificationStepResult {
		crate::database::test_root(async |outside| {
			step(
				outside,
				&self.federation,
				Host::Subject(&self.env.alice),
				&self.at(now),
				reader,
			)
			.await
		})
		.await
		.unwrap()
	}

	/// What the dispatcher asks in the transaction that starts items.
	async fn recheck(&self, reader: &dyn ConsumerReader) {
		let mut access = Access::begin(&self.env.store, &self.env.alice)
			.await
			.unwrap();
		let result = async {
			assert!(teams::lock_open_root(&mut access, self.thread).await?);
			let mut state = read(access.tx.native_mut(), self.thread).await;
			recheck_proof_in(
				&mut access,
				&self.federation,
				&mut state,
				&self.at(Utc::now()),
				reader,
			)
			.await?;
			persist_state_in_tx(&mut **access.tx, self.thread, &mut state).await
		}
		.await;
		access.finish(result).await.unwrap();
	}

	/// The production reader, with the access of the subject the consumer Run
	/// acts for.
	fn reader(&self) -> ConsumerRunReader<'_> {
		ConsumerRunReader::as_subject(&self.federation, self.env.bob.clone())
	}

	async fn state(&self) -> Saved {
		let mut tx = self.env.begin().await;
		let state = read(&mut tx, self.thread).await;
		tx.commit().await.unwrap();
		state
	}

	async fn gate(&self) -> PilotGate {
		self.state().await.runtime.queues[QUEUE]
			.state
			.pilot_gate
			.clone()
			.unwrap()
	}

	async fn admitted(&self, n: usize) -> bool {
		matches!(
			self.state().await.runtime.queues[QUEUE]
				.state
				.pilot_admission(&item(n), Utc::now()),
			Some(QueueAdmissionDecision::Admit(_))
		)
	}

	/// Start item `n` as the dispatcher does. The journal refuses an item that the
	/// gate does not admit.
	async fn dispatch(&self, n: usize) -> Result<Uuid> {
		let mut access = Access::begin(&self.env.store, &self.env.alice).await?;
		let result = async {
			assert!(teams::lock_open_root(&mut access, self.thread).await?);
			let created = task(
				&self.env,
				access.tx.native_mut(),
				self.thread,
				self.root_task,
				"Item",
			)
			.await;
			work_queue_signals::mark_work_queue_item(
				access.tx.native_mut(),
				&self.env.tenant,
				created,
			)
			.await?;
			let mut state = read(access.tx.native_mut(), self.thread).await;
			state
				.change_in(
					&self.env.store,
					&mut **access.tx,
					Change::ItemDispatched {
						queue: QUEUE.into(),
						item: item(n),
						task: created,
						investigate: false,
						budget_refused: false,
						thread: Some(self.thread),
					},
					format!("dispatch:{created}"),
				)
				.await?;
			Ok(created)
		}
		.await;
		access.finish(result).await
	}

	/// Dispatch item `n`, let it hand over `files` and settle it, then deliver its
	/// result to the collector. Returns the Deliverables of the files.
	async fn finish(&self, n: usize, files: &[Output]) -> Vec<DeliverableId> {
		let worked = self.dispatch(n).await.unwrap();
		let mut tx = self.env.begin().await;
		let tenant = &self.env.tenant;
		let ids = lineage::outputs::record_in(tx.as_mut(), tenant, worked, None, files)
			.await
			.unwrap();
		lineage::outputs::record_item_result_in(
			tx.as_mut(),
			tenant,
			worked,
			AttemptId::for_queue_item(worked),
			TEXT,
		)
		.await
		.unwrap();
		let mut state = read(&mut tx, self.thread).await;
		state
			.change_in(
				&self.env.store,
				tx.as_mut(),
				Change::Settled {
					queue: QUEUE.into(),
					item: item(n),
					task: worked,
					outcome: Outcome::Completed {
						summary: Some(TEXT.into()),
						acp: None,
					},
				},
				format!("settle:{worked}"),
			)
			.await
			.unwrap();
		sync_queue(&mut state, QUEUE)
			.unwrap()
			.ensure_execution_with_progress(
				&item(n),
				|| super::super::ItemExecution::new(item(n), BTreeSet::from(["worker".into()])),
				|progress| {
					let deliverable_id = ids.first().copied().unwrap_or_else(DeliverableId::new);
					let mut delivery = Delivery::new(
						"collector".into(),
						None,
						aidash_domain::topology::work_queue::delivery::DeliveryProducer {
							participant: "worker".into(),
							task_id: worked,
							run_id: Uuid::new_v4(),
							attempt_id: AttemptId::for_queue_item(worked),
							agent_binding: aidash_domain::registry::EntityRef::parse_short(
								"worker@1.0.0",
							)
							.unwrap(),
							deliverable_id,
						},
					);
					delivery.destination = Destination::Member {
						task: self.collector_task,
						message: Uuid::new_v4(),
					};
					progress.deliveries.insert(Uuid::new_v4(), delivery);
				},
			);
		persist_state_in_tx(tx.as_mut(), self.thread, &mut state)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		ids
	}

	/// Another Run stands for the collector from now on, or none.
	async fn rebind_collector(&self, run: Option<Uuid>) {
		let mut tx = self.env.begin().await;
		let mut state = read(&mut tx, self.thread).await;
		let member = &state.runtime.members["collector"];
		let previous = member.run.unwrap();
		let ended = Change::RunEnded {
			run: previous,
			task: member.task,
			phase: aidash_domain::RunPhase::Completed,
		};
		let change = match run {
			Some(run) => Change::RunBound {
				participant: "collector".into(),
				run,
			},
			None => Change::ParticipantLeft {
				participant: "collector".into(),
			},
		};
		for (key, change) in [("end", ended), ("replace", change)] {
			state
				.change_in(
					&self.env.store,
					tx.as_mut(),
					change,
					format!("{key}:{previous}"),
				)
				.await
				.unwrap();
		}
		tx.commit().await.unwrap();
	}

	/// The collector decides about the delivery of item `n`, and the gate hears
	/// of the new version in the same transaction.
	async fn decide_delivery(&self, n: usize, decision: Action) {
		let mut access = Access::begin(&self.env.store, &self.env.bob).await.unwrap();
		let result = async {
			assert!(teams::lock_open_root(&mut access, self.thread).await?);
			let mut state = read(access.tx.native_mut(), self.thread).await;
			state
				.runtime
				.queues
				.get_mut(QUEUE)
				.unwrap()
				.update_progress(&item(n), |progress| {
					let delivery = progress.deliveries.values_mut().next().unwrap();
					let version = delivery.version();
					delivery
						.decide(
							version,
							RecipientDecision {
								decision,
								reason: (decision != Action::Accept).then_some(
									aidash_domain::topology::work_queue::delivery::Reason::Access,
								),
								explanation: None,
							},
						)
						.unwrap();
				})
				.unwrap();
			refresh_delivery_in(
				&self.env.store,
				&mut **access.tx,
				&mut state,
				QUEUE,
				Utc::now(),
			)
			.await?;
			persist_state_in_tx(&mut **access.tx, self.thread, &mut state).await
		}
		.await;
		access.finish(result).await.unwrap();
	}

	/// A Drive file of the tenant's Node, recorded with the digest of `recorded`.
	async fn drive_file(&self, path: &str, content: &[u8], recorded: &[u8]) -> Output {
		let stored = self
			.blobs
			.put_stream(
				&self.env.tenant,
				Box::pin(std::io::Cursor::new(content.to_vec())),
			)
			.await
			.unwrap();
		let mut tx = self.env.begin().await;
		let (drive_id, version) = next_drive_version(&self.env, &mut tx).await;
		let tenant = self.env.tenant.clone();
		for (table, columns, values) in [
			(
				"core_blobs",
				&["tenant", "digest", "size", "storage_generation"][..],
				vec![
					reinhardt::query::Value::from(tenant.clone()),
					stored.digest.to_string().into(),
					(stored.size as i64).into(),
					1_i64.into(),
				],
			),
			(
				"drive_entries",
				&[
					"id",
					"tenant",
					"drive_id",
					"path",
					"digest",
					"size",
					"media_type",
					"added_in_version",
					"indexed",
				][..],
				vec![
					Uuid::new_v4().into(),
					tenant.into(),
					drive_id.into(),
					path.to_owned().into(),
					stored.digest.to_string().into(),
					(stored.size as i64).into(),
					"text/plain".into(),
					version.into(),
					false.into(),
				],
			),
		] {
			let (sql, values) = Query::insert()
				.into_table(Alias::new(table))
				.columns(columns.iter().map(|column| Alias::new(*column)))
				.values_panic(values)
				.build(PostgresQueryBuilder);
			tx.execute(&sql, convert_values(values)).await.unwrap();
		}
		tx.commit().await.unwrap();
		output(drive_id, version, path, recorded)
	}

	async fn tainted(&self) -> Vec<(DeliverableId, TaintTrigger)> {
		let mut tx = self.env.begin().await;
		let graph = lineage::load_graph_in(tx.as_mut(), &self.env.tenant, self.root_task)
			.await
			.unwrap();
		graph
			.taints()
			.values()
			.map(|taint| (taint.deliverable_id, taint.trigger.clone()))
			.collect()
	}

	/// The gate events of the whole journal, in order.
	async fn gate_events(&self) -> Vec<PilotGateEvent> {
		let mut tx = self.env.begin().await;
		let rows: Vec<serde_json::Value> = native::query_scalar(
			&Query::select()
				.column(Alias::new("event"))
				.from(Alias::new("subnode_journal_events"))
				.and_where(Expr::col("subnode").eq(Expr::value(self.thread)))
				.order_by(Alias::new("sequence"), reinhardt::query::Order::Asc)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(tx.as_mut())
		.await
		.unwrap();
		rows.into_iter()
			.filter_map(|row| {
				match serde_json::from_value::<journal::Event>(row)
					.unwrap()
					.change
				{
					Change::PilotGateRecorded { events, .. } => Some(events),
					_ => None,
				}
			})
			.flatten()
			.collect()
	}

	async fn conductor_notices(&self, about: &str) -> usize {
		let mut tx = self.env.begin().await;
		RunInput::for_run(tx.as_mut(), self.conductor)
			.await
			.unwrap()
			.iter()
			.filter(|input| input.content.contains(about))
			.count()
	}
}

fn item(n: usize) -> String {
	format!("item-{n:04}")
}

fn binding() -> ParticipantBinding {
	ParticipantBinding {
		agent: aidash_domain::registry::EntityRef {
			id: "research".into(),
			version: "1.0.0".into(),
		},
		model: None,
		allowance: aidash_domain::subnodes::Allowance {
			tools: Default::default(),
			secrets: Default::default(),
		},
		role_prompt: None,
		external_agent: None,
	}
}

fn output(drive_id: Uuid, version: i64, path: &str, content: &[u8]) -> Output {
	use sha2::Digest as _;
	Output {
		place: Place::Drive {
			drive_id,
			version,
			path: path.into(),
			source: None,
		},
		digest: Some(format!("{:x}", sha2::Sha256::digest(content))),
		bytes: Some(content.len() as u64),
	}
}

async fn read(tx: &mut native::Transaction, thread: Uuid) -> Saved {
	super::super::super::journal::read(tx.as_mut(), thread)
		.await
		.unwrap()
		.unwrap()
}

/// Each conducted Thread already owns its sole Root Task (ADR 0173).
async fn task(
	env: &FixtureEnv,
	tx: &mut native::Transaction,
	thread: Uuid,
	parent_id: Uuid,
	title: &str,
) -> Uuid {
	let new = NewTask {
		task_model: None,
		title: title.into(),
		description: title.into(),
		goal: Some("Complete".into()),
		requirements: json!({}),
		dependencies: vec![],
		parent_id: Some(parent_id),
	};
	env.store
		.create_task_in(tx, thread, &new, "alice", None)
		.await
		.unwrap()
		.id
}

/// Add an empty version to the Drive of the tenant's Node. No Run wrote it, so
/// every reader of the Drive may read it.
async fn next_drive_version(env: &FixtureEnv, tx: &mut native::Transaction) -> (Uuid, i64) {
	let known = DrivesRow::objects()
		.filter(DrivesRow::field_tenant().eq(env.tenant.clone()))
		.filter(DrivesRow::field_node().eq(env.node.as_str().to_owned()))
		.all_with_executor(tx.as_mut())
		.await
		.unwrap()
		.pop();
	let (drive_id, version) = match known {
		Some(row) => {
			let version = row.head + 1;
			let (sql, values) = Query::update()
				.table(Alias::new("drives"))
				.value_expr(Alias::new("closed"), Expr::value(false))
				.value_expr(Alias::new("head"), Expr::value(version))
				.and_where(Expr::col("tenant").eq(env.tenant.as_str()))
				.and_where(Expr::col("id").eq(Expr::value(row.id)))
				.build(PostgresQueryBuilder);
			tx.execute(&sql, convert_values(values)).await.unwrap();
			(row.id, version)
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
			(id, 1)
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
			Utc::now().into(),
			1_i64.into(),
		])
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await.unwrap();
	(drive_id, version)
}

/// A reader with a fixed answer. `meet` keeps it from answering before that many
/// readers read, and `waives` lets a person waive the gate during the read.
struct Scripted<'a> {
	answer: Answer,
	may_read: AtomicBool,
	/// The result moves on during each read.
	moves: AtomicBool,
	/// Another Run publishes into the Space of the result after each read.
	busy: AtomicBool,
	reads: AtomicUsize,
	meet: Option<Arc<tokio::sync::Barrier>>,
	waives: Option<&'a PilotCard>,
}

#[derive(Clone, Copy)]
enum Answer {
	Same,
	Changed,
	Missing,
	NotPermittedYet,
}

fn scripted<'a>(answer: Answer) -> Scripted<'a> {
	Scripted {
		answer,
		may_read: AtomicBool::new(true),
		moves: AtomicBool::new(false),
		busy: AtomicBool::new(false),
		reads: AtomicUsize::new(0),
		meet: None,
		waives: None,
	}
}

#[async_trait::async_trait]
impl ConsumerReader for Scripted<'_> {
	async fn read(
		&self,
		outside: &mut aidash_application::OutsideTx,
		sample: &Sample,
		_consumer: Uuid,
	) -> PilotReadOutcome {
		provider_io::require_no_transaction("scripted consumer read");
		self.reads.fetch_add(1, Ordering::SeqCst);
		if let Some(meet) = &self.meet {
			meet.wait().await;
		}
		if let Some(card) = self.waives {
			// The deadline passes while the consumer reads, and a person answers.
			let late = card.at(Utc::now() + Duration::seconds(901));
			advance(
				outside,
				&card.federation,
				Host::Subject(&card.env.alice),
				&late,
				self,
			)
			.await
			.unwrap();
			waive(card, card.gate().await.epoch().unwrap())
				.await
				.unwrap();
		}
		let result = sample.result.as_ref().unwrap();
		match self.answer {
			Answer::Same => PilotReadOutcome::Read {
				observed: result.digest.clone(),
				mismatched: Vec::new(),
				places: None,
			},
			Answer::Changed => PilotReadOutcome::Read {
				observed: Sha256Digest::parse(&"c".repeat(64)).unwrap(),
				mismatched: Vec::new(),
				places: None,
			},
			Answer::Missing => PilotReadOutcome::MissingExpectedOutput {
				detail: "The consumer found no file.".into(),
				places: None,
			},
			Answer::NotPermittedYet => PilotReadOutcome::Unverifiable {
				reason: UnverifiableReason::PermissionPending,
				detail: "The grant is on its way.".into(),
			},
		}
	}

	async fn standing_in(
		&self,
		_tx: &mut native::Transaction,
		_sample: &Sample,
		_consumer: Uuid,
		_places: Option<&ReadPlaces>,
	) -> Result<Standing> {
		Ok(if !self.may_read.load(Ordering::SeqCst) {
			Standing::Denied
		} else if self.moves.load(Ordering::SeqCst) {
			Standing::Changed
		} else if self.busy.load(Ordering::SeqCst) {
			Standing::Busy
		} else {
			Standing::Unchanged
		})
	}
}

async fn waive(card: &PilotCard, epoch: u64) -> Result<WorkQueueSummary> {
	let (federation, person) = (card.federation.clone(), card.env.alice.clone());
	let thread = card.thread;
	// Two persons decide in requests of their own.
	crate::database::provider_io::try_isolated_root(move |outside| {
		Box::pin(async move {
			decide_as_person(
				outside,
				&federation,
				Actor::Subject(person),
				thread,
				QUEUE,
				epoch,
				&Decision::parse("waive", "The person read the page").unwrap(),
			)
			.await
		})
	})
	.await
	.unwrap()
}

fn granted(events: &[PilotGateEvent]) -> usize {
	events
		.iter()
		.filter(|event| matches!(event, PilotGateEvent::ClearanceGranted(_)))
		.count()
}

#[rstest]
fn the_consumers_own_read_starts_the_bulk_and_its_later_rejection_stops_it(
	#[from(database)] database: DatabaseFuture,
) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-read", 15).await;
		assert!(card.admitted(1).await);
		assert!(!card.admitted(2).await);
		let files = [
			card.drive_file("out/a.txt", b"page a", b"page a").await,
			card.drive_file("out/b.txt", b"page b", b"page b").await,
		];
		let ids = card.finish(1, &files).await;
		// Without the Task Pod, the settled reference still names the bytes (#1344).
		let settled = {
			let mut tx = card.env.begin().await;
			lineage::resolve_settled_deliverable_refs_in(
				tx.as_mut(),
				&card.env.tenant,
				card.root_task,
				&ids,
				None,
			)
			.await
			.unwrap()
		};
		assert_eq!(settled.len(), files.len());
		for (reference, file) in settled.iter().zip(&files) {
			assert!(!reference.tainted);
			assert_eq!(
				reference.digest.as_ref().map(|digest| digest.as_str()),
				file.digest.as_deref()
			);
			assert!(
				reference
					.bindings
					.iter()
					.any(|binding| matches!(binding, DeliverableBinding::DriveVersion { .. })),
				"{reference:?}"
			);
		}
		// Success alone proves nothing (#1846).
		assert!(card.dispatch(2).await.is_err());

		let now = Utc::now();
		let verified = card.step(now, &card.reader()).await;
		let PilotVerificationStepResult::Verified { receipt } = verified else {
			panic!("expected a proof, got {verified:?}");
		};
		assert_eq!(receipt.binding().delivery.item_id, item(1));
		assert!(card.admitted(2).await);
		let bound = {
			let mut tx = card.env.begin().await;
			lineage::load_graph_in(tx.as_mut(), &card.env.tenant, card.root_task)
				.await
				.unwrap()
				.bindings_for(receipt.deliverable_id())
				.to_vec()
		};
		assert!(
			bound
				.iter()
				.any(|binding| matches!(binding, DeliverableBinding::ConsumerVerified { .. }))
		);
		assert!(
			bound
				.iter()
				.any(|binding| matches!(binding, DeliverableBinding::WorkQueueDelivery { .. }))
		);
		// Nothing changed, so the proof stands and nothing is read again.
		assert_eq!(
			card.step(now, &card.reader()).await,
			PilotVerificationStepResult::Stale
		);
		assert!(card.admitted(2).await);

		card.decide_delivery(1, Action::Reject).await;
		assert!(
			!card.admitted(2).await,
			"the proof was of the earlier version"
		);
		assert_eq!(
			card.step(now, &card.reader()).await,
			PilotVerificationStepResult::RepairableFailure {
				attempts: 1,
				taint_recorded: false,
				intervention: None,
			}
		);
		assert_eq!(card.gate().await.sample_item(), Some(item(2).as_str()));
	});
}

#[rstest]
fn a_changed_file_taints_only_itself_and_the_next_item_becomes_the_sample(
	#[from(database)] database: DatabaseFuture,
) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-mismatch", 15).await;
		let files = [
			card.drive_file("out/a.txt", b"page a", b"page a").await,
			card.drive_file("out/b.txt", b"other content", b"page b")
				.await,
		];
		let ids = card.finish(1, &files).await;
		assert_eq!(
			card.step(Utc::now(), &card.reader()).await,
			PilotVerificationStepResult::RepairableFailure {
				attempts: 1,
				taint_recorded: true,
				intervention: None,
			}
		);
		let tainted = card.tainted().await;
		assert_eq!(tainted.len(), 1);
		assert_eq!(tainted[0].0, ids[1], "the unchanged sibling stays clean");
		assert!(matches!(
			&tainted[0].1,
			TaintTrigger::ConfirmedDigestMismatch { expected, .. }
				if Some(expected.as_str()) == files[1].digest.as_deref()
		));
		assert_eq!(card.gate().await.sample_item(), Some(item(2).as_str()));
		assert!(card.admitted(2).await);
		assert!(!card.admitted(3).await);
	});
}

#[rstest]
fn a_missing_file_uses_a_repair_attempt_and_taints_nothing(
	#[from(database)] database: DatabaseFuture,
) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-missing", 15).await;
		let stored = card.drive_file("out/a.txt", b"page a", b"page a").await;
		let Place::Drive {
			drive_id, version, ..
		} = stored.place
		else {
			unreachable!()
		};
		card.finish(1, &[output(drive_id, version, "out/absent.txt", b"page")])
			.await;
		assert_eq!(
			card.step(Utc::now(), &card.reader()).await,
			PilotVerificationStepResult::RepairableFailure {
				attempts: 1,
				taint_recorded: false,
				intervention: None,
			}
		);
		assert!(card.tainted().await.is_empty());
	});
}

#[rstest]
fn the_first_unverifiable_check_fixes_the_deadline_and_a_restarted_host_settles_it(
	#[from(database)] database: DatabaseFuture,
) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-deadline", 15).await;
		let file = card.drive_file("out/a.txt", b"page a", b"page a").await;
		card.finish(1, &[file]).await;
		let start = Utc::now();
		let reader = scripted(Answer::NotPermittedYet);
		let mut deadlines = Vec::new();
		for seconds in [0, 5, 899] {
			let result = card.step(start + Duration::seconds(seconds), &reader).await;
			let PilotVerificationStepResult::Unverifiable {
				deadline_at,
				intervention: None,
				..
			} = result
			else {
				panic!("expected an unverifiable check, got {result:?}");
			};
			deadlines.push(deadline_at.unwrap());
		}
		assert!(deadlines.iter().all(|deadline| *deadline == deadlines[0]));
		// Each check has its own number, so none can stand for another one.
		assert_eq!(card.gate().await.check_sequence(), Some(3));
		assert!(card.tainted().await.is_empty());

		// No callback of the earlier process is left. The next pass only has the
		// journal and the time.
		let reads = reader.reads.load(Ordering::SeqCst);
		for _ in 0..2 {
			let late = start + Duration::seconds(901);
			assert_eq!(
				card.step(late, &reader).await,
				PilotVerificationStepResult::Stale
			);
		}
		assert_eq!(reader.reads.load(Ordering::SeqCst), reads);
		assert!(matches!(
			card.gate().await.verification(),
			Some(PilotVerificationOutcome::InterventionRequired {
				reason: PilotInterventionReason::UnverifiableDeadlineExceeded
			})
		));
		assert_eq!(card.conductor_notices("needs a decision").await, 1);
	});
}

#[rstest]
fn a_check_whose_reader_was_lost_is_taken_over_under_its_number(
	#[from(database)] database: DatabaseFuture,
) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-restart", 15).await;
		let file = card.drive_file("out/a.txt", b"page a", b"page a").await;
		card.finish(1, &[file]).await;
		let host = Host::Subject(&card.env.alice);
		let reader = card.reader();
		let Some(lost) = crate::database::test_root(async |outside| {
			advance(
				outside,
				&card.federation,
				host,
				&card.at(Utc::now()),
				&reader,
			)
			.await
		})
		.await
		.unwrap() else {
			panic!("the finished sample starts a check");
		};
		assert!(matches!(
			card.step(Utc::now(), &card.reader()).await,
			PilotVerificationStepResult::Verified { .. }
		));
		assert_eq!(
			card.gate().await.check_sequence(),
			Some(lost.check.sequence)
		);
		assert_eq!(granted(&card.gate_events().await), 1);
	});
}

#[rstest]
#[case::same(Answer::Same)]
#[case::changed(Answer::Changed)]
fn two_hosts_that_read_together_conclude_once(
	#[from(database)] database: DatabaseFuture,
	#[case] answer: Answer,
) {
	on_deep_stack(database, move |database| async move {
		let card = PilotCard::new(&database, "pilot-two-hosts", 15).await;
		let file = card.drive_file("out/a.txt", b"page a", b"page a").await;
		card.finish(1, &[file]).await;
		let reader = Arc::new(Scripted {
			meet: Some(Arc::new(tokio::sync::Barrier::new(2))),
			..scripted(answer)
		});
		let now = Utc::now();
		// Each host owns its transaction scope, even on this single-thread runtime.
		let host = || {
			let (federation, alice, at, reader) = (
				card.federation.clone(),
				card.env.alice.clone(),
				card.at(now),
				reader.clone(),
			);
			tokio::task::spawn_local(crate::database::test_root(async move |outside| {
				step(outside, &federation, Host::Subject(&alice), &at, &*reader).await
			}))
		};
		tokio::task::LocalSet::new()
			.run_until(async {
				let second = host();
				let first = crate::database::test_root(async |outside| {
					step(
						outside,
						&card.federation,
						Host::Subject(&card.env.alice),
						&card.at(now),
						&*reader,
					)
					.await
				})
				.await;
				first.unwrap();
				second.await.unwrap().unwrap();
			})
			.await;
		assert_eq!(reader.reads.load(Ordering::SeqCst), 2);
		let events = card.gate_events().await;
		let failed = events
			.iter()
			.filter(|event| matches!(event, PilotGateEvent::SampleFailed { .. }))
			.count();
		let gate = card.gate().await;
		match answer {
			Answer::Same => assert_eq!((granted(&events), failed), (1, 0)),
			_ => {
				assert_eq!((granted(&events), failed), (0, 1));
				assert_eq!(gate.repair_attempts_used(), Some(1));
				assert_eq!(gate.sample_item(), Some(item(2).as_str()));
				assert_eq!(card.tainted().await.len(), 1);
			}
		}
	});
}

#[rstest]
fn a_waiver_during_the_read_wins_over_its_conclusion(#[from(database)] database: DatabaseFuture) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-waive-race", 15).await;
		let file = card.drive_file("out/a.txt", b"page a", b"page a").await;
		card.finish(1, &[file]).await;
		card.step(Utc::now(), &scripted(Answer::NotPermittedYet))
			.await;
		let reader = Scripted {
			waives: Some(&card),
			..scripted(Answer::Changed)
		};
		assert_eq!(
			card.step(Utc::now(), &reader).await,
			PilotVerificationStepResult::Stale
		);
		assert!(matches!(
			card.gate().await.verification(),
			Some(PilotVerificationOutcome::ExplicitWaiver { waived_by, .. }) if waived_by == "alice"
		));
		assert!(card.tainted().await.is_empty());
		assert!(card.admitted(2).await);
	});
}

#[rstest]
fn a_waiver_needs_the_gate_state_the_person_saw(#[from(database)] database: DatabaseFuture) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-waive", 15).await;
		let file = card.drive_file("out/a.txt", b"page a", b"page a").await;
		card.finish(1, &[file]).await;
		let (start, reader) = (Utc::now(), scripted(Answer::NotPermittedYet));
		card.step(start, &reader).await;
		let sampling = card.gate().await.epoch().unwrap();
		let early = waive(&card, sampling).await;
		assert!(matches!(early, Err(Error::Conflict(_))), "{early:?}");
		card.step(start + Duration::seconds(901), &reader).await;
		let epoch = card.gate().await.epoch().unwrap();
		let stale = waive(&card, sampling).await;
		assert!(matches!(stale, Err(Error::Conflict(_))), "{stale:?}");
		assert!(!card.admitted(2).await);
		// Of two persons who saw the same gate, one decides.
		let card = Arc::new(card);
		let (first, second) = tokio::task::LocalSet::new()
			.run_until(async {
				let peer = card.clone();
				let second = tokio::task::spawn_local(async move { waive(&peer, epoch).await });
				(waive(&card, epoch).await, second.await.unwrap())
			})
			.await;
		assert_eq!(
			usize::from(first.is_ok()) + usize::from(second.is_ok()),
			1,
			"{first:?} {second:?}"
		);
		assert!(card.admitted(2).await);
	});
}

/// Dispatch and a decision that ends the proof lock the same Card. Whichever
/// comes first, nothing starts on the ended proof.
#[rstest]
fn a_dispatch_never_starts_on_a_proof_that_a_decision_ended(
	#[from(database)] database: DatabaseFuture,
) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-admission-race", 15).await;
		let file = card.drive_file("out/a.txt", b"page a", b"page a").await;
		card.finish(1, &[file]).await;
		assert!(matches!(
			card.step(Utc::now(), &card.reader()).await,
			PilotVerificationStepResult::Verified { .. }
		));
		let (started, ()) = tokio::join!(card.dispatch(2), card.decide_delivery(1, Action::Hold));
		let queue = card.state().await.runtime.queues[QUEUE].state.clone();
		assert_eq!(
			queue.items[&item(2)].status == QueueItemStatus::Running,
			started.is_ok(),
			"{started:?}"
		);
		assert!(!card.admitted(3).await);
		assert!(card.dispatch(3).await.is_err());
	});
}

#[rstest]
fn a_consumer_that_lost_its_access_ends_the_proof(#[from(database)] database: DatabaseFuture) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-revoked", 15).await;
		let file = card.drive_file("out/a.txt", b"page a", b"page a").await;
		card.finish(1, &[file]).await;
		let reader = scripted(Answer::Same);
		assert!(matches!(
			card.step(Utc::now(), &reader).await,
			PilotVerificationStepResult::Verified { .. }
		));
		reader.may_read.store(false, Ordering::SeqCst);
		card.recheck(&reader).await;
		assert!(!card.admitted(2).await);
		// The consumer's read cannot prove the sample again without the access.
		assert!(matches!(
			card.step(Utc::now(), &reader).await,
			PilotVerificationStepResult::Unverifiable {
				reason: UnverifiableReason::PermissionPending,
				..
			}
		));
		assert_eq!(granted(&card.gate_events().await), 1);
		reader.may_read.store(true, Ordering::SeqCst);
		card.step(Utc::now(), &reader).await;
		assert!(card.admitted(2).await);
	});
}

/// Nothing starts while nobody can tell whether the proof still holds, and the
/// next check has a deadline.
#[rstest]
fn a_busy_space_ends_the_proof_and_starts_the_deadline(#[from(database)] database: DatabaseFuture) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-busy", 15).await;
		let file = card.drive_file("out/a.txt", b"page a", b"page a").await;
		card.finish(1, &[file]).await;
		let reader = scripted(Answer::Same);
		card.step(Utc::now(), &reader).await;
		assert!(card.admitted(2).await);
		reader.busy.store(true, Ordering::SeqCst);
		card.recheck(&reader).await;
		assert!(!card.admitted(2).await);
		assert!(matches!(
			card.step(Utc::now(), &reader).await,
			PilotVerificationStepResult::Unverifiable {
				reason: UnverifiableReason::PublicationInProgress,
				deadline_at: Some(_),
				intervention: None,
			}
		));
		assert!(!card.admitted(2).await);
		reader.busy.store(false, Ordering::SeqCst);
		card.step(Utc::now(), &reader).await;
		assert!(card.admitted(2).await);
	});
}

/// A proof is of the Run that read the files. The next Run of the role reads
/// for itself, and its acceptance alone does not stand for that.
#[rstest]
fn a_proof_ends_with_the_run_that_read_it(#[from(database)] database: DatabaseFuture) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-rebound", 15).await;
		let file = card.drive_file("out/a.txt", b"page a", b"page a").await;
		card.finish(1, &[file]).await;
		let reader = scripted(Answer::Same);
		card.step(Utc::now(), &reader).await;
		card.recheck(&reader).await;
		assert!(card.admitted(2).await);

		card.rebind_collector(Some(Uuid::new_v4())).await;
		card.recheck(&reader).await;
		assert!(!card.admitted(2).await);
		assert!(matches!(
			card.step(Utc::now(), &reader).await,
			PilotVerificationStepResult::Verified { .. }
		));
		assert_eq!(reader.reads.load(Ordering::SeqCst), 2);

		card.rebind_collector(None).await;
		card.recheck(&reader).await;
		assert!(!card.admitted(2).await);
		card.decide_delivery(1, Action::Accept).await;
		assert!(matches!(
			card.step(Utc::now(), &reader).await,
			PilotVerificationStepResult::Unverifiable {
				reason: UnverifiableReason::ConsumerAbsent,
				..
			}
		));
		assert_eq!(reader.reads.load(Ordering::SeqCst), 2);
		assert!(!card.admitted(2).await);
	});
}

/// What happens to a result while its consumer reads it.
#[derive(Clone, Copy, PartialEq)]
enum During {
	Moves,
	Busy,
	AccessLost,
}

/// A result that changes during every read never proves anything, and neither does
/// one whose Space is busy or whose consumer lost its access after every read. A
/// file that is missing or different then is no failure yet. Somebody decides once
/// the first deadline has passed.
#[rstest]
#[case::moved(During::Moves, Answer::Same)]
#[case::busy(During::Busy, Answer::Same)]
#[case::busy_and_missing(During::Busy, Answer::Missing)]
#[case::busy_and_different(During::Busy, Answer::Changed)]
#[case::denied(During::AccessLost, Answer::Same)]
#[case::denied_and_missing(During::AccessLost, Answer::Missing)]
#[case::denied_and_different(During::AccessLost, Answer::Changed)]
fn changes_during_every_read_keep_the_first_deadline(
	#[from(database)] database: DatabaseFuture,
	#[case] during: During,
	#[case] answer: Answer,
) {
	on_deep_stack(database, move |database| async move {
		let card = PilotCard::new(&database, "pilot-moving", 15).await;
		let file = card.drive_file("out/a.txt", b"page a", b"page a").await;
		card.finish(1, &[file]).await;
		let reader = scripted(answer);
		reader
			.moves
			.store(during == During::Moves, Ordering::SeqCst);
		reader.busy.store(during == During::Busy, Ordering::SeqCst);
		let may_read = during != During::AccessLost;
		reader.may_read.store(may_read, Ordering::SeqCst);
		let expected = match during {
			During::Moves => UnverifiableReason::DestinationChanged,
			During::Busy => UnverifiableReason::PublicationInProgress,
			During::AccessLost => UnverifiableReason::PermissionPending,
		};
		let start = Utc::now();
		let mut deadlines = BTreeSet::new();
		for seconds in [0, 5, 899] {
			let result = card.step(start + Duration::seconds(seconds), &reader).await;
			let PilotVerificationStepResult::Unverifiable {
				reason,
				deadline_at,
				intervention: None,
			} = result
			else {
				panic!("expected an unverifiable check, got {result:?}");
			};
			assert_eq!(reason, expected);
			deadlines.insert(deadline_at.unwrap());
		}
		assert_eq!(deadlines.len(), 1);
		assert!(card.tainted().await.is_empty());
		assert_eq!(card.gate().await.repair_attempts_used(), Some(0));
		card.step(start + Duration::seconds(901), &reader).await;
		assert!(matches!(
			card.gate().await.verification(),
			Some(PilotVerificationOutcome::InterventionRequired {
				reason: PilotInterventionReason::UnverifiableDeadlineExceeded,
			})
		));
	});
}

/// A receipt clears the bulk only while it describes what is there. The next
/// read then finds the file missing and names another sample.
#[rstest]
fn a_file_that_is_gone_ends_the_proof(#[from(database)] database: DatabaseFuture) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-gone", 15).await;
		let file = card.drive_file("out/a.txt", b"page a", b"page a").await;
		card.finish(1, &[file]).await;
		assert!(matches!(
			card.step(Utc::now(), &card.reader()).await,
			PilotVerificationStepResult::Verified { .. }
		));
		let mut tx = card.env.begin().await;
		let (sql, values) = Query::delete()
			.from_table(Alias::new("drive_entries"))
			.and_where(Expr::col("tenant").eq(card.env.tenant.as_str()))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await.unwrap();
		tx.commit().await.unwrap();
		card.recheck(&card.reader()).await;
		assert!(!card.admitted(2).await);
		assert_eq!(
			card.step(Utc::now(), &card.reader()).await,
			PilotVerificationStepResult::RepairableFailure {
				attempts: 1,
				taint_recorded: false,
				intervention: None,
			}
		);
		assert_eq!(card.gate().await.sample_item(), Some(item(2).as_str()));
	});
}

#[rstest]
fn a_missing_file_does_not_hide_a_denied_one(#[from(database)] database: DatabaseFuture) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-mixed", 15).await;
		let stored = card.drive_file("out/a.txt", b"page a", b"page a").await;
		let Place::Drive {
			drive_id, version, ..
		} = stored.place
		else {
			unreachable!()
		};
		// The consumer's Thread has another Space than the second file.
		let elsewhere = Output {
			place: Place::SpaceBase {
				space_id: Uuid::new_v4(),
				path: "out/b.txt".into(),
				unchanged_in: None,
			},
			..output(drive_id, version, "out/b.txt", b"page b")
		};
		let absent = output(drive_id, version, "out/absent.txt", b"page");
		card.finish(1, &[absent, elsewhere]).await;
		let reader = card.reader();
		let host = Host::Subject(&card.env.alice);
		let mut sample = crate::database::test_root(async |outside| {
			advance(
				outside,
				&card.federation,
				host,
				&card.at(Utc::now()),
				&reader,
			)
			.await
		})
		.await
		.unwrap()
		.expect("the finished sample starts a check");
		let Consumer::Reads { run, .. } = sample.consumer else {
			panic!("a Run of the collector reads the result");
		};
		let files = &mut sample.result.as_mut().unwrap().files;
		files
			.sort_by_key(|file| !matches!(file.places[0], DeliverableBinding::DriveVersion { .. }));
		assert_eq!(files.len(), 2);
		let mut tx = card.env.begin().await;
		assert_eq!(
			reader
				.standing_in(&mut tx, &sample, run, None)
				.await
				.unwrap(),
			Standing::Denied
		);
		sample.result.as_mut().unwrap().files.truncate(1);
		assert_eq!(
			reader
				.standing_in(&mut tx, &sample, run, None)
				.await
				.unwrap(),
			Standing::Changed
		);
		tx.commit().await.unwrap();
	});
}

/// The consumer reads an attachment as anyone does: with the Message that carries
/// it. A copy it may not read does not hide the one it may.
#[rstest]
fn an_attachment_is_read_with_its_message(#[from(database)] database: DatabaseFuture) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-attachment", 15).await;
		let mut tx = card.env.begin().await;
		let message = MessageRecord::insert_fixture(
			tx.as_mut(),
			card.thread,
			"research",
			"The page.",
			"carrying",
			None,
		)
		.await
		.unwrap();
		let mut outputs = Vec::new();
		for message in [None, Some(message.id)] {
			let attachment_id = Uuid::new_v4();
			let file = output(Uuid::new_v4(), 1, "page.txt", b"page");
			let sql = Query::insert()
				.into_table(Alias::new("channel_attachments"))
				.columns(
					[
						"id",
						"tenant",
						"thread_id",
						"message_id",
						"uploaded_by",
						"idempotency_key",
						"filename",
						"media_type",
						"sha256",
						"size_bytes",
						"content",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(attachment_id),
					Expr::value(card.env.tenant.clone()),
					Expr::value(card.thread),
					Expr::value(message),
					Expr::value("research"),
					Expr::value(Uuid::new_v4()),
					Expr::value("page.txt"),
					Expr::value("text/plain"),
					Expr::value(file.digest.clone().unwrap()),
					Expr::value(4_i64),
					Expr::value("page"),
				])
				.to_string(PostgresQueryBuilder);
			tx.execute(&sql, vec![]).await.unwrap();
			outputs.push(Output {
				place: Place::Attachment {
					thread_id: card.thread,
					attachment_id,
				},
				..file
			});
		}
		tx.commit().await.unwrap();

		card.finish(1, &outputs[..1]).await;
		assert_eq!(
			card.step(Utc::now(), &card.reader()).await,
			PilotVerificationStepResult::RepairableFailure {
				attempts: 1,
				taint_recorded: false,
				intervention: None,
			},
			"nobody was given a file that no Message carries"
		);

		card.finish(2, &outputs[1..]).await;
		let host = Host::Subject(&card.env.alice);
		let mut sample = crate::database::test_root(async |outside| {
			advance(
				outside,
				&card.federation,
				host,
				&card.at(Utc::now()),
				&card.reader(),
			)
			.await
		})
		.await
		.unwrap()
		.expect("the finished sample starts a check");
		let Consumer::Reads { run, .. } = sample.consumer else {
			panic!("a Run of the collector reads the result");
		};
		let file = &mut sample.result.as_mut().unwrap().files[0];
		file.places.insert(
			0,
			DeliverableBinding::SpaceFile {
				deliverable_id: file.deliverable,
				space_id: Uuid::new_v4(),
				path: "page.txt".into(),
				digest: file.digest.clone(),
			},
		);
		assert!(matches!(
			crate::database::test_root(async |outside| card.reader().read(outside, &sample, run).await).await,
			PilotReadOutcome::Read { mismatched, .. } if mismatched.is_empty()
		));
		// Without the copy it may read, the consumer is refused.
		let file = &mut sample.result.as_mut().unwrap().files[0];
		file.places.truncate(1);
		let mut tx = card.env.begin().await;
		assert_eq!(
			card.reader()
				.standing_in(&mut tx, &sample, run, None)
				.await
				.unwrap(),
			Standing::Denied
		);
		tx.commit().await.unwrap();
	});
}

/// An item may hand over a file that another Task made. The consumer reads that
/// one too, although the item made a file of its own.
#[rstest]
fn a_file_of_another_task_belongs_to_the_result_that_hands_it_over(
	#[from(database)] database: DatabaseFuture,
) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-reused", 15).await;
		let own = card.drive_file("out/b.txt", b"page b", b"page b").await;
		let mut tx = card.env.begin().await;
		let space_id = space_base(&card, &mut tx, &"a".repeat(64)).await;
		let earlier = task(&card.env, &mut tx, card.thread, card.root_task, "Earlier").await;
		work_queue_signals::mark_work_queue_item(&mut tx, &card.env.tenant, earlier)
			.await
			.unwrap();
		let base = Output {
			place: Place::SpaceBase {
				space_id,
				path: "out/a.txt".into(),
				unchanged_in: None,
			},
			..output(space_id, 1, "out/a.txt", b"page a")
		};
		let theirs = lineage::outputs::record_in(
			tx.as_mut(),
			&card.env.tenant,
			earlier,
			None,
			std::slice::from_ref(&base),
		)
		.await
		.unwrap();
		let seq = lineage::outputs::last_space_file_in(tx.as_mut(), &card.env.tenant, space_id)
			.await
			.unwrap()
			.unwrap();
		tx.commit().await.unwrap();

		let unchanged = Output {
			place: Place::Sandbox {
				path: "out/a.txt".into(),
				attached: None,
				unchanged_in: Some(lineage::outputs::SpaceBaseAt { space_id, seq }),
			},
			..base
		};
		let ids = card.finish(1, &[unchanged, own]).await;
		assert_eq!(ids[0], theirs[0]);
		let host = Host::Subject(&card.env.alice);
		let sample = crate::database::test_root(async |outside| {
			advance(
				outside,
				&card.federation,
				host,
				&card.at(Utc::now()),
				&card.reader(),
			)
			.await
		})
		.await
		.unwrap()
		.expect("the finished sample starts a check");
		let handed: BTreeSet<_> = sample
			.result
			.unwrap()
			.files
			.iter()
			.map(|file| file.deliverable)
			.collect();
		assert_eq!(handed, BTreeSet::from([ids[0], ids[1]]));
	});
}

/// A Space Base changes in place, so a proof covers only the one it read, also when
/// the same version returns after others.
#[rstest]
fn a_moved_space_base_is_read_again(#[from(database)] database: DatabaseFuture) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-space", 15).await;
		let read = "a".repeat(64);
		let mut tx = card.env.begin().await;
		let space_id = space_base(&card, &mut tx, &read).await;
		tx.commit().await.unwrap();
		let file = Output {
			place: Place::SpaceBase {
				space_id,
				path: "out/a.txt".into(),
				unchanged_in: None,
			},
			..output(space_id, 1, "out/a.txt", b"page a")
		};
		card.finish(1, &[file]).await;
		let reader = card.reader();
		let host = Host::Subject(&card.env.alice);
		let sample = crate::database::test_root(async |outside| {
			advance(
				outside,
				&card.federation,
				host,
				&card.at(Utc::now()),
				&reader,
			)
			.await
		})
		.await
		.unwrap()
		.expect("the finished sample starts a check");
		let Consumer::Reads { run, .. } = sample.consumer else {
			panic!("a Run of the collector reads the result");
		};
		let places = &sample.result.as_ref().unwrap().files[0].places;
		let from = |place: &DeliverableBinding, base: Option<&SpaceBaseRead>| {
			reader::read_places([Some(place)], base).unwrap()
		};
		let mut tx = card.env.begin().await;
		let read = base_read(&card, &mut tx, space_id, &read).await;
		assert!(read.position.is_some());
		tx.commit().await.unwrap();
		let other = SpaceBaseRead {
			version: Sha256Digest::parse(&"b".repeat(64)).unwrap(),
			..read.clone()
		};
		let earlier = SpaceBaseRead {
			position: None,
			..read.clone()
		};
		let copy = DeliverableBinding::ThreadAttachment {
			deliverable_id: places[0].deliverable_id(),
			thread_id: card.thread,
			attachment_id: Uuid::new_v4(),
			digest: places[0].digest().unwrap().clone(),
		};
		let mut tx = card.env.begin().await;
		for (proof, standing) in [
			(from(&places[0], Some(&read)), Standing::Unchanged),
			// Its content may have come or gone with the publication.
			(from(&places[0], Some(&other)), Standing::Busy),
			(from(&places[0], Some(&earlier)), Standing::Busy),
			(from(&places[0], None), Standing::Changed),
			// The consumer read a copy it can no longer reach. The same version of
			// the Base says nothing about the file that lies there.
			(from(&copy, Some(&read)), Standing::Changed),
		] {
			assert_eq!(
				reader
					.standing_in(&mut tx, &sample, run, Some(&proof))
					.await
					.unwrap(),
				standing
			);
		}
		// What was found stays so until the host's transaction ends.
		let hold = crate::apps::execution::repositories::task_pods::try_lock_space;
		let mut publication = card.env.begin().await;
		assert!(
			!hold(publication.as_mut(), &card.env.tenant, space_id)
				.await
				.unwrap()
		);
		tx.commit().await.unwrap();
		// A publication that came first leaves the question open.
		assert!(
			hold(publication.as_mut(), &card.env.tenant, space_id)
				.await
				.unwrap()
		);
		let mut tx = card.env.begin().await;
		let proof = from(&places[0], Some(&read));
		assert_eq!(
			reader
				.standing_in(&mut tx, &sample, run, Some(&proof))
				.await
				.unwrap(),
			Standing::Busy
		);
		tx.commit().await.unwrap();
		publication.rollback().await.unwrap();

		// Others publish Y and then X. The version is the one that was read again.
		let mut tx = card.env.begin().await;
		for content in [&b"page b"[..], b"page a"] {
			let worked = task(
				&card.env,
				&mut tx,
				card.thread,
				card.root_task,
				"Another Fold",
			)
			.await;
			let folded = Output {
				place: Place::SpaceBase {
					space_id,
					path: "out/a.txt".into(),
					unchanged_in: None,
				},
				..output(space_id, 1, "out/a.txt", content)
			};
			let producer = card
				.env
				.seed_agent_run(&mut tx, card.thread, worked, "research")
				.await;
			let recorded = lineage::outputs::record_in(
				tx.as_mut(),
				&card.env.tenant,
				worked,
				Some(producer.id),
				&[folded],
			)
			.await
			.unwrap();
			assert_eq!(recorded.len(), 1);
		}
		let now = base_read(&card, &mut tx, space_id, read.version.as_str()).await;
		assert!(now.position > read.position);
		tx.commit().await.unwrap();
		let mut tx = card.env.begin().await;
		for (base, standing) in [(&read, Standing::Busy), (&now, Standing::Unchanged)] {
			let proof = from(&places[0], Some(base));
			assert_eq!(
				reader
					.standing_in(&mut tx, &sample, run, Some(&proof))
					.await
					.unwrap(),
				standing
			);
		}
		tx.commit().await.unwrap();
	});
}

/// What a consumer reads now that finds `version` in the Space.
async fn base_read(
	card: &PilotCard,
	tx: &mut native::Transaction,
	space_id: Uuid,
	version: &str,
) -> SpaceBaseRead {
	SpaceBaseRead {
		version: Sha256Digest::parse(version).unwrap(),
		position: lineage::outputs::last_space_file_in(tx.as_mut(), &card.env.tenant, space_id)
			.await
			.unwrap(),
	}
}

/// Make `digest` the current version of the Base that the card's Thread mounts.
async fn space_base(card: &PilotCard, tx: &mut native::Transaction, digest: &str) -> Uuid {
	let space_id = crate::apps::workspaces::repositories::scratch::thread_space_id(
		tx.as_mut(),
		&card.env.tenant,
		card.thread,
	)
	.await
	.unwrap();
	let (sql, values) = Query::update()
		.table(Alias::new("execution_space_base_versions"))
		.value_expr(Alias::new("is_current"), Expr::value(false))
		.and_where(Expr::col("scratch_space_id").eq(Expr::value(space_id)))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await.unwrap();
	let (sql, values) = Query::insert()
		.into_table(Alias::new("execution_space_base_versions"))
		.columns(
			[
				"id",
				"tenant",
				"scratch_space_id",
				"digest",
				"manifest_bytes",
				"is_current",
				"created_at",
			]
			.map(Alias::new),
		)
		.values_panic([
			reinhardt::query::Value::from(Uuid::new_v4()),
			card.env.tenant.clone().into(),
			space_id.into(),
			digest.to_owned().into(),
			1_i64.into(),
			true.into(),
			Utc::now().into(),
		])
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await.unwrap();
	space_id
}

/// The Base moves between the lookups of two files. Both still come from the
/// version the pass began with, so its proof names the version it really read
/// and the move voids it.
#[rstest]
fn a_space_base_that_moves_between_two_files_is_read_as_one_version(
	#[from(database)] database: DatabaseFuture,
) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-space-moves", 15).await;
		let (before, after) = ("a".repeat(64), "b".repeat(64));
		let mut tx = card.env.begin().await;
		let space_id = space_base(&card, &mut tx, &before).await;
		tx.commit().await.unwrap();
		let files = ["out/a.txt", "out/b.txt"].map(|path| Output {
			place: Place::SpaceBase {
				space_id,
				path: path.into(),
				unchanged_in: None,
			},
			..output(space_id, 1, path, path.as_bytes())
		});
		card.finish(1, &files).await;
		let reader = card.reader();
		let host = Host::Subject(&card.env.alice);
		let sample = crate::database::test_root(async |outside| {
			advance(
				outside,
				&card.federation,
				host,
				&card.at(Utc::now()),
				&reader,
			)
			.await
		})
		.await
		.unwrap()
		.expect("the finished sample starts a check");
		let Consumer::Reads { run, .. } = sample.consumer else {
			panic!("a Run of the collector reads the result");
		};
		let files = &sample.result.as_ref().unwrap().files;
		assert_eq!(files.len(), 2);

		let tenant = card.env.tenant.as_str();
		let mut access = Access::begin(&card.federation.store, &card.env.alice)
			.await
			.unwrap();
		let space = reader::ThreadSpace::of(&mut access, tenant, card.thread, files)
			.await
			.unwrap();
		for (n, file) in files.iter().enumerate() {
			if n == 1 {
				// The Fold of another Run commits between the two files.
				let mut tx = card.env.begin().await;
				space_base(&card, &mut tx, &after).await;
				tx.commit().await.unwrap();
			}
			let DeliverableBinding::SpaceFile { path, .. } = &file.places[0] else {
				panic!("both files lie in the Space Base");
			};
			assert_eq!(
				reader::look_up(&mut access, tenant, space.as_ref(), file)
					.await
					.unwrap(),
				(reader::Lookup::InSpace(path.clone()), Some(&file.places[0]))
			);
		}
		access.finish(Ok(())).await.unwrap();
		let read = space.unwrap().seen().unwrap().unwrap();
		assert_eq!(read.version.as_str(), before.as_str());

		let mut tx = card.env.begin().await;
		let after = base_read(&card, &mut tx, space_id, &after).await;
		for (base, standing) in [(read, Standing::Busy), (after, Standing::Unchanged)] {
			let proof =
				reader::read_places(files.iter().map(|file| file.places.first()), Some(&base))
					.unwrap();
			assert_eq!(
				reader
					.standing_in(&mut tx, &sample, run, Some(&proof))
					.await
					.unwrap(),
				standing
			);
		}
		tx.commit().await.unwrap();
	});
}

/// A file with other content is tainted even when another one is gone, in
/// whichever order the consumer meets them.
#[rstest]
fn a_missing_file_does_not_hide_a_changed_one(#[from(database)] database: DatabaseFuture) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-both", 15).await;
		let changed = card.drive_file("out/a.txt", b"page b", b"page a").await;
		let Place::Drive {
			drive_id, version, ..
		} = changed.place
		else {
			unreachable!()
		};
		let absent = output(drive_id, version, "out/absent.txt", b"page");
		card.finish(1, &[changed, absent]).await;
		let reader = card.reader();
		let host = Host::Subject(&card.env.alice);
		let mut sample = crate::database::test_root(async |outside| {
			advance(
				outside,
				&card.federation,
				host,
				&card.at(Utc::now()),
				&reader,
			)
			.await
		})
		.await
		.unwrap()
		.expect("the finished sample starts a check");
		let Consumer::Reads { run, .. } = sample.consumer else {
			panic!("a Run of the collector reads the result");
		};
		for _ in 0..2 {
			let PilotReadOutcome::Read {
				observed,
				mismatched,
				..
			} = crate::database::test_root(async |outside| reader.read(outside, &sample, run).await)
				.await
			else {
				panic!("the changed file is a finding of its own");
			};
			let result = sample.result.as_mut().unwrap();
			assert_ne!(observed, result.digest);
			assert_eq!(mismatched.len(), 1);
			result.files.reverse();
		}
	});
}

/// A Drive file stays readable, but nothing starts on a result that a confirmed
/// taint reached.
#[rstest]
fn a_taint_of_the_sample_ends_the_proof_before_the_bulk_starts(
	#[from(database)] database: DatabaseFuture,
) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-tainted", 15).await;
		let file = card.drive_file("out/a.txt", b"page a", b"page a").await;
		let ids = card.finish(1, std::slice::from_ref(&file)).await;
		assert!(matches!(
			card.step(Utc::now(), &card.reader()).await,
			PilotVerificationStepResult::Verified { .. }
		));
		assert!(card.admitted(3).await);
		let mut tx = card.env.begin().await;
		lineage::record_digest_mismatch_taint_in(
			tx.as_mut(),
			&card.env.tenant,
			card.root_task,
			Uuid::new_v4(),
			ids[0],
			Sha256Digest::parse(file.digest.as_deref().unwrap()).unwrap(),
			Sha256Digest::parse(&"c".repeat(64)).unwrap(),
			&NonEmptyReason::parse("The file changed").unwrap(),
			Utc::now(),
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		card.recheck(&card.reader()).await;
		assert!(!card.admitted(3).await);
		assert_eq!(card.gate().await.sample_item(), Some(item(2).as_str()));
	});
}

/// Two teams of a Card may each have a queue of this name. The Conductor's resume
/// carries the name only, so it is refused with both teams instead of landing on
/// one of them.
#[rstest]
fn a_queue_name_of_two_teams_is_not_guessed(#[from(database)] database: DatabaseFuture) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "queue-of-two-teams", 2).await;
		let resume = async || {
			let mut access = Access::begin(&card.env.store, &card.env.alice)
				.await
				.unwrap();
			let conductor = RunInput::read_run(&mut **access.tx, card.conductor)
				.await
				.unwrap();
			let answer = super::super::super::resume_queue(
				&mut access,
				&card.federation,
				&conductor,
				&json!({"queue": QUEUE}),
				&Default::default(),
				"resume",
			)
			.await;
			access.finish(answer).await.unwrap()
		};
		let alone = resume().await;
		assert_eq!(alone["status"], "refused");
		let reason = alone["reason"].as_str().unwrap();
		assert!(!reason.contains(&card.thread.to_string()), "{reason}");

		let mut tx = card.env.begin().await;
		let (other, conductor) = card.env.seed_conducted_card(&mut tx, "Other team").await;
		apply_topology(&card.env, &mut tx, other, conductor.id).await;
		read(&mut tx, other)
			.await
			.change_in(&card.env.store, tx.as_mut(), enqueued(1), "enqueue".into())
			.await
			.unwrap();
		let plan = json!({
			"plan": {"revision": 1, "entries": {}},
			"cards": {"other": other},
			"results": [],
		});
		crate::database::lock_order::execute_row_update::<crate::domain::Thread>(
			tx.as_mut(),
			crate::database::lock_order::LockResource::Threads,
			card.thread,
			|update| {
				update
					.value(Alias::new("task_plan"), plan)
					.and_where(Expr::col("id").eq(Expr::value(card.thread)));
			},
		)
		.await
		.unwrap()
		.unwrap();
		tx.commit().await.unwrap();
		let shared = resume().await;
		assert_eq!(shared["status"], "refused");
		let reason = shared["reason"].as_str().unwrap();
		for team in [card.thread, other] {
			assert!(reason.contains(&team.to_string()), "{reason}");
		}

		// The other team ends normally. Nothing stops it, but it has no work to resume.
		let mut tx = card.env.begin().await;
		let worked = task(&card.env, &mut tx, other, conductor.task_id, "Item").await;
		work_queue_signals::mark_work_queue_item(&mut tx, &card.env.tenant, worked)
			.await
			.unwrap();
		for (key, change) in [
			(
				"dispatch",
				Change::ItemDispatched {
					queue: QUEUE.into(),
					item: item(1),
					task: worked,
					investigate: false,
					budget_refused: false,
					thread: Some(other),
				},
			),
			(
				"settle",
				Change::Settled {
					queue: QUEUE.into(),
					item: item(1),
					task: worked,
					outcome: Outcome::Completed {
						summary: Some(TEXT.into()),
						acp: None,
					},
				},
			),
		] {
			read(&mut tx, other)
				.await
				.change_in(&card.env.store, tx.as_mut(), change, key.into())
				.await
				.unwrap();
		}
		assert_eq!(
			super::super::super::plan::execution_of(&read(&mut tx, other).await),
			aidash_domain::topology::task_plan::Execution::Finished
		);
		tx.commit().await.unwrap();
		assert_eq!(resume().await, alone, "only the working team is meant");
	});
}

#[rstest]
fn the_third_failed_sample_opens_an_intervention_that_a_retry_ends(
	#[from(database)] database: DatabaseFuture,
) {
	on_deep_stack(database, |database| async move {
		let card = PilotCard::new(&database, "pilot-rotation", 15).await;
		let reader = scripted(Answer::Changed);
		for n in 1..=3 {
			let path = format!("out/{n}.txt");
			let file = card
				.drive_file(&path, path.as_bytes(), path.as_bytes())
				.await;
			card.finish(n, &[file]).await;
			let result = card.step(Utc::now(), &reader).await;
			assert_eq!(
				result,
				PilotVerificationStepResult::RepairableFailure {
					attempts: n as u32,
					taint_recorded: true,
					intervention: (n == 3)
						.then_some(PilotInterventionReason::RepairBudgetExhausted),
				}
			);
		}
		assert!(card.dispatch(4).await.is_err());
		assert_eq!(card.conductor_notices("needs a decision").await, 1);
		let epoch = card.gate().await.epoch().unwrap();
		// The Conductor names the team, as another one may have such a queue.
		let mut access = Access::begin(&card.env.store, &card.env.alice)
			.await
			.unwrap();
		let conductor = RunInput::read_run(&mut **access.tx, card.conductor)
			.await
			.unwrap();
		let mut call = json!({
			"team": card.collector_task,
			"queue": QUEUE,
			"epoch": epoch,
			"decision": "waive",
			"reason": "The text is enough",
		});
		let other = decide_as_conductor(&mut access, &card.federation, &conductor, &call).await;
		assert!(matches!(other, Err(Error::NotFound(_))));
		call.as_object_mut().unwrap().remove("team");
		let unnamed = decide_as_conductor(&mut access, &card.federation, &conductor, &call).await;
		assert!(matches!(
			unnamed,
			Err(Error::ToolRefused(refusal)) if refusal == CallRefusal::PilotTeamMissing.refused()
		));
		access.finish(Ok(())).await.unwrap();
		assert_eq!(card.gate().await.epoch(), Some(epoch));
		assert_eq!(
			card.conductor_notices(&format!("for team {}", card.thread))
				.await,
			1
		);
		crate::database::run_owner(crate::database::run_root(async |outside| {
			decide_as_person(
				outside,
				&card.federation,
				Actor::Subject(card.env.alice.clone()),
				card.thread,
				QUEUE,
				epoch,
				&Decision::parse("retry", "The scanner is repaired").unwrap(),
			)
			.await
		}))
		.await
		.unwrap();
		let gate = card.gate().await;
		assert_eq!(gate.repair_attempts_used(), Some(0));
		let next = gate.sample_item().unwrap().to_owned();
		let queue = card.state().await.runtime.queues[QUEUE].state.clone();
		assert!(queue.item_admitted(&next, Utc::now()));
	});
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
	let (result, statements) = crate::egress_tests::statements::recorded(RunInput::team_message(
		tx.as_mut(),
		env.node.as_str(),
		hub_run.id,
		&message,
		"team:spoke-note-1",
		near_limit,
	))
	.await;
	result.unwrap();
	let writes = statements.iter().filter(|sql| {
		sql.contains("run_inputs") && (sql.contains("INSERT INTO") || sql.contains("UPDATE "))
	});
	assert_eq!(writes.count(), 1, "a fresh input needs only one write");
	// Check before redelivery, which can repair a missing message ID.
	let first = RunInput::for_run(tx.as_mut(), hub_run.id).await.unwrap();
	assert_eq!(first[0].message_id, Some(message.id));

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
