//! Commands, Python and the stdio servers of Plugins in the Pod of a Run. A fake Runner has the
//! Pod.
use super::*;
use crate::{
	database::test_root,
	registry::{
		Runner,
		tests::{participant, publish, skill_package},
	},
	testing::{in_tenant, workspace},
	worker::{host, tools},
};
use aidash_application::plugins::{disable, pin, save_and_enable};
use aidash_domain::{
	CompletionCandidate, PluginSource, TenantPlugin,
	agent_plugin::{MCP_SCHEMA, PluginName, ServerName},
	agent_result::{AgentResult, AgentStatus},
	candidate::Submission,
	ids::{AttemptId, GoalRevision, IdentityId},
	provider::ToolCall,
	task::specialist::WorkingSet,
	tenant::TenantAccess,
};
use aidash_harness::{
	Binding, Invocation, Runtime as _, ToolOutcome, recovery::ScratchStorage as _,
};
use aidash_integrations::runner::{RunnerHttp, fixture::Fixture};
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use std::path::PathBuf;

type Files = BTreeMap<String, Vec<u8>>;

/// Names the folder of the Deployment that a process belongs to.
const FOLDER: &str = "AIDASH_TEST_RUNNER_DEPLOYMENT";

/// The folder of a Deployment that only the process of `test` belongs to. Which Runner there is
/// comes from the environment, and all tests of this binary share theirs. So `test` runs again in
/// a process of its own, and `None` tells the first one that it passed there.
async fn own_process(test: &str) -> Option<PathBuf> {
	if let Some(folder) = std::env::var_os(FOLDER) {
		return Some(folder.into());
	}
	let folder = tempfile::tempdir().unwrap();
	let profile = folder.path().join("profile.json");
	fs::write(&profile, json!({"admission": true}).to_string()).unwrap();
	let (_, module) = module_path!().split_once("::").unwrap();
	let name = format!("{module}::{test}");
	let ran = tokio::process::Command::new(std::env::current_exe().unwrap())
		.args(["--exact", &name])
		.env(FOLDER, folder.path())
		.env("AIDASH_CAPABILITY_PROFILE", &profile)
		.env("AIDASH_WORKLOAD_DIR", folder.path())
		.env("AIDASH_RUNNER_CONNECT_HOST", "127.0.0.1")
		.output()
		.await
		.unwrap();
	let log = String::from_utf8_lossy(&ran.stdout);
	assert!(ran.status.success() && log.contains("1 passed"), "{log}");
	None
}

/// A Runner that takes every request about a Pod to `answer`, by its route such as `files/read`.
async fn behind(
	answer: impl Fn(&str, &Value) -> MockResponse + Send + Sync + 'static,
) -> (Fixture, MockServiceWorker) {
	let upstream = MockServiceWorker::new();
	let route = regex::Regex::new("/v3/tasks/").unwrap();
	upstream.handle(rest::put(route.clone()).respond_with(|_| {
		MockResponse::json(json!({
			"code": "route_not_found",
			"message": "not implemented in mock"
		}))
		.with_status(404)
	}));
	upstream.handle(rest::post(route).respond_with(move |request| {
		let action = request
			.url
			.split_once("/v3/tasks/")
			.and_then(|(_, rest)| rest.split_once('/'))
			.map(|(_, action)| action.split('?').next().unwrap_or(action))
			.unwrap_or_default();
		let ask: Value = request.body_json().unwrap();
		answer(action, &ask)
	}));
	upstream.start().await;
	(Fixture::new(&upstream.url()).await, upstream)
}

fn runner_at(front: &Fixture) -> Runner {
	Runner::at(RunnerHttp {
		endpoint: front.endpoint.clone(),
		tls: front.tls(),
	})
}

/// What `pod` answers about its files, whichever generation asks.
fn on_files(pod: &Pod, route: &str, ask: &Value) -> Value {
	assert!(route.starts_with("files/"), "unexpected {route}");
	pod.answer(route, 0, ask).unwrap()
}

fn receipt() -> Value {
	json!({
		"protocol": "aidash-runner/3",
		"pod": "pod",
		"claim": "scratch",
		"pod_uid": "uid-1",
		"node": "node-1",
		"reused": false,
	})
}

