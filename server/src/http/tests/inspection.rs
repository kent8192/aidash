//! What each Run did, who may read it, and what a person can do about one Run (ADR 0293).
use super::*;
use crate::models::RunActivityContents;
use aidash_application::coordination::{ToolStep, WorkspaceState};
use aidash_domain::{
	ArtifactVersionRef,
	run_activity::{ActivityUsage, NewActivity, NewContent, RunActivityKind, SharedSource},
	run_alert::{CallNews, CallOutcome},
};
use aidash_runtime::maintenance::Maintenance;
use chrono::Duration;
use rstest::rstest;
use secrecy::ExposeSecret;
use serde_json::Map;

/// A Task with Runs at work, the person who asked for it, a member of the same Tenant and somebody
/// from elsewhere.
struct Scene {
	store: Store,
	owner: Browser,
	member: Browser,
	stranger: Browser,
	/// The path of the Workspace.
	ws: String,
	/// The path of the Task.
	task: String,
	runs: Vec<RunAuthority>,
}

impl Scene {
	async fn start(outside: &mut OutsideTx, store: &mut Store, people: &People, runs: u16) -> Self {
		let names = ["owner", "member", "stranger"];
		let [owner, member, stranger] = Browser::some(store, people, outside, names).await;
		let (tenant, ws) = owner.tenant(outside).await;
		let invite =
			json!({"role": "member", "workspace_ids": [], "history_disclosure_accepted": true});
		let invitation = owner
			.post(outside, &format!("{tenant}/invitations"), invite)
			.await;
		let accept = format!(
			"/api/invitations/{}/accept",
			invitation["token"].as_str().unwrap()
		);
		let yes = json!({"history_disclosure_accepted": true});
		member.post(outside, &accept, yes).await;

		let id = workspace_of(&ws);
		hire(store, outside, id, "reader", "Read.").await;
		let new = json!({
			"request": "Read the book", "initial_participants": runs, "max_concurrency": 8,
		});
		let task = task_of(&owner.post(outside, &format!("{ws}/tasks"), new).await);
		let runs = store
			.transact(outside, id, move |state, now| {
				let ids: Vec<_> = state.task(task)?.runs.keys().copied().collect();
				let lease = Duration::minutes(5);
				ids.into_iter()
					.map(|run| state.acquire(task, run, "worker", lease, now))
					.collect()
			})
			.await
			.unwrap();
		Self {
			store: store.clone(),
			owner,
			member,
			stranger,
			task: format!("{ws}/tasks/{task}"),
			ws,
			runs,
		}
	}

	fn id(&self) -> WorkspaceId {
		workspace_of(&self.ws)
	}

	fn task_id(&self) -> TaskId {
		self.runs[0].task_id
	}

	async fn change<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		change: impl FnOnce(
			&mut WorkspaceState,
			chrono::DateTime<chrono::Utc>,
		) -> aidash_application::Result<T>
		+ Send,
	) -> T {
		self.store
			.transact(outside, self.id(), change)
			.await
			.unwrap()
	}

	/// The first Run called a tool.
	async fn does(&self, outside: &mut OutsideTx, step: ToolStep) {
		let auth = self.runs[0];
		self.change(outside, move |state, now| {
			let mut step = step;
			step.activity.started_at = now;
			step.activity.finished_at = Some(now);
			state.record_tool_step(auth.task_id, auth.run_id, step)
		})
		.await;
	}

	/// The latest step of the Task and what a person reads who opens it.
	async fn latest(&self, outside: &mut OutsideTx) -> (String, Value) {
		let story = self
			.owner
			.get(outside, &format!("{}/timeline", self.task))
			.await;
		let step = story["activities"]
			.as_array()
			.unwrap()
			.iter()
			.max_by_key(|step| step["sequence"].as_u64())
			.unwrap();
		let path = format!("{}/activities/{}", self.task, step["id"].as_str().unwrap());
		let detail = self.owner.get(outside, &path).await;
		assert_eq!(detail["activity_id"], step["id"]);
		(path, detail)
	}

	/// How many steps have their texts in storage.
	async fn kept(&self, outside: &mut OutsideTx) -> usize {
		let ws = self.id();
		let rows = self
			.store
			.workspace_tx(outside, ws, async |tx| {
				RunActivityContents::rows(tx, ws.get()).await
			})
			.await
			.unwrap();
		rows.iter()
			.filter(|row| row.input_text.is_some() || row.output_text.is_some())
			.count()
	}

	/// The status that the Run gets with its own credential.
	async fn refuses_the_run(
		&self,
		outside: &mut OutsideTx,
		method: &str,
		path: &str,
		body: Value,
	) -> bool {
		let token = crate::egress::issue(&self.store, self.runs[0]).unwrap();
		let mut request = self.owner.request(method, path, body);
		request.headers = HeaderMap::new();
		let value = format!("Bearer {}", token.expose_secret());
		request
			.headers
			.insert("authorization", value.parse().unwrap());
		let answer = Box::pin(dispatch(&self.store, outside, &request)).await;
		answer.is_err_and(|error| matches!(error.http_response().status.as_u16(), 401 | 403))
	}
}

