//! What Kubernetes, another request or the end of the Runner can change between
//! two steps of one call.
use super::{
	cluster::Gate,
	task_layers::{Rig, at, pods},
	task_pods::{accepted, refused, send, successor},
	*,
};

/// Send a request and wait until it is held at `gate`.
async fn held(rig: &Rig, gate: &Gate, case: &Value) -> (Arc<Hold>, TcpStream) {
	let hold = Cluster::arm(gate);
	let path = case["path"].as_str().unwrap();
	let conn = rig.server.send(path, Some(&case["body"])).await;
	hold.entered().await;
	(hold, conn)
}
async fn answer(mut conn: TcpStream) -> (u16, Value) {
	let mut raw = vec![];
	timeout(Duration::from_secs(10), conn.read_to_end(&mut raw))
		.await
		.expect("the held request never ended")
		.unwrap();
	let answer = Answer::read(&raw);
	(answer.status, answer.json())
}
fn assert_refused((status, refusal): (u16, Value), code: &str) {
	assert_eq!(status, 409, "{refusal}");
	assert_eq!(refusal["code"], code);
}
/// The journal of the first Pod incarnation of the corpus.
fn journal(root: &Path) -> std::path::PathBuf {
	let placement = &request("pod_ensure")["body"]["placement"];
	let pod = placement["pod_id"].as_str().unwrap();
	let generation = &placement["pod_generation"];
	root.join("task-pods")
		.join(pod)
		.join(format!("task-{pod}-{generation}"))
}
fn space_record(root: &Path, pod: &str) -> Value {
	let path = journal(root)
		.join("execution-v2-spaces")
		.join(format!("{pod}.json"));
	serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}
fn command(root: &Path, operation: &str) -> std::path::PathBuf {
	journal(root)
		.join("execution-v2")
		.join(format!("{operation}.json"))
}
fn command_record(root: &Path, operation: &str) -> Value {
	serde_json::from_slice(&fs::read(command(root, operation)).unwrap()).unwrap()
}
fn probes(cluster: &Cluster) -> Vec<String> {
	let commands = cluster.commands.lock().unwrap();
	let probe = |c: &&Vec<String>| c.get(1).is_some_and(|s| s == "probe");
	commands
		.iter()
		.filter(probe)
		.map(|cmd| cmd.last().unwrap().clone())
		.collect()
}

#[tokio::test]
async fn the_next_guest_must_keep_its_limit_after_the_fork_probe() {
	let rig = Rig::new().await;
	rig.cluster.leak_fork_limit.store(true, Ordering::SeqCst);
	refused(&rig.server, &request("pod_ensure"), "admission_failed").await;
	assert_eq!(probes(&rig.cluster), ["user", "user-fork", "user"]);
}

/// The outbox and every worker repeat an ensure. Taking the admission back while
/// the same Pod is proven again would refuse the work that runs in it.
#[tokio::test]
async fn a_repeated_ensure_keeps_the_admission_of_its_pod() {
	let rig = Rig::new().await;
	let mut ensure = request("pod_ensure");
	let (first, second) = tokio::join!(
		accepted(&rig.server, &ensure),
		accepted(&rig.server, &ensure)
	);
	assert_eq!(first["pod_uid"], second["pod_uid"]);
	assert_eq!(
		probes(&rig.cluster),
		["user", "user-fork", "user", "packages"]
	);
	let pod = first["pod"].as_str().unwrap();

	// A guest that cannot take a command yields no receipt and stays admitted.
	rig.cluster.not_ready.store(true, Ordering::SeqCst);
	assert_eq!(send(&rig.server, &ensure).await.0, 503);
	assert_eq!(space_record(rig.root.path(), pod)["admitted"], true);
	rig.cluster.not_ready.store(false, Ordering::SeqCst);

	ensure["body"]["command_slots"] = json!(7);
	accepted(&rig.server, &ensure).await;
	assert_eq!(
		probes(&rig.cluster),
		["user", "user-fork", "user", "packages"]
	);
	assert_eq!(space_record(rig.root.path(), pod)["command_slots"], 7);
	accepted(&rig.server, &request("file_manifest")).await;
}

#[tokio::test]
async fn an_ensure_gives_no_receipt_for_a_pod_that_is_being_deleted() {
	let rig = Rig::new().await;
	let (pod, _) = rig.running().await;
	let mut ensure = request("pod_ensure");
	let slots = space_record(rig.root.path(), &pod)["command_slots"].clone();
	ensure["body"]["command_slots"] = json!(7);
	rig.cluster.delete_on_patch.store(true, Ordering::SeqCst);
	refused(&rig.server, &ensure, "termination_unconfirmed").await;
	assert_eq!(space_record(rig.root.path(), &pod)["command_slots"], slots);

	let rig = Rig::new().await;
	let (pod, _) = rig.running().await;
	let ensure = request("pod_ensure");
	let (hold, conn) = held(&rig, &rig.cluster.image_status, &ensure).await;
	rig.cluster.mark_deleting(&pod);
	hold.release();
	assert_refused(answer(conn).await, "termination_unconfirmed");
	refused(&rig.server, &ensure, "termination_unconfirmed").await;
}