/// What a command does to the files, and what the Runner tells about its end.
type Plan = (fn(&mut Files), Value);

/// The Pod of a Run in a Deployment with a Runner.
#[derive(Default)]
struct Sandbox {
	files: Pod,
	next: Mutex<Option<Plan>>,
	/// The commands that the Runner was asked to start.
	started: Mutex<Vec<Value>>,
	ended: Mutex<BTreeMap<String, Value>>,
	/// What the stdio server of a Plugin was sent.
	heard: Mutex<Vec<Value>>,
}

impl Sandbox {
	/// The process of the test gets this Runner, which the profile in `folder` names from now on.
	async fn deploy(folder: &Path) -> (Arc<Self>, Fixture, MockServiceWorker) {
		let sandbox = Arc::new(Self::default());
		let pod = sandbox.clone();
		let (front, upstream) = behind(move |route, ask| pod.answer(route, ask)).await;
		for name in ["ca.pem", "tls.crt", "tls.key"] {
			fs::copy(front.tls().directory.join(name), folder.join(name)).unwrap();
		}
		let profile = json!({
			"admission": true,
			"runner": {"endpoint": front.endpoint, "image": "runner"},
			"egress": {"endpoint": "https://gateway.test"},
		});
		fs::write(folder.join("profile.json"), profile.to_string()).unwrap();
		(sandbox, front, upstream)
	}

	fn plan(&self, change: fn(&mut Files), result: Value) {
		*self.next.lock().unwrap() = Some((change, result));
	}

	fn end(&self, operation: &str, mut result: Value) {
		result["operation_id"] = json!(operation);
		self.ended.lock().unwrap().insert(operation.into(), result);
	}

	fn answer(&self, route: &str, ask: &Value) -> MockResponse {
		let operation = ask["operation_id"].as_str().unwrap_or_default();
		MockResponse::json(match route {
			"pods/ensure" => receipt(),
			"commands/submit" => {
				let plan = self.next.lock().unwrap().take();
				let (change, result) = plan.expect("a planned command");
				change(&mut self.files.files.lock().unwrap());
				self.started.lock().unwrap().push(ask.clone());
				self.end(operation, result);
				json!({"operation_id": operation, "status": "running"})
			}
			"commands/result" => match self.ended.lock().unwrap().get(operation) {
				Some(result) => result.clone(),
				None => {
					let refusal = json!({"code": "command_not_found", "message": "unknown"});
					return MockResponse::json(refusal).with_status(409);
				}
			},
			"mcp/stop" => {
				return MockResponse::json(
					json!({"code":"pod_unavailable","message":"lease lost"}),
				)
				.with_status(409);
			}
			"mcp/start" => json!({"operation_id": operation}),
			"mcp/call" => json!({"message": self.serve(&ask["message"])}),
			"packages" | "scratch/fingerprint" | "scratch/archive" => {
				return MockResponse::json(
					json!({"code": "route_not_found", "message": "not implemented in mock"}),
				)
				.with_status(404);
			}
			_ => on_files(&self.files, route, ask),
		})
	}

	/// The stdio server `docs`, which has one tool.
	fn serve(&self, message: &Value) -> Value {
		self.heard.lock().unwrap().push(message.clone());
		let result = match message["method"].as_str().unwrap() {
			"notifications/initialized" => return Value::Null,
			"initialize" => json!({"protocolVersion": "2025-06-18", "capabilities": {}}),
			"tools/list" => {
				json!({"tools": [{"name": "look up", "inputSchema": {"type": "object"}}]})
			}
			"tools/call" => {
				let word = message["params"]["arguments"]["word"].as_str().unwrap();
				if let Ok(code) = word.parse::<i32>() {
					return json!({"jsonrpc":"2.0","id":message["id"],"error":{"code":code,"message":"tool failed"}});
				}
				json!({"isError":word=="missing","content": [{"type": "text", "text": format!("about {word}")}]})
			}
			other => panic!("unexpected {other}"),
		};
		json!({"jsonrpc": "2.0", "id": message["id"], "result": result})
	}

	/// The only command since the last look.
	fn command(&self) -> Value {
		let started = std::mem::take(&mut *self.started.lock().unwrap());
		assert_eq!(started.len(), 1, "{started:?}");
		started.into_iter().next().unwrap()
	}
}

