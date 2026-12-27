//! #1606 E2E: post-delivery Ask proof verification, Recipient Decisions,
//! submitter wave reads, Graph View, and Replay (ADR 0212).
//!
//! Every test drives the real worker (`Harness::worker_once`), a local scripted
//! HTTP LLM provider (`StubRouter`), PostgreSQL, and the authenticated HTTP APIs.
//! Dynamic `delivery_ref` UUIDs, Ask `request_id`s, wave IDs, and decision
//! versions are extracted at runtime from the actual host-authored notices and
//! tool responses.

use super::super::conductor_requests::{delivery_refs, quoted_fields, unquoted};
use super::super::{RunPhase, Scenario, call, common, say};
use super::{
	MET_JSON, PAGES_QUEUE, answer_human, extract_messages, item_id_from_text, item_record,
	judge_item_id, ocr_topology, participant_from_text, pending_human_request_matching,
	queue_summary, set_card_node_readable, tick_until_card, tool_names,
};
use aidash_domain::topology::work_queue::delivery::DeliveryView;
use aidash_server::{
	authorization::services::execution::testing::work_queue_evaluation_pass, harness::Harness,
};
use chrono::Utc;
use serde_json::{Value, json};
use std::{
	collections::{BTreeMap, BTreeSet, VecDeque},
	sync::{Arc, Mutex},
};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Runtime notice / tool-result extractors
// ---------------------------------------------------------------------------

fn collect_string_leaves(value: &Value, out: &mut Vec<String>) {
	match value {
		Value::String(s) => {
			if let Ok(nested) = serde_json::from_str::<Value>(s)
				&& (nested.is_object() || nested.is_array())
			{
				collect_string_leaves(&nested, out);
			} else {
				out.push(s.clone());
			}
		}
		Value::Array(items) => {
			for item in items {
				collect_string_leaves(item, out);
			}
		}
		Value::Object(map) => {
			for val in map.values() {
				collect_string_leaves(val, out);
			}
		}
		_ => {}
	}
}

/// Unwrap all `user`-role message text leaves from a provider request body.
/// Native projection wraps team notices in JSON `Envelope` strings, so JSON
/// string leaves must be decoded before scanning line prefixes.
fn user_text_leaves(body: &Value) -> Vec<String> {
	let mut leaves = Vec::new();
	for msg in body["messages"].as_array().into_iter().flatten() {
		if msg["role"] != "user" {
			continue;
		}
		collect_string_leaves(&msg["content"], &mut leaves);
	}
	leaves
}

/// The unique delivery_refs that the `user` notices name, in arrival order.
fn extract_delivery_refs(body: &Value) -> Vec<Uuid> {
	let mut seen = BTreeSet::new();
	user_text_leaves(body)
		.iter()
		.flat_map(|leaf| delivery_refs(leaf))
		.filter(|id| seen.insert(*id))
		.collect()
}

/// Extract unique request IDs from `user` Ask notices in order.
fn extract_request_ids(body: &Value) -> Vec<String> {
	let mut seen = BTreeSet::new();
	let mut ordered = Vec::new();
	for leaf in user_text_leaves(body) {
		for notice in unquoted(&leaf).split("Aidash notice [ask_request]").skip(1) {
			if let Some((_, named)) = notice.split_once(r#""request_id":""#)
				&& let Some((id, _)) = named.split_once('"')
				&& seen.insert(id.to_owned())
			{
				ordered.push(id.to_owned());
			}
		}
	}
	ordered
}

/// Extract the host-assigned wave ID from the submitter's settled wave manifest notice.
fn extract_wave_id(body: &Value, queue: &str) -> Option<String> {
	user_text_leaves(body).iter().find_map(|leaf| {
		let fields = quoted_fields(leaf, "work_queue_wave_settled")?;
		(fields["queue"] == queue).then(|| fields["wave"].as_str().map(str::to_owned))?
	})
}

/// Return unwrapped tool results in chronological order for `tool_name`.
fn tool_results_for(body: &Value, tool_name: &str) -> Vec<Value> {
	let messages = body["messages"].as_array().into_iter().flatten();
	let mut call_names: BTreeMap<String, String> = BTreeMap::new();
	let mut out = Vec::new();
	for msg in messages {
		if msg["role"] == "assistant" {
			for tc in msg["tool_calls"].as_array().into_iter().flatten() {
				if let (Some(id), Some(name)) = (tc["id"].as_str(), tc["function"]["name"].as_str())
				{
					call_names.insert(id.to_owned(), name.to_owned());
				}
			}
			continue;
		}
		if msg["role"] != "tool" {
			continue;
		}
		let raw = match msg["content"].as_str() {
			Some(s) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| Value::String(s.into())),
			None => msg["content"].clone(),
		};
		let provenance_tool = raw["provenance"]["tool"].as_str();
		let matched_by_id = msg["tool_call_id"]
			.as_str()
			.and_then(|id| call_names.get(id))
			.is_some_and(|name| name == tool_name);
		if provenance_tool == Some(tool_name) || matched_by_id {
			let result = raw.get("content").cloned().unwrap_or(raw);
			out.push(super::super::receipt(&result));
		}
	}
	out
}

fn is_refusal_result(result: &Value) -> bool {
	result["status"] == "refused"
		|| result["status"] == "error"
		|| result.get("error").is_some()
		|| result.is_string()
}

#[test]
fn runtime_extractors_decode_enveloped_notices_and_tool_results() {
	let ref_1 = Uuid::new_v4();
	let ref_2 = Uuid::new_v4();
	let asked = |request: &str, delivery: Uuid| {
		format!(
			"Aidash notice [ask_request]: An Ask.\nQuoted from the Node's records:\n> {{\"request_id\":\"{request}\"}}\n\nAidash notice [result_reference]: The result that follows has delivery_ref {delivery}."
		)
	};
	let body = json!({
		"messages": [
			{
				"role": "user",
				"content": json!({
					"source": "user",
					"content": format!(
						"{}\n\nCheck page.\n\nAidash notice [work_queue_wave_settled]: A wave.\nQuoted from the Node's records:\n> {{\"queue\":\"pages\",\"wave\":\"ocr-batch-1\"}}",
						asked("req-aaa", ref_1)
					)
				}).to_string()
			},
			{
				"role": "user",
				"content": json!({
					"source": "user",
					"content": format!("{}\n\n{}", asked("req-bbb", ref_2), asked("req-aaa", ref_2))
				}).to_string()
			},
			{
				"role": "assistant",
				"tool_calls": [{
					"id": "call-1",
					"type": "function",
					"function": {"name": "queue_delivery_read", "arguments": "{}"}
				}]
			},
			{
				"role": "tool",
				"tool_call_id": "call-1",
				"content": json!({
					"source": "tool",
					"provenance": {"tool": "queue_delivery_read", "invocation": "call-1"},
					"content": {"delivery_ref": ref_1.to_string(), "version": 0, "state": "undecided"}
				}).to_string()
			}
		]
	});
	assert_eq!(extract_delivery_refs(&body), vec![ref_1, ref_2]);
	assert_eq!(extract_request_ids(&body), vec!["req-aaa", "req-bbb"]);
	assert_eq!(
		extract_wave_id(&body, "pages").as_deref(),
		Some("ocr-batch-1")
	);
	let reads = tool_results_for(&body, "queue_delivery_read");
	assert_eq!(reads.len(), 1);
	assert_eq!(reads[0]["version"], 0);
}

