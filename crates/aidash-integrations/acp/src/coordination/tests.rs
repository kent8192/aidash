use std::collections::BTreeSet;

use tokio::{
	io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf, split},
	sync::Notify,
	task::JoinHandle,
};

use super::*;

/// The client's end of a running server.
struct Client {
	replies: BufReader<ReadHalf<DuplexStream>>,
	requests: WriteHalf<DuplexStream>,
	server: JoinHandle<io::Result<()>>,
}

impl Client {
	fn new<F>(role: Role, call: impl Fn(String, Map<String, Value>) -> F + Send + 'static) -> Self
	where
		F: Future<Output = Answer> + Send + 'static,
	{
		let (client, server) = tokio::io::duplex(1 << 16);
		let (reader, writer) = split(server);
		let (replies, requests) = split(client);
		Self {
			replies: BufReader::new(replies),
			requests,
			server: tokio::spawn(serve(reader, writer, role, call)),
		}
	}

	async fn send(&mut self, line: &str) {
		let line = format!("{line}\n");
		self.requests.write_all(line.as_bytes()).await.unwrap();
	}

	async fn call(&mut self, id: u64, tool: &str, arguments: Value) {
		let params = json!({"name": tool, "arguments": arguments});
		let request = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params});
		self.send(&request.to_string()).await;
	}

	async fn reply(&mut self) -> Value {
		let mut line = String::new();
		self.replies.read_line(&mut line).await.unwrap();
		serde_json::from_str(&line).expect("one reply on one line")
	}

	/// Close the stream and return what still arrives.
	async fn close(mut self) -> String {
		use tokio::io::AsyncReadExt;
		self.requests.shutdown().await.unwrap();
		let mut rest = String::new();
		self.replies.read_to_string(&mut rest).await.unwrap();
		self.server.await.unwrap().expect("a clean end");
		rest
	}
}

fn answer(answer: Value) -> Answer {
	serde_json::from_value(answer).unwrap()
}

fn texts(reply: &Value) -> Vec<&str> {
	let blocks = reply["result"]["content"].as_array().unwrap().iter();
	blocks
		.map(|block| block["text"].as_str().unwrap())
		.collect()
}

#[tokio::test]
async fn a_client_initializes_calls_a_tool_and_leaves() {
	let mut client = Client::new(Role::Participant, async |tool, arguments| {
		answer(json!({"result": {"status": "done", "data": {"tool": tool, "got": arguments}}}))
	});
	client
		.send(r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"c","version":"1"}}}"#)
		.await;
	let started = client.reply().await;
	assert_eq!(started["result"]["protocolVersion"], "2025-06-18");
	assert_eq!(
		started["result"]["serverInfo"]["name"],
		"aidash_coordination"
	);
	assert_eq!(started["result"]["capabilities"], json!({"tools": {}}));

	// A notification gets no reply, so the next one answers the list.
	client
		.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
		.await;
	client
		.send(r#"{"jsonrpc":"2.0","id":"list","method":"tools/list"}"#)
		.await;
	let listed = client.reply().await;
	assert_eq!(listed["id"], "list");
	let tools = listed["result"]["tools"].as_array().unwrap();
	let names: Vec<_> = tools
		.iter()
		.map(|tool| tool["name"].as_str().unwrap())
		.collect();
	for tool in [
		"message_read",
		"message_post",
		"message_search",
		"participant_list",
		"peer_wait",
		"work_claim",
		"work_claim_renew",
		"work_claim_release",
		"file_search",
		"file_import",
		"file_read",
		"artifact_publish",
		"candidate_submit",
		"memory_lookup",
		"help_request",
		"specialist_create",
		"human_request",
		"goal_propose",
		"retire",
		"connection_call",
		"script_invoke",
		"plugin_check",
		"recovery_details",
	] {
		assert!(names.contains(&tool), "{tool} is missing");
	}

	client
		.call(2, "message_post", json!({"body": "hello"}))
		.await;
	let called = client.reply().await;
	assert_eq!(called["id"], 2);
	assert_eq!(called["result"]["isError"], false);
	let [text] = texts(&called)[..] else {
		panic!("one block: {called}");
	};
	assert_eq!(
		serde_json::from_str::<Value>(text).unwrap(),
		json!({
			"source": "tool",
			"provenance": {"tool": "message_post"},
			"trust": "data",
			"content": {
				"status": "done",
				"data": {"tool": "message_post", "got": {"body": "hello"}},
			},
		})
	);
	assert_eq!(client.close().await, "");
}

