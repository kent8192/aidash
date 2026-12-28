use super::*;
use crate::{
	registry::bindings::BindingOrigin,
	tool::{Settles, ToolEffect},
};
use serde_json::json;

#[test]
fn provider_versions_lifecycle_and_facts_cannot_be_relabelled() {
	let mut descriptor = core_descriptor("aidash://node-a", "shell").unwrap();
	let identity = QualifiedRef::builtin("aidash://node-a", "shell");
	let contract = descriptor.declared_contract(identity.clone()).unwrap();
	descriptor.provider = "core.sandbox@2".into();
	assert!(descriptor.declared_contract(identity.clone()).is_err());
	descriptor.provider = "core.sandbox@1".into();
	descriptor.lifecycle.as_mut().unwrap().poll =
		QualifiedRef::builtin("aidash://node-a", "python_poll");
	// Companion IDs change at installation. Their operation is checked when
	// the complete closure is resolved, rather than inferred from an ID.
	assert!(descriptor.declared_contract(identity).is_ok());
	assert!(contract.authorization.core.is_none());
	let mut value =
		serde_json::to_value(core_descriptor("aidash://node-a", "shell").unwrap()).unwrap();
	value["effect"] = json!("read_only");
	assert!(serde_json::from_value::<ToolDescriptor>(value).is_err());
}
#[test]
fn only_a_descriptors_read_only_declaration_lifts_the_tool_call_approval() {
	for (replay, effect, approval, safe) in [
		("read_only", ToolEffect::ReadOnly, false, true),
		(
			"idempotent",
			ToolEffect::Idempotent(Settles::Person),
			true,
			true,
		),
		("unsafe", ToolEffect::Unsafe(Settles::Person), true, false),
	] {
		let descriptor = ToolDescriptor {
			registry_deployment: "aidash://node-a".into(),
			provider: "integration.http@1".into(),
			operation: "invoke".into(),
			default_alias: "lookup".into(),
			tier: ToolTier::Integration,
			narrow: Narrowing::default(),
			lifecycle: None,
			transport: Some(ToolConfig::Http {
				oauth_connection: None,
				endpoint: "https://example.invalid".into(),
				replay: replay.into(),
				secret: None,
				secret_owner: Default::default(),
			}),
		};
		let contract = descriptor
			.declared_contract(QualifiedRef {
				registry_deployment: "aidash://node-a".into(),
				id: "lookup".into(),
				version: "1.0.0".into(),
			})
			.unwrap();
		assert_eq!(contract.behavior.effect, effect, "{replay}");
		assert_eq!(contract.behavior.tool_call_approval, approval, "{replay}");
		assert_eq!(contract.replay_safe(), safe, "{replay}");
	}
}
#[test]
fn descriptors_can_lower_but_never_raise_provider_concurrency() {
	use crate::tool::Concurrency;
	let declared = |operation: &str, claim| {
		let mut descriptor = core_descriptor("aidash://node-a", operation).unwrap();
		descriptor.narrow.concurrency = claim;
		descriptor.declared_contract(QualifiedRef::builtin("aidash://node-a", operation))
	};
	assert_eq!(
		declared("file_read", Some(Concurrency::SharedRead))
			.unwrap()
			.behavior
			.concurrency,
		Concurrency::SharedRead
	);
	assert!(declared("file_read", Some(Concurrency::Sequential)).is_ok());
	for operation in ["apply_patch", "skill_asset_read", "shell", "outbound_get"] {
		assert!(declared(operation, Some(Concurrency::Sequential)).is_ok());
		assert!(declared(operation, Some(Concurrency::SharedRead)).is_err());
	}
	let mut http = serde_json::to_value(ToolDescriptor {
		registry_deployment: "aidash://node-a".into(),
		provider: "integration.http@1".into(),
		operation: "invoke".into(),
		default_alias: "lookup".into(),
		tier: ToolTier::Integration,
		narrow: Narrowing::default(),
		lifecycle: None,
		transport: Some(ToolConfig::Http {
			oauth_connection: None,
			endpoint: "https://example.invalid".into(),
			replay: "read_only".into(),
			secret: None,
			secret_owner: Default::default(),
		}),
	})
	.unwrap();
	http["narrow"]["concurrency"] = json!("shared_read");
	let http: ToolDescriptor = serde_json::from_value(http).unwrap();
	assert!(
		http.declared_contract(QualifiedRef {
			registry_deployment: "aidash://node-a".into(),
			id: "lookup".into(),
			version: "1.0.0".into(),
		})
		.is_err()
	);
}
#[test]
fn only_implicit_defaults_can_be_excluded_remotely() {
	let descriptor = core_descriptor("aidash://node-a", "duty_list").unwrap();
	let contract = descriptor
		.declared_contract(QualifiedRef::builtin("aidash://node-a", "duty_list"))
		.unwrap();
	assert!(
		remote_exclusion(BindingOrigin::Default, &contract)
			.unwrap()
			.is_some()
	);
	for origin in [
		BindingOrigin::Required,
		BindingOrigin::Explicit,
		BindingOrigin::SkillSupport,
		BindingOrigin::Companion,
	] {
		assert!(remote_exclusion(origin, &contract).is_err());
	}
	let human = core_descriptor("aidash://node-a", "human_request")
		.unwrap()
		.declared_contract(QualifiedRef::builtin("aidash://node-a", "human_request"))
		.unwrap();
	assert!(
		remote_exclusion(BindingOrigin::Required, &human)
			.unwrap()
			.is_none()
	);
}

