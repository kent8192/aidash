use super::*;

fn list(patterns: &[&str]) -> ToolList {
	ToolList::new(patterns.iter().map(|p| ToolPattern::new(*p).unwrap())).unwrap()
}

#[test]
fn patterns_match_names_and_globs() {
	let file = ToolPattern::new("file_*").unwrap();
	assert!(file.matches("file_read"));
	assert!(!file.matches("shell"));
	let github = ToolPattern::new("registry:github/*").unwrap();
	assert!(github.matches("registry:github/create_issue"));
	assert!(!github.matches("registry:gitlab/create_issue"));
	assert!(ToolPattern::new("*").unwrap().matches("anything/at:all"));
	assert!(ToolPattern::new("a*b*c").unwrap().matches("axxbyyc"));
	assert!(!ToolPattern::new("a*b*c").unwrap().matches("axxbyy"));
	assert!(ToolPattern::new("shell").unwrap().matches("shell"));
	assert!(!ToolPattern::new("shell").unwrap().matches("shell_poll"));
	// MCP tool names keep their case, and matching respects it.
	let weather = ToolPattern::new("registry:weather/getWeather").unwrap();
	assert!(weather.matches("registry:weather/getWeather"));
	assert!(!weather.matches("registry:weather/getweather"));
}

#[test]
fn both_keys_decide_and_the_block_wins() {
	let request = list(&["file_*", "shell"]);
	let allowance = list(&["file_read", "file_search", "shell"]);
	let block = list(&["shell"]);
	let empty = ToolList::default();
	let lists = RemoteToolLists {
		request: &request,
		allowance: &allowance,
		block: &block,
		run_request: &empty,
		run_allowance: &empty,
	};
	assert_eq!(
		lists.decide(ToolReach::ReceiverMaterial, "file_read"),
		ToolVerdict::Usable
	);
	assert_eq!(
		lists.decide(ToolReach::Execution, "shell"),
		ToolVerdict::Unavailable
	);
	assert_eq!(
		lists.decide(ToolReach::HomeWorkspace, "file_share"),
		ToolVerdict::Ask(Lacking {
			home: false,
			receiver: true
		})
	);
	assert_eq!(
		lists.decide(ToolReach::Execution, "code_interpreter"),
		ToolVerdict::Ask(Lacking {
			home: true,
			receiver: true
		})
	);
	assert_eq!(
		lists.decide(ToolReach::Run, "journal_read"),
		ToolVerdict::Usable
	);
	assert_eq!(
		lists.decide(ToolReach::Never, "file_read"),
		ToolVerdict::Unavailable
	);
}

#[test]
fn the_request_round_trips_as_an_authorization_detail() {
	let request = FederationToolRequest {
		tools: list(&["file_read"]),
		hosts: vec![HostPattern::new("*.example.com").unwrap()],
	};
	let detail = ToolAuthorizationDetail::new(&request);
	let json = serde_json::to_value(&detail).unwrap();
	assert_eq!(json["type"], AUTHORIZATION_DETAIL_TYPE);
	assert_eq!(json["actions"][0], "file_read");
	assert_eq!(json["locations"][0], "*.example.com");
	let back: ToolAuthorizationDetail = serde_json::from_value(json).unwrap();
	assert_eq!(back.request().unwrap(), request);
	assert!(request.allows_host("api.example.com"));
	assert!(!request.allows_host("example.org"));
	let other = ToolAuthorizationDetail {
		kind: "other".into(),
		..detail
	};
	assert!(other.request().is_err());
}

#[test]
fn a_message_with_files_needs_its_own_key_after_the_plain_one() {
	use serde_json::json;
	let keys = |key: &str, arguments| call_keys(key.to_owned(), &arguments);
	for plain in [
		json!({"content":"hi"}),
		json!({"content":"hi","files":null}),
		json!({"content":"hi","files":[]}),
	] {
		assert_eq!(keys("thread_message", plain.clone()), ["thread_message"]);
		// The Workspace tool a saved Agent pins is listed as its Thread tool (#1008).
		assert_eq!(keys("workspace_message", plain), ["thread_message"]);
	}
	// Anything else in `files`, malformed included, is a message with files.
	for files in [json!(["out/a.pdf"]), json!("out/a.pdf")] {
		for tool in ["thread_message", "workspace_message"] {
			assert_eq!(
				keys(tool, json!({"content":"hi","files":files})),
				["thread_message", THREAD_MESSAGE_FILES]
			);
		}
	}
	assert_eq!(keys("file_share", json!({"files":["a"]})), ["file_share"]);
	// The defaults hold the plain message only; a pattern of the tool names both forms.
	assert!(ToolList::defaults().matches("thread_message"));
	assert!(!ToolList::defaults().matches(THREAD_MESSAGE_FILES));
	assert!(list(&["thread_message*"]).matches(THREAD_MESSAGE_FILES));
	assert!(ToolPattern::new(THREAD_MESSAGE_FILES).is_ok());
}

