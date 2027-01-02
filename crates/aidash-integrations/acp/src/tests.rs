use std::{path::PathBuf, sync::Arc, time::Duration};

use serde_json::{Value, json};
use tokio::io::{
	AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf, split,
};

use super::{
	CancellationToken, McpServer, McpServerHttp, McpServerSse, McpServerStdio, Observation,
	Outcome, PermissionDecision, PermissionQuery, Provisions, RecordSource, Request, SkippedServer,
	StopReason, ToolCallStatus, TurnError, TurnEvent, UpdateSource, exchange, exchange_with,
};

fn new_prompt() -> Request {
	Request::Prompt {
		session: None,
		text: "Draft slide three".into(),
		model: None,
	}
}

struct Agent {
	requests: Lines<BufReader<ReadHalf<DuplexStream>>>,
	responses: WriteHalf<DuplexStream>,
}

impl Agent {
	fn new(stream: DuplexStream) -> Self {
		let (reader, writer) = split(stream);
		Self {
			requests: BufReader::new(reader).lines(),
			responses: writer,
		}
	}

	async fn receive(&mut self) -> Value {
		serde_json::from_str(&self.requests.next_line().await.unwrap().unwrap()).unwrap()
	}

	async fn send(&mut self, message: Value) {
		let mut bytes = serde_json::to_vec(&message).unwrap();
		bytes.push(b'\n');
		self.responses.write_all(&bytes).await.unwrap();
	}

	async fn reply(&mut self, request: &Value, result: Value) {
		self.send(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
			.await;
	}

	async fn receive_prompt(&mut self) -> Value {
		let initialize = self.receive().await;
		assert_eq!(initialize["method"], "initialize");
		assert_eq!(initialize["params"]["protocolVersion"], 1);
		self.reply(&initialize, json!({"protocolVersion": 1})).await;

		let new_session = self.receive().await;
		assert_eq!(new_session["method"], "session/new");
		assert_eq!(new_session["params"]["cwd"], "/work");
		assert_eq!(new_session["params"]["mcpServers"], json!([]));
		self.reply(&new_session, json!({"sessionId": "slide-session"}))
			.await;

		let prompt = self.receive().await;
		assert_eq!(prompt["method"], "session/prompt");
		assert_eq!(prompt["params"]["sessionId"], "slide-session");
		assert_eq!(
			prompt["params"]["prompt"],
			json!([{"type": "text", "text": "Draft slide three"}])
		);
		prompt
	}

	async fn update(&mut self, session_id: &str, update: Value) {
		self.send(json!({
			"jsonrpc": "2.0",
			"method": "session/update",
			"params": {"sessionId": session_id, "update": update}
		}))
		.await;
	}
}

#[tokio::test]
async fn streams_only_the_requested_session_and_declines_permission() {
	let (client, agent) = tokio::io::duplex(8192);
	let (stdout, stdin) = split(client);
	let (events, mut observed) = tokio::sync::mpsc::unbounded_channel();
	let requester = exchange(
		stdin,
		stdout,
		PathBuf::from("/work"),
		new_prompt(),
		Duration::from_secs(5),
		CancellationToken::new(),
		move |event| {
			if !matches!(event, TurnEvent::ExternalAgent(_)) {
				events.send(event).unwrap();
			}
		},
	);
	let agent = async {
		let mut agent = Agent::new(agent);
		let prompt = agent.receive_prompt().await;
		agent
			.update(
				"other-session",
				json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "other task"}}),
			)
			.await;
		agent
			.update(
				"slide-session",
				json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "internal thought"}}),
			)
			.await;
		agent
			.update(
				"slide-session",
				json!({"sessionUpdate": "tool_call", "toolCallId": "export", "title": "Export", "name": "export_slides", "status": "pending"}),
			)
			.await;
		agent
			.send(json!({
				"jsonrpc": "2.0",
				"id": 42,
				"method": "session/request_permission",
				"params": {
					"sessionId": "slide-session",
					"toolCall": {"toolCallId": "export"},
					"options": [
						{"optionId": "allow", "name": "Allow", "kind": "allow_always"},
						{"optionId": "deny", "name": "Deny", "kind": "reject_once"}
					]
				}
			}))
			.await;
		let decision = agent.receive().await;
		assert_eq!(decision["id"], 42);
		assert_eq!(
			decision["result"]["outcome"],
			json!({"outcome": "selected", "optionId": "deny"})
		);
		agent
			.update(
				"slide-session",
				json!({"sessionUpdate": "tool_call_update", "toolCallId": "export", "status": "failed"}),
			)
			.await;
		agent
			.update(
				"slide-session",
				json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Export was declined."}}),
			)
			.await;
		agent
			.reply(&prompt, json!({"stopReason": "end_turn"}))
			.await;
	};

	let (result, ()) = tokio::join!(requester, agent);
	assert_eq!(result.unwrap(), Outcome::Prompt(StopReason::EndTurn));
	assert!(matches!(
		observed.try_recv().unwrap(),
		TurnEvent::Initialized { .. }
	));
	assert!(
		matches!(observed.try_recv().unwrap(), TurnEvent::SessionStarted(id) if id.0.as_ref() == "slide-session")
	);
	assert!(matches!(
		observed.try_recv().unwrap(),
		TurnEvent::PromptQueued
	));
	assert!(matches!(
		observed.try_recv().unwrap(),
		TurnEvent::Update { source: UpdateSource::Live, update: Observation::Tool {
			id, name: Some(name), status: Some(ToolCallStatus::Pending),
		} } if id.0.as_ref() == "export" && name == "export_slides"
	));
	assert!(matches!(
		observed.try_recv().unwrap(),
		TurnEvent::Update { source: UpdateSource::Live, update: Observation::Tool { id, status: Some(ToolCallStatus::Failed), .. } }
			if id.0.as_ref() == "export"
	));
	assert!(
		matches!(observed.try_recv().unwrap(), TurnEvent::Update { source: UpdateSource::Live, update: Observation::Message(text) } if text == "Export was declined.")
	);
	assert!(observed.try_recv().is_err());
}

