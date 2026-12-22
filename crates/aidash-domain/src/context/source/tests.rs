use super::*;
fn accepted(texts: &[&str]) -> Vec<AcceptedQueryInput> {
	(1..)
		.zip(texts)
		.map(|(sequence, text)| AcceptedQueryInput {
			sequence,
			text: (*text).into(),
		})
		.collect()
}
/// What `task-inputs@1` sent: the Task, then the inputs oldest first. Only this
/// comparison still builds it.
fn retired_order(seed: &str, inputs: &[AcceptedQueryInput], max_bytes: usize) -> String {
	let full = std::iter::once(seed)
		.chain(inputs.iter().map(|input| input.text.as_str()))
		.collect::<Vec<_>>()
		.join("\n");
	utf8_prefix(&full, max_bytes).to_owned()
}
const SEED: &str = "Title\nDescription";

#[test]
fn the_newest_correction_survives_a_bound_that_the_retired_order_lost_it_to() {
	let inputs = accepted(&["old detail", "訂正:新しい条件"]);
	let whole = query_material(SEED, &inputs, 4096);
	assert_eq!(
		whole.text,
		"訂正:新しい条件\nold detail\nTitle\nDescription"
	);
	assert!(!whole.truncated);

	// Twelve bytes end inside a character, so the cut moves back to its start.
	let cut = query_material(SEED, &inputs, 12);
	assert_eq!(cut.text, "訂正:新");
	assert!(cut.truncated);
	assert_eq!(retired_order(SEED, &inputs, 12), "Title\nDescri");
	assert_eq!(cut.input_digest, whole.input_digest);
	assert_ne!(cut.query_digest, whole.query_digest);

	// Under the retired order this change would not have reached the query.
	let corrected = accepted(&["old detail", "訂正:別の条件"]);
	assert_ne!(query_material(SEED, &corrected, 12).text, cut.text);
	assert_eq!(
		retired_order(SEED, &corrected, 12),
		retired_order(SEED, &inputs, 12)
	);
}
/// The cost of putting corrections first (ADR 0249): inputs that fill the bound
/// push the Task out, where the retired order kept it.
#[rstest::rstest]
#[case::part_of_the_task_is_cut("recent input", 18, "recent input\nTitle")]
#[case::the_whole_task_is_cut("recent input", 12, "recent input")]
#[case::one_input_longer_than_the_bound("recent input that fills the bound", 12, "recent input")]
fn long_recent_inputs_cut_off_the_task_seed(
	#[case] recent: &str,
	#[case] max_bytes: usize,
	#[case] expected: &str,
) {
	let inputs = accepted(&[recent]);
	let material = query_material(SEED, &inputs, max_bytes);
	assert_eq!(material.text, expected);
	assert!(material.truncated);
	assert!(retired_order(SEED, &inputs, max_bytes).starts_with("Title\nDescr"));
}
/// The position of `wanted` when `documents` are ordered by the cosine of their
/// word counts with `query`. A stand-in for the embedding index: it depends on
/// nothing but the words that survive the bound.
fn rank(query: &str, documents: &[(&str, &str)], wanted: &str) -> usize {
	let words = |text: &str| {
		let mut counts = std::collections::BTreeMap::<String, f64>::new();
		for word in text
			.split(|c: char| !c.is_ascii_alphanumeric())
			.filter(|word| !word.is_empty())
		{
			*counts.entry(word.to_ascii_lowercase()).or_default() += 1.0;
		}
		counts
	};
	let query = words(query);
	let score = |text: &str| {
		let text = words(text);
		let norm = |counts: &std::collections::BTreeMap<String, f64>| {
			counts
				.values()
				.map(|count| count * count)
				.sum::<f64>()
				.sqrt()
		};
		let shared: f64 = query
			.iter()
			.filter_map(|(word, count)| Some(count * text.get(word)?))
			.sum();
		shared / (norm(&query) * norm(&text))
	};
	let wanted = documents
		.iter()
		.find(|(name, _)| *name == wanted)
		.map(|(_, text)| score(text))
		.unwrap();
	1 + documents
		.iter()
		.filter(|(_, text)| score(text) > wanted + 1e-9)
		.count()
}
/// What each order retrieves from the same documents under the same bound
/// (ADR 0249). docs/operations/registry-harness.md records these ranks.
#[rstest::rstest]
#[case::a_correction_under_a_small_bound(
	&["Use prices of the Tokyo region in dollars.", "Correction: use the Osaka region and the yen price list."],
	64, "correction", (1, 3)
)]
#[case::a_correction_when_everything_fits(
	&["Use prices of the Tokyo region in dollars.", "Correction: use the Osaka region and the yen price list."],
	4096, "correction", (2, 2)
)]
#[case::the_task_beside_a_short_correction(
	&["Correction: send the file on Friday."], 128, "task", (1, 1)
)]
#[case::the_task_when_a_long_input_fills_the_bound(
	&["The Tokyo region reports prices in dollars, using the Tokyo price list. The Tokyo region reports prices in dollars, using the Tokyo price list."],
	128, "task", (4, 1)
)]
fn retrieval_ranks_of_the_current_and_the_retired_order(
	#[case] inputs: &[&str],
	#[case] max_bytes: usize,
	#[case] wanted: &str,
	#[case] ranks: (usize, usize),
) {
	let (current, retired) = ranks;
	const SEED: &str = "Quarterly vendor invoices\nExport the quarterly vendor invoices as CSV for the finance team. Check the totals before you hand the file over.";
	let documents = [
		(
			"task",
			"Export the quarterly vendor invoices as CSV for the finance team.",
		),
		(
			"correction",
			"The Osaka region reports prices in yen, using the Osaka price list.",
		),
		(
			"superseded",
			"The Tokyo region reports prices in dollars, using the Tokyo price list.",
		),
		(
			"unrelated",
			"Parking rules for the office and the weekly lunch menu.",
		),
	];
	let inputs = accepted(inputs);
	let query = query_material(SEED, &inputs, max_bytes).text;
	assert_eq!(rank(&query, &documents, wanted), current, "{query}");
	let query = retired_order(SEED, &inputs, max_bytes);
	assert_eq!(rank(&query, &documents, wanted), retired, "{query}");
}
/// An input may start with whitespace. It must not spend the bound, nor the
/// smaller one of the Home's index, on a query without a word.
#[test]
fn leading_whitespace_never_fills_the_query() {
	let padded = accepted(&[
		"older",
		&format!("{}\u{3000}\nuse the new list", " ".repeat(128)),
	]);
	let query = query_material(SEED, &padded, 128);
	assert!(query.text.starts_with("use the new list\nolder\nTitle"));
	assert!(!query.truncated);
	assert_eq!(utf8_prefix(&query.text, 7), "use the");
	// The digest still covers the texts as they were accepted.
	let bare = accepted(&["older", "use the new list"]);
	assert_ne!(
		query.input_digest,
		query_material(SEED, &bare, 128).input_digest
	);
}
#[test]
fn query_order_follows_the_accepted_sequence_and_not_the_slice() {
	let inputs = accepted(&["first", "second", "third"]);
	let reversed = inputs.iter().rev().cloned().collect::<Vec<_>>();
	let material = query_material(SEED, &inputs, 4096);
	assert_eq!(material.text, "third\nsecond\nfirst\nTitle\nDescription");
	assert_eq!(query_material(SEED, &reversed, 4096), material);
	let alone = query_material(SEED, &[], 4096);
	assert_eq!(alone.text, SEED);
	assert!(!alone.truncated);
}
#[test]
fn a_retired_or_omitted_query_policy_is_readable_but_never_runs() {
	let declaration = |query: Option<&str>| {
		let mut value = json!({"provider":"test","operation":"read","tools":{"read":[],"write":[],"detail":null}});
		if let Some(query) = query {
			value["query"] = json!(query);
		}
		serde_json::from_value::<SourceDeclaration>(value)
	};
	let current = declaration(Some("accepted-inputs-first@1")).unwrap();
	assert_eq!(current.query, QueryPolicy::latest().into());
	current.validate_admitted().unwrap();

	// A submission may omit the policy, which registration then writes. A stored
	// omission keeps its bytes and its old meaning, so a Run refuses it.
	let omitted = declaration(None).unwrap();
	assert_eq!(omitted.query, QueryPolicyPin::Omitted);
	assert_eq!(json!(omitted).get("query"), None);
	omitted.validate().unwrap();
	let refusal = omitted.validate_admitted().unwrap_err().to_string();
	assert!(
		refusal.contains("task-inputs@1") && refusal.contains("accepted-inputs-first@1"),
		"{refusal}"
	);

	let retired = declaration(Some("task-inputs@1")).unwrap();
	assert_eq!(json!(retired)["query"], "task-inputs@1");
	assert_eq!(
		retired.validate().unwrap_err().to_string(),
		"Query Policy task-inputs@1 has been retired. Use accepted-inputs-first@1."
	);
	assert!(retired.validate_admitted().is_err());
	assert!(declaration(Some("task-inputs@2")).is_err());
}
#[test]
fn explicit_policy_rejects_duplicate_tools_and_required_home_enforcement() {
	let tool = QualifiedRef::builtin("aidash://node", "file_read");
	let mut declaration = SourceDeclaration {
		provider: "test".into(),
		operation: "read".into(),
		tools: SourceTools {
			read: vec![tool.clone()],
			detail: Some(tool.clone()),
			..Default::default()
		},
		pin: PinPolicy::Always,
		volatility: Volatility::Step,
		query: QueryPolicy::latest().into(),
		refresh: RefreshPolicy::from_omitted(),
		disclosure: SourceDisclosure {
			previews: true,
			query: true,
		},
		required_home: true,
	};
	declaration.validate().unwrap();
	declaration.tools.read.push(tool);
	assert!(declaration.validate().is_err());
	declaration.tools.read.pop();
	declaration.pin = PinPolicy::OnDemand;
	assert!(
		declaration.validate().is_err(),
		"declared required-Home source cannot opt out of automatic contribution"
	);
	declaration.pin = PinPolicy::Scored {
		mode: Mode::Enforce,
		decider: QualifiedRef::builtin("aidash://node", "selection"),
	};
	assert!(declaration.validate().is_err());
	declaration.pin = PinPolicy::Scored {
		mode: Mode::Shadow,
		decider: QualifiedRef::builtin("aidash://node", "selection"),
	};
	assert!(declaration.validate().is_err());
	declaration.pin = PinPolicy::Always;
	assert!(
		SourceBatch {
			candidates: vec![],
			outcome: SourceOutcome::Delivered
		}
		.validate(
			&QualifiedRef::builtin("aidash://node", "source"),
			&declaration,
			MAX_SOURCE_BYTES
		)
		.is_err()
	);
}
#[test]
fn altered_or_partial_fitted_bytes_cannot_claim_full_delivery() {
	let source = QualifiedRef::builtin("aidash://node", "source");
	let content = json!("original full source");
	let mut contribution = SourceContribution {
		placement: None,
		mandatory: false,
		identity: CandidateIdentity {
			source,
			item: "item".into(),
			revision: "r1".into(),
			range: None,
		},
		content: content.clone(),
		provenance: vec![],
		dependencies: vec![],
		completeness: Completeness::Complete,
		detail: None,
		fetched_digest: digest(&content),
		content_digest: digest(&content),
	};
	let request = digest(&json!("accepted request"));
	assert!(accepted_delivery(&contribution, request.clone(), Uuid::nil()).is_err());
	accepted_delivery(&contribution, request.clone(), Uuid::from_u128(1)).unwrap();
	contribution.content = json!("clipped");
	contribution.content_digest = digest(&contribution.content);
	assert!(accepted_delivery(&contribution, request.clone(), Uuid::from_u128(1)).is_err());
	contribution.completeness = Completeness::Partial;
	assert!(accepted_delivery(&contribution, request, Uuid::from_u128(1)).is_err());
}

