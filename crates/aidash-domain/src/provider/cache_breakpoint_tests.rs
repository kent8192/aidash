//! Request accounting and identity with explicit cache breakpoints (ADR 0019).
use super::*;
use crate::context::{Context, ContextEvent, RequestBudget, RequestProjection};
use crate::projection::CacheScope;
use rstest::{fixture, rstest};

fn tools() -> Vec<ToolSpec> {
	vec![ToolSpec {
		name: "message_read".into(),
		description: "Read".into(),
		parameters: json!({"type":"object"}),
	}]
}

fn request(projection: RequestProjection, events: u32) -> ModelRequest {
	let mut context = Context::default();
	for n in 1..=events {
		context.push(ContextEvent::tool(
			ToolCall {
				id: format!("call-{n}"),
				name: "message_read".into(),
				arguments: json!({"kind":"task"}),
			},
			json!({"read":n}),
		));
	}
	let pinned = json!({"identity":{"agent_id":"agent"},"task":{"title":"Task"},"agent_state":{"step":events}});
	RequestBudget {
		input_format: Default::default(),
		window: usize::MAX,
		instructions: "Follow the task",
		tools: &tools(),

		projection: &projection,
	}
	.request(&context, &pinned)
}

#[fixture]
fn native() -> ModelRequest {
	request(
		RequestProjection::Native(CacheScope {
			workspace_id: uuid::Uuid::from_u128(1).into(),
			key_version: 1,
		}),
		2,
	)
}

#[rstest]
fn breakpoints_never_change_native_projection_bytes(mut native: ModelRequest) {
	let unmarked = native.projection_bytes();
	native.cache_breakpoints = true;
	assert_eq!(native.projection_bytes(), unmarked);
	assert_eq!(unmarked, native.input_body().to_string().len());
}

/// Accounting reserves the marker framing whatever the request asks for, so a
/// marked OpenRouter Responses request never exceeds its own estimate.
#[rstest]
fn responses_projection_covers_a_marked_request(mut native: ModelRequest) {
	native.input_format = InputFormat::Responses;
	let unmarked = native.projection_bytes();
	native.cache_breakpoints = true;
	assert_eq!(native.projection_bytes(), unmarked);
	let marked = responses::encoded_openrouter_input_body(&native).unwrap();
	assert!(responses::has_breakpoints(&marked));
	assert!(!marked.to_string().contains("cache_control"));
	assert!(unmarked >= marked.to_string().len());
	// The plan route shares this accounting and never sends a marker.
	assert!(!responses::has_breakpoints(
		&responses::encoded_input_body(&native).unwrap()
	));
}

#[rstest]
fn breakpoints_are_part_of_the_request_identity(mut native: ModelRequest) {
	let unmarked = native.inference_digest();
	assert!(
		!serde_json::to_string(&native)
			.unwrap()
			.contains("cache_breakpoints")
	);
	native.cache_breakpoints = true;
	assert_ne!(native.inference_digest(), unmarked);
}

#[test]
fn standalone_requests_reject_breakpoints_and_keep_their_bytes() {
	let mut standalone = ModelRequest {
		context: ModelContext::native_data(&json!({"task":"standalone"})),
		..Default::default()
	};
	let (body, estimate) = (standalone.input_body(), standalone.projection_bytes());
	standalone.cache_breakpoints = true;
	assert!(standalone.validate().is_err());
	assert_eq!(standalone.input_body(), body);
	assert_eq!(standalone.projection_bytes(), estimate);
}

/// Each Workspace's salt starts a prefix no other Workspace can reuse, so identical
/// instructions and tools in two Workspaces have distinct, undisclosed identities.
#[rstest]
#[case::workspace(false)]
#[case::input_format(true)]
fn cache_identity_follows_the_provider_cache_boundary(native: ModelRequest, #[case] format: bool) {
	// Arrange
	let mut other = request(
		RequestProjection::Native(CacheScope {
			workspace_id: uuid::Uuid::from_u128(if format { 1 } else { 2 }).into(),
			key_version: 1,
		}),
		2,
	);
	if format {
		other.input_format = InputFormat::Responses;
	}
	// Act
	let (a, b) = (
		native.cache_identity().unwrap(),
		other.cache_identity().unwrap(),
	);
	// Assert
	assert_ne!(a, b);
	assert!(
		!a.contains(&uuid::Uuid::from_u128(1).to_string())
			&& !b.contains(&uuid::Uuid::from_u128(2).to_string())
	);
}

/// An in-history head travels with the context, so every request built from
/// it, the step's and its Summary Stage continuation alike, uses the
/// in-history wire and shares one prefix (ADR 0188).
#[test]
fn the_context_head_decides_the_in_history_wire() {
	let projection = RequestProjection::Native(CacheScope {
		workspace_id: uuid::Uuid::from_u128(1).into(),
		key_version: 1,
	});
	let tools = tools();
	let budget = RequestBudget {
		input_format: Default::default(),
		window: usize::MAX,
		instructions: "Follow the task",
		tools: &tools,

		projection: &projection,
	};
	let mut context = Context::default();
	assert!(!budget.request(&context, &json!({})).in_history_exposure);
	context.exposure.decide_delivery(true, true);
	assert!(
		!budget.request(&context, &json!({})).in_history_exposure,
		"no head before the first in-history request"
	);
	context.exposure.head = Some(crate::exposure::HeadSnapshot {
		tools: ["message_read".to_string()].into(),
		skills: vec![],
		exposed: vec![],
		index: String::new(),
		index_omitted: 0,
	});
	let request = budget.request(&context, &json!({}));
	assert!(request.in_history_exposure);
	assert!(
		request.input_body()["tools"]
			.to_string()
			.contains(crate::exposure::CAPABILITY_CALL)
	);
}
