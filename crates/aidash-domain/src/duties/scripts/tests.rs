use super::*;
use rstest::rstest;
use serde_json::json;

#[rstest]
#[case(" ".to_owned(), false)]
#[case("x\0y".to_owned(), false)]
#[case("é".repeat(32 * 1024), true)]
#[case("é".repeat(32 * 1024 + 1), false)]
fn a_script_has_source_within_64_kib_and_no_nul(#[case] source: String, #[case] valid: bool) {
	let invocation = Invocation {
		language: ScriptLanguage::Python,
		source,
		stdin: String::new(),
	};
	assert_eq!(plan(&invocation, Uuid::nil().into()).is_ok(), valid);
}

#[rstest]
#[case(59, false)]
#[case(60, true)]
#[case(MAX_INTERVAL_SECONDS, true)]
#[case(MAX_INTERVAL_SECONDS + 1, false)]
fn a_watcher_runs_every_minute_to_one_year(#[case] every_seconds: i64, #[case] valid: bool) {
	let watcher = Watcher {
		every_seconds,
		cron: None,
	};
	assert_eq!(watcher.validate().is_ok(), valid);
}

/// The next clock time that is at least the gap away; without one, the gap.
#[rstest]
#[case(None, "2026-12-23T01:15:00Z")]
#[case(Some(("0 3 * * *", "Asia/Tokyo")), "2026-12-23T18:00:00Z")]
#[case(Some(("5 * * * *", "UTC")), "2026-12-23T02:05:00Z")]
#[case(Some(("15 * * * *", "UTC")), "2026-12-23T01:15:00Z")]
fn a_watcher_runs_at_clock_times(#[case] cron: Option<(&str, &str)>, #[case] next: &str) {
	let watcher = Watcher {
		every_seconds: 900,
		cron: cron.map(|(expression, time_zone)| WatcherCron {
			expression: expression.into(),
			time_zone: time_zone.into(),
		}),
	};
	watcher.validate().unwrap();
	assert_eq!(
		watcher
			.next_after("2026-12-23T01:00:00Z".parse().unwrap())
			.unwrap(),
		Some(next.parse().unwrap())
	);
}

#[rstest]
#[case("0 3 * *", "UTC")]
#[case("0 3 31 2 *", "UTC")]
#[case("0 3 * * *", "Mars/Base")]
fn a_watcher_refuses_a_clock_time_that_never_comes(#[case] expression: &str, #[case] zone: &str) {
	let watcher: Watcher = serde_json::from_value(json!({
		"every_seconds": 900,
		"cron": {"expression": expression, "time_zone": zone},
	}))
	.unwrap();
	assert!(watcher.validate().is_err());
}

fn decode_writes(commands: &[String], name: &str) -> Vec<u8> {
	// Every chunk is a quoted base64 literal after the file's write command.
	let mut encoded = String::new();
	for command in commands {
		let lines: Vec<&str> = command.lines().collect();
		for (index, line) in lines.iter().enumerate() {
			let shell = line.starts_with("printf '%s' '") && line.ends_with(&format!("/{name}'"));
			let python =
				line.starts_with("with open(\"") && line.contains(&format!("/{name}\", \""));
			if shell {
				encoded.push_str(line.split('\'').nth(3).unwrap());
			} else if python {
				// The data is on the next line of the same command.
				encoded.push_str(lines[index + 1].split('"').nth(1).unwrap());
			}
		}
	}
	STANDARD.decode(encoded).unwrap()
}

#[rstest]
#[case(ScriptLanguage::Shell)]
#[case(ScriptLanguage::Python)]
#[case(ScriptLanguage::TypeScript)]
fn a_small_script_runs_in_one_call(#[case] language: ScriptLanguage) {
	let invocation = Invocation {
		language,
		source: "print('hi')".into(),
		stdin: r#"{"event":{}}"#.into(),
	};
	let commands = plan(&invocation, Uuid::nil().into()).unwrap();
	assert_eq!(commands.len(), 1);
	assert!(commands[0].len() <= 64 * 1024);
	assert_eq!(decode_writes(&commands, "script"), b"print('hi')");
	assert_eq!(decode_writes(&commands, "stdin"), br#"{"event":{}}"#);
}

#[rstest]
#[case(ScriptLanguage::Shell)]
#[case(ScriptLanguage::Python)]
fn a_64_kib_script_and_a_256_kib_event_fit_the_command_limit(#[case] language: ScriptLanguage) {
	let source = "#".repeat(64 * 1024);
	let stdin = "e".repeat(256 * 1024 + 1000);
	let invocation = Invocation {
		language,
		source: source.clone(),
		stdin: stdin.clone(),
	};
	let commands = plan(&invocation, Uuid::nil().into()).unwrap();
	assert!(commands.len() > 2);
	assert!(commands.iter().all(|command| command.len() <= 64 * 1024));
	assert_eq!(decode_writes(&commands, "script"), source.as_bytes());
	assert_eq!(decode_writes(&commands, "stdin"), stdin.as_bytes());
	// The script runs last.
	assert!(
		commands
			.last()
			.unwrap()
			.contains("aidash-duty-script-output")
	);
}

#[rstest]
fn the_calls_of_a_run_have_stable_distinct_keys() {
	let run = Uuid::from_u128(5);
	assert_eq!(call_key(run, 0), call_key(run, 0));
	assert_ne!(call_key(run, 0), call_key(run, 1));
	assert_ne!(call_key(run, 0), call_key(Uuid::from_u128(6), 0));
}

#[rstest]
#[case("\u{1e}aidash-duty-script-output\n{\"action\":\"drop\"}\n", Ok("{\"action\":\"drop\"}\n".to_owned()))]
#[case(
	"[The Python session restarted]\n\u{1e}aidash-duty-script-output\n[]",
	Ok("[]".to_owned())
)]
#[case(
	"\u{1e}aidash-duty-script-output\npartial\n\u{1e}aidash-duty-script-error 2\nTraceback: boom\n",
	Err("the script exited with code 2: Traceback: boom".to_owned())
)]
#[case(
	"\u{1e}aidash-duty-script-output\n\n\u{1e}aidash-duty-script-error 1\n",
	Err("the script exited with code 1".to_owned())
)]
// A traceback names what went wrong in its last line.
#[case(
	&format!(
		"\u{1e}aidash-duty-script-output\n\n\u{1e}aidash-duty-script-error 1\n{}\nRefused: no",
		"å".repeat(600)
	),
	Err(format!("the script exited with code 1: …{}\nRefused: no", "å".repeat(488)))
)]
#[case("base64: invalid input", Err("the script did not run: base64: invalid input".to_owned()))]
fn only_the_scripts_own_stdout_is_its_output(
	#[case] output: &str,
	#[case] expected: std::result::Result<String, String>,
) {
	assert_eq!(script_output(output), expected);
}