fn placed(
	item: &str,
	content: Value,
	slot: &str,
	pointer: &str,
	volatility: Option<Volatility>,
) -> SourceContribution {
	let mut contribution = SourceContribution::from(SourceCandidate {
		identity: CandidateIdentity {
			source: QualifiedRef::builtin("aidash://node", item),
			item: item.into(),
			revision: "r1".into(),
			range: None,
		},
		content,
		preview: String::new(),
		provenance: vec![crate::decision::SourcePin {
			resource: item.into(),
			revision_digest: digest(&json!(item)),
		}],
		dependencies: vec![],
		completeness: Completeness::Complete,
		detail: None,
		mandatory: false,
	});
	contribution.placement = Some(SourcePlacement {
		slot: slot.into(),
		pointer: pointer.into(),
		volatility,
	});
	contribution
}

#[test]
fn declared_mixed_sources_place_independently_and_defaults_keep_request_bytes() {
	use crate::{
		context::{Context, RequestBudget, RequestProjection},
		projection::CacheScope,
		provider::ModelContext,
	};
	let scope = CacheScope {
		tenant: "fixture".into(),
		key_version: 1,
	};
	let projection = RequestProjection::Native(scope);
	{
		let pinned = json!({"reference_documents":[{"text":"step-reference"},{"text":"default-reference"}],"semantic_memory":{"matches":[{"text":"run-retrieval"}]}});
		let budget = RequestBudget {
			input_format: Default::default(),
			window: 100_000,
			instructions: "trusted instructions",
			tools: &[],

			projection: &projection,
		};
		let default = placed(
			"default",
			pinned["reference_documents"][1].clone(),
			"references",
			"/1",
			None,
		);
		let mut context = Context {
			source_contributions: vec![default],
			..Default::default()
		};
		assert_eq!(
			serde_json::to_vec(&budget.request(&context, &pinned)).unwrap(),
			serde_json::to_vec(&budget.request(&Context::default(), &pinned)).unwrap()
		);
		let step = placed(
			"step",
			pinned["reference_documents"][0].clone(),
			"references",
			"/0",
			Some(Volatility::Step),
		);
		let run = placed(
			"run",
			pinned["semantic_memory"]["matches"][0].clone(),
			"semantic_memory",
			"/matches/0",
			Some(Volatility::Run),
		);
		context
			.source_contributions
			.extend([step.clone(), run.clone()]);
		let request = budget.request(&context, &pinned);
		assert!(
			declared_present(&request, &step),
			"{projection:?} must carry the Step declaration"
		);
		assert!(
			declared_present(&request, &run),
			"{projection:?} must carry the Run declaration"
		);
		match &request.context {
			ModelContext::Sampling(_) => panic!("expected a Run context"),
			ModelContext::Native(context) => {
				assert!(
					context
						.attachments
						.iter()
						.all(|envelope| envelope.trust == crate::projection::native::Trust::Data)
				);
				assert!(context.attachments.iter().any(|envelope| envelope.source
					== crate::projection::native::Source::ReferenceDocuments
					&& envelope.content == json!([null,{"text":"default-reference"}])));
				assert!(
					!serde_json::to_string(&context.attachments)
						.unwrap()
						.contains("step-reference")
				);
				assert!(!context.volatile.contains("run-retrieval"));
			}
		}
		let mut wrong_placement = run.clone();
		wrong_placement.placement.as_mut().unwrap().volatility = Some(Volatility::Step);
		assert!(
			!declared_present(&request, &wrong_placement),
			"equal bytes at another placement cannot establish delivery"
		);
	}
}

