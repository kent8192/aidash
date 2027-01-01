//! Run the HTTP server alone. Every sample is taken after a committed change
//! to PostgreSQL, without a scheduler or Worker publishing a metric.
use crate::{
	Store,
	database::test_root,
	http,
	testing::{hire, rival, workspace},
};
use aidash_application::{
	OutsideTx,
	ports::{
		WorkspaceRepository,
		blob_store::{FencedBlobs, StorageGeneration},
	},
	workspace_files::{Blob, NewUpload},
};
use aidash_domain::{
	WorkspaceId,
	duties::{Definition, Schedule, Trigger},
	identity::Principal,
	ids::{IdentityId, TaskId},
	task::{AgentRef, GoalText, Leave, NewTask, TaskLimits, WaitReason},
};
use aidash_harness::execution::terminal;
use chrono::Duration;
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::watch};
use uuid::Uuid;

struct Probe {
	client: reqwest::Client,
	url: String,
}

impl Probe {
	async fn expect(&self, cause: Option<&str>) {
		let mut request = self.client.get(&self.url);
		if let Ok(token) = std::env::var("AIDASH_SCALING_TOKEN") {
			request = request.bearer_auth(token);
		}
		let response = request.send().await.unwrap().error_for_status().unwrap();
		assert_eq!(response.headers()["content-type"], "application/json");
		let value: Value = response.json().await.unwrap();
		// KEDA reads demand_slots directly. The breakdown must neither omit
		// a reason nor count one released wait as both released and ready.
		let mut expected = json!({
			"demand_slots":0,"ready_runs":0,"active_runs":0,"due_duties":0,
			"released_waits":0,"expired_leases":0,"undelivered_outcomes":0,
			"effective_ready_slots":0,
		});
		if let Some(reason) = cause {
			expected["demand_slots"] = json!(1);
			expected[reason] = json!(1);
			if reason == "active_runs" {
				expected["effective_ready_slots"] = json!(1);
			}
		}
		assert_eq!(value, expected);
	}
}

#[tokio::test]
async fn keda_http_demand_wakes_from_zero_for_each_of_the_five_sources() {
	let (_database, store, ws, person) = workspace().await;
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = listener.local_addr().unwrap();
	let (stop, shutdown) = watch::channel(false);
	let probe = Probe {
		client: reqwest::Client::builder()
			.no_proxy()
			.redirect(reqwest::redirect::Policy::none())
			.timeout(std::time::Duration::from_secs(15))
			.build()
			.unwrap(),
		url: format!("http://{address}/api/scaling/worker-demand"),
	};
	let server = http::serve(store.clone(), listener, shutdown, false);
	let samples = async {
		test_root(async |outside| {
			probe.expect(None).await;
			scheduled_duty(&store, outside, ws, person, &probe).await;
			run_lifecycle(&store, outside, ws, person, &probe).await;
		})
		.await;
		stop.send(true).unwrap();
	};
	let (served, ()) = tokio::join!(server, samples);
	served.unwrap();
}

async fn scheduled_duty(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	person: IdentityId,
	probe: &Probe,
) {
	// There are no Tasks yet. Discovery must also see a Workspace whose
	// only source of demand is its clock.
	let duty = store
		.transact(outside, ws, |state, now| {
			let earlier = now - Duration::minutes(2);
			let definition = Definition {
				title: "Daily report".into(),
				goal: GoalText::parse("Report changes since the last check.")?,
				trigger: Trigger::Schedule(Schedule::Interval { every_seconds: 60 }),
				input: Default::default(),
				connection_id: None,
				poll_script_tool_id: None,
				filter_script_tool_id: None,
				coalesce_by_key: false,
				roster: serde_json::from_value(
					serde_json::json!([{"agent":{"agent_id":"reader","agent_version":"1.0.0"},"count":1}]),
				)
				.unwrap(),
				initial_participants: 1,
			};
			let id = state.draft_duty(Principal::Person(person), definition.clone(), earlier)?;
			state.enable_duty(person, id, &definition, earlier)?;
			Ok(id)
		})
		.await
		.unwrap();
	probe.expect(Some("due_duties")).await;
	store
		.transact(outside, ws, |state, now| state.stop_duty(person, duty, now))
		.await
		.unwrap();
	probe.expect(None).await;
}

