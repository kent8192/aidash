use super::*;
use crate::ports::federation::authority::Unreachable;
use aidash_domain::ForbiddenReason;
use aidash_domain::{federation::route::Route, semantic::Failure};
use async_trait::async_trait;
use rstest::rstest;
use serde_json::json;
use std::sync::{Arc, Mutex};
fn reply(status: u16) -> Reply {
	Reply {
		status,
		semantic_reason: None,
		execution_refusal: None,
		transaction_pending: false,
		unreachable: None,
		policy_busy: None,
		body: Ok(serde_json::to_vec(&json!({"ok":true})).unwrap()),
	}
}
#[rstest]
#[case(401)]
#[case(403)]
fn permanent_denials_never_reflect_peer_body(#[case] status: u16) {
	assert!(matches!(
		classify(reply(status)),
		Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
	));
}
#[rstest]
#[case(401)]
#[case(409)]
#[case(503)]
fn semantic_reason_precedes_generic_failure(#[case] status: u16) {
	let mut response = reply(status);
	response.semantic_reason = Some(Failure::Authority);
	assert!(matches!(
		classify(response),
		Err(Error::RemoteSemantic(Failure::Authority))
	));
}
struct Sources {
	log: Arc<Mutex<Vec<String>>>,
	denied: bool,
}
#[async_trait]
impl Peers for Sources {
	async fn route(
		&self,
		node: &str,
		request: &crate::federation::inbound::RequestDigest<'_>,
	) -> Result<Route> {
		assert_eq!(request.method, "POST");
		assert_eq!(request.path, "/scoped/verify");
		assert_eq!(
			serde_json::from_slice::<Value>(request.body).unwrap(),
			json!({"grant_id":"grant"})
		);
		self.log.lock().unwrap().push(format!("trust:{node}"));
		if self.denied {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		Ok(crate::test_support::foreign_route(node))
	}
}
struct Wire {
	log: Arc<Mutex<Vec<String>>>,
	body: Vec<u8>,
}
#[async_trait]
impl Transport for Wire {
	async fn request(&self, route: &Route, path: &str, body: &Value) -> Result<Reply> {
		assert_eq!(body, &json!({"grant_id":"grant"}));
		self.log
			.lock()
			.unwrap()
			.push(format!("request:{}:{path}", route.target.deployment));
		Ok(Reply {
			body: Ok(self.body.clone()),
			..reply(200)
		})
	}
}
#[rstest]
#[tokio::test]
async fn current_peer_trust_precedes_each_authority_request() {
	let log = Arc::new(Mutex::new(Vec::new()));
	let client = Client::new(
		Arc::new(Sources {
			log: log.clone(),
			denied: false,
		}),
		Arc::new(Wire {
			log: log.clone(),
			body: b"true".to_vec(),
		}),
	);
	for _ in 0..2 {
		assert!(
			client
				.request::<bool>(
					"aidash://peer",
					"/scoped/verify",
					&json!({"grant_id":"grant"})
				)
				.await
				.unwrap()
		);
	}
	assert_eq!(
		*log.lock().unwrap(),
		[
			"trust:aidash://peer",
			"request:aidash://peer:/scoped/verify",
			"trust:aidash://peer",
			"request:aidash://peer:/scoped/verify"
		]
	);
}
#[rstest]
#[tokio::test]
async fn denied_trust_does_not_contact_peer() {
	let log = Arc::new(Mutex::new(Vec::new()));
	let client = Client::new(
		Arc::new(Sources {
			log: log.clone(),
			denied: true,
		}),
		Arc::new(Wire {
			log: log.clone(),
			body: b"true".to_vec(),
		}),
	);
	assert_eq!(
		client
			.request::<bool>(
				"aidash://peer",
				"/scoped/verify",
				&json!({"grant_id":"grant"})
			)
			.await
			.unwrap_err()
			.to_string(),
		"forbidden"
	);
	assert_eq!(*log.lock().unwrap(), ["trust:aidash://peer"]);
}

#[rstest]
#[tokio::test]
async fn typed_authority_reply_rejects_duplicate_fields() {
	#[derive(Debug, serde::Deserialize)]
	struct Receipt {
		id: u64,
	}
	let log = Arc::new(Mutex::new(Vec::new()));
	let client = Client::new(
		Arc::new(Sources {
			log: log.clone(),
			denied: false,
		}),
		Arc::new(Wire {
			log,
			body: br#"{"id":1,"id":2}"#.to_vec(),
		}),
	);
	assert_eq!(
		client
			.request::<Receipt>(
				"aidash://peer",
				"/scoped/verify",
				&json!({"grant_id":"grant"})
			)
			.await
			.unwrap_err()
			.to_string(),
		"invalid remote authority response"
	);
	let clean: Receipt = serde_json::from_slice(br#"{"id":1}"#).unwrap();
	assert_eq!(clean.id, 1);
}

#[rstest]
#[tokio::test]
async fn personal_call_preserves_known_nondelivery_and_typed_results() {
	struct CallWire {
		delivered: bool,
	}
	#[async_trait]
	impl Transport for CallWire {
		async fn request(&self, _: &Route, _: &str, _: &Value) -> Result<Reply> {
			if !self.delivered {
				return Err(Error::ToolNotDelivered {
					message: "peer unavailable".into(),
					retry_after: None,
				});
			}
			Ok(Reply {
				body: Ok(serde_json::to_vec(
					&json!({"outcome":"result","result":{"error":"tool failed"}}),
				)
				.unwrap()),
				..reply(200)
			})
		}
	}
	struct CallPeers;
	#[async_trait]
	impl Peers for CallPeers {
		async fn route(
			&self,
			node: &str,
			request: &crate::federation::inbound::RequestDigest<'_>,
		) -> Result<Route> {
			assert_eq!(request.method, "POST");
			assert_eq!(request.path, "/scoped/execution/commands");
			assert_eq!(
				serde_json::from_slice::<Value>(request.body).unwrap(),
				json!({"operation": aidash_domain::identity::commands::connections::CALL})
			);
			Ok(crate::test_support::foreign_route(node))
		}
	}
	let peers = Arc::new(CallPeers);
	let path = "/scoped/execution/commands";
	let body = json!({"operation": aidash_domain::identity::commands::connections::CALL});
	let delivered = Client::new(peers.clone(), Arc::new(CallWire { delivered: true }));
	let value: Value = delivered
		.request("aidash://peer", path, &body)
		.await
		.unwrap();
	assert_eq!(
		crate::tools::connection_outcome(value, false).unwrap(),
		Some(json!({"error":"tool failed"}))
	);
	let unavailable = Client::new(peers, Arc::new(CallWire { delivered: false }));
	assert!(matches!(
		unavailable
			.request::<Value>("aidash://peer", path, &body)
			.await,
		Err(Error::ToolNotDelivered { message, retry_after: None }) if message == "peer unavailable"
	));
}

#[rstest]
#[case::before_effect(false)]
#[case::after_effect(true)]
fn a_peer_that_could_not_reach_another_node_is_a_typed_unreachable_error(
	#[case] after_effect: bool,
) {
	let found = Unreachable::of(&json!({
		"error": "Node could not be reached", "code": "node_unreachable",
		"node": "aidash://other/sibling", "after_effect": after_effect
	}))
	.unwrap();
	let result = classify(Reply {
		unreachable: Some(found),
		..reply(503)
	});
	assert!(matches!(
		result,
		Err(Error::NodeUnreachable { ref node, after_effect: seen })
			if node == "aidash://other/sibling" && seen == after_effect
	));
}

#[rstest]
fn an_envelope_without_a_node_or_another_code_is_not_unreachable() {
	assert!(Unreachable::of(&json!({"code": "node_unreachable"})).is_none());
	assert!(Unreachable::of(&json!({"code": "other", "node": "aidash://x/y"})).is_none());
	// Without the flag the call is assumed to have taken effect.
	assert!(
		Unreachable::of(&json!({"code": "node_unreachable", "node": "aidash://x/y"}))
			.unwrap()
			.after_effect
	);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn a_home_command_outlasts_one_leaf_authority_call() {
	struct HomePeer;
	#[async_trait]
	impl Peers for HomePeer {
		async fn route(
			&self,
			node: &str,
			_: &crate::federation::inbound::RequestDigest<'_>,
		) -> Result<Route> {
			Ok(crate::test_support::foreign_route(node))
		}
	}
	struct SlowWire;
	#[async_trait]
	impl Transport for SlowWire {
		async fn request(&self, _: &Route, _: &str, _: &Value) -> Result<Reply> {
			tokio::time::sleep(HOME_REQUEST_TIMEOUT + std::time::Duration::from_secs(1)).await;
			Ok(reply(200))
		}
	}
	let result = Client::new(Arc::new(HomePeer), Arc::new(SlowWire))
		.request::<Value>("aidash://home", "/scoped/execution/commands", &json!({}))
		.await;
	assert!(result.is_ok(), "{result:?}");
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn a_home_command_that_never_answers_ends_at_the_command_budget() {
	struct HomePeer;
	#[async_trait]
	impl Peers for HomePeer {
		async fn route(
			&self,
			node: &str,
			_: &crate::federation::inbound::RequestDigest<'_>,
		) -> Result<Route> {
			Ok(crate::test_support::foreign_route(node))
		}
	}
	struct SilentWire;
	#[async_trait]
	impl Transport for SilentWire {
		async fn request(&self, _: &Route, _: &str, _: &Value) -> Result<Reply> {
			std::future::pending().await
		}
	}
	let start = tokio::time::Instant::now();
	let result = Client::new(Arc::new(HomePeer), Arc::new(SilentWire))
		.request::<Value>("aidash://home", "/scoped/execution/commands", &json!({}))
		.await;
	assert!(
		matches!(result, Err(Error::NodeUnreachable { node, after_effect: true }) if node == "aidash://home")
	);
	assert_eq!(start.elapsed(), HOME_COMMAND_TIMEOUT);
}

#[rstest]
#[case::bad_gateway("/scoped/execution/commands", Some(502))]
#[case::unavailable("/scoped/execution/grants/describe", Some(503))]
#[case::gateway_timeout("/scoped/execution/deliveries/chunks", Some(504))]
#[case::home_error("/scoped/execution/commands", Some(500))]
#[case::forbidden("/scoped/execution/commands", Some(403))]
#[case::not_found("/scoped/execution/commands", Some(404))]
#[case::conflict("/scoped/execution/commands", Some(409))]
#[case::different_peer_direction("/scoped/execution/inspect", Some(503))]
#[case::connection_reset("/scoped/execution/commands", None)]
#[case::client_timeout("/scoped/execution/grants/describe", None)]
#[tokio::test(start_paused = true)]
async fn home_authority_waits_out_transport_and_gateway_failures(
	#[case] path: &str,
	#[case] status: Option<u16>,
) {
	struct HomePeer;
	#[async_trait]
	impl Peers for HomePeer {
		async fn route(
			&self,
			node: &str,
			_: &crate::federation::inbound::RequestDigest<'_>,
		) -> Result<Route> {
			Ok(crate::test_support::foreign_route(node))
		}
	}
	struct HomeWire(Option<u16>);
	#[async_trait]
	impl Transport for HomeWire {
		async fn request(&self, _: &Route, path: &str, _: &Value) -> Result<Reply> {
			match self.0 {
				Some(status) => Ok(reply(status)),
				None if path.ends_with("/describe") => std::future::pending().await,
				None => Err(Error::upstream(
					crate::upstream::Service::Federation,
					"call peer",
					"connection reset",
				)),
			}
		}
	}
	let start = tokio::time::Instant::now();
	let result = Client::new(Arc::new(HomePeer), Arc::new(HomeWire(status)))
		.request::<Value>("aidash://home", path, &json!({}))
		.await;
	match (path, status) {
		("/scoped/execution/inspect", _) | (_, Some(500)) => {
			assert!(matches!(result, Err(Error::Upstream(_))));
		}
		(_, Some(403)) => assert!(matches!(
			result,
			Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
		)),
		(_, Some(404)) => assert!(matches!(result, Err(Error::NotFound(_)))),
		(_, Some(409)) => assert!(matches!(result, Err(Error::Conflict(_)))),
		_ => {
			assert!(
				matches!(result, Err(Error::NodeUnreachable { node, after_effect: true }) if node == "aidash://home")
			);
		}
	}
	if status.is_none() && path.ends_with("/describe") {
		assert_eq!(start.elapsed(), std::time::Duration::from_secs(25));
	}
}

#[rstest]
#[case(400, None)]
#[case(401, None)]
#[case(403, Some("node_unreachable"))]
#[case(404, Some("unknown_receiver_code"))]
#[case(
	422,
	Some("{\"code\":\"tool_never_remote\",\"tool\":\"private/reference.md\"}")
)]
fn an_unclassified_inspection_refusal_never_uses_peer_text(
	#[case] status: u16,
	#[case] header: Option<&str>,
) {
	use aidash_domain::federation::execution::{ReceiverRefusal, Refusal};

	let mut response = reply(status);
	response.execution_refusal = header.and_then(Refusal::from_header);
	response.body = Ok(b"{\"error\":\"private reference.md\"}".to_vec());
	assert!(matches!(
		classify_request("/scoped/execution/inspect", &json!({}), response),
		Err(Error::RemoteExecutionRefused(Refusal::ReceiverRefused(
			ReceiverRefusal::Unclassified
		)))
	));
}

#[rstest]
#[case::completion("/scoped/execution/commands", "run_message_complete", 409, true)]
#[case::other_command("/scoped/execution/commands", "claim", 409, false)]
#[case::other_path("/scoped/execution/activations", "run_message_complete", 409, false)]
#[case::uncertain("/scoped/execution/commands", "run_message_complete", 503, false)]
fn only_an_explicit_home_completion_conflict_can_hold_a_parent(
	#[case] path: &str,
	#[case] operation: &str,
	#[case] status: u16,
	#[case] refused: bool,
) {
	let mut response = reply(status);
	response.body = Ok(br#"{"code":"unresolved_children","error":"private detail"}"#.to_vec());
	let result = classify_request(path, &json!({"operation": operation}), response);
	assert_eq!(matches!(result, Err(Error::UnresolvedChildren)), refused);
}

#[rstest]
#[case::generic(br#"{"error":"task has unresolved children"}"#)]
#[case::other_code(br#"{"code":"authority_changed"}"#)]
#[case::unreadable(b"unknown")]
fn a_generic_home_conflict_does_not_mean_unresolved_children(#[case] body: &[u8]) {
	let mut response = reply(409);
	response.body = Ok(body.to_vec());
	let request = json!({"operation":"run_message_complete"});
	assert!(matches!(
		classify_request("/scoped/execution/commands", &request, response),
		Err(Error::Conflict(_))
	));
}

#[test]
fn onward_delegation_refusal_keeps_its_type_and_discards_peer_text() {
	use aidash_domain::coordination::{self, task::TaskRefusal};
	use aidash_domain::federation::execution::{
		Refusal, RemoteDelegationRefusal, UnrecordedDelegationStep,
	};
	use aidash_domain::tool::ReceiptRefusal;

	let task_id = uuid::Uuid::from_u128(0x42);
	let cases = [
		(
			RemoteDelegationRefusal::AdmissionUnanswered { task: task_id },
			TaskRefusal::AdmissionUnanswered { task: task_id },
		),
		(
			RemoteDelegationRefusal::DelegationUnrecorded {
				task: Some(task_id),
				step: UnrecordedDelegationStep::ActivationFailed,
				target_refusal: Some(Refusal::CatalogApproval),
			},
			TaskRefusal::DelegationUnrecorded {
				task: Some(task_id),
				words: "the target Node admitted the task, but did not activate it: the target Node has no Catalog Approval for the agent or its dependencies".into(),
			},
		),
		(
			RemoteDelegationRefusal::DelegationUnrecorded {
				task: Some(task_id),
				step: UnrecordedDelegationStep::ActivationUnanswered,
				target_refusal: None,
			},
			TaskRefusal::DelegationUnrecorded {
				task: Some(task_id),
				words: "the target Node admitted the task, and this Node could not confirm whether it activated it".into(),
			},
		),
		(
			RemoteDelegationRefusal::TargetRefused {
				reason: Refusal::CatalogApproval,
			},
			TaskRefusal::TargetRefused(Refusal::CatalogApproval),
		),
	];

	let delegate = json!({"operation": "delegate"});
	for (wire, expected) in cases {
		let mut response = reply(400);
		response.body = Ok(serde_json::to_vec(&json!({
			"code": "delegation_unrecorded",
			"tool_refusal": true,
			"error": "private home detail that must not cross nodes",
			"delegation_refusal": wire,
		}))
		.unwrap());
		let err = classify_request("/scoped/execution/commands", &delegate, response).unwrap_err();
		match err {
			Error::ToolRefused(boxed) => assert_eq!(
				*boxed,
				ReceiptRefusal::Coordination(coordination::Refusal::Task(expected)),
			),
			other => panic!("expected typed ToolRefused, got {other:?}"),
		}
	}

	// Old workers decode only delegation_refusal. Keep the old closed wire
	// shape, including the reason, and refine it only on the matching code.
	use aidash_domain::agent_result::Explain;
	use aidash_domain::federation::execution::ReceiverRefusal;
	let child_goal = json!({"operation": "child_goal"});
	let pinned = TaskRefusal::RemoteGoalPinned;
	let wire = RemoteDelegationRefusal::from_task_refusal(&pinned).unwrap();
	assert_eq!(
		serde_json::to_value(&wire).unwrap(),
		json!({"kind":"target_refused","reason":{"receiver_refused":{"code":"unclassified"}}})
	);
	let generic =
		TaskRefusal::TargetRefused(Refusal::ReceiverRefused(ReceiverRefusal::Unclassified));
	assert_eq!(wire.clone().into_task_refusal(), generic);
	for (code, refusal, expected) in [
		(pinned.explain().code().as_str(), wire.clone(), pinned),
		("target_refused", wire, generic),
		(
			"remote_goal_pinned",
			RemoteDelegationRefusal::OriginDiffers,
			TaskRefusal::OriginDiffers,
		),
	] {
		let mut response = reply(400);
		response.body = Ok(serde_json::to_vec(&json!({
			"code": code, "tool_refusal": true, "delegation_refusal": refusal,
			"error": "private home detail",
		}))
		.unwrap());
		assert!(matches!(
			classify_request("/scoped/execution/commands", &child_goal, response),
			Err(Error::ToolRefused(actual)) if actual == expected.refused()
		));
	}

	// Sanitization check: arbitrary internal text inside DelegationUnrecorded
	// never enters the wire type.
	let sanitized =
		RemoteDelegationRefusal::from_task_refusal(&TaskRefusal::DelegationUnrecorded {
			task: Some(task_id),
			words: "postgres://secret-internal-host/db".into(),
		})
		.unwrap();
	assert_eq!(
		sanitized,
		RemoteDelegationRefusal::DelegationUnrecorded {
			task: Some(task_id),
			step: UnrecordedDelegationStep::RecordFailed,
			target_refusal: None,
		}
	);
}
