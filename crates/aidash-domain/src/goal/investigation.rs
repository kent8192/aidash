//! Independent Goal assessments. The only terminal output accepted by the
//! completion adapters is a parsed verdict, never a tool call or a limit.
use crate::{Error, Result, provider::ToolCall, registry::EntityRef};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;
pub mod retrieval;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Policy {
	Legacy,
	#[default]
	Investigate,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "JudgmentLimits")]
pub struct Limits {
	pub dispatches: u32,
	pub active_seconds: u32,
}

impl Default for Limits {
	fn default() -> Self {
		Self {
			dispatches: 40,
			active_seconds: 900,
		}
	}
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(rename = "JudgmentSettings")]
pub struct Settings {
	pub defaults: Limits,
	pub ceilings: Limits,
	pub tasks: BTreeMap<Uuid, Limits>,
	/// Root Task ID, then the name in that Task's Topology.
	pub queues: BTreeMap<Uuid, BTreeMap<String, Limits>>,
}

impl Settings {
	pub fn validate(&self) -> Result<()> {
		for l in std::iter::once(&self.defaults)
			.chain(self.tasks.values())
			.chain(self.queues.values().flat_map(|m| m.values()))
		{
			if l.dispatches == 0
				|| l.active_seconds == 0
				|| l.dispatches > self.ceilings.dispatches
				|| l.active_seconds > self.ceilings.active_seconds
			{
				return Err(Error::Invalid(
					"Judgment allowances must be positive and within Tenant ceilings".into(),
				));
			}
		}
		Ok(())
	}

