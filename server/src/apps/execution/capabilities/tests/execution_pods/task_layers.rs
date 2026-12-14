//! Ended Task Layers: release by the newest checkpoint, discard of one that
//! could not be saved, and the read of a discarded Layer (#1402, #1407,
//! ADR 0180). A shell command places a real Task Pod and Layer through the
//! fake Runner; the tests then end the Task and write the checkpoints the
//! Runner's `/v2/layer/checkpoint` replies would have produced.
use super::*;

/// An ended Task whose Layer sits on a stopped Pod.
struct Ended {
	run: aidash_server::domain::Run,
	space: Uuid,
	layer: Uuid,
}

impl Pod {
	/// Place a Layer with one command, end the Task and prune the Layer.
	async fn ended_layer(&self) -> Ended {
		let ended = self.placed_layer().await;
		self.end(&ended).await;
		ended
	}

	/// Place a Layer with one command; the Task is still running.
	async fn placed_layer(&self) -> Ended {
		let run = self.admit().await;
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

	/// End the Task and prune the Layer on a stopped Pod. The Runner no longer
	/// lists the Pod, so the lease pass leaves its state alone.
	async fn end(&self, ended: &Ended) {
		let run = &ended.run;
		self.runner.lock().pods.clear();
		let pool = self.f.store.pool.fixture_driver();
		sqlx::query("UPDATE tasks SET status = 'FAILED' WHERE id = $1")
			.bind(run.task_id)
			.execute(pool)
			.await
			.unwrap();
		sqlx::query(
			"UPDATE execution_task_layers SET pruned_generation = task_generation WHERE task_id = $1",
		)
		.bind(run.task_id)
		.execute(pool)
		.await
		.unwrap();
		sqlx::query("UPDATE execution_task_pods SET state = 'stopped' WHERE task_id = $1")
			.bind(run.task_id)
			.execute(pool)
			.await
			.unwrap();
	}

	/// One checkpoint of the Layer, `minutes` old, in `state`. A checkpoint is
	/// the record of a finished Stint, so each insert adds one.
	async fn checkpoint(&self, ended: &Ended, state: &str, minutes: i64) {
		let pool = self.f.store.pool.fixture_driver();
		let id = Uuid::new_v4();
		let at = chrono::Utc::now() - chrono::Duration::minutes(minutes);
		sqlx::query(
			"INSERT INTO stints (id, tenant, run_id, agent_id, agent_version, node, started_at, ended_at, end_reason)
			 SELECT $1, tenant, id, agent_id, agent_version, node, $2, $2, 'stopped'
			 FROM task_executions WHERE id = $3",
		)
		.bind(id)
		.bind(at)
		.bind(ended.run.id)
		.execute(pool)
		.await
		.unwrap();
		// Saved archives carry their digest and no other state does.
		let digest = matches!(state, "saved").then(|| "07".repeat(32));
		sqlx::query(
			"INSERT INTO execution_layer_checkpoints
			 (id, tenant, scratch_space_id, layer_id, pod_id, pod_generation, task_generation, ended_at, retry_at, state, digest)
			 SELECT $1, l.tenant, l.scratch_space_id, l.id, p.id, 1, l.task_generation, $2, $2, $3, $4
			 FROM execution_task_layers l JOIN execution_task_pods p ON p.layer_id = l.id
			 WHERE l.id = $5",
		)
		.bind(id)
		.bind(at)
		.bind(state)
		.bind(digest)
		.bind(ended.layer)
		.execute(pool)
		.await
		.unwrap();
	}

	/// `(released, discarded, discarded_by)` of the Layer and whether its Pod
	/// row is still there.
	async fn layer_state(&self, ended: &Ended) -> (bool, bool, Option<String>, bool) {
		let pool = self.f.store.pool.fixture_driver();
		let (released, discarded, by): (bool, bool, Option<String>) = sqlx::query_as(
			"SELECT released_at IS NOT NULL, discarded_at IS NOT NULL, discarded_by
			 FROM execution_task_layers WHERE id = $1",
		)
		.bind(ended.layer)
		.fetch_one(pool)
		.await
		.unwrap();
		let pod: bool = sqlx::query_scalar(
			"SELECT EXISTS(SELECT 1 FROM execution_task_pods WHERE layer_id = $1)",
		)
		.bind(ended.layer)
		.fetch_one(pool)
		.await
		.unwrap();
		(released, discarded, by, pod)
	}

	/// A Layer that could not be saved: its newest checkpoint was lost and five
	/// retakes failed.
	async fn unsaved(&self, ended: &Ended) {
		self.checkpoint(ended, "lost", 10).await;
		sqlx::query(
			"UPDATE execution_task_layers SET unsaved_at = now(), retake_attempts = 5, retake_at = NULL WHERE id = $1",
		)
		.bind(ended.layer)
		.execute(self.f.store.pool.fixture_driver())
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
				let rows: Vec<(String, String, Option<i64>, Option<i64>)> = sqlx::query_as(
					"SELECT p.state, t.status, l.pruned_generation, l.task_generation
					 FROM execution_task_layers l JOIN execution_task_pods p ON p.layer_id = l.id
					 JOIN tasks t ON t.id = l.task_id WHERE l.id = $1",
				)
				.bind(ended.layer)
				.fetch_all(pool)
				.await
				.unwrap();
				let checkpoints: Vec<(String, i64)> = sqlx::query_as(
					"SELECT state, task_generation FROM execution_layer_checkpoints WHERE layer_id = $1 ORDER BY ended_at",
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

/// #1402 decision 1: the newest checkpoint of the pruned generation decides.
/// An older lost or network one does not block release; a newest one that is
/// not saved does.
#[rstest::rstest]
#[tokio::test]
async fn release_frees_an_ended_layer_by_its_newest_checkpoint(#[future] pod: Pod) {
	let p = pod.await;
	let ended = p.ended_layer().await;
	p.checkpoint(&ended, "saved", 30).await;
	p.checkpoint(&ended, "lost", 10).await;

	// The newest checkpoint is lost, so the volume stays however long the
	// release pass runs.
	let worker = CapabilityWorker::start(&p);
	tokio::time::sleep(Duration::from_secs(7)).await;
	let (released, discarded, _, pod_row) = p.layer_state(&ended).await;
	assert!(
		!released && !discarded && pod_row,
		"kept while newest is lost"
	);
	assert!(p.runner.lock().deleted_pods.is_empty());

	// A newer saved checkpoint supersedes the older lost one.
	p.checkpoint(&ended, "saved", 1).await;
	p.wait_for(&ended, |state| state.0).await;
	let (released, discarded, _, pod_row) = p.layer_state(&ended).await;
	assert!(
		released && !discarded && !pod_row,
		"released: {released} {pod_row}"
	);
	assert_eq!(
		p.runner.lock().deleted_pods,
		[json!(ended.space.to_string())],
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
	p.checkpoint(&ended, "saved", 1).await;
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
	assert!(
		absent.to_string().contains("unavailable: unknown"),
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
	assert!(
		missing
			.to_string()
			.contains("Scratch Space file unavailable: missing.txt"),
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
	p.end(&ended).await;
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
	assert!(p.runner.lock().deleted_pods.is_empty());

	// An administrator of the space who is no participant may discard.
	let (status, done) = p.discard(&bob, &ended).await;
	assert_eq!(status, 200, "{done}");
	let (released, discarded, by, pod_row) = p.layer_state(&ended).await;
	assert!(!released && discarded && !pod_row);
	assert_eq!(by.as_deref(), Some("bob"));
	assert_eq!(
		p.runner.lock().deleted_pods,
		[json!(ended.space.to_string())],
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
	assert_eq!(status, 404, "{own}");
	assert!(own.to_string().contains("discarded by bob at "), "{own}");

	// Another Task reads the discarded Layer: it learns who and when.
	let (status, delegated) = p
		.post(
			&format!("/api/tasks/{}/delegate", second["id"].as_str().unwrap()),
			json!({"node_id":p.f.config.deployment,"agent":{"id":"research","version":"1.1.0"}}),
		)
		.await;
	assert_eq!(status, 200, "{delegated}");
	let reader =
		p.f.store
			.runs(&TEST_FIXTURE)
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
	let results = tool_results(&current);
	let read = result_of(&results, "file_read").to_string();
	assert!(
		read.contains(&format!(
			"The Task Layer of Task {} was discarded by bob at ",
			ended.run.task_id
		)) && read.contains("no copy exists"),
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
	let (_, discarded, by, pod_row) = p.layer_state(&ended).await;
	assert!(discarded && !pod_row);
	assert_eq!(by.as_deref(), Some("alice"));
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
	let _capabilities = CapabilityWorker::start(&p);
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
		call("goal_propose", json!({"goal":"Keep a file across a restart."})),
		call("topology_apply", json!({"document":doc.to_string()})),
		call("work_handoff", json!({"instruction":"Write the file."})),
		// The first worker starts a command that does not end, which places its Pod.
		call(
			"shell",
			json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"command":"sleep 600","timeout_seconds":900}),
		),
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
	aidash_server::apps::workspaces::services::reopening::sweep(&p.f)
		.await
		.unwrap();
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
		assert!(
			tokio::time::Instant::now() < deadline,
			"the Layer stayed with the stopped Task"
		);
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
	assert!(
		notices.to_string().contains(&format!(
			"This Task continues in the Task Layer of Task {old_task}, which the Topology restart replaced."
		)),
		"{notices}"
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
	let second_run =
		p.f.store
			.runs(&TEST_FIXTURE)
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

	// End the holder after pruning. Let the ordinary worker either delete the
	// saved volume or confirm the pending replacement has lost its claim.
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
	p.end(&first).await;
	if missing {
		p.runner.lock().missing_layer = Some(first.layer.to_string());
		p.checkpoint(&first, "pending", 1).await;
	} else {
		p.checkpoint(&first, "saved", 1).await;
	}
	let _worker = CapabilityWorker::start(&p);
	p.wait_for(&first, |state| state.0).await;
	if missing {
		assert!(p.runner.lock().deleted_pods.is_empty());
		assert!(
			p.runner
				.bodies("/v2/layer/prune")
				.iter()
				.any(|b| b["confirm_missing"] == true
					&& b["placement"]["layer_id"] == first.layer.to_string())
		);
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
		assert_eq!(holder["volume_status"], "missing");
		assert!(
			holder["volume_reason"]
				.as_str()
				.unwrap()
				.contains("released")
		);
		assert_eq!(holder["readable_version"], false);
		assert_eq!(holder["unsaved"], false);
		assert_eq!(holder["may_discard"], false);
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