struct Caller<'a> {
	store: &'a Store,
	auth: RunAuthority,
	judged: Option<CompletionCandidate>,
}

impl Caller<'_> {
	/// A call as a Worker makes it, or as another one repeats it after the first was lost.
	async fn call(
		&self,
		outside: &mut OutsideTx,
		id: Uuid,
		name: &str,
		arguments: Value,
		is_repeated: bool,
	) -> Result<AgentResult> {
		let invocation = Invocation {
			id,
			authority: self.auth,
			call: ToolCall {
				id: "call".into(),
				name: name.into(),
				arguments,
			},
			investigating: self.judged.clone(),
			started_in: Some(self.auth.generation),
		};
		match tools::execute(self.store, outside, invocation, is_repeated).await? {
			ToolOutcome::Returned(result) => Ok(result),
			_ => panic!("{name} does not wait"),
		}
	}
}

fn data(result: Result<AgentResult>) -> Value {
	match result.unwrap() {
		AgentResult::Done { data } => data,
		other => panic!("{other:?}"),
	}
}

async fn private_files(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
) -> Vec<(String, String)> {
	host_of(store, auth)
		.files(outside)
		.await
		.unwrap()
		.into_iter()
		.map(|(path, bytes, _)| (path, String::from_utf8(bytes).unwrap()))
		.collect()
}