/// A stop that arrives during an ensure must not lose its record to it.
#[tokio::test]
async fn a_stop_waits_for_the_ensure_and_ends_the_generation() {
	let rig = Rig::new().await;
	let (pod, _) = rig.running().await;
	let ensure = request("pod_ensure");
	let (hold, ensuring) = held(&rig, &rig.cluster.image_status, &ensure).await;
	let stop = request("pod_stop");
	let path = stop["path"].as_str().unwrap();
	let mut stopping = rig.server.send(path, Some(&stop["body"])).await;
	let early = timeout(Duration::from_millis(200), stopping.read_u8()).await;
	assert!(early.is_err(), "the stop did not wait");
	hold.release();
	assert_eq!(answer(ensuring).await.0, 200);
	assert_eq!(answer(stopping).await, (200, json!({"stopped": true})));
	let record = space_record(rig.root.path(), &pod);
	assert_eq!(record["admitted"], false);
	assert_eq!(record["guard_terminated"], true);
	refused(&rig.server, &ensure, "stale_generation").await;
	assert!(rig.cluster.pod(&pod).is_none());
}

/// Kubernetes forgets a Pod whose node is gone or that was deleted by force. Its
/// sandbox can still write to the volume, and only the guard knows.
#[tokio::test]
async fn a_vanished_pod_still_needs_the_proof_of_the_guard() {
	let rig = Rig::new().await;
	let (pod, _) = rig.running().await;
	rig.cluster.evict(&pod);
	rig.cluster.lose_guard.store(true, Ordering::SeqCst);
	for call in ["pod_stop", "pod_delete"] {
		assert_ne!(send(&rig.server, &request(call)).await.0, 200, "{call}");
	}
	assert_eq!(
		space_record(rig.root.path(), &pod)["unconfirmed_stop"],
		true
	);
	rig.cluster.lose_guard.store(false, Ordering::SeqCst);
	let end = request("pod_stop");
	assert_eq!(accepted(&rig.server, &end).await, json!({"gone": true}));
}

/// A named volume whose UID changed before its Pod starts is refused, and the
/// gate never opens on the wrong volume.
#[tokio::test]
async fn a_volume_replaced_before_its_pod_mounts_it_is_never_used() {
	let rig = Rig::new().await;
	let (_, claim) = rig.running().await;
	let uid = rig.claim_uid(&claim);
	let opened = || {
		let requests = rig.cluster.guard_requests.lock().unwrap();
		requests
			.iter()
			.filter(|r| r["action"] == "v2_ready")
			.count()
	};
	let before = opened();
	accepted(&rig.server, &request("pod_stop")).await;
	// A request naming the old Pod's garbage-collected claim UID never creates
	// a blank volume in its place.
	for (init_phase, generation) in [(false, 2), (true, 3)] {
		rig.cluster.init_phase.store(init_phase, Ordering::SeqCst);
		let mut next = at(successor(&rig.cluster, &claim), generation, generation);
		next["body"]["claim_uid"] = json!(uid);
		next["body"]["restore"] = Value::Null;
		refused(&rig.server, &next, "layer_gone").await;
		assert!(pods(&rig.cluster, "aidash.run/task-layer").await.is_empty());
		assert_eq!(opened(), before, "init phase: {init_phase}");
	}
	let next = at(successor(&rig.cluster, &claim), 4, 4);
	accepted(&rig.server, &next).await;
	assert_eq!(opened(), before + 1);
}

/// The server may have given the Task to another Runner once the lease ended.
#[tokio::test]
async fn a_call_whose_lease_ended_while_it_waited_changes_nothing() {
	for call in ["pod_ensure_next_generation", "layer_release"] {
		let rig = Rig::new().await;
		let (pod, claim) = rig.running().await;
		let uid = rig.claim_uid(&claim);
		if call == "layer_release" {
			// Keep the crashed Pod so its ephemeral claim awaits release.
			rig.cluster.crash(&pod);
		} else {
			accepted(&rig.server, &request("pod_stop")).await;
		}
		let mut late = match call {
			"layer_release" => {
				let mut req = request(call);
				req["body"]["claim_uid"] = json!(uid);
				req
			}
			_ => successor(&rig.cluster, &claim),
		};
		let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
		late["body"]["lease_expires_at"] = json!(now.as_secs() + 2);

		// The other Pod holds the same layer while checking its image.
		let mut other = request("pod_ensure");
		let task = Uuid::new_v4().to_string();
		let old = other["body"]["placement"]["task_id"].clone();
		let path = other["path"].as_str().unwrap();
		other["path"] = json!(path.replace(old.as_str().unwrap(), &task));
		other["body"]["placement"]["task_id"] = json!(task);
		other["body"]["placement"]["pod_id"] = json!(Uuid::new_v4());
		accepted(&rig.server, &other).await;
		let (hold, busy) = held(&rig, &rig.cluster.image_status, &other).await;
		let path = late["path"].as_str().unwrap();
		let waiting = rig.server.send(path, Some(&late["body"])).await;
		tokio::time::sleep(Duration::from_millis(3100)).await;
		hold.release();
		assert_eq!(answer(busy).await.0, 200);
		assert_refused(answer(waiting).await, "stale_generation");
		if call == "layer_release" {
			assert!(rig.cluster.claim(&claim).is_some(), "{call}");
			assert_eq!(pods(&rig.cluster, "aidash.run/task-layer").await.len(), 2);
		} else {
			assert_eq!(pods(&rig.cluster, "aidash.run/task-layer").await.len(), 1);
		}
	}
}