#[test]
fn final_budget_drops_optional_envelopes_without_treating_equal_history_as_delivery() {
	use crate::{
		context::{Context, ContextEvent, RequestBudget, RequestProjection},
		projection::CacheScope,
	};
	let scope = CacheScope {
		tenant: "fixture".into(),
		key_version: 1,
	};
	let projection = RequestProjection::Native(scope);
	{
		let content = "source body ".repeat(700);
		let mut item = placed(
			"private-skill",
			json!(content),
			"skills",
			"/@text/0/8400",
			Some(Volatility::Run),
		);
		let mut context = Context {
			source_contributions: vec![item.clone()],
			..Default::default()
		};
		context.push(ContextEvent::Human {
			request: "Earlier independent answer".into(),
			request_kind: "INFORMATION_REQUEST".into(),
			response: json!(content),
		});
		let budget = RequestBudget {
			input_format: Default::default(),
			window: 12_000,
			instructions: "trusted instructions",
			tools: &[],

			projection: &projection,
		};
		let request = budget.request(&context, &json!({}));
		assert!(request.projection_bytes() <= 12_000);
		assert!(
			serde_json::to_string(&request.context)
				.unwrap()
				.contains(&content)
		);
		assert!(!request.instructions.contains(&content));
		assert!(
			!declared_present(&request, &item),
			"history does not establish the dropped Source's delivery"
		);
		item.mandatory = true;
		context.source_contributions = vec![item.clone()];
		let mandatory = budget.request(&context, &json!({}));
		assert!(declared_present(&mandatory, &item));
		assert!(
			mandatory.projection_bytes() > 12_000,
			"mandatory sources survive beyond the planning quota"
		);
	}
}

#[test]
fn skill_projection_keeps_revision_pins_and_legacy_route_digests_private() {
	for slot in ["skills", "registry_skills"] {
		let mut item = placed(
			&format!("{slot}/guide"),
			json!("guide"),
			slot,
			"",
			Some(Volatility::Run),
		);
		let id = Uuid::new_v4();
		item.identity.revision = "private-pin".into();
		item.detail = Some(DetailRoute {
			tool: QualifiedRef::builtin("aidash://node", "skill_read"),
			revision: item.identity.revision.clone(),
			arguments: json!({"skill_id":id,"digest":"private-pin","path":"SKILL.md","offset":0,"max_chars":2048}),
		});
		let mut context = crate::context::Context::default();
		context.source_contributions.push(item);
		let projected = projection::project(&context, &json!({}));
		let envelope = json!(projected.run[0]);
		assert_eq!(
			envelope["provenance"]["detail"]["arguments"]["skill_id"],
			json!(id)
		);
		assert!(!envelope.to_string().contains("private-pin"));
		assert!(!envelope.to_string().contains("digest"));
		assert_eq!(
			context.source_contributions[0].identity.revision,
			"private-pin"
		);
	}
}