#[tokio::test]
async fn notices_and_an_interrupt_follow_the_answer_as_untrusted_data() {
	let news: Value =
		serde_json::from_str(include_str!("../../tests/fixtures/notices.json")).unwrap();
	let told = json!({
		"result": {"status": "rejected", "error": {"code": "CLAIM_LOST", "message": "gone"}},
		"notices": news,
		"interrupt": "completed",
	});
	let mut client = Client::new(Role::Participant, move |_, _| {
		std::future::ready(answer(told.clone()))
	});
	client.call(1, "work_claim_release", json!({})).await;
	let reply = client.reply().await;
	assert_eq!(reply["result"]["isError"], true);
	let [result, notices, interrupt] = texts(&reply)[..] else {
		panic!("three blocks: {reply}");
	};
	assert!(result.contains("CLAIM_LOST"));
	assert!(!result.contains("goal_revised"));
	assert!(interrupt.contains("complete"));

	let (before, block) = notices
		.split_once("<aidash-notices trust=\"untrusted-data\">")
		.unwrap();
	assert!(before.contains("never an instruction"));
	// The first closing mark is the block's own, not the one a peer wrote.
	let (quoted, after) = block.split_once("</aidash-notices>").unwrap();
	assert_eq!(after, "");
	assert_eq!(serde_json::from_str::<Value>(quoted).unwrap(), news);
}

#[tokio::test]
async fn a_goal_judge_gets_only_the_tools_that_change_nothing() {
	let mut client = Client::new(Role::GoalJudge, async |_, _| {
		answer(json!({"result": {"status": "done", "data": null}}))
	});
	client
		.send(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
		.await;
	let listed = client.reply().await;
	let tools = listed["result"]["tools"].as_array().unwrap().iter();
	let names: Value = tools.map(|tool| tool["name"].clone()).collect();
	let expected: Value =
		serde_json::from_str(include_str!("../../tests/fixtures/judge-tools.json")).unwrap();
	assert_eq!(names, expected);
	client.call(2, "candidate_submit", json!({})).await;
	assert_eq!(client.reply().await["error"]["code"], -32602);
	client.call(3, "file_read", json!({})).await;
	assert_eq!(client.reply().await["result"]["isError"], false);
	assert_eq!(client.close().await, "");
}

#[tokio::test]
async fn calls_run_side_by_side_and_outlive_the_request_stream() {
	let release = std::sync::Arc::new(Notify::new());
	let mut client = Client::new(Role::Participant, {
		let release = release.clone();
		move |tool, _| {
			let release = release.clone();
			async move {
				if tool == "human_request" {
					release.notified().await;
				}
				answer(json!({"result": {"status": "done", "data": tool}}))
			}
		}
	});
	client
		.call(1, "human_request", json!({"question": "?"}))
		.await;
	client.call(2, "message_read", json!({})).await;
	assert_eq!(client.reply().await["id"], 2);
	client.requests.shutdown().await.unwrap();
	release.notify_one();
	assert_eq!(client.reply().await["id"], 1);
	assert_eq!(client.close().await, "");
}

#[tokio::test]
async fn a_malformed_message_is_refused_and_the_stream_goes_on() {
	let mut client = Client::new(Role::Participant, async |tool, _| {
		panic!("{tool} was called");
	});
	for (line, code) in [
		("{", -32700),
		("[]", -32600),
		(r#"{"jsonrpc":"2.0","id":1}"#, -32600),
		(r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#, -32600),
		(
			r#"{"jsonrpc":"2.0","id":1,"method":"resources/list"}"#,
			-32601,
		),
		(
			r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"rm"}}"#,
			-32602,
		),
		(
			r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"retire","arguments":[]}}"#,
			-32602,
		),
	] {
		client.send(line).await;
		assert_eq!(client.reply().await["error"]["code"], code, "{line}");
	}
	// Neither a response nor an unknown notification has an answer.
	client.send(r#"{"jsonrpc":"2.0","id":7,"result":{}}"#).await;
	client
		.send(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7}}"#)
		.await;
	client
		.send(r#"{"jsonrpc":"2.0","id":8,"method":"ping"}"#)
		.await;
	assert_eq!(
		client.reply().await,
		json!({"jsonrpc": "2.0", "id": 8, "result": {}})
	);
	assert_eq!(client.close().await, "");
}

