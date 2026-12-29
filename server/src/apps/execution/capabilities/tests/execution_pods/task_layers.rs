//! Ended Task Layers: release after the final copy is saved, discard of one
//! that could not be saved, and the read of a discarded Layer (#1402, #1407,
//! ADR 0180). A shell command places a real Task Pod and Layer through the
//! fake Runner; the Task Layer machine (#1731) then stops the Pod, takes the
//! final copy from the Runner's `/v2/layer/checkpoint` archive and deletes
//! the volume.
use super::*;
use aidash_server::database::fixture::PoolFixture as _;
use reinhardt::query::ExprTrait as _;

/// An ended Task whose Layer sits on a stopped Pod.
pub(super) struct Ended {
	pub(super) run: aidash_server::domain::Run,
	space: Uuid,
	layer: Uuid,
}

impl Pod {
	/// Place a Layer with one command and end the Task.
	async fn ended_layer(&self) -> Ended {
		let ended = self.placed_layer().await;
		self.end(&ended).await;
		ended
	}

	/// Place a Layer with one command; the Task is still running.
	async fn placed_layer(&self) -> Ended {
		let run = self.admit().await;
		self.place(run).await
	}

	/// Place `run`'s Layer. Without one its reads answer from the Space Base and
	/// no Pod is asked (ADR 0180).
	pub(super) async fn place(&self, run: aidash_server::domain::Run) -> Ended {
		let space = self.scratch_space(&run).await;
		let worker = CapabilityWorker::start(self);
		let (status, admitted) = self
			.shell(
				run.id,
				json!({"idempotency_key":Uuid::new_v4(),"command":"echo layer","expected_revision":1,"timeout_seconds":30}),
			)
			.await;
		assert_eq!(status, 200, "{admitted}");
		self.poll_until(run.id, &admitted["operation_id"], &["completed"])
			.await;
		worker.stop().await;
		let layer = sqlx::query_scalar("SELECT id FROM execution_task_layers WHERE task_id = $1")
			.bind(run.task_id)
			.fetch_one(self.f.store.pool.fixture_driver())
			.await
			.unwrap();
		Ended { run, space, layer }
	}

