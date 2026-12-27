use super::*;
use aidash_domain::app_api::{DeclaredEffect, DeclaredEffects};
use aidash_domain::tool::script::ScriptReplay;
use rstest::rstest;

fn config(replay: &str, effects: &[&str]) -> ScriptToolConfig {
	serde_json::from_value(json!({
		"language": "python",
		"source": "print('{}')",
		"dependencies": [],
		"declared_effects": effects,
		"replay": replay,
		"input_schema": {"type": "object"},
		"output_schema": {"type": "object"},
		"examples": [],
	}))
	.unwrap()
}

fn script(effects: DeclaredEffects) -> AppCallerScope {
	AppCallerScope {
		caller_kind: AppCallerKind::ScriptRun,
		declared_effects: Some(effects),
		..AppCallerScope::browser_session()
	}
}

fn running(replay: ScriptReplay) -> InvocationRecord {
	InvocationRecord {
		id: Uuid::nil(),
		tenant: "acme".into(),
		node: "default".into(),
		tool_id: "caller".into(),
		tool_version: "1.0.0".into(),
		run_id: None,
		task_id: None,
		duty_id: None,
		caller_kind: "script_run".into(),
		caller_subject: "alice".into(),
		caller_scope: "subject:alice".into(),
		parent_invocation_id: None,
		input: json!({}),
		request_digest: String::new(),
		output: None,
		dispatched_at: None,
		image_digest: None,
		idempotency_key: None,
		replay,
		status: InvocationStatus::Running,
		error: None,
		logs: json!([]),
		started_at: Utc::now(),
		ended_at: None,
	}
}

#[rstest]
#[case::pure_calls_pure(&[], ScriptReplay::ReadOnly, &[], "read_only", true)]
#[case::pure_calls_a_writer(&[], ScriptReplay::Idempotent, &["records:write"], "idempotent", false)]
#[case::reader_calls_a_repeatable_writer(&["records:read"], ScriptReplay::ReadOnly, &["records:write"], "idempotent", false)]
#[case::reader_calls_a_reader(&["records:read"], ScriptReplay::ReadOnly, &["records:read"], "read_only", true)]
#[case::writer_calls_a_writer(&["records:write"], ScriptReplay::Unsafe, &["records:write"], "unsafe", true)]
fn a_script_calls_nothing_beyond_its_own_declaration(
	#[case] declared: &[&str],
	#[case] replay: ScriptReplay,
	#[case] target_effects: &[&str],
	#[case] target_replay: &str,
	#[case] allowed: bool,
) {
	let effects = DeclaredEffects::new(
		declared
			.iter()
			.map(|effect| DeclaredEffect::parse(effect).unwrap()),
	);
	let checked = check_caller(
		&script(effects),
		Some(&running(replay)),
		&config(target_replay, target_effects),
	);
	assert_eq!(checked.is_ok(), allowed, "{checked:?}");
}

#[rstest]
#[case::the_same_version("1.0.0", false)]
#[case::another_version("1.1.0", true)]
fn a_tool_that_runs_above_is_refused(#[case] version: &str, #[case] allowed: bool) {
	let tool = |id: &str, version: &str| EntityRef {
		id: id.into(),
		version: version.into(),
	};
	let above = [tool("b", "1.0.0"), tool("a", "1.0.0")];
	let checked = check_cycle(&above, &tool("a", version));
	assert_eq!(checked.is_ok(), allowed, "{checked:?}");
}
