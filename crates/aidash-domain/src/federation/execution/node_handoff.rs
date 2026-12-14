//! The grant pins the route, the agreed Goal and the Run to which questions return.
use crate::{Error, Result, nodes::NodeAddress};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeHandoff {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub causing_event: Option<i64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub dedup_key: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub trace_id: Option<Uuid>,

	/// Result addresses reserved for this exact Node Task by the sending host.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub delivery_refs: Vec<Uuid>,
	pub path: Vec<NodeAddress>,
	pub asking_run: Uuid,
	pub goal: String,
	/// A named seat pins its approved Agent. Older routes address the Node.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub agent: Option<crate::registry::EntityRef>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub inputs: Vec<ConfirmedInput>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmedInput {
	pub thread: Uuid,
	pub message: Uuid,
	pub attachments: Vec<ConfirmedAttachment>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmedAttachment {
	pub id: Uuid,
	pub sha256: String,
}

impl ConfirmedInput {
	pub fn check_attachment(&self, id: Uuid, record: &serde_json::Value) -> Result<()> {
		if record["message_id"] != serde_json::json!(self.message)
			|| !self.attachments.iter().any(|file| {
				file.id == id && record["sha256"].as_str() == Some(file.sha256.as_str())
			}) {
			return Err(Error::Conflict(
				"Confirmed input attachment changed.".into(),
			));
		}
		Ok(())
	}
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
			causing_event: None,
			dedup_key: None,
			trace_id: None,
			delivery_refs: Vec::new(),
			path,
			asking_run,
			goal: goal.into(),
			agent: None,
			inputs: Vec::new(),
		};
		handoff.validate(&source, &target, Some(goal))?;
		Ok(handoff)
	}

	pub fn input_record(&self, kind: &str, id: Uuid) -> Option<&ConfirmedInput> {
		self.inputs.iter().find(|input| match kind {
			"message" => input.message == id,
			"attachment" => input.attachments.iter().any(|file| file.id == id),
			_ => false,
		})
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
		let mut messages = BTreeSet::new();
		let mut files = BTreeSet::new();
		if self.inputs.iter().any(|input| {
			input.thread.is_nil()
				|| input.message.is_nil()
				|| !messages.insert(input.message)
				|| input.attachments.iter().any(|file| {
					file.id.is_nil()
						|| !files.insert(file.id)
						|| file.sha256.len() != 64
						|| !file.sha256.bytes().all(|b| b.is_ascii_hexdigit())
				})
		}) {
			return Err(Error::Invalid(
				"Invalid confirmed Node handoff inputs.".into(),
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
			if route.agent.as_ref().map_or_else(
				|| agent.id == crate::tool::conductor::ID
					&& crate::tool::conductor::supports_version(&agent.version),
				|named| named == agent && !agent.is_latest() && agent.id != crate::tool::conductor::ID,
			) =>
		{
			route.validate(
				&NodeAddress::parse(source)?,
				&NodeAddress::parse(target)?,
				goal,
			)
		}
		None if agent.id != crate::tool::conductor::ID => Ok(()),
		_ => Err(Error::Invalid(
			"A Node handoff must keep its chosen executor, and only a Node handoff may start its receiving Conductor.".into(),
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

	#[test]
	fn a_confirmed_file_binds_both_its_message_and_digest_on_one_hop() {
		let node = |seed| NodeAddress::derived("aidash://home-test", seed);
		let (a, b, c) = (node("a"), node("b"), node("c"));
		let run = Uuid::from_u128(1);
		let mut handoff =
			NodeHandoff::to_node(None, a.clone(), b.clone(), run, "Check receipts.").unwrap();
		let (thread, message, attachment) =
			(Uuid::from_u128(2), Uuid::from_u128(3), Uuid::from_u128(4));
		let sha256 = "a".repeat(64);
		handoff.inputs.push(ConfirmedInput {
			thread,
			message,
			attachments: vec![ConfirmedAttachment {
				id: attachment,
				sha256: sha256.clone(),
			}],
		});
		handoff.validate(&a, &b, Some("Check receipts.")).unwrap();
		let encoded = serde_json::to_value(&handoff).unwrap();
		let received: NodeHandoff = serde_json::from_value(encoded).unwrap();
		let pin = received.input_record("attachment", attachment).unwrap();
		let mut record = serde_json::json!({"message_id":message,"sha256":sha256});
		assert!(pin.check_attachment(attachment, &record).is_ok());
		record["sha256"] = serde_json::json!("b".repeat(64));
		assert!(pin.check_attachment(attachment, &record).is_err());
		record["sha256"] = serde_json::json!(sha256);
		record["message_id"] = serde_json::json!(Uuid::from_u128(5));
		assert!(pin.check_attachment(attachment, &record).is_err());
		assert!(received.input_record("thread", thread).is_none());
		assert!(
			received
				.input_record("message", Uuid::from_u128(5))
				.is_none()
		);
		let onward = NodeHandoff::to_node(Some(&received), b, c, run, &received.goal).unwrap();
		assert!(onward.inputs.is_empty());
	}
}