#[tokio::test]
async fn prompt_records_structured_allowance_evidence_without_provider_error_text() {
	for (data, expected) in [
		(json!({"codexErrorInfo": "usageLimitExceeded"}), Some(None)),
		(
			json!({"errorKind": "rate_limit", "rateLimit": {"status": "rejected", "resetsAt": 1_800_000_000}}),
			Some(Some(1_800_000_000)),
		),
		(json!({"codexErrorInfo": "rateLimitExceeded"}), None),
	] {
		let (client, agent) = tokio::io::duplex(8192);
		let (stdout, stdin) = split(client);
		let (events, mut observed) = tokio::sync::mpsc::unbounded_channel();
		let (result, ()) = tokio::join!(
			exchange(
				stdin,
				stdout,
				PathBuf::from("/work"),
				new_prompt(),
				Duration::from_secs(5),
				CancellationToken::new(),
				move |event| {
					if let TurnEvent::ExternalAgent(record) = event {
						events.send(record).unwrap();
					}
				},
			),
			async {
				let mut agent = Agent::new(agent);
				let prompt = agent.receive_prompt().await;
				agent
					.send(json!({"jsonrpc": "2.0", "id": prompt["id"], "error": {
						"code": -32603, "message": "Provider error text", "data": data
					}}))
					.await;
				// Keep the stream open until the client's request finishes.
				agent.requests.next_line().await.unwrap();
			}
		);
		assert_eq!(
			result,
			Err(expected.map_or(
				TurnError::Protocol(super::ErrorCode::INTERNAL_ERROR),
				|resets_at_unix| TurnError::AllowanceExhausted { resets_at_unix }
			))
		);
		let queued = observed.try_recv().unwrap();
		assert_eq!(queued.payload["phase"], "queued");
		if let Some(reset) = expected {
			let evidence = observed.try_recv().unwrap();
			assert_eq!(evidence.method, "session/prompt");
			assert_eq!(
				evidence.payload,
				json!({"phase": "response", "error": "allowance_exhausted", "resetsAtUnix": reset})
			);
		}
		assert!(observed.try_recv().is_err());
	}
}

#[tokio::test]
async fn peer_disconnect_during_prompt_has_no_confirmed_outcome() {
	let (client, agent) = tokio::io::duplex(8192);
	let (stdout, stdin) = split(client);
	let (result, ()) = tokio::join!(
		exchange(
			stdin,
			stdout,
			PathBuf::from("/work"),
			new_prompt(),
			Duration::from_secs(5),
			CancellationToken::new(),
			|_| {},
		),
		async {
			Agent::new(agent).receive_prompt().await;
		}
	);
	assert_eq!(result, Err(TurnError::Disconnected));
}

#[tokio::test(start_paused = true)]
async fn peer_that_never_answers_initialize_hits_the_deadline() {
	let (client, agent) = tokio::io::duplex(8192);
	let (stdout, stdin) = split(client);
	let (result, ()) = tokio::join!(
		exchange(
			stdin,
			stdout,
			PathBuf::from("/work"),
			new_prompt(),
			Duration::from_secs(5),
			CancellationToken::new(),
			|_| panic!("there should be no session before initialization"),
		),
		async {
			let mut agent = Agent::new(agent);
			assert_eq!(agent.receive().await["method"], "initialize");
			assert!(agent.requests.next_line().await.unwrap().is_none());
		},
	);
	assert_eq!(result, Err(TurnError::TimedOut));
}

#[tokio::test]
async fn replays_history_without_sending_a_prompt() {
	let (client, agent) = tokio::io::duplex(8192);
	let (stdout, stdin) = split(client);
	let (events, mut observed) = tokio::sync::mpsc::unbounded_channel();
	let requester = exchange(
		stdin,
		stdout,
		PathBuf::from("/work"),
		Request::RecoverHistory {
			session: "slide-session".into(),
		},
		Duration::from_secs(5),
		CancellationToken::new(),
		move |event| events.send(event).unwrap(),
	);
	let agent = async {
		let mut agent = Agent::new(agent);
		let initialize = agent.receive().await;
		assert_eq!(initialize["method"], "initialize");
		agent
			.reply(
				&initialize,
				json!({
					"protocolVersion": 1,
					"agentCapabilities": {"loadSession": true, "sessionCapabilities": {"resume": {}}}
				}),
			)
			.await;
		let load = agent.receive().await;
		assert_eq!(load["method"], "session/load");
		assert_eq!(load["params"]["sessionId"], "slide-session");
		agent
			.update(
				"slide-session",
				json!({
					"sessionUpdate": "user_message_chunk",
					"content": {"type": "text", "text": "Draft slide three"}
				}),
			)
			.await;
		agent.reply(&load, json!({})).await;
		assert!(agent.requests.next_line().await.unwrap().is_none());
	};
	let (result, ()) = tokio::join!(requester, agent);
	assert_eq!(result, Ok(Outcome::HistoryReplayed));
	assert!(matches!(
		observed.try_recv().unwrap(),
		TurnEvent::Initialized { .. }
	));
	assert!(matches!(
		observed.try_recv().unwrap(),
		TurnEvent::ExternalAgent(record)
			if record.source == RecordSource::Replayed
				&& record.payload["content"]["text"] == "Draft slide three"
	));
	assert!(matches!(observed.try_recv().unwrap(), TurnEvent::Update {
		source: UpdateSource::Replayed,
		update: Observation::RequestText(text),
	} if text == "Draft slide three"));
	assert!(
		matches!(observed.try_recv().unwrap(), TurnEvent::SessionRestored(id) if id.0.as_ref() == "slide-session")
	);
	assert!(observed.try_recv().is_err());
}

