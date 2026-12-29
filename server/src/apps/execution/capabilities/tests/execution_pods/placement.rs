//! Exercise the worker, real Access, invocation journal and SQL locks. A
//! restarted worker has only the stored operation and no local wakeup.
use super::*;
use aidash_domain::{Run, RunControl, RunPhase};
use aidash_server::database::native;
use reinhardt::query::{Expr, IntoIden, SimpleExpr};
use tokio::time::{sleep, timeout};

/// A rival's transaction: the worker steps of these tests run on the test's own task.
async fn hold_space(p: &Pod, space: Uuid) -> native::Transaction {
	let mut holder = p.f.store.pool.begin_elsewhere(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::advisory_xact(
		&mut *holder,
		aidash_server::database::lock_order::LockResource::AdvisoryScratchSpace,
		aidash_server::database::lock_order::LockKey::Text(format!("task-pods:acme:{space}")),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![
				Expr::value(format!("task-pods:acme:{space}")).into(),
				Expr::value(0_i64).into(),
			],
		)],
	)
	.await
	.unwrap();
	holder
}

async fn next_step(p: &Pod, run: Uuid) -> Run {
	let worker = aidash_server::harness::Harness {
		federation: p.f.clone(),
	};
	timeout(Duration::from_secs(20), async {
		while !worker.worker_once().await.unwrap() {
			sleep(Duration::from_millis(50)).await;
		}
		aidash_server::database::test_root(async |outside| {
			p.f.store.run(outside, &TEST_FIXTURE, run).await
		})
		.await
		.unwrap()
	})
	.await
	.expect("the worker must yield even with the Space lock held")
}

async fn lease_until(p: &Pod, run: Uuid) -> Option<chrono::DateTime<chrono::Utc>> {
	sqlx::query_scalar("SELECT until FROM run_leases WHERE run_id = $1")
		.bind(run)
		.fetch_optional(p.f.store.pool.fixture_driver())
		.await
		.unwrap()
}

async fn pending_read(p: &Pod) -> Run {
	p.runner
		.lock()
		.files
		.insert("probe.txt".into(), b"evidence".to_vec());
	p.runner
		.script([call("file_read", json!({"path":"probe.txt","max_bytes":8}))]);
	let mut run = p.place(p.admit().await).await.run;
	for _ in 0..8 {
		if run.phase() == RunPhase::ToolCall {
			return run;
		}
		assert!(!run.phase().is_terminal(), "{:?}", run.causes);
		run = next_step(p, run.id).await;
	}
	panic!("the admitted Tool never reached its send boundary");
}

#[rstest::rstest]
#[tokio::test]
async fn placement_survives_worker_turnover_and_missing_release_without_a_failed_delivery(
	#[future] pod: Pod,
) {
	let p = pod.await;
	let run = pending_read(&p).await;
	let space = p.scratch_space(&run).await;
	let holder = hold_space(&p, space).await;
	let mut previous = None;
	for collision in 1..=3 {
		let current = next_step(&p, run.id).await;
		assert_eq!(current.phase(), RunPhase::ToolCall);
		assert_eq!(current.lease_owner, None);
		assert_eq!(lease_until(&p, run.id).await, None);
		assert!(current.recovery.retry.is_none());
		assert_eq!(current.recovery.lease_recoveries, 0);
		assert!(
			current.causes.current_wait.is_none(),
			"{:?}",
			current.causes
		);
		let wait = current.recovery.placement.unwrap();
		assert_eq!(wait.space, space);
		assert_eq!(wait.collisions, collision);
		assert_eq!(wait.parked(), collision == 3);
		assert_eq!(wait.released_at, None);
		if let Some((since, operation, ticket)) = previous {
			assert_eq!(wait.since, since);
			assert_eq!(wait.operation, operation);
			assert_ne!(wait.ticket, ticket);
		}
		previous = Some((wait.since, wait.operation, wait.ticket));
		assert_eq!(p.runner.calls("/v2/files/read"), 0);
		let worker = aidash_server::harness::Harness {
			federation: p.f.clone(),
		};
		assert!(!worker.worker_once().await.unwrap(), "premature claim");
	}
	// No capability worker, release observer or in-memory retry survives.
	holder.rollback().await.unwrap();
	let ended = p.drive(run.id).await;
	assert_eq!(ended.phase(), RunPhase::Completed, "{:?}", ended.causes);
	assert!(ended.recovery.placement.is_none());
	assert_eq!(
		result_of(&tool_results(&ended), "file_read")["content"],
		"evidence"
	);
	assert_eq!(p.runner.calls("/v2/files/read"), 1);
	p.close().await;
}

async fn shared_space(p: &mut Pod) -> (String, String) {
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let owner = common::subject_credential(&p.f.store, "acme", "bob").await;
	let space = common::expect(
		common::post(
			&p.app,
			&owner,
			"/api/scratch-spaces",
			json!({"node":node,"name":"Reports"}),
		)
		.await,
		200,
	);
	let members = format!(
		"/api/scratch-spaces/{}/members",
		space["id"].as_str().unwrap()
	);
	common::expect(
		common::post(&p.app, &owner, &members, json!({"subject":"alice"})).await,
		200,
	);
	let opened = common::expect(
		p.post(
			"/api/threads",
			json!({
				"title":"Report","request":"Read probe.txt.","target_kind":"node",
				"target":{"id":node,"version":"1"},"scratch_space_id":space["id"]
			}),
		)
		.await,
		200,
	);
	p.task = serde_json::from_value(opened["task"]["id"].clone()).unwrap();
	(owner, members)
}