fn call(tool: &str, input: &str, output: &str, status: &str) -> ToolStep {
	let now = chrono::Utc::now();
	let outcome = CallOutcome::new(tool, &json!(input), &json!(output), status == "failed");
	ToolStep {
		activity: NewActivity {
			kind: RunActivityKind::ToolCall,
			label: tool.into(),
			status: Some(status.into()),
			started_at: now,
			finished_at: Some(now),
			usage: ActivityUsage::default(),
			payload: Map::from_iter([("tool_name".into(), json!(tool))]),
		},
		content: NewContent {
			input: Some(input.into()),
			output: Some(output.into()),
			..NewContent::default()
		},
		news: Some(CallNews::Answered(outcome)),
		is_shown: true,
	}
}

fn from_source(source: SharedSource) -> ToolStep {
	let mut step = call("shell", "cat it", "What it says.", "done");
	step.content.sources.insert(source);
	step
}

fn gone(detail: &Value, state: &str) {
	assert_eq!(detail["state"], state, "{detail}");
	for text in ["input_text", "diff_text", "output_text"] {
		assert_eq!(detail[text], Value::Null, "{text}");
	}
	for flag in ["input_truncated", "diff_truncated", "output_truncated"] {
		assert_eq!(detail[flag], false, "{flag}");
	}
}

#[tokio::test]
async fn people_read_what_went_into_a_step_and_came_out_without_its_secrets() {
	let (_db, mut store, _, _) = workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let scene = Scene::start(outside, &mut store, &people, 1).await;
		let long = format!("API_KEY=hunter2\n{}\nthe end", "あ".repeat(40_000));
		scene
			.does(outside, call("shell", "printenv", &long, "failed"))
			.await;
		let (path, detail) = scene.latest(outside).await;
		assert_eq!(detail["state"], "available");
		assert_eq!(detail["input_text"], "printenv");
		assert_eq!(detail["input_truncated"], false);
		let output = detail["output_text"].as_str().unwrap();
		assert_eq!(detail["output_truncated"], true);
		assert!(output.len() <= 65_536 && output.contains("… [truncated "));
		assert!(output.starts_with("API_KEY=[REDACTED]") && output.ends_with("the end"));
		assert_eq!(scene.member.get(outside, &path).await, detail);

		// What a call reads is known from its first record alone, and its output can come much later.
		let of_call = |mut step: ToolStep| {
			step.content.tool_call_id = Some("t1".into());
			step
		};
		let mut asks = of_call(call("Bash", "cat /run/secrets/key", "", "in_progress"));
		asks.content.output = None;
		scene.does(outside, asks).await;
		let (reads, _) = scene.latest(outside).await;
		let mut answers = of_call(call("Bash", "", "hunter2", "done"));
		answers.activity.kind = RunActivityKind::ToolUpdate;
		answers.content.input = None;
		answers.content.is_update = true;
		scene.does(outside, answers).await;
		let detail = scene.owner.get(outside, &reads).await;
		assert_eq!(detail["input_text"], "cat [REDACTED]");
		assert_eq!(detail["output_text"], "[REDACTED]");

		let refused = scene
			.stranger
			.refused(outside, "GET", &path, Value::Null)
			.await;
		assert!(matches!(refused, 403 | 404), "{refused}");
		let unknown = format!("{}/activities/{}", scene.task, Uuid::now_v7());
		let refused = scene
			.owner
			.refused(outside, "GET", &unknown, Value::Null)
			.await;
		assert_eq!(refused, 404);
		let monitoring = format!("{}/monitoring", scene.ws);
		let timeline = format!("{}/timeline", scene.task);
		for path in [&path, &timeline, &monitoring] {
			assert!(
				scene
					.refuses_the_run(outside, "GET", path, Value::Null)
					.await,
				"{path}"
			);
		}
		let run = scene.runs[0].run_id;
		for action in ["stop", "redo", "alerts/acknowledge"] {
			let path = format!("{}/runs/{run}/{action}", scene.task);
			assert!(
				scene
					.refuses_the_run(outside, "POST", &path, json!({}))
					.await,
				"{path}"
			);
		}
		// Neither does a Script that a person or a Run started.
		let script = Actor {
			person: scene.owner.person,
			subject: String::new(),
			email: None,
			run: None,
			script: Some(Uuid::new_v4()),
		};
		for path in [&path, &timeline, &monitoring] {
			let request = scene.owner.request("GET", path, Value::Null);
			let parts = parts(&request.path).unwrap();
			let tail: Vec<_> = parts[3..].iter().map(String::as_str).collect();
			let answer = tasks::handle(&store, outside, &script, scene.id(), &tail, &request).await;
			assert!(matches!(answer, Err(Error::Unauthorized)), "{path}");
		}
	})
	.await;
}