#[tokio::test]
async fn follows_up_in_the_restored_session_and_waits_for_cancellation_acknowledgement() {
	let (client, agent) = tokio::io::duplex(8192);
	let (stdout, stdin) = split(client);
	let cancel = CancellationToken::new();
	let requester = exchange(
		stdin,
		stdout,
		PathBuf::from("/work"),
		Request::Prompt {
			session: Some("slide-session".into()),
			text: "Update slide three".into(),
			model: Some("opus".into()),
		},
		Duration::from_secs(5),
		cancel.clone(),
		|_| {},
	);
	let agent = async {
		let mut agent = Agent::new(agent);
		let initialize = agent.receive().await;
		agent
			.reply(
				&initialize,
				json!({
					"protocolVersion": 1,
					"agentCapabilities": {"sessionCapabilities": {"resume": {}}}
				}),
			)
			.await;
		let resume = agent.receive().await;
		assert_eq!(resume["method"], "session/resume");
		assert_eq!(resume["params"]["sessionId"], "slide-session");
		let model_options = |current| {
			json!({"configOptions": [{
				"id": "model",
				"name": "Model",
				"category": "model",
				"type": "select",
				"currentValue": current,
				"options": [{"value": "sonnet", "name": "Sonnet"}, {"value": "opus", "name": "Opus"}]
			}]})
		};
		agent.reply(&resume, model_options("sonnet")).await;
		let selection = agent.receive().await;
		assert_eq!(selection["method"], "session/set_config_option");
		assert_eq!(selection["params"]["sessionId"], "slide-session");
		assert_eq!(selection["params"]["value"], "opus");
		agent.reply(&selection, model_options("opus")).await;
		let prompt = agent.receive().await;
		assert_eq!(prompt["method"], "session/prompt");
		assert_eq!(prompt["params"]["sessionId"], "slide-session");
		assert_eq!(prompt["params"]["prompt"][0]["text"], "Update slide three");
		cancel.cancel();
		let stop = agent.receive().await;
		assert_eq!(stop["method"], "session/cancel");
		assert_eq!(stop["params"]["sessionId"], "slide-session");
		agent
			.reply(&prompt, json!({"stopReason": "cancelled"}))
			.await;
	};
	let (result, ()) = tokio::join!(requester, agent);
	assert_eq!(result, Ok(Outcome::Prompt(StopReason::Cancelled)));
}

#[tokio::test]
async fn a_follow_up_restored_by_load_records_only_its_own_turn() {
	let (client, agent) = tokio::io::duplex(8192);
	let (stdout, stdin) = split(client);
	let (events, mut observed) = tokio::sync::mpsc::unbounded_channel();
	let requester = exchange(
		stdin,
		stdout,
		PathBuf::from("/work"),
		Request::Prompt {
			session: Some("slide-session".into()),
			text: "Update slide three".into(),
			model: None,
		},
		Duration::from_secs(5),
		CancellationToken::new(),
		move |event| events.send(event).unwrap(),
	);
	let agent = async {
		let mut agent = Agent::new(agent);
		let initialize = agent.receive().await;
		agent
			.reply(
				&initialize,
				json!({"protocolVersion": 1, "agentCapabilities": {"loadSession": true}}),
			)
			.await;
		let load = agent.receive().await;
		assert_eq!(load["method"], "session/load");
		// The earlier exchange's history comes back before the follow-up runs.
		agent
			.update(
				"slide-session",
				json!({
					"sessionUpdate": "user_message_chunk",
					"content": {"type": "text", "text": "Draft slide three"}
				}),
			)
			.await;
		agent.reply(&load, json!({})).await;
		let prompt = agent.receive().await;
		assert_eq!(prompt["method"], "session/prompt");
		agent
			.reply(&prompt, json!({"stopReason": "end_turn"}))
			.await;
	};
	let (result, ()) = tokio::join!(requester, agent);
	assert_eq!(result, Ok(Outcome::Prompt(StopReason::EndTurn)));
	let mut records = Vec::new();
	while let Ok(event) = observed.try_recv() {
		if let TurnEvent::ExternalAgent(record) = event {
			records.push(record);
		}
	}
	assert!(!records.is_empty());
	assert!(
		records
			.iter()
			.all(|record| record.source != RecordSource::Replayed)
	);
}

#[tokio::test]
async fn unsupported_restoration_does_not_open_a_replacement_session() {
	let (client, agent) = tokio::io::duplex(8192);
	let (stdout, stdin) = split(client);
	let requester = exchange(
		stdin,
		stdout,
		PathBuf::from("/work"),
		Request::Prompt {
			session: Some("slide-session".into()),
			text: "Update slide three".into(),
			model: None,
		},
		Duration::from_secs(60),
		CancellationToken::new(),
		|_| {},
	);
	let agent = async {
		let mut agent = Agent::new(agent);
		let initialize = agent.receive().await;
		agent
			.reply(&initialize, json!({"protocolVersion": 1}))
			.await;
		assert!(agent.requests.next_line().await.unwrap().is_none());
	};
	let (result, ()) = tokio::join!(requester, agent);
	assert_eq!(result, Err(TurnError::RestorationUnsupported));
}

#[tokio::test]
async fn unavailable_named_model_prevents_the_prompt() {
	let (client, agent) = tokio::io::duplex(8192);
	let (stdout, stdin) = split(client);
	let requester = exchange(
		stdin,
		stdout,
		PathBuf::from("/work"),
		Request::Prompt {
			session: None,
			text: "Update slide three".into(),
			model: Some("opus".into()),
		},
		Duration::from_secs(5),
		CancellationToken::new(),
		|_| {},
	);
	let agent = async {
		let mut agent = Agent::new(agent);
		let initialize = agent.receive().await;
		agent
			.reply(&initialize, json!({"protocolVersion": 1}))
			.await;
		let open = agent.receive().await;
		assert_eq!(open["method"], "session/new");
		agent
			.reply(
				&open,
				json!({
					"sessionId": "slide-session",
					"configOptions": [{
						"id": "model",
						"name": "Model",
						"category": "model",
						"type": "select",
						"currentValue": "sonnet",
						"options": [{"value": "sonnet", "name": "Sonnet"}]
					}]
				}),
			)
			.await;
		assert!(agent.requests.next_line().await.unwrap().is_none());
	};
	let (result, ()) = tokio::join!(requester, agent);
	assert_eq!(result, Err(TurnError::ModelUnavailable));
}