#[rstest::rstest]
#[tokio::test]
async fn placement_resume_rechecks_effective_scratch_membership(#[future] pod: Pod) {
	let mut p = pod.await;
	let (owner, members) = shared_space(&mut p).await;
	let run = pending_read(&p).await;
	let holder = hold_space(&p, p.scratch_space(&run).await).await;
	let blocked = next_step(&p, run.id).await;
	assert!(blocked.recovery.placement.is_some());
	holder.rollback().await.unwrap();
	common::expect(
		common::post(
			&p.app,
			&owner,
			&format!("{members}/remove"),
			json!({"subject":"alice"}),
		)
		.await,
		200,
	);
	let current = aidash_server::database::test_root(async |outside| {
		p.f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	let resumed = if current.control == RunControl::Active && !current.phase().is_terminal() {
		next_step(&p, run.id).await
	} else {
		current
	};
	assert_eq!(p.runner.calls("/v2/files/read"), 0);
	assert!(
		resumed.control != RunControl::Active
			|| resumed.phase().is_terminal()
			|| tool_results(&resumed)
				.iter()
				.any(|(name, result)| name == "file_read" && result["error"].is_string()),
		"revocation must stop the retry: {:?}",
		resumed.state
	);
	p.close().await;
}

#[rstest::rstest]
#[case::release(false, false)]
#[case::revoked(true, false)]
#[case::release_after_startup(false, true)]
#[case::revoked_during_startup(true, true)]
#[tokio::test]
async fn prepared_command_reuses_its_operation_after_release(
	#[case] revoke: bool,
	#[case] delay_start: bool,
	#[future] pod: Pod,
) {
	let mut p = pod.await;
	let membership = if revoke {
		Some(shared_space(&mut p).await)
	} else {
		None
	};
	let run = p.admit().await;
	let space = p.scratch_space(&run).await;
	let input = json!({"idempotency_key":Uuid::new_v4(),"command":"echo hello pod","expected_revision":1,"timeout_seconds":30});
	let admitted = common::expect(p.shell(run.id, input).await, 200);
	let id = &admitted["operation_id"];
	let holder = hold_space(&p, space).await;
	let worker = CapabilityWorker::start(&p);
	let blocked = timeout(Duration::from_secs(20), async {
		loop {
			let (state, result) = p.operation(id).await;
			assert_eq!(state, "prepared", "{result}");
			if result["placement_wait"]["collisions"]
				.as_u64()
				.unwrap_or_default()
				>= 3
			{
				break result;
			}
			sleep(Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("prepared operation never yielded to placement");
	assert_eq!(blocked["placement_wait"]["space"], space.to_string());
	assert!(
		blocked["waiting_reason"]
			.as_str()
			.unwrap()
			.contains("placement")
	);
	assert_eq!(p.runner.calls("/v2/commands/submit"), 0);
	assert_eq!(
		p.poll(run.id, id).await["waiting_reason"],
		blocked["waiting_reason"]
	);
	// Keep the live release case. In the restart cases a fresh reconciler
	// has to rediscover the command from its committed ticket alone.
	let live = if delay_start || revoke {
		worker.stop().await;
		None
	} else {
		Some(worker)
	};
	p.runner.lock().delay_pod_start = delay_start;
	holder.rollback().await.unwrap();
	if delay_start {
		let startup = CapabilityWorker::start(&p);
		let waiting = timeout(Duration::from_secs(20), async {
			loop {
				let (state, result) = p.operation(id).await;
				assert_eq!(state, "prepared", "{result}");
				if result["waiting_reason"] == "Task Pod starting" {
					break result;
				}
				sleep(Duration::from_millis(50)).await;
			}
		})
		.await
		.expect("a Runner ensure cannot stand in for a Running observation");
		startup.stop().await;
		assert!(waiting.get("placement_wait").is_none(), "{waiting}");
		assert!(waiting["placement_recheck"].is_string(), "{waiting}");
		assert_eq!(p.runner.calls("/v2/commands/submit"), 0);
		p.runner.lock().delay_pod_start = false;
	}
	if let Some((owner, members)) = membership {
		common::expect(
			common::post(
				&p.app,
				&owner,
				&format!("{members}/remove"),
				json!({"subject":"alice"}),
			)
			.await,
			200,
		);
		let worker = CapabilityWorker::start(&p);
		timeout(Duration::from_secs(20), async {
			loop {
				let (state, result) = p.operation(id).await;
				if matches!(state.as_str(), "failed" | "cancelled") {
					assert!(result.get("placement_wait").is_none());
					assert!(result.get("placement_recheck").is_none());
					break;
				}
				assert_eq!(state, "prepared");
				sleep(Duration::from_millis(50)).await;
			}
		})
		.await
		.expect("revocation must resolve the unsent command");
		worker.stop().await;
		assert_eq!(p.runner.calls("/v2/commands/submit"), 0);
		p.close().await;
		return;
	}
	let worker = live.unwrap_or_else(|| CapabilityWorker::start(&p));
	let done = p.poll_until(run.id, id, &["completed"]).await;
	assert_eq!(done["exit_code"], 0);
	worker.stop().await;
	let submits = p.runner.bodies("/v2/commands/submit");
	assert_eq!(submits.len(), 1);
	assert_eq!(&submits[0]["operation_id"], id);
	let (_, completed) = p.operation(id).await;
	assert!(completed.get("placement_wait").is_none());
	assert!(completed.get("placement_recheck").is_none());
	p.close().await;
}