#[tokio::test]
async fn nothing_can_be_read_of_a_step_once_its_source_is_taken_back() {
	let (_db, mut store, _, _) = workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let scene = Scene::start(outside, &mut store, &people, 1).await;
		let metadata = json!({
			"invocation_id": Uuid::new_v4(), "name": "notes.md", "media_type": "text/markdown",
		});
		let body = b"What it says.".to_vec();
		let artifact = tasks::publish(&store, outside, scene.runs[0], metadata, body)
			.await
			.unwrap();
		let version: ArtifactVersionRef = artifact.reference();
		scene
			.does(outside, from_source(SharedSource::Artifact(version)))
			.await;
		let (path, detail) = scene.latest(outside).await;
		assert_eq!(detail["state"], "available");
		let (task, person) = (scene.task_id(), scene.owner.person);
		scene
			.change(outside, move |state, now| {
				state.withdraw_artifact(task, person, version, now)
			})
			.await;
		gone(&scene.owner.get(outside, &path).await, "withdrawn");
		// Whatever is read of it later is not kept in the first place.
		scene
			.does(outside, from_source(SharedSource::Artifact(version)))
			.await;
		gone(&scene.latest(outside).await.1, "withdrawn");
		assert_eq!(scene.kept(outside).await, 0);

		let upload_id = upload(&scene.owner, outside, &scene.ws, "Chapter one.").await;
		let new = json!({"upload_id": upload_id, "path": "book/one.txt"});
		let files = format!("{}/files", scene.ws);
		let file = scene.owner.post(outside, &files, new).await;
		let file_id = file["id"].as_str().unwrap();
		// A copy without its directory in the name can be of either kind.
		let source = SharedSource::File(file_id.parse().unwrap());
		let mut step = from_source(source);
		let artifact_id = file_id.parse::<Uuid>().unwrap().into();
		step.content
			.sources
			.insert(SharedSource::Artifact(ArtifactVersionRef {
				artifact_id,
				version: 1,
			}));
		scene.does(outside, step).await;
		let (named, detail) = scene.latest(outside).await;
		assert_eq!(detail["output_text"], "What it says.");
		// The next command does not name the copy that it prints.
		let mut import = call("file_import", "{}", "{}", "done");
		import
			.activity
			.payload
			.insert("file_id".into(), json!(file_id));
		import.content.sources.insert(source);
		scene.does(outside, import).await;
		scene
			.does(outside, call("shell", "cat *", "Chapter one.", "done"))
			.await;
		let (printed, detail) = scene.latest(outside).await;
		assert_eq!(detail["output_text"], "Chapter one.");
		// The texts of a Task outlive it, and still go with the File.
		scene
			.change(outside, move |state, now| {
				state.stop_task(task, person, now)
			})
			.await;
		scene
			.owner
			.delete(outside, &format!("{files}/{file_id}"))
			.await;
		for path in [named, printed] {
			gone(&scene.owner.get(outside, &path).await, "withdrawn");
		}
		assert_eq!(scene.kept(outside).await, 0);
	})
	.await;
}