#[tokio::test]
async fn writes_separate_external_agent_records_from_the_wire() {
	let (client, agent) = tokio::io::duplex(8192);
	let (stdout, stdin) = split(client);
	let (events, mut records) = tokio::sync::mpsc::unbounded_channel();
	let requester = exchange(
		stdin,
		stdout,
		PathBuf::from("/work"),
		new_prompt(),
		Duration::from_secs(5),
		CancellationToken::new(),
		move |event| {
			if let TurnEvent::ExternalAgent(record) = event {
				events.send(record).unwrap();
			}
		},
	);
	let reported = [
		json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "Outline the options."}}),
		json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Slide prepared."}}),
		json!({"sessionUpdate": "tool_call", "toolCallId": "edit", "title": "Edit slides", "name": "edit_file", "kind": "edit", "status": "in_progress", "rawInput": {"slide": 3}, "locations": [{"path": "/work/slides.md", "line": 3}]}),
		json!({"sessionUpdate": "tool_call_update", "toolCallId": "edit", "status": "completed", "rawOutput": {"exitCode": 0, "stdout": "Saved"}, "content": [{"type": "diff", "path": "/work/slides.md", "oldText": "Before", "newText": "After"}]}),
		json!({"sessionUpdate": "tool_call", "toolCallId": "run", "title": "make", "kind": "execute", "status": "pending", "rawInput": {},
			"_meta": {"claudeCode": {"toolName": "Bash", "session": "private"}}}),
		json!({"sessionUpdate": "tool_call_update", "toolCallId": "run", "rawInput": {"command": "make"}, "name": "Shell",
			"_meta": {"claudeCode": {"toolName": "Bash"}}}),
		json!({"sessionUpdate": "tool_call_update", "toolCallId": "run", "status": "completed",
			"_meta": {"terminal_exit": {"terminal_id": "run", "exit_code": 2, "signal": null}}}),
		json!({"sessionUpdate": "tool_call_update", "toolCallId": "run", "_meta": {"terminal_exit": {"exit_code": "none"}}}),
		json!({"sessionUpdate": "plan", "entries": [{"content": "Verify slide", "priority": "high", "status": "completed"}]}),
		json!({"sessionUpdate": "plan_update", "plan": {"type": "markdown", "planId": "plan-1", "content": "Check the slide."}}),
		json!({"sessionUpdate": "plan_removed", "planId": "plan-1"}),
		json!({"sessionUpdate": "usage_update", "used": 12, "size": 100}),
		json!({"sessionUpdate": "usage_update", "used": 13, "size": 100, "cost": {"amount": 0.2, "currency": "credits"}}),
		json!({"sessionUpdate": "compaction_update", "compactionId": "compact-1", "status": "completed"}),
		json!({"sessionUpdate": "compaction_summary_chunk", "compactionId": "compact-1", "content": {"type": "text", "text": "Retained slide requirements."}}),
		json!({"sessionUpdate": "subagent_update", "sessionId": "helper-1", "title": "Layout reviewer"}),
		json!({"sessionUpdate": "session_message", "messageId": "msg-1", "recipientSessionId": "helper-1", "content": [{"type": "text", "text": "Review layout."}]}),
	];
	let agent = async {
		let mut agent = Agent::new(agent);
		let prompt = agent.receive_prompt().await;
		agent
			.update(
				"unrelated",
				json!({
					"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Unrelated"}
				}),
			)
			.await;
		agent.update("helper-1", json!({
			"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Before announcement"}
		})).await;
		for update in &reported {
			agent.update("slide-session", update.clone()).await;
		}
		agent
			.update(
				"helper-1",
				json!({
					"sessionUpdate": "session_message_chunk", "messageId": "msg-1",
					"content": {"type": "text", "text": "Layout checked."}
				}),
			)
			.await;
		agent
			.send(json!({
				"jsonrpc": "2.0", "id": 41, "method": "session/request_permission",
				"params": {
					"sessionId": "slide-session", "toolCall": {"toolCallId": "edit"},
					"options": [{"optionId": "no", "name": "Reject", "kind": "reject_once"}]
				}
			}))
			.await;
		assert_eq!(agent.receive().await["result"]["outcome"]["optionId"], "no");
		agent
			.send(json!({
				"jsonrpc": "2.0", "id": 42, "method": "terminal/create",
				"params": {
					"sessionId": "slide-session", "command": "render", "args": ["slides.md"],
					"env": [{"name": "EXAMPLE_SECRET", "value": "not recorded"}]
				}
			}))
			.await;
		assert_eq!(agent.receive().await["error"]["code"], -32601);
		agent
			.reply(&prompt, json!({"stopReason": "end_turn"}))
			.await;
	};
	let (result, ()) = tokio::join!(requester, agent);
	assert_eq!(result, Ok(Outcome::Prompt(StopReason::EndTurn)));

	let mut saved = Vec::new();
	while let Ok(record) = records.try_recv() {
		record.write_json_line(&mut saved).unwrap();
	}
	let saved: Vec<Value> = std::str::from_utf8(&saved)
		.unwrap()
		.lines()
		.map(|line| serde_json::from_str(line).unwrap())
		.collect();
	assert_eq!(saved.len(), reported.len() + 5);
	for (index, record) in saved.iter().enumerate() {
		assert_eq!(record["actor"], "external_agent");
		let session = if index == reported.len() + 1 {
			"helper-1"
		} else {
			"slide-session"
		};
		assert_eq!(record["session_id"], session);
		assert_eq!(record["sequence"], index + 1);
		assert!(record["observed_at_unix_ms"].is_u64());
	}
	assert_eq!(saved[0]["method"], "session/prompt");
	assert_eq!(saved[0]["source"], "client");
	assert_eq!(saved[0]["payload"]["phase"], "queued");
	assert_eq!(
		saved[0]["payload"]["prompt"][0]["text"],
		"Draft slide three"
	);
	for (record, expected) in saved[1..].iter().zip(reported) {
		assert_eq!(record["method"], "session/update");
		assert_eq!(record["source"], "live");
		let told = expected.as_object().unwrap();
		for (key, value) in told.iter().filter(|(key, _)| *key != "_meta") {
			assert_eq!(&record["payload"][key], value, "{key} in {expected}");
		}
		// An adapter's extension can hold anything, so only two facts of it are kept.
		assert!(record["payload"].get("_meta").is_none());
	}
	let run: Vec<_> = saved
		.iter()
		.map(|record| &record["payload"])
		.filter(|payload| payload["toolCallId"] == "run")
		.map(|payload| (&payload["name"], &payload["exitCode"]))
		.collect();
	assert_eq!(
		run,
		[
			(&json!("Bash"), &Value::Null),
			(&json!("Shell"), &Value::Null),
			(&Value::Null, &json!(2)),
			(&Value::Null, &Value::Null),
		]
	);
	let first_usage = saved
		.iter()
		.find(|record| record["payload"]["sessionUpdate"] == "usage_update")
		.unwrap();
	assert!(first_usage["payload"].get("cost").is_none());
	let permission = &saved[saved.len() - 3];
	let child_message = &saved[saved.len() - 4];
	assert_eq!(
		child_message["payload"]["sessionUpdate"],
		"session_message_chunk"
	);
	assert_eq!(
		child_message["payload"]["content"]["text"],
		"Layout checked."
	);
	assert_eq!(permission["method"], "session/request_permission");
	assert_eq!(permission["payload"]["toolCall"]["toolCallId"], "edit");
	assert_eq!(
		permission["payload"]["response"]["outcome"]["optionId"],
		"no"
	);
	let terminal = &saved[saved.len() - 2];
	assert_eq!(terminal["method"], "terminal/create");
	assert_eq!(terminal["payload"]["request"]["command"], "render");
	assert!(terminal["payload"]["request"].get("env").is_none());
	assert!(terminal["payload"].get("output").is_none());
	assert_eq!(terminal["payload"]["errorCode"], -32601);
	let stopped = saved.last().unwrap();
	assert_eq!(stopped["method"], "session/prompt");
	assert_eq!(stopped["payload"]["stopReason"], "end_turn");
}

