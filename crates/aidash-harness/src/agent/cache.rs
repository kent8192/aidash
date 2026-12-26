//! Optional evidence never shares the settlement transaction or changes admission.
use super::*;
use aidash_domain::capabilities::skills::{SkillLoadCall, SkillLoadOutcome, release_skill_id};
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

/// Read pre-#1859 receipts only. A malformed current ID must never downgrade
/// to a digest-only match, and a shared revision alone cannot identify a Skill.
fn legacy_release<'a>(
	arguments: &Value,
	result: &Value,
	candidates: impl Iterator<Item = &'a SourceContribution>,
) -> Option<&'a SourceContribution> {
	let skill = result.get("skill")?.as_object()?;
	if skill.contains_key("skill_id") || !result.get("loaded")?.as_bool()? {
		return None;
	}
	let digest = arguments.get("expected_digest")?.as_str()?;
	if skill.get("digest")?.as_str()? != digest {
		return None;
	}
	let id = match arguments.get("skill_id") {
		Some(value) => Some(Uuid::parse_str(value.as_str()?).ok()?),
		None => None,
	};
	let mut matches = candidates.filter(|old| {
		old.identity.revision == digest
			&& id.is_none_or(|id| release_skill_id(&old.identity.source) == id)
	});
	let first = matches.next()?;
	matches.next().is_none().then_some(first)
}

/// Only a confirmed release receipt since the last assistant turn can
/// authorize rebuilding its own previously fetched block.
pub(super) fn release_loads(ctx: &Context) -> Vec<(context::source::CandidateIdentity, String)> {
	let mut loads = Vec::new();
	for entry in ctx.history.iter().rev() {
		let (call, result) = match &entry.event {
			ContextEvent::Assistant { .. } => break,
			ContextEvent::Tool { call, result, .. } if call.name == "skill_load" => (call, result),
			_ => continue,
		};
		let result = aidash_domain::agent_result::payload(result);
		let mut candidates = ctx
			.source_contributions
			.iter()
			.filter(|old| old.identity.item.starts_with("registry_skills/"));
		let confirmed = match serde_json::from_value::<SkillLoadOutcome>(result.clone()) {
			Ok(SkillLoadOutcome::Release(receipt)) => {
				let Ok(request) = serde_json::from_value::<SkillLoadCall>(call.arguments.clone())
				else {
					continue;
				};
				if !receipt.loaded || request.skill_id != receipt.skill.skill_id {
					continue;
				}
				candidates.find(|old| release_skill_id(&old.identity.source) == request.skill_id)
			}
			Ok(SkillLoadOutcome::Pinned(_)) => None,
			Err(_) => legacy_release(&call.arguments, result, candidates),
		};
		if let Some(old) = confirmed
			&& !loads.iter().any(|(id, _)| id == &old.identity)
		{
			loads.push((old.identity.clone(), old.fetched_digest.clone()));
		}
	}
	loads
}

