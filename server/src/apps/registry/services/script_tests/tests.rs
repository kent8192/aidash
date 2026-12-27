use super::*;
use crate::database::{run_owner, run_root};
use async_trait::async_trait;
use rstest::rstest;
use serde_json::json;
use std::sync::Mutex;

const IMAGE: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// Answers every test with `result` and keeps what it was asked.
struct Runner {
	result: Value,
	asked: Mutex<Vec<Value>>,
}

#[async_trait]
impl RunnerTransport for Runner {
	async fn request(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: &str,
		path: &str,
		body: Option<&Value>,
	) -> aidash_application::Result<Value> {
		assert_eq!(path, aidash_application::script_tools::protocol::TEST_PATH);
		let body = body.cloned().unwrap();
		let mut reply = self.result.clone();
		reply["operation_id"] = body["operation_id"].clone();
		self.asked.lock().unwrap().push(body);
		Ok(reply)
	}
}

fn runner(status: &str, output: Option<Value>, error: Option<&str>) -> Runner {
	let mut result = json!({
		"status": status, "ok": output.is_some(), "error": error,
		"image_digest": IMAGE, "termination_confirmed": true,
	});
	if let Some(output) = output {
		result["output"] = output;
	}
	Runner {
		result,
		asked: Mutex::default(),
	}
}

fn config(example: Value) -> ScriptToolConfig {
	serde_json::from_value(json!({
		"language": "python", "source": "print(1)", "replay": "read_only",
		"declared_effects": ["model:classifier"],
		"input_schema": {"type": "object"},
		"output_schema": {"type": "object", "required": ["total"]},
		"examples": [example],
	}))
	.unwrap()
}

async fn run(runner: &Runner, example: Value) -> Result<ExampleTestReport> {
	run_owner(run_root(async |outside| {
		run_example_tests(outside, runner, &config(example), &[], SUBJECT).await
	}))
	.await
}

const SUBJECT: Subject<'static> = Subject {
	tenant: "acme",
	tool_id: "sum",
	tool_version: "1.0.0",
};

#[rstest]
#[case::same(json!({"expected_output": {"total": 1}}), runner("completed", Some(json!({"total": 1})), None), true)]
#[case::other(json!({"expected_output": {"total": 1}}), runner("completed", Some(json!({"total": 2})), None), false)]
#[case::shape(json!({"expected_output": {"total": 1}}), runner("completed", Some(json!({"sum": 1})), None), false)]
#[case::failed(json!({"expected_output": {"total": 1}}), runner("failed", None, Some("boom")), false)]
#[case::refusal(json!({"expected_error": "boom"}), runner("failed", None, Some("a boom")), true)]
#[case::other_refusal(json!({"expected_error": "boom"}), runner("failed", None, Some("bang")), false)]
#[case::no_refusal(json!({"expected_error": "boom"}), runner("completed", Some(json!({"total": 1})), None), false)]
#[tokio::test]
async fn an_example_passes_only_with_the_result_it_promises(
	#[case] mut example: Value,
	#[case] runner: Runner,
	#[case] passes: bool,
) {
	example["name"] = json!("one");
	example["input"] = json!({"rows": [1]});
	example["mock_models"] = json!({"classifier": [{"label": "a"}]});
	let report = run(&runner, example).await.unwrap();
	assert_eq!(report.receipts[0].passed, passes, "{report:?}");
	assert_eq!(report.receipts[0].image_digest, IMAGE);
	assert_eq!(refuse_failed(&report).is_ok(), passes);
	let asked = runner.asked.lock().unwrap();
	assert_eq!(
		asked[0]["mock_models"],
		json!({"classifier": [{"label": "a"}]})
	);
	assert_eq!(asked[0]["program"]["effects"], json!(["model:classifier"]));
}

#[rstest]
#[tokio::test]
async fn an_example_that_promises_another_shape_is_not_run() {
	let runner = runner("completed", Some(json!({"sum": 1})), None);
	let example = json!({"name": "one", "input": {}, "expected_output": {"sum": 1}});
	assert!(run(&runner, example).await.is_err());
	assert!(runner.asked.lock().unwrap().is_empty());
}

#[rstest]
#[tokio::test]
async fn a_test_without_an_observed_image_is_not_a_receipt() {
	let mut runner = runner("completed", Some(json!({"total": 1})), None);
	runner.result["image_digest"] = Value::Null;
	let example = json!({"name": "one", "input": {}, "expected_output": {"total": 1}});
	assert!(run(&runner, example).await.is_err());
	assert!(refuse_failed(&ExampleTestReport { receipts: vec![] }).is_err());
}

#[test]
fn the_examples_of_a_version_share_the_time_of_one_command() {
	let left = |seconds| remaining(Duration::from_secs(seconds)).map(NonZeroU32::get);
	assert_eq!(left(0), Some(600));
	assert_eq!(left(590), Some(10));
	assert_eq!(left(600), None);
	assert_eq!(left(u64::MAX), None);
}