#[cfg(feature = "history")]
#[tokio::test]
async fn reports_real_acp_records_to_the_task_execution_endpoint() {
	use std::sync::Arc;
	use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
	use tokio::net::TcpListener;
	use uuid::Uuid;

	use crate::history::{CapturedHistory, Reporter};

	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let origin = format!("http://{}/", listener.local_addr().unwrap());
	let run = Uuid::from_u128(1);
	let exchange_id = Uuid::from_u128(2);
	let reporter = Reporter::new(origin.parse().unwrap()).unwrap();
	let history = Arc::new(CapturedHistory::default());
	let capture = Arc::clone(&history);
	let (client, agent) = tokio::io::duplex(4096);
	let (stdout, stdin) = split(client);
	let observed = exchange(
		stdin,
		stdout,
		PathBuf::from("/work"),
		new_prompt(),
		Duration::from_secs(5),
		CancellationToken::new(),
		move |event| capture.observe(event, |_| {}, |_| {}),
	);
	let agent = async {
		let mut agent = Agent::new(agent);
		let prompt = agent.receive_prompt().await;
		agent
			.update(
				"slide-session",
				json!({
					"sessionUpdate": "agent_message_chunk",
					"content": {"type": "text", "text": "Slides are ready."},
				}),
			)
			.await;
		agent
			.reply(&prompt, json!({"stopReason": "end_turn"}))
			.await;
	};
	let (outcome, ()) = tokio::join!(observed, agent);
	assert_eq!(outcome, Ok(Outcome::Prompt(StopReason::EndTurn)));

	let aidash = async {
		let (stream, _) = listener.accept().await.unwrap();
		let mut stream = BufReader::new(stream);
		let mut line = String::new();
		stream.read_line(&mut line).await.unwrap();
		assert_eq!(
			line.trim_end(),
			format!("PUT /api/executions/{run}/external-agent-history/{exchange_id} HTTP/1.1")
		);
		let (mut length, mut authenticated) = (None, false);
		loop {
			line.clear();
			assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
			if line == "\r\n" {
				break;
			}
			let (name, value) = line.split_once(':').unwrap();
			if name.eq_ignore_ascii_case("authorization") {
				assert_eq!(value.trim(), "Bearer fixture-token");
				authenticated = true;
			}
			if name.eq_ignore_ascii_case("content-length") {
				length = Some(value.trim().parse().unwrap());
			}
		}
		assert!(authenticated);
		let mut body = vec![0; length.unwrap()];
		stream.read_exact(&mut body).await.unwrap();
		let report: Value = serde_json::from_slice(&body).unwrap();
		assert_eq!(report["records"].as_array().unwrap().len(), 3);
		assert_eq!(report["records"][0]["actor"], "external_agent");
		assert_eq!(
			report["records"][0]["payload"]["prompt"][0]["text"],
			"Draft slide three"
		);
		assert_eq!(
			report["records"][1]["payload"]["content"]["text"],
			"Slides are ready."
		);
		assert_eq!(report["records"][2]["payload"]["stopReason"], "end_turn");
		stream
			.get_mut()
			.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
			.await
			.unwrap();
	};
	let (saved, ()) = tokio::join!(
		reporter.save("fixture-token", run, exchange_id, &history),
		aidash
	);
	saved.unwrap();
}

fn in_work() -> Provisions {
	Provisions {
		cwd: PathBuf::from("/work"),
		..Provisions::default()
	}
}

struct FixedBroker(PermissionDecision, std::sync::Mutex<Vec<PermissionQuery>>);

impl crate::PermissionBroker for FixedBroker {
	fn decide(
		&self,
		query: PermissionQuery,
	) -> std::pin::Pin<Box<dyn std::future::Future<Output = PermissionDecision> + Send + '_>> {
		self.1.lock().unwrap().push(query);
		Box::pin(async move { self.0 })
	}
}

/// Runs one prompt whose root session asks permission once, with the options
/// given, and returns the option the client selected (or the whole outcome).
async fn permission_outcome(
	broker: Option<Arc<dyn crate::PermissionBroker>>,
	tool_call: Value,
	options: Value,
) -> Value {
	let (client, agent) = tokio::io::duplex(8192);
	let (stdout, stdin) = split(client);
	let requester = exchange_with(
		stdin,
		stdout,
		new_prompt(),
		Provisions {
			permissions: broker,
			..in_work()
		},
		Duration::from_secs(5),
		CancellationToken::new(),
		|_| {},
	);
	let agent = async {
		let mut agent = Agent::new(agent);
		let prompt = agent.receive_prompt().await;
		agent
			.send(json!({
				"jsonrpc": "2.0", "id": 7, "method": "session/request_permission",
				"params": {"sessionId": "slide-session", "toolCall": tool_call, "options": options}
			}))
			.await;
		let decision = agent.receive().await;
		agent
			.reply(&prompt, json!({"stopReason": "end_turn"}))
			.await;
		decision["result"]["outcome"].clone()
	};
	let (result, outcome) = tokio::join!(requester, agent);
	assert_eq!(result, Ok(Outcome::Prompt(StopReason::EndTurn)));
	outcome
}

