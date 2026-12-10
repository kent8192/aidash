//! Task-local findings reference positions in the exact ACP exchange supplied to the model.
use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

const EVIDENCE_BYTES: usize = 24_000;
const EVENT_BYTES: usize = 2048;
const MAX_FINDINGS: usize = 12;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
	Decision,
	Source,
	OpenQuestion,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Finding {
	pub kind: Kind,
	pub text: String,
	pub records: Vec<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Findings {
	pub items: Vec<Finding>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Evidence {
	pub sequence: u64,
	kind: String,
	data: String,
}

/// Newest relevant evidence first in the budget, presented in original order.
pub fn evidence<'a>(
	records: impl DoubleEndedIterator<Item = (u64, &'a str, &'a Value)>,
) -> Vec<Evidence> {
	let mut used = 0;
	let mut evidence = Vec::new();
	for (sequence, method, payload) in records.rev() {
		let kind = match method {
			"session/prompt" => "session/prompt",
			"session/update" => match payload["sessionUpdate"].as_str() {
				Some(
					kind @ ("agent_message_chunk"
					| "tool_call"
					| "tool_call_update"
					| "plan"
					| "plan_update"
					| "session_message"
					| "session_message_chunk"),
				) => kind,
				_ => continue,
			},
			_ => continue,
		};
		let mut data = payload.to_string();
		let mut end = EVENT_BYTES.min(data.len());
		while !data.is_char_boundary(end) {
			end -= 1;
		}
		if end < data.len() {
			data.truncate(end);
			data.push('…');
		}
		used += data.len() + 96;
		if used > EVIDENCE_BYTES {
			break;
		}
		evidence.push(Evidence {
			sequence,
			kind: kind.into(),
			data,
		});
	}
	evidence.reverse();
	evidence
}

impl Findings {
	pub fn response_format() -> Value {
		json!({"type":"json_schema","json_schema":{"name":"external_agent_findings","strict":true,"schema":{
			"type":"object","additionalProperties":false,"required":["items"],"properties":{
				"items":{"type":"array","items":{"type":"object","additionalProperties":false,
					"required":["kind","text","records"],"properties":{
						"kind":{"type":"string","enum":["decision","source","open_question"]},
						"text":{"type":"string"},
						"records":{"type":"array","items":{"type":"integer"}}
					}
				}}
			}
		}}})
	}

	pub fn checked(mut self, evidence: &[Evidence]) -> Result<Self> {
		if self.items.len() > MAX_FINDINGS {
			return Err(Error::Invalid("too many External Agent findings".into()));
		}
		let allowed: BTreeSet<_> = evidence.iter().map(|row| row.sequence).collect();
		self.items.retain_mut(|item| {
			item.text = item.text.trim().to_owned();
			item.records.sort_unstable();
			item.records.dedup();
			!item.text.is_empty()
				&& item.text.len() <= 700
				&& !item.records.is_empty()
				&& item.records.len() <= 8
				&& item.records.iter().all(|record| allowed.contains(record))
		});
		Ok(self)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_finding_can_only_cite_evidence_supplied_from_the_exchange() {
		let response =
			json!({"sessionUpdate":"agent_message_chunk","content":{"text":"Use Q4 actuals."}});
		let thought =
			json!({"sessionUpdate":"agent_thought_chunk","content":{"text":"Private reasoning."}});
		let supplied = evidence(
			[
				(12, "session/update", &response),
				(13, "session/update", &thought),
			]
			.into_iter(),
		);
		let findings: Findings = serde_json::from_value(json!({"items":[
			{"kind":"decision","text":"Use Q4 actuals.","records":[12,12]},
			{"kind":"source","text":"Unobserved source.","records":[8]},
			{"kind":"open_question","text":"A private lead.","records":[13]}
		]}))
		.unwrap();
		let checked = findings.checked(&supplied).unwrap();
		assert_eq!(checked.items.len(), 1);
		assert_eq!(checked.items[0].records, [12]);
	}
}