async fn run_lifecycle(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	person: IdentityId,
	probe: &Probe,
) {
	let agent = hire(store, outside, ws, "reporter", "Summarize the report.").await;
	let (task, run) = store
		.transact(outside, ws, |state, now| {
			let id = state.start_task(
				NewTask {
					id: Uuid::new_v4().into(),
					workspace_id: ws,
					requester: person,
					title: "Read report".into(),
					goal: GoalText::parse("Find the main result.")?,
					limits: TaskLimits {
						initial_participants: 1,
						..Default::default()
					},
					duty_event_id: None,
				},
				&[agent],
				now,
			)?;
			Ok((id, *state.task(id)?.runs.keys().next().unwrap()))
		})
		.await
		.unwrap();
	probe.expect(Some("ready_runs")).await;
	store
		.transact(outside, ws, |state, now| {
			let first = state.acquire(task, run, "reader", Duration::minutes(2), now)?;
			state.leave(first, Leave::Wait(WaitReason::HumanQuestion), now)
		})
		.await
		.unwrap();
	probe.expect(None).await;
	store
		.transact(outside, ws, |state, now| {
			state.answer_run(task, run, person, json!("Page 1"), now)
		})
		.await
		.unwrap();
	probe.expect(Some("released_waits")).await;
	store
		.transact(outside, ws, |state, now| {
			state.acquire(task, run, "resumed", Duration::minutes(2), now)
		})
		.await
		.unwrap();
	probe.expect(Some("active_runs")).await;
	// Move only the recorded deadline, avoiding sleeps and a race against
	// the database clock. No Worker is running to take over the lease.
	store
		.transact(outside, ws, |state, now| {
			state
				.task_mut(task)?
				.runs
				.get_mut(&run)
				.unwrap()
				.lease_expires_at = Some(now);
			Ok(())
		})
		.await
		.unwrap();
	probe.expect(Some("expired_leases")).await;
	store
		.transact(outside, ws, |state, now| state.stop_task(task, person, now))
		.await
		.unwrap();
	probe.expect(Some("undelivered_outcomes")).await;
	assert!(
		terminal::deliver(outside, store, store, store, ws, task)
			.await
			.unwrap()
	);
	probe.expect(None).await;
}

#[tokio::test]
async fn an_abandoned_upload_in_an_otherwise_idle_workspace_wakes_demand_and_is_reaped() {
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let generation = StorageGeneration::new(2).unwrap();
		let staged = store
			.blobs
			.stage_stream(outside, ws, Box::pin(&b"abc"[..]))
			.await
			.unwrap();
		let digest = staged.digest();
		store
			.blobs
			.publish_staged(outside, staged, generation)
			.await
			.unwrap();
		let upload = store
			.transact(outside, ws, |state, now| {
				let new = NewUpload {
					file_name: "book.md".into(),
					media_type: "text/markdown".into(),
					total_bytes: 6,
					expires_at: now + Duration::hours(1),
				};
				let id = state.create_upload(person, new, now)?;
				let row = state.files.uploads.get_mut(&id).unwrap();
				row.parts = vec![Blob {
					digest,
					generation,
					size: 3,
				}];
				row.received_bytes = 3;
				Ok(id)
			})
			.await
			.unwrap();
		assert_eq!(store.worker_demand(outside).await.unwrap().demand_slots, 0);
		assert!(store.actionable(outside).await.unwrap().is_empty());

		store
			.transact(outside, ws, |state, now| {
				let row = state.files.uploads.get_mut(&upload).unwrap();
				row.expires_at = now - Duration::seconds(1);
				Ok(())
			})
			.await
			.unwrap();
		let woken = store.worker_demand(outside).await.unwrap();
		assert_eq!((woken.demand_slots, woken.expired_leases), (1, 1));
		assert_eq!(store.actionable(outside).await.unwrap(), [ws]);

		crate::resources::advance(&store, outside, ws)
			.await
			.unwrap();
		assert_eq!(store.worker_demand(outside).await.unwrap().demand_slots, 0);
		let is_kept = store
			.transact(outside, ws, |state, _| Ok(!state.files.uploads.is_empty()))
			.await
			.unwrap();
		assert!(!is_kept);
		let left = store
			.blobs
			.read_generation(
				outside,
				ws,
				digest,
				generation,
				None,
				&mut tokio::io::sink(),
			)
			.await
			.unwrap();
		assert!(left.is_none(), "its bytes go with it");
	})
	.await;
}