fn both_options() -> Value {
	json!([
		{"optionId": "always", "name": "Always", "kind": "allow_always"},
		{"optionId": "yes", "name": "Allow", "kind": "allow_once"},
		{"optionId": "no", "name": "Reject", "kind": "reject_once"}
	])
}

#[tokio::test]
async fn an_allow_decision_selects_the_allow_once_option_and_sees_the_request() {
	let broker = Arc::new(FixedBroker(
		PermissionDecision::AllowOnce,
		Default::default(),
	));
	let outcome = permission_outcome(
		Some(broker.clone()),
		json!({"toolCallId": "run", "kind": "execute", "title": "cargo build",
			"locations": [{"path": "/work/Cargo.toml"}], "rawInput": {"secret": "hidden"}}),
		both_options(),
	)
	.await;
	assert_eq!(outcome, json!({"outcome": "selected", "optionId": "yes"}));
	let asked = broker.1.lock().unwrap().clone();
	assert_eq!(
		asked,
		vec![PermissionQuery {
			kind: Some("execute".into()),
			title: Some("cargo build".into()),
			name: None,
			locations: vec!["/work/Cargo.toml".into()],
			input: Some(json!({"secret": "hidden"})),
		}]
	);
}

#[tokio::test]
async fn a_request_that_names_only_the_call_is_judged_by_what_the_agent_said_before() {
	let broker = Arc::new(FixedBroker(
		PermissionDecision::AllowOnce,
		Default::default(),
	));
	let (client, agent) = tokio::io::duplex(8192);
	let (stdout, stdin) = split(client);
	let requester = exchange_with(
		stdin,
		stdout,
		new_prompt(),
		Provisions {
			permissions: Some(broker.clone()),
			..in_work()
		},
		Duration::from_secs(5),
		CancellationToken::new(),
		|_| {},
	);
	let agent = async {
		let mut agent = Agent::new(agent);
		let prompt = agent.receive_prompt().await;
		agent
			.update(
				"slide-session",
				json!({"sessionUpdate": "subagent_update", "sessionId": "helper-1"}),
			)
			.await;
		for session in ["slide-session", "helper-1"] {
			agent
				.update(
					session,
					json!({"sessionUpdate": "tool_call", "toolCallId": "call-1", "kind": "edit",
						"title": format!("Edit for {session}"),
						"locations": [{"path": "/work/a.md"}], "rawInput": {"session": session}}),
				)
				.await;
			agent
				.update(
					session,
					json!({"sessionUpdate": "tool_call_update", "toolCallId": "call-1",
						"content": [{"type": "diff", "path": "/profile/b.md", "newText": "x"}]}),
				)
				.await;
		}
		for (id, session) in [(1, "slide-session"), (2, "helper-1"), (3, "unrelated")] {
			agent
				.send(json!({
					"jsonrpc": "2.0", "id": id, "method": "session/request_permission",
					"params": {"sessionId": session, "toolCall": {"toolCallId": "call-1"}, "options": both_options()}
				}))
				.await;
			let answer = agent.receive().await;
			assert_eq!(answer["id"], id);
			if session == "unrelated" {
				assert_eq!(answer["error"]["code"], -32602);
			} else {
				assert_eq!(answer["result"]["outcome"]["optionId"], "yes");
			}
		}
		agent
			.reply(&prompt, json!({"stopReason": "end_turn"}))
			.await;
	};
	let (result, ()) = tokio::join!(requester, agent);
	assert_eq!(result, Ok(Outcome::Prompt(StopReason::EndTurn)));
	let expected = ["slide-session", "helper-1"].map(|session| PermissionQuery {
		kind: Some("edit".into()),
		title: Some(format!("Edit for {session}")),
		name: None,
		locations: vec!["/work/a.md".into(), "/profile/b.md".into()],
		input: Some(json!({"session": session})),
	});
	assert_eq!(*broker.1.lock().unwrap(), expected);
}

/// Opens or restores a session with every kind of MCP server and returns what
/// the agent was given, with the records of the turn.
async fn session_with_servers(
	session: Option<&'static str>,
	capabilities: Value,
) -> (Value, Vec<super::ExternalAgentRecord>) {
	let (client, agent) = tokio::io::duplex(8192);
	let (stdout, stdin) = split(client);
	let (events, mut observed) = tokio::sync::mpsc::unbounded_channel();
	let requester = exchange_with(
		stdin,
		stdout,
		Request::Prompt {
			session: session.map(Into::into),
			text: "Draft slide three".into(),
			model: None,
		},
		Provisions {
			mcp_servers: vec![
				McpServer::Stdio(McpServerStdio::new("local", "/bin/server")),
				McpServer::Http(McpServerHttp::new("remote", "https://mcp.example/")),
				McpServer::Sse(McpServerSse::new("events", "https://sse.example/")),
			],
			skipped_servers: vec![SkippedServer {
				server: "absent".into(),
				reason: "command_not_found",
			}],
			..in_work()
		},
		Duration::from_secs(5),
		CancellationToken::new(),
		move |event| {
			if let TurnEvent::ExternalAgent(record) = event {
				events.send(record).unwrap();
			}
		},
	);
	let agent = async {
		let mut agent = Agent::new(agent);
		let initialize = agent.receive().await;
		agent
			.reply(
				&initialize,
				json!({"protocolVersion": 1, "agentCapabilities": capabilities}),
			)
			.await;
		let open = agent.receive().await;
		agent.reply(&open, json!({"sessionId": "s"})).await;
		let prompt = agent.receive().await;
		assert_eq!(prompt["method"], "session/prompt");
		agent
			.reply(&prompt, json!({"stopReason": "end_turn"}))
			.await;
		open
	};
	let (result, open) = tokio::join!(requester, agent);
	assert_eq!(result, Ok(Outcome::Prompt(StopReason::EndTurn)));
	let mut records = Vec::new();
	while let Ok(record) = observed.try_recv() {
		records.push(record);
	}
	(open, records)
}

