use super::*;
use crate::bootstrap::Build;
use aidash_domain::{RunAuthority, WorkspaceId, ids::ExecutionGeneration};
use rstest::rstest;
use serde_json::{Value, json};

const OPENROUTER: &str = "https://openrouter.ai/api/v1";

fn settings() -> Value {
	json!({
		"label": "Aidash",
		"definition": {
			"provider": "openrouter",
			"provider_credential": "openrouter",
			"model_id": "vendor/model",
			"endpoint": OPENROUTER,
			"modalities": ["text"],
			"context_window": 128_000,
			"provider_max_output_tokens": 16_384,
			"cost": {},
		},
	})
}

fn read(settings: &Value, key: Option<&str>) -> Result<Option<DeploymentModel>> {
	parse(Some(settings.to_string()), key.map(Into::into))
}

fn source(provider: &str) -> Source {
	Source::Tenant {
		provider: provider.into(),
	}
}

#[test]
fn without_settings_the_deployment_gives_no_model() {
	assert!(parse(None, None).unwrap().is_none());
}

#[tokio::test]
async fn the_key_goes_to_the_provider_of_the_model_and_nowhere_else() {
	let DeploymentModel { model, access } =
		read(&settings(), Some("operator-key\n")).unwrap().unwrap();
	assert_eq!(model.label, "Aidash");
	assert_eq!(model.definition.model_id, "vendor/model");
	let turn = Context::default();
	let in_a_workspace = Context {
		workspace_id: Some(WorkspaceId::new(Uuid::new_v4())),
		..Context::default()
	};
	let of_a_run = Context {
		run: Some(RunAuthority {
			workspace_id: WorkspaceId::new(Uuid::new_v4()),
			task_id: Uuid::new_v4().into(),
			run_id: Uuid::new_v4().into(),
			generation: ExecutionGeneration::try_from(1_i64).unwrap(),
		}),
		..Context::default()
	};
	let with_a_connection = Context {
		provider_credential_id: Some(Uuid::new_v4()),
		..Context::default()
	};
	OutsideTx::test_root(async |outside| {
		let own = source("openrouter");
		access
			.check(outside, &turn, OPENROUTER, &own)
			.await
			.unwrap();
		let lent = access
			.resolve(outside, &turn, OPENROUTER, &own)
			.await
			.unwrap();
		assert_eq!(lent.endpoint, OPENROUTER);
		assert_eq!(lent.bearer.expose_secret(), "operator-key");
		for (context, endpoint, source) in [
			(&turn, "https://example.com/api/v1", &own),
			(&turn, OPENROUTER, &source("chatgpt")),
			(&turn, OPENROUTER, &Source::Keyless),
			(&in_a_workspace, OPENROUTER, &own),
			(&of_a_run, OPENROUTER, &own),
			(&with_a_connection, OPENROUTER, &own),
		] {
			assert!(
				access
					.check(outside, context, endpoint, source)
					.await
					.is_err()
			);
			assert!(
				access
					.resolve(outside, context, endpoint, source)
					.await
					.is_err()
			);
		}
	})
	.await;
}

#[rstest]
#[case::no_key("/label", json!("Aidash"), None, "go together")]
#[case::empty_key("/label", json!("Aidash"), Some(" "), "go together")]
#[case::label("/label", json!(" "), Some("key"), "needs a label")]
#[case::keyless(
	"/definition/provider_credential",
	Value::Null,
	Some("key"),
	"provider_credential"
)]
#[case::other_host("/definition/endpoint", json!("https://example.com/v1"), Some("key"), "")]
fn wrong_settings_refuse_to_start(
	#[case] pointer: &str,
	#[case] value: Value,
	#[case] key: Option<&str>,
	#[case] refusal: &str,
) {
	let mut settings = settings();
	*settings.pointer_mut(pointer).unwrap() = value;
	let error = read(&settings, key).err().unwrap().to_string();
	assert!(error.contains(refusal), "{error}");
	assert!(!error.contains("operator-key"));
}

/// The settings are those of a process, so this test runs itself again in one of its own.
#[test]
fn the_community_build_reads_the_model_of_the_deployment() {
	const CHILD: &str = "AIDASH_TEST_CONFIGURATOR_MODEL_CHILD";
	if env::var_os(CHILD).is_some() {
		let lent = Build::COMMUNITY.extension.configurator_model().unwrap();
		assert_eq!(lent.unwrap().model.label, "Aidash");
		return;
	}
	let name = "bootstrap::configurator_model::tests::the_community_build_reads_the_model_of_the_deployment";
	let child = std::process::Command::new(env::current_exe().unwrap())
		.args(["--exact", name])
		.env(CHILD, "1")
		.env(MODEL, settings().to_string())
		.env(KEY, "operator-key")
		.output()
		.unwrap();
	let told = String::from_utf8_lossy(&child.stdout);
	assert!(
		child.status.success() && told.contains("1 passed"),
		"{told}"
	);
}