/// The connections and Slots of the one process that answers KEDA once kept the whole deployment
/// at a few Workers.
#[tokio::test]
async fn demand_reaches_1024_slots_and_stops_there() {
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let agent = hire(&store, outside, ws, "reporter", "Summarize the report.").await;
		for (runs, ready, slots) in [(600, 600, 600), (600, 1_200, 1_024)] {
			let agent = agent.clone();
			store
				.transact(outside, ws, |state, now| {
					let new = NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws,
						requester: person,
						title: "Read reports".into(),
						goal: GoalText::parse("Find the main results.")?,
						limits: TaskLimits {
							initial_participants: runs,
							max_concurrency: runs,
							..Default::default()
						},
						duty_event_id: None,
					};
					state.start_task(new, &[agent], now)
				})
				.await
				.unwrap();
			let demand = store.worker_demand(outside).await.unwrap();
			assert_eq!((demand.ready_runs, demand.demand_slots), (ready, slots));
		}
		assert!(store.pool.usage().max < 1_024);
	})
	.await;
}

async fn begin(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	requester: IdentityId,
	agent: &AgentRef,
	runs: u16,
) -> TaskId {
	let agent = agent.clone();
	store
		.transact(outside, ws, |state, now| {
			let new = NewTask {
				id: Uuid::new_v4().into(),
				workspace_id: ws,
				requester,
				title: "Read reports".into(),
				goal: GoalText::parse("Find the main results.")?,
				limits: TaskLimits {
					initial_participants: runs,
					max_concurrency: runs,
					..Default::default()
				},
				duty_event_id: None,
			};
			state.start_task(new, &[agent], now)
		})
		.await
		.unwrap()
}

/// Regression: every poll of KEDA and every pass of a Worker waited for whoever changed something
/// in the Tenant. KEDA gave up, and the Workers it could not count were taken away.
#[tokio::test]
async fn worker_demand_and_actionable_do_not_block_on_a_locked_tenant() {
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let agent = hire(&store, outside, ws, "reporter", "Summarize the report.").await;
		begin(&store, outside, ws, person, &agent, 2).await;
	})
	.await;
	let rival = rival(&store, ws).await;

	test_root(async |outside| {
		let limit = std::time::Duration::from_secs(2);
		let demand = tokio::time::timeout(limit, store.worker_demand(outside))
			.await
			.expect("the demand waited for the lock")
			.unwrap();
		assert_eq!((demand.ready_runs, demand.demand_slots), (2, 2));
		let work = tokio::time::timeout(limit, store.actionable(outside))
			.await
			.expect("the Worker waited for the lock")
			.unwrap();
		assert_eq!(work, [ws]);
	})
	.await;
	rival.rollback().await.unwrap();
}

