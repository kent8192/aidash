use super::*;

use serde_json::json;
use std::collections::VecDeque;
use std::sync::Mutex;

type Answer = std::result::Result<ScriptReceipt, ScriptFailure>;

fn receipt(status: ScriptStatus) -> ScriptReceipt {
	let ended = status != ScriptStatus::Running;
	let ok = status == ScriptStatus::Completed;
	ScriptReceipt {
		operation_id: Uuid::nil(),
		status,
		ok,
		output: ok.then(|| json!({"total": 1})),
		error: (ended && !ok).then(|| "stopped".into()),
		image_digest: ended.then(|| format!("sha256:{}", "a".repeat(64))),
		termination_confirmed: ended,
	}
}

fn refused(status: u16) -> ScriptFailure {
	ScriptFailure::Remote {
		status,
		message: "no".into(),
	}
}
fn lost() -> ScriptFailure {
	ScriptFailure::Transport(Error::Unavailable("no answer".into()))
}

/// Answers in order; the last question repeats a lost answer.
async fn outcome(
	answers: Vec<Answer>,
	resumed: bool,
	stopped: Option<ScriptReceipt>,
) -> ScriptOutcome {
	let command = Answers {
		answers: Mutex::new(answers.into()),
		resumed: Mutex::new(resumed),
		stopped,
	};
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let limit = Duration::from_secs(600);
			follow(outside, Uuid::nil(), limit, resumed, &command).await
		},
	))
	.await
}

struct Answers {
	answers: Mutex<VecDeque<Answer>>,
	resumed: Mutex<bool>,
	stopped: Option<ScriptReceipt>,
}

#[async_trait]
impl Command for Answers {
	async fn ask(&self, _: &mut OutsideTx, resumed: bool) -> Answer {
		let mut expected = self.resumed.lock().unwrap();
		assert_eq!(*expected, resumed);
		*expected = true;
		let answer = self.answers.lock().unwrap().pop_front();
		answer.unwrap_or_else(|| Err(lost()))
	}
	async fn stop(&self, _: &mut OutsideTx) -> Option<ScriptReceipt> {
		self.stopped.clone()
	}
}

#[tokio::test(start_paused = true)]
async fn a_command_is_followed_until_it_ends() {
	let ended = receipt(ScriptStatus::Completed);
	assert_eq!(
		outcome(
			vec![
				Ok(receipt(ScriptStatus::Running)),
				Err(lost()),
				Ok(ended.clone())
			],
			false,
			None
		)
		.await,
		ScriptOutcome::Ended(ended)
	);
}

#[tokio::test(start_paused = true)]
async fn only_a_first_refusal_proves_that_nothing_started() {
	assert!(matches!(
		outcome(vec![Err(refused(409))], false, None).await,
		ScriptOutcome::Refused(_)
	));
	for (answers, resumed) in [
		(vec![Err(refused(500))], false),
		(vec![Err(refused(409))], true),
		(vec![Err(lost()), Err(refused(409))], false),
		(
			vec![Ok(receipt(ScriptStatus::Running)), Err(refused(409))],
			false,
		),
		(vec![], false),
	] {
		assert!(matches!(
			outcome(answers, resumed, None).await,
			ScriptOutcome::Unknown(_)
		));
	}
}

#[tokio::test(start_paused = true)]
async fn a_confirmed_stop_settles_an_unknown_end() {
	let stopped = receipt(ScriptStatus::Cancelled);
	assert_eq!(
		outcome(vec![], false, Some(stopped.clone())).await,
		ScriptOutcome::Ended(stopped)
	);
}

#[tokio::test(start_paused = true)]
async fn an_incomplete_receipt_is_never_a_result() {
	let mut bare = receipt(ScriptStatus::Completed);
	bare.image_digest = None;
	assert!(matches!(
		outcome(vec![Ok(bare)], false, None).await,
		ScriptOutcome::Unknown(_)
	));
}

#[tokio::test(start_paused = true)]
async fn stop_of_another_operation_does_not_settle_the_call() {
	let mut unrelated = receipt(ScriptStatus::Cancelled);
	unrelated.operation_id = Uuid::new_v4();
	assert!(matches!(
		outcome(vec![Err(lost())], false, Some(unrelated)).await,
		ScriptOutcome::Unknown(_)
	));
}

#[test]
fn a_call_survives_takeover_but_different_inputs_or_a_different_caller_do_not_match() {
	let workspace_id = Uuid::new_v4().into();
	let authority = RunAuthority {
		workspace_id,
		task_id: Uuid::new_v4().into(),
		run_id: Uuid::new_v4().into(),
		generation: aidash_domain::ExecutionGeneration::FIRST,
	};
	let mut call = ScriptCall {
		workspace_id,
		caller: ScriptCaller::Run(authority),
		script_tool_id: Uuid::new_v4(),
		idempotency_key: "step".into(),
		input: json!({"x":1}),
	};
	let first = call.request_sha256().unwrap();
	call.caller = ScriptCaller::Run(RunAuthority {
		generation: authority.generation.next().unwrap(),
		..authority
	});
	assert_eq!(call.request_sha256().unwrap(), first);
	call.input = json!({"x":2});
	assert_ne!(call.request_sha256().unwrap(), first);
	call.input = json!({"x":1});
	call.caller = ScriptCaller::Duty(Uuid::new_v4().into());
	assert_ne!(call.request_sha256().unwrap(), first);
	call.caller = ScriptCaller::Run(RunAuthority {
		workspace_id: Uuid::new_v4().into(),
		..authority
	});
	assert!(call.request_sha256().is_err());
}