/// Repeated loads must keep protecting the entire prefix. A changed
/// definition, a different Skill or a missing source cannot justify a rebuild.
pub(super) fn release_head_changed(
	ctx: &Context,
	loads: &[(context::source::CandidateIdentity, String)],
) -> bool {
	loads.iter().any(|(id, old)| {
		ctx.source_contributions
			.iter()
			.any(|new| &new.identity == id && &new.fetched_digest != old)
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::context::source::{CandidateIdentity, Completeness, SourceCandidate};
	use aidash_domain::registry::bindings::QualifiedRef;

	#[test]
	fn only_a_confirmed_release_load_that_changes_its_own_block_permits_rebuild() {
		let block = |revision: &str, text: &str| {
			SourceCandidate {
				identity: CandidateIdentity {
					source: QualifiedRef::builtin("aidash://node", "guide"),
					item: "registry_skills/guide".into(),
					revision: revision.into(),
					range: None,
				},
				content: json!(text),
				preview: text.into(),
				provenance: vec![],
				dependencies: vec![],
				completeness: Completeness::Complete,
				detail: None,
				mandatory: false,
			}
			.into()
		};
		let mut ctx = Context::default();
		ctx.source_contributions.push(block("r1", "summary"));
		let load = |loaded: bool| {
			ContextEvent::tool(
				aidash_domain::provider::ToolCall {
					id: "call".into(),
					name: "skill_load".into(),
					arguments: json!({"expected_digest":"r1"}),
				},
				json!({"loaded":loaded,"skill":{"digest":"r1"}}),
			)
		};
		ctx.push(load(false));
		let refused = release_loads(&ctx);
		ctx.push(load(true));
		let accepted = release_loads(&ctx);
		ctx.source_contributions[0] = block("r2", "body");
		assert!(!release_head_changed(&ctx, &accepted));
		ctx.source_contributions[0] = block("r1", "body");
		assert!(!release_head_changed(&ctx, &refused));
		assert!(release_head_changed(&ctx, &accepted));
		assert!(!release_head_changed(&ctx, &release_loads(&ctx)));
		let id = release_skill_id(&ctx.source_contributions[0].identity.source);
		let mut other = ctx.source_contributions[0].clone();
		other.identity.source = QualifiedRef::builtin("aidash://node", "other");
		other.identity.item = "registry_skills/other".into();
		ctx.source_contributions.push(other);
		assert!(release_loads(&ctx).is_empty());
		let legacy = |skill| {
			ContextEvent::tool(
				aidash_domain::provider::ToolCall {
					id: "legacy".into(),
					name: "skill_load".into(),
					arguments: json!({"skill_id":id,"expected_digest":"r1"}),
				},
				json!({"loaded":true,"skill":skill}),
			)
		};
		ctx.push(legacy(json!({"skill_id":"invalid","digest":"r1"})));
		assert!(release_loads(&ctx).is_empty());
		ctx.push(legacy(json!({"digest":"r1"})));
		let identified = release_loads(&ctx);
		assert_eq!(identified.len(), 1);
		assert_eq!(identified[0].0, ctx.source_contributions[0].identity);
	}

	#[test]
	fn release_load_by_skill_id_permits_rebuild_only_for_confirmed_matching_block() {
		let source = QualifiedRef::builtin("aidash://node", "aidash.pdf");
		let skill_id = release_skill_id(&source);
		let other_id = release_skill_id(&QualifiedRef::builtin("aidash://node", "aidash.word"));
		let block = |revision: &str, text: &str| {
			SourceCandidate {
				identity: CandidateIdentity {
					source: source.clone(),
					item: "registry_skills/aidash.pdf".into(),
					revision: revision.into(),
					range: None,
				},
				content: json!(text),
				preview: text.into(),
				provenance: vec![],
				dependencies: vec![],
				completeness: Completeness::Complete,
				detail: None,
				mandatory: false,
			}
			.into()
		};
		use aidash_domain::capabilities::skills::{
			PinnedSkillLoad, PublicSkillMetadata, ReleaseSkillLoad,
		};
		let metadata = |skill_id| PublicSkillMetadata {
			skill_id,
			name: "PDF".into(),
			description: "Read PDFs".into(),
			origin: source.resource_id(),
			license: None,
		};
		let load =
			|loaded: bool, arg_id: Uuid, result_id: Uuid, expected_digest: Option<String>| {
				ContextEvent::tool(
					aidash_domain::provider::ToolCall {
						id: "call".into(),
						name: "skill_load".into(),
						arguments: json!(SkillLoadCall {
							skill_id: arg_id,
							expected_digest
						}),
					},
					json!(SkillLoadOutcome::Release(ReleaseSkillLoad {
						skill: metadata(result_id),
						files: vec![],
						loaded
					})),
				)
			};
		let mut ctx = Context::default();
		ctx.source_contributions.push(block("sha256:r1", "summary"));
		ctx.push(load(false, skill_id, skill_id, None));
		ctx.push(load(true, skill_id, other_id, None));
		ctx.push(load(true, other_id, other_id, None));
		ctx.push(ContextEvent::tool(
			aidash_domain::provider::ToolCall {
				id: "pinned".into(),
				name: "skill_load".into(),
				arguments: json!({"skill_id":skill_id}),
			},
			json!(SkillLoadOutcome::Pinned(PinnedSkillLoad {
				skill: metadata(skill_id),
				path: "SKILL.md".into(),
				content: "Body".into(),
				next_offset: None,
				truncated: false,
				files: vec![]
			})),
		));
		let ignored = release_loads(&ctx);
		assert!(ignored.is_empty());

		ctx.push(load(true, skill_id, skill_id, Some("sha256:r1".into())));
		assert_eq!(release_loads(&ctx).len(), 1);
		ctx.push(load(true, skill_id, skill_id, None));
		let mut unrelated = ctx.source_contributions[0].clone();
		unrelated.identity.source = QualifiedRef::builtin("aidash://node", "aidash.other");
		unrelated.identity.item = "registry_skills/aidash.other".into();
		ctx.source_contributions.push(unrelated);
		let accepted = release_loads(&ctx);
		assert_eq!(accepted[0].0.source, source);
		assert_eq!(accepted.len(), 1);

		// A definition change (different revision) must still not permit rebuild.
		ctx.source_contributions[0] = block("sha256:r2", "body");
		assert!(!release_head_changed(&ctx, &accepted));

		// Same revision, updated body (load receipt applied): permit rebuild once.
		ctx.source_contributions[0] = block("sha256:r1", "body");
		assert!(release_head_changed(&ctx, &accepted));
		// Repeated load with unchanged body does not justify another rebuild.
		assert!(!release_head_changed(&ctx, &release_loads(&ctx)));
	}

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