/// Regression (#2099): every idle Slot of every Pod locked the Tenant twice a second for as long as
/// a Run was at work, and the Workers of these Runs could not renew their leases in time.
#[tokio::test]
async fn runs_at_work_bring_maintenance_and_no_slot() {
	use super::Cursor;
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let agent = hire(&store, outside, ws, "reporter", "Summarize the report.").await;
		let task = begin(&store, outside, ws, person, &agent, 3).await;
		let acquirable = async |outside: &mut OutsideTx| {
			let hint = Some((ws, task));
			let [all, one] = [None, hint].map(|hint| (Cursor::default(), hint));
			let mut found = Vec::new();
			for (cursor, hint) in [all, one] {
				let page = store.work_candidates(outside, cursor, hint).await.unwrap();
				let runs = page
					.candidates
					.iter()
					.map(|row| row.units.acquirable_runs());
				found.push(runs.sum::<u64>());
			}
			assert_eq!(found[0], found[1]);
			found[0]
		};
		assert_eq!(acquirable(outside).await, 3);
		for left in [2, 1, 0] {
			store
				.transact(outside, ws, |state, now| {
					state.acquire_next("worker", Duration::minutes(5), now)
				})
				.await
				.unwrap()
				.unwrap();
			assert_eq!(acquirable(outside).await, left);
			assert_eq!(store.actionable(outside).await.unwrap(), [ws]);
		}
		store
			.transact(outside, ws, |state, now| {
				let run = state.task_mut(task)?.runs.values_mut().next().unwrap();
				run.lease_expires_at = Some(now);
				Ok(())
			})
			.await
			.unwrap();
		assert_eq!(acquirable(outside).await, 1);
	})
	.await;
}

/// Regression (#2099): each Worker Pod took the lock of the Tenant twice a second to find out that
/// there is nothing to look after.
#[tokio::test]
async fn maintenance_with_nothing_to_do_does_not_wait_for_a_locked_tenant() {
	use aidash_runtime::maintenance::Maintenance;
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let agent = hire(&store, outside, ws, "reporter", "Summarize the report.").await;
		begin(&store, outside, ws, person, &agent, 1).await;
		store
			.transact(outside, ws, |state, now| {
				state.acquire_next("worker", Duration::minutes(5), now)
			})
			.await
			.unwrap()
			.unwrap();
	})
	.await;
	let rival = rival(&store, ws).await;
	test_root(async |outside| {
		let limit = std::time::Duration::from_secs(5);
		tokio::time::timeout(limit, crate::resources::advance(&store, outside, ws))
			.await
			.expect("the Duties waited for the lock")
			.unwrap();
		tokio::time::timeout(limit, store.maintain(outside, ws))
			.await
			.expect("maintenance waited for the lock")
			.unwrap();
	})
	.await;
	rival.rollback().await.unwrap();
}

/// What a Run said to its model is nearly all there is of a Workspace. Whoever only looks goes
/// without it, and misses nothing else.
#[tokio::test]
async fn a_look_leaves_the_conversations_in_the_database() {
	use aidash_application::coordination::CONVERSATION;
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let agent = hire(&store, outside, ws, "reporter", "Summarize the report.").await;
		let task = begin(&store, outside, ws, person, &agent, 2).await;
		let history = json!({"steps": 7, "history": ["x".repeat(300_000)]});
		let said = history.clone();
		let run = store
			.transact(outside, ws, move |state, now| {
				let auth = state
					.acquire_next("worker", Duration::minutes(5), now)?
					.unwrap();
				let state = state.task_mut(task)?;
				state.keep(auth.run_id, CONVERSATION, &said)?;
				state.keep(auth.run_id, "live_preview", &json!({"id": 1}))?;
				state.wait_inputs.insert(auth.run_id, json!(null));
				state.duty_input = Some(json!({"files": []}));
				Ok(auth.run_id)
			})
			.await
			.unwrap();

		let seen = store
			.read_workspace(outside, ws, move |state, now| {
				let census = state.run_census(now)?;
				let state = state.task(task)?;
				assert!(state.kept::<Value>(run, CONVERSATION).is_err());
				assert!(!state.contexts[&run].to_string().contains("xxx"));
				assert!(state.kept::<Value>(run, "engine")?.is_some());
				Ok((
					state.kept::<Value>(run, "engine")?,
					state.kept::<Value>(run, "live_preview")?,
					state.wait_inputs.clone(),
					state.duty_input.clone(),
					state.agents.clone(),
					state.runs.clone(),
					census,
				))
			})
			.await
			.unwrap();
		let whole = store
			.transact(outside, ws, move |state, now| {
				let census = state.run_census(now)?;
				let state = state.task(task)?;
				assert_eq!(state.kept::<Value>(run, CONVERSATION)?, Some(history));
				Ok((
					state.kept::<Value>(run, "engine")?,
					state.kept::<Value>(run, "live_preview")?,
					state.wait_inputs.clone(),
					state.duty_input.clone(),
					state.agents.clone(),
					state.runs.clone(),
					census,
				))
			})
			.await
			.unwrap();
		assert_eq!(seen, whole);
		assert_eq!(store.census(outside).await.unwrap().0, whole.6);
	})
	.await;
}