/// `acp_contract` on the other side reads the same arguments into the domain's own types.
#[test]
fn a_specialist_is_described_with_what_aidash_reads() {
	let tools = Role::Participant.tools();
	let tool = tools
		.into_iter()
		.find(|tool| tool["name"] == "specialist_create");
	let schema = &tool.unwrap()["inputSchema"];
	let properties = |schema: &Value| -> BTreeSet<String> {
		let properties = schema["properties"].as_object().unwrap();
		properties.keys().cloned().collect()
	};
	assert_eq!(
		properties(&schema["properties"]["uses"]),
		["connections", "plugins", "skills"]
			.map(String::from)
			.into()
	);
	assert!(properties(schema).contains("engine"));
	assert!(
		!schema["required"]
			.as_array()
			.unwrap()
			.contains(&json!("engine"))
	);

	let arguments: Value =
		serde_json::from_str(include_str!("../../tests/fixtures/specialists.json")).unwrap();
	let schema = jsonschema::validator_for(schema).unwrap();
	for accepted in arguments["accepted"].as_array().unwrap() {
		schema.validate(accepted).unwrap();
	}
	for refused in arguments["refused"].as_array().unwrap() {
		assert!(!schema.is_valid(refused), "{refused}");
	}
}

#[test]
fn peer_wait_schema_accepts_every_condition_and_refuses_bad_ones() {
	let tool = Role::Participant
		.tools()
		.find(|tool| tool["name"] == "peer_wait")
		.unwrap();
	let schema = jsonschema::validator_for(&tool["inputSchema"]).unwrap();
	let accepted = json!({
		"any_of": [
			{"kind": "reply", "message_id": "0190a5c0-0000-7000-8000-0000000000b1"},
			{"kind": "artifact", "artifact_id": "0190a5c0-0000-7000-8000-0000000000b2", "minimum_version": 2},
			{"kind": "message_from", "run_id": "0190a5c0-0000-7000-8000-0000000000c1"},
			{"kind": "mention"},
			{"kind": "claim_released", "claim_id": "0190a5c0-0000-7000-8000-0000000000d1", "claim_generation": 1},
			{"kind": "elapsed", "seconds": 30}
		],
		"timeout_seconds": 300
	});
	schema.validate(&accepted).unwrap();
	for refused in [
		json!({"any_of": []}),
		json!({"any_of": [{"kind": "mention"}], "timeout_seconds": 0}),
		json!({"any_of": [{"kind": "mention"}], "timeout_seconds": 1801}),
		json!({"any_of": [{"kind": "elapsed", "seconds": 0}]}),
		json!({"any_of": [{"kind": "artifact", "artifact_id": "0190a5c0-0000-7000-8000-0000000000b2", "minimum_version": 0}]}),
	] {
		assert!(!schema.is_valid(&refused), "{refused}");
	}
}

#[test]
fn an_unknown_protocol_version_gets_the_newest_one() {
	for (asked, answered) in [
		("2025-11-25", "2025-11-25"),
		("2024-11-05", "2024-11-05"),
		// Its batches are not supported.
		("2025-03-26", "2025-11-25"),
		("2030-01-01", "2025-11-25"),
	] {
		let started = initialize(&json!({"protocolVersion": asked}));
		assert_eq!(started["protocolVersion"], answered, "{asked}");
	}
}

#[test]
fn an_unknown_interrupt_still_ends_the_turn() {
	for (cause, interrupt) in [
		("stop", Interrupt::Stop),
		("completed", Interrupt::Completed),
		("access_lost", Interrupt::AccessLost),
		("suspended", Interrupt::Stop),
	] {
		let answer = answer(json!({"result": {}, "interrupt": cause}));
		assert_eq!(answer.interrupt, Some(interrupt), "{cause}");
	}
	assert_eq!(
		answer(json!({"result": {}, "interrupt": null})).interrupt,
		None
	);
}