fn texts<const N: usize>(files: [(&str, &str); N]) -> Vec<(String, String)> {
	files
		.map(|(path, text)| (path.to_owned(), text.to_owned()))
		.to_vec()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_gets_the_private_files_and_brings_back_what_it_changed() {
	let test = "a_command_gets_the_private_files_and_brings_back_what_it_changed";
	let Some(folder) = own_process(test).await else {
		return;
	};
	let (_db, store, ws, person) = workspace().await;
	let auth = test_root(async |outside| run_at_work(&store, outside, ws, person).await).await;
	let run = Caller {
		store: &store,
		auth,
		judged: None,
	};
	test_root(async |outside| {
		let answer = run
			.call(
				outside,
				Uuid::new_v4(),
				"shell",
				json!({"command": "true"}),
				false,
			)
			.await;
		assert!(matches!(answer, Err(Error::Unavailable(_))), "{answer:?}");
	})
	.await;

	let (pod, _front, _upstream) = Sandbox::deploy(&folder).await;
	test_root(async |outside| {
		for (path, text) in [("in.txt", "in"), ("old.txt", "old")] {
			scratch::save(&store, outside, auth, path, text.into())
				.await
				.unwrap();
		}
		pod.plan(
			|files| {
				files.remove("old.txt").expect("the command finds the file");
				files.insert("out.txt".into(), b"made".to_vec());
			},
			json!({
				"status": "completed", "exit_code": 0, "truncated": true,
				"stdout": STANDARD.encode("done\n"), "stderr": STANDARD.encode("careful"),
			}),
		);
		let id = Uuid::new_v4();
		let make = json!({"command": "make", "cwd": "work", "timeout_seconds": 9000});
		let told = data(run.call(outside, id, "shell", make, false).await);
		assert_eq!(
			told,
			json!({
				"status": "completed", "exit_code": 0, "stdout": "done\n", "stderr": "careful",
				"truncated": true, "error_code": null, "message": null,
			})
		);
		let left = texts([("in.txt", "in"), ("out.txt", "made")]);
		assert_eq!(private_files(&store, outside, auth).await, left);
		let asked = pod.command();
		assert_eq!(asked["operation_id"], json!(id));
		assert_eq!(asked["run_id"], json!(auth.run_id));
		assert_eq!(
			(&asked["code"], &asked["cwd"]),
			(&json!("make"), &json!("work"))
		);
		assert_eq!(asked["timeout_seconds"], 300, "no command runs for longer");
		let credential = asked["proxy_credential"].as_str().unwrap();
		assert!(credential.starts_with("aidash-run-v1.egress."));

		// The memory limit ends the Pod together with its files. The Run keeps what it had.
		pod.plan(
			|files| files.clear(),
			json!({
				"status": "failed", "error_code": "memory_limit_exceeded",
				"message": "The Pod ran out of memory",
			}),
		);
		let source = "print(\"it's\", 'é')";
		let python = json!({"code": source});
		let told = data(
			run.call(outside, Uuid::new_v4(), "code_interpreter", python, false)
				.await,
		);
		assert_eq!(told["error_code"], "memory_limit_exceeded");
		assert_eq!(told["message"], "The Pod ran out of memory");
		assert_eq!(told["stdout"], "");
		assert_eq!(private_files(&store, outside, auth).await, left);
		let asked = pod.command();
		let command = asked["code"].as_str().unwrap();
		assert!(command.starts_with("python3 -c "), "{command}");
		assert!(command.contains(&STANDARD.encode(source)), "{command}");
		assert_eq!(asked["timeout_seconds"], 120);
	})
	.await;
}

/// The author of `auth` submits an answer, and a judge takes it up.
async fn judge_of(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
) -> (RunAuthority, CompletionCandidate) {
	let (judge, judged) = store
		.transact(outside, auth.workspace_id, move |state, now| {
			let new = Submission {
				id: Uuid::new_v4().into(),
				goal_revision: GoalRevision::FIRST,
				answer_text: "The files are tidy".into(),
				artifact_versions: vec![],
				replaces: None,
			};
			state.submit(auth, new, now)?;
			let task = state.task(auth.task_id)?;
			let judged = task.candidates[0].clone();
			let run = task.judgments[0].judge_run_id;
			let lease = chrono::Duration::minutes(5);
			let judge = state.acquire(auth.task_id, run, "judge", lease, now)?;
			Ok((judge, judged))
		})
		.await
		.unwrap();
	store.mount(outside, judge, None).await.unwrap();
	(judge, judged)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_that_takes_over_finds_the_command_or_starts_it_once() {
	let test = "a_worker_that_takes_over_finds_the_command_or_starts_it_once";
	let Some(folder) = own_process(test).await else {
		return;
	};
	let (_db, store, ws, person) = workspace().await;
	let auth = test_root(async |outside| run_at_work(&store, outside, ws, person).await).await;
	let (pod, _front, _upstream) = Sandbox::deploy(&folder).await;
	test_root(async |outside| {
		let run = Caller {
			store: &store,
			auth,
			judged: None,
		};
		for (path, text) in [("gone.txt", "gone"), ("kept.txt", "kept")] {
			scratch::save(&store, outside, auth, path, text.into())
				.await
				.unwrap();
		}
		let make = json!({"command": "make"});

		// The command ended while nobody watched. It had removed one file and made another.
		let id = Uuid::new_v4();
		host_of(&store, auth)
			.sending(outside, id, NonZeroU64::MIN)
			.await
			.unwrap();
		*pod.files.files.lock().unwrap() = [("kept.txt", "kept"), ("new.txt", "new")]
			.map(|(path, text)| (path.to_owned(), text.as_bytes().to_vec()))
			.into();
		pod.end(
			&id.to_string(),
			json!({"status": "completed", "exit_code": 3}),
		);
		let told = data(run.call(outside, id, "shell", make.clone(), true).await);
		assert_eq!(told["exit_code"], 3);
		assert!(pod.started.lock().unwrap().is_empty());
		assert_eq!(
			private_files(&store, outside, auth).await,
			texts([("kept.txt", "kept"), ("new.txt", "new")])
		);

		// The Runner never got this one.
		let id = Uuid::new_v4();
		host_of(&store, auth)
			.sending(outside, id, NonZeroU64::MIN)
			.await
			.unwrap();
		pod.plan(
			|files| {
				files.insert("late.txt".into(), b"late".to_vec());
			},
			json!({"status": "completed", "exit_code": 0}),
		);
		let told = data(run.call(outside, id, "shell", make.clone(), true).await);
		assert_eq!(told["exit_code"], 0);
		assert_eq!(pod.command()["operation_id"], json!(id));
		assert_eq!(
			private_files(&store, outside, auth).await,
			texts([
				("kept.txt", "kept"),
				("late.txt", "late"),
				("new.txt", "new")
			])
		);

		// A judge tries out what others made, and has no way out of its Pod.
		let (judge, judged) = judge_of(&store, outside, auth).await;
		let examiner = Caller {
			store: &store,
			auth: judge,
			judged: Some(judged),
		};
		pod.files.files.lock().unwrap().clear();
		pod.plan(|_| {}, json!({"status": "completed", "exit_code": 0}));
		data(
			examiner
				.call(outside, Uuid::new_v4(), "shell", make, false)
				.await,
		);
		let asked = pod.command();
		assert_eq!(asked["run_id"], json!(judge.run_id));
		assert!(asked.get("proxy_credential").is_none());
	})
	.await;
}

/// A participant whose Agent uses a Plugin with the stdio server `docs`, that Plugin, and somebody
/// who may turn it off.
async fn reader_of_docs(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	person: IdentityId,
) -> (RunAuthority, TenantPlugin, TenantAccess) {
	let mut package = skill_package();
	let servers = json!({
		"$schema": MCP_SCHEMA,
		"mcpServers": {"docs": {"type": "stdio", "command": "python3", "args": ["server.py"]}},
	});
	for (path, text) in [
		("mcp.json", servers.to_string()),
		("server.py", "serve()\n".into()),
	] {
		package.push(PluginFile {
			path: path.into(),
			bytes: text.into_bytes(),
		});
	}
	let artifact = publish(store, outside, ws, person, &package).await;
	let access = store
		.read_workspace(outside, ws, move |state, _| state.access(person))
		.await
		.unwrap();
	let registrar = in_tenant(store, outside, ws, move |state, _| state.access(person)).await;
	let source = PluginSource::Artifact {
		artifact_id: artifact.id,
		version: artifact.version,
	};
	let plugin = pin(outside, store, registrar, source, Some(access))
		.await
		.unwrap();
	save_and_enable(store, registrar, plugin.id, None)
		.await
		.unwrap();
	let uses = WorkingSet {
		plugins: [plugin.id.to_string()].into(),
		..Default::default()
	};
	let auth = participant(store, outside, ws, person, "reader", uses).await;
	(auth, plugin, registrar)
}

/// What the Agent of `auth` starts its next turn with.
async fn bound(store: &Store, outside: &mut OutsideTx, auth: RunAuthority) -> Binding {
	let run = store
		.read_workspace(outside, auth.workspace_id, move |state, _| {
			Ok(state.task(auth.task_id)?.runs[&auth.run_id].clone())
		})
		.await
		.unwrap();
	host(store)
		.unwrap()
		.bind(outside, &run, AttemptId::from(Uuid::new_v4()))
		.await
		.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_server_works_in_the_pod_until_the_plugin_is_turned_off() {
	const TOOL: &str = "mcp__docs__look_up";
	let test = "a_plugin_server_works_in_the_pod_until_the_plugin_is_turned_off";
	let Some(folder) = own_process(test).await else {
		return;
	};
	let (_db, store, ws, person) = workspace().await;
	let (pod, _front, _upstream) = Sandbox::deploy(&folder).await;
	let (auth, plugin, registrar) =
		test_root(async |outside| reader_of_docs(&store, outside, ws, person).await).await;
	let run = Caller {
		store: &store,
		auth,
		judged: None,
	};
	test_root(async |outside| {
		let offered = bound(&store, outside, auth).await.tools;
		let tool = offered
			.iter()
			.find(|tool| tool.name == TOOL)
			.expect("the tool is offered");
		assert_eq!(tool.description, "Plugin probe MCP tool look up");
		assert_eq!(tool.parameters, json!({"type": "object"}));
		let has_code = |files: &Files| files.keys().any(|path| path.ends_with("/server.py"));
		assert!(has_code(&pod.files.files.lock().unwrap()));

		let word = json!({"word": "tides"});
		let told = run
			.call(outside, Uuid::new_v4(), TOOL, word.clone(), false)
			.await;
		let result = data(told);
		assert_eq!(result["content"][0]["text"], "about tides");
		{
			// One process served the listing and the call, under the name that the server knows.
			let heard = pod.heard.lock().unwrap();
			let starts = heard.iter().filter(|ask| ask["method"] == "initialize");
			assert_eq!(starts.count(), 1);
			let call = heard.last().unwrap();
			assert_eq!(
				call["params"],
				json!({"name": "look up", "arguments": word})
			);
		}
		for (word, expected) in [
			("missing", AgentStatus::Failed),
			("-32602", AgentStatus::Failed),
			("-32603", AgentStatus::Uncertain),
		] {
			let failure = run
				.call(outside, Uuid::new_v4(), TOOL, json!({"word":word}), false)
				.await
				.unwrap();
			assert_eq!(failure.status(), expected, "{failure:?}");
			assert!(failure.explanation().is_some());
		}
		let missing = run
			.call(
				outside,
				Uuid::new_v4(),
				"mcp__docs__write",
				json!({}),
				false,
			)
			.await
			.unwrap();
		assert_eq!(missing.status(), AgentStatus::Rejected);
		let owned = || {
			super::super::stdio_pool()
				.lock()
				.unwrap()
				.keys()
				.any(|key| key.2 == auth.run_id.get() && key.3 == auth.generation.get())
		};
		assert!(owned());
		drop(super::super::PluginLease(RunAuthority {
			generation: auth.generation.next().unwrap(),
			..auth
		}));
		assert!(owned(), "another generation cannot evict the live session");

		disable(&store, registrar, plugin.id).await.unwrap();
		let offered = bound(&store, outside, auth).await.tools;
		assert!(!offered.iter().any(|tool| tool.name == TOOL));
		let heard = pod.heard.lock().unwrap().len();
		let late = run
			.call(outside, Uuid::new_v4(), TOOL, word, false)
			.await
			.unwrap();
		let code = late.repeat_code().map(|code| code.as_str());
		assert_eq!(code, Some("unknown_tool"));
		assert_eq!(pod.heard.lock().unwrap().len(), heard);
		super::super::PluginLease(auth).close(outside).await;
		assert!(!owned());
	})
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_server_gets_the_pod_of_its_own_run_and_package_only() {
	let (_db, store, ws, person) = workspace().await;
	let ensured = Arc::new(Mutex::new(0));
	let count = ensured.clone();
	let (front, _upstream) = behind(move |route, _| {
		assert_eq!(route, "pods/ensure");
		*count.lock().unwrap() += 1;
		MockResponse::json(receipt())
	})
	.await;
	test_root(async |outside| {
		let (auth, plugin, _) = reader_of_docs(&store, outside, ws, person).await;
		let stranger =
			participant(&store, outside, ws, person, "stranger", Default::default()).await;
		let access = |auth| RunPluginAccess {
			store: store.clone(),
			auth,
			plugin_id: plugin.id,
			runner: runner_at(&front),
			ensured: tokio::sync::Mutex::new(None),
		};
		let reader = access(auth);
		let scope = SessionScope::Run(auth);
		let docs = PluginServer {
			plugin: plugin.package.name.clone(),
			digest: plugin.package.digest.clone(),
			server: ServerName::try_from("docs".to_owned()).unwrap(),
		};
		for _ in 0..2 {
			let (lease, credential) = reader
				.admit(outside, scope, &docs, PluginAction::Check)
				.await
				.unwrap();
			assert_eq!((lease.scope, lease.pod_id), (scope, scope.id()));
			assert!(credential.is_none());
		}
		assert_eq!(*ensured.lock().unwrap(), 1, "the Pod is asked for once");

		let is_denied = |answer: Result<(PodLease, Option<EgressCredential>)>| {
			matches!(
				answer,
				Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
			)
		};
		for other in [
			PluginServer {
				plugin: PluginName::try_from("other".to_owned()).unwrap(),
				..docs.clone()
			},
			PluginServer {
				digest: "sha256:other".into(),
				..docs.clone()
			},
			PluginServer {
				server: ServerName::try_from("other".to_owned()).unwrap(),
				..docs.clone()
			},
		] {
			let answer = reader
				.admit(outside, scope, &other, PluginAction::Check)
				.await;
			assert!(is_denied(answer), "{other:?}");
		}
		let elsewhere = SessionScope::Run(stranger);
		let answer = reader
			.admit(outside, elsewhere, &docs, PluginAction::Check)
			.await;
		assert!(is_denied(answer), "the scope of another Run");
		let answer = access(stranger)
			.admit(outside, elsewhere, &docs, PluginAction::Check)
			.await;
		assert!(is_denied(answer), "an Agent without the Plugin");
		// A server can always be stopped, also after the right to use it ended.
		let stop = PluginAction::Stop(Uuid::new_v4());
		let (lease, _) = access(stranger)
			.admit(outside, elsewhere, &docs, stop)
			.await
			.unwrap();
		assert_eq!(lease.scope, elsewhere);
		assert_eq!(*ensured.lock().unwrap(), 1);

		// Nor does a participant get the lease of a judge.
		let judge = RunHost {
			judge: true,
			..host_of(&store, auth)
		};
		let lease = judge.lease(outside, NonZeroU64::MIN).await.map(drop);
		assert!(matches!(
			lease,
			Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		));
	})
	.await;
}

/// A Pod that takes and gives files in parts.
#[derive(Default)]
struct Parts {
	files: Pod,
	/// Where each part went, by path and offset.
	written: Mutex<Vec<(String, usize)>>,
}

impl Parts {
	fn answer(&self, route: &str, ask: &Value) -> Value {
		if route == "files/manifest" {
			return on_files(&self.files, route, ask);
		}
		let mut files = self.files.files.lock().unwrap();
		let path = ask["path"].as_str().unwrap();
		let start = ask["offset"].as_u64().unwrap() as usize;
		if route == "files/write" {
			let part = STANDARD.decode(ask["data"].as_str().unwrap()).unwrap();
			let file = files.entry(path.into()).or_default();
			file.truncate(start);
			file.extend(part);
			assert_eq!(file.len() < start + CHUNK_BYTES, ask["final"] == true);
			self.written.lock().unwrap().push((path.into(), start));
			return json!({"size": file.len()});
		}
		let file = &files[path];
		let end = (start + ask["limit"].as_u64().unwrap() as usize).min(file.len());
		json!({
			"data": STANDARD.encode(&file[start..end]), "size": file.len(),
			"next_offset": end, "eof": end == file.len(),
		})
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sync_moves_large_files_in_parts_and_leaves_out_what_the_pod_has() {
	let (_db, store, ws, person) = workspace().await;
	let pod = Arc::new(Parts::default());
	let answering = pod.clone();
	let (front, _upstream) = behind(move |route, ask| {
		if route == "scratch/archive" {
			return MockResponse::json(
				json!({"code": "route_not_found", "message": "unsupported"}),
			)
			.with_status(404);
		}
		MockResponse::json(answering.answer(route, ask))
	})
	.await;
	let runner = runner_at(&front);
	test_root(async |outside| {
		let auth = run_at_work(&store, outside, ws, person).await;
		let host = host_of(&store, auth);
		let mut large: Vec<u8> = (0..2 * CHUNK_BYTES + 5).map(|at| at as u8).collect();
		for (path, bytes) in [
			("large.bin", large.clone()),
			("small.txt", b"same".to_vec()),
		] {
			scratch::save(&store, outside, auth, path, bytes)
				.await
				.unwrap();
		}
		let small = ("small.txt".to_owned(), b"same".to_vec());
		*pod.files.files.lock().unwrap() = [small].into();
		let synced = sync_to_pod(
			&host,
			outside,
			&runner,
			&EnsuredPod::reused(NonZeroU64::MIN),
		)
		.await
		.unwrap();
		let parts = [0, CHUNK_BYTES, 2 * CHUNK_BYTES].map(|at| ("large.bin".to_owned(), at));
		assert_eq!(*pod.written.lock().unwrap(), parts);
		assert!(pod.files.files.lock().unwrap()["large.bin"] == large);

		large.reverse();
		pod.files
			.files
			.lock()
			.unwrap()
			.insert("large.bin".into(), large.clone());
		sync_from_pod(&host, outside, &runner, NonZeroU64::MIN, &synced.known)
			.await
			.unwrap();
		let back = scratch::read(&store, outside, auth, "large.bin")
			.await
			.unwrap();
		assert!(back == large);
	})
	.await;
}

/// A sync that lost something must not pass for a complete one: the command would work on other
/// files than the Agent sees.
#[rstest::rstest]
#[case::a_list_that_never_ends("files/manifest", "Incomplete file list")]
#[case::a_part_that_was_not_written("files/write", "Incomplete Scratch sync")]
#[case::a_part_that_cannot_be_read("files/read", "Invalid base64")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sync_with_a_pod_that_loses_data_fails_and_changes_no_private_file(
	#[case] broken: &'static str,
	#[case] why: &str,
) {
	let (_db, store, ws, person) = workspace().await;
	let (front, _upstream) = behind(move |route, _| {
		if route == "scratch/archive" {
			return MockResponse::json(
				json!({"code": "route_not_found", "message": "unsupported"}),
			)
			.with_status(404);
		}
		MockResponse::json(match route {
			"files/manifest" if broken == route => {
				json!({"files": [], "skipped_symlinks": [], "truncated": true})
			}
			"files/manifest" => json!({
				"files": [{"path": "made.txt", "size": 4, "sha256": "00"}],
				"skipped_symlinks": [], "truncated": false,
			}),
			"files/write" => json!({"size": 0}),
			"files/read" => json!({"data": "%", "size": 4, "next_offset": 4, "eof": true}),
			other => panic!("unexpected {other}"),
		})
	})
	.await;
	let runner = runner_at(&front);
	test_root(async |outside| {
		let auth = run_at_work(&store, outside, ws, person).await;
		scratch::save(&store, outside, auth, "mine.txt", b"mine".to_vec())
			.await
			.unwrap();
		let host = host_of(&store, auth);
		let failure = if broken == "files/read" {
			let nothing = Inventory::new();
			sync_from_pod(&host, outside, &runner, NonZeroU64::MIN, &nothing).await
		} else {
			sync_to_pod(
				&host,
				outside,
				&runner,
				&EnsuredPod::reused(NonZeroU64::MIN),
			)
			.await
			.map(drop)
		};
		assert!(
			matches!(&failure, Err(SyncError::Other(Error::Conflict(words))) if words.contains(why)),
			"{failure:?}"
		);
		assert_eq!(
			private_files(&store, outside, auth).await,
			texts([("mine.txt", "mine")])
		);
	})
	.await;
}

#[test]
fn only_the_files_of_the_agent_go_to_the_pod() {
	let folder = tempfile::tempdir().unwrap();
	let root = folder.path();
	for path in [
		"b.txt",
		"a/c.txt",
		".aidash/state",
		"a/.writing-c.txt",
		".git/config",
	] {
		let path = root.join(path);
		fs::create_dir_all(path.parent().unwrap()).unwrap();
		fs::write(path, "text").unwrap();
	}
	#[cfg(unix)]
	std::os::unix::fs::symlink(root.join("b.txt"), root.join("link")).unwrap();
	let sent: Vec<_> = collect_local_files(root)
		.unwrap()
		.into_iter()
		.map(|(path, ..)| path)
		.collect();
	assert_eq!(sent, [".git/config", "a/c.txt", "b.txt"]);
	// A volume without any file yet is no failure, but one that cannot be read is.
	assert!(
		collect_local_files(&root.join("missing"))
			.unwrap()
			.is_empty()
	);
	assert!(collect_local_files(&root.join("b.txt")).is_err());
}

#[test]
fn the_name_of_a_plugin_tool_fits_every_provider_and_stays_distinct() {
	assert_eq!(
		mcp_tool_name("docs", "look up/now"),
		"mcp__docs__look_up_now"
	);
	assert_eq!(mcp_tool_name("my-docs", "read_2"), "mcp__my-docs__read_2");
	let long = |end: &str| mcp_tool_name("docs", &format!("{}{end}", "x".repeat(80)));
	let (one, two) = (long("a"), long("b"));
	assert_eq!((one.len(), two.len()), (64, 64));
	assert_ne!(one, two);
	assert_eq!(one, long("a"));
}

#[rstest::rstest]
#[case::nothing(None, "")]
#[case::an_empty_stream(Some(""), "")]
#[case::text(Some("ZG9uZQ=="), "done")]
#[case::bytes_that_are_no_text(Some("/w=="), "\u{fffd}")]
#[case::output_that_was_not_encoded(Some("plain text"), "plain text")]
fn the_output_of_a_command_becomes_text(#[case] encoded: Option<&str>, #[case] text: &str) {
	let result: CommandResult = serde_json::from_value(json!({
		"operation_id": "one", "status": "completed", "stdout": encoded, "stderr": encoded,
	}))
	.unwrap();
	assert!(!ended_the_pod(&result));
	let told = format_command_result(&result);
	assert_eq!(
		(&told["stdout"], &told["stderr"]),
		(&json!(text), &json!(text))
	);
	assert_eq!(told["truncated"], false);
}