// ---------------------------------------------------------------------------
// Shared verification helpers
// ---------------------------------------------------------------------------

async fn tick_until_eval_pred<F, Fut>(s: &Scenario, what: &str, max_ticks: usize, mut done: F)
where
	F: FnMut() -> Fut,
	Fut: std::future::Future<Output = bool>,
{
	let worker = Harness {
		federation: s.runtime.clone(),
	};
	for _ in 0..max_ticks {
		if done().await {
			return;
		}
		if !Box::pin(worker.worker_once()).await.unwrap() {
			Box::pin(work_queue_evaluation_pass(&s.runtime, Utc::now()))
				.await
				.unwrap();
			tokio::time::sleep(std::time::Duration::from_millis(200)).await;
		}
	}
	panic!("never reached: {what}; card={}", s.card().await);
}

fn decode_deliveries(item: &Value) -> Vec<DeliveryView> {
	let raw = item
		.get("deliveries")
		.filter(|v| !v.is_null())
		.unwrap_or_else(|| panic!("missing deliveries on item: {item}"));
	let parsed: Vec<DeliveryView> =
		serde_json::from_value(raw.clone()).expect("deliveries must deserialize as DeliveryView[]");
	let round_tripped = serde_json::to_value(&parsed).expect("DeliveryView serializes");
	let reparsed: Vec<DeliveryView> =
		serde_json::from_value(round_tripped).expect("DeliveryView round-trips");
	assert_eq!(parsed, reparsed);
	assert!(
		!format!("{parsed:?}").is_empty(),
		"DeliveryView implements Debug"
	);
	let _ = parsed.clone();
	parsed
}

fn find_delivery<'a>(item: &'a Value, recipient: &str) -> &'a Value {
	item["deliveries"]
		.as_array()
		.and_then(|ds| ds.iter().find(|d| d["recipient"] == recipient))
		.unwrap_or_else(|| panic!("missing delivery for {recipient} in {item}"))
}

fn assert_wave_summary_counts(
	wave_res: &Value,
	expected_completed: u64,
	expected_deliveries: u64,
	expected_accepted: u64,
	expected_held: u64,
	expected_rejected: u64,
) {
	assert_eq!(wave_res["queue"], PAGES_QUEUE, "{wave_res}");
	assert_eq!(wave_res["completed"], expected_completed, "{wave_res}");
	let counts = &wave_res["counts"];
	assert_eq!(counts["deliveries"], expected_deliveries, "{wave_res}");
	assert_eq!(counts["accepted"], expected_accepted, "{wave_res}");
	assert_eq!(counts["on_hold"], expected_held, "{wave_res}");
	assert_eq!(counts["rejected"], expected_rejected, "{wave_res}");
}

// ---------------------------------------------------------------------------
// 1. Scripted OCR: multiple Asks, stale address refusal, hold -> stale version -> accept, wave read
// ---------------------------------------------------------------------------

#[derive(Default)]
struct OcrDeliveryState {
	conductor: VecDeque<Value>,
	conductor_calls: u32,
	conductor_tools: Vec<Vec<String>>,
	item_judge_calls: BTreeMap<String, u32>,
	item_turns: BTreeMap<(String, String), usize>,
	seen_item_prompts: BTreeMap<(String, String), Vec<String>>,
	seen_item_tools: BTreeMap<(String, String), Vec<Vec<String>>>,
	stale_request_ids: BTreeMap<String, String>,
	current_request_ids: BTreeMap<String, String>,
	stale_ask_refusal_results: BTreeMap<String, Value>,
	feeder_turn: usize,
	feeder_tools: Vec<Vec<String>>,
	feeder_wave_reads: Vec<Value>,
	wave_id: Option<String>,
	collector_turn: usize,
	collector_tools: Vec<Vec<String>>,
	ref_p2: Option<Uuid>,
	ref_p1: Option<Uuid>,
	read_p2: Option<Value>,
	read_p1: Option<Value>,
	p2_v0: Option<u64>,
	p2_v1: Option<u64>,
	p1_v0: Option<u64>,
	p1_v1: Option<u64>,
	stale_decide_refusal: Option<Value>,
	reread_p1_after_conflict: Option<Value>,
	accept_p1: Option<Value>,
	accept_p2: Option<Value>,
}

