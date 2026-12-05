//! The grant pins the route, the agreed Goal and the Run to which questions return.
use crate::{Error, Result, nodes::NodeAddress};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeHandoff {
	pub path: Vec<NodeAddress>,
	pub asking_run: Uuid,
	pub goal: String,
}

impl NodeHandoff {
	pub fn to_node(
		previous: Option<&Self>,
		source: NodeAddress,
		target: NodeAddress,
		asking_run: Uuid,
		goal: &str,
	) -> Result<Self> {
		let mut path = match previous {
			Some(prior) if prior.path.last() == Some(&source) && prior.goal == goal => {
				prior.path.clone()
			}
			Some(_) => {
				return Err(Error::Invalid(
					"A receiving Node must keep the Goal and continue its admitted path.".into(),
				));
			}
			None => vec![source.clone()],
		};
		path.push(target.clone());
		let handoff = Self {
			path,
			asking_run,
			goal: goal.into(),
		};
		handoff.validate(&source, &target, Some(goal))?;
		Ok(handoff)
	}

	pub fn validate(
		&self,
		source: &NodeAddress,
		target: &NodeAddress,
		goal: Option<&str>,
	) -> Result<()> {
		if !self.path.ends_with(&[source.clone(), target.clone()])
			|| self.path.iter().collect::<BTreeSet<_>>().len() != self.path.len()
		{
			return Err(Error::Invalid(
				"Work must follow its admitted path without revisiting a Node.".into(),
			));
		}
		if self.asking_run.is_nil()
			|| crate::goal::validate_goal(Some(&self.goal)).is_err()
			|| Some(self.goal.as_str()) != goal
		{
			return Err(Error::Invalid(
				"A Node handoff must name its asking Run and keep its agreed Goal.".into(),
			));
		}
		Ok(())
	}
}

/// Ordinary Agent grants cannot acquire a Conductor by supplying its Registry id.
pub fn require_target(
	handoff: Option<&NodeHandoff>,
	agent: &crate::registry::EntityRef,
	source: &str,
	target: &str,
	goal: Option<&str>,
) -> Result<()> {
	match handoff {
		Some(route)
			if agent.id == crate::tool::conductor::ID
				&& crate::tool::conductor::supports_version(&agent.version) =>
		{
			route.validate(
				&NodeAddress::parse(source)?,
				&NodeAddress::parse(target)?,
				goal,
			)
		}
		None if agent.id != crate::tool::conductor::ID => Ok(()),
		_ => Err(Error::Invalid(
			"Only a Node handoff may start its receiving Conductor.".into(),
		)),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_onward_grant_keeps_its_goal_and_cannot_revisit_either_previous_node() {
		let node = |seed| NodeAddress::derived("aidash://home-test", seed);
		let (a, b, c) = (node("a"), node("b"), node("c"));
		let run = Uuid::from_u128(1);
		let first =
			NodeHandoff::to_node(None, a.clone(), b.clone(), run, "Check receipts.").unwrap();
		let second =
			NodeHandoff::to_node(Some(&first), b.clone(), c.clone(), run, &first.goal).unwrap();
		assert_eq!(second.path, [a.clone(), b.clone(), c.clone()]);
		for repeated in [a, b.clone(), c.clone()] {
			assert!(
				NodeHandoff::to_node(Some(&second), c.clone(), repeated, run, &first.goal).is_err()
			);
		}
		assert!(NodeHandoff::to_node(Some(&first), b, c, run, "Replace it.").is_err());
	}
}
