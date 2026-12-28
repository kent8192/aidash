use super::*;
use aidash_domain::federation::tool_lists::{HostPattern, ToolList, ToolPattern};

fn request() -> FederationToolRequest {
	FederationToolRequest {
		tools: ToolList::new([ToolPattern::new("file_*").unwrap()]).unwrap(),
		hosts: vec![HostPattern::new("*.example.com").unwrap()],
	}
}

fn asking(tools: &[&str]) -> FederationToolRequest {
	FederationToolRequest {
		tools: ToolList::new(tools.iter().map(|tool| ToolPattern::new(*tool).unwrap())).unwrap(),
		hosts: vec![],
	}
}

fn unavailable(result: Result<()>) -> bool {
	matches!(result, Err(Error::Invalid(message)) if message == aidash_domain::federation::tool_lists::UNAVAILABLE_TOOL)
}

#[test]
fn the_home_serves_a_tool_its_request_names() {
	let request = asking(&["thread_search", "memory_*"]);
	require_requested(Some(&request), "thread_search").unwrap();
	require_requested(Some(&request), "memory_amend").unwrap();
}

#[test]
fn the_home_refuses_a_tool_its_request_does_not_name_whatever_the_receiver_sent() {
	let request = asking(&["thread_message"]);
	for tool in [
		"thread_search",
		"task_assign",
		"memory_amend",
		"connection_request",
		"outbound_get",
		"file_share",
	] {
		assert!(
			unavailable(require_requested(Some(&request), tool)),
			"{tool}"
		);
	}
}

#[test]
fn reach_never_and_unknown_tools_are_refused_even_under_a_wildcard() {
	let request = asking(&["*"]);
	assert!(unavailable(require_requested(Some(&request), "duty_list")));
	assert!(unavailable(require_requested(
		Some(&request),
		"no_such_tool"
	)));
}