fn version() -> ScriptVersion {
	let digest = aidash_domain::digest::raw_hex_sha256(b"abc");
	let config = serde_json::from_value(json!({
	 "language":"python","source":"print(1)","replay":"read_only",
	 "input_schema":{"type":"object"},"output_schema":{"type":"integer"},
	 "examples":[{"name":"one","input":{},"expected_output":1}],
	 "declared_effects":["records:read"],
	 "dependencies":[{"ecosystem":"pypi","name":"helper","version":"1.0.0","sha256":digest}]
	}))
	.unwrap();
	ScriptVersion {
		tenant_id: Uuid::new_v4().into(),
		id: Uuid::new_v4(),
		reference: QualifiedRef {
			id: "example".into(),
			version: "1.0.0".into(),
		},
		description: "Answers one".into(),
		config,
		artifacts: vec![ScriptArtifact {
			ecosystem: "pypi".into(),
			name: "helper".into(),
			version: "1.0.0".into(),
			filename: "helper.whl".into(),
			size: 3,
			digest,
			data: "YWJj".into(),
		}],
	}
}

#[test]
fn a_version_refuses_a_damaged_dependency_and_undeclared_effects() {
	let mut version = version();
	version.validate().unwrap();
	version
		.require_effect(version.tenant_id, &DeclaredEffect::RecordsRead)
		.unwrap();
	assert!(
		version
			.require_effect(version.tenant_id, &DeclaredEffect::RecordsWrite)
			.is_err()
	);
	assert!(
		version
			.require_effect(Uuid::new_v4().into(), &DeclaredEffect::RecordsRead)
			.is_err()
	);
	version.artifacts[0].data = "QUJD".into();
	assert!(version.validate().is_err());
}

#[derive(Default)]
struct Registry {
	saved: Mutex<u32>,
	answers: Mutex<VecDeque<ScriptReceipt>>,
}

#[async_trait]
impl ScriptRepository for Registry {
	async fn save(&self, _: TenantAccess, _: &ScriptVersion) -> Result<()> {
		*self.saved.lock().unwrap() += 1;
		Ok(())
	}
	async fn list(&self, _: TenantAccess) -> Result<Vec<ScriptVersion>> {
		unreachable!("registration lists nothing")
	}
	async fn version(&self, _: &ScriptCall) -> Result<(TenantId, ScriptVersion)> {
		Ok((Uuid::nil().into(), version()))
	}
	async fn reserve(&self, _: &ScriptCall, _: &str) -> Result<ScriptAdmission> {
		unreachable!("a refused call reserves nothing")
	}
	async fn settle(&self, _: &ScriptCall, _: Uuid, _: ScriptOutcome) -> Result<ScriptOutcome> {
		unreachable!("a refused call settles nothing")
	}
}

#[async_trait]
impl ScriptRunner for Registry {
	async fn example(
		&self,
		_: &mut OutsideTx,
		operation_id: Uuid,
		_: &ScriptVersion,
		_: &Value,
	) -> Result<ScriptReceipt> {
		let receipt = self.answers.lock().unwrap().pop_front();
		Ok(ScriptReceipt {
			operation_id,
			..receipt.expect("no more examples")
		})
	}
	async fn start_or_poll(&self, _: &mut OutsideTx, _: &ScriptRun<'_>) -> Answer {
		unreachable!("a refused call starts nothing")
	}
	async fn stop(&self, _: &mut OutsideTx, _: &ScriptRun<'_>) -> Result<ScriptReceipt> {
		unreachable!("a refused call starts nothing")
	}
}

#[tokio::test]
async fn an_administrator_saves_a_script_only_after_its_examples_passed() {
	use crate::test_support::tenant_owner;
	let version = version();
	let owner = tenant_owner(version.tenant_id);
	let answered = |total: i64| ScriptReceipt {
		output: Some(json!(total)),
		..receipt(ScriptStatus::Completed)
	};
	OutsideTx::test_root(async |outside| {
		for (by, answers, saved) in [
			(owner, vec![answered(2)], 0),
			(tenant_owner(Uuid::new_v4().into()), vec![], 0),
			(owner, vec![answered(1)], 1),
		] {
			let registry = Registry::default();
			registry.answers.lock().unwrap().extend(answers);
			let registered = register(outside, &registry, &registry, by, &version).await;
			assert_eq!(registered.is_ok(), saved == 1);
			assert_eq!(*registry.saved.lock().unwrap(), saved);
			assert!(registry.answers.lock().unwrap().is_empty());
		}
	})
	.await;
}

#[tokio::test]
async fn a_script_of_another_tenant_never_starts() {
	let registry = Registry::default();
	let call = ScriptCall::duty(
		Uuid::new_v4().into(),
		Uuid::new_v4().into(),
		Uuid::new_v4(),
		"step".into(),
		json!({}),
	);
	let refused =
		OutsideTx::test_root(async |outside| invoke(outside, &registry, &registry, &call).await)
			.await;
	assert!(matches!(
		refused,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
}
