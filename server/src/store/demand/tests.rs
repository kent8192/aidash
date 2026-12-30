//! Run the HTTP server alone. Every sample is taken after a committed change
//! to PostgreSQL, without a scheduler or Worker publishing a metric.
use crate::{
	Store,
	database::{scope::DatabaseScope, test_root},
	http,
	models::{ConfiguratorMessages, ConfiguratorSessions},
	testing::{hire, in_tenant, rival, tenant_of, workspace},
};
use aidash_application::{
	OutsideTx,
	coordination::InferenceRoute,
	ports::{
		WorkspaceRepository,
		blob_store::{FencedBlobs, StorageGeneration},
	},
	tenants::NewWorkspace,
	workspace_files::{Blob, NewUpload},
};
use aidash_domain::{
	WorkspaceId,
	budgets::{BudgetMonth, NewReservation, Purpose},
	duties::{Definition, Schedule, Trigger},
	identity::Principal,
	ids::{IdentityId, TaskId},
	task::{AgentRef, GoalText, Leave, NewTask, TaskLimits, WaitReason},
	workspace::WorkspaceAccessMode,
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
				initial_participants: 1,
				budget_limit_nanocredits: None,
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

/// The scan adds up the Tenant's month itself, because the function for it locks the Tenant. With
/// the exact sum as the Budget nothing may start, and with one nanocredit more it may.
#[tokio::test]
async fn what_a_sibling_workspace_spent_of_the_tenants_budget_suppresses_demand() {
	let (_database, store, ws, person) = workspace().await;
	test_root(async |outside| {
		let agent = hire(&store, outside, ws, "reporter", "Summarize the report.").await;
		begin(&store, outside, ws, person, &agent, 1).await;
		let tenant = tenant_of(&store, outside, ws).await;
		let sibling = in_tenant(&store, outside, ws, |state, now| {
			let new = NewWorkspace {
				label: "Sibling".into(),
				slug: None,
				access_mode: WorkspaceAccessMode::Open,
				dreaming_enabled: None,
				// Less than its Task asks for the judges, so it bounds what they count for.
				monthly_budget_nanocredits: Some(1_000),
				member_ids: Default::default(),
				history_disclosure_accepted: true,
			};
			Ok(state.create_workspace(person, new, now)?.id)
		})
		.await;
		let task = begin(&store, outside, sibling, person, &agent, 1).await;
		store
			.transact(outside, sibling, |state, now| {
				state.task_mut(task)?.task.judge_headroom_nanocredits = 0;
				let run = *state.task(task)?.runs.keys().next().unwrap();
				let auth = state.acquire(task, run, "worker", Duration::minutes(2), now)?;
				let last_month = BudgetMonth::of(now).starts_at() - Duration::days(1);
				for (estimate, settled, at) in [
					(100, Some(70), now),
					(40, None, now),
					(500, Some(500), last_month),
				] {
					let id = Uuid::new_v4().into();
					let new = NewReservation {
						tenant_id: tenant,
						attempt_id: id,
						authority: auth,
						purpose: Purpose::Participant,
						request_digest: "e".repeat(64),
						estimate_nanocredits: estimate,
					};
					let route = InferenceRoute {
						model: "local".into(),
						connection_id: None,
					};
					state.reserve_inference(new, route, at)?;
					match settled {
						Some(actual) => state.settle(id, actual, now).map(|_| ())?,
						None => state.mark_unknown(id)?,
					}
				}
				state.task_mut(task)?.task.judge_headroom_nanocredits = 5_000;
				state.leave(auth, Leave::Wait(WaitReason::HumanQuestion), now)
			})
			.await
			.unwrap();
		configurator_turn(&store, outside, ws, person).await;

		// Of the sibling 70 and 40, and for its judges the 890 left of its 1,000. The turn of the
		// Configurator holds 7 and cost 3. What the Task here keeps for its judges is on top.
		let own = store
			.read_workspace(outside, ws, |state, now| Ok(state.tenant_share(now)))
			.await
			.unwrap();
		assert_eq!((own.settled_nanocredits, own.reserved_nanocredits), (0, 0));
		let spent = own.judge_headroom_nanocredits + 1_000 + 10;
		for (budget, slots) in [(spent, 0), (spent + 1, 1)] {
			in_tenant(&store, outside, ws, |state, _| {
				state.tenant.monthly_budget_nanocredits = Some(budget);
				Ok(())
			})
			.await;
			let demand = store.worker_demand(outside).await.unwrap();
			assert_eq!((demand.ready_runs, demand.demand_slots), (slots, slots));
			let work = store.actionable(outside).await.unwrap();
			assert_eq!(work, vec![ws; slots as usize]);
		}
	})
	.await;
}

/// One answer of the Tenant Configurator, which holds 7 nanocredits and cost 3.
async fn configurator_turn(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	person: IdentityId,
) {
	let tenant = tenant_of(store, outside, ws).await.get();
	store
		.pool
		.atomic_with(outside, &DatabaseScope::Tenant(tenant), async |tx| {
			let now = crate::store::clock(tx).await?;
			let session = ConfiguratorSessions {
				id: Uuid::new_v4(),
				tenant_id: tenant,
				title: "Set up".into(),
				created_by: person.get(),
				selected_engine: None,
				created_at: now,
				updated_at: now,
			};
			session.add(tx).await?;
			ConfiguratorMessages {
				id: Uuid::new_v4(),
				tenant_id: tenant,
				session_id: session.id,
				sequence: 0,
				author_kind: "configurator".into(),
				author_id: None,
				body: "Done.".into(),
				tool_calls: json!([]),
				diffs: json!([]),
				action_cards: json!([]),
				ended_at: Some(now),
				engine: None,
				reserved_nanocredits: Some(7),
				settled_nanocredits: Some(3),
				input_tokens: Some(1),
				output_tokens: Some(1),
				created_at: now,
			}
			.add(tx)
			.await
		})
		.await
		.unwrap();
}
