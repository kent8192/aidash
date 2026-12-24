use super::*;
use aidash_domain::ForbiddenReason;
use aidash_domain::registry::bindings::memory_defaults;
use async_trait::async_trait;
use std::sync::atomic::{AtomicUsize, Ordering};
use uuid::Uuid;

fn policy() -> Policy {
	let model = EntityRef {
		id: "fixture".into(),
		version: "1.0.0".into(),
	};
	Policy {
		extraction: RoleModel::Entry(model.clone()),
		derivation: RoleModel::Entry(model.clone()),
		reflection: RoleModel::Entry(model.clone()),
		embedding: Some(model.clone()),
		reranker: model.clone(),
		tokenizer: model,
		semantic_link_min_similarity_millionths: 700_000,
		decay: None,
		diversity_lambda_millionths: None,
		retention: Retention {
			unit_max_age_days: None,
			candidate_days: 7,
			history_days: 30,
			history_versions: 16,
			model_result_days: 7,
			backup_days: 7,
			purge_after_seconds: 60,
			purge_batch: 32,
			max_unit_records: 128,
			max_model_operations: 1024,
		},
		prices: Prices {
			extraction: Rate {
				input_per_million: 0,
				output_per_million: 0,
			},
			derivation: Rate {
				input_per_million: 0,
				output_per_million: 0,
			},
			reflection: Rate {
				input_per_million: 0,
				output_per_million: 0,
			},
			embedding: Rate {
				input_per_million: 0,
				output_per_million: 0,
			},
			reranker: Rate {
				input_per_million: 0,
				output_per_million: 0,
			},
		},
		bounds: Bounds {
			max_unit_bytes: 1024,
			max_input_bytes: 4096,
			max_units: 32,
			max_candidates: 8,
			max_entities: 4,
			max_evidence: 8,
			max_links: 4,
			max_graph_hops: 2,
			max_graph_visits: 8,
			max_results: 4,
			max_context_tokens: 4096,
			max_model_calls: 4,
			max_retries: 2,
			max_call_seconds: 30,
		},
		learn_from_runs: true,
		maintain_observations: false,
		refresh_mental_models: false,
		thread_index_embedding: false,
	}
}

/// Runs one learning call. `authorized` and `causal` select the case; the
/// second value counts the model calls.
async fn learn(
	provider: &str,
	source: Evidence,
	authorized: bool,
	causal: bool,
) -> (Result<Learned>, usize) {
	struct Sources(bool);
	#[async_trait]
	impl LearningSources for Sources {
		async fn authorize(
			&mut self,
			_: &mut crate::OutsideTx,
			_: &Bank,
			_: &EntityRef,
			_: &Evidence,
		) -> Result<()> {
			if self.0 {
				Ok(())
			} else {
				Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::PolicyDenied,
				))
			}
		}
	}
	struct Models {
		causal: bool,
		calls: AtomicUsize,
	}
	#[async_trait]
	impl MemoryModels for Models {
		async fn extract(
			&self,
			_: &mut crate::OutsideTx,
			_: &EntityRef,
			_: &str,
			_: &[Evidence],
			mode: extraction::Mode,
			_: &Bounds,
			hints: &[aidash_domain::memory::dreaming::TopicHint],
			_: Allowance,
		) -> Result<Produced<extraction::Extraction>> {
			assert!(matches!(mode, extraction::Mode::VersionedSource));
			assert!(hints.is_empty());
			self.calls.fetch_add(1, Ordering::SeqCst);
			let fact = |text: &str, evidence| extraction::ExtractedFact {
				text: text.into(),
				kind: extraction::ExtractedKind::World,
				learning: Learning::Fact,
				occurred: None,
				entities: vec![],
				evidence,
			};
			Ok(Produced {
				output: extraction::Extraction {
					facts: vec![
						fact("Alice works in Tokyo / 東京", vec![0]),
						fact("Bob works in Osaka / 大阪", vec![0]),
						fact("cites evidence that was not supplied", vec![9]),
					],
					causal: if self.causal {
						vec![extraction::CausalRelation {
							cause: 0,
							effect: 1,
							weight: 0.5,
						}]
					} else {
						vec![]
					},
					topic_slug: Some("people".into()),
					title: Some("People".into()),
					summary: None,
				},
				usage: Usage {
					tokens: 1,
					cost_micros: 0,
				},
			})
		}
	}
	let provider = EntityRef {
		id: provider.into(),
		version: memory_defaults::VERSION.into(),
	};
	let bank = Bank {
		home: "home".into(),
		tenant: "tenant".into(),
		thread: Uuid::from_u128(100),
		participant: Some(Uuid::from_u128(101)),
	};
	let policy = policy();
	let models = Models {
		causal,
		calls: AtomicUsize::new(0),
	};
	let learned = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			Engine {
				provider: &provider,
				policy: &policy,
				models: &models,
			}
			.learn(
				outside,
				&mut Sources(authorized),
				&bank,
				&source,
				"Alice and Bob",
				&[],
			)
			.await
		},
	))
	.await;
	(learned, models.calls.into_inner())
}

fn versioned() -> Evidence {
	Evidence::Message {
		id: Uuid::from_u128(1),
		revision: 1,
		digest: "digest".into(),
	}
}

#[tokio::test]
async fn learning_keeps_admissible_facts_and_counts_the_dropped_ones() {
	let (learned, calls) = learn(memory_defaults::MEMORY_ID, versioned(), true, false).await;
	let learned = learned.unwrap();
	assert_eq!(calls, 1);
	assert_eq!(learned.dropped, 1);
	assert_eq!(
		learned
			.facts
			.iter()
			.map(|fact| fact.text.as_str())
			.collect::<Vec<_>>(),
		["Alice works in Tokyo / 東京", "Bob works in Osaka / 大阪"]
	);
	assert!(
		learned
			.facts
			.iter()
			.all(|fact| fact.evidence == [versioned()])
	);
	assert_eq!(learned.topic_slug.as_deref(), Some("people"));
}

#[tokio::test]
async fn learning_refuses_unauthorized_input_before_the_model_call() {
	let run = Evidence::Run {
		id: Uuid::from_u128(1),
		revision: 1,
		digest: "digest".into(),
	};
	for (provider, source, authorized) in [
		(memory_defaults::MEMORY_ID, versioned(), false),
		("another/provider", versioned(), true),
		(memory_defaults::MEMORY_ID, run, true),
	] {
		let (learned, calls) = learn(provider, source, authorized, false).await;
		assert!(matches!(learned, Err(Error::ForbiddenBecause(_))));
		assert_eq!(calls, 0);
	}
}

#[tokio::test]
async fn learning_refuses_causal_links_between_unadmitted_facts() {
	let (learned, calls) = learn(memory_defaults::MEMORY_ID, versioned(), true, true).await;
	assert!(matches!(learned, Err(Error::Invalid(_))));
	assert_eq!(calls, 1);
}