#[test]
fn script_tool_descriptor_maps_replay_to_effect_and_requires_integration_tier() {
	for (replay, effect, approval, safe) in [
		(
			crate::tool::script::ScriptReplay::ReadOnly,
			ToolEffect::ReadOnly,
			false,
			true,
		),
		(
			crate::tool::script::ScriptReplay::Idempotent,
			ToolEffect::Idempotent(Settles::Person),
			true,
			true,
		),
		(
			crate::tool::script::ScriptReplay::Unsafe,
			ToolEffect::Unsafe(Settles::Person),
			true,
			false,
		),
	] {
		let descriptor = ToolDescriptor {
			registry_deployment: "aidash://node-a".into(),
			provider: "integration.script@1".into(),
			operation: "invoke".into(),
			default_alias: "normalize_invoice".into(),
			tier: ToolTier::Integration,
			narrow: Narrowing::default(),
			lifecycle: None,
			transport: Some(ToolConfig::Script {
				language: crate::tool::script::ScriptLanguage::Python,
				source: "print('{}')".into(),
				dependencies: vec![],
				declared_effects: vec![],
				data_flows: vec![],
				replay,
				input_schema: json!({"type":"object"}),
				output_schema: json!({"type":"object"}),
				examples: vec![crate::tool::script::ScriptExampleTest {
					name: "basic".into(),
					input: json!({}),
					expected_output: Some(json!({})),
					expected_error: None,
					mock_models: std::collections::BTreeMap::new(),
				}],
				bundled_app: None,
				image: None,
			}),
		};
		let contract = descriptor
			.declared_contract(QualifiedRef {
				registry_deployment: "aidash://node-a".into(),
				id: "normalize-invoice".into(),
				version: "1.0.0".into(),
			})
			.unwrap();
		assert_eq!(contract.behavior.effect, effect);
		assert_eq!(contract.behavior.tool_call_approval, approval);
		assert_eq!(contract.replay_safe(), safe);
		let mut wrong_tier = descriptor.clone();
		wrong_tier.tier = ToolTier::Preinstalled;
		assert!(
			wrong_tier
				.declared_contract(QualifiedRef {
					registry_deployment: "aidash://node-a".into(),
					id: "normalize-invoice".into(),
					version: "1.0.0".into(),
				})
				.is_err()
		);
	}
}