#[rstest]
#[case::an_hour_before(-1, false)]
#[case::an_hour_after(1, true)]
#[tokio::test]
async fn the_texts_of_a_step_go_thirty_days_after_its_task_and_the_step_stays(
	#[case] hours: i64,
	#[case] is_over: bool,
) {
	let (_db, mut store, _, _) = workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let scene = Scene::start(outside, &mut store, &people, 1).await;
		scene.does(outside, call("shell", "ls", "a", "done")).await;
		let (task, person) = (scene.task_id(), scene.owner.person);
		scene
			.change(outside, move |state, now| {
				let ended = now - Duration::days(30) - Duration::hours(hours);
				state.stop_task(task, person, ended)
			})
			.await;
		let ws = scene.id();
		let holds = async |outside: &mut OutsideTx, kept: usize| {
			// It is over at that moment, whenever a Worker comes by.
			let (_, detail) = scene.latest(outside).await;
			if is_over {
				gone(&detail, "expired");
			} else {
				assert_eq!(detail["output_text"], "a");
			}
			assert_eq!(scene.kept(outside).await, kept);
		};
		holds(outside, 1).await;
		let found = store.with_expired_texts(outside).await.unwrap();
		assert_eq!(found.contains(&ws), is_over);
		store.maintain(outside, ws).await.unwrap();
		holds(outside, usize::from(!is_over)).await;
		assert!(!store.due(outside).await.unwrap().contains(&ws));
	})
	.await;
}

#[tokio::test]
async fn a_person_stops_redoes_and_acknowledges_one_run() {
	let (_db, mut store, _, _) = workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let scene = Scene::start(outside, &mut store, &people, 3).await;
		let at_run = |run: &str, action: &str| format!("{}/runs/{run}/{action}", scene.task);
		let first = scene.runs[0].run_id.to_string();
		let second = scene.runs[1].run_id.to_string();
		for _ in 0..3 {
			scene
				.does(outside, call("shell", "cat a", "gone", "failed"))
				.await;
		}
		let alerts = async |browser: &Browser, outside: &mut OutsideTx| {
			let inbox = browser.get(outside, "/api/inbox").await;
			let mut kinds: Vec<_> = inbox["items"]
				.as_array()
				.unwrap()
				.iter()
				.map(|item| {
					assert_eq!(item["kind"], "run_alert");
					assert_eq!(item["run_id"], first);
					item["alert_kind"].as_str().unwrap().to_owned()
				})
				.collect();
			kinds.sort();
			kinds
		};
		assert_eq!(
			alerts(&scene.owner, outside).await,
			["consecutive_tool_failures", "repeated_call"]
		);
		assert!(alerts(&scene.member, outside).await.is_empty());

		let ack = at_run(&first, "alerts/acknowledge");
		let kind = json!({"kind": "repeated_call"});
		for (action, body) in [
			("alerts/acknowledge", kind.clone()),
			("stop", json!({})),
			("redo", json!({})),
		] {
			let path = at_run(&first, action);
			let refused = scene.member.refused(outside, "POST", &path, body).await;
			assert_eq!(refused, 403, "{action}");
		}
		let seen = scene.owner.post(outside, &ack, kind).await;
		assert_eq!(
			(&seen["run_id"], &seen["kind"]),
			(&json!(first), &json!("repeated_call"))
		);
		assert_eq!(
			alerts(&scene.owner, outside).await,
			["consecutive_tool_failures"]
		);
		for body in [
			json!({"kind": "bad_mood"}),
			json!({}),
			json!({"kind": "run_stalled", "x": 1}),
		] {
			let refused = scene.owner.refused(outside, "POST", &ack, body).await;
			assert_eq!(refused, 422);
		}

		let phase = |detail: &Value, id: &str| {
			let runs = detail["runs"].as_array().unwrap();
			let run = runs.iter().find(|run| run["id"] == id).unwrap();
			assert!(run["phase_changed_at"].is_string());
			(run["phase"].clone(), run["wait_detail"].clone())
		};
		let stopped = scene
			.owner
			.post(outside, &at_run(&first, "stop"), json!({}))
			.await;
		assert_eq!(phase(&stopped, &first), (json!("stopped"), Value::Null));
		assert_eq!(phase(&stopped, &second).0, "running");
		assert!(alerts(&scene.owner, outside).await.is_empty());

		let redone = scene
			.owner
			.post(outside, &at_run(&second, "redo"), json!({}))
			.await;
		assert_eq!(redone["stopped_run_id"], second);
		let new = redone["new_run_id"].as_str().unwrap();
		assert_eq!(phase(&redone["task"], &second).0, "stopped");
		assert_eq!(
			phase(&redone["task"], new),
			(json!("ready"), json!("worker_slot"))
		);
		let again = at_run(&second, "redo");
		let refused = scene
			.owner
			.refused(outside, "POST", &again, json!({}))
			.await;
		assert_eq!(refused, 409, "a second click starts nothing");
		let unknown = at_run(&Uuid::new_v4().to_string(), "stop");
		let refused = scene
			.owner
			.refused(outside, "POST", &unknown, json!({}))
			.await;
		assert_eq!(refused, 404);

		let tenant = crate::testing::tenant_of(&store, outside, scene.id()).await;
		work(&store, outside, tenant, scene.runs[2]).await;
		let detail = scene.owner.get(outside, &scene.task).await;
		let judge = detail["runs"]
			.as_array()
			.unwrap()
			.iter()
			.find(|run| run["role_kind"] == "goal_judge")
			.unwrap();
		let judge = at_run(judge["id"].as_str().unwrap(), "redo");
		let refused = scene
			.owner
			.refused(outside, "POST", &judge, json!({}))
			.await;
		assert_eq!(refused, 422, "only a participant starts over");

		scene
			.owner
			.post(outside, &format!("{}/stop", scene.task), json!({}))
			.await;
		let late = at_run(new, "stop");
		let refused = scene.owner.refused(outside, "POST", &late, json!({})).await;
		assert!(matches!(refused, 409 | 422), "the Task is over: {refused}");
	})
	.await;
}

