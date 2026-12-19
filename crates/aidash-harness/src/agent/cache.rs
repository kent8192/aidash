//! Optional evidence never shares the settlement transaction or changes admission.
use super::*;
use aidash_application::ports::{
	InferenceProgressSink,
	cache::{CacheProbe, previous_or_gap, settle_with_diagnostic},
};
use aidash_domain::{model_call::Purpose, projection::CacheScope};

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
) -> Option<CacheProbe> {
	let scope = scope?;
	let previous = previous_or_gap(
		attempt,
		store.previous_cache_request(run, attempt, purpose, role),
	)
	.await;
	let mut probe = CacheProbe::new(scope, previous);
	if purpose == UsagePurpose::Main {
		probe.compactions = run.context.prefix_rewrites();
		probe.generation = u64::from(run.context.exposure.head_generation);
		probe.fallback = run.context.exposure.fallback;
	}
	Some(probe)
}

pub(super) async fn settle(
	store: &dyn ExecutionStore,
	run: &Run,
	attempt: Uuid,
	probe: Option<&CacheProbe>,
	usage: &UsageOutcome,
	settlement: impl Future<Output = Result<()>>,
) -> Result<()> {
	let Some(mut diagnostic) = probe.and_then(CacheProbe::take) else {
		return settlement.await;
	};
	diagnostic.evidence.features = run.context.cache_pin.map(|pin| pin.features);
	if let UsageOutcome::Completed(report) = usage {
		diagnostic
			.evidence
			.with_usage(report.input_tokens, report.cache_read_tokens);
	}
	settle_with_diagnostic(
		attempt,
		settlement,
		store.record_cache_diagnostic(run, attempt, &diagnostic),
	)
	.await
}

fn release_skill_id(source: &aidash_domain::registry::bindings::QualifiedRef) -> Uuid {
	Uuid::new_v5(&Uuid::NAMESPACE_URL, source.resource_id().as_bytes())
}

/// A release Skill is loaded by receipt, outside both deferred exposure and
/// the mounted Skills record. Keep only identities and digests for successful
/// loads since the last assistant turn, before source refresh replaces them.
pub(super) fn release_loads(ctx: &Context) -> Vec<(context::source::CandidateIdentity, String)> {
	let mut loads = Vec::new();
	for entry in ctx.history.iter().rev() {
		match &entry.event {
			ContextEvent::Assistant { .. } => break,
			ContextEvent::Tool { call, result, .. }
				if call.name == "skill_load"
					&& result.get("loaded").and_then(Value::as_bool) == Some(true) =>
			{
				if let Some(digest) = call
					.arguments
					.get("expected_digest")
					.and_then(Value::as_str)
				{
					if result.pointer("/skill/digest").and_then(Value::as_str) != Some(digest) {
						continue;
					}
					for old in &ctx.source_contributions {
						if old.identity.item.starts_with("registry_skills/")
							&& old.identity.revision == digest
						{
							loads.push((old.identity.clone(), old.fetched_digest.clone()));
						}
					}
				} else if let Some(skill_id) = call
					.arguments
					.get("skill_id")
					.and_then(Value::as_str)
					.and_then(|value| Uuid::parse_str(value).ok())
				{
					let confirmed = result
						.pointer("/skill/skill_id")
						.and_then(Value::as_str)
						.and_then(|value| Uuid::parse_str(value).ok());
					if confirmed != Some(skill_id) {
						continue;
					}
					for old in &ctx.source_contributions {
						if old.identity.item.starts_with("registry_skills/")
							&& release_skill_id(&old.identity.source) == skill_id
						{
							loads.push((old.identity.clone(), old.fetched_digest.clone()));
						}
					}
				}
			}
			_ => {}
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
		let load = |loaded: bool, arg_id: Uuid, result_id: Uuid| {
			ContextEvent::tool(
				aidash_domain::provider::ToolCall {
					id: "call".into(),
					name: "skill_load".into(),
					arguments: json!({"skill_id": arg_id.to_string(), "expected_digest": null}),
				},
				json!({"loaded": loaded, "skill": {"skill_id": result_id.to_string(), "name": "PDF"}}),
			)
		};
		let mut ctx = Context::default();
		ctx.source_contributions.push(block("sha256:r1", "summary"));
		ctx.push(load(false, skill_id, skill_id));
		ctx.push(load(true, skill_id, other_id));
		ctx.push(load(true, other_id, other_id));
		let ignored = release_loads(&ctx);
		assert!(ignored.is_empty());

		ctx.push(load(true, skill_id, skill_id));
		let accepted = release_loads(&ctx);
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
}
