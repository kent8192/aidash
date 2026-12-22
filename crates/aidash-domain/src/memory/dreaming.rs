//! Host-owned Phase 1 decisions. The model cannot select an owner or payer.
use super::{
	Content,
	documents::{MemoryScope, PersonalOwner},
	enrollment::Payer,
};
use crate::nodes::NodeName;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
	pub origin_case_id: Uuid,
	pub origin_run_id: Option<Uuid>,
	pub third_party_restricted: bool,
	pub scope: MemoryScope,
}

impl Origin {
	/// A case is stable across Run retries and derivative publications.
	pub fn independent_evidence(&self) -> Uuid {
		self.origin_case_id
	}
}

pub fn destination(
	owner: PersonalOwner,
	restricted: bool,
	node: &NodeName,
	node_enabled: bool,
	tenant_publication: bool,
) -> MemoryScope {
	if !restricted && matches!(owner, PersonalOwner::Subject(_)) {
		if tenant_publication {
			return MemoryScope::Tenant;
		}
		if node_enabled {
			return MemoryScope::Node(node.clone());
		}
	}
	MemoryScope::Personal(owner)
}

pub const DEFAULT_DAILY_CALLS: i64 = 32;

pub fn deferral(
	enabled: bool,
	pin: Option<&Payer>,
	live: Option<&Payer>,
	remaining: i64,
) -> Option<&'static str> {
	if !enabled {
		Some("disabled")
	} else if pin.is_none() {
		Some("route_unavailable")
	} else if pin != live {
		Some("pinned_route_unavailable")
	} else if remaining <= 0 {
		Some("allowance_exhausted")
	} else {
		None
	}
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Rationale {
	pub human_stated_rationale: Option<String>,
	pub context_inferred_rationale: Option<String>,
}

impl Rationale {
	pub fn approval(response: &Value, context: Option<String>) -> Self {
		let stated = ["rationale", "reason", "comment"]
			.iter()
			.find_map(|key| response[*key].as_str().filter(|s| !s.trim().is_empty()));
		Self {
			human_stated_rationale: stated.map(str::to_owned),
			context_inferred_rationale: context,
		}
	}
}