#[tokio::test]
async fn the_monitoring_screen_shows_how_the_runs_of_a_workspace_are_doing() {
	let (_db, mut store, _, _) = workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let scene = Scene::start(outside, &mut store, &people, 2).await;
		let (_, quiet) = scene.stranger.tenant(outside).await;
		let empty = scene
			.stranger
			.get(outside, &format!("{quiet}/monitoring"))
			.await;
		assert_eq!(empty["transitions_recorded_from"], Value::Null);
		assert_eq!(empty["alerts"], json!([]));
		assert_eq!(empty["tool_failures"], json!([]));

		let run = scene.runs[0].run_id.to_string();
		scene.does(outside, call("shell", "ls", "a", "done")).await;
		for _ in 0..3 {
			scene
				.does(outside, call("shell", "cat a", "gone", "failed"))
				.await;
		}
		let auth = scene.runs[0];
		let stalled_run = scene.runs[1];
		let conn = Uuid::new_v4().into();
		crate::testing::connect(
			&store,
			outside,
			scene.id(),
			conn,
			"openrouter.ai",
			aidash_application::registry::INFERENCE,
		)
		.await;
		scene
			.change(outside, move |state, now| {
				let included = Uuid::new_v4().into();
				let new = NewReservation {
					tenant_id: state.tenant.id,
					attempt_id: included,
					authority: auth,
					purpose: Purpose::Participant,
					request_digest: "e".repeat(64),
					payment: aidash_domain::budgets::Payment::Included,
				};
				let route = aidash_application::coordination::InferenceRoute {
					model: "local".into(),
					connection_id: None,
				};
				state.reserve_inference(new, route, now - Duration::milliseconds(1500))?;
				state.record_usage(
					included,
					ReportedUsage {
						input_tokens: Some(200),
						output_tokens: Some(10),
						cost: None,
						..Default::default()
					},
					now,
				)?;
				let month = aidash_domain::budgets::BudgetMonth::of(now);
				let paid_route = aidash_application::coordination::InferenceRoute {
					model: "paid".into(),
					connection_id: Some(conn),
				};
				for (actual, row_state, input, output) in [
					(
						Some(70_000),
						aidash_domain::budgets::ReservationState::Completed,
						Some(300),
						Some(20),
					),
					(
						None,
						aidash_domain::budgets::ReservationState::Unknown,
						None,
						None,
					),
				] {
					let id: aidash_domain::ids::AttemptId = Uuid::new_v4().into();
					state.reservations.insert(
						id,
						aidash_domain::budgets::Reservation {
							attempt_id: id,
							tenant_id: state.tenant.id,
							workspace_id: auth.workspace_id,
							task_id: auth.task_id,
							run_id: auth.run_id,
							execution_generation: auth.generation,
							purpose: Purpose::Participant,
							month,
							request_digest: if actual.is_some() {
								"c".repeat(64)
							} else {
								"d".repeat(64)
							},
							payment: aidash_domain::budgets::Payment::Metered,
							state: row_state,
							actual_nanocredits: actual,
							created_at: now - Duration::seconds(2),
							settled_at: actual.map(|_| now),
						},
					);
					state.inference_usage.insert(
						id,
						aidash_application::coordination::InferenceUsage {
							route: paid_route.clone(),
							input_tokens: input,
							output_tokens: output,
							cache_read_tokens: None,
						},
					);
				}
				// Even with zero Workers running `detect_stall`, an overdue Running Run shows as
				// stalled in both Panel 1 (`alerts`) and Panel 2 (`state_series`).
				state
					.task_mut(stalled_run.task_id)?
					.runs
					.get_mut(&stalled_run.run_id)
					.unwrap()
					.last_progress_at = now - Duration::minutes(20);
				Ok(true)
			})
			.await;

		let path = format!("{}/monitoring", scene.ws);
		let seen = scene.owner.get(outside, &path).await;
		assert_eq!(
			(&seen["window_minutes"], &seen["bucket_minutes"]),
			(&json!(360), &json!(10))
		);
		assert!(seen["transitions_recorded_from"].is_string());
		let last = |series: &str| {
			let series = seen[series].as_array().unwrap();
			assert_eq!(series.len(), 36);
			// The clock may have come to a new part in between.
			series[34..].to_vec()
		};
		let sum = |parts: &[Value], name: &str| -> i64 {
			parts.iter().map(|part| part[name].as_i64().unwrap()).sum()
		};
		let led_to = |parts: &[Value], name: &str| {
			parts
				.iter()
				.rev()
				.find_map(|part| part[name]["run_id"].as_str().map(str::to_owned))
		};
		assert!(sum(&last("state_series"), "running") >= 1);
		assert!(sum(&last("state_series"), "stalled") >= 1);
		assert!(led_to(&last("state_series"), "focus_run").is_some());
		let replies = last("reply_latency_series");
		assert_eq!(sum(&replies, "sample_count"), 2);
		let slow = replies
			.iter()
			.find(|part| part["sample_count"] == 2)
			.unwrap();
		assert_eq!(
			(&slow["p50_ms"], &slow["p95_ms"]),
			(&json!(1500), &json!(2000))
		);
		assert_eq!(led_to(&replies, "slowest_run").as_deref(), Some(&*run));
		let usage = last("usage_series");
		assert_eq!(sum(&usage, "input_tokens"), 500);
		assert_eq!(sum(&usage, "output_tokens"), 30);
		assert_eq!(sum(&usage, "spent_nanocredits"), 70_000);
		assert_eq!(sum(&usage, "unknown_cost_calls"), 1);
		assert_eq!(sum(&usage, "included_calls"), 1);
		assert_eq!(led_to(&usage, "top_run").as_deref(), Some(&*run));
		let shell = &seen["tool_failures"][0];
		assert_eq!(shell["tool_name"], "shell");
		assert_eq!(
			(
				&shell["failed_calls"],
				&shell["total_calls"],
				&shell["failure_rate"]
			),
			(&json!(3), &json!(4), &json!(0.75))
		);
		assert_eq!(shell["latest_failed_run"]["run_id"], run);
		assert_eq!(shell["latest_failed_run"]["task_title"], "Read the book");
		assert_eq!(seen["alerts"].as_array().unwrap().len(), 3);
		assert_eq!(seen["alerts"][0]["may_act"], true);

		// Everybody in the Workspace sees it, and only some can act.
		let shown = scene.member.get(outside, &path).await;
		assert_eq!(shown["alerts"][0]["id"], seen["alerts"][0]["id"]);
		assert_eq!(shown["alerts"][0]["may_act"], false);
		let refused = scene
			.stranger
			.refused(outside, "GET", &path, Value::Null)
			.await;
		assert!(matches!(refused, 403 | 404), "{refused}");
		for (asked, minutes, buckets) in [("1", 15, 15), ("60", 60, 30), ("999999", 10_080, 42)] {
			let path = format!("{path}?window_minutes={asked}");
			let seen = scene.owner.get(outside, &path).await;
			assert_eq!(seen["window_minutes"], minutes);
			assert_eq!(seen["usage_series"].as_array().unwrap().len(), buckets);
		}
		let path = format!("{path}?window_minutes=soon");
		let refused = scene
			.owner
			.refused(outside, "GET", &path, Value::Null)
			.await;
		assert_eq!(refused, 422);
	})
	.await;
}
