use super::*;
use aidash_domain::{
	agent_plugin::{Command, Cwd, Executable},
	agent_result::{AgentResult, AgentStatus},
};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
fn run() -> Uuid {
	Uuid::from_u128(9)
}

fn server() -> PluginServer {
	PluginServer {
		plugin: PluginName::try_from("acme-tools".to_owned()).unwrap(),
		digest: "sha256:abc".into(),
		server: ServerName::try_from("local".to_owned()).unwrap(),
	}
}

fn config(command: Command) -> StdioServer {
	StdioServer {
		command,
		args: vec!["--data".into(), "${PLUGIN_DATA}".into()],
		env: BTreeMap::from([("MODE".to_owned(), "test".to_owned())]),
		cwd: Cwd::PluginRoot,
	}
}

fn local_config() -> StdioServer {
	config(Command::PluginRelative("bin/server.js".into()))
}

fn schema() -> Value {
	json!({"type": "object"})
}

fn listed() -> Value {
	json!([{"name": "search", "description": "Searches.", "inputSchema": schema()}])
}

fn digest() -> String {
	aidash_domain::agent_plugin::schema_digest(&schema())
}

#[rstest::rstest]
#[case::internal_error(json!({"error": {"code": -32603, "message": "boom"}}), false, AgentStatus::Uncertain, "boom")]
#[case::other_error(json!({"error": {"code": -1, "message": "boom"}}), false, AgentStatus::Uncertain, "boom")]
#[case::no_code(json!({"error": {"message": "boom"}}), false, AgentStatus::Uncertain, "boom")]
#[case::no_message(json!({"error": {"code": -1}}), false, AgentStatus::Uncertain, "MCP error")]
#[case::repeatable(json!({"error": {"code": -32603, "message": "boom"}}), true, AgentStatus::Failed, "boom")]
#[case::invalid_params(json!({"error": {"code": -32602, "message": "boom"}}), false, AgentStatus::Failed, "boom")]
#[case::parse_error(json!({"error": {"code": -32700, "message": "boom"}}), false, AgentStatus::Failed, "boom")]
fn a_server_error_answer_quotes_the_server_and_says_whether_the_call_may_have_run(
	#[case] message: Value,
	#[case] replay_safe: bool,
	#[case] status: AgentStatus,
	#[case] words: &str,
) {
	// Act
	let receipt = call_result(message, replay_safe).unwrap();

	// Assert
	let result = AgentResult::from_transport(receipt);
	assert_eq!(result.status(), status);
	let error = result.explanation().expect("an error result");
	assert_eq!(error.code().as_str(), "tool_protocol_error");
	assert_eq!(error.quotes()[0].text(), words);
}
#[test]
fn only_a_well_formed_tool_answer_can_end_the_call() {
	for result in [Value::Null, json!({}), json!({"content":[],"isError":"no"})] {
		assert!(call_result(json!({"result":result}), false).is_err());
	}
	let answer = json!({"content":[],"error":{"message":"not an Aidash failure"}});
	let done = call_result(json!({"result":answer}), false).unwrap();
	assert_eq!(
		AgentResult::from_transport(done),
		AgentResult::Done { data: answer }
	);
	let reported = call_result(json!({"result":{"content":[],"isError":true}}), false).unwrap();
	assert_eq!(
		AgentResult::from_transport(reported).status(),
		AgentStatus::Failed
	);
}

#[derive(Default)]
struct Host {
	messages: Mutex<Vec<(Uuid, String)>>,
	revoked: AtomicBool,
	lost_start: AtomicBool,
	lost_call: AtomicBool,
	pending_stop: AtomicBool,
}

impl Host {
	async fn methods(&self) -> Vec<String> {
		self.messages
			.lock()
			.await
			.iter()
			.map(|(_, method)| method.clone())
			.collect()
	}
}

