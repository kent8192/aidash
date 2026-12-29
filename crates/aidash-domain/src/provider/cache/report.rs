//! One reducer for a Workspace-authorized diagnostic export and the HTTP read.
//! The Usage Record is authoritative for hit counts including late settlement.
//! Each expired measurement group fills its own day and purpose only.
use super::{Cause, Counter, Evidence, Rate, Totals};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
	/// A Node-owned Model Call can have several sources and no owning Run.
	pub run_id: Option<Uuid>,
	pub agent_id: Option<String>,
	pub model_id: String,
	pub model_version: String,
	pub purpose: String,
	#[serde(default)]
	pub input_tokens: Option<u64>,
	#[serde(default)]
	pub cache_read_tokens: Option<u64>,
	#[serde(default)]
	pub outcome: Option<String>,
	#[serde(default)]
	pub rejection_class: Option<String>,
	#[serde(default)]
	pub evidence: Option<Evidence>,
	#[serde(default)]
	pub summary_bytes: Option<u64>,
	#[serde(default)]
	pub daily: Option<Totals>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(rename = "NativeCacheBreakdown")]
pub struct Breakdown {
	pub attempts: u64,
	pub diagnostics: u64,
	pub pre_dispatch_rejections: u64,
	pub coverage: Option<f64>,
	pub hit: Rate,
	/// Reads capped at the full preceding input for each linked pair.
	pub previous_input: Rate,
	pub reuse: Rate,
	pub preservation: Rate,
	pub causes: BTreeMap<Cause, u64>,
	pub lost_tokens: BTreeMap<Cause, u64>,
	pub unknown_loss: u64,
	pub uncertain_output_tokens: Option<u64>,
	pub summary_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(rename = "NativeCacheReport")]
pub struct Report {
	pub overall: Breakdown,
	pub by_purpose: BTreeMap<String, Breakdown>,
	pub by_model: BTreeMap<String, Breakdown>,
	pub by_agent: BTreeMap<String, Breakdown>,
	pub by_run: BTreeMap<Uuid, Breakdown>,
}

impl Totals {
	fn breakdown(self) -> Breakdown {
		let dispatched = self.attempts.saturating_sub(self.pre_dispatch_rejections);
		let complete = |n: u64| dispatched > 0 && n == dispatched;
		Breakdown {
			attempts: self.attempts,
			diagnostics: self.diagnostics,
			pre_dispatch_rejections: self.pre_dispatch_rejections,
			coverage: (self.attempts > 0).then(|| self.diagnostics as f64 / self.attempts as f64),
			hit: self.hit.report(95),
			previous_input: self.previous_input().report_basis_points(9_999),
			reuse: self.reuse.report(99),
			preservation: self.preservation.report(100),
			causes: self.causes,
			lost_tokens: self.lost_tokens,
			unknown_loss: self.unknown_loss,
			uncertain_output_tokens: complete(self.output_observations)
				.then_some(self.uncertain_output_tokens),
			summary_bytes: complete(self.summary_observations).then_some(self.summary_bytes),
		}
	}
}

#[derive(Default)]
struct Bucket {
	physical: u64,
	not_dispatched: u64,
	hit: Counter,
	evidence: Totals,
}

impl Bucket {
	fn add(&mut self, row: Row) {
		if let Some(daily) = row.daily {
			self.evidence.merge(&daily);
			return;
		}
		// The local rejection class is authoritative even when dispatch
		// stopped before the adapter could produce any witness.
		if row.outcome.as_deref() == Some("rejected")
			&& row.rejection_class.as_deref() == Some("not_dispatched")
			&& row.input_tokens.is_none()
			&& row.cache_read_tokens.is_none()
		{
			self.not_dispatched += 1;
			return;
		}
		self.physical += 1;
		let evidence = row.evidence.filter(|e| {
			e.agrees_with_dispatch(
				row.outcome.as_deref(),
				row.rejection_class.as_deref(),
				row.input_tokens,
				row.cache_read_tokens,
			)
		});
		if !evidence.as_ref().is_some_and(|e| e.pre_dispatch_rejection) {
			self.hit.observe(
				row.cache_read_tokens,
				row.input_tokens,
				evidence.as_ref().and_then(|e| e.input_upper_bound),
			);
		}
		if let Some(e) = evidence {
			self.evidence.observe(
				row.input_tokens,
				row.cache_read_tokens,
				Some(&e),
				row.summary_bytes,
			);
		}
	}
	fn finish(mut self) -> Totals {
		// The outer join also includes attempts whose diagnostic failed.
		// Roll-ups have no prompt identity or attempt identifier. Count only
		// gaps left after incorporating every group in this filter.
		let mut totals = std::mem::take(&mut self.evidence);
		if totals.attempts > self.physical {
			// Inconsistent exports must not certify either prefix metric.
			totals = Totals::default();
		}
		for _ in totals.attempts..self.physical {
			totals.observe(None, None, None, None);
		}
		totals.hit = self.hit;
		totals.attempts += self.not_dispatched;
		totals.pre_dispatch_rejections += self.not_dispatched;
		totals
	}
}

