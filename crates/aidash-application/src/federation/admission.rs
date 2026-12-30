//! Receiver inspection must name exactly the approved direct dependencies.
use crate::{Error, Result};
use aidash_domain::{
	federation::execution::Inspection,
	registry::{
		AgentConfig, EntityRef, Search, execution_contract, execution_exposure, rules::digest,
	},
};
use std::collections::BTreeMap;

pub fn validate_inspection(
	validation: &crate::registry::DefinitionValidation,
	inspection: &Inspection,
	node: &str,
	agent: &EntityRef,
	requirements: &Search,
) -> Result<()> {
	// `node` names the receiving Node; its registry is its Deployment's.
	let deployment = aidash_domain::nodes::NodeAddress::parse(node)?.deployment;
	let deployment = deployment.as_str();
	if inspection.authority_digest.len() != 71
		|| !inspection.authority_digest.starts_with("sha256:")
		|| !inspection.authority_digest.as_bytes()[7..]
			.iter()
			.all(u8::is_ascii_hexdigit)
		|| inspection.node_id != node
		|| inspection.agent.id != agent.id
		|| inspection.agent.version != agent.version
		|| inspection.agent.kind != "agent"
		|| !requirements.matches(&inspection.agent)
	{
		return Err(Error::upstream(
			crate::upstream::Service::Federation,
			"validate receiver inspection",
			"invalid receiver execution inspection",
		));
	}
	let snapshot = &inspection.binding_snapshot;
	snapshot.validate()?;
	if !snapshot.remote
		|| snapshot.agent.registry_deployment != deployment
		|| snapshot.agent.local() != *agent
	{
		return Err(Error::upstream(
			crate::upstream::Service::Federation,
			"validate receiver inspection",
			"receiver Binding placement mismatch",
		));
	}
	let pinned = AgentConfig::from_snapshot(snapshot)?;
	execution_exposure(pinned.exposure).map_err(Error::ExposureRetired)?;
	execution_contract(pinned.projection_version, pinned.harness_contract)
		.map_err(Error::ProjectionRetired)?;
	validation.validate_in(&inspection.agent, true)?;
	let mut expected = BTreeMap::new();
	for pinned in &snapshot.definitions {
		if pinned.identity.registry_deployment != deployment {
			return Err(Error::upstream(
				crate::upstream::Service::Federation,
				"validate receiver inspection",
				"unsupported foreign receiver dependency",
			));
		}
		expected.insert(
			(&pinned.identity.id, &pinned.identity.version),
			pinned.definition.kind.as_str(),
		);
	}
	if inspection.definitions.len() != expected.len() {
		return Err(Error::upstream(
			crate::upstream::Service::Federation,
			"validate receiver inspection",
			"incomplete receiver definitions",
		));
	}
	for definition in &inspection.definitions {
		if definition.metadata.id != definition.entry.id
			|| definition.metadata.version != definition.entry.version
			|| definition.metadata.kind != definition.kind
			|| definition.digest != digest(&serde_json::to_value(&definition.metadata)?)
		{
			return Err(Error::upstream(
				crate::upstream::Service::Federation,
				"validate receiver inspection",
				"receiver definition metadata mismatch",
			));
		}
		if let Some(pinned) = snapshot
			.definitions
			.iter()
			.find(|p| p.identity.local() == definition.entry)
			&& (pinned.digest != definition.digest
				|| serde_json::to_value(&pinned.definition)?
					!= serde_json::to_value(&definition.metadata)?)
		{
			return Err(Error::upstream(
				crate::upstream::Service::Federation,
				"validate receiver inspection",
				"receiver snapshot definition mismatch",
			));
		}

		// Dependencies execute on the receiver. Do not resolve that node's
		// credential environment or executable paths on this source node.
		aidash_domain::policy::identifier(&definition.entry.id)?;
		semver::Version::parse(&definition.entry.version).map_err(|_| {
			Error::upstream(
				crate::upstream::Service::Federation,
				"validate receiver inspection",
				"invalid receiver version",
			)
		})?;
		if expected.remove(&(&definition.entry.id, &definition.entry.version))
			!= Some(definition.kind.as_str())
			|| definition.digest.len() != 71
			|| !definition.digest.starts_with("sha256:")
			|| !definition.digest[7..]
				.bytes()
				.all(|b| b.is_ascii_hexdigit())
		{
			return Err(Error::upstream(
				crate::upstream::Service::Federation,
				"validate receiver inspection",
				"invalid receiver definition",
			));
		}
		if definition.kind == "agent"
			&& definition.digest != digest(&serde_json::to_value(&inspection.agent)?)
		{
			return Err(Error::upstream(
				crate::upstream::Service::Federation,
				"validate receiver inspection",
				"receiver agent digest mismatch",
			));
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests;