#[derive(Default)]
pub struct Episode {
	pub facts: Vec<Content>,
	pub incomplete: bool,
}
impl Episode {
	pub fn merge(&mut self, facts: Vec<Content>, incomplete: bool) {
		self.incomplete |= incomplete;
		for fact in facts {
			if let Some(existing) = self.facts.iter_mut().find(|x| {
				x.text == fact.text && x.learning == fact.learning && x.occurred == fact.occurred
			}) {
				existing.evidence.extend(fact.evidence);
				existing.evidence.sort();
				existing.evidence.dedup();
			} else {
				self.facts.push(fact)
			}
		}
	}
	pub fn status(&self) -> &'static str {
		if self.incomplete {
			"partial"
		} else if self.facts.is_empty() {
			"complete_empty"
		} else {
			"complete"
		}
	}
	pub fn markdown(&self) -> String {
		let mut body = String::from("# Memory Episode\n");
		for f in &self.facts {
			body.push_str(&format!("\n- {:?} — {}\n", f.learning, f.text));
		}
		body
	}
	pub fn metadata(
		&self,
		origin: &Origin,
		action: &str,
		system: &str,
		failure: Option<&str>,
		rationale: &Rationale,
	) -> Value {
		self.metadata_with_identity(
			origin, action, system, failure, rationale, None, None, None, None,
		)
	}

	#[allow(clippy::too_many_arguments)]
	pub fn metadata_with_identity(
		&self,
		origin: &Origin,
		action: &str,
		system: &str,
		failure: Option<&str>,
		rationale: &Rationale,
		source_id: Option<Uuid>,
		source_revision: Option<i64>,
		effective_at: Option<chrono::DateTime<chrono::Utc>>,
		canonical_source_key: Option<&str>,
	) -> Value {
		let aliases = self
			.facts
			.iter()
			.flat_map(|f| &f.entities)
			.flat_map(|e| std::iter::once(&e.name).chain(&e.aliases))
			.collect::<BTreeSet<_>>();
		let domains = self
			.facts
			.iter()
			.flat_map(|f| &f.entities)
			.map(|e| &e.category)
			.collect::<BTreeSet<_>>();
		let fact_ids: Vec<Uuid> = match (source_id, source_revision) {
			(Some(sid), Some(rev)) => (0..self.facts.len())
				.map(|ordinal| {
					super::reconciliation::episode_fact_id(sid, rev, &origin.scope, ordinal)
				})
				.collect(),
			_ => Vec::new(),
		};
		let mut value = json!({"origin_case_id":origin.independent_evidence(),"origin_run_id":origin.origin_run_id,
        "third_party_restricted":origin.third_party_restricted,"domain":domains,"system":system,"action":action,
        "aliases":aliases,"failure_kind":failure,"facts":self.facts,
        "human_stated_rationale":rationale.human_stated_rationale,"context_inferred_rationale":rationale.context_inferred_rationale});
		if !fact_ids.is_empty() {
			value["fact_ids"] = json!(fact_ids);
		}
		if let Some(ts) = effective_at {
			value["effective_at"] = json!(ts);
		}
		if let Some(key) = canonical_source_key {
			value["canonical_source_key"] = json!(key);
		}
		if let MemoryScope::Node(node) = &origin.scope {
			value["origin_node"] = json!(node.as_str());
		}
		value
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn limited_sources_and_non_subject_partitions_cannot_be_promoted() {
		let node = NodeName::derived("acme");
		let subject = PersonalOwner::Subject("alice".into());
		for tenant in [true, false] {
			assert_eq!(
				destination(subject.clone(), true, &node, true, tenant),
				MemoryScope::Personal(subject.clone())
			);
		}
		assert_eq!(
			destination(subject.clone(), false, &node, true, false),
			MemoryScope::Node(node.clone())
		);
		assert_eq!(
			destination(subject, false, &node, true, true),
			MemoryScope::Tenant
		);
		let duty_id = Uuid::new_v4();
		let duty = |thread_generation| {
			destination(
				PersonalOwner::Duty {
					duty_id,
					thread_generation,
				},
				false,
				&node,
				true,
				true,
			)
		};
		assert_ne!(duty(1), duty(2));
		let home = PersonalOwner::RemoteParticipant {
			home_node: "home".into(),
			participant: "p".into(),
		};
		assert_eq!(
			destination(home.clone(), false, &node, true, true),
			MemoryScope::Personal(home)
		);
	}
	#[test]
	fn approval_never_attributes_an_inference_to_a_person() {
		let mut decision = json!({"approved":true});
		let inferred = Some("Correction preceded approval".into());
		assert_eq!(
			Rationale::approval(&decision, inferred.clone()).human_stated_rationale,
			None
		);
		decision["reason"] = json!("Within cap");
		assert_eq!(
			Rationale::approval(&decision, inferred.clone()),
			Rationale {
				human_stated_rationale: Some("Within cap".into()),
				context_inferred_rationale: inferred
			}
		);
	}
	#[test]
	fn a_live_alternative_does_not_replace_a_pin() {
		let pin = Payer::ChatGptPlan {
			connection: Uuid::new_v4(),
			identity: Uuid::new_v4(),
		};
		assert_eq!(deferral(true, None, None, 1), Some("route_unavailable"));
		for live in [None, Some(&Payer::DeploymentHosted)] {
			assert_eq!(
				deferral(true, Some(&pin), live, 1),
				Some("pinned_route_unavailable")
			);
		}
		assert_eq!(
			deferral(true, Some(&pin), Some(&pin), 0),
			Some("allowance_exhausted")
		);
		assert_eq!(deferral(true, Some(&pin), Some(&pin), 1), None);
	}
}
