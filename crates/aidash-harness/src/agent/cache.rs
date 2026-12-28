//! Optional evidence never shares the settlement transaction or changes admission.
use super::*;
use aidash_domain::context::source::SourceContribution;

use aidash_application::ports::{
	InferenceProgressSink,
	cache::{CacheProbe, previous_or_gap, settle_with_diagnostic},
};
use aidash_domain::{model_call::Purpose, projection::CacheScope, provider::cache::Previous};

/// A route without in-history delivery must offer retrieval tools in
/// the head after its first offload. Append only the filtered intrinsics.
/// A custom tool with a similar name receives no special treatment.
pub(super) fn order_journal_tools(
	specs: &mut [aidash_domain::provider::ToolSpec],
	tools: &Tools,
) -> usize {
	let journal = |spec: &aidash_domain::provider::ToolSpec| {
		aidash_domain::context::journal_query::TOOLS.contains(&spec.name.as_str())
			&& tools.get(&spec.name).is_some_and(|tool| {
				matches!(&tool.contract().identity, ToolIdentity::Builtin(id)
					if id.strip_prefix("builtin:") == Some(spec.name.as_str()))
			})
	};
	let count = specs.iter().filter(|spec| journal(spec)).count();
	if count > 0 {
		specs.sort_by_key(journal);
	}
	count
}

/// Receives only cache evidence. Independent judgments never stream text to
/// the working Agent or the Run progress feed.
pub(super) struct Silent(pub Option<CacheProbe>);

impl InferenceProgressSink for Silent {
	fn offer(&self, _: aidash_domain::provider::progress::InferenceProgress) {}
	fn cache_probe(&self) -> Option<&CacheProbe> {
		self.0.as_ref()
	}
}

pub(super) async fn prepare(
	store: &dyn ExecutionStore,
	run: &Run,
	attempt: Uuid,
	scope: Option<CacheScope>,
	purpose: UsagePurpose,
	role: Option<Purpose>,
	prompt_cache: CacheDecision,
) -> Option<CacheProbe> {
	let scope = scope?;
	let previous = previous_or_gap(
		attempt,
		store.previous_cache_request(run, attempt, purpose, role),
	)
	.await;
	let mut probe = CacheProbe::new(scope, previous);
	probe.prompt_cache = Some(prompt_cache);
	if purpose == UsagePurpose::Main {
		probe.compactions = run.context.prefix_rewrites();
		probe.authorization_rewrites = run.context.authorization_rewrites;
		probe.generation = u64::from(run.context.exposure.head_generation);
		probe.fallback = run.context.exposure.fallback;
		probe.isolated_reading = run.context.is_independent_reading();
	}
	Some(probe)
}

/// Skill source envelopes this build renders without their integrity pins (#2014).
fn skill_envelopes(ctx: &Context) -> impl Iterator<Item = &SourceContribution> {
	ctx.source_contributions
		.iter()
		.filter(|item| context::source::skill_source(item))
}

/// Whether a request built from `ctx` puts a Skill source envelope on the wire.
pub(super) fn renders_skill_envelopes(ctx: &Context) -> bool {
	skill_envelopes(ctx).next().is_some()
}

/// A witness written before #2014 sealed each Run-volatility Skill envelope
/// with its integrity pins, and this binary re-renders the same persisted
/// contribution without them (ADR 0203: rebuild safely when only cache
/// continuity is lost). Rebuild once; this request's witness then records the
/// public rendering, so an unchanged next turn compares normally. Only chains
/// that send the Run attachments call this; MCP sampling sends none.
pub(super) fn skill_rendering_changed(previous: &Previous, ctx: &Context) -> bool {
	matches!(previous, Previous::Known(old) if !old.snapshot.public_skill_sources)
		&& skill_envelopes(ctx).any(|item| {
			item.placement
				.as_ref()
				.and_then(|placement| placement.volatility)
				== Some(context::source::Volatility::Run)
		})
}