#[test]
fn a_run_only_answer_lets_the_call_through_without_changing_the_registered_lists() {
	let allowance = list(&["thread_read"]);
	let run_only = list(&["registry:github/create_issue"]);
	let lists = RemoteToolLists {
		request: &list(&["thread_read", "registry:github/*"]),
		allowance: &allowance,
		block: &ToolList::default(),
		run_request: &ToolList::default(),
		run_allowance: &run_only,
	};
	assert_eq!(
		lists.decide(ToolReach::ExternalServices, "registry:github/create_issue"),
		ToolVerdict::Usable
	);
	// Another tool of the same definition is still asked about: the answer named one tool.
	assert_eq!(
		lists.decide(ToolReach::ExternalServices, "registry:github/delete_repo"),
		ToolVerdict::Ask(Lacking {
			home: false,
			receiver: true
		})
	);
	assert_eq!(allowance, list(&["thread_read"]));
}

#[test]
fn a_blocked_tool_is_not_let_through_by_a_run_only_answer() {
	let run_only = list(&["shell"]);
	let lists = RemoteToolLists {
		request: &run_only,
		allowance: &ToolList::default(),
		block: &list(&["shell"]),
		run_request: &run_only,
		run_allowance: &run_only,
	};
	assert_eq!(
		lists.decide(ToolReach::Execution, "shell"),
		ToolVerdict::Unavailable
	);
}

#[test]
fn an_asked_key_that_names_no_single_tool_is_never_listed() {
	assert!(names_one_tool("shell"));
	assert!(names_one_tool("registry:weather/getWeather"));
	// A receiving Node that names `*` (or any pattern) to the Home cannot widen its Request.
	for key in ["*", "file_*", "registry:github/*", "", "a b"] {
		assert!(!names_one_tool(key), "{key:?}");
		assert!(answered_pattern(key, None).is_err(), "{key:?}");
		assert!(answered_pattern(key, Some("*")).is_err(), "{key:?}");
	}
}

fn paused_on(call: &str, key: &str, receiver: bool) -> crate::run_state::PausedCall {
	crate::run_state::PausedCall {
		key: call.into(),
		index: 0,
		replay_safe: true,
		tool: key.into(),
		kind: crate::tool::RefusalKind::OtherNode,
		tool_call: None,
		ask: Some(ToolAsk {
			key: key.into(),
			lacking: Lacking {
				home: !receiver,
				receiver,
			},
		}),
	}
}

#[test]
fn the_receiver_answers_only_its_own_ask_and_only_while_nothing_else_holds_the_run() {
	use crate::{ControlSource, RunControl};
	let paused = paused_on("call-1", "shell", true);
	let may = |control, source, paused: Option<&crate::run_state::PausedCall>, call, key| {
		may_answer(control, source, paused, call, key, AskSide::Receiver)
	};
	// The worker's Authority Pause leaves the source `System`.
	assert!(may(
		RunControl::Paused,
		ControlSource::System,
		Some(&paused),
		"call-1",
		"shell"
	));
	// The Home's people (or this Node's) paused it since, or a Safety Stop hit it.
	for source in [
		ControlSource::Tenant,
		ControlSource::DeploymentAdministrator,
	] {
		assert!(!may(
			RunControl::Paused,
			source,
			Some(&paused),
			"call-1",
			"shell"
		));
	}
	// Running again, or cancelled.
	for control in [RunControl::Active, RunControl::Cancelled] {
		assert!(!may(
			control,
			ControlSource::System,
			Some(&paused),
			"call-1",
			"shell"
		));
	}
	// A stale page: the Run now waits on another call, or another tool.
	assert!(!may(
		RunControl::Paused,
		ControlSource::System,
		Some(&paused),
		"call-2",
		"shell"
	));
	assert!(!may(
		RunControl::Paused,
		ControlSource::System,
		Some(&paused),
		"call-1",
		"file_read"
	));
	// No paused call, a pause that asks only the Home, or one that is no list ask at all.
	assert!(!may(
		RunControl::Paused,
		ControlSource::System,
		None,
		"call-1",
		"shell"
	));
	let home_only = paused_on("call-1", "shell", false);
	assert!(!may(
		RunControl::Paused,
		ControlSource::System,
		Some(&home_only),
		"call-1",
		"shell"
	));
	let no_ask = crate::run_state::PausedCall {
		ask: None,
		..paused.clone()
	};
	assert!(!may(
		RunControl::Paused,
		ControlSource::System,
		Some(&no_ask),
		"call-1",
		"shell"
	));
}