#[tokio::test]
async fn scoped_waits_share_one_deadline_and_are_counted_once_when_due() {
	use super::{CandidateTarget, Cursor};
	use aidash_domain::{PeerWait, PeerWaitCondition, PeerWaitOutcome};
	let (_db, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let agent = hire(&store, outside, ws, "reader", "Read reports.").await;
		let task = begin(&store, outside, ws, person, &agent, 4).await;
		let sibling = begin(&store, outside, ws, person, &agent, 1).await;
		let (first, next) =
			WorkspaceRepository::transact_task(&store, outside, ws, task, |state, now| {
				assert!(state.task(sibling).is_err());
				let ids: Vec<_> = state.task(task)?.runs.keys().copied().collect();
				let lease = Duration::minutes(5);
				let peer = state.acquire(task, ids[0], "a", lease, now)?;
				let retry = state.acquire(task, ids[1], "b", lease, now)?;
				let later = state.acquire(task, ids[2], "c", lease, now)?;
				state.acquire(task, ids[3], "d", lease, now)?;
				let wait = PeerWait {
					any_of: vec![PeerWaitCondition::Elapsed { seconds: 2 }],
					timeout_seconds: Some(120),
				};
				assert!(matches!(
					state.peer_wait(peer, wait, now)?,
					PeerWaitOutcome::Waiting(_)
				));
				state.wait_model_retry(retry, Duration::seconds(2), now)?;
				state.wait_model_retry(later, Duration::seconds(60), now)?;
				let first = state.earliest_deadline().unwrap();
				assert_eq!(first, now + Duration::seconds(2));
				Ok((first, state.earliest_deadline_after(first).unwrap()))
			})
			.await
			.unwrap();
		assert_eq!(store.earliest_deadline(outside).await.unwrap(), Some(first));
		let demand = store.worker_demand(outside).await.unwrap();
		assert_eq!(
			(demand.active_runs, demand.ready_runs, demand.released_waits),
			(1, 1, 0)
		);
		let wait = (first - chrono::Utc::now()).to_std().unwrap_or_default();
		tokio::time::sleep(wait + std::time::Duration::from_millis(50)).await;
		assert_eq!(store.earliest_deadline(outside).await.unwrap(), Some(next));
		let demand = store.worker_demand(outside).await.unwrap();
		assert_eq!(
			(demand.active_runs, demand.ready_runs, demand.released_waits),
			(1, 1, 2)
		);
		let page = store
			.work_candidates(outside, Cursor::default(), Some((ws, task)))
			.await
			.unwrap();
		assert_eq!(page.candidates.len(), 1);
		let row = page.candidates[0];
		assert_eq!(row.target, CandidateTarget::Task(task));
		assert_eq!(row.units.released_waits, 2);
		assert_eq!(row.oldest_wait, first);
		let cursor = Cursor {
			tasks: Some(task.get().min(sibling.get())),
			..Cursor::default()
		};
		let rest = store.work_candidates(outside, cursor, None).await.unwrap();
		assert_eq!(rest.candidates.len(), 1);
		assert_eq!(
			rest.candidates[0].target,
			CandidateTarget::Task(task.max(sibling))
		);
		assert_eq!(rest.next, Cursor::default());
	})
	.await;
}