#[tokio::test]
async fn new_and_restored_sessions_get_the_same_mcp_servers() {
	let names = |open: &Value| -> Vec<String> {
		open["params"]["mcpServers"]
			.as_array()
			.unwrap()
			.iter()
			.map(|server| server["name"].as_str().unwrap().to_owned())
			.collect()
	};
	for (session, capabilities, method) in [
		(None, json!({}), "session/new"),
		(
			Some("s"),
			json!({"sessionCapabilities": {"resume": {}}}),
			"session/resume",
		),
		(Some("s"), json!({"loadSession": true}), "session/load"),
	] {
		let (open, records) = session_with_servers(session, capabilities.clone()).await;
		assert_eq!(open["method"], method);
		assert_eq!(names(&open), ["local", "remote"]);
		let skipped: Vec<_> = records
			.iter()
			.filter(|record| record.method == "mcp_server_skipped")
			.map(|record| record.payload.clone())
			.collect();
		assert_eq!(
			skipped,
			[
				json!({"server": "absent", "reason": "command_not_found"}),
				json!({"server": "events", "reason": "sse_unsupported"}),
			]
		);

		let mut with_sse = capabilities;
		with_sse["mcpCapabilities"] = json!({"sse": true});
		let (open, _) = session_with_servers(session, with_sse).await;
		assert_eq!(names(&open), ["local", "remote", "events"]);
	}
}

/// Runs one prompt that needs the mode `ask` against an agent whose session
/// starts in `current`, and confirms `confirmed` when the mode is set. An agent
/// that offers no mode has no such option.
async fn turn_in_mode(
	offered: &[&str],
	current: &str,
	confirmed: &str,
) -> (Result<Outcome, TurnError>, Vec<&'static str>) {
	let (client, agent) = tokio::io::duplex(8192);
	let (stdout, stdin) = split(client);
	let (events, mut observed) = tokio::sync::mpsc::unbounded_channel();
	let requester = exchange_with(
		stdin,
		stdout,
		new_prompt(),
		Provisions {
			mode: Some("ask"),
			..in_work()
		},
		Duration::from_secs(5),
		CancellationToken::new(),
		move |event| {
			if let TurnEvent::ExternalAgent(record) = event {
				events.send(record).unwrap();
			}
		},
	);
	let options = |current: &str| {
		let modes: Vec<_> = offered
			.iter()
			.map(|mode| json!({"value": mode, "name": mode}))
			.collect();
		let mode = json!({"id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": current, "options": modes});
		let model = json!({"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": "opus", "options": [{"value": "opus", "name": "Opus"}]});
		if offered.is_empty() {
			json!([model])
		} else {
			json!([mode, model])
		}
	};
	let agent = async {
		let mut agent = Agent::new(agent);
		let initialize = agent.receive().await;
		agent
			.reply(&initialize, json!({"protocolVersion": 1}))
			.await;
		let open = agent.receive().await;
		agent
			.reply(
				&open,
				json!({"sessionId": "s", "configOptions": options(current)}),
			)
			.await;
		while let Ok(Some(line)) = agent.requests.next_line().await {
			let request: Value = serde_json::from_str(&line).unwrap();
			let answer = if request["method"] == "session/set_config_option" {
				assert_eq!(request["params"]["configId"], "mode");
				assert_eq!(request["params"]["value"], "ask");
				json!({"configOptions": options(confirmed)})
			} else {
				assert_eq!(request["method"], "session/prompt");
				json!({"stopReason": "end_turn"})
			};
			agent.reply(&request, answer).await;
		}
	};
	let (result, ()) = tokio::join!(requester, agent);
	let mut methods = Vec::new();
	while let Ok(record) = observed.try_recv() {
		methods.push(record.method);
	}
	(result, methods)
}

#[tokio::test]
async fn the_agent_runs_only_in_the_mode_that_asks_for_permission() {
	for (offered, current) in [(&["auto", "ask"][..], "auto"), (&["ask"], "ask")] {
		assert_eq!(
			turn_in_mode(offered, current, "ask").await,
			(
				Ok(Outcome::Prompt(StopReason::EndTurn)),
				vec!["model_reported", "session/prompt", "session/prompt"]
			)
		);
	}
	// In these another model could answer the permission requests.
	for offered in [&["auto"][..], &["auto", "ask"], &[]] {
		assert_eq!(
			turn_in_mode(offered, "auto", "auto").await,
			(Err(TurnError::PermissionModeUnavailable), vec![])
		);
	}
}

#[tokio::test(start_paused = true)]
async fn an_agent_that_ignores_a_cancellation_does_not_hold_the_turn() {
	let (client, agent) = tokio::io::duplex(8192);
	let (stdout, stdin) = split(client);
	let cancel = CancellationToken::new();
	let started = tokio::time::Instant::now();
	let (result, ()) = tokio::join!(
		exchange(
			stdin,
			stdout,
			PathBuf::from("/work"),
			new_prompt(),
			Duration::from_secs(3600),
			cancel.clone(),
			|_| {},
		),
		async {
			let mut agent = Agent::new(agent);
			agent.receive_prompt().await;
			cancel.cancel();
			assert_eq!(agent.receive().await["method"], "session/cancel");
			// The SDK also withdraws the prompt request itself.
			while let Some(line) = agent.requests.next_line().await.unwrap() {
				assert!(line.contains("$/cancel_request"), "{line}");
			}
		}
	);
	assert_eq!(result, Err(TurnError::TimedOut));
	assert_eq!(started.elapsed(), super::CANCEL_GRACE);
}

#[tokio::test]
async fn a_reject_decision_or_no_broker_selects_reject_once() {
	let reject = Arc::new(FixedBroker(
		PermissionDecision::RejectOnce,
		Default::default(),
	));
	for broker in [Some(reject as Arc<dyn crate::PermissionBroker>), None] {
		let outcome =
			permission_outcome(broker, json!({"toolCallId": "run"}), both_options()).await;
		assert_eq!(outcome, json!({"outcome": "selected", "optionId": "no"}));
	}
}

