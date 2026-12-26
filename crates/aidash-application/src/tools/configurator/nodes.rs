//! Resolve local Node arguments before route expansion, typed decoding or publication.
//! A registration's source_node and Nodes inside Registry definitions keep their own contracts.
use aidash_domain::coordination::configuration::ConfiguratorRefusal;
use aidash_domain::{Error, Result, nodes::DeploymentId};
use serde_json::Value;

pub fn normalize_nodes(deployment: &DeploymentId, name: &str, input: &mut Value) -> Result<()> {
	match name {
		"node_update" | "catalog_review_approve" => field(deployment, input, "/node")?,
		"node_registration" => {
			field(deployment, input, "/node")?;
			field(deployment, input, "/peer_mapping/node")?;
		}
		"budget_set" => field(deployment, input, "/definition/scope/node")?,
		"catalog_approve" => approval(deployment, input)?,
		"agent_create" | "agent_plugin_add" | "skill_add" => {
			for key in ["approval", "skill_approval"] {
				if let Some(value) = input.get_mut(key) {
					approval(deployment, value)?;
				}
			}
		}
		"aidash_api" => api_body(deployment, input)?,
		_ => {}
	}
	Ok(())
}

fn field(deployment: &DeploymentId, input: &mut Value, pointer: &str) -> Result<()> {
	if let Some(Value::String(value)) = input.pointer_mut(pointer) {
		*value = deployment.parse_tool_node(value)?.into_string();
	}
	Ok(())
}

fn approval(deployment: &DeploymentId, input: &mut Value) -> Result<()> {
	field(deployment, input, "/node")?;
	if let Some(Value::Object(revisions)) = input.get_mut("expected_node_revisions") {
		for (key, revision) in std::mem::take(revisions) {
			let node = deployment.parse_tool_node(&key)?.into_string();
			if revisions.insert(node, revision).is_some() {
				return Err(Error::ToolRefused(
					ConfiguratorRefusal::NodeListedTwice.refused(),
				));
			}
		}
	}
	Ok(())
}

fn api_body(deployment: &DeploymentId, input: &mut Value) -> Result<()> {
	let path = input["path"].as_str().unwrap_or_default();
	let path = path
		.split_once('?')
		.map_or(path, |(path, _)| path)
		.to_owned();
	let Some(body) = input.get_mut("body") else {
		return Ok(());
	};
	let parts: Vec<_> = path.split('/').collect();
	match parts.as_slice() {
		["", "api", "threads"] => {
			field(deployment, body, "/node")?;
			if body["target_kind"] == "node" {
				field(deployment, body, "/target/id")?;
			}
		}
		["", "api", "scratch-spaces"]
		| ["", "api", "marketplace", "approval-sets"]
		| ["", "api", "tenants", _, "configurator", "threads"]
		| ["", "api", "authorization", _, "peer-mappings"] => field(deployment, body, "/node")?,
		["", "api", "tenants", _, "budgets", ..] => field(deployment, body, "/scope/node")?,
		["", "api", "authorization", _] => {
			if let Some(Value::Object(subjects)) = body.pointer_mut("/bundle/subjects") {
				for subject in subjects.values_mut() {
					field(deployment, subject, "/node")?;
				}
			}
		}
		["", "api", "authorization", _, "catalog", ..] => {
			approval(deployment, body)?;
			for key in ["approvals", "items", "installations"] {
				let Some(Value::Array(items)) = body.get_mut(key) else {
					continue;
				};
				for item in items {
					approval(deployment, item)?;
				}
			}
		}
		_ => {}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[test]
	fn registration_resolves_only_the_receiving_node() {
		let deployment = DeploymentId::parse("aidash://books").unwrap();
		let local = "aidash://books/silent-owl-0civ1vjb";
		let remote = "aidash://other/silent-owl-0civ1vjb";
		let mut input = json!({"node":local, "peer_mapping":{"node":local, "source_node":remote}});
		normalize_nodes(&deployment, "node_registration", &mut input).unwrap();
		assert_eq!(input["node"], "silent-owl-0civ1vjb");
		assert_eq!(input["peer_mapping"]["node"], input["node"]);
		assert_eq!(input["peer_mapping"]["source_node"], remote);
	}

	#[test]
	fn publication_resolves_both_approvals_and_refuses_duplicate_revision_keys() {
		let deployment = DeploymentId::parse("aidash://books").unwrap();
		let local = "aidash://books/silent-owl-0civ1vjb";
		let approval = json!({"node":local, "expected_node_revisions":{(local): 3}});
		let mut input = json!({"approval":approval, "skill_approval":approval});
		normalize_nodes(&deployment, "skill_add", &mut input).unwrap();
		assert_eq!(
			input["approval"],
			json!({"node":"silent-owl-0civ1vjb",
			"expected_node_revisions":{"silent-owl-0civ1vjb":3}})
		);
		assert_eq!(input["skill_approval"], input["approval"]);
		input["skill_approval"]["expected_node_revisions"][local] = json!(4);
		assert!(
			matches!(normalize_nodes(&deployment, "skill_add", &mut input),
			Err(Error::ToolRefused(refusal)) if refusal == ConfiguratorRefusal::NodeListedTwice.refused())
		);
	}
}
