//! ADR 0116/0136: the Read Recheck of a running command. When the Run loses
//! the authority its reads came from, the denial is recorded first, then the
//! Runner stops the Run's work in the Pod; a stop that fails is retried until
//! the Runner confirms it, the running command is withdrawn, and the Run
//! starts nothing new in the Pod.
use super::runner::refusal;
use super::*;

/// A Run alice started in bob's named Scratch Space, which she is a member
/// of: bob's token, the Space's members URL and the Run.
async fn shared_space_run(
	p: &mut Pod,
	goal: Option<&str>,
) -> (String, String, aidash_server::domain::Run) {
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
				"title":"Report","request":"Attach the report.",
				"goal":goal,
				"target_kind":"node","target":{"id":node,"version":"1"},"scratch_space_id":space["id"]
			}),
		)
		.await,
		200,
	);
	p.task = serde_json::from_value(opened["task"]["id"].clone()).unwrap();
	let run = p.admit().await;
	(owner, members, run)
}

/// A person who may no longer use a Scratch Space reads nothing more from it:
/// neither an image the Runner was still sending when she was removed, nor a
/// search she could make before.
#[rstest::rstest]
#[tokio::test]
async fn a_removed_member_reads_no_image_and_no_saved_tree(
	#[future]
	#[with(false, FakeRunner::with_staging())]
	pod: Pod,
) {
	let mut p = pod.await;
	let (owner, members, run) = shared_space_run(&mut p, None).await;
	let worker = CapabilityWorker::start(&p);
	let search = format!("/api/executions/{}/files/search", run.id);
	let listing = json!({"scope":"scratch","mode":"path","query":""});
	let (status, listed) = p.post(&search, listing.clone()).await;
	assert_eq!(status, 200, "{listed}");
	assert_eq!(listed["read"]["source"], "space_base", "{listed}");

	let (read_started, read) = tokio::sync::oneshot::channel();
	let (release, read_held) = tokio::sync::oneshot::channel();
	{
		let mut runner = p.runner.lock();
		runner.files.insert("chart.png".into(), b"image".to_vec());
		runner.read_started = Some(read_started);
		runner.read_held = Some(read_held);
	}
	let refused = {
		// The step owns a transaction capability, so it runs as the worker's
		// step does: on a task of its own, beside the removal.
		let (f, run) = (p.f.clone(), run.clone());
		let mut image = tokio::spawn(aidash_server::database::run_owner(
			aidash_server::database::run_root(async move |outside| {
				let step = aidash_server::authorization::services::execution::Step::begin(
					outside, &f, &run,
				)
				.await
				.unwrap();
				step.scratch_image(outside, &f.store, "chart.png").await
			}),
		));
		// The Runner keeps its reply back until the removal commits.
		tokio::select! {
			biased;
			started = read => started.expect("the Runner reads the image"),
			result = &mut image => panic!("the image was read before the Runner was asked: {result:?}"),
		}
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
		release.send(()).expect("the Runner holds the read");
		image.await.unwrap().expect_err("the image is withheld")
	};
	assert!(refused.is_forbidden(), "{refused:?}");

	let (status, refused) = p.post(&search, listing).await;
	assert_ne!(status, 200, "{refused}");
	assert!(refused.get("matches").is_none(), "{refused}");
	worker.stop().await;
	p.close().await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DuringAttachmentRead {
	RevokeMembership,
	KeepMembership,
	ReplacePod,
	RevokeCredential,
}

#[rstest::rstest]
#[case::membership_revoked(DuringAttachmentRead::RevokeMembership)]
#[case::membership_retained(DuringAttachmentRead::KeepMembership)]
#[case::completion_pod_replaced(DuringAttachmentRead::ReplacePod)]
#[case::completion_credential_revoked(DuringAttachmentRead::RevokeCredential)]
#[tokio::test]
async fn attachment_rechecks_membership_and_placement_after_pod_ensure(
	#[case] change: DuringAttachmentRead,
	#[future]
	#[with(false, FakeRunner::with_staging())]
	pod: Pod,
) {
	use aidash_domain::{RunControl, RunPhase};
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	use tokio::time::{sleep, timeout};

	let mut p = pod.await;
	let during_read = matches!(
		change,
		DuringAttachmentRead::ReplacePod | DuringAttachmentRead::RevokeCredential
	);
	let (owner, members, run) =
		shared_space_run(&mut p, (!during_read).then_some("Deliver report.txt.")).await;
	let (read_started, read) = tokio::sync::oneshot::channel();
	let (release_read, read_held) = tokio::sync::oneshot::channel();
	{
		let mut runner = p.runner.lock();
		runner.files.insert("report.txt".into(), b"report".to_vec());
		runner.next_manifest_error = Some(refusal(409, "stale_generation"));
		if during_read {
			runner.read_started = Some(read_started);
			runner.read_held = Some(read_held);
		} else {
			runner.ensure_error = Some(refusal(409, "space_base_staging"));
		}
	}
	p.runner.script([
		json!({"role":"assistant","content":r#"{"text":"Report attached.","attachments":["report.txt"]}"#}),
		json!({"role":"assistant","content":r#"{"verdict":"met","reason":"The report is attached."}"#}),
	]);

	// The worker creates the volume and observes its claim, which the Run waits for.
	let worker = CapabilityWorker::start(&p);
	let advance = async {
		let harness = aidash_server::harness::Harness {
			federation: p.f.clone(),
		};
		loop {
			let worked = harness.worker_once().await.unwrap();
			let current = aidash_server::database::test_root(async |outside| {
				p.f.store.run(outside, &TEST_FIXTURE, run.id).await
			})
			.await
			.unwrap();
			if current.control == RunControl::Paused || current.phase().is_terminal() {
				break current;
			}
			if !worked {
				sleep(Duration::from_millis(50)).await;
			}
		}
	};
	let release = async {
		while p.runner.calls("/v2/pods/ensure") == 0 || p.runner.calls("/v2/files/manifest") == 0 {
			sleep(Duration::from_millis(50)).await;
		}
		assert_eq!(p.runner.calls("/v2/files/manifest"), 1);
		if change == DuringAttachmentRead::RevokeMembership {
			let removed = timeout(
				Duration::from_secs(10),
				common::post(
					&p.app,
					&owner,
					&format!("{members}/remove"),
					json!({"subject":"alice"}),
				),
			)
			.await
			.expect("membership removal blocked on pending Pod ensure");
			common::expect(removed, 200);
		}
		p.runner.lock().ensure_error = None;
	};
	let current = timeout(Duration::from_secs(120), async {
		if !during_read {
			return tokio::join!(advance, release).0;
		}
		// The Runner has checked the lease and received a read on generation 1.
		// It keeps its reply back until the revocation or replacement commits.
		tokio::pin!(advance);
		tokio::select! {
			biased;
			started = read => started.expect("Runner did not read the attachment"),
			_ = &mut advance => panic!("Run ended without reading the attachment"),
		}
		if change == DuringAttachmentRead::RevokeCredential {
			// A new credential issued during recheck cannot authorize an earlier read.
			let revoke = Query::delete()
				.from_table(Alias::new("workload_egress_credentials"))
				.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
				.and_where(Expr::col("kind").eq("aidash-run-v1"))
				.to_string(PostgresQueryBuilder);
			let revoked = sqlx::query(&revoke)
				.execute(p.f.store.pool.fixture_driver())
				.await
				.unwrap();
			assert!(revoked.rows_affected() > 0);
			release_read.send(()).expect("the Runner holds the read");
			return advance.await;
		}
		let replace = Query::update()
			.table(Alias::new("execution_task_pods"))
			.value(Alias::new("generation"), Expr::value(2_i64))
			.and_where(Expr::col("task_id").eq(Expr::value(run.task_id)))
			.and_where(Expr::col("generation").eq(1_i64))
			.to_string(PostgresQueryBuilder);
		let updated = sqlx::query(&replace)
			.execute(p.f.store.pool.fixture_driver())
			.await
			.unwrap();
		assert_eq!(updated.rows_affected(), 1);
		// Ending a Pod advances the Task fence of its Layer with it.
		let fence = Query::update()
			.table(Alias::new("execution_task_layers"))
			.value_expr(
				Alias::new("task_generation"),
				Expr::cust("task_generation + 1"),
			)
			.and_where(Expr::col("task_id").eq(Expr::value(run.task_id)))
			.to_string(PostgresQueryBuilder);
		let updated = sqlx::query(&fence)
			.execute(p.f.store.pool.fixture_driver())
			.await
			.unwrap();
		assert_eq!(updated.rows_affected(), 1);
		p.runner
			.lock()
			.files
			.insert("report.txt".into(), b"replacement".to_vec());
		release_read.send(()).expect("the Runner holds the read");
		advance.await
	})
	.await
	.expect("the Run did not settle after Pod ensure");
	let judged = p.runner.lock().model_requests.iter().any(|request| {
		request["messages"]
			.to_string()
			.contains("aidash_deliverable_record")
	});
	if during_read {
		assert!(!judged);
		assert_eq!(
			p.runner.calls("/v2/files/read"),
			if change == DuringAttachmentRead::ReplacePod {
				2
			} else {
				1
			}
		);
		// The bytes of the replaced Pod were never staged. A published attachment
		// keeps its planned completion, so only one without a message is pending.
		let staged = Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("channel_attachments"))
			.and_where(Expr::col("thread_id").eq(Expr::value(run.thread_id)))
			.and_where(Expr::col("planned_completion").is_not_null())
			.and_where(Expr::col("message_id").is_null())
			.to_string(PostgresQueryBuilder);
		let pending: Option<Uuid> = sqlx::query_scalar(&staged)
			.fetch_optional(p.f.store.pool.fixture_driver())
			.await
			.unwrap();
		assert_eq!(pending, None, "stale bytes staged for completion");
		let history = common::expect(
			common::get(
				&p.app,
				&p.token,
				&format!("/api/threads/{}/message-history", run.thread_id),
			)
			.await,
			200,
		);
		let attachments: Vec<_> = history["messages"]
			.as_array()
			.unwrap()
			.iter()
			.flat_map(|message| message["attachments"].as_array().unwrap())
			.collect();
		if change == DuringAttachmentRead::ReplacePod {
			assert_eq!(current.phase(), RunPhase::Completed, "{:?}", current.causes);
			assert_eq!(attachments.len(), 1, "{history}");
			let id = attachments[0]["id"].as_str().unwrap();
			let download = p
				.app
				.api_http
				.request(
					http::Method::GET,
					&format!("/api/threads/{}/attachments/{id}", run.thread_id),
				)
				.header("Authorization", format!("Bearer {}", p.token))
				.send()
				.await
				.unwrap();
			assert_eq!(download.status_code(), 200);
			assert_eq!(download.body().as_ref(), b"replacement");
		} else {
			assert!(attachments.is_empty(), "{history}");
			assert_eq!(current.control, RunControl::Paused, "{:?}", current.causes);
		}
	} else if change == DuringAttachmentRead::RevokeMembership {
		assert_eq!(current.control, RunControl::Paused, "{:?}", current.causes);
		// One more attempt may start before the removal commits. A step that
		// starts after it is refused before the Runner is asked.
		assert!(p.runner.calls("/v2/files/manifest") <= 2);
		assert!(!judged, "revoked evidence reached the Goal judge");
		assert_eq!(p.runner.calls("/v2/files/read"), 0);
	} else {
		assert_eq!(current.phase(), RunPhase::Completed, "{:?}", current.causes);
		assert!(judged);
		assert_eq!(p.runner.calls("/v2/files/read"), 1);
	}
	worker.stop().await;
	p.close().await;
}

async fn revocation(p: &Pod, run: Uuid) -> Option<(String, Option<chrono::DateTime<chrono::Utc>>)> {
	sqlx::query_as("SELECT reason, stopped_at FROM egress_run_revocations WHERE run_id = $1")
		.bind(run)
		.fetch_optional(p.f.store.pool.fixture_driver())
		.await
		.unwrap()
}

async fn stopped_at(p: &Pod, run: Uuid) -> chrono::DateTime<chrono::Utc> {
	let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
	loop {
		if let Some((_, Some(stopped))) = revocation(p, run).await {
			return stopped;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"the Run stop was never confirmed: {:?}",
			revocation(p, run).await
		);
		tokio::time::sleep(Duration::from_millis(200)).await;
	}
}

#[rstest::rstest]
#[case::the_runner_stops_at_once(false)]
#[case::the_first_stop_fails(true)]
#[tokio::test]
async fn a_revoked_run_is_stopped_in_the_pod_and_starts_nothing_new(
	#[case] first_stop_fails: bool,
	#[future] pod: Pod,
) {
	// Arrange: a running command.
	let p = pod.await;
	let run = p.admit().await;
	let space = p.scratch_space(&run).await;
	let worker = CapabilityWorker::start(&p);
	let (status, admitted) = p
		.shell(
			run.id,
			json!({"idempotency_key":Uuid::new_v4(),"command":"sleep 600","expected_revision":1,"timeout_seconds":60}),
		)
		.await;
	assert_eq!(status, 200, "{admitted}");
	let operation = admitted["operation_id"].clone();
	p.poll_until(run.id, &operation, &["running"]).await;
	worker.stop().await;

	// Act: the Tenant withdraws reading the Run's Task.
	let mut policy = p.policy.clone();
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"withdraw-task-read","effect":"deny","subjects":{"any":true},
		"actions":["task.read"],"resources":{"kinds":["task"]},
	}));
	let (status, body) = request(
		&p.app,
		&common::administrator_token(&p.f.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":2,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	if first_stop_fails {
		p.runner.lock().run_stop_error = Some(refusal(503, "runner_unavailable"));
	}
	let _worker = CapabilityWorker::start(&p);

	// Assert: the denial is durable before the Runner answers.
	let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
	while p.runner.calls("/v2/runs/stop") == 0 {
		assert!(
			tokio::time::Instant::now() < deadline,
			"no Run stop was sent"
		);
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
	let (reason, _) = revocation(&p, run.id).await.expect("a recorded revocation");
	assert_eq!(reason, "read_refused");
	if first_stop_fails {
		assert_eq!(revocation(&p, run.id).await.unwrap().1, None, "unconfirmed");
		p.runner.lock().run_stop_error = None;
	}
	stopped_at(&p, run.id).await;
	let stops = p.runner.bodies("/v2/runs/stop");
	assert!(
		stops
			.iter()
			.all(|stop| stop["reason"] == "run_authority_revoked"
				&& stop["run_id"] == run.id.to_string()
				&& stop["scratch_space_id"] == space.to_string())
	);
	if first_stop_fails {
		assert!(stops.len() >= 2, "a failed stop is retried: {stops:?}");
	}
	// The command is withdrawn: its authority ended, and the Runner's report
	// for it confirms it stopped.
	let result = p.operation_until(&operation, "withdrawn").await;
	assert_eq!(result["error"], "AUTHORITY_WITHDRAWN", "{result}");
	assert_eq!(result["termination_confirmed"], true);
	assert_eq!(result["effects_may_have_occurred"], true);
	// The Pod no longer runs it.
	let stopped = p.runner.lock().commands[operation.as_str().unwrap()]
		.result
		.clone();
	// Either the Run stop or the withdrawal's own Run cancel ended it first.
	assert_ne!(stopped["status"], "running", "{stopped}");
	assert!(
		matches!(
			stopped["stop_reason"].as_str(),
			Some("run_authority_revoked" | "run_ended")
		),
		"{stopped}"
	);
	// A later call reaches nothing in the Pod.
	let submits = p.runner.calls("/v2/commands/submit");
	let (status, next) = p
		.shell(
			run.id,
			json!({"idempotency_key":Uuid::new_v4(),"command":"echo after","expected_revision":1,"timeout_seconds":60}),
		)
		.await;
	if status == 200 {
		let failed = p.operation_until(&next["operation_id"], "failed").await;
		assert_eq!(
			failed["error"]["code"], "SCRATCH_SPACE_UNAVAILABLE",
			"{failed}"
		);
	} else {
		assert!(matches!(status, 403 | 404 | 409), "{status} {next}");
	}
	assert_eq!(p.runner.calls("/v2/commands/submit"), submits);
	p.close().await;
}