/// Kubernetes accepts a deletion and then stops answering, or never answers.
#[tokio::test]
async fn an_unanswered_release_ends_as_unconfirmed() {
	for accepts in [true, false] {
		let rig = Rig::new().await;
		let (_, claim) = rig.running().await;
		let uid = rig.claim_uid(&claim);
		rig.cluster
			.keep_deleted_claims
			.store(true, Ordering::SeqCst);
		accepted(&rig.server, &request("pod_stop")).await;
		rig.cluster
			.keep_deleted_claims
			.store(false, Ordering::SeqCst);
		let mut lingering = rig.cluster.claim(&claim).unwrap();
		lingering.metadata.deletion_timestamp = None;
		rig.cluster.put_claim(lingering);
		let mut release = request("layer_release");
		release["body"]["claim_uid"] = json!(uid);
		if accepts {
			let hang = &rig.cluster.hang_after_claim_delete;
			hang.store(true, Ordering::SeqCst);
		} else {
			drop(Cluster::arm(&rig.cluster.claim_deletion));
		}
		refused(&rig.server, &release, "purge_unconfirmed").await;
	}
}

/// Another Pod can take the name as soon as the old one is gone.
#[tokio::test]
async fn stopping_a_pod_ends_only_the_commands_of_its_incarnation() {
	let rig = Rig::new().await;
	rig.running().await;
	let submit = request("command_submit");
	accepted(&rig.server, &submit).await;
	let ended = submit["body"]["operation_id"].as_str().unwrap();
	let successor = Uuid::new_v4().to_string();
	let kept = Uuid::new_v4().to_string();
	let mut record = command_record(rig.root.path(), ended);
	record["operation_id"] = json!(kept);
	record["pod_uid"] = json!(successor);
	fs::write(command(rig.root.path(), &kept), record.to_string()).unwrap();
	*rig.cluster.replace_on_delete.lock().unwrap() = Some(successor);
	accepted(&rig.server, &request("pod_stop")).await;

	let ended = command_record(rig.root.path(), ended);
	assert_eq!(ended["status"], "interrupted", "{ended}");
	assert_eq!(ended["outcome"], "unknown");
	assert_eq!(command_record(rig.root.path(), &kept)["status"], "running");
}

/// The result of an operation that no Pod ever got.
fn result_of_another() -> Value {
	let mut case = request("command_result");
	case["body"]["operation_id"] = json!(Uuid::new_v4().to_string());
	case
}

/// A Worker that takes a Run over has to learn what the command of the last one did, whether or
/// not the Pod of that one was replaced meanwhile.
#[tokio::test]
async fn a_replaced_generation_still_answers_for_its_commands() {
	let (rig, id) = commanded().await;
	rig.cluster.finish(&id);
	let ended = ends_as(&rig, &id, "stopped").await;
	refused(&rig.server, &result_of_another(), "command_not_found").await;

	accepted(&rig.server, &request("pod_stop")).await;
	accepted(&rig.server, &successor(&rig.cluster, "")).await;
	let result = accepted(&rig.server, &request("command_result")).await;
	assert_eq!(result["status"], ended["status"]);
	assert_eq!(result["exit_code"], ended["exit_code"]);
	refused(&rig.server, &result_of_another(), "command_not_found").await;

	// Only what was recorded can be read. Nothing starts or changes there any more.
	let mut late = request("command_submit");
	late["body"]["operation_id"] = json!(Uuid::new_v4().to_string());
	refused(&rig.server, &late, "stale_generation").await;
}

/// Without the journal that saw the Pod start, nobody knows whether the command ran.
#[tokio::test]
async fn a_lost_journal_never_says_that_a_command_did_not_start() {
	let (mut rig, _) = commanded().await;
	end_runner(&mut rig).await;
	let fresh = tempfile::tempdir().unwrap();
	rig.server = Server::start(&rig.cluster, fresh.path()).await;
	let result = request("command_result");
	refused(&rig.server, &result, "command_conflict").await;
	// The same Pod gets a new journal, which does not know the past either.
	rig.running().await;
	refused(&rig.server, &result, "command_conflict").await;
	accepted(&rig.server, &request("pod_stop")).await;
	refused(&rig.server, &result, "command_conflict").await;
	accepted(&rig.server, &successor(&rig.cluster, "")).await;
	refused(&rig.server, &result, "command_conflict").await;
}