/// The reverse direction of [`skill_rendering_changed`] (ADR 0203 rollout and
/// rollback). Once a provider has seen this Run's Skill envelopes without their
/// pins, a Worker built before #2014 must not resume it: it would compare its
/// pinned rendering with this build's witness and send the pins again. Before
/// the first such dispatch, the Run durably requires `public_skill_rendering`,
/// which only Workers that render envelopes without pins advertise, so under a
/// rollback the Run waits for a capable Worker instead. Saved only once.
pub(super) async fn pin_public_skill_rendering(
	store: &dyn ExecutionStore,
	run: &mut Run,
	token: Uuid,
	renders: bool,
) -> Result<()> {
	if !renders || run.recovery.public_skill_rendering {
		return Ok(());
	}
	run.recovery.public_skill_rendering = true;
	let saved = store.pin_skill_rendering(run, token).await;
	if saved.is_err() {
		// Unsaved, so a retry on this Run must try again before it dispatches.
		run.recovery.public_skill_rendering = false;
	}
	saved
}

pub(super) async fn settle(
	outside: &mut aidash_application::OutsideTx,
	store: &dyn ExecutionStore,
	run: &Run,
	attempt: Uuid,
	probe: Option<&CacheProbe>,
	usage: &UsageOutcome,
	settlement: impl Future<Output = Result<()>>,
) -> Result<()> {
	let Some((probe, mut diagnostic)) = probe.and_then(|probe| Some((probe, probe.take()?))) else {
		return settlement.await;
	};
	diagnostic.evidence.prompt_cache = probe.prompt_cache;
	diagnostic.evidence.features = run.context.cache_pin.map(|pin| pin.features);
	if let UsageOutcome::Completed(report) = usage {
		diagnostic
			.evidence
			.with_usage(report.input_tokens, report.cache_read_tokens);
	}
	if let Some(write) = store.cache_diagnostic_task(run, attempt, &diagnostic) {
		return settle_with_diagnostic(outside, attempt, settlement, write).await;
	}
	let result = settlement.await;
	aidash_application::ports::cache::write_diagnostic(
		attempt,
		store.record_cache_diagnostic(run, attempt, &diagnostic),
	)
	.await;
	result
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::context::source::{CandidateIdentity, Completeness, SourceCandidate};
	use aidash_domain::registry::bindings::QualifiedRef;

	#[test]
	fn a_pre_2014_witness_rebuilds_its_run_skill_envelopes_once() {
		use aidash_domain::provider::cache::{Baseline, Snapshot};
		let known = |snapshot: Snapshot| {
			Previous::Known(Box::new(Baseline {
				attempt: Uuid::nil(),
				elapsed_ms: 0,
				snapshot,
				input: None,
				output: None,
			}))
		};
		// A witness the previous binary stored has no such field.
		let mut stored = serde_json::to_value(Snapshot::default()).unwrap();
		stored
			.as_object_mut()
			.unwrap()
			.remove("public_skill_sources");
		let legacy = known(serde_json::from_value(stored).unwrap());
		let public = known(Snapshot {
			public_skill_sources: true,
			..Default::default()
		});
		let placed = |item: &str, slot: &str, volatility| {
			let mut contribution: SourceContribution = SourceCandidate {
				identity: CandidateIdentity {
					source: QualifiedRef::builtin("aidash://node", "aidash.pdf"),
					item: item.into(),
					revision: "sha256:pin".into(),
					range: None,
				},
				content: json!("summary"),
				preview: "summary".into(),
				provenance: vec![],
				dependencies: vec![],
				completeness: Completeness::Complete,
				detail: None,
				mandatory: false,
			}
			.into();
			contribution.placement = Some(aidash_domain::context::source::SourcePlacement {
				slot: slot.into(),
				pointer: String::new(),
				volatility,
			});
			contribution
		};
		let with = |item| {
			let mut ctx = Context::default();
			ctx.source_contributions.push(item);
			ctx
		};
		use aidash_domain::context::source::Volatility::{Run, Step};
		let run_skill = with(placed(
			"registry_skills/aidash.pdf",
			"registry_skills",
			Some(Run),
		));
		assert!(skill_rendering_changed(&legacy, &run_skill));
		assert!(!skill_rendering_changed(&public, &run_skill));
		assert!(!skill_rendering_changed(&Previous::First, &run_skill));
		assert!(!skill_rendering_changed(&Previous::Gap, &run_skill));
		// Step envelopes ride in the volatile tail, outside the compared prefix,
		// and other sources keep their full provenance.
		let step_skill = with(placed("skills/guide", "skills", Some(Step)));
		assert!(!skill_rendering_changed(&legacy, &step_skill));
		let document = with(placed("references/a", "references", Some(Run)));
		assert!(!skill_rendering_changed(&legacy, &document));
	}
}