/// Each language's operation reads the code from its own field: the Python
/// operation refuses `command`, the shell operation `code` (#1011).
#[rstest]
#[case(ScriptLanguage::Python, "code_interpreter", "code")]
#[case(ScriptLanguage::Shell, "shell", "command")]
#[case(ScriptLanguage::TypeScript, "shell", "command")]
fn each_language_names_its_operation_and_code_field(
	#[case] language: ScriptLanguage,
	#[case] operation: &str,
	#[case] field: &str,
) {
	assert_eq!(language.operation(), operation);
	assert_eq!(language.code_field(), field);
}

#[rstest]
fn script_tool_references_require_exact_unique_versions() {
	assert_eq!(
		script_tool("normalize-invoice@1.2.0").unwrap(),
		crate::registry::EntityRef {
			id: "normalize-invoice".into(),
			version: "1.2.0".into(),
		}
	);
	validate_allowed_script_tools(&["reports.summary@1.0.0".into()]).unwrap();
	for bad in [
		"normalize-invoice",
		"normalize-invoice@latest",
		"normalize-invoice@^1.0.0",
		"@1.0.0",
		"bad name@1.0.0",
	] {
		assert!(validate_script_tool_ref(bad).is_err(), "{bad}");
	}
	assert!(
		validate_allowed_script_tools(&[
			"normalize-invoice@1.0.0".into(),
			"normalize-invoice@1.0.0".into(),
		])
		.is_err()
	);
	assert_eq!(
		serde_json::to_value(ScriptLanguage::TypeScript).unwrap(),
		json!("typescript")
	);
}

/// The variables Deno may read are the ones the TypeScript SDK reads, and the
/// same as for a registered Script tool.
#[rstest]
fn a_typescript_script_may_read_what_the_sdk_reads() {
	let invocation = Invocation {
		language: ScriptLanguage::TypeScript,
		source: "console.log('[]')".into(),
		stdin: String::new(),
	};
	let command = plan(&invocation, Uuid::nil().into()).unwrap().concat();
	let allowed: Vec<&str> = command
		.split_once("--allow-env=")
		.and_then(|(_, rest)| rest.split(['"', ' ']).next())
		.unwrap()
		.split(',')
		.collect();
	assert_eq!(
		allowed,
		[
			"HTTP_PROXY",
			"NO_PROXY",
			"AIDASH_API_URL",
			"AIDASH_WORKSPACE_ID",
			"AIDASH_OPERATION_ID",
			"AIDASH_RUN_ID",
		]
	);
}

#[test]
fn the_poll_reports_an_ordered_batch_and_a_cursor() {
	let batch = PollOutput::parse(json!({"events":[
		{"external_event_key":"first","payload":0},
		{"external_event_key":"second","payload":1}
	], "cursor":6}))
	.unwrap();
	assert_eq!(batch.cursor, json!(6));
	assert_eq!(batch.events[0].external_event_key, "first");
	assert_eq!(batch.events[1].payload, json!(1));
}

#[rstest]
#[case(json!({"events":[] }))]
#[case(json!({"events":[{"external_event_key":" ", "payload":0}], "cursor":0}))]
#[case(json!({"events":[{"external_event_key":"a"}], "cursor":0}))]
#[case(json!({"events":[{"external_event_key":"a","payload":0,"requester":"other"}], "cursor":0}))]
#[case(json!({"events":vec![json!({"external_event_key":"a","payload":0}); 33], "cursor":0}))]
#[case(json!({"events":[{"external_event_key":"a", "payload":"x".repeat(256 * 1024)}], "cursor":0}))]
fn a_malformed_poll_never_advances_the_cursor(#[case] output: Value) {
	assert!(PollOutput::parse(output).is_err());
}
