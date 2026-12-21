//! Real PostgreSQL + PGroonga benchmark runner comparing non-RAG progressive
//! `Memory Lookup` against provisional `Memory Semantic Search` (ADR 0196 A1,
//! ADR 0217, and ADR 0218 Stage 3 -> Stage 4 sign-off).
use super::*;
use crate::apps::{
	execution::test_database::database,
	knowledge::services::memory_lookup::{l0::start_l0, local},
};
use aidash_application::memory::benchmarks::{
	A1_MIN_RECOVERED, A1_SLA_SECS, A1_TARGET_FACTS, ArmMetrics, BenchmarkConfig, BenchmarkReport,
	Corpus, EMBEDDING_DIMS, QueryKind, cosine_similarity, hash_embed,
};
use aidash_domain::memory::{
	documents::{IndexAllocation, MemoryScope, PersonalOwner},
	lookup::{Data, Lookup},
};
use rstest::rstest;
use std::{collections::BTreeSet, time::Instant};

async fn seed_corpus_in_postgres(f: &Fixture, corpus: &Corpus) {
	let driver = f.driver();
	// Ensure every node referenced by the generated benchmark corpus exists in `nodes`.
	let mut corpus_nodes = BTreeSet::new();
	for topic in &corpus.topics {
		if let MemoryScope::Node(n) = &topic.scope {
			corpus_nodes.insert(n.as_str().to_owned());
		}
	}
	for (scope, _, _, _) in &corpus.indexes {
		if let MemoryScope::Node(n) = scope {
			corpus_nodes.insert(n.as_str().to_owned());
		}
	}
	for node in corpus_nodes {
		sqlx::query(
			"INSERT INTO node_names (name,tenant,created_at) VALUES ($1,$2,clock_timestamp()) ON CONFLICT DO NOTHING",
		)
		.bind(&node)
		.bind(TENANT)
		.execute(driver)
		.await
		.unwrap();
		sqlx::query(
			"INSERT INTO nodes (name,tenant,label,is_default,created_at,created_by_kind) VALUES ($1,$2,$1,false,clock_timestamp(),'deployment_administrator') ON CONFLICT DO NOTHING",
		)
		.bind(&node)
		.bind(TENANT)
		.execute(driver)
		.await
		.unwrap();
	}
	// Seed glossary synonyms for PGroonga `pgroonga_query_expand`.
	for entry in &corpus.glossary {
		let key = aidash_domain::registry::rules::digest(&json!([TENANT, entry.term]));
		sqlx::query(
			"INSERT INTO memory_synonyms (tenant, term, synonyms) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
		)
		.bind(TENANT)
		.bind(&key[7..])
		.bind(&entry.synonyms)
		.execute(driver)
		.await
		.unwrap();
	}
	// Batch-insert synthesized Memory Topics (ADR 0217).
	for topic in &corpus.topics {
		let (scope_kind, node, owner_kind, owner_id) = match &topic.scope {
			MemoryScope::Tenant => ("tenant", None, None, None),
			MemoryScope::Node(n) => ("node", Some(n.as_str()), None, None),
			MemoryScope::Personal(PersonalOwner::Subject(s)) => {
				("personal", None, Some("subject"), Some(s.as_str()))
			}
			MemoryScope::Personal(_) => continue,
		};
		let maturity = json!(topic.maturity).as_str().unwrap().to_owned();
		sqlx::query(
			"INSERT INTO memory_documents (id,tenant,scope_kind,node,owner_kind,owner_id,virtual_path,doc_kind,title,body,categories,maturity,verification,revision,revoked,metadata,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,'topic',$8,$9,'[\"procedure\"]',$10,$11,1,false,'{}',now(),now()) ON CONFLICT DO NOTHING",
		)
		.bind(topic.id)
		.bind(TENANT)
		.bind(scope_kind)
		.bind(node)
		.bind(owner_kind)
		.bind(owner_id)
		.bind(&topic.path)
		.bind(&topic.title)
		.bind(&topic.body)
		.bind(&maturity)
		.bind(if topic.verified { "verified" } else { "supported" })
		.execute(driver)
		.await
		.unwrap();
	}
	// Seed L0 INDEX.md / MEMORY.md documents.
	for (scope, path, body, _) in &corpus.indexes {
		let (scope_kind, node, owner_kind, owner_id) = match scope {
			MemoryScope::Tenant => ("tenant", None, None, None),
			MemoryScope::Node(n) => ("node", Some(n.as_str()), None, None),
			MemoryScope::Personal(PersonalOwner::Subject(s)) => {
				("personal", None, Some("subject"), Some(s.as_str()))
			}
			MemoryScope::Personal(_) => continue,
		};
		sqlx::query(
			"INSERT INTO memory_documents (id,tenant,scope_kind,node,owner_kind,owner_id,virtual_path,doc_kind,title,body,maturity,verification,revision,revoked,metadata,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,'index','Memory Index',$8,'convention','unverified',1,false,'{}',now(),now()) ON CONFLICT DO NOTHING",
		)
		.bind(Uuid::new_v4())
		.bind(TENANT)
		.bind(scope_kind)
		.bind(node)
		.bind(owner_kind)
		.bind(owner_id)
		.bind(path)
		.bind(body)
		.execute(driver)
		.await
		.unwrap();
	}
}

