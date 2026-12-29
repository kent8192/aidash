//! Run the HTTP server alone. Every sample is taken after a committed change
//! to PostgreSQL, without a scheduler or Worker publishing a metric.
use crate::{Store, database::test_root, http, testing::workspace};
use aidash_application::{OutsideTx, ports::WorkspaceRepository};
use aidash_domain::{
	WorkspaceId,
	duties::{Definition, Schedule, Trigger},
	identity::Principal,
	ids::IdentityId,
	task::{AgentRef, GoalText, Leave, NewTask, TaskLimits, specialist::NewSpecialist},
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
	let (task, run) = store
		.transact(outside, ws, |state, now| {
			let agent = state.register_agent(
				person,
				NewSpecialist {
					agent: AgentRef {
						agent_id: "reporter".into(),
						agent_version: "1".into(),
					},
					name: "Reporter".into(),
					instructions: "Summarize the report.".into(),
					uses: Default::default(),
				},
				now,
			)?;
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
			state.leave(first, Leave::ForHuman, now)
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