type Group = (Option<Uuid>, Option<String>, String, String);

#[derive(Default)]
pub struct Builder {
	groups: BTreeMap<Group, Bucket>,
}

fn breakdowns<K: Ord>(map: BTreeMap<K, Totals>) -> BTreeMap<K, Breakdown> {
	map.into_iter().map(|(k, v)| (k, v.breakdown())).collect()
}

impl Builder {
	pub fn add(&mut self, row: Row) {
		let model = format!("{}@{}", row.model_id, row.model_version);
		self.groups
			.entry((row.run_id, row.agent_id.clone(), model, row.purpose.clone()))
			.or_default()
			.add(row);
	}
	pub fn finish(self) -> Report {
		let mut overall = Totals::default();
		let mut by_purpose = BTreeMap::<_, Totals>::new();
		let mut by_model = BTreeMap::<_, Totals>::new();
		let mut by_agent = BTreeMap::<_, Totals>::new();
		let mut by_run = BTreeMap::<_, Totals>::new();
		for ((run, agent, model, purpose), bucket) in self.groups {
			let totals = bucket.finish();
			overall.merge(&totals);
			by_purpose.entry(purpose).or_default().merge(&totals);
			by_model.entry(model).or_default().merge(&totals);
			if let Some(agent) = agent {
				by_agent.entry(agent).or_default().merge(&totals);
			}
			if let Some(run) = run {
				by_run.entry(run).or_default().merge(&totals);
			}
		}
		Report {
			overall: overall.breakdown(),
			by_purpose: breakdowns(by_purpose),
			by_model: breakdowns(by_model),
			by_agent: breakdowns(by_agent),
			by_run: breakdowns(by_run),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::provider::cache::Verdict;
	use rstest::rstest;
	use serde_json::json;

	#[rstest]
	fn previous_input_includes_rewrites_and_limits_surplus_to_its_pair() {
		let mut totals = Totals::default();
		let first = Evidence {
			cause: Cause::Initial,
			..Default::default()
		};
		totals.observe(Some(20_000), Some(0), Some(&first), Some(0));
		let next = Evidence {
			cause: Cause::NewInput,
			previous: Some(Uuid::nil()),
			previous_input_tokens: Some(20_000),
			eligible_tokens: Some(20_000),
			..Default::default()
		};
		totals.observe(Some(25_000), Some(19_997), Some(&next), Some(0));
		assert_eq!(
			totals.clone().breakdown().previous_input.verdict,
			Verdict::Miss
		);
		let folded = Evidence {
			cause: Cause::Compaction,
			previous_input_tokens: Some(25_000),
			eligible_tokens: Some(8_000),
			reused_tokens: Some(7_000),
			..next
		};
		let mut daily = Totals::default();
		daily.observe(Some(30_000), Some(29_000), Some(&folded), Some(0));
		totals.merge(&daily);
		let report = totals.clone().breakdown();
		assert_eq!(report.previous_input.numerator, 44_997);
		assert_eq!(report.previous_input.denominator, 45_000);
		assert_eq!(report.previous_input.verdict, Verdict::Pass);
		assert_eq!(report.hit.denominator, 75_000);
		assert_eq!(report.reuse.rate, None);
		let mut old = serde_json::to_value(&daily).unwrap();
		old.as_object_mut().unwrap().remove("paired_reads");
		totals.merge(&serde_json::from_value(old).unwrap());
		assert_eq!(
			totals.breakdown().previous_input.verdict,
			Verdict::Insufficient
		);
	}

	#[rstest]
	fn a_shorter_prompt_cannot_recover_the_whole_previous_input_even_with_missing_reads() {
		let mut totals = Totals::default();
		let evidence = Evidence {
			previous: Some(Uuid::nil()),
			previous_input_tokens: Some(10_000),
			cause: Cause::Compaction,
			..Default::default()
		};
		totals.observe(Some(4_000), None, Some(&evidence), None);
		let prior = totals.breakdown().previous_input;
		assert_eq!(prior.rate, None);
		assert_eq!(prior.upper_bound, Some(0.4));
		assert_eq!(prior.verdict, Verdict::Miss);
	}

	#[rstest]
	fn previous_input_threshold_uses_counts_before_rounding() {
		let mut totals = Totals::default();
		let mut evidence = Evidence {
			previous: Some(Uuid::nil()),
			previous_input_tokens: Some(10_000),
			cause: Cause::NewInput,
			..Default::default()
		};
		totals.observe(Some(11_000), Some(9_999), Some(&evidence), None);
		assert_eq!(
			totals.clone().breakdown().previous_input.verdict,
			Verdict::Pass
		);
		evidence.previous_input_tokens = Some(9_999);
		totals.observe(Some(15_000), Some(9_998), Some(&evidence), None);
		assert_eq!(
			totals.clone().breakdown().previous_input.verdict,
			Verdict::Miss
		);
		totals.observe(None, None, None, None);
		assert_eq!(
			totals.breakdown().previous_input.verdict,
			Verdict::Insufficient
		);
	}

	#[rstest]
	fn a_missing_snapshot_or_prior_output_is_not_an_observed_zero() {
		let build = |extra: Option<Evidence>, summary: Option<u64>| {
			let mut builder = Builder::default();
			for (evidence, bytes) in [
				(
					Some(Evidence {
						cause: Cause::Initial,
						..Default::default()
					}),
					Some(0),
				),
				(extra, summary),
			] {
				builder.add(
					serde_json::from_value(json!({
						"run_id": Uuid::nil(), "agent_id":"a", "purpose":"main",
						"model_id":"m", "model_version":"1", "input_tokens":50,
						"evidence":evidence, "summary_bytes":bytes
					}))
					.unwrap(),
				);
			}
			serde_json::to_value(builder.finish().overall).unwrap()
		};
		let gap = build(None, None);
		assert_eq!(gap["uncertain_output_tokens"], Value::Null);
		assert_eq!(gap["summary_bytes"], Value::Null);
		let mut evidence = Evidence {
			cause: Cause::NewInput,
			..Default::default()
		};
		let missing = build(Some(evidence.clone()), Some(12));
		assert_eq!(missing["uncertain_output_tokens"], Value::Null);
		assert_eq!(missing["summary_bytes"], 12);
		evidence.uncertain_output_tokens = Some(0);
		let zero = build(Some(evidence.clone()), Some(0));
		assert_eq!(zero["uncertain_output_tokens"], 0);
		assert_eq!(zero["summary_bytes"], 0);
		evidence.uncertain_output_tokens = Some(33);
		let measured = build(Some(evidence), None);
		assert_eq!(measured["uncertain_output_tokens"], 33);
		assert_eq!(measured["summary_bytes"], Value::Null);
	}

	#[rstest]
	fn workspace_totals_include_workspace_scoped_calls_without_inventing_a_run_or_agent() {
		let mut report = Builder::default();
		for (run_id, agent_id, purpose, input, reads) in [
			(
				Some(Uuid::nil()),
				Some("reader"),
				"main",
				Some(100),
				Some(95),
			),
			(None, None, "auxiliary", Some(100), Some(0)),
			(None, None, "auxiliary", None, None),
		] {
			report.add(
				serde_json::from_value(json!({
					"run_id":run_id, "agent_id":agent_id, "purpose":purpose, "model_id":"luna",
					"model_version":"1", "input_tokens":input, "cache_read_tokens":reads
				}))
				.unwrap(),
			);
		}
		let r = report.finish();
		assert_eq!(r.overall.attempts, 3);
		assert_eq!(r.overall.hit.numerator, 95);
		assert_eq!(r.overall.hit.denominator, 200);
		assert_eq!(r.overall.hit.unknown, 1);
		assert_eq!(r.overall.hit.verdict, Verdict::Insufficient);
		assert_eq!(r.by_purpose["auxiliary"].attempts, 2);
		assert_eq!(r.by_model["luna@1"], r.overall);
		assert_eq!(r.by_run.len(), 1);
		assert_eq!(r.by_agent.len(), 1);
		assert_eq!(r.by_agent["reader"].hit.rate, Some(0.95));
		assert_eq!(r.by_run[&Uuid::nil()], r.by_agent["reader"]);
	}

	#[rstest]
	fn report_pools_attempts_without_double_counting_expired_witnesses() {
		let mut report = Builder::default();
		let mut daily = Totals::default();
		daily.observe(
			Some(900),
			Some(900),
			Some(&Evidence {
				required_bytes: Some(300),
				preserved_bytes: Some(300),
				eligible_tokens: Some(600),
				reused_tokens: Some(600),
				cause: Cause::NewInput,
				uncertain_output_tokens: Some(41),
				..Default::default()
			}),
			Some(23),
		);
		let mut row = json!({"run_id":Uuid::nil(),"agent_id":"a","model_id":"luna","model_version":"1","purpose":"main"});
		row["daily"] = json!(daily);
		report.add(serde_json::from_value(row.clone()).unwrap());
		row["daily"] = Value::Null;
		row["input_tokens"] = json!(900);
		row["cache_read_tokens"] = json!(900);
		report.add(serde_json::from_value(row.clone()).unwrap());
		row["input_tokens"] = json!(100);
		row["cache_read_tokens"] = json!(0);
		row["purpose"] = json!("auxiliary");
		report.add(serde_json::from_value(row).unwrap());
		let r = report.finish();
		assert_eq!(r.overall.attempts, 2);
		assert_eq!(r.overall.coverage, Some(0.5));
		assert_eq!(r.overall.hit.rate, Some(0.90));
		assert_eq!(r.overall.reuse.verdict, Verdict::Insufficient);
		assert_eq!(r.by_purpose["main"].reuse.verdict, Verdict::Pass);
		assert_eq!(r.by_purpose["main"].summary_bytes, Some(23));
		assert_eq!(r.by_purpose["main"].uncertain_output_tokens, Some(41));
		assert_eq!(r.overall.summary_bytes, None);
		assert_eq!(r.overall.uncertain_output_tokens, None);
		assert_eq!(r.by_purpose["auxiliary"].hit.verdict, Verdict::Miss);
		assert_eq!(r.by_run[&Uuid::nil()], r.overall);
		assert_eq!(r.by_model["luna@1"], r.by_agent["a"]);
	}
	use serde_json::Value;

	#[rstest]
	fn a_provider_refusal_overrides_a_contradictory_local_witness() {
		let mut builder = Builder::default();
		let mut row = json!({"model_id":"m","model_version":"1","purpose":"main",
			"outcome":"completed","input_tokens":100_000,"cache_read_tokens":96_000});
		builder.add(serde_json::from_value(row.clone()).unwrap());
		row["outcome"] = json!("rejected");
		row["rejection_class"] = json!("provider_rejected");
		row["input_tokens"] = Value::Null;
		row["cache_read_tokens"] = Value::Null;
		row["evidence"] = json!(Evidence {
			pre_dispatch_rejection: true,
			input_upper_bound: Some(1_000),
			..Default::default()
		});
		builder.add(serde_json::from_value(row).unwrap());
		let group = builder.finish().overall;
		assert_eq!(group.attempts, 2);
		assert_eq!(group.pre_dispatch_rejections, 0);
		assert_eq!(group.hit.unknown, 1);
		assert_eq!(group.hit.lower_bound, None);
		assert_eq!(group.hit.verdict, Verdict::Insufficient);
	}

	#[rstest]
	fn a_local_rejection_needs_no_wire_witness_but_a_provider_refusal_is_not_free_evidence() {
		let mut builder = Builder::default();
		let mut row = json!({"run_id":Uuid::nil(),"agent_id":"a","model_id":"m","model_version":"1","purpose":"main",
            "outcome":"rejected","rejection_class":"not_dispatched"});
		builder.add(serde_json::from_value(row.clone()).unwrap());
		row["rejection_class"] = json!("provider_rejected");
		builder.add(serde_json::from_value(row).unwrap());
		let group = builder.finish().overall;
		assert_eq!(
			(
				group.attempts,
				group.pre_dispatch_rejections,
				group.diagnostics
			),
			(2, 1, 0)
		);
		assert_eq!(group.hit.unknown, 1);
		assert_eq!(group.preservation.unknown, 1);
	}
}