async fn run_pg_benchmark(f: &Fixture, config: BenchmarkConfig) -> BenchmarkReport {
	let corpus = Corpus::generate(config.clone());
	seed_corpus_in_postgres(f, &corpus).await;
	let (_, _, run, mut task) = f
		.create_run_with_agent(&f.alice, &f.node_a, "bench-agent", "1.0.0", "READY", false)
		.await;

	// Run Non-RAG progressive `Memory Lookup` against real PostgreSQL + PGroonga + ERE.
	let mut lookup_latencies = Vec::with_capacity(corpus.queries.len());
	let mut lookup_bytes = 0u64;
	let mut truncated = 0usize;
	let mut max_l0_tokens = 0usize;
	let mut l0_violations = 0usize;
	let mut lookup_leaks = 0usize;
	let mut lookup_prompt_tokens = 0u64;
	let mut lookup_tp = 0usize;
	let mut lookup_fp = 0usize;
	let mut lookup_fn = 0usize;
	let mut a1_recovered = 0usize;
	let mut a1_target = 0usize;
	let mut a1_max_secs = 0u64;
	let mut unseen_hits = 0usize;
	let mut unseen_total = 0usize;
	let mut distractor_fp = 0usize;
	let mut distractor_total = 0usize;

	let l0_once = start_l0(&f.store, &run, &task).await.unwrap().unwrap();
	let l0_tokens = l0_once.content["total_tokens"].as_u64().unwrap_or(0) as usize;
	max_l0_tokens = max_l0_tokens.max(l0_tokens);
	if l0_tokens > IndexAllocation::MAX_TOKENS {
		l0_violations += 1;
	}
	lookup_prompt_tokens += l0_tokens as u64;

	for query in &corpus.queries {
		if !matches!(query.target_scope, MemoryScope::Tenant) {
			continue;
		}
		task.requirements = if query.share_intended {
			json!({"share_intended": true})
		} else {
			json!({})
		};
		// For natural-language unseen-task queries, extract the convention phrase
		// as an Agent does when calling `memory_grep` progressively.
		let grep_query = if query.kind == QueryKind::UnseenTaskGeneralization {
			query
				.text
				.split_once(": ")
				.and_then(|(_, rest)| rest.split_once(" and "))
				.map(|(rule_a, _)| rule_a)
				.unwrap_or(&query.text)
		} else {
			&query.text
		};
		let start = Instant::now();
		let (req, ere) = Lookup::parse(
			"memory_grep",
			json!({
				"scope": "tenant",
				"query": grep_query,
				"regex": query.regex,
				"limit": 20
			}),
		)
		.unwrap();
		let data = local(&f.store, &run, req, ere).await.unwrap();
		let mut actual = BTreeSet::new();
		if let Data::Grep(page) = data {
			if page.truncated {
				truncated += 1;
			}
			for hit in page.entries {
				lookup_bytes += hit.snippet.len() as u64;
				if hit.snippet.contains("SECRET-BOB") {
					lookup_leaks += 1;
				}
				actual.insert(hit.path);
			}
		}
		lookup_latencies.push(start.elapsed().as_micros() as u64);
		let matched = query.expected_paths.intersection(&actual).count();
		lookup_tp += matched;
		lookup_fp += actual.difference(&query.expected_paths).count();
		lookup_fn += query.expected_paths.difference(&actual).count();
		match query.kind {
			QueryKind::A1Recall => {
				a1_target += query.expected_paths.len();
				a1_recovered += matched;
				if let Some(secs) = query.a1_admission_secs {
					a1_max_secs = a1_max_secs.max(secs);
				}
			}
			QueryKind::UnseenTaskGeneralization => {
				unseen_total += 1;
				if matched > 0 {
					unseen_hits += 1;
				}
			}
			QueryKind::OverGeneralizationDistractor => {
				distractor_total += 1;
				if !actual.is_empty() {
					distractor_fp += 1;
				}
			}
			_ => {}
		}
	}

	// Provisional `Memory Semantic Search` baseline over PostgreSQL active Tenant topics.
	let rows: Vec<(String, String)> = sqlx::query_as(
		"SELECT virtual_path, body FROM memory_documents WHERE tenant=$1 AND scope_kind='tenant' AND doc_kind='topic' AND revoked=false ORDER BY virtual_path",
	)
	.bind(TENANT)
	.fetch_all(f.driver())
	.await
	.unwrap();
	let indexed: Vec<(String, usize, Vec<f32>)> = rows
		.iter()
		.map(|(p, b)| (p.clone(), b.len(), hash_embed(b, EMBEDDING_DIMS)))
		.collect();
	let mut sem_latencies = Vec::new();
	let mut sem_bytes = 0u64;
	let mut sem_tp = 0usize;
	let mut sem_fp = 0usize;
	let mut sem_fn = 0usize;
	let mut sem_a1_rec = 0usize;
	let mut sem_a1_tgt = 0usize;
	let mut sem_a1_secs = 0u64;
	let mut sem_unseen_hits = 0usize;
	let mut sem_unseen_total = 0usize;
	let mut sem_dist_fp = 0usize;
	let mut sem_dist_total = 0usize;
	let mut sem_embed_tokens: u64 = rows
		.iter()
		.map(|(_, b)| aidash_domain::context::estimated_tokens(b) as u64)
		.sum();
	let mut sem_prompt_tokens = 0u64;
	for query in &corpus.queries {
		if !matches!(query.target_scope, MemoryScope::Tenant) {
			continue;
		}
		let start = Instant::now();
		let q_vec = hash_embed(&query.text, EMBEDDING_DIMS);
		sem_embed_tokens += aidash_domain::context::estimated_tokens(&query.text) as u64;
		let mut scored: Vec<(f32, &str, usize)> = indexed
			.iter()
			.map(|(p, bytes, v)| (cosine_similarity(&q_vec, v), p.as_str(), *bytes))
			.filter(|(s, _, _)| *s >= 0.22)
			.collect();
		scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
		let mut actual = BTreeSet::new();
		for (_, path, bytes) in scored.into_iter().take(5) {
			sem_bytes += bytes as u64;
			sem_prompt_tokens += (bytes / 4) as u64;
			actual.insert(path.to_owned());
		}
		sem_latencies.push(start.elapsed().as_micros() as u64);
		let matched = query.expected_paths.intersection(&actual).count();
		sem_tp += matched;
		sem_fp += actual.difference(&query.expected_paths).count();
		sem_fn += query.expected_paths.difference(&actual).count();
		match query.kind {
			QueryKind::A1Recall => {
				sem_a1_tgt += query.expected_paths.len();
				sem_a1_rec += matched;
				if let Some(secs) = query.a1_admission_secs {
					sem_a1_secs = sem_a1_secs.max(secs);
				}
			}
			QueryKind::UnseenTaskGeneralization => {
				sem_unseen_total += 1;
				if matched > 0 {
					sem_unseen_hits += 1;
				}
			}
			QueryKind::OverGeneralizationDistractor => {
				sem_dist_total += 1;
				if !actual.is_empty() {
					sem_dist_fp += 1;
				}
			}
			_ => {}
		}
	}

	let build = |arm: &str,
	             tp: usize,
	             fp: usize,
	             fn_c: usize,
	             a1_rec: usize,
	             a1_tgt: usize,
	             a1_secs: u64,
	             u_hits: usize,
	             u_tot: usize,
	             d_fp: usize,
	             d_tot: usize,
	             lats: &mut Vec<u64>,
	             bytes: u64,
	             trunc: usize,
	             l0_max: usize,
	             l0_viol: usize,
	             leaks: usize,
	             p_tok: u64,
	             e_tok: u64| {
		lats.sort_unstable();
		let n = lats.len().max(1);
		let recall = if tp + fn_c == 0 {
			1.0
		} else {
			tp as f64 / (tp + fn_c) as f64
		};
		let precision = if tp + fp == 0 {
			1.0
		} else {
			tp as f64 / (tp + fp) as f64
		};
		let f1 = if recall + precision == 0.0 {
			0.0
		} else {
			2.0 * recall * precision / (recall + precision)
		};
		let p95 = lats.get(((n * 95) / 100).min(n - 1)).copied().unwrap_or(0);
		let max_lat = lats.last().copied().unwrap_or(0);
		let avg_lat = lats.iter().sum::<u64>() / n as u64;
		ArmMetrics {
			arm: arm.into(),
			query_count: lats.len(),
			recall,
			precision,
			f1,
			a1_facts_recovered: a1_rec,
			a1_target_facts: a1_tgt,
			a1_max_admission_secs: a1_secs,
			a1_passed: a1_tgt >= A1_TARGET_FACTS
				&& a1_rec >= A1_MIN_RECOVERED
				&& a1_secs <= A1_SLA_SECS,
			unseen_task_generalization_rate: if u_tot == 0 {
				1.0
			} else {
				u_hits as f64 / u_tot as f64
			},
			over_generalization_rate: if d_tot == 0 {
				0.0
			} else {
				d_fp as f64 / d_tot as f64
			},
			avg_latency_us: avg_lat,
			p95_latency_us: p95,
			max_latency_us: max_lat,
			total_scanned_bytes: bytes,
			avg_scanned_bytes: bytes / n as u64,
			truncated_scans: trunc,
			max_l0_tokens: l0_max,
			l0_budget_violations: l0_viol,
			scope_leak_count: leaks,
			estimated_prompt_tokens: p_tok,
			estimated_embedding_tokens: e_tok,
			estimated_cost_usd: (p_tok as f64 / 1_000_000.0) * 0.15
				+ (e_tok as f64 / 1_000_000.0) * 0.02,
		}
	};
	let non_rag_lookup = build(
		"pg_non_rag_memory_lookup",
		lookup_tp,
		lookup_fp,
		lookup_fn,
		a1_recovered,
		a1_target,
		a1_max_secs,
		unseen_hits,
		unseen_total,
		distractor_fp,
		distractor_total,
		&mut lookup_latencies,
		lookup_bytes,
		truncated,
		max_l0_tokens,
		l0_violations,
		lookup_leaks,
		lookup_prompt_tokens,
		0,
	);
	let semantic_search = build(
		"pg_provisional_memory_semantic_search",
		sem_tp,
		sem_fp,
		sem_fn,
		sem_a1_rec,
		sem_a1_tgt,
		sem_a1_secs,
		sem_unseen_hits,
		sem_unseen_total,
		sem_dist_fp,
		sem_dist_total,
		&mut sem_latencies,
		sem_bytes,
		0,
		0,
		0,
		0,
		sem_prompt_tokens,
		sem_embed_tokens,
	);
	let stage4_ready = non_rag_lookup.a1_passed
		&& non_rag_lookup.l0_budget_violations == 0
		&& non_rag_lookup.scope_leak_count == 0;
	BenchmarkReport {
		seed: config.seed,
		episode_count: config.episode_count,
		topic_count: corpus.topics.len(),
		non_rag_lookup,
		semantic_search,
		a1_sla_secs: config.a1_sla_secs,
		stage4_ready,
	}
}