#[tokio::test]
async fn an_allow_decision_without_an_allow_once_option_gives_nothing_broader() {
	let broker = Arc::new(FixedBroker(
		PermissionDecision::AllowOnce,
		Default::default(),
	));
	let outcome = permission_outcome(
		Some(broker),
		json!({"toolCallId": "run"}),
		json!([{"optionId": "always", "name": "Always", "kind": "allow_always"}]),
	)
	.await;
	assert_eq!(outcome, json!({"outcome": "cancelled"}));
}

#[cfg(feature = "process")]
#[tokio::test(start_paused = true)]
async fn a_broker_that_times_out_rejects() {
	let sink = crate::stdio_permissions::StdioPermissions::new(
		std::io::sink(),
		std::time::Instant::now() + Duration::from_secs(3600),
		// Let the broker reject before the five-second exchange deadline.
		Duration::from_secs(1),
	);
	let outcome = permission_outcome(
		Some(Arc::new(sink)),
		json!({"toolCallId": "run", "kind": "execute"}),
		both_options(),
	)
	.await;
	assert_eq!(outcome, json!({"outcome": "selected", "optionId": "no"}));
}

#[tokio::test]
async fn prompt_records_structured_rate_limit_api_key_rejected_and_unknown_reason() {
	for (code, data, expected_error, expected_payload) in [
		(
			super::ErrorCode::INTERNAL_ERROR,
			json!({"reason": "rate_limited", "retryAfterSecs": 45}),
			TurnError::RateLimited {
				retry_after_secs: Some(45),
			},
			json!({"phase": "response", "error": "rate_limited", "retryAfterSecs": 45}),
		),
		(
			super::ErrorCode::INTERNAL_ERROR,
			json!({"errorKind": "rate_limit", "rateLimit": {"retryAfterSecs": 12}}),
			TurnError::RateLimited {
				retry_after_secs: Some(12),
			},
			json!({"phase": "response", "error": "rate_limited", "retryAfterSecs": 12}),
		),
		// Claude reports an ordinary limit with the kind alone.
		(
			super::ErrorCode::INTERNAL_ERROR,
			json!({"errorKind": "rate_limit"}),
			TurnError::RateLimited {
				retry_after_secs: None,
			},
			json!({"phase": "response", "error": "rate_limited", "retryAfterSecs": null}),
		),
		(
			super::ErrorCode::INTERNAL_ERROR,
			json!({"httpStatus": 429}),
			TurnError::RateLimited {
				retry_after_secs: None,
			},
			json!({"phase": "response", "error": "rate_limited", "retryAfterSecs": null}),
		),
		(
			super::ErrorCode::INTERNAL_ERROR,
			json!({"httpStatus": 503, "retryAfterSecs": 30}),
			TurnError::RateLimited {
				retry_after_secs: Some(30),
			},
			json!({"phase": "response", "error": "rate_limited", "retryAfterSecs": 30}),
		),
		// Without a time to come back, the outage is not a throttle.
		(
			super::ErrorCode::INTERNAL_ERROR,
			json!({"httpStatus": 503}),
			TurnError::AdapterReason {
				reason: "service_unavailable".into(),
				resets_at_unix: None,
				retry_after_secs: None,
			},
			json!({"phase": "response", "error": "service_unavailable"}),
		),
		(
			super::ErrorCode::AUTH_REQUIRED,
			json!({"reason": "api_key_rejected"}),
			TurnError::ApiKeyRejected,
			json!({"phase": "response", "error": "api_key_rejected"}),
		),
		(
			super::ErrorCode::INTERNAL_ERROR,
			json!({"reason": "vendor_maintenance", "retryAfterSecs": 90}),
			TurnError::AdapterReason {
				reason: "vendor_maintenance".into(),
				resets_at_unix: None,
				retry_after_secs: Some(90),
			},
			json!({"phase": "response", "error": "vendor_maintenance", "retryAfterSecs": 90}),
		),
	] {
		let (client, agent) = tokio::io::duplex(8192);
		let (stdout, stdin) = split(client);
		let (events, mut observed) = tokio::sync::mpsc::unbounded_channel();
		let (result, ()) = tokio::join!(
			exchange(
				stdin,
				stdout,
				PathBuf::from("/work"),
				new_prompt(),
				Duration::from_secs(5),
				CancellationToken::new(),
				move |event| {
					if let TurnEvent::ExternalAgent(record) = event {
						events.send(record).unwrap();
					}
				},
			),
			async {
				let mut agent = Agent::new(agent);
				let prompt = agent.receive_prompt().await;
				agent
					.send(json!({"jsonrpc": "2.0", "id": prompt["id"], "error": {
						"code": code, "message": "raw provider message", "data": data
					}}))
					.await;
				agent.requests.next_line().await.unwrap();
			}
		);
		assert_eq!(result, Err(expected_error));
		let queued = observed.try_recv().unwrap();
		assert_eq!(queued.payload["phase"], "queued");
		let evidence = observed.try_recv().unwrap();
		assert_eq!(evidence.method, "session/prompt");
		assert_eq!(evidence.payload, expected_payload);
		assert!(observed.try_recv().is_err());
	}
}

#[test]
fn an_adapter_cannot_state_a_host_fact() {
	for error in [
		TurnError::UnsupportedVersion(super::ProtocolVersion::V1),
		TurnError::RestorationUnsupported,
		TurnError::HistoryUnsupported,
		TurnError::ModelUnavailable,
		TurnError::ModelUnconfirmed,
		TurnError::PermissionModeUnavailable,
		TurnError::AuthenticationUnavailable,
		TurnError::InteractiveAuthenticationRequired,
		TurnError::CancelledBeforePrompt,
		TurnError::Disconnected,
		TurnError::TimedOut,
		TurnError::Protocol(super::ErrorCode::INTERNAL_ERROR),
	] {
		let data = json!({"reason": error.reason(), "retryAfterSecs": 5});
		assert_eq!(super::classify_error_data(&data), None, "{data}");
	}
	assert_eq!(
		super::classify_error_data(&json!({"reason": "disconnected", "httpStatus": 429})),
		Some(TurnError::RateLimited {
			retry_after_secs: None
		})
	);
}
