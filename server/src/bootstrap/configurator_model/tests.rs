use super::*;
use crate::{database::test_root, testing::workspace};
use aidash_application::ports::TenantRepository;
use rstest::rstest;
use secrecy::ExposeSecret;

const KEY: &str = "operator-key-4f9a";

fn command(line: &str) -> Result<Command> {
	let args: Vec<_> = line.split_whitespace().map(str::to_owned).collect();
	Command::parse(&args)
}

#[tokio::test]
async fn a_lent_model_is_set_replaced_and_taken_back_while_the_server_runs() {
	// Arrange
	let (_db, mut store, ws, _) = workspace().await;
	test_root(async |outside| crate::identity::configure_test(&mut store, outside).await)
		.await
		.unwrap();
	let tenant: TenantId = test_root(async |outside| {
		let scope = store.scope(outside, ws).await.unwrap();
		scope.tenant().unwrap().into()
	})
	.await;
	let run = async |line: String, key: &str| {
		let command = command(&line)?;
		test_root(async |outside| command.run(&store, outside, key.as_bytes()).await).await
	};
	let set = |provider: &str, model: &str| {
		format!("set --tenant {tenant} --label Aidash --provider {provider} --model {model}")
	};
	let key_for = async |endpoint: &str| {
		test_root(async |outside| store.lent_key(outside, tenant, endpoint).await).await
	};
	let (anthropic, openai) = ("https://api.anthropic.com/v1", "https://api.openai.com/v1");

	// Act + Assert
	let told = run(set("anthropic", "claude-opus-5-6"), &format!("{KEY}\n"))
		.await
		.unwrap();
	assert!(
		told.contains("claude-opus-5-6") && !told.contains(KEY),
		"{told}"
	);
	assert_eq!(key_for(anthropic).await.unwrap().expose_secret(), KEY);
	assert!(key_for(openai).await.is_err());

	// A key goes to the provider that it was given for, also right after a change.
	run(set("openai", "gpt-6.3-astra"), "another-key")
		.await
		.unwrap();
	assert!(key_for(anthropic).await.is_err());
	assert_eq!(
		key_for(openai).await.unwrap().expose_secret(),
		"another-key"
	);
	let seen = test_root(async |outside| {
		store
			.transact_tenant(outside, tenant, |state, _| {
				Ok(state.registry.operator.clone())
			})
			.await
			.unwrap()
	})
	.await;
	assert_eq!(seen.deployment.unwrap().slug, "gpt-6.3-astra");

	let told = run(format!("clear --tenant {tenant}"), "").await.unwrap();
	assert!(told.contains("lends no model"), "{told}");
	assert!(key_for(openai).await.is_err());
}

#[rstest]
#[case::no_key("anthropic", "claude-opus-5-6", "")]
#[case::two_lines("anthropic", "claude-opus-5-6", "one\ntwo")]
#[case::unknown_provider("mistral", "large", KEY)]
#[case::a_plan_has_no_key("chatgpt", "gpt-6.3-astra", KEY)]
#[tokio::test]
async fn a_wrong_setting_changes_nothing(
	#[case] provider: &str,
	#[case] model: &str,
	#[case] key: &str,
) {
	let (_db, store, ws, _) = workspace().await;
	let tenant: TenantId = test_root(async |outside| {
		let scope = store.scope(outside, ws).await.unwrap();
		scope.tenant().unwrap().into()
	})
	.await;
	let line =
		format!("set --tenant {tenant} --label Aidash --provider {provider} --model {model}");
	let command = command(&line).unwrap();
	let error = test_root(async |outside| command.run(&store, outside, key.as_bytes()).await)
		.await
		.unwrap_err()
		.to_string();
	assert!(!error.contains(KEY), "{error}");
	let lent = test_root(async |outside| store.lent_model(outside, tenant).await).await;
	assert_eq!(lent.unwrap(), None);
}

#[test]
fn a_key_is_no_argument() {
	let tenant = uuid::Uuid::nil();
	let line = format!("set --tenant {tenant} --label A --provider openai --model m --key {KEY}");
	assert!(command(&line).is_err());
}