#[rstest]
#[tokio::test]
async fn pg_benchmark_smoke_1k_episodes_compares_lookup_and_semantic(
	#[future] database: DatabaseFixture,
) {
	let f = setup(database.await, None).await;
	let report = run_pg_benchmark(&f, BenchmarkConfig::smoke_1k()).await;
	println!("{}", report.to_markdown());
	assert!(report.non_rag_lookup.a1_passed, "{report:#?}");
	assert_eq!(report.non_rag_lookup.l0_budget_violations, 0);
	assert_eq!(report.non_rag_lookup.scope_leak_count, 0);
	assert_eq!(report.non_rag_lookup.over_generalization_rate, 0.0);
}

#[rstest]
#[tokio::test]
#[ignore = "Heavy PostgreSQL scale tier (10k episodes); run explicitly with -- --ignored"]
async fn pg_benchmark_scale_10k_episodes(#[future] database: DatabaseFixture) {
	let f = setup(database.await, None).await;
	let report = run_pg_benchmark(&f, BenchmarkConfig::scale_10k()).await;
	println!("{}", report.to_markdown());
	assert!(report.non_rag_lookup.a1_passed, "{report:#?}");
	assert_eq!(report.non_rag_lookup.l0_budget_violations, 0);
	assert_eq!(report.non_rag_lookup.scope_leak_count, 0);
}

#[rstest]
#[tokio::test]
#[ignore = "Heavy PostgreSQL scale tier (100k episodes); run explicitly with -- --ignored"]
async fn pg_benchmark_scale_100k_episodes(#[future] database: DatabaseFixture) {
	let f = setup(database.await, None).await;
	let report = run_pg_benchmark(&f, BenchmarkConfig::scale_100k()).await;
	println!("{}", report.to_markdown());
	assert!(report.non_rag_lookup.a1_passed, "{report:#?}");
	assert_eq!(report.non_rag_lookup.l0_budget_violations, 0);
	assert_eq!(report.non_rag_lookup.scope_leak_count, 0);
}