#[async_trait]
impl StdioPluginHost for Host {
	async fn admit(
		&self,
		_: &mut OutsideTx,
		scope: SessionScope,
		_: &PluginServer,
		_: Option<StdioInvocation<'_>>,
	) -> Result<()> {
		assert_eq!(scope.id(), run());
		if self.revoked.load(SeqCst) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
		}
		Ok(())
	}
	async fn start(&self, _: &mut OutsideTx, start: &StdioStart) -> Result<()> {
		self.messages
			.lock()
			.await
			.push((start.operation_id, "start".into()));
		if self.lost_start.swap(false, SeqCst) {
			return Err(Error::Unavailable("lost start".into()));
		}
		Ok(())
	}
	async fn exchange(
		&self,
		_: &mut OutsideTx,
		_: SessionScope,
		operation: Uuid,
		message: Value,
		_: u32,
	) -> Result<Value> {
		let method = message["method"].as_str().unwrap();
		self.messages.lock().await.push((operation, method.into()));
		let result = match method {
			"initialize" => json!({"protocolVersion":"2025-06-18"}),
			"notifications/initialized" => return Ok(Value::Null),
			"tools/list" => json!({"tools":listed()}),
			"tools/call" if self.lost_call.swap(false, SeqCst) => {
				return Err(Error::Unavailable("lost reply".into()));
			}
			"tools/call" => json!({"content":[]}),
			_ => panic!("unexpected request"),
		};
		Ok(json!({"jsonrpc":"2.0","id":message["id"],"result":result}))
	}
	async fn stop(&self, _: &mut OutsideTx, _: SessionScope, operation: Uuid) -> Result<()> {
		self.messages.lock().await.push((operation, "stop".into()));
		if self.pending_stop.load(SeqCst) {
			return Err(Error::Unavailable("pending".into()));
		}
		Ok(())
	}
}

fn setup() -> (StdioSessions, Arc<Host>) {
	let host = Arc::new(Host::default());
	let scope = SessionScope::Run(aidash_domain::RunAuthority {
		workspace_id: Uuid::new_v4().into(),
		task_id: Uuid::new_v4().into(),
		run_id: run().into(),
		generation: aidash_domain::ExecutionGeneration::FIRST,
	});
	(StdioSessions::bind(scope, host.clone()), host)
}

async fn list(sessions: &StdioSessions, outside: &mut OutsideTx) -> Result<Vec<ListedTool>> {
	sessions
		.list(outside, run(), &server(), &local_config())
		.await
}
async fn call(sessions: &StdioSessions, outside: &mut OutsideTx, expected: &str) -> Result<Value> {
	sessions
		.call(
			outside,
			run(),
			&server(),
			&local_config(),
			"search",
			expected,
			false,
			json!({}),
			"key",
		)
		.await
}
#[tokio::test]
async fn lost_start_fences_its_process_until_stop_is_confirmed() {
	let (sessions, host) = setup();
	host.lost_start.store(true, SeqCst);
	host.pending_stop.store(true, SeqCst);
	OutsideTx::test_root(async |outside| {
		assert!(list(&sessions, outside).await.is_err());
		assert!(list(&sessions, outside).await.is_err());
		assert_eq!(host.methods().await, ["start", "stop", "stop"]);
		host.pending_stop.store(false, SeqCst);
		list(&sessions, outside).await.unwrap();
		sessions.close(outside).await.unwrap();
		assert!(list(&sessions, outside).await.is_err());
	})
	.await;
	let events = host.messages.lock().await;
	assert!(events[..4].iter().all(|e| e.0 == events[0].0));
	assert_ne!(events[0].0, events[4].0);
	assert_eq!(events[4].0, events.last().unwrap().0);
}

#[tokio::test]
async fn a_lost_answer_is_never_replayed_while_reopening_the_session() {
	let (sessions, host) = setup();
	host.lost_call.store(true, SeqCst);
	OutsideTx::test_root(async |outside| {
		list(&sessions, outside).await.unwrap();
		assert!(call(&sessions, outside, &digest()).await.is_err());
		list(&sessions, outside).await.unwrap();
	})
	.await;
	assert_eq!(
		host.methods().await,
		[
			"start",
			"initialize",
			"notifications/initialized",
			"tools/list",
			"tools/call",
			"stop",
			"start",
			"initialize",
			"notifications/initialized",
			"tools/list"
		]
	);
}

#[tokio::test]
async fn warm_sessions_recheck_authority_and_never_send_to_a_changed_tool() {
	let (sessions, host) = setup();
	OutsideTx::test_root(async |outside| {
		let package_fetcher = config(Command::Bare(Executable::Npx));
		assert!(
			sessions
				.list(outside, run(), &server(), &package_fetcher)
				.await
				.is_err()
		);
		assert!(host.methods().await.is_empty());
		list(&sessions, outside).await.unwrap();
		for _ in 0..2 {
			assert!(call(&sessions, outside, "old").await.is_err());
		}
		host.revoked.store(true, SeqCst);
		assert!(call(&sessions, outside, &digest()).await.is_err());
		assert_eq!(
			host.methods().await,
			[
				"start",
				"initialize",
				"notifications/initialized",
				"tools/list"
			]
		);
	})
	.await;
}