#[rstest::rstest]
#[tokio::test]
async fn ocr_delivery_verification_proves_current_ask_and_settles_hold_to_accept(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let doc = ocr_topology();
	let state = Arc::new(Mutex::new(OcrDeliveryState {
		conductor: VecDeque::from([
			call(
				"goal_propose",
				json!({"goal": "Transcribe, verify two Asks per page, and confirm Collector acceptance."}),
			),
			call("topology_apply", json!({"document": doc.to_string()})),
			call(
				"work_handoff",
				json!({"instruction": "Process page-1 and page-2 with double review and delivery verification."}),
			),
			call(
				"human_request",
				json!({"kind": "QUESTION", "prompt": "Hold Conductor until collector accepts both pages."}),
			),
		]),
		..Default::default()
	}));

	let scenario = Scenario::open(&fixture, false, Vec::new()).await;
	let known = ["feeder", "reader", "reviewer", "collector"]
		.map(String::from)
		.to_vec();
	let router_state = state.clone();
	scenario.respond_with(move |body| {
		let tools = tool_names(body);
		let (messages_text, last_user_text) = extract_messages(body);
		let mut st = router_state.lock().unwrap();

		if tools.is_empty() && messages_text.contains("You judge whether a task") {
			if let Some(item_id) = judge_item_id(&last_user_text) {
				*st.item_judge_calls.entry(item_id).or_default() += 1;
			}
			return Some(say(MET_JSON));
		}

		if tools.iter().any(|name| name == "goal_propose") {
			st.conductor_calls += 1;
			st.conductor_tools.push(tools);
			if let Some(next) = st.conductor.pop_front() {
				return Some(next);
			}
			if st.conductor_calls == 5 {
				let wave = st
					.wave_id
					.clone()
					.expect("wave_id extracted from feeder manifest");
				return Some(call(
					"queue_wave_read",
					json!({"queue": PAGES_QUEUE, "wave": wave}),
				));
			}
			return Some(say("Both verified OCR pages accepted and wave confirmed."));
		}

		let participant = participant_from_text(&messages_text, &known)?;
		match participant.as_str() {
			"reader" | "reviewer" => {
				let item_id = item_id_from_text(&messages_text)?;
				let key = (participant.clone(), item_id.clone());
				let turn = {
					let entry = st.item_turns.entry(key.clone()).or_default();
					*entry += 1;
					*entry
				};
				st.seen_item_prompts
					.entry(key.clone())
					.or_default()
					.push(messages_text);
				st.seen_item_tools.entry(key).or_default().push(tools);

				if participant == "reader" {
					let total = if item_id == "page-1" { 100 } else { 200 };
					let label = if item_id == "page-1" {
						"Page 1"
					} else {
						"Page 2"
					};
					return match turn {
						1 => Some(call(
							"ask",
							json!({
								"thread": "review",
								"to": "reviewer",
								"content": format!("Verify {item_id} initial total {total}.")
							}),
						)),
						2 => Some(call(
							"ask",
							json!({
								"thread": "review",
								"to": "reviewer",
								"content": format!("Re-verify {item_id} line total {total}.")
							}),
						)),
						_ => Some(call(
							"pass",
							json!({"content": format!("{label} reviewed output.")}),
						)),
					};
				}

				// Reviewer: page-1 parks on Turn 1 so page-2 completes first;
				// both items try the closed Ask #1 address on Ask #2 before answering Ask #2.
				let req_ids = extract_request_ids(body);
				if item_id == "page-1" {
					return match turn {
						1 => Some(call(
							"human_request",
							json!({"kind": "QUESTION", "prompt": "Hold page-1 review until page-2 is held."}),
						)),
						2 => {
							let req_1 = req_ids.last().cloned().expect("page-1 ask 1 request_id");
							st.stale_request_ids.insert(item_id, req_1.clone());
							Some(call(
								"work_return",
								json!({"request_id": req_1, "content": "Page-1 first check (100)."}),
							))
						}
						3 => {
							let stale = st.stale_request_ids[&item_id].clone();
							let latest = req_ids.last().cloned().expect("page-1 ask 2 request_id");
							assert_ne!(stale, latest, "second Ask must issue a new request_id");
							st.current_request_ids.insert(item_id, latest);
							Some(call(
								"work_return",
								json!({"request_id": stale, "content": "Stale reply to closed ask 1."}),
							))
						}
						_ => {
							if let Some(res) = tool_results_for(body, "work_return").last() {
								st.stale_ask_refusal_results
									.insert(item_id.clone(), res.clone());
							}
							let current = st.current_request_ids[&item_id].clone();
							Some(call(
								"work_return",
								json!({"request_id": current, "content": "Page-1 final check approved (100)."}),
							))
						}
					};
				}

				// page-2 reviewer
				match turn {
					1 => {
						let req_1 = req_ids.last().cloned().expect("page-2 ask 1 request_id");
						st.stale_request_ids.insert(item_id, req_1.clone());
						Some(call(
							"work_return",
							json!({"request_id": req_1, "content": "Page-2 first check (200)."}),
						))
					}
					2 => {
						let stale = st.stale_request_ids[&item_id].clone();
						let latest = req_ids.last().cloned().expect("page-2 ask 2 request_id");
						assert_ne!(stale, latest, "second Ask must issue a new request_id");
						st.current_request_ids.insert(item_id, latest);
						Some(call(
							"work_return",
							json!({"request_id": stale, "content": "Stale reply to closed ask 1."}),
						))
					}
					_ => {
						if let Some(res) = tool_results_for(body, "work_return").last() {
							st.stale_ask_refusal_results
								.insert(item_id.clone(), res.clone());
						}
						let current = st.current_request_ids[&item_id].clone();
						Some(call(
							"work_return",
							json!({"request_id": current, "content": "Page-2 final check approved (200)."}),
						))
					}
				}
			}
			"feeder" => {
				if st.feeder_turn == 0 {
					let enqueue = body["tools"]
						.as_array()
						.unwrap()
						.iter()
						.map(|tool| &tool["function"])
						.find(|function| function["name"] == "queue_enqueue")
						.expect("the Feeder receives queue_enqueue");
					let description = enqueue["description"].as_str().unwrap();
					assert!(description.contains("final=false (default)"));
					assert!(description.contains("final=true"));
					assert!(description.contains("Other notices can wake you sooner"));
					assert!(description.contains("host-assigned wave ID for queue_wave_read"));
					assert!(enqueue["parameters"]["properties"].get("final").is_some());
				}
				st.feeder_turn += 1;
				let turn = st.feeder_turn;
				st.feeder_tools.push(tools);
				match turn {
					1 => Some(call(
						"queue_enqueue",
						json!({
							"queue": PAGES_QUEUE,
							"wave": "ocr-batch",
							"final": true,
							"items": [
								{"item_id": "page-1", "instruction": "Read page 1 total 100."},
								{"item_id": "page-2", "instruction": "Read page 2 total 200."}
							]
						}),
					)),
					// A hold on page 2 can wake the submitter while page 1
					// is still running. The manifest follows terminal settlement.
					2 => Some(call(
						"human_request",
						json!({"kind": "QUESTION", "prompt": "Hold feeder until collector holds both pages."}),
					)),
					3 => {
						let wave = extract_wave_id(body, PAGES_QUEUE)
							.expect("both items settled before this wave lookup");
						assert_ne!(wave, "ocr-batch", "wave must be host-generated");
						st.wave_id = Some(wave.clone());
						Some(call(
							"queue_wave_read",
							json!({"queue": PAGES_QUEUE, "wave": wave}),
						))
					}
					4 => {
						let res = tool_results_for(body, "queue_wave_read")
							.last()
							.cloned()
							.expect("feeder first queue_wave_read result");
						st.feeder_wave_reads.push(res);
						Some(call(
							"human_request",
							json!({"kind": "QUESTION", "prompt": "Hold feeder until collector accepts both pages."}),
						))
					}
					5 => {
						let wave = st.wave_id.clone().expect("wave id");
						Some(call(
							"queue_wave_read",
							json!({"queue": PAGES_QUEUE, "wave": wave, "recipients": ["collector"]}),
						))
					}
					_ => {
						let res = tool_results_for(body, "queue_wave_read")
							.last()
							.cloned()
							.expect("feeder second queue_wave_read result");
						st.feeder_wave_reads.push(res);
						Some(say(
							"Feeder confirmed holds and final acceptances for wave.",
						))
					}
				}
			}
			"collector" => {
				st.collector_turn += 1;
				let turn = st.collector_turn;
				st.collector_tools.push(tools);
				let refs = extract_delivery_refs(body);
				let reads = tool_results_for(body, "queue_delivery_read");
				let decides = tool_results_for(body, "queue_delivery_decide");
				match turn {
					1 => {
						let ref_p2 = *refs
							.first()
							.expect("page-2 notice must carry delivery_ref: <UUID>");
						st.ref_p2 = Some(ref_p2);
						Some(call(
							"queue_delivery_read",
							json!({"delivery_ref": ref_p2.to_string()}),
						))
					}
					2 => {
						let read_p2 = reads
							.last()
							.cloned()
							.expect("queue_delivery_read for page-2");
						let v0 = read_p2["version"].as_u64().expect("page-2 initial version");
						st.p2_v0 = Some(v0);
						st.read_p2 = Some(read_p2);
						let ref_p2 = st.ref_p2.unwrap();
						Some(call(
							"queue_delivery_decide",
							json!({
								"delivery_ref": ref_p2.to_string(),
								"expected_version": v0,
								"decision": "hold",
								"reason": "unconfirmed_reply",
								"explanation": "Holding page-2 until page-1 arrives."
							}),
						))
					}
					3 => {
						let decide_p2 = decides.last().cloned().expect("hold decision for page-2");
						assert_eq!(decide_p2["state"], "on_hold", "{decide_p2}");
						st.p2_v1 =
							Some(decide_p2["version"].as_u64().expect("page-2 held version"));
						Some(call(
							"human_request",
							json!({"kind": "QUESTION", "prompt": "Hold collector after page-2 is held."}),
						))
					}
					4 => {
						let ref_p2 = st.ref_p2.unwrap();
						let ref_p1 = refs
							.iter()
							.copied()
							.find(|id| *id != ref_p2)
							.expect("page-1 notice must carry a distinct delivery_ref: <UUID>");
						st.ref_p1 = Some(ref_p1);
						Some(call(
							"queue_delivery_read",
							json!({"delivery_ref": ref_p1.to_string()}),
						))
					}
					5 => {
						let read_p1 = reads
							.last()
							.cloned()
							.expect("queue_delivery_read for page-1");
						let v0 = read_p1["version"].as_u64().expect("page-1 initial version");
						st.p1_v0 = Some(v0);
						st.read_p1 = Some(read_p1);
						let ref_p1 = st.ref_p1.unwrap();
						Some(call(
							"queue_delivery_decide",
							json!({
								"delivery_ref": ref_p1.to_string(),
								"expected_version": v0,
								"decision": "hold",
								"reason": "human_review",
								"explanation": "Holding page-1 while submitter checks wave counts."
							}),
						))
					}
					6 => {
						let decide_p1 = decides.last().cloned().expect("hold decision for page-1");
						assert_eq!(decide_p1["state"], "on_hold", "{decide_p1}");
						st.p1_v1 =
							Some(decide_p1["version"].as_u64().expect("page-1 held version"));
						Some(call(
							"human_request",
							json!({"kind": "QUESTION", "prompt": "Hold collector while both pages are on_hold."}),
						))
					}
					7 => {
						// Attempt stale expected_version before re-reading and accepting.
						let ref_p1 = st.ref_p1.unwrap();
						let stale_v = st.p1_v0.unwrap();
						Some(call(
							"queue_delivery_decide",
							json!({
								"delivery_ref": ref_p1.to_string(),
								"expected_version": stale_v,
								"decision": "accept"
							}),
						))
					}
					8 => {
						st.stale_decide_refusal = decides.last().cloned();
						let ref_p1 = st.ref_p1.unwrap();
						Some(call(
							"queue_delivery_read",
							json!({"delivery_ref": ref_p1.to_string()}),
						))
					}
					9 => {
						let reread = reads
							.last()
							.cloned()
							.expect("re-read page-1 after conflict");
						st.reread_p1_after_conflict = Some(reread.clone());
						let cur_v = reread["version"].as_u64().expect("current version");
						let ref_p1 = st.ref_p1.unwrap();
						Some(call(
							"queue_delivery_decide",
							json!({
								"delivery_ref": ref_p1.to_string(),
								"expected_version": cur_v,
								"decision": "accept",
								"explanation": "Confirmed page-1 Ask proof."
							}),
						))
					}
					10 => {
						st.accept_p1 = decides.last().cloned();
						let ref_p2 = st.ref_p2.unwrap();
						let p2_v1 = st.p2_v1.unwrap();
						Some(call(
							"queue_delivery_decide",
							json!({
								"delivery_ref": ref_p2.to_string(),
								"expected_version": p2_v1,
								"decision": "accept",
								"explanation": "Confirmed page-2 Ask proof."
							}),
						))
					}
					_ => {
						st.accept_p2 = decides.last().cloned();
						Some(call(
							"work_return",
							json!({"content": "Accepted both verified OCR pages."}),
						))
					}
				}
			}
			_ => None,
		}
	});

	// Step 1: page-2 completes, collector reads Ask proof and holds page-2.
	tick_until_eval_pred(
		&scenario,
		"collector held page-2 and page-1 reviewer parked",
		350,
		|| async {
			pending_human_request_matching(&scenario, "Hold collector after page-2 is held.")
				.await
				.is_some() && pending_human_request_matching(
				&scenario,
				"Hold page-1 review until page-2 is held.",
			)
			.await
			.is_some()
		},
	)
	.await;

	let mid_card = scenario.card().await;
	let mid_p2 = item_record(&mid_card, PAGES_QUEUE, "page-2");
	assert_eq!(mid_p2["status"], "completed", "{mid_p2}");
	let _ = decode_deliveries(mid_p2);
	let mid_p2_del = find_delivery(mid_p2, "collector");
	assert_eq!(mid_p2_del["state"], "on_hold", "{mid_p2_del}");
	assert_eq!(mid_p2_del["reason"], "unconfirmed_reply", "{mid_p2_del}");
	assert_eq!(mid_p2_del["evidence"], "verified", "{mid_p2_del}");
	{
		let guard = state.lock().unwrap();
		let ref_p2 = guard.ref_p2.unwrap().to_string();
		assert!(
			!mid_card.to_string().contains(&ref_p2),
			"Graph Card must not expose delivery_ref UUIDs: {mid_card}"
		);
	}

	// Step 2: release page-1 reviewer, wait for page-1 completion, then wake collector.
	let rev_hold =
		pending_human_request_matching(&scenario, "Hold page-1 review until page-2 is held.")
			.await
			.unwrap();
	answer_human(&scenario, rev_hold, "Proceed").await;
	tick_until_card(&scenario, "both OCR items completed", 350, |c| {
		let q = queue_summary(c, PAGES_QUEUE);
		q["completed"] == 2 && q["running"] == 0
	})
	.await;
	let coll_hold_1 =
		pending_human_request_matching(&scenario, "Hold collector after page-2 is held.")
			.await
			.unwrap();
	answer_human(&scenario, coll_hold_1, "Inspect page-1").await;

	tick_until_eval_pred(
		&scenario,
		"collector held page-1 and feeder received manifest",
		350,
		|| async {
			pending_human_request_matching(
				&scenario,
				"Hold collector while both pages are on_hold.",
			)
			.await
			.is_some() && pending_human_request_matching(
				&scenario,
				"Hold feeder until collector holds both pages.",
			)
			.await
			.is_some()
		},
	)
	.await;

	// Step 3: feeder inspects wave while BOTH pages are held (2 holds, 0 accepted).
	let feeder_hold_1 =
		pending_human_request_matching(&scenario, "Hold feeder until collector holds both pages.")
			.await
			.unwrap();
	answer_human(&scenario, feeder_hold_1, "Read wave").await;
	tick_until_eval_pred(
		&scenario,
		"feeder observed 2 holds via queue_wave_read",
		250,
		|| async {
			pending_human_request_matching(
				&scenario,
				"Hold feeder until collector accepts both pages.",
			)
			.await
			.is_some()
		},
	)
	.await;

	// Step 4: release collector to test stale expected_version conflict, re-read, and accept both.
	let coll_hold_2 =
		pending_human_request_matching(&scenario, "Hold collector while both pages are on_hold.")
			.await
			.unwrap();
	answer_human(&scenario, coll_hold_2, "Resolve holds").await;
	tick_until_eval_pred(
		&scenario,
		"collector accepted both deliveries",
		250,
		|| async {
			let guard = state.lock().unwrap();
			guard.accept_p1.is_some() && guard.accept_p2.is_some()
		},
	)
	.await;

	// Step 5: feeder re-reads wave (2 accepted, 0 holds), then Conductor finishes.
	let feeder_hold_2 = pending_human_request_matching(
		&scenario,
		"Hold feeder until collector accepts both pages.",
	)
	.await
	.unwrap();
	answer_human(&scenario, feeder_hold_2, "Verify accepted counts").await;
	tick_until_eval_pred(&scenario, "feeder finished wave checks", 200, || async {
		state.lock().unwrap().feeder_wave_reads.len() >= 2
	})
	.await;

	tick_until_eval_pred(
		&scenario,
		"Conductor received collector return",
		200,
		|| async {
			pending_human_request_matching(
				&scenario,
				"Hold Conductor until collector accepts both pages.",
			)
			.await
			.is_some()
		},
	)
	.await;
	let cond_hold = pending_human_request_matching(
		&scenario,
		"Hold Conductor until collector accepts both pages.",
	)
	.await
	.unwrap();
	answer_human(&scenario, cond_hold, "Read wave and finish").await;
	let completed = scenario.until(RunPhase::Completed).await;
	assert!(
		completed.causes.current_wait.is_none(),
		"{:?}",
		completed.causes
	);

	// -----------------------------------------------------------------------
	// Final assertions across wire contracts, DB state, Graph Card & Replay
	// -----------------------------------------------------------------------
	let final_card = scenario.card().await;
	let q = queue_summary(&final_card, PAGES_QUEUE);
	assert_eq!(q["total"], 2, "{q}");
	assert_eq!(q["completed"], 2, "{q}");

	for id in ["page-1", "page-2"] {
		let item = item_record(&final_card, PAGES_QUEUE, id);
		let _ = decode_deliveries(item);
		let del = find_delivery(item, "collector");
		assert_eq!(del["state"], "accepted", "{item}");
		assert_eq!(del["evidence"], "verified", "{item}");
		let ops: Vec<&str> = item["history"]
			.as_array()
			.unwrap()
			.iter()
			.filter_map(|e| e["operation"].as_str())
			.collect();
		assert_eq!(
			ops.iter().filter(|op| **op == "deliver").count(),
			1,
			"deciding on deliveries must never repeat delivery: {item}"
		);
	}

	// The model sees both a Run input and a Thread preview of that input.
	// Only the durable recipient ledger establishes the number of deliveries.
	let notices = super::super::topology::member_inputs(&scenario, "collector").await;
	let updates = super::super::topology::member_inputs(&scenario, "feeder").await;
	let guard = state.lock().unwrap();
	assert_eq!(guard.item_judge_calls.get("page-1").copied(), Some(1));
	assert_eq!(guard.item_judge_calls.get("page-2").copied(), Some(1));

	let ref_p1 = guard.ref_p1.unwrap().to_string();
	let ref_p2 = guard.ref_p2.unwrap().to_string();
	assert_ne!(ref_p1, ref_p2);
	let wave_id = guard.wave_id.as_ref().unwrap();

	// 1) Stale Ask address refusal + second Ask accepted on both pages.
	for id in ["page-1", "page-2"] {
		let refusal = &guard.stale_ask_refusal_results[id];
		assert!(
			refusal.get("sent") != Some(&json!(true)),
			"stale Ask return must be refused for {id}: {refusal}"
		);
		let reader_prompts = &guard.seen_item_prompts[&("reader".into(), id.into())];
		let last_reader = reader_prompts.last().unwrap();
		assert!(
			!last_reader.contains("Stale reply to closed ask 1."),
			"stale reply leaked to {id} reader: {last_reader}"
		);
		let expected_ok = if id == "page-1" {
			"Page-1 final check approved (100)."
		} else {
			"Page-2 final check approved (200)."
		};
		assert!(
			last_reader.contains(expected_ok),
			"current Ask reply missing on {id}: {last_reader}"
		);
	}

	// 2) queue_delivery_read proof shape (2 distinct Ask seqs, responder=reviewer, method=work_return).
	for (id, read, expected_ref) in [
		("page-1", guard.read_p1.as_ref().unwrap(), &ref_p1),
		("page-2", guard.read_p2.as_ref().unwrap(), &ref_p2),
	] {
		assert_eq!(read["delivery_ref"], *expected_ref, "{read}");
		assert_eq!(read["queue"], PAGES_QUEUE, "{read}");
		assert_eq!(read["wave"], *wave_id, "{read}");
		assert_eq!(read["item_id"], id, "{read}");
		assert_eq!(read["recipient"], "collector", "{read}");
		assert_eq!(read["state"], "undecided", "{read}");
		assert_eq!(read["evidence"]["status"], "verified", "{read}");
		let replies = read["evidence"]["replies"].as_array().expect("replies");
		assert_eq!(replies.len(), 2, "expected 2 Ask replies for {id}: {read}");
		let seq_1 = replies[0]["ask"].as_u64().expect("positive integer seq");
		let seq_2 = replies[1]["ask"].as_u64().expect("positive integer seq");
		assert!(seq_1 > 0 && seq_2 > seq_1, "{replies:?}");
		for reply in replies {
			assert_eq!(reply["responder"], "reviewer", "{reply}");
			assert_eq!(reply["method"], "work_return", "{reply}");
		}
		assert!(
			!read.to_string().contains("final check approved"),
			"delivery read must not leak raw reply text: {read}"
		);
	}

	// 3) Stale expected_version conflict left state/version intact, then accept incremented once.
	let conflict = guard.stale_decide_refusal.as_ref().unwrap();
	assert!(
		is_refusal_result(conflict) || conflict.get("version").is_none(),
		"stale expected_version must be refused: {conflict}"
	);
	let reread = guard.reread_p1_after_conflict.as_ref().unwrap();
	assert_eq!(reread["state"], "on_hold", "{reread}");
	assert_eq!(reread["version"], guard.p1_v1.unwrap(), "{reread}");
	let accept_p1 = guard.accept_p1.as_ref().unwrap();
	assert_eq!(accept_p1["state"], "accepted", "{accept_p1}");
	assert_eq!(
		accept_p1["version"].as_u64(),
		Some(guard.p1_v1.unwrap() + 1),
		"{accept_p1}"
	);
	let accept_p2 = guard.accept_p2.as_ref().unwrap();
	assert_eq!(accept_p2["state"], "accepted", "{accept_p2}");
	assert_eq!(
		accept_p2["version"].as_u64(),
		Some(guard.p2_v1.unwrap() + 1),
		"{accept_p2}"
	);

	// 4) Submitter wave reads: first 2 holds / 0 accepted, then 0 holds / 2 accepted, no raw Ask evidence.
	assert_eq!(guard.feeder_wave_reads.len(), 2);
	let wave_held = &guard.feeder_wave_reads[0];
	assert_eq!(wave_held["wave"], *wave_id, "{wave_held}");
	assert_wave_summary_counts(wave_held, 2, 2, 0, 2, 0);
	let wave_accepted = &guard.feeder_wave_reads[1];
	assert_eq!(wave_accepted["wave"], *wave_id, "{wave_accepted}");
	assert_wave_summary_counts(wave_accepted, 2, 2, 2, 0, 0);
	for wave_view in [wave_held, wave_accepted] {
		let raw = wave_view.to_string();
		assert!(!raw.contains(&ref_p1), "wave read leaks ref_p1: {raw}");
		assert!(!raw.contains(&ref_p2), "wave read leaks ref_p2: {raw}");
		assert!(
			!raw.contains("\"replies\""),
			"wave read must not expose raw Ask evidence: {raw}"
		);
		assert!(
			!raw.contains("final check approved"),
			"wave read must not expose private replies: {raw}"
		);
	}

	// 5) Conductor wave read also sees 2 accepted.
	let cond_wave = super::conductor_tool_results(&completed, "queue_wave_read");
	assert_eq!(cond_wave.len(), 1, "{cond_wave:?}");
	assert_wave_summary_counts(&cond_wave[0], 2, 2, 2, 0, 0);

	// 6) Role tool boundaries and single delivery notice per page.
	assert!(
		guard
			.conductor_tools
			.iter()
			.all(|offered| offered.contains(&"queue_wave_read".to_owned())),
		"Conductor must be offered queue_wave_read: {:?}",
		guard.conductor_tools
	);
	assert!(
		guard
			.feeder_tools
			.iter()
			.all(|offered| offered.contains(&"queue_wave_read".to_owned())
				&& !offered.contains(&"queue_delivery_decide".to_owned())),
		"Feeder tool exposure mismatch: {:?}",
		guard.feeder_tools
	);
	assert!(
		guard.collector_tools.iter().all(|offered| offered
			.contains(&"queue_delivery_read".to_owned())
			&& offered.contains(&"queue_delivery_decide".to_owned())),
		"Collector must be offered delivery tools: {:?}",
		guard.collector_tools
	);
	for (item_id, reference) in [("page-1", &ref_p1), ("page-2", &ref_p2)] {
		let header = format!("has delivery_ref {reference}.");
		assert_eq!(
			notices
				.iter()
				.filter(|notice| notice.contains(&header))
				.count(),
			1,
			"{item_id} must reach the collector exactly once"
		);
		let decisions = updates
			.iter()
			.filter_map(|notice| {
				let record = quoted_fields(notice, "work_queue_decision")?;
				(record["item_id"] == item_id)
					.then(|| (record["state"].clone(), record["version"].clone()))
			})
			.collect::<Vec<_>>();
		assert_eq!(
			decisions,
			[(json!("on_hold"), json!(1)), (json!("accepted"), json!(2))],
			"{item_id} notifies the submitter once per change"
		);
	}
	for item_id in ["page-1", "page-2"] {
		for seat in ["reader", "reviewer"] {
			for offered in &guard.seen_item_tools[&(seat.into(), item_id.into())] {
				for forbidden in [
					"queue_delivery_read",
					"queue_delivery_decide",
					"queue_wave_read",
				] {
					assert!(
						!offered.contains(&forbidden.to_owned()),
						"{seat} on {item_id} must not see {forbidden}: {offered:?}"
					);
				}
			}
		}
	}
	assert!(
		!final_card.to_string().contains(&ref_p1) && !final_card.to_string().contains(&ref_p2),
		"Graph Card must never leak delivery_ref UUIDs"
	);
}

