use rstest::rstest;
use serde_json::{Value, json};

use super::{MAX_LOG_BYTES, MAX_LOG_LINES, add_line};

fn line(message: &str) -> Value {
	json!({"ts": "2026-12-22T00:00:00Z", "level": "info", "message": message})
}

#[rstest]
fn a_log_keeps_its_lines_in_order() {
	let mut logs = Vec::new();
	assert!(add_line(&mut logs, line("first")));
	assert!(add_line(&mut logs, line("second")));
	assert_eq!(logs, [line("first"), line("second")]);
}

#[rstest]
#[case::lines(vec![line("x"); MAX_LOG_LINES], line("one more"))]
#[case::bytes(vec![line("x")], line(&"y".repeat(MAX_LOG_BYTES)))]
fn a_full_log_says_so_once_and_takes_nothing_more(
	#[case] mut logs: Vec<Value>,
	#[case] entry: Value,
) {
	let kept = logs.len();
	assert!(!add_line(&mut logs, entry));
	assert_eq!(logs.len(), kept + 1);
	assert_eq!(logs[kept]["truncated"], true);
	// A short line would fit the bytes, but the log already said it ended.
	assert!(!add_line(&mut logs, line("z")));
	assert_eq!(logs.len(), kept + 1);
}
