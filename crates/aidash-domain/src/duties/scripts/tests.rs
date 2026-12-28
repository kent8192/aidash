use super::*;
use rstest::rstest;
use serde_json::json;

fn script(language: Language, source: &str) -> Script {
	Script {
		language,
		source: source.into(),
	}
}

#[rstest]
#[case(script(Language::Python, "print('{}')"), true)]
#[case(script(Language::Shell, "echo '{\"action\":\"drop\"}'"), true)]
#[case(script(Language::Shell, "   \n"), false)]
#[case(script(Language::Python, "print(1)\0"), false)]
#[case(script(Language::Python, &"#".repeat(MAX_SOURCE_BYTES)), true)]
#[case(script(Language::Python, &"#".repeat(MAX_SOURCE_BYTES + 1)), false)]
fn a_script_has_source_within_64_kib_and_no_nul(#[case] script: Script, #[case] valid: bool) {
	assert_eq!(
		script.validate().is_ok(),
		valid,
		"{:?}",
		script.source.len()
	);
}

/// The next clock time that is at least the gap away; without one, the gap.
#[rstest]
#[case(None, "2026-12-23T01:15:00Z")]
#[case(Some(("0 3 * * *", "Asia/Tokyo")), "2026-12-23T18:00:00Z")]
#[case(Some(("5 * * * *", "UTC")), "2026-12-23T02:05:00Z")]
#[case(Some(("15 * * * *", "UTC")), "2026-12-23T01:15:00Z")]
fn a_watcher_runs_at_clock_times(#[case] cron: Option<(&str, &str)>, #[case] next: &str) {
	let watcher = Watcher {
		script: None,
		every_seconds: 900,
		cron: cron.map(|(expression, time_zone)| WatcherCron {
			expression: expression.into(),
			time_zone: time_zone.into(),
		}),
		while_busy: super::super::events::WhileBusy::Skip,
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
fn a_watcher_refuses_latest_per_key() {
	let watcher = Watcher {
		script: Some(script(Language::Shell, "echo '[]'")),
		every_seconds: 60,
		cron: None,
		while_busy: super::super::events::WhileBusy::LatestPerKey,
	};
	assert!(watcher.validate().is_err());
}

#[rstest]
#[case("")]
#[case("drop")]
#[case(r#"{"action":"merge"}"#)]
#[case(r#"{"action":"drop","extra":1}"#)]
#[case(r#"{"action":"task"}"#)]
#[case(r#"{"action":"task","title":"  "}"#)]
#[case(r#"{"action":"task","title":"Fix CI","conductor":{"goal":" "}}"#)]
#[case(r#"{"action":"task","title":"Fix CI","conductor":{}}"#)]
#[case(r#"{"action":"task","title":"Fix CI","conductor":true}"#)]
#[case(r#"{"action":"deliver","task_id":"not-a-uuid","input":"x"}"#)]
#[case(r#"{"action":"deliver","task_id":"00000000-0000-0000-0000-000000000001","input":""}"#)]
#[case(r#"{"action":"drop"} {"action":"act"}"#)]
#[case(r#"[{"action":"drop"}]"#)]
fn anything_else_a_router_prints_is_refused_with_a_reason(#[case] stdout: &str) {
	let reason = parse_router(stdout).unwrap_err();
	assert!(!reason.is_empty());
	assert!(reason.chars().count() < 400, "{reason}");
}

#[rstest]
fn a_watcher_keeps_32_events_of_at_most_256_kib() {
	let mut entries: Vec<Value> = (0..40).map(|id| json!({"id": id})).collect();
	entries.insert(
		3,
		json!({"blob": "x".repeat(super::super::events::MAX_EVENT_BYTES)}),
	);
	entries.insert(5, json!("not an object"));
	let output = parse_watcher(&serde_json::to_string(&entries).unwrap()).unwrap();
	assert_eq!(output.events.len(), MAX_WATCHER_EVENTS);
	assert_eq!(output.events[0], json!({"id": 0}));
	let dropped = output.dropped.unwrap();
	assert!(dropped.contains("8 past the 32-event limit"), "{dropped}");
	assert!(dropped.contains("1 over"), "{dropped}");
	assert!(dropped.contains("1 not JSON objects"), "{dropped}");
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
#[case(Language::Shell)]
#[case(Language::Python)]
fn a_64_kib_script_and_a_256_kib_event_fit_the_command_limit(#[case] language: Language) {
	let source = "#".repeat(MAX_SOURCE_BYTES);
	let stdin = "e".repeat(256 * 1024 + 1000);
	let invocation = Invocation {
		language,
		source: source.clone(),
		stdin: stdin.clone(),
	};
	let commands = plan(&invocation, &directory(Uuid::nil()));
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
		serde_json::to_value(Language::TypeScript).unwrap(),
		json!("typescript")
	);
	assert_eq!(
		Language::from(ScriptLanguage::TypeScript),
		Language::TypeScript
	);
	assert_eq!(
		ScriptLanguage::from(Language::TypeScript),
		ScriptLanguage::TypeScript
	);
}