	/// End the Task. A running capability worker delivers the end to the
	/// Layer machine, which stops the Pod and saves the final copy.
	async fn end(&self, ended: &Ended) {
		let mut tx = self
			.f
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Tasks,
			vec![aidash_server::database::lock_order::LockKey::Uuid(
				ended.run.task_id,
			)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update.value("status", "FAILED").and_where(
					reinhardt::query::Expr::col("id")
						.eq(reinhardt::query::Expr::value(ended.run.task_id)),
				);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	/// `(released, discarded, discarded_by, has_volume)` of the Layer:
	/// released means released with its work kept, not discarded.
	async fn layer_state(&self, ended: &Ended) -> (bool, bool, Option<String>, bool) {
		sqlx::query_as(
			"SELECT state = 'released' AND NOT discarded, discarded, discarded_by, has_volume
			 FROM execution_task_layers WHERE id = $1",
		)
		.bind(ended.layer)
		.fetch_one(self.f.store.pool.fixture_driver())
		.await
		.unwrap()
	}

	/// A Layer that could not be saved: its Task ended, its Pod stopped and
	/// five attempts at the final copy failed, so the Layer machine left it
	/// Unsaved.
	async fn unsaved(&self, ended: &Ended) {
		self.end(ended).await;
		self.runner.lock().pods.clear();
		let pool = self.f.store.pool.fixture_driver();
		sqlx::query(
			"UPDATE execution_task_pods SET state = 'stopped', uid = NULL, node = NULL,
			 ready = false, ensured_at = NULL, lease_expires_at = NULL, generation = generation + 1
			 WHERE layer_id = $1",
		)
		.bind(ended.layer)
		.execute(pool)
		.await
		.unwrap();
		sqlx::query(
			"UPDATE execution_task_layers SET state = 'unsaved', purpose = 'end', task_ended = true,
			 task_generation = task_generation + 1 WHERE id = $1",
		)
		.bind(ended.layer)
		.execute(pool)
		.await
		.unwrap();
	}

	async fn discard(&self, token: &str, ended: &Ended) -> (u16, Value) {
		request(
			&self.app,
			token,
			"DELETE",
			&format!(
				"/api/scratch-spaces/{}/task-layers/{}",
				ended.space, ended.layer
			),
			Value::Null,
		)
		.await
	}

	async fn save_again(&self, token: &str, ended: &Ended) -> (u16, Value) {
		request(
			&self.app,
			token,
			"POST",
			&format!(
				"/api/scratch-spaces/{}/task-layers/{}/save-again",
				ended.space, ended.layer
			),
			Value::Null,
		)
		.await
	}

	/// Replace the Tenant policy with deny rules on `actions` of `kind` for `subject`.
	async fn deny(&self, subject: &str, actions: &[(&str, &str)]) {
		let mut policy = self.policy.clone();
		for (kind, action) in actions {
			policy["policies"].as_array_mut().unwrap().push(json!({
				"id": format!("deny-{subject}-{action}"), "effect": "deny",
				"subjects": {"ids": [subject]}, "actions": [action],
				"resources": {"kinds": [kind]},
			}));
		}
		common::replace_policy(&self.f.store, "acme", policy).await;
	}

	async fn wait_for(
		&self,
		ended: &Ended,
		wanted: impl Fn(&(bool, bool, Option<String>, bool)) -> bool,
	) {
		let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
		loop {
			let state = self.layer_state(ended).await;
			if wanted(&state) {
				return;
			}
			if tokio::time::Instant::now() >= deadline {
				let pool = self.f.store.pool.fixture_driver();
				let rows: Vec<(String, String, String, Option<String>, i64)> = sqlx::query_as(
					"SELECT p.state, t.status, l.state, l.purpose, l.task_generation
					 FROM execution_task_layers l JOIN execution_task_pods p ON p.layer_id = l.id
					 JOIN tasks t ON t.id = l.task_id WHERE l.id = $1",
				)
				.bind(ended.layer)
				.fetch_all(pool)
				.await
				.unwrap();
				let checkpoints: Vec<(String, String, i32)> = sqlx::query_as(
					"SELECT kind, state, attempts FROM execution_layer_checkpoints WHERE layer_id = $1 ORDER BY position",
				)
				.bind(ended.layer)
				.fetch_all(pool)
				.await
				.unwrap();
				panic!(
					"the Layer never reached the wanted state: {state:?} {rows:?} {checkpoints:?}"
				);
			}
			tokio::time::sleep(Duration::from_millis(200)).await;
		}
	}
}

/// #1402 decision 1 with #1731: the volume of an ended Task goes only after
/// the copy taken once its Pod stopped is saved; a copy that fails keeps it.
#[rstest::rstest]
#[tokio::test]
async fn release_frees_an_ended_layer_once_its_final_copy_is_saved(#[future] pod: Pod) {
	let p = pod.await;
	let ended = p.ended_layer().await;
	p.runner.lock().checkpoint_error = Some(runner::refusal(500, "checkpoint_failed"));

	// The copy fails, so the volume stays however long the release pass runs.
	let worker = CapabilityWorker::start(&p);
	tokio::time::sleep(Duration::from_secs(7)).await;
	let (released, discarded, _, volume) = p.layer_state(&ended).await;
	assert!(
		!released && !discarded && volume,
		"kept while no copy is saved"
	);
	assert_eq!(p.runner.calls("/v2/layer/release"), 0);

	// The next attempt succeeds; the volume goes once.
	p.runner.lock().checkpoint_error = None;
	sqlx::query("UPDATE execution_layer_checkpoints SET retry_at = now() WHERE layer_id = $1")
		.bind(ended.layer)
		.execute(p.f.store.pool.fixture_driver())
		.await
		.unwrap();
	p.wait_for(&ended, |state| state.0).await;
	let (released, discarded, _, volume) = p.layer_state(&ended).await;
	assert!(
		released && !discarded && !volume,
		"released: {released} {volume}"
	);
	assert_eq!(
		p.runner.calls("/v2/layer/release"),
		1,
		"the Runner deleted the volume once"
	);
	worker.stop().await;
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn released_layer_reads_do_not_place_another_pod(#[future] pod: Pod) {
	let p = pod.await;
	let ended = p.ended_layer().await;
	let worker = CapabilityWorker::start(&p);
	p.wait_for(&ended, |state| state.0).await;
	worker.stop().await;

	let url = format!("/api/executions/{}/files/search", ended.run.id);
	for task in [None, Some(ended.run.task_id)] {
		let (status, result) = p
			.post(
				&url,
				json!({"scope":"scratch","mode":"path","query":"","task":task}),
			)
			.await;
		assert_eq!(status, 200, "{result}");
		assert_eq!(result["matches"], json!([]), "{result}");
		assert_eq!(result["read"]["source"], "task_layer", "{result}");
		assert_eq!(result["read"]["task"], ended.run.task_id.to_string());
		assert_eq!(result["read"]["released"], true);
		assert_eq!(result["read"]["live"], false);
	}
	let (status, absent) = p
		.post(
			&url,
			json!({"scope":"scratch","mode":"path","query":"","path":"unknown"}),
		)
		.await;
	assert_eq!(status, 400, "{absent}");
	assert_eq!(absent["error"]["code"], "file_not_found", "{absent}");
	assert_eq!(
		absent["error"]["message"], "No file at that path is in this Scratch Space.",
		"{absent}"
	);

	// This empty saved tree must answer the read without a Runner.
	let (status, missing) = p
		.post(
			&format!("/api/executions/{}/files/read", ended.run.id),
			json!({"path":"missing.txt","representation":"text"}),
		)
		.await;
	assert_eq!(status, 400, "{missing}");
	assert_eq!(missing["error"]["code"], "file_not_found", "{missing}");
	assert_eq!(
		missing["error"]["message"], "No file at that path is in this Scratch Space.",
		"{missing}"
	);
	assert_eq!(p.layer_state(&ended).await, (true, false, None, false));
	p.close().await;
}

/// #1402 decisions 8 and 9: a participant of the Thread or the administrator
/// of the Scratch Space discards a Layer that could not be saved; a Run (an
/// Agent) cannot. Discarding deletes the volume, and a read of the Layer says
/// who discarded it and when (decision 10).
#[rstest::rstest]
#[tokio::test]
async fn only_a_person_discards_an_unsaved_layer_and_a_read_names_who_and_when(#[future] pod: Pod) {
	let p = pod.await;
	let ended = p.placed_layer().await;
	let (status, second) = p
		.post(
			&format!("/api/threads/{}/tasks", ended.run.thread_id),
			json!({"title":"Reader","description":"Read the first Task's work","parent_id":ended.run.task_id}),
		)
		.await;
	assert_eq!(status, 200, "{second}");
	p.unsaved(&ended).await;
	let agent = p.runner.bodies("/v2/commands/submit")[0]["proxy_credential"]
		.as_str()
		.unwrap()
		.to_owned();
	// bob neither takes part in the Thread nor may he act on it, yet he
	// administers the Node, and with it the Node's default Scratch Space.
	p.deny(
		"bob",
		&[("thread", "thread.read"), ("thread", "message.create")],
	)
	.await;
	let bob = common::subject_credential(&p.f.store, "acme", "bob").await;

	// The Run's own credential is an Agent's: refused, nothing deleted.
	let (status, refused) = p.discard(&agent, &ended).await;
	assert!(matches!(status, 401 | 403), "{status} {refused}");
	assert_eq!(p.layer_state(&ended).await, (false, false, None, true));
	assert_eq!(p.runner.calls("/v2/layer/release"), 0);

	// An administrator of the space who is no participant may discard.
	let (status, done) = p.discard(&bob, &ended).await;
	assert_eq!(status, 200, "{done}");
	let worker = CapabilityWorker::start(&p);
	p.wait_for(&ended, |state| !state.3).await;
	worker.stop().await;
	let (released, discarded, by, volume) = p.layer_state(&ended).await;
	assert!(!released && discarded && !volume);
	assert_eq!(by.as_deref(), Some("bob"));
	assert_eq!(
		p.runner.calls("/v2/layer/release"),
		1,
		"discarding deletes the volume"
	);
	// The Layer cannot be discarded twice.
	let (status, again) = p.discard(&bob, &ended).await;
	assert_eq!(status, 409, "{again}");

	let (status, own) = p
		.post(
			&format!("/api/executions/{}/files/read", ended.run.id),
			json!({"path":"layer.txt","representation":"text"}),
		)
		.await;
	assert_eq!(status, 400, "{own}");
	assert_eq!(own["error"]["code"], "task_layer_discarded", "{own}");
	let notice = own["error"]["message"].as_str().unwrap_or_default();
	assert!(
		notice.contains(&format!(
			"The Task Layer of Task {} was discarded",
			ended.run.task_id
		)) && notice.contains(r#""discarded_by":"bob""#)
			&& notice.contains(r#""discarded_at":""#),
		"{own}"
	);

	// Another Task reads the discarded Layer: it learns who and when.
	let (status, delegated) = p
		.post(
			&format!("/api/tasks/{}/delegate", second["id"].as_str().unwrap()),
			json!({"node_id":p.f.config.deployment,"agent":{"id":"research","version":"1.1.0"}}),
		)
		.await;
	assert_eq!(status, 200, "{delegated}");
	let reader = aidash_server::database::test_root(async |outside| {
		p.f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.task_id.to_string() == second["id"].as_str().unwrap())
	.unwrap();
	p.runner.script([call(
		"file_read",
		json!({"path":"layer.txt","task":ended.run.task_id.to_string()}),
	)]);
	let current = p.drive(reader.id).await;
	// The whole result: `tool_results` keeps only the quoted words of a refusal.
	let read = current
		.context
		.events()
		.find_map(|event| match event {
			aidash_server::context::ContextEvent::Tool { call, result, .. }
				if call.name == "file_read" =>
			{
				Some(result.to_string())
			}
			_ => None,
		})
		.expect("a file_read result");
	assert!(
		read.contains(&format!(
			"The Task Layer of Task {} was discarded",
			ended.run.task_id
		)) && read.contains("bob")
			&& read.contains("no copy exists"),
		"{read}"
	);
	p.close().await;
}

/// A participant of the Thread who does not administer the space may discard.
#[rstest::rstest]
#[tokio::test]
async fn a_participant_who_does_not_administer_the_space_discards_an_unsaved_layer(
	#[future] pod: Pod,
) {
	let p = pod.await;
	let ended = p.ended_layer().await;
	p.unsaved(&ended).await;
	// bob administers nothing and may not act on the Thread: refused.
	p.deny(
		"bob",
		&[
			("node", "node.administer"),
			("thread", "thread.read"),
			("thread", "message.create"),
		],
	)
	.await;
	let bob = common::subject_credential(&p.f.store, "acme", "bob").await;
	let (status, refused) = p.discard(&bob, &ended).await;
	assert_eq!(status, 403, "{refused}");
	assert!(!p.layer_state(&ended).await.1);

	// alice opened the Thread, but may not administer the Node either.
	p.deny("alice", &[("node", "node.administer")]).await;
	let (status, done) = p.discard(&p.token.clone(), &ended).await;
	assert_eq!(status, 200, "{done}");
	let worker = CapabilityWorker::start(&p);
	p.wait_for(&ended, |state| !state.3).await;
	worker.stop().await;
	let (_, discarded, by, volume) = p.layer_state(&ended).await;
	assert!(discarded && !volume);
	assert_eq!(by.as_deref(), Some("alice"));
	p.close().await;
}

/// A participant of the Thread or administrator of the Scratch Space may retry
/// saving an Unsaved Layer via `save-again`; an Agent or unauthorized person
/// is refused, and a non-Unsaved Layer returns 409.
#[rstest::rstest]
#[tokio::test]
async fn only_a_person_retries_saving_an_unsaved_layer_over_http(#[future] pod: Pod) {
	let p = pod.await;
	let ended = p.placed_layer().await;
	let (status, early) = p.save_again(&p.token.clone(), &ended).await;
	assert_eq!(status, 409, "{early}");

	p.unsaved(&ended).await;
	let agent = p.runner.bodies("/v2/commands/submit")[0]["proxy_credential"]
		.as_str()
		.unwrap()
		.to_owned();
	p.deny(
		"bob",
		&[
			("node", "node.administer"),
			("thread", "thread.read"),
			("thread", "message.create"),
		],
	)
	.await;
	let bob = common::subject_credential(&p.f.store, "acme", "bob").await;

	let (status, layers) = request(
		&p.app,
		&p.token,
		"GET",
		&format!("/api/scratch-spaces/{}/layers", ended.space),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{layers}");
	let entry = layers
		.as_array()
		.unwrap()
		.iter()
		.find(|item| item["layer_id"] == ended.layer.to_string())
		.unwrap();
	assert_eq!(entry["unsaved"], true, "{entry}");
	assert_eq!(entry["may_save_again"], true, "{entry}");

	let (status, refused) = p.save_again(&agent, &ended).await;
	assert!(matches!(status, 401 | 403), "{status} {refused}");
	let (status, refused) = p.save_again(&bob, &ended).await;
	assert_eq!(status, 403, "{refused}");

	let (status, retried) = p.save_again(&p.token.clone(), &ended).await;
	assert_eq!(status, 200, "{retried}");
	assert_eq!(retried, json!({"sent": true}));

	let (status, twice) = p.save_again(&p.token.clone(), &ended).await;
	assert_eq!(status, 409, "{twice}");

	let worker = CapabilityWorker::start(&p);
	p.wait_for(&ended, |state| state.0).await;
	worker.stop().await;
	let (released, discarded, _, volume) = p.layer_state(&ended).await;
	assert!(released && !discarded && !volume);
	p.close().await;
}

/// ADR 0194, #1384: a Topology restart replaces a Participant's Task, and the
/// new Task takes over the old Task's Layer, volume included, with a notice
/// for its first Stint. The fake Runner stands in for the real Pods the
/// ignored live scenario needs (#1425).
#[rstest::rstest]
#[tokio::test]
async fn a_restarted_worker_continues_in_the_stopped_workers_task_layer(#[future] pod: Pod) {
	let p = pod.await;
	let capabilities = CapabilityWorker::start(&p);
	let address =
		aidash_domain::nodes::NodeAddress::derived(p.f.config.deployment.as_str(), "acme");
	let mut policy = serde_json::from_value(p.policy.clone()).unwrap();
	aidash_application::registry::system::install_subjects(&mut policy, &address);
	common::replace_policy(&p.f.store, "acme", json!(policy)).await;
	let doc = json!({
		"participants":[{"id":"worker","agent":"research@1.1.0","why":"standard"}],
		"threads":[],
		"entry_points":["worker"],"exit_points":["worker"],"why_entry_exit":"standard"
	});
	let (status, opened) = p
		.post(
			"/api/threads",
			json!({
				"request":"Keep a file across a restart.",
				"node":address.node,
				"task_model":{"model":{"id":"model","version":"1.0.0"}}
			}),
		)
		.await;
	assert_eq!(status, 200, "{opened}");
	let root: Uuid = serde_json::from_value(opened["id"].clone()).unwrap();
	p.runner.script([
		call(
			"goal_propose",
			json!({"goal":"Keep a file across a restart."}),
		),
		call("topology_apply", json!({"document":doc.to_string()})),
		call("work_handoff", json!({"instruction":"Write the file."})),
	]);
	p.runner.script_for("worker", [
		// Leave a live command on the Layer, but return the assignment.
		// Cancelling a holder with unfinished work stops the team (ADR 0216).
		call(
			"shell",
			json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"command":"sleep 600","background":true,"timeout_seconds":600}),
		),
		call("work_return", json!({"content":"The file is ready."})),
	]);
	let harness = aidash_server::harness::Harness {
		federation: p.f.clone(),
	};
	let pool = p.f.store.pool.fixture_driver();
	let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
	// The first worker's Task and its Layer.
	let (old_task, layer) = loop {
		let found: Option<(Uuid, Uuid)> = sqlx::query_as(
			"SELECT l.task_id, l.id FROM execution_task_layers l JOIN tasks t ON t.id = l.task_id WHERE t.title = 'worker'",
		)
		.fetch_optional(pool)
		.await
		.unwrap();
		if let Some(found) = found {
			break found;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"the first worker never got a Layer"
		);
		if !harness.worker_once().await.unwrap() {
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	};
	let old_run: Uuid = sqlx::query_scalar("SELECT id FROM task_executions WHERE task_id = $1")
		.bind(old_task)
		.fetch_one(pool)
		.await
		.unwrap();
	// Start the command deadline after the participant receives its Layer.
	let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
	loop {
		let current = aidash_server::database::test_root(async |outside| {
			p.f.store.run(outside, &TEST_FIXTURE, old_run).await
		})
		.await
		.unwrap();
		if current.recovery.team_wait {
			assert_eq!(p.runner.calls("/v2/commands/submit"), 1);
			break;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"worker did not return its work: {:?} {:?}",
			current.causes,
			tool_results(&current)
		);
		if !harness.worker_once().await.unwrap() {
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	}
	// Only the participant has a Layer. Its nested Thread has no number.
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let number: i64 = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("card_number"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(root)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(pool)
	.await
	.unwrap();
	p.runner
		.lock()
		.files
		.insert("report.txt".into(), b"worker report".to_vec());
	let url = format!("/api/executions/{old_run}/files/search");
	let (status, result) = p
		.post(
			&url,
			json!({"scope":"scratch","mode":"path","query":"","task":format!("#{number}")}),
		)
		.await;
	assert_eq!(status, 200, "{result}");
	assert_eq!(result["read"]["source"], "own_task_layer", "{result}");
	assert_eq!(result["matches"][0]["path"], "report.txt", "{result}");
	// The Conductor has no Layer of its own: the number names the worker's.
	let conductor: Uuid = sqlx::query_scalar(
		&Query::select()
			.column(("task_executions", "id"))
			.from("task_executions")
			.join(
				reinhardt::query::JoinType::InnerJoin,
				"tasks",
				Expr::col(("tasks", "id")).equals(("task_executions", "task_id")),
			)
			.and_where(Expr::col(("tasks", "thread_id")).eq(Expr::value(root)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(pool)
	.await
	.unwrap();
	let url = format!("/api/executions/{conductor}/files/search");
	let search = |task: String| json!({"scope":"scratch","mode":"path","query":"","task":task});
	let (status, result) = p.post(&url, search(format!("#{number}"))).await;
	assert_eq!(status, 200, "{result}");
	assert_eq!(result["read"]["source"], "task_layer", "{result}");
	assert_eq!(result["read"]["task"], json!(old_task), "{result}");
	assert_eq!(result["read"]["live"], true, "{result}");
	assert_eq!(result["matches"][0]["path"], "report.txt", "{result}");
	// Another number is no Card of this tree.
	let (status, result) = p.post(&url, search(format!("#{}", number + 1000))).await;
	assert_eq!(status, 404, "{result}");
	// Exercise hand-over before a checkpoint pass can release the ended volume.
	capabilities.stop().await;
	let (status, stopped) = p
		.post(
			&format!("/api/executions/{old_run}/control"),
			json!({"action":"cancel"}),
		)
		.await;
	assert_eq!(status, 200, "{stopped}");
	// The Conductor restarts the stopped worker with the same Topology.
	p.runner.script([
		call(
			"topology_apply",
			json!({"document":doc.to_string(),"revision":1}),
		),
		call("work_handoff", json!({"instruction":"Read the file."})),
	]);
	let (status, message) = p
		.post(
			&format!("/api/threads/{root}/channel-messages"),
			json!({"content":"The worker stopped. Start it again.","idempotency_key":Uuid::new_v4()}),
		)
		.await;
	assert_eq!(status, 200, "{message}");
	aidash_server::database::test_root(async |outside| {
		aidash_server::apps::workspaces::services::reopening::sweep(outside, &p.f).await
	})
	.await
	.unwrap();
	// Bound the restart from its own trigger, independently of initial
	// placement and the first worker's command.
	let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
	let owner = loop {
		let owner: Uuid =
			sqlx::query_scalar("SELECT task_id FROM execution_task_layers WHERE id = $1")
				.bind(layer)
				.fetch_one(pool)
				.await
				.unwrap();
		if owner != old_task {
			break owner;
		}
		if tokio::time::Instant::now() >= deadline {
			let runs = aidash_server::database::test_root(async |outside| {
				p.f.store.runs(outside, &TEST_FIXTURE).await
			})
			.await
			.unwrap();
			panic!(
				"the Layer stayed with the stopped Task: {:?}",
				runs.iter()
					.map(|run| (&run.agent_id, run.phase(), &run.causes, tool_results(run)))
					.collect::<Vec<_>>()
			);
		}
		if !harness.worker_once().await.unwrap() {
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	};
	let (old_status, new_title): (String, String) = sqlx::query_as(
		"SELECT (SELECT status FROM tasks WHERE id = $1), (SELECT title FROM tasks WHERE id = $2)",
	)
	.bind(old_task)
	.bind(owner)
	.fetch_one(pool)
	.await
	.unwrap();
	assert_eq!(old_status, "CANCELLED");
	assert_eq!(
		new_title, "worker",
		"the restarted Participant owns the Layer"
	);
	let (notices, pods): (Value, i64) = sqlx::query_as(
		"SELECT stint_notices, (SELECT count(*) FROM execution_task_pods WHERE layer_id = $1) FROM execution_task_layers WHERE id = $1",
	)
	.bind(layer)
	.fetch_one(pool)
	.await
	.unwrap();
	use aidash_domain::agent_result::{Notify, PodNotice};
	let notices: Vec<PodNotice> = serde_json::from_value(notices).unwrap();
	let takeover = notices
		.iter()
		.find(|notice| **notice == PodNotice::TakenOver { from: old_task })
		.expect("the Layer records the Task it came from");
	assert_eq!(
		takeover.notice().message().to_string(),
		format!(
			"This Task continues in the Task Layer of Task {old_task}, which a Topology restart replaced."
		)
	);
	assert_eq!(pods, 1, "the volume's Pod went with the Layer");
	p.close().await;
}

/// #1384 decisions 6, 10 and 11 with #1402: a Task whose Pod does not fit
/// waits and says which Layer holds the room; once the holder's Task ended
/// and its newest checkpoint is saved, release frees the room and the wait
/// ends in the Task's own Pod.
#[rstest::rstest]
#[case::saved(false)]
#[case::missing_after_prune(true)]
#[tokio::test]
async fn a_task_waits_for_room_naming_the_holder_until_the_ended_layer_is_released(
	#[case] missing: bool,
	#[future] pod: Pod,
) {
	let p = pod.await;
	// Room for exactly one 8 GiB Task Pod in the Scratch Space.
	let admin = common::BrowserMapping::new(&p.f, "acme", "alice").await;
	let (status, configured) = admin
		.send(
			"PUT",
			"/api/tenants/acme/execution-settings",
			json!({"expected_revision":0,"lease_recovery_limit":5,
				"task_pod":{"storage_bytes":8_u64 << 30,"cpu_millis":750}}),
		)
		.await;
	assert_eq!(status, 200, "{configured}");
	let first_run = p.admit().await;
	let space = p.scratch_space(&first_run).await;
	let (status, scratch) = request(
		&p.app,
		&p.token,
		"GET",
		&format!("/api/scratch-spaces/{space}"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{scratch}");
	let mut settings = scratch["settings"].clone();
	settings["capacity_bytes"] = json!(8_u64 << 30);
	settings["cpu_millis"] = json!(1000);
	settings["memory_bytes"] = json!(2_u64 << 30);
	let (status, saved) = request(
		&p.app,
		&p.token,
		"PUT",
		&format!("/api/scratch-spaces/{space}/settings"),
		json!({"revision":scratch["revision"],"settings":settings}),
	)
	.await;
	assert_eq!(status, 200, "{saved}");
	let worker = CapabilityWorker::start(&p);
	let (status, started) = p
		.shell(
			first_run.id,
			json!({"idempotency_key":Uuid::new_v4(),"command":"echo first","expected_revision":1,"timeout_seconds":30}),
		)
		.await;
	assert_eq!(status, 200, "{started}");
	p.poll_until(first_run.id, &started["operation_id"], &["completed"])
		.await;

	// A Task of another Thread in the same Scratch Space has no room left.
	let (status, thread) = p
		.post(
			"/api/threads",
			json!({"title":"Second","request":"Needs its own Task Layer","target_kind":"node",
				"target":{"id":aidash_domain::nodes::NodeName::derived("acme"),"version":"1"}}),
		)
		.await;
	assert_eq!(status, 200, "{thread}");
	let second: Uuid = serde_json::from_value(thread["task"]["id"].clone()).unwrap();
	let (status, delegated) = p
		.post(
			&format!("/api/tasks/{second}/delegate"),
			json!({"node_id":p.f.config.deployment,"agent":{"id":"research","version":"1.1.0"}}),
		)
		.await;
	assert_eq!(status, 200, "{delegated}");
	let second_run = aidash_server::database::test_root(async |outside| {
		p.f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.task_id == second)
	.unwrap();
	let second_input = json!({"idempotency_key":Uuid::new_v4(),"command":"echo second","expected_revision":1,"timeout_seconds":30});
	let (status, refused) = p.shell(second_run.id, second_input.clone()).await;
	assert_eq!(status, 503, "{refused}");
	assert_eq!(refused["error"]["code"], "TASK_POD_CAPACITY_PENDING");
	assert_eq!(refused["error"]["retryable"], true, "{refused}");
	let reason = refused["error"]["message"].as_str().unwrap();
	assert!(
		reason.contains("does not fit") && reason.contains("Held by"),
		"{reason}"
	);
	assert!(
		reason.contains(&first_run.task_id.to_string()[..8]),
		"the reason names the holder: {reason}"
	);
	let held: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM execution_task_pods WHERE task_id = $1 AND layer_id IS NOT NULL",
	)
	.bind(second)
	.fetch_one(p.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(held, 0, "no Pod was placed for the waiting Task");

	// End the holder. The ordinary worker either saves the final copy and
	// deletes the volume, or finds the claim gone with no copy saved.
	worker.stop().await;
	let first = Ended {
		layer: sqlx::query_scalar("SELECT id FROM execution_task_layers WHERE task_id = $1")
			.bind(first_run.task_id)
			.fetch_one(p.f.store.pool.fixture_driver())
			.await
			.unwrap(),
		run: first_run,
		space,
	};
	if missing {
		p.runner.lock().missing_layer = Some(first.layer.to_string());
	}
	p.end(&first).await;
	let _worker = CapabilityWorker::start(&p);
	if missing {
		p.wait_for(&first, |state| !state.3).await;
		assert_eq!(p.runner.calls("/v2/layer/release"), 0);
		let (status, layers) = request(
			&p.app,
			&p.token,
			"GET",
			&format!("/api/scratch-spaces/{space}/layers"),
			Value::Null,
		)
		.await;
		assert_eq!(status, 200, "{layers}");
		let holder = layers
			.as_array()
			.unwrap()
			.iter()
			.find(|entry| entry["layer_id"] == first.layer.to_string())
			.unwrap();
		assert_eq!(holder["volume_status"], "missing", "{holder}");
		assert_eq!(holder["readable_version"], false);
		assert_eq!(holder["unsaved"], false);
		assert_eq!(holder["may_discard"], false);
	} else {
		p.wait_for(&first, |state| state.0).await;
	}
	// The caller retries as the error says; the freed room takes the Pod.
	let (status, admitted) = p.shell(second_run.id, second_input).await;
	assert_eq!(status, 200, "{admitted}");
	let done = p
		.poll_until(second_run.id, &admitted["operation_id"], &["completed"])
		.await;
	assert_eq!(done["exit_code"], 0, "{done}");
	p.close().await;
}

async fn setup_single_pod_space(p: &Pod) -> (aidash_server::domain::Run, Uuid) {
	let admin = common::BrowserMapping::new(&p.f, "acme", "alice").await;
	let (status, configured) = admin
		.send(
			"PUT",
			"/api/tenants/acme/execution-settings",
			json!({"expected_revision":0,"lease_recovery_limit":5,
				"task_pod":{"storage_bytes":8_u64 << 30,"cpu_millis":750}}),
		)
		.await;
	assert_eq!(status, 200, "{configured}");
	let first_run = p.admit().await;
	let space = p.scratch_space(&first_run).await;
	let (status, scratch) = request(
		&p.app,
		&p.token,
		"GET",
		&format!("/api/scratch-spaces/{space}"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{scratch}");
	let mut settings = scratch["settings"].clone();
	settings["capacity_bytes"] = json!(8_u64 << 30);
	settings["cpu_millis"] = json!(1000);
	settings["memory_bytes"] = json!(2_u64 << 30);
	let (status, saved) = request(
		&p.app,
		&p.token,
		"PUT",
		&format!("/api/scratch-spaces/{space}/settings"),
		json!({"revision":scratch["revision"],"settings":settings}),
	)
	.await;
	assert_eq!(status, 200, "{saved}");
	(first_run, space)
}

async fn delegate_task_in_new_thread(p: &Pod, title: &str) -> aidash_server::domain::Run {
	let (status, thread) = p
		.post(
			"/api/threads",
			json!({"title":title,"request":"Needs its own Task Layer","target_kind":"node",
				"target":{"id":aidash_domain::nodes::NodeName::derived("acme"),"version":"1"}}),
		)
		.await;
	assert_eq!(status, 200, "{thread}");
	let task_id: Uuid = serde_json::from_value(thread["task"]["id"].clone()).unwrap();
	let (status, delegated) = p
		.post(
			&format!("/api/tasks/{task_id}/delegate"),
			json!({"node_id":p.f.config.deployment,"agent":{"id":"research","version":"1.1.0"}}),
		)
		.await;
	assert_eq!(status, 200, "{delegated}");
	aidash_server::database::test_root(async |outside| p.f.store.runs(outside, &TEST_FIXTURE).await)
		.await
		.unwrap()
		.into_iter()
		.find(|run| run.task_id == task_id)
		.unwrap()
}

/// Submit `input` until the server can place the Task's Pod, as the retryable
/// capacity refusal tells an Agent to.
async fn shell_once_placed(p: &Pod, run: Uuid, input: Value) -> Value {
	let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
	loop {
		let (status, reply) = p.shell(run, input.clone()).await;
		if status == 200 {
			return reply;
		}
		assert_eq!(status, 503, "{reply}");
		assert_eq!(reply["error"]["code"], "TASK_POD_CAPACITY_PENDING");
		assert_eq!(reply["error"]["retryable"], true, "{reply}");
		assert!(
			tokio::time::Instant::now() < deadline,
			"the Task's Pod was never placed: {reply}"
		);
		tokio::time::sleep(Duration::from_millis(200)).await;
	}
}

fn ready_pending_state() -> Value {
	use aidash_domain::run_state::{ReadyState, encode};
	use aidash_server::domain::RunState;
	encode(&RunState::Ready(ReadyState {}), &Default::default()).unwrap()
}

fn waiting_pending_state() -> Value {
	use aidash_domain::run_state::{ReadyState, ResumeState, encode};
	use aidash_server::domain::{RunState, WaitingState};
	encode(
		&RunState::Waiting(Box::new(WaitingState::TaskWait {
			wake_at: chrono::Utc::now() + chrono::Duration::minutes(30),
			cursor: 0,
			resume: ResumeState::Ready(ReadyState {}),
		})),
		&Default::default(),
	)
	.unwrap()
}

/// ADR 0209 Q38 E2E: when a waiting participant holds the Scratch Space's sole Pod,
/// the reviewer waits for the outbox to stow the reader's Layer,
/// runs to completion, and the reader seamlessly resumes on its preserved Layer.
#[rstest::rstest]
#[tokio::test]
async fn waiting_participant_releases_pod_for_reviewer_and_resumes_layer_e2e(
	#[future]
	#[with(false, FakeRunner::with_staging())]
	pod: Pod,
) {
	let p = pod.await;
	let (first_run, space) = setup_single_pod_space(&p).await;
	let worker = CapabilityWorker::start(&p);

	let (status, started) = p
		.shell(
			first_run.id,
			json!({"idempotency_key":Uuid::new_v4(),"command":"echo reader","expected_revision":1,"timeout_seconds":30}),
		)
		.await;
	assert_eq!(status, 200, "{started}");
	p.poll_until(first_run.id, &started["operation_id"], &["completed"])
		.await;

	// Seed upper-layer files on the fake Runner and move the reader into idle WAITING.
	{
		let mut runner = p.runner.lock();
		runner
			.layer_entries
			.insert("work/notes.txt".into(), b"reader draft\n".to_vec());
		runner
			.layer_entries
			.insert("tmp/cache.bin".into(), b"tool state\n".to_vec());
	}
	let pool = p.f.store.pool.fixture_driver();
	let mut tx =
		p.f.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
	sqlx::query("DELETE FROM run_leases WHERE run_id = $1")
		.bind(first_run.id)
		.execute(pool)
		.await
		.unwrap();
	let waiting_state = waiting_pending_state();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			first_run.id,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("phase", "WAITING")
				.value("pending", waiting_state)
				.value_expr(
					reinhardt::query::Alias::new("lease_owner"),
					reinhardt::query::Expr::null(),
				)
				.and_where(
					reinhardt::query::Expr::col("id")
						.eq(reinhardt::query::Expr::value(first_run.id)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let reader_layer_id: Uuid =
		sqlx::query_scalar("SELECT id FROM execution_task_layers WHERE task_id = $1")
			.bind(first_run.task_id)
			.fetch_one(pool)
			.await
			.unwrap();
	let (reader_pod_id, running_generation): (Uuid, i64) =
		sqlx::query_as("SELECT id, generation FROM execution_task_pods WHERE task_id = $1")
			.bind(first_run.task_id)
			.fetch_one(pool)
			.await
			.unwrap();

	// Reviewer requests a Pod in the same Scratch Space: the reader's idle
	// Layer is stowed. The Layer machine drains its Pod and the outbox saves
	// the copy and frees the volume after the request (#1731), so the
	// reviewer retries as the capacity wait says until the room is free.
	let second_run = delegate_task_in_new_thread(&p, "Reviewer").await;
	let admitted = shell_once_placed(
		&p,
		second_run.id,
		json!({"idempotency_key":Uuid::new_v4(),"command":"echo reviewer","expected_revision":1,"timeout_seconds":30}),
	)
	.await;
	let done = p
		.poll_until(second_run.id, &admitted["operation_id"], &["completed"])
		.await;
	assert_eq!(done["exit_code"], 0, "{done}");

	// The reader's volume was deleted after its copy was saved: the Layer is
	// Stowed and starts again from that copy (#1731).
	assert!(p.runner.calls("/v2/layer/release") >= 1);
	let (stowed, restore, live_pods, generation): (bool, Option<String>, i64, i64) =
		sqlx::query_as(
			"SELECT l.state = 'stowed', l.restore,
		 (SELECT count(*) FROM execution_task_pods WHERE task_id = l.task_id
		  AND state IN ('provisioning', 'pooled', 'running', 'draining')),
		 (SELECT generation FROM execution_task_pods WHERE id = $2)
		 FROM execution_task_layers l WHERE l.id = $1",
		)
		.bind(reader_layer_id)
		.bind(reader_pod_id)
		.fetch_one(pool)
		.await
		.unwrap();
	assert!(stowed);
	let restore = restore.expect("the Stow saved a copy");
	// The restore reference must identify the exact archive that contains
	// both files, including private data outside the shared tree.
	{
		use aidash_application::ports::blob_store::BlobStore as _;
		use aidash_domain::capabilities::Digest;
		use aidash_integrations::blob_store::LocalBlobStore;
		use sha2::{Digest as _, Sha256};
		use tokio::io::AsyncReadExt as _;
		let expected = runner::tar(&p.runner.lock().layer_entries);
		let digest = Digest::from_bytes(Sha256::digest(&expected).into());
		assert_eq!(restore, digest.to_string());
		let mut archive = LocalBlobStore::new(p._storage.path())
			.unwrap()
			.get("acme", digest, None)
			.await
			.unwrap()
			.expect("the saved Stow archive");
		let mut bytes = Vec::new();
		archive.read_to_end(&mut bytes).await.unwrap();
		assert_eq!(bytes, expected);
	}
	assert_eq!(live_pods, 0);
	// The stopped incarnation advanced the fence: the next one runs past it.
	assert!(generation > running_generation);

	// Cleanly end the reviewer's Pod so the reader can boot a fresh Pod on its preserved Layer.
	let second_ended = Ended {
		layer: sqlx::query_scalar("SELECT id FROM execution_task_layers WHERE task_id = $1")
			.bind(second_run.task_id)
			.fetch_one(pool)
			.await
			.unwrap(),
		run: second_run,
		space,
	};
	p.end(&second_ended).await;
	p.wait_for(&second_ended, |state| state.0).await;

	let mut tx =
		p.f.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
	let ready_state = ready_pending_state();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			first_run.id,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("phase", "READY")
				.value("pending", ready_state)
				.and_where(
					reinhardt::query::Expr::col("id")
						.eq(reinhardt::query::Expr::value(first_run.id)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let rev: i64 = sqlx::query_scalar("SELECT revision FROM task_executions WHERE id = $1")
		.bind(first_run.id)
		.fetch_one(pool)
		.await
		.unwrap();
	// The new volume starts from the tree of the saved copy, which the worker
	// builds after this asks for it (ADR 0255 §3b).
	let resumed = shell_once_placed(
		&p,
		first_run.id,
		json!({"idempotency_key":Uuid::new_v4(),"command":"echo resumed","expected_revision":rev,"timeout_seconds":30}),
	)
	.await;
	let done = p
		.poll_until(first_run.id, &resumed["operation_id"], &["completed"])
		.await;
	assert_eq!(done["exit_code"], 0, "{done}");

	let (resumed_generation, active): (i64, bool) = sqlx::query_as(
		"SELECT p.generation, l.state = 'active'
		 FROM execution_task_pods p JOIN execution_task_layers l ON l.id = p.layer_id
		 WHERE p.task_id = $1",
	)
	.bind(first_run.task_id)
	.fetch_one(pool)
	.await
	.unwrap();
	assert!(
		resumed_generation >= generation && resumed_generation > running_generation,
		"the reader resumed in a later incarnation of its Pod row"
	);
	let ensured = p
		.runner
		.bodies("/v2/pods/ensure")
		.into_iter()
		.find(|body| body["restore"] == restore.as_str())
		.expect("the new incarnation names the saved copy");
	assert!(active);
	// Its placement brings the files (#2713): the Runner itself restores none.
	let blobs = aidash_integrations::blob_store::LocalBlobStore::new(p._storage.path()).unwrap();
	let manifest = async |version: &Value| {
		aidash_application::scratch::space_base::read_manifest(
			&blobs,
			"acme",
			version["digest"].as_str().unwrap().parse().unwrap(),
			version["manifest_bytes"].as_u64().unwrap(),
		)
		.await
		.unwrap()
	};
	let holds = |files: &aidash_domain::scratch::space_base::SpaceBaseManifest, bytes: &[u8]| {
		use sha2::Digest as _;
		let digest =
			aidash_domain::capabilities::Digest::from_bytes(sha2::Sha256::digest(bytes).into());
		files.files().any(|(_, file)| file == digest)
	};
	let own = manifest(&ensured["placement"]["patch"]).await;
	assert!(holds(&own, b"reader draft\n"), "the Task's own file");
	let below = manifest(&ensured["placement"]["inherited"]).await;
	assert!(holds(&below, b"tool state\n"), "its private state");

	worker.stop().await;
	p.close().await;
}

/// ADR 0209 Q38 E2E: a waiting participant holding a live process is never killed;
/// capacity wait identifies the holder + live process + missing capacity and notifies Conductor once.
#[rstest::rstest]
#[tokio::test]
async fn waiting_participant_live_process_blocks_release_and_notifies_conductor_e2e(
	#[future] pod: Pod,
) {
	let p = pod.await;
	let (first_run, _space) = setup_single_pod_space(&p).await;
	let worker = CapabilityWorker::start(&p);

	let (status, bg) = p
		.shell(
			first_run.id,
			json!({"idempotency_key":Uuid::new_v4(),"command":"sleep 60","expected_revision":1,"background":true,"timeout_seconds":600}),
		)
		.await;
	assert_eq!(status, 200, "{bg}");
	p.poll_until(first_run.id, &bg["operation_id"], &["running"])
		.await;

	let pool = p.f.store.pool.fixture_driver();
	// The Conductor of the waiting requester receives the notice, even
	// when the holder belongs to another Thread in the same Space.
	let second_run = delegate_task_in_new_thread(&p, "Reviewer blocked by live").await;
	let conductor_run_id = Uuid::new_v4();
	let conductor_task_id = Uuid::new_v4();
	let mut tx =
		p.f.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
	let task_source = reinhardt::query::Query::select()
		.expr(reinhardt::query::Expr::value(conductor_task_id))
		.column("tenant")
		.column("thread_id")
		.expr(reinhardt::query::Expr::value("Conductor"))
		.expr(reinhardt::query::Expr::value("Coordinate"))
		.expr(reinhardt::query::Expr::value("RUNNING"))
		.expr(reinhardt::query::Expr::value(1_i64))
		.column("created_by")
		.expr(reinhardt::query::Expr::value(
			aidash_domain::tool::conductor::ID,
		))
		.from("tasks")
		.and_where(
			reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(second_run.task_id)),
		)
		.to_owned();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Tasks,
		aidash_server::database::lock_order::LockKey::Uuid(conductor_task_id),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"thread_id",
					"title",
					"description",
					"status",
					"revision",
					"created_by",
					"owner",
				])
				.from_subquery(task_source);
		},
	)
	.await
	.unwrap();
	let run_source = reinhardt::query::Query::select()
		.expr(reinhardt::query::Expr::value(conductor_run_id))
		.column("tenant")
		.expr(reinhardt::query::Expr::value(conductor_task_id))
		.column("thread_id")
		.column("node")
		.column("home_node")
		.expr(reinhardt::query::Expr::value(
			aidash_domain::tool::conductor::ID,
		))
		.expr(reinhardt::query::Expr::value("1"))
		.expr(reinhardt::query::Expr::value("WAITING"))
		.expr(reinhardt::query::Expr::value("ACTIVE"))
		.expr(reinhardt::query::Expr::value(waiting_pending_state()))
		.from("task_executions")
		.and_where(
			reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(second_run.id)),
		)
		.to_owned();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		aidash_server::database::lock_order::LockKey::Uuid(conductor_run_id),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"task_id",
					"thread_id",
					"node",
					"home_node",
					"agent_id",
					"agent_version",
					"phase",
					"control",
					"pending",
				])
				.from_subquery(run_source);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	// Finish the capability sweep before entering WAITING. A concurrent
	// poll locks this Run, which would delay the change of its state.
	worker.stop().await;
	// The committed background operation protects the reader while it waits.
	let mut tx =
		p.f.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
	sqlx::query("DELETE FROM run_leases WHERE run_id = $1")
		.bind(first_run.id)
		.execute(pool)
		.await
		.unwrap();
	let waiting_state = waiting_pending_state();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			first_run.id,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("phase", "WAITING")
				.value("pending", waiting_state)
				.value_expr(
					reinhardt::query::Alias::new("lease_owner"),
					reinhardt::query::Expr::null(),
				)
				.and_where(
					reinhardt::query::Expr::col("id")
						.eq(reinhardt::query::Expr::value(first_run.id)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let req = json!({"idempotency_key":Uuid::new_v4(),"command":"echo reviewer","expected_revision":1,"timeout_seconds":30});
	let (status, refused) = p.shell(second_run.id, req.clone()).await;
	assert_eq!(status, 503, "{refused}");
	assert_eq!(refused["error"]["code"], "TASK_POD_CAPACITY_PENDING");
	let reason = refused["error"]["message"].as_str().unwrap();
	assert!(
		reason.contains(&first_run.task_id.to_string()[..8])
			&& reason.contains(&first_run.thread_id.to_string()),
		"{reason}"
	);

	// The refusal only records the wait. The release pass then tries the holder,
	// finds its live process and tells the Conductor.
	let worker = CapabilityWorker::start(&p);
	let notices = async || {
		sqlx::query_as::<_, (String, String)>(
			"SELECT idempotency_key, content FROM run_inputs WHERE run_id = $1",
		)
		.bind(conductor_run_id)
		.fetch_all(pool)
		.await
		.unwrap()
		.into_iter()
		.filter(|(key, _)| key.starts_with(aidash_domain::run_input::TEAM_NOTICE_PREFIX))
		.collect::<Vec<_>>()
	};
	let recorded = async || {
		sqlx::query_scalar::<_, String>(
			"SELECT reason FROM execution_task_capacity_waits WHERE task_id = $1",
		)
		.bind(second_run.task_id)
		.fetch_one(pool)
		.await
		.unwrap()
	};
	let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
	while notices().await.is_empty() {
		assert!(
			tokio::time::Instant::now() < deadline,
			"the Conductor was never told: {}",
			recorded().await
		);
		tokio::time::sleep(Duration::from_millis(200)).await;
	}

	// Live process and Pod were preserved (never deleted).
	assert!(p.runner.lock().deleted_pods.is_empty());
	assert!(!p.runner.lock().pods.is_empty());

	// Retrying within the same wait episode must not duplicate the Conductor wake notice.
	let (status2, _) = p.shell(second_run.id, req).await;
	assert_eq!(status2, 503);
	while !recorded().await.contains("live process prevents release") {
		assert!(
			tokio::time::Instant::now() < deadline,
			"the release pass did not look at the wait again: {}",
			recorded().await
		);
		tokio::time::sleep(Duration::from_millis(200)).await;
	}
	worker.stop().await;
	let notices = notices().await;
	assert_eq!(notices.len(), 1, "{notices:?}");
	assert!(notices[0].1.contains("live process prevents release"));
	assert_eq!(p.runner.calls("/v2/layer/quiesce"), 0);
	assert_eq!(p.runner.calls("/v2/layer/release"), 0);

	p.close().await;
}