// ---------------------------------------------------------------------------
// 2. Host Return vs absent Ask (quoted ID ignored), correction, access & Replay
// ---------------------------------------------------------------------------

#[derive(Default)]
struct EvidenceAndAccessState {
	conductor: VecDeque<Value>,
	item_turns: BTreeMap<(String, String), usize>,
	item_judge_calls: BTreeMap<String, u32>,
	feeder_turn: usize,
	feeder_unauthorized_read: Option<Value>,
	feeder_wave_read: Option<Value>,
	wave_id: Option<String>,
	collector_turn: usize,
	reads_by_ref: BTreeMap<Uuid, Value>,
	ref_host_ask: Option<Uuid>,
	ref_no_ask: Option<Uuid>,
	v_host_0: Option<u64>,
	v_host_1: Option<u64>,
	v_no_ask_0: Option<u64>,
	reject_correction: Option<Value>,
	missing_ref_read: Option<Value>,
}

#[rstest::rstest]
#[tokio::test]
async fn delivery_verification_distinguishes_host_return_absent_ask_correction_and_access(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (runtime, _, _) = fixture.runtime.parts();
	let scenario = Scenario::open_on(
		runtime,
		fixture.application.clone(),
		false,
		true, // node_readable = true initially so Bob can check Graph View before revocation
		false,
		Vec::new(),
		super::super::Start::Design,
	)
	.await;

	let doc = ocr_topology();
	let state = Arc::new(Mutex::new(EvidenceAndAccessState {
		conductor: VecDeque::from([
			call(
				"goal_propose",
				json!({"goal": "Verify Host Return, absent Ask, correction, and access control."}),
			),
			call("topology_apply", json!({"document": doc.to_string()})),
			call(
				"work_handoff",
				json!({"instruction": "Run host-ask and no-ask items."}),
			),
			say("Evidence and correction checks complete."),
		]),
		..Default::default()
	}));

	let known = ["feeder", "reader", "reviewer", "collector"]
		.map(String::from)
		.to_vec();
	let router_state = state.clone();
	scenario.respond_with(move |body| {
		let tools = tool_names(body);
		let (messages_text, last_user_text) = extract_messages(body);
		let mut st = router_state.lock().unwrap();

		if tools.is_empty() && messages_text.contains("You judge whether a task") {
			if let Some(item_id) = judge_item_id(&last_user_text) {
				*st.item_judge_calls.entry(item_id).or_default() += 1;
			}
			return Some(say(MET_JSON));
		}

		if tools.iter().any(|name| name == "goal_propose") {
			return st.conductor.pop_front();
		}

		let participant = participant_from_text(&messages_text, &known)?;
		match participant.as_str() {
			"reader" | "reviewer" => {
				let item_id = item_id_from_text(&messages_text)?;
				let key = (participant.clone(), item_id.clone());
				let turn = {
					let entry = st.item_turns.entry(key).or_default();
					*entry += 1;
					*entry
				};
				if item_id == "host-ask" {
					return match (participant.as_str(), turn) {
						("reader", 1) => Some(call(
							"ask",
							json!({
								"thread": "review",
								"to": "reviewer",
								"content": "Check line seven via Host Return."
							}),
						)),
						("reader", _) => Some(call(
							"pass",
							json!({"content": "Host-ask output verified."}),
						)),
						// Reviewer finishes with plain text (no work_return), producing a Host Return.
						("reviewer", _) => Some(say("Line seven matches via Host Return.")),
						_ => None,
					};
				}
				// `no-ask`: reader skips Ask and quotes a fake request_id inside its pass text.
				Some(call(
					"pass",
					json!({"content": "No-ask output quoting fake [request_id: req-0000000000000000]."}),
				))
			}
			"feeder" => {
				st.feeder_turn += 1;
				let turn = st.feeder_turn;
				match turn {
					1 => Some(call(
						"queue_enqueue",
						json!({
							"queue": PAGES_QUEUE,
							"wave": "evidence-wave",
							"final": true,
							"items": [
								{"item_id": "host-ask", "instruction": "Ask reviewer without work_return."},
								{"item_id": "no-ask", "instruction": "Pass directly without Ask."}
							]
						}),
					)),
					2 => {
						st.wave_id = extract_wave_id(body, PAGES_QUEUE);
						Some(call(
							"human_request",
							json!({"kind": "QUESTION", "prompt": "Hold feeder until collector finishes correction."}),
						))
					}
					3 => {
						// Submitter possessing collector's delivery_ref still has no authority to read it.
						let stolen_ref = st.ref_host_ask.expect("host-ask delivery_ref captured");
						Some(call(
							"queue_delivery_read",
							json!({"delivery_ref": stolen_ref.to_string()}),
						))
					}
					4 => {
						st.feeder_unauthorized_read = tool_results_for(body, "queue_delivery_read")
							.last()
							.cloned();
						let wave = st.wave_id.clone().expect("wave id");
						Some(call(
							"queue_wave_read",
							json!({"queue": PAGES_QUEUE, "wave": wave}),
						))
					}
					_ => {
						st.feeder_wave_read =
							tool_results_for(body, "queue_wave_read").last().cloned();
						Some(say("Feeder finished wave inspection after correction."))
					}
				}
			}
			"collector" => {
				st.collector_turn += 1;
				let turn = st.collector_turn;
				let refs = extract_delivery_refs(body);
				let reads = tool_results_for(body, "queue_delivery_read");
				let decides = tool_results_for(body, "queue_delivery_decide");
				match turn {
					1 => Some(call(
						"human_request",
						json!({"kind": "QUESTION", "prompt": "Wait until both evidence items settle."}),
					)),
					2 => {
						assert_eq!(refs.len(), 2, "expected 2 distinct delivery_refs: {refs:?}");
						Some(call(
							"queue_delivery_read",
							json!({"delivery_ref": refs[0].to_string()}),
						))
					}
					3 => {
						let r0 = reads.last().cloned().expect("first read");
						let id0 = Uuid::parse_str(r0["delivery_ref"].as_str().unwrap()).unwrap();
						st.reads_by_ref.insert(id0, r0);
						Some(call(
							"queue_delivery_read",
							json!({"delivery_ref": refs[1].to_string()}),
						))
					}
					4 => {
						let r1 = reads.last().cloned().expect("second read");
						let id1 = Uuid::parse_str(r1["delivery_ref"].as_str().unwrap()).unwrap();
						st.reads_by_ref.insert(id1, r1);
						let (mut host_ref, mut no_ask_ref) = (None, None);
						for (id, read) in &st.reads_by_ref {
							match read["item_id"].as_str() {
								Some("host-ask") => host_ref = Some(*id),
								Some("no-ask") => no_ask_ref = Some(*id),
								other => panic!("unexpected item_id {other:?}: {read}"),
							}
						}
						let host_ref = host_ref.expect("host-ask delivery");
						let no_ask_ref = no_ask_ref.expect("no-ask delivery");
						st.v_host_0 = st.reads_by_ref[&host_ref]["version"].as_u64();
						st.v_no_ask_0 = st.reads_by_ref[&no_ask_ref]["version"].as_u64();
						st.ref_host_ask = Some(host_ref);
						st.ref_no_ask = Some(no_ask_ref);
						// Accept `no-ask` independently even though evidence.status == "absent".
						Some(call(
							"queue_delivery_decide",
							json!({
								"delivery_ref": no_ask_ref.to_string(),
								"expected_version": st.v_no_ask_0.unwrap(),
								"decision": "accept",
								"explanation": "Checked output independently without Ask."
							}),
						))
					}
					5 => {
						assert_eq!(decides.last().unwrap()["state"], "accepted");
						Some(call(
							"queue_delivery_decide",
							json!({
								"delivery_ref": st.ref_host_ask.unwrap().to_string(),
								"expected_version": st.v_host_0.unwrap(),
								"decision": "accept",
								"explanation": "Initial acceptance before noticing mismatch."
							}),
						))
					}
					6 => {
						let acc = decides.last().unwrap();
						assert_eq!(acc["state"], "accepted");
						st.v_host_1 = acc["version"].as_u64();
						Some(call(
							"human_request",
							json!({"kind": "QUESTION", "prompt": "Inspect Card and Replay before correction."}),
						))
					}
					7 => {
						// Explicitly correct `host-ask`: accepted -> rejected.
						Some(call(
							"queue_delivery_decide",
							json!({
								"delivery_ref": st.ref_host_ask.unwrap().to_string(),
								"expected_version": st.v_host_1.unwrap(),
								"decision": "reject",
								"reason": "mismatch",
								"explanation": "Corrected after spotting OCR total mismatch."
							}),
						))
					}
					8 => {
						st.reject_correction = decides.last().cloned();
						// Lookup with an unknown delivery_ref UUID must be refused.
						Some(call(
							"queue_delivery_read",
							json!({"delivery_ref": "00000000-0000-0000-0000-000000000000"}),
						))
					}
					_ => {
						st.missing_ref_read = reads.last().cloned();
						Some(call(
							"work_return",
							json!({"content": "Completed evidence verification and correction."}),
						))
					}
				}
			}
			_ => None,
		}
	});

	// Wait until both items complete and collector parks before reading deliveries.
	tick_until_card(&scenario, "host-ask and no-ask completed", 350, |c| {
		let q = queue_summary(c, PAGES_QUEUE);
		q["completed"] == 2 && q["running"] == 0
	})
	.await;
	let coll_wait =
		pending_human_request_matching(&scenario, "Wait until both evidence items settle.")
			.await
			.expect("collector waiting after item completion");
	answer_human(&scenario, coll_wait, "Read both deliveries").await;

	tick_until_eval_pred(
		&scenario,
		"collector accepted both deliveries before correction",
		250,
		|| async {
			pending_human_request_matching(&scenario, "Inspect Card and Replay before correction.")
				.await
				.is_some()
		},
	)
	.await;

	// A viewer with access can already see the combined judged output (ADR 0209).
	// The host must never copy it into the delivery projection (ADR 0212).
	let bob = common::issued_credential(&scenario.runtime.store, "acme", "bob").await;
	let bob_token = bob["token"].as_str().unwrap();
	let card_path = format!("/api/threads/{}/topology", scenario.thread);
	let history_path = format!(
		"/api/threads/{}/topology/history?limit=100",
		scenario.thread
	);
	let (status, bob_card) = common::get(&scenario.app, bob_token, &card_path).await;
	assert_eq!(status, 200, "{bob_card}");
	let bob_host = item_record(&bob_card, PAGES_QUEUE, "host-ask");
	let _ = decode_deliveries(bob_host);
	assert_eq!(find_delivery(bob_host, "collector")["state"], "accepted");
	assert_eq!(find_delivery(bob_host, "collector")["evidence"], "verified");
	{
		let guard = state.lock().unwrap();
		let r_host = guard.ref_host_ask.unwrap().to_string();
		let r_no_ask = guard.ref_no_ask.unwrap().to_string();
		let bob_raw = bob_card.to_string();
		assert!(!bob_raw.contains(&r_host) && !bob_raw.contains(&r_no_ask));
		let reply = "Line seven matches via Host Return.";
		assert!(bob_host["summary"].as_str().unwrap().contains(reply));
		assert_eq!(
			bob_raw.matches(reply).count(),
			1,
			"Only the original output includes the reply"
		);
		assert!(!bob_host["deliveries"].to_string().contains(reply));
		assert!(
			!guard.reads_by_ref[&guard.ref_host_ask.unwrap()]
				.to_string()
				.contains(reply)
		);
	}

	// Now collector corrects host-ask from accepted -> rejected.
	let corr_hold =
		pending_human_request_matching(&scenario, "Inspect Card and Replay before correction.")
			.await
			.unwrap();
	answer_human(&scenario, corr_hold, "Correct host-ask to rejected").await;

	tick_until_eval_pred(
		&scenario,
		"collector corrected host-ask and feeder waits",
		250,
		|| async {
			let corrected = {
				let guard = state.lock().unwrap();
				guard.reject_correction.is_some() && guard.missing_ref_read.is_some()
			};
			corrected
				&& pending_human_request_matching(
					&scenario,
					"Hold feeder until collector finishes correction.",
				)
				.await
				.is_some()
		},
	)
	.await;

	let feeder_hold = pending_human_request_matching(
		&scenario,
		"Hold feeder until collector finishes correction.",
	)
	.await
	.unwrap();
	answer_human(&scenario, feeder_hold, "Check auth and wave").await;
	tick_until_eval_pred(
		&scenario,
		"submitter checked corrected wave",
		200,
		|| async { state.lock().unwrap().feeder_wave_read.is_some() },
	)
	.await;

	let completed = scenario.until(RunPhase::Completed).await;
	assert!(
		completed.causes.current_wait.is_none(),
		"{:?}",
		completed.causes
	);

	// Check Replay as owner: earlier frame has host-ask accepted; latest has host-ask rejected.
	let (status, owner_history) = common::get(&scenario.app, &scenario.token, &history_path).await;
	assert_eq!(status, 200, "{owner_history}");
	let frames = owner_history["events"].as_array().expect("history events");
	let host_states: Vec<String> = frames
		.iter()
		.filter_map(|frame| {
			let q = frame["snapshot"]["work_queues"]
				.as_array()?
				.iter()
				.find(|q| q["queue"] == PAGES_QUEUE)?;
			let item = q["items"]
				.as_array()?
				.iter()
				.find(|it| it["item_id"] == "host-ask")?;
			assert!(
				!item["deliveries"]
					.to_string()
					.contains("Line seven matches via Host Return.")
			);
			let del = item["deliveries"]
				.as_array()?
				.iter()
				.find(|d| d["recipient"] == "collector")?;
			del["state"].as_str().map(str::to_owned)
		})
		.collect();
	assert!(
		host_states.iter().any(|s| s == "accepted"),
		"earlier Replay frame must retain initial acceptance: {host_states:?}"
	);
	assert_eq!(
		host_states.last().map(String::as_str),
		Some("rejected"),
		"latest Replay frame must show corrected rejection: {host_states:?}"
	);

	// Revoke Bob's read access: Card and Replay must deny immediately and leak nothing.
	set_card_node_readable(&scenario, false).await;
	let (status, denied_card) = common::get(&scenario.app, bob_token, &card_path).await;
	assert!(matches!(status, 403 | 404), "{status} {denied_card}");
	assert!(!denied_card.to_string().contains("host-ask"));
	assert!(
		!denied_card
			.to_string()
			.contains("Line seven matches via Host Return.")
	);
	let (status, denied_history) = common::get(&scenario.app, bob_token, &history_path).await;
	assert!(matches!(status, 403 | 404), "{status} {denied_history}");
	assert!(!denied_history.to_string().contains("host-ask"));
	assert!(
		!denied_history
			.to_string()
			.contains("Line seven matches via Host Return.")
	);

	// Final Card and wire assertions.
	let final_card = scenario.card().await;
	let host_item = item_record(&final_card, PAGES_QUEUE, "host-ask");
	let no_ask_item = item_record(&final_card, PAGES_QUEUE, "no-ask");
	let _ = decode_deliveries(host_item);
	let _ = decode_deliveries(no_ask_item);
	let host_del = find_delivery(host_item, "collector");
	assert_eq!(
		host_item["summary"], bob_host["summary"],
		"A correction leaves the original result intact"
	);
	assert_eq!(host_del["state"], "rejected", "{host_del}");
	assert_eq!(host_del["reason"], "mismatch", "{host_del}");
	assert_eq!(host_del["evidence"], "verified", "{host_del}");
	let no_ask_del = find_delivery(no_ask_item, "collector");
	assert_eq!(no_ask_del["state"], "accepted", "{no_ask_del}");
	assert_eq!(no_ask_del["evidence"], "absent", "{no_ask_del}");

	let guard = state.lock().unwrap();
	assert_eq!(guard.item_judge_calls.get("host-ask").copied(), Some(1));
	assert_eq!(guard.item_judge_calls.get("no-ask").copied(), Some(1));

	let host_read = &guard.reads_by_ref[&guard.ref_host_ask.unwrap()];
	assert_eq!(host_read["evidence"]["status"], "verified", "{host_read}");
	let host_replies = host_read["evidence"]["replies"].as_array().unwrap();
	assert_eq!(host_replies.len(), 1, "{host_read}");
	assert!(host_replies[0]["ask"].as_u64().is_some_and(|n| n > 0));
	assert_eq!(host_replies[0]["responder"], "reviewer");
	assert_eq!(host_replies[0]["method"], "host_return");

	let no_ask_read = &guard.reads_by_ref[&guard.ref_no_ask.unwrap()];
	assert_eq!(no_ask_read["evidence"]["status"], "absent", "{no_ask_read}");
	assert_eq!(
		no_ask_read["evidence"]["replies"],
		json!([]),
		"{no_ask_read}"
	);

	let reject_corr = guard.reject_correction.as_ref().unwrap();
	assert_eq!(reject_corr["state"], "rejected", "{reject_corr}");
	assert_eq!(
		reject_corr["version"].as_u64(),
		Some(guard.v_host_1.unwrap() + 1),
		"{reject_corr}"
	);

	let missing_read = guard.missing_ref_read.as_ref().unwrap();
	assert!(
		is_refusal_result(missing_read) || missing_read.get("evidence").is_none(),
		"unknown delivery_ref must be refused: {missing_read}"
	);

	let unauth_read = guard.feeder_unauthorized_read.as_ref().unwrap();
	assert!(
		is_refusal_result(unauth_read) || unauth_read.get("evidence").is_none(),
		"submitter possessing delivery_ref must be refused: {unauth_read}"
	);

	let wave_res = guard.feeder_wave_read.as_ref().unwrap();
	assert_wave_summary_counts(wave_res, 2, 2, 1, 0, 1);
	assert!(
		!wave_res
			.to_string()
			.contains("Line seven matches via Host Return.")
	);
	assert!(!wave_res.to_string().contains("\"replies\""));
}