	pub fn limits(&self, task: Uuid, queue: Option<(Uuid, &str)>) -> Limits {
		self.tasks
			.get(&task)
			.or_else(|| {
				let (root, name) = queue?;
				self.queues.get(&root)?.get(name)
			})
			.copied()
			.unwrap_or(self.defaults)
	}
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Attempt {
	pub id: Uuid,
	pub turn: u32,
	pub model: EntityRef,
	pub outcome: Outcome,
	pub active_ms: u64,
	pub cost_nanocredits: Option<i64>,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
	Authorized,
	NotSent,
	Failed,
	Malformed,
	Tools,
	Verdict,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Observation {
	pub turn: u32,
	pub ordinal: usize,
	pub operation: String,
	pub source_run: Option<Uuid>,
	pub target: Option<Uuid>,
	pub result: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Extension {
	pub request: Uuid,
	pub increment: Limits,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Investigation {
	pub id: Uuid,
	pub fingerprint: String,
	pub allowance: Limits,
	pub spent: u32,
	pub active_ms: u64,
	pub turn: u32,
	pub attempts: Vec<Attempt>,
	pub calls: Vec<ToolCall>,
	pub observations: Vec<Observation>,
	pub pending: Option<Extension>,
	pub answered: BTreeSet<Uuid>,
	pub incomplete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct JudgmentActivity {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub judgment: Option<super::Judgment>,
	pub id: Uuid,
	pub dispatches: u32,
	pub active_ms: u64,
	pub costs: Vec<Option<i64>>,
	pub tools: Vec<JudgmentToolActivity>,
	pub incomplete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct JudgmentToolActivity {
	pub turn: u32,
	pub operation: String,
	pub source_run: Option<Uuid>,
	pub target: Option<Uuid>,
	pub denied: bool,
}

impl Investigation {
	pub fn activity(&self) -> JudgmentActivity {
		JudgmentActivity {
			judgment: None,
			id: self.id,
			dispatches: self.spent,
			active_ms: self.active_ms,
			costs: self
				.attempts
				.iter()
				.filter(|a| a.outcome != Outcome::NotSent)
				.map(|a| a.cost_nanocredits)
				.collect(),
			tools: self
				.observations
				.iter()
				.map(|o| JudgmentToolActivity {
					turn: o.turn,
					operation: o.operation.clone(),
					source_run: o.source_run,
					target: o.target,
					denied: o.result.get("refused").is_some(),
				})
				.collect(),
			incomplete: self.incomplete,
		}
	}

	pub fn new(id: Uuid, fingerprint: String, allowance: Limits) -> Self {
		Self {
			id,
			fingerprint,
			allowance,
			spent: 0,
			active_ms: 0,
			turn: 0,
			attempts: vec![],
			calls: vec![],
			observations: vec![],
			pending: None,
			answered: BTreeSet::new(),
			incomplete: false,
		}
	}

	pub fn remaining(&self) -> (u32, u64) {
		(
			self.allowance.dispatches.saturating_sub(self.spent),
			(u64::from(self.allowance.active_seconds) * 1000).saturating_sub(self.active_ms),
		)
	}

	pub fn uncertain(&self) -> bool {
		self.attempts
			.last()
			.is_some_and(|a| a.outcome == Outcome::Authorized)
	}

	pub fn exhausted(&self) -> bool {
		matches!(self.remaining(), (0, _) | (_, 0))
	}

	pub fn reserve(&mut self, id: Uuid, model: EntityRef) -> Result<()> {
		if self.incomplete
			|| self.pending.is_some()
			|| self.uncertain()
			|| self.exhausted()
			|| !self.calls.is_empty()
			|| self
				.attempts
				.iter()
				.any(|a| a.id == id || a.outcome == Outcome::Verdict)
		{
			return Err(Error::Conflict("Judgment dispatch is not eligible".into()));
		}
		self.spent += 1;
		self.attempts.push(Attempt {
			id,
			turn: self.turn,
			model,
			outcome: Outcome::Authorized,
			active_ms: 0,
			cost_nanocredits: None,
		});
		Ok(())
	}

	pub fn settle(
		&mut self,
		id: Uuid,
		outcome: Outcome,
		active_ms: u64,
		cost: Option<i64>,
		calls: Vec<ToolCall>,
	) -> Result<()> {
		let Some(attempt) = self
			.attempts
			.last_mut()
			.filter(|a| a.id == id && a.outcome == Outcome::Authorized)
		else {
			return Err(Error::Conflict("Stale Judgment attempt".into()));
		};
		if outcome == Outcome::Authorized || (outcome == Outcome::Tools) == calls.is_empty() {
			return Err(Error::Invalid("Invalid Judgment response".into()));
		}
		if outcome == Outcome::NotSent {
			self.spent -= 1;
		} else {
			self.active_ms = self.active_ms.saturating_add(active_ms);
			attempt.active_ms = active_ms;
		}
		attempt.outcome = outcome;
		attempt.cost_nanocredits = cost;
		self.calls = calls;
		Ok(())
	}

	/// A result may consume the last millisecond halfway through a batch.
	/// Leave the remaining calls durable but ineligible until an approved extension.
	pub fn next(&self) -> Option<(usize, &ToolCall)> {
		if self.incomplete || self.pending.is_some() || self.uncertain() || self.exhausted() {
			return None;
		}
		let i = self
			.observations
			.iter()
			.rev()
			.take_while(|o| o.turn == self.turn)
			.count();
		self.calls.get(i).map(|call| (i, call))
	}

	/// Fenced by the owning Run lease or the queue's exact prior receipt.
	pub fn observe(&mut self, observation: Observation, active_ms: u64) -> Result<()> {
		if observation.turn != self.turn || self.next().map(|(i, _)| i) != Some(observation.ordinal)
		{
			return Err(Error::Conflict("Stale investigation result".into()));
		}
		self.active_ms = self.active_ms.saturating_add(active_ms);
		let last = observation.ordinal + 1 == self.calls.len();
		self.observations.push(observation);
		if last {
			self.calls.clear();
			self.turn += 1;
		}
		Ok(())
	}

	pub fn extension(&self, ceiling: Limits) -> Option<Limits> {
		if self.incomplete
			|| !self.exhausted()
			|| self.uncertain()
			|| self
				.attempts
				.last()
				.is_some_and(|a| a.outcome == Outcome::Verdict)
		{
			return None;
		}
		let (d, t) = self.remaining();
		let increment = Limits {
			dispatches: if d == 0 {
				ceiling
					.dispatches
					.saturating_sub(self.allowance.dispatches)
					.min(5)
			} else {
				0
			},
			active_seconds: if t == 0 {
				ceiling
					.active_seconds
					.saturating_sub(self.allowance.active_seconds)
					.min(300)
			} else {
				0
			},
		};
		((d > 0 || increment.dispatches > 0) && (t > 0 || increment.active_seconds > 0))
			.then_some(increment)
	}

	pub fn prompt(&self, increment: Limits) -> String {
		format!(
			"Goal verification paused. Used {} of {} dispatches and {} of {} active milliseconds. Approve {} additional dispatches and {} additional active seconds for judgment {}?",
			self.spent,
			self.allowance.dispatches,
			self.active_ms,
			u64::from(self.allowance.active_seconds) * 1000,
			increment.dispatches,
			increment.active_seconds,
			self.id
		)
	}

	pub fn answer(&mut self, request: Uuid, approved: bool, ceiling: Limits) -> bool {
		let Some(ext) = self.pending.as_ref().filter(|e| e.request == request) else {
			return false;
		};
		if !self.answered.insert(request) {
			return false;
		}
		let inc = ext.increment;
		self.pending = None;
		if !approved
			|| !self.extension(ceiling).is_some_and(|max| {
				(max.dispatches == 0) == (inc.dispatches == 0)
					&& (max.active_seconds == 0) == (inc.active_seconds == 0)
					&& inc.dispatches <= max.dispatches
					&& inc.active_seconds <= max.active_seconds
			}) || self.allowance.dispatches > ceiling.dispatches
			|| self.allowance.active_seconds > ceiling.active_seconds
		{
			self.incomplete = true;
		} else {
			self.allowance.dispatches += inc.dispatches;
			self.allowance.active_seconds += inc.active_seconds;
		}
		true
	}

	/// No arguments, model prose, private reasoning or evidence bodies.
	pub fn report(&self) -> Value {
		let tools = self
			.observations
			.iter()
			.map(|o| {
				json!({
					"turn":o.turn,"operation":o.operation,"run":o.source_run,"target":o.target,
					"denied":o.result.get("refused").is_some()
				})
			})
			.collect::<Vec<_>>();
		json!({"id":self.id,"turn":self.turn,"dispatches":self.spent,"active_ms":self.active_ms,
            "allowance":self.allowance,"attempts":self.attempts,"tools":tools,"incomplete":self.incomplete,
            "pending":self.pending})
	}
}

#[cfg(test)]
mod tests;