/// A base update waits for a time-limited process, so its end has to be known.
#[tokio::test]
async fn a_time_limited_background_process_reports_its_deadline() {
	let rig = Rig::new().await;
	rig.running().await;
	let mut submit = request("command_submit");
	submit["body"]["background"] = json!(true);
	submit["body"]["timeout_seconds"] = json!(3600);
	accepted(&rig.server, &submit).await;
	// The Runner backs the limit up 60 seconds later, also when the call that
	// started the process never returns.
	timeout(Duration::from_secs(5), async {
		while calls(&rig.cluster, "result") == 0 {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("nobody follows the process");
	let started = {
		let commands = rig.cluster.commands.lock().unwrap();
		let supervise = |c: &Vec<String>| c.iter().any(|s| s == "supervise");
		commands.iter().position(supervise).unwrap()
	};
	assert_eq!(
		rig.cluster.deadlines.lock().unwrap()[started],
		Duration::from_secs(3660)
	);
	let seen = rig.server.call("/v3/task-pods/observations", None).await;
	let live = &seen["snapshot"]["pods"][0]["base"]["live_processes"][0];
	let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
	let left = live["deadline"].as_u64().expect("no deadline") - now.as_secs();
	assert!((3590..=3600).contains(&left), "{seen}");
}

/// Prune runs only against the live Pod that owns the volume; once the Pod
/// stops, no offline reader Pod can prune a detached volume (ADR 0278).
#[tokio::test]
async fn a_stopped_pod_volume_is_not_pruned_offline() {
	let rig = Rig::new().await;
	let (pod, claim) = rig.running().await;
	accepted(&rig.server, &request("layer_prune_chunk")).await;
	rig.cluster.crash(&pod);
	refused(&rig.server, &request("layer_prune"), "layer_gone").await;
	assert!(rig.cluster.claim(&claim).is_some());
}

/// The interpreter resolves the directory of a cell from `/work`, so it has to
/// start there also when the first cell names a Thread.
#[tokio::test]
async fn the_first_cell_of_a_thread_starts_its_interpreter_in_work() {
	let rig = Rig::new().await;
	rig.running().await;
	let mut cell = request("python_cell");
	cell["body"]["cwd"] = json!("threads/7");
	cell["body"]
		.as_object_mut()
		.unwrap()
		.remove("expected_session_id");
	accepted(&rig.server, &cell).await;
	let id = cell["body"]["operation_id"].as_str().unwrap();
	let session = command_record(rig.root.path(), id)["session_operation_id"].clone();
	let session = command_record(rig.root.path(), session.as_str().unwrap());
	assert_eq!(session["cwd"], ".");
}

/// A Runner that ended while it stopped the interpreter of an aborted cell, and
/// the state it left. `changes` are those of the cell's record.
async fn abandoned(changes: Value) -> (Rig, String, String, String) {
	let mut rig = Rig::new().await;
	let (pod, _) = rig.running().await;
	let session = accepted(&rig.server, &request("python_start")).await;
	let cell = accepted(&rig.server, &request("python_cell")).await;
	let id = |record: &Value| record["operation_id"].as_str().unwrap().to_owned();
	let (session, cell) = (id(&session), id(&cell));
	std::mem::replace(
		&mut rig.server,
		Server::start(&Cluster::default(), tempfile::tempdir().unwrap().path()).await,
	)
	.shutdown()
	.await;
	let stopping = json!({
		"interpreter_stopping": true,
		"stop_pending": true,
		"requested_stop_reason": "python_cell_aborted",
	});
	for (operation, changes) in [(&session, stopping), (&cell, changes)] {
		let mut record = command_record(rig.root.path(), operation);
		let fields = record.as_object_mut().unwrap();
		fields.extend(changes.as_object().unwrap().clone());
		fs::write(command(rig.root.path(), operation), record.to_string()).unwrap();
	}
	(rig, pod, session, cell)
}
async fn ends_as(rig: &Rig, operation: &str, status: &str) -> Value {
	timeout(Duration::from_secs(10), async {
		loop {
			let record = command_record(rig.root.path(), operation);
			if record["status"] == status {
				return record;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.unwrap_or_else(|_| panic!("{operation} never became {status}"))
}

/// The end of the Pod closes every operation in it, so the proven result of a
/// cell must be on disk before that, also when the Runner restarts in between.
#[tokio::test]
async fn a_restarted_runner_saves_the_cell_before_it_ends_the_pod() {
	let stopping = json!({"stop_pending": true, "requested_stop_reason": "stopped"});
	let (mut rig, pod, session, cell) = abandoned(stopping).await;
	let cluster = rig.cluster.clone();
	*cluster.fail_stop_for.lock().unwrap() = Some(session.clone());
	*cluster.fail_result_for.lock().unwrap() = Some(cell.clone());
	cluster.finish(&cell);
	rig.server = Server::start(&cluster, rig.root.path()).await;
	let mut stop = request("command_result");
	let path = stop["path"].as_str().unwrap().replace("/result", "/stop");
	stop["path"] = json!(path);
	stop["body"]["operation_id"] = json!(cell);
	// The result cannot be read yet, so the Pod that holds it stays.
	refused(&rig.server, &stop, "stop_failed").await;
	assert!(cluster.pod(&pod).is_some());
	*cluster.fail_result_for.lock().unwrap() = None;

	let saved = ends_as(&rig, &cell, "stopped").await;
	assert_eq!(saved["exit_code"], 143);
	assert_eq!(saved["stdout"], "c2F2ZWQ=");
	let lost = ends_as(&rig, &session, "interrupted").await;
	assert_eq!(lost["outcome"], "unknown");
	assert!(cluster.pod(&pod).is_none());
}

/// An interpreter that ended by itself needs no stop of its Pod.
#[tokio::test]
async fn a_restarted_runner_keeps_the_pod_of_an_ended_interpreter() {
	let ended = json!({"stop_pending": true, "requested_stop_reason": "stopped"});
	let (mut rig, pod, session, cell) = abandoned(ended).await;
	let cluster = rig.cluster.clone();
	cluster.finish(&session);
	cluster.finish(&cell);
	rig.server = Server::start(&cluster, rig.root.path()).await;
	ends_as(&rig, &cell, "stopped").await;
	ends_as(&rig, &session, "stopped").await;
	assert!(cluster.pod(&pod).is_some());
}

/// How many `operation` calls the helper got.
fn calls(cluster: &Cluster, operation: &str) -> usize {
	let commands = cluster.commands.lock().unwrap();
	let named = |c: &&Vec<String>| c.get(1).is_some_and(|s| s == operation);
	commands.iter().filter(named).count()
}
/// Wait until the Runner asks for the result of `operation` once more. A due
/// stop goes out before that.
async fn looked_at(cluster: &Cluster, operation: &str) {
	let hold = cluster.hold_result(operation);
	hold.entered().await;
	hold.release();
}
/// Wait until the record of `operation` has this value.
async fn recorded(rig: &Rig, operation: &str, key: &str, value: Value) {
	timeout(Duration::from_secs(5), async {
		while command_record(rig.root.path(), operation)[key] != value {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.unwrap_or_else(|_| panic!("{operation} never got {key} = {value}"))
}
async fn end_runner(rig: &mut Rig) {
	std::mem::replace(
		&mut rig.server,
		Server::start(&Cluster::default(), tempfile::tempdir().unwrap().path()).await,
	)
	.shutdown()
	.await;
}
/// A Runner with one active command.
async fn commanded() -> (Rig, String) {
	let rig = Rig::new().await;
	rig.running().await;
	let submit = accepted(&rig.server, &request("command_submit")).await;
	let id = submit["operation_id"].as_str().unwrap().to_owned();
	(rig, id)
}
fn rewrite(root: &Path, operation: &str, change: impl FnOnce(&mut Value)) {
	let mut record = command_record(root, operation);
	change(&mut record);
	fs::write(command(root, operation), record.to_string()).unwrap();
}
#[tokio::test]
async fn expired_command_ids_cannot_start_work_again() {
	for status in ["completed", "failed"] {
		let (mut rig, id) = commanded().await;
		rig.cluster.finish(&id);
		ends_as(&rig, &id, "stopped").await;
		end_runner(&mut rig).await;
		rewrite(rig.root.path(), &id, |r| {
			r["status"] = json!(status);
			r["terminal_at"] = json!(1);
		});
		rig.server = Server::start(&rig.cluster, rig.root.path()).await;
		let submit = request("command_submit");
		refused(&rig.server, &submit, "command_conflict").await;
		assert!(!command(rig.root.path(), &id).exists());
		// It ran, so its result is unknown and not absent.
		refused(&rig.server, &request("command_result"), "command_conflict").await;
		end_runner(&mut rig).await;
		rig.server = Server::start(&rig.cluster, rig.root.path()).await;
		refused(&rig.server, &submit, "command_conflict").await;
		let mut changed = submit;
		changed["body"]["code"] = json!("echo different");
		refused(&rig.server, &changed, "command_conflict").await;
	}
}

#[tokio::test]
async fn expired_python_cells_conflict_while_pre_start_refusals_stay_refused() {
	for status in ["completed", "failed"] {
		let mut rig = Rig::new().await;
		rig.running().await;
		accepted(&rig.server, &request("python_start")).await;
		let cell = request("python_cell");
		let accepted_cell = accepted(&rig.server, &cell).await;
		let id = accepted_cell["operation_id"].as_str().unwrap().to_owned();
		rig.cluster.finish(&id);
		ends_as(&rig, &id, "stopped").await;
		end_runner(&mut rig).await;
		rewrite(rig.root.path(), &id, |r| {
			r["status"] = json!(status);
			r["terminal_at"] = json!(1);
		});
		rig.server = Server::start(&rig.cluster, rig.root.path()).await;
		refused(&rig.server, &cell, "command_conflict").await;
		assert!(!command(rig.root.path(), &id).exists());
		let mut result_req = request("command_result");
		result_req["body"]["operation_id"] = json!(id);
		refused(&rig.server, &result_req, "command_conflict").await;
		end_runner(&mut rig).await;
		rig.server = Server::start(&rig.cluster, rig.root.path()).await;
		refused(&rig.server, &cell, "command_conflict").await;
	}

	// A durable pre-start refusal tombstone still returns `command_refused`
	// after expiry for both shell and Python replays.
	let mut rig = Rig::new().await;
	rig.running().await;
	accepted(&rig.server, &request("python_start")).await;
	let submit = request("command_submit");
	let shell_id = submit["body"]["operation_id"].as_str().unwrap().to_owned();
	let cell = request("python_cell");
	let py_id = cell["body"]["operation_id"].as_str().unwrap().to_owned();
	for (op_id, run_id) in [
		(
			shell_id.as_str(),
			submit["body"]["run_id"].as_str().unwrap(),
		),
		(py_id.as_str(), cell["body"]["run_id"].as_str().unwrap()),
	] {
		let mut refuse = request("command_result");
		refuse["path"] = json!(
			refuse["path"]
				.as_str()
				.unwrap()
				.replace("/commands/result", "/commands/refuse")
		);
		refuse["body"]["operation_id"] = json!(op_id);
		refuse["body"]["scratch_space_id"] = submit["body"]["scratch_space_id"].clone();
		refuse["body"]["run_id"] = json!(run_id);
		let reply = accepted(&rig.server, &refuse).await;
		assert_eq!(reply["refused"], true);
	}
	end_runner(&mut rig).await;
	for op_id in [&shell_id, &py_id] {
		rewrite(rig.root.path(), op_id, |r| r["terminal_at"] = json!(1));
	}
	rig.server = Server::start(&rig.cluster, rig.root.path()).await;
	refused(&rig.server, &submit, "command_refused").await;
	refused(&rig.server, &cell, "command_refused").await;
	assert!(!command(rig.root.path(), &shell_id).exists());
	assert!(!command(rig.root.path(), &py_id).exists());
}

#[tokio::test]
async fn expired_python_session_recovers_and_concurrent_expiry_never_fails_fresh_work() {
	// 1. An ended Python interpreter older than 7 days expires cleanly and lets
	// a fresh cell without expected_session_id start a new session, while a
	// cell pinned to the expired session receives `session_reset`.
	let mut rig = Rig::new().await;
	rig.running().await;
	let first = accepted(&rig.server, &request("python_start")).await;
	let old_session = first["operation_id"].as_str().unwrap().to_owned();
	rig.cluster.finish(&old_session);
	ends_as(&rig, &old_session, "stopped").await;
	end_runner(&mut rig).await;
	rewrite(rig.root.path(), &old_session, |r| {
		r["status"] = json!("completed");
		r["terminal_at"] = json!(1);
	});
	rig.server = Server::start(&rig.cluster, rig.root.path()).await;

	let mut pinned = request("python_cell");
	pinned["body"]["operation_id"] = json!(Uuid::new_v4().to_string());
	pinned["body"]["expected_session_id"] = json!(old_session);
	refused(&rig.server, &pinned, "session_reset").await;
	assert!(
		command(rig.root.path(), &old_session)
			.with_extension("expired")
			.exists()
	);

	let mut fresh_cell = request("python_cell");
	let fresh_cell_id = Uuid::new_v4().to_string();
	fresh_cell["body"]["operation_id"] = json!(fresh_cell_id);
	fresh_cell["body"]
		.as_object_mut()
		.unwrap()
		.remove("expected_session_id");
	accepted(&rig.server, &fresh_cell).await;
	let new_session = command_record(rig.root.path(), &fresh_cell_id)["session_operation_id"]
		.as_str()
		.unwrap()
		.to_owned();
	assert_ne!(new_session, old_session);

	// 2. Concurrent shell + Python submissions observing an aged terminal
	// record serialize cleanup under the Pod lock, leaving one durable
	// tombstone without failing either fresh submission.
	let (mut rig2, aged_id) = commanded().await;
	rig2.cluster.finish(&aged_id);
	ends_as(&rig2, &aged_id, "stopped").await;
	end_runner(&mut rig2).await;
	rewrite(rig2.root.path(), &aged_id, |r| {
		r["status"] = json!("completed");
		r["terminal_at"] = json!(1);
	});
	rig2.server = Server::start(&rig2.cluster, rig2.root.path()).await;

	let mut shell_req = request("command_submit");
	let shell_new_id = Uuid::new_v4().to_string();
	shell_req["body"]["operation_id"] = json!(shell_new_id);
	shell_req["body"]["code"] = json!("echo fresh-shell");

	let mut py_req = request("python_cell");
	let py_new_id = Uuid::new_v4().to_string();
	py_req["body"]["operation_id"] = json!(py_new_id);
	py_req["body"]["run_id"] = json!("run-concurrent-expiry");
	py_req["body"]
		.as_object_mut()
		.unwrap()
		.remove("expected_session_id");

	let (shell_res, py_res) = tokio::join!(
		accepted(&rig2.server, &shell_req),
		accepted(&rig2.server, &py_req),
	);
	assert_eq!(shell_res["operation_id"], shell_new_id);
	assert_eq!(py_res["operation_id"], py_new_id);
	assert!(!command(rig2.root.path(), &aged_id).exists());
	assert!(
		command(rig2.root.path(), &aged_id)
			.with_extension("expired")
			.exists()
	);
	refused(&rig2.server, &request("command_submit"), "command_conflict").await;
}

fn stop_of(operation: &str) -> Value {
	let mut stop = request("command_result");
	stop["path"] = json!(stop["path"].as_str().unwrap().replace("/result", "/stop"));
	stop["body"]["operation_id"] = json!(operation);
	stop
}

/// A command can end, and leave a process running, before an expired command is
/// stopped, or at that very moment. The process has no time limit, but it shares
/// the supervisor of the command (ADR 0148).
#[tokio::test]
async fn the_time_limit_of_a_command_spares_what_it_left_running() {
	for (leaves, ended) in [(true, true), (true, false), (false, false)] {
		let (mut rig, id) = commanded().await;
		end_runner(&mut rig).await;
		// The next Runner starts long after the time limit of the command.
		rewrite(rig.root.path(), &id, |r| r["accepted_at"] = json!(0));
		let cluster = rig.cluster.clone();
		if leaves {
			*cluster.leaves_processes.lock().unwrap() = Some(id.clone());
		}
		if ended {
			cluster.finish(&id);
		}
		rig.server = Server::start(&cluster, rig.root.path()).await;
		if leaves {
			let record = ends_as(&rig, &id, "completed").await;
			let left = format!("{id}.left");
			assert_eq!(record["left_running"], left);
			looked_at(&cluster, &left).await;
			let left = command_record(rig.root.path(), &left);
			assert_eq!(left["status"], "running", "ended before: {ended}");
		} else {
			let record = ends_as(&rig, &id, "stopped").await;
			assert_eq!(record["stop_reason"], "timed_out");
		}
		assert_eq!(calls(&cluster, "stop"), 0);
	}
}

/// The supervisor enforces the limit of a Background process. The Runner backs it
/// up 60 seconds later (ADR 0148).
#[tokio::test]
async fn the_runner_backs_up_the_limit_of_a_background_process() {
	for (late, stops) in [(30., 0), (90., 1)] {
		let (mut rig, id) = commanded().await;
		end_runner(&mut rig).await;
		rewrite(rig.root.path(), &id, |r| {
			let now = std::time::SystemTime::now()
				.duration_since(std::time::UNIX_EPOCH)
				.unwrap()
				.as_secs_f64();
			r["background"] = json!(true);
			r["time_limited"] = json!(true);
			r["accepted_at"] = json!(now - r["timeout_seconds"].as_f64().unwrap() - late);
		});
		rig.server = Server::start(&rig.cluster, rig.root.path()).await;
		if stops == 0 {
			looked_at(&rig.cluster, &id).await;
			assert_eq!(command_record(rig.root.path(), &id)["status"], "running");
		} else {
			let record = ends_as(&rig, &id, "stopped").await;
			assert_eq!(record["stop_reason"], "timed_out");
		}
		assert_eq!(calls(&rig.cluster, "stop"), stops);
	}
}

/// The stop of a command that has just ended is for what it left running. That
/// must survive a Runner that ends after it recorded the end of the command and
/// before it asked the left process to stop. `followed`: the follower already
/// asks for the end of the command when the stop arrives.
#[tokio::test]
async fn a_restarted_runner_stops_what_a_stopped_command_left() {
	for followed in [false, true] {
		restarted_after_the_end(followed).await;
	}
}
async fn restarted_after_the_end(followed: bool) {
	let (mut rig, id) = commanded().await;
	let left = format!("{id}.left");
	let cluster = rig.cluster.clone();
	*cluster.leaves_processes.lock().unwrap() = Some(id.clone());
	let hold = followed.then(|| cluster.hold_result(&id));
	if let Some(hold) = &hold {
		hold.entered().await;
		cluster.finish(&id);
	} else {
		*cluster.lose_stop_for.lock().unwrap() = Some(id.clone());
	}
	// The Runner gets no further than the record of the command.
	*cluster.hang_after_result_of.lock().unwrap() = Some(id.clone());
	let stop = stop_of(&id);
	let path = stop["path"].as_str().unwrap();
	let _unanswered = rig.server.send(path, Some(&stop["body"])).await;
	if let Some(hold) = hold {
		recorded(&rig, &id, "stop_left", json!(true)).await;
		hold.release();
	}
	ends_as(&rig, &id, "completed").await;
	assert_eq!(command_record(rig.root.path(), &left)["status"], "running");
	end_runner(&mut rig).await;

	*cluster.hang_after_result_of.lock().unwrap() = None;
	cluster.pod_reads_hang.store(false, Ordering::SeqCst);
	rig.server = Server::start(&cluster, rig.root.path()).await;
	let ended = ends_as(&rig, &left, "stopped").await;
	assert_eq!(ended["stop_reason"], "stopped");
	// The repeated request finds everything ended.
	let answer = accepted(&rig.server, &stop).await;
	assert_eq!(answer["status"], "completed");
}

/// The Runner can end after it recorded what a command left, but before it
/// recorded the end of the command. A stop that comes then must reach both.
#[tokio::test]
async fn a_stop_reaches_a_left_process_that_was_recorded_before_it() {
	let (mut rig, id) = commanded().await;
	let left = format!("{id}.left");
	let cluster = rig.cluster.clone();
	*cluster.leaves_processes.lock().unwrap() = Some(id.clone());
	cluster.finish(&id);
	ends_as(&rig, &id, "completed").await;
	end_runner(&mut rig).await;
	rewrite(rig.root.path(), &id, |r| {
		r["status"] = json!("running");
		r.as_object_mut().unwrap().remove("terminal_at");
	});
	*cluster.lose_stop_for.lock().unwrap() = Some(id.clone());
	*cluster.fail_result_for.lock().unwrap() = Some(id.clone());
	rig.server = Server::start(&cluster, rig.root.path()).await;
	refused(&rig.server, &stop_of(&id), "stop_failed").await;
	*cluster.fail_result_for.lock().unwrap() = None;
	ends_as(&rig, &id, "completed").await;
	let ended = ends_as(&rig, &left, "stopped").await;
	assert_eq!(ended["stop_reason"], "stopped");
}

/// One stop ends the command and what it left. The record of the left process can
/// be the first to show it, before the command hands over the stop.
#[tokio::test]
async fn a_left_process_that_ended_first_still_names_the_stop() {
	let (mut rig, id) = commanded().await;
	let left = format!("{id}.left");
	*rig.cluster.leaves_processes.lock().unwrap() = Some(id.clone());
	rig.cluster.finish(&id);
	ends_as(&rig, &id, "completed").await;
	end_runner(&mut rig).await;
	rewrite(rig.root.path(), &id, |r| {
		r["status"] = json!("running");
		r["stop_pending"] = json!(true);
		r["stop_left"] = json!(true);
		r["requested_stop_reason"] = json!("run_cancelled");
		r.as_object_mut().unwrap().remove("terminal_at");
	});
	rewrite(rig.root.path(), &left, |r| {
		r["status"] = json!("stopped");
		r["stop_reason"] = json!(null);
		r["terminal_at"] = json!(1);
	});
	rig.server = Server::start(&rig.cluster, rig.root.path()).await;
	ends_as(&rig, &id, "completed").await;
	let ended = command_record(rig.root.path(), &left);
	assert_eq!(ended["stop_reason"], "run_cancelled");
}

/// The process can end while the Runner reads its result, and a stop can arrive
/// in between. The record then names the reason of that stop.
#[tokio::test]
async fn a_stop_during_the_last_look_names_its_reason() {
	let (rig, id) = commanded().await;
	let hold = rig.cluster.hold_result(&id);
	hold.entered().await;
	let mut stop = request("command_submit");
	stop["body"]["reason"] = json!("run_cancelled");
	let path = stop_of(&id)["path"]
		.as_str()
		.unwrap()
		.replace("/commands/stop", "/runs/stop");
	let _unanswered = rig.server.send(&path, Some(&stop["body"])).await;
	recorded(&rig, &id, "requested_stop_reason", json!("run_cancelled")).await;
	rig.cluster.finish(&id);
	hold.release();
	let ended = ends_as(&rig, &id, "stopped").await;
	assert_eq!(ended["stop_reason"], "run_cancelled");
}

#[tokio::test]
async fn admission_uses_the_verified_guest_budget_and_bounds_the_fork_probe() {
	for limit in [149_u64, 320, 4096, 4903] {
		let rig = Rig::new().await;
		*rig.cluster.guest_limit.lock().unwrap() = Some(limit);
		rig.running().await;
		let fork_probes = rig
			.cluster
			.commands
			.lock()
			.unwrap()
			.iter()
			.filter(|cmd| cmd.last().is_some_and(|s| s == "user-fork"))
			.count();
		assert_eq!(fork_probes, 1);
		let submit = request("command_submit");
		let busy = (limit * 4).div_ceil(5);
		*rig.cluster.sampled_threads.lock().unwrap() = Some((busy, 64));
		let (status, refusal) = send(&rig.server, &submit).await;
		assert_eq!(status, 409);
		assert_eq!(refusal["code"], "queue_full");
		assert_eq!(
			refusal["message"],
			format!("Scratch Space busy: threads {busy}/{limit}")
		);
		*rig.cluster.sampled_threads.lock().unwrap() = Some((60, 64));
		accepted(&rig.server, &submit).await;
	}
}

#[tokio::test]
async fn a_lost_fork_probe_reply_requires_fresh_evidence_before_admission() {
	let rig = Rig::new().await;
	*rig.cluster.guest_limit.lock().unwrap() = Some(2440);
	rig.cluster.lose_fork_reply.store(true, Ordering::SeqCst);
	let mut ensure = request("pod_ensure");
	let mut command = request("command_submit");
	ensure["body"]["memory_bytes"] = json!(1 << 30);
	for call in [&mut ensure, &mut command] {
		call["body"]["placement"]["capacity"]["memory_bytes"] = json!(1 << 30);
	}
	assert_eq!(send(&rig.server, &ensure).await.0, 503);
	assert_eq!(probes(&rig.cluster), ["user", "user-fork"]);
	assert!(
		rig.cluster
			.guard_requests
			.lock()
			.unwrap()
			.iter()
			.any(|call| call["action"] == "v2_limits" && call["memory_bytes"] == (1_u64 << 30))
	);
	refused(&rig.server, &command, "admission_unverified").await;

	let receipt = accepted(&rig.server, &ensure).await;
	assert_eq!(
		probes(&rig.cluster),
		["user", "user-fork", "user", "user-fork", "user", "packages"]
	);
	let state = space_record(rig.root.path(), receipt["pod"].as_str().unwrap());
	assert_eq!(
		state["guard"]["user_evidence"]["process_limit"],
		json!([2440, 2440])
	);
	accepted(&rig.server, &command).await;
}

#[tokio::test]
async fn a_blocked_ensure_does_not_delay_other_pods_leases_or_stops() {
	let rig = Rig::new().await;
	let server = &rig.server;
	let call = |mut case: Value, id: Uuid| {
		for key in ["pod_id", "layer_id", "scratch_space_id"] {
			case["body"]["placement"][key] = json!(id);
		}
		case["body"]["scratch_space_id"] = json!(id);
		case
	};
	let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
	let ensure = |id| call(request("pod_ensure"), id);
	accepted(server, &ensure(b)).await;
	let expired = accepted(server, &ensure(c)).await;
	let pod = expired["pod"].as_str().unwrap();
	let (hold, busy) = held(&rig, &rig.cluster.image_status, &ensure(a)).await;
	let lease = |id: Uuid| {
		rig.root
			.path()
			.join("task-pods")
			.join(id.to_string())
			.join("lease-1.json")
	};
	fs::write(lease(c), "1").unwrap();
	let mut renew = call(request("pod_stop"), b);
	renew["path"] = json!(renew["path"].as_str().unwrap().replace("/stop", "/renew"));
	timeout(Duration::from_secs(2), async {
		assert_eq!(
			accepted(server, &renew).await["lease_expires_at"],
			renew["body"]["lease_expires_at"]
		);
		server.monitor();
		while rig.cluster.pod(pod).unwrap().metadata.annotations.unwrap()["aidash.run/command-admission"]
			!= "0"
		{
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
		assert_eq!(
			accepted(server, &call(request("pod_stop"), c)).await["stopped"],
			true
		);
		assert!(rig.cluster.pod(pod).is_none());
	})
	.await
	.expect("an unrelated Pod waited for ensure");
	hold.release();
	assert_eq!(answer(busy).await.0, 200);
}
