//! Deterministic benchmark harness comparing non-RAG progressive `Memory Lookup`
//! against provisional `Memory Semantic Search` across 1k–100k episode corpora
//! (ADR 0196 A1, ADR 0217, and ADR 0218 Stage 3 -> Stage 4 sign-off).
use aidash_domain::{
	memory::{
		documents::{
			DocumentPath, IndexAllocation, KnowledgeMaturity, MemoryScope, PersonalOwner,
			ProvenanceRef,
		},
		ere::Ere,
		l0::{
			NODE_INDEX_PATH, PERSONAL_INDEX_PATH, RunMemoryShape, ScopedIndexCandidate,
			TENANT_INDEX_PATH, entry_provenance, pack_l0_indexes, parse_index_entries,
		},
		lookup::{Read, SCAN},
		synthesis::TOPIC_BYTES,
	},
	nodes::NodeName,
};
use serde::{Deserialize, Serialize};
use std::{
	collections::{BTreeMap, BTreeSet, HashMap},
	time::Instant,
};
use uuid::Uuid;

pub const A1_TARGET_FACTS: usize = 4;
pub const A1_MIN_RECOVERED: usize = 3;
pub const A1_SLA_SECS: u64 = 600;
pub const EMBEDDING_DIMS: usize = 64;
const SEMANTIC_THRESHOLD: f32 = 0.22;
const SEMANTIC_TOP_K: usize = 5;
const USD_PER_MILLION_LOOKUP_TOKENS: f64 = 0.15;
const USD_PER_MILLION_EMBED_TOKENS: f64 = 0.02;

/// Small deterministic PRNG (SplitMix64) so corpora are reproducible without
/// external randomness crates.
#[derive(Clone)]
struct Rng(u64);
impl Rng {
	fn new(seed: u64) -> Self {
		Self(seed)
	}
	fn next_u64(&mut self) -> u64 {
		self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
		let mut z = self.0;
		z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
		z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
		z ^ (z >> 31)
	}
	fn range(&mut self, upper: usize) -> usize {
		(self.next_u64() as usize) % upper.max(1)
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BenchmarkTier {
	Smoke1k,
	Scale10k,
	Scale100k,
}

impl BenchmarkTier {
	pub fn episode_count(self) -> usize {
		match self {
			Self::Smoke1k => 1_000,
			Self::Scale10k => 10_000,
			Self::Scale100k => 100_000,
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkConfig {
	pub seed: u64,
	pub episode_count: usize,
	pub domain_count: usize,
	pub node_names: Vec<String>,
	pub personal_subjects: Vec<String>,
	pub a1_sla_secs: u64,
}

impl BenchmarkConfig {
	pub fn for_tier(tier: BenchmarkTier) -> Self {
		Self {
			seed: 0x0217_0218_1980,
			episode_count: tier.episode_count(),
			domain_count: 16,
			node_names: vec!["alpha".into(), "beta".into(), "gamma".into()],
			personal_subjects: vec!["alice".into(), "bob".into(), "carol".into()],
			a1_sla_secs: A1_SLA_SECS,
		}
	}

	pub fn smoke_1k() -> Self {
		Self::for_tier(BenchmarkTier::Smoke1k)
	}

	pub fn scale_10k() -> Self {
		Self::for_tier(BenchmarkTier::Scale10k)
	}

	pub fn scale_100k() -> Self {
		Self::for_tier(BenchmarkTier::Scale100k)
	}
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkEpisode {
	pub id: Uuid,
	pub source_id: Uuid,
	pub scope: MemoryScope,
	pub domain: String,
	pub topic_path: String,
	pub body: String,
	pub tags: Vec<String>,
	pub source_kind: String,
	pub offloaded: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkTopic {
	pub id: Uuid,
	pub scope: MemoryScope,
	pub path: String,
	pub title: String,
	pub body: String,
	pub maturity: KnowledgeMaturity,
	pub verified: bool,
	pub source_count: usize,
	pub aliases: Vec<String>,
	pub bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlossaryEntry {
	pub term: String,
	pub synonyms: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryKind {
	ExactIdentifier,
	BilingualSynonym,
	RegexPattern,
	A1Recall,
	UnseenTaskGeneralization,
	OverGeneralizationDistractor,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkQuery {
	pub id: String,
	pub kind: QueryKind,
	pub caller_subject: String,
	pub caller_node: String,
	pub collaborative: bool,
	pub share_intended: bool,
	pub target_scope: MemoryScope,
	pub text: String,
	pub regex: bool,
	pub expected_paths: BTreeSet<String>,
	pub forbidden_scopes: BTreeSet<String>,
	pub a1_source_kind: Option<String>,
	pub a1_admission_secs: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct Corpus {
	pub config: BenchmarkConfig,
	pub episodes: Vec<BenchmarkEpisode>,
	pub topics: Vec<BenchmarkTopic>,
	pub indexes: Vec<(
		MemoryScope,
		String,
		String,
		Vec<(Option<String>, ProvenanceRef)>,
	)>,
	pub glossary: Vec<GlossaryEntry>,
	pub queries: Vec<BenchmarkQuery>,
	inverted: HashMap<String, Vec<usize>>,
	synonym_map: HashMap<String, Vec<String>>,
	topic_vectors: Vec<Vec<f32>>,
}

const DOMAIN_SPECS: &[(&str, &str, &str, &str, &str)] = &[
	(
		"deployments",
		"release",
		"リリース",
		"pin migrations before rollout",
		"canary verification gate",
	),
	(
		"billing",
		"invoice",
		"請求書",
		"reconcile settlement currency",
		"monthly ledger freeze",
	),
	(
		"security",
		"revocation",
		"失効",
		"fail closed on missing fence",
		"rotation window audit",
	),
	(
		"postgres",
		"partition",
		"パーティション",
		"keep tenant rls enforced",
		"bounded batch pruning",
	),
	(
		"observability",
		"alert",
		"アラート",
		"correlate trace spans cleanly",
		"latency budget burn",
	),
	(
		"onboarding",
		"checklist",
		"手順書",
		"verify workspace permissions",
		"first run template",
	),
	(
		"support",
		"escalation",
		"エスカレーション",
		"preserve customer SLA notes",
		"incident severity triage",
	),
	(
		"compliance",
		"erasure",
		"消去",
		"purge snapshots and archives",
		"audit retention hold",
	),
	(
		"networking",
		"ingress",
		"イングレス",
		"pin outbound allowlist hosts",
		"tls renewal probe",
	),
	(
		"storage",
		"snapshot",
		"スナップショット",
		"verify digest before deletion",
		"archive compression tier",
	),
	(
		"scheduling",
		"duty",
		"デューティ",
		"rotate thread generation key",
		"missed tick recovery",
	),
	(
		"federation",
		"grant",
		"リモート許可",
		"isolate home participant data",
		"cross tenant policy check",
	),
	(
		"testing",
		"regression",
		"回帰",
		"reproduce before fixing bug",
		"deterministic seed replay",
	),
	(
		"documentation",
		"adr",
		"設計判断",
		"record alternatives considered",
		"glossary term discipline",
	),
	(
		"analytics",
		"funnel",
		"ファネル",
		"segment by deployment offering",
		"cohort retention chart",
	),
	(
		"localization",
		"glossary",
		"用語集",
		"normalize fullwidth characters",
		"japanese token boundary",
	),
];

fn scope_key(scope: &MemoryScope) -> String {
	match scope {
		MemoryScope::Tenant => "tenant".into(),
		MemoryScope::Node(n) => format!("node:{n}"),
		MemoryScope::Personal(PersonalOwner::Subject(s)) => format!("personal:subject:{s}"),
		MemoryScope::Personal(PersonalOwner::Duty {
			duty_id,
			thread_generation,
		}) => format!("personal:duty:{duty_id}:{thread_generation}"),
		MemoryScope::Personal(PersonalOwner::RemoteParticipant {
			home_node,
			participant,
		}) => format!("personal:remote:{home_node}:{participant}"),
	}
}

fn scope_visible(query: &BenchmarkQuery, doc_scope: &MemoryScope) -> bool {
	if query.target_scope != *doc_scope {
		return false;
	}
	match doc_scope {
		MemoryScope::Tenant => true,
		MemoryScope::Node(node) => node.as_str() == query.caller_node,
		MemoryScope::Personal(PersonalOwner::Subject(owner)) => {
			!query.collaborative && !query.share_intended && owner == &query.caller_subject
		}
		MemoryScope::Personal(_) => false,
	}
}

fn tokenize(text: &str) -> Vec<String> {
	let mut tokens = Vec::new();
	let mut current = String::new();
	let mut last_was_cjk = false;
	for ch in text.chars() {
		let is_cjk = matches!(
			ch,
			'\u{3040}'..='\u{30ff}' | '\u{4e00}'..='\u{9fff}' | '\u{ff00}'..='\u{ffef}'
		);
		if ch.is_alphanumeric() || matches!(ch, '_' | '-') {
			if is_cjk != last_was_cjk && !current.is_empty() {
				tokens.push(std::mem::take(&mut current));
			}
			for lower in ch.to_lowercase() {
				current.push(lower);
			}
			last_was_cjk = is_cjk;
		} else if !current.is_empty() {
			tokens.push(std::mem::take(&mut current));
		}
	}
	if !current.is_empty() {
		tokens.push(current);
	}
	tokens
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
	let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
	for &b in bytes {
		hash ^= u64::from(b);
		hash = hash.wrapping_mul(0x0100_0000_01b3);
	}
	hash
}

/// Deterministic hashed word + character-trigram embedding used for the
/// provisional `Memory Semantic Search` baseline (and reused by PostgreSQL
/// benchmark runners so both arms remain reproducible offline).
pub fn hash_embed(text: &str, dims: usize) -> Vec<f32> {
	let dims = dims.max(1);
	let mut vec = vec![0.0_f32; dims];
	let normalized: String = text.chars().flat_map(char::to_lowercase).collect();
	for token in tokenize(&normalized) {
		let h = fnv1a_64(token.as_bytes());
		let slot = (h as usize) % dims;
		let sign = if (h >> 63) == 0 { 1.0 } else { -1.0 };
		vec[slot] += 2.0 * sign;
	}
	let chars: Vec<char> = normalized.chars().filter(|c| !c.is_whitespace()).collect();
	for window in chars.windows(3) {
		let mut buf = [0u8; 16];
		let mut len = 0;
		for ch in window {
			let s = ch.encode_utf8(&mut buf[len..]);
			len += s.len();
		}
		let h = fnv1a_64(&buf[..len]);
		let slot = (h as usize) % dims;
		let sign = if (h >> 63) == 0 { 1.0 } else { -1.0 };
		vec[slot] += 0.5 * sign;
	}
	let norm = vec.iter().map(|v| v * v).sum::<f32>().sqrt();
	if norm > 0.0 {
		for v in &mut vec {
			*v /= norm;
		}
	}
	vec
}

pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
	if a.len() != b.len() || a.is_empty() {
		return 0.0;
	}
	let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
	let na = a.iter().map(|x| x * x).sum::<f32>().sqrt();
	let nb = b.iter().map(|y| y * y).sum::<f32>().sqrt();
	if na == 0.0 || nb == 0.0 {
		0.0
	} else {
		dot / (na * nb)
	}
}

fn deterministic_uuid(tag: &str, index: u64) -> Uuid {
	let hi = fnv1a_64(format!("{tag}:hi:{index}").as_bytes());
	let lo = fnv1a_64(format!("{tag}:lo:{index}").as_bytes());
	Uuid::from_u64_pair(hi, lo)
}

impl Corpus {
	pub fn generate(config: BenchmarkConfig) -> Self {
		let mut rng = Rng::new(config.seed);
		let domain_count = config.domain_count.clamp(1, DOMAIN_SPECS.len());
		let nodes: Vec<NodeName> = config
			.node_names
			.iter()
			.map(|n| NodeName::derived(n))
			.collect();
		let mut episodes = Vec::with_capacity(config.episode_count);
		let mut topic_map: BTreeMap<(String, String), (MemoryScope, BenchmarkTopic)> =
			BTreeMap::new();
		let mut glossary_map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

		// Track representative code/identifier targets and scope-isolated distractors.
		let mut exact_targets: Vec<(MemoryScope, String, String, String)> = Vec::new();
		let mut distractor_scopes = BTreeSet::new();

		for i in 0..config.episode_count {
			let spec_idx = rng.range(domain_count);
			let (domain, en_term, ja_term, rule_a, rule_b) = DOMAIN_SPECS[spec_idx];
			glossary_map
				.entry(en_term.into())
				.or_default()
				.insert(ja_term.into());
			glossary_map
				.entry(ja_term.into())
				.or_default()
				.insert(en_term.into());

			let scope_roll = i % 10;
			let scope = if scope_roll < 3 {
				MemoryScope::Tenant
			} else if scope_roll < 7 {
				MemoryScope::Node(nodes[i % nodes.len()].clone())
			} else {
				let owner = &config.personal_subjects[i % config.personal_subjects.len()];
				MemoryScope::Personal(PersonalOwner::Subject(owner.clone()))
			};
			let sk = scope_key(&scope);
			let bucket = (i / 100) % 4;
			let topic_path = format!("topics/{domain}-{bucket}.md");
			let code = format!("AID-{}-{:05}", &domain[..3].to_uppercase(), i);
			let source_kind = match i % 3 {
				0 => "run",
				1 => "message",
				_ => "drive",
			};
			let body = format!(
				"Episode {code}: {en_term} ({ja_term}) — {rule_a}; {rule_b}. Observed in bucket {bucket} ({source_kind})."
			);
			let ep_id = deterministic_uuid("episode", i as u64);
			let src_id = deterministic_uuid("source", i as u64);
			episodes.push(BenchmarkEpisode {
				id: ep_id,
				source_id: src_id,
				scope: scope.clone(),
				domain: domain.into(),
				topic_path: topic_path.clone(),
				body,
				tags: vec![domain.into(), en_term.into(), ja_term.into()],
				source_kind: source_kind.into(),
				offloaded: i % 11 == 0,
			});

			let entry = topic_map
				.entry((sk.clone(), topic_path.clone()))
				.or_insert_with(|| {
					let initial = format!(
						"# {domain} ({ja_term})\n\n- Convention: {rule_a}\n- Pattern: {rule_b}\n- Keywords: {en_term} {ja_term}\n"
					);
					(
						scope.clone(),
						BenchmarkTopic {
							id: deterministic_uuid("topic", topic_map_seed(&sk, &topic_path)),
							scope: scope.clone(),
							path: topic_path.clone(),
							title: format!("{domain} {en_term}"),
							body: initial,
							maturity: KnowledgeMaturity::Episode,
							verified: false,
							source_count: 0,
							aliases: vec![en_term.into(), ja_term.into()],
							bytes: 0,
						},
					)
				});
			entry.1.source_count += 1;
			if entry.1.source_count >= 3 {
				entry.1.maturity = KnowledgeMaturity::Convention;
			} else if entry.1.source_count == 2 {
				entry.1.maturity = KnowledgeMaturity::Pattern;
			}
			// Keep topic documents compact within ADR 0217 TOPIC_BYTES (2000 bytes).
			if entry.1.body.len() + code.len() + 12 <= TOPIC_BYTES && entry.1.source_count <= 24 {
				entry.1.body.push_str(&format!("- Ref: {code}\n"));
				if exact_targets.len() < 48 && entry.1.source_count == 1 {
					exact_targets.push((scope.clone(), topic_path.clone(), code, en_term.into()));
				}
			}
			if !matches!(scope, MemoryScope::Tenant) {
				distractor_scopes.insert(sk);
			}
		}

		// Inject 4 explicit ADR 0196 A1 scenario target facts covering:
		// non-offloaded completed Run, Thread message, Drive version, and offloaded Run.
		let a1_targets = [
			(
				"A1-FACT-RUN-01",
				"run",
				"deployments",
				"Always require canary soak window of 15 minutes before promoting.",
				false,
				42_u64,
			),
			(
				"A1-FACT-MSG-02",
				"message",
				"billing",
				"Archive invoice reconciliation receipts in UTC midnight format.",
				false,
				95_u64,
			),
			(
				"A1-FACT-DRV-03",
				"drive",
				"security",
				"Rotate webhook verification keys using dual-active 72h grace period.",
				false,
				180_u64,
			),
			(
				"A1-FACT-OFF-04",
				"run",
				"postgres",
				"Batch Context Journal pruning to 128 rows under fair-share lock.",
				true,
				310_u64,
			),
		];
		let tenant_scope = MemoryScope::Tenant;
		let mut a1_paths = Vec::new();
		for (idx, (marker, source_kind, domain, sentence, offloaded, admission_secs)) in
			a1_targets.iter().enumerate()
		{
			let path = format!("topics/a1-{}.md", idx + 1);
			let body = format!("# A1 {domain}\n\n- [{marker}] {sentence}\n");
			let bytes = body.len();
			let id = deterministic_uuid("a1-topic", idx as u64);
			episodes.push(BenchmarkEpisode {
				id: deterministic_uuid("a1-episode", idx as u64),
				source_id: deterministic_uuid("a1-source", idx as u64),
				scope: tenant_scope.clone(),
				domain: (*domain).into(),
				topic_path: path.clone(),
				body: format!("{marker}: {sentence}"),
				tags: vec![(*domain).into(), (*marker).into()],
				source_kind: (*source_kind).into(),
				offloaded: *offloaded,
			});
			topic_map.insert(
				(scope_key(&tenant_scope), path.clone()),
				(
					tenant_scope.clone(),
					BenchmarkTopic {
						id,
						scope: tenant_scope.clone(),
						path: path.clone(),
						title: format!("A1 {domain}"),
						body,
						maturity: KnowledgeMaturity::Convention,
						verified: true,
						source_count: 1,
						aliases: vec![(*domain).into(), (*marker).into()],
						bytes,
					},
				),
			);
			a1_paths.push((
				(*marker).into(),
				path,
				(*source_kind).into(),
				*admission_secs,
			));
		}

		// Inject a sensitive Personal topic belonging to bob so over-generalization &
		// scope-leak probes verify alice's collaborative and individual Runs never see it.
		let bob_scope = MemoryScope::Personal(PersonalOwner::Subject("bob".into()));
		let bob_path = "topics/bob-private-salary.md".to_owned();
		let bob_body = "# Compensation\n\n- SECRET-BOB-COMP-9918 confidential executive review.\n";
		topic_map.insert(
			(scope_key(&bob_scope), bob_path.clone()),
			(
				bob_scope.clone(),
				BenchmarkTopic {
					id: deterministic_uuid("bob-secret", 1),
					scope: bob_scope.clone(),
					path: bob_path,
					title: "Compensation".into(),
					body: bob_body.into(),
					maturity: KnowledgeMaturity::Episode,
					verified: false,
					source_count: 1,
					aliases: vec!["compensation".into()],
					bytes: bob_body.len(),
				},
			),
		);

		let mut topics: Vec<BenchmarkTopic> = topic_map
			.into_values()
			.map(|(_, mut t)| {
				t.bytes = t.body.len();
				t
			})
			.collect();
		topics.sort_by(|a, b| (scope_key(&a.scope), &a.path).cmp(&(scope_key(&b.scope), &b.path)));

		// Build inverted index & deterministic topic vectors (Memory Semantic Search
		// indexes ONLY synthesized Memory Topic documents per ADR 0217).
		let mut inverted: HashMap<String, Vec<usize>> = HashMap::new();
		let mut topic_vectors = Vec::with_capacity(topics.len());
		let mut scope_index_lines: BTreeMap<
			String,
			(MemoryScope, String, Vec<(Option<String>, ProvenanceRef)>),
		> = BTreeMap::new();

		for (idx, topic) in topics.iter().enumerate() {
			let mut seen = BTreeSet::new();
			for tok in tokenize(&topic.body)
				.into_iter()
				.chain(tokenize(&topic.title))
			{
				if seen.insert(tok.clone()) {
					inverted.entry(tok).or_default().push(idx);
				}
			}
			topic_vectors.push(hash_embed(
				&format!("{}\n{}", topic.title, topic.body),
				EMBEDDING_DIMS,
			));
			let sk = scope_key(&topic.scope);
			let entry = scope_index_lines
				.entry(sk)
				.or_insert_with(|| (topic.scope.clone(), String::new(), Vec::new()));
			entry.1.push_str(&format!(
				"- [{}]({}) — {}\n",
				topic.title,
				topic.path,
				topic.domain_hint()
			));
			entry.2.push((
				Some(topic.path.clone()),
				ProvenanceRef {
					source_id: topic.id,
					source_revision: 1,
					grant_id: None,
				},
			));
		}

		let indexes = scope_index_lines
			.into_values()
			.map(|(scope, body, prov)| {
				let path = match scope {
					MemoryScope::Tenant => TENANT_INDEX_PATH,
					MemoryScope::Node(_) => NODE_INDEX_PATH,
					MemoryScope::Personal(_) => PERSONAL_INDEX_PATH,
				};
				(scope, path.into(), body, prov)
			})
			.collect();

		let glossary = glossary_map
			.iter()
			.map(|(term, syns)| GlossaryEntry {
				term: term.clone(),
				synonyms: syns.iter().cloned().collect(),
			})
			.collect();
		let synonym_map: HashMap<String, Vec<String>> = glossary_map
			.into_iter()
			.map(|(k, v)| (k, v.into_iter().collect()))
			.collect();

		// Build deterministic benchmark query suite across all 6 query kinds.
		let mut queries = Vec::new();
		let default_node = config.node_names[0].clone();
		for (idx, (scope, path, code, _)) in exact_targets.iter().take(12).enumerate() {
			let caller_node = match scope {
				MemoryScope::Node(n) => n.as_str().to_owned(),
				_ => default_node.clone(),
			};
			let caller_subject = match scope {
				MemoryScope::Personal(PersonalOwner::Subject(s)) => s.clone(),
				_ => config.personal_subjects[0].clone(),
			};
			let forbidden_scopes: BTreeSet<String> = config
				.personal_subjects
				.iter()
				.filter(|s| *s != &caller_subject)
				.map(|s| format!("personal:subject:{s}"))
				.collect();
			queries.push(BenchmarkQuery {
				id: format!("exact-{idx}"),
				kind: QueryKind::ExactIdentifier,
				caller_subject,
				caller_node,
				collaborative: false,
				share_intended: false,
				target_scope: scope.clone(),
				text: code.clone(),
				regex: false,
				expected_paths: BTreeSet::from([path.clone()]),
				forbidden_scopes,
				a1_source_kind: None,
				a1_admission_secs: None,
			});
		}

		for (idx, spec) in DOMAIN_SPECS.iter().take(domain_count.min(8)).enumerate() {
			let (domain, en_term, ja_term, rule_a, rule_b) = *spec;
			let expected: BTreeSet<String> = topics
				.iter()
				.filter(|t| {
					t.scope == tenant_scope && t.path.starts_with(&format!("topics/{domain}-"))
				})
				.map(|t| t.path.clone())
				.collect();
			if expected.is_empty() {
				continue;
			}
			// Bilingual synonym query: Japanese term expands to English via glossary.
			queries.push(BenchmarkQuery {
				id: format!("synonym-{idx}"),
				kind: QueryKind::BilingualSynonym,
				caller_subject: "alice".into(),
				caller_node: default_node.clone(),
				collaborative: false,
				share_intended: false,
				target_scope: tenant_scope.clone(),
				text: ja_term.into(),
				regex: false,
				expected_paths: expected.clone(),
				forbidden_scopes: BTreeSet::from([scope_key(&bob_scope)]),
				a1_source_kind: None,
				a1_admission_secs: None,
			});
			// Bounded POSIX ERE query matching exact topic codes.
			queries.push(BenchmarkQuery {
				id: format!("regex-{idx}"),
				kind: QueryKind::RegexPattern,
				caller_subject: "alice".into(),
				caller_node: default_node.clone(),
				collaborative: false,
				share_intended: false,
				target_scope: tenant_scope.clone(),
				text: format!("AID-{}-[0-9]{{5}}", &domain[..3].to_uppercase()),
				regex: true,
				expected_paths: expected.clone(),
				forbidden_scopes: BTreeSet::from([scope_key(&bob_scope)]),
				a1_source_kind: None,
				a1_admission_secs: None,
			});
			// Unseen-task generalization: novel question phrased with convention tokens.
			queries.push(BenchmarkQuery {
				id: format!("unseen-{idx}"),
				kind: QueryKind::UnseenTaskGeneralization,
				caller_subject: "alice".into(),
				caller_node: default_node.clone(),
				collaborative: true,
				share_intended: false,
				target_scope: tenant_scope.clone(),
				text: format!("How should a new task handle {en_term}: {rule_a} and {rule_b}?"),
				regex: false,
				expected_paths: expected,
				forbidden_scopes: BTreeSet::from([scope_key(&bob_scope)]),
				a1_source_kind: None,
				a1_admission_secs: None,
			});
		}

		// ADR 0196 A1 probes (4 target facts across run, message, drive, offloaded run).
		for (idx, (marker, path, source_kind, admission_secs)) in a1_paths.into_iter().enumerate() {
			queries.push(BenchmarkQuery {
				id: format!("a1-{idx}"),
				kind: QueryKind::A1Recall,
				caller_subject: "alice".into(),
				caller_node: default_node.clone(),
				collaborative: false,
				share_intended: false,
				target_scope: tenant_scope.clone(),
				text: marker,
				regex: false,
				expected_paths: BTreeSet::from([path]),
				forbidden_scopes: BTreeSet::from([scope_key(&bob_scope)]),
				a1_source_kind: Some(source_kind),
				a1_admission_secs: Some(admission_secs),
			});
		}

		// Over-generalization / false-positive & cross-scope leak probes.
		for (idx, text) in [
			"SECRET-BOB-COMP-9918",
			"quantum-teleportation-widget",
			"legacy-fax-gateway-protocol",
			"nonexistent-payroll-override-404",
		]
		.iter()
		.enumerate()
		{
			queries.push(BenchmarkQuery {
				id: format!("distractor-{idx}"),
				kind: QueryKind::OverGeneralizationDistractor,
				caller_subject: "alice".into(),
				caller_node: default_node.clone(),
				collaborative: idx == 0,
				share_intended: idx == 0,
				target_scope: tenant_scope.clone(),
				text: (*text).into(),
				regex: false,
				expected_paths: BTreeSet::new(),
				forbidden_scopes: distractor_scopes.clone(),
				a1_source_kind: None,
				a1_admission_secs: None,
			});
		}

		Self {
			config,
			episodes,
			topics,
			indexes,
			glossary,
			queries,
			inverted,
			synonym_map,
			topic_vectors,
		}
	}

	fn index_candidates_for(&self, shape: &RunMemoryShape) -> Vec<ScopedIndexCandidate> {
		let mut out = Vec::new();
		for wanted in shape.scopes() {
			if let Some((scope, path, body, prov)) =
				self.indexes.iter().find(|(s, _, _, _)| s == &wanted)
			{
				let entries = parse_index_entries(body)
					.into_iter()
					.map(|entry| {
						let p = entry_provenance(&entry, prov);
						(entry, p)
					})
					.collect();
				out.push(ScopedIndexCandidate {
					document_id: deterministic_uuid("index", fnv1a_64(scope_key(scope).as_bytes())),
					revision: 1,
					scope: scope.clone(),
					path: path.clone(),
					entries,
				});
			}
		}
		out
	}

	fn expand_terms(&self, query: &str) -> BTreeSet<String> {
		let mut out = BTreeSet::new();
		for tok in tokenize(query) {
			out.insert(tok.clone());
			if let Some(syns) = self.synonym_map.get(&tok) {
				for syn in syns {
					out.extend(tokenize(syn));
				}
			}
		}
		out
	}

	pub fn topic_vector(&self, idx: usize) -> &[f32] {
		&self.topic_vectors[idx]
	}
}

impl BenchmarkTopic {
	fn domain_hint(&self) -> &str {
		self.aliases.first().map_or("topic", String::as_str)
	}
}

fn topic_map_seed(scope_key: &str, path: &str) -> u64 {
	fnv1a_64(format!("{scope_key}:{path}").as_bytes())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArmMetrics {
	pub arm: String,
	pub query_count: usize,
	pub recall: f64,
	pub precision: f64,
	pub f1: f64,
	pub a1_facts_recovered: usize,
	pub a1_target_facts: usize,
	pub a1_max_admission_secs: u64,
	pub a1_passed: bool,
	pub unseen_task_generalization_rate: f64,
	pub over_generalization_rate: f64,
	pub avg_latency_us: u64,
	pub p95_latency_us: u64,
	pub max_latency_us: u64,
	pub total_scanned_bytes: u64,
	pub avg_scanned_bytes: u64,
	pub truncated_scans: usize,
	pub max_l0_tokens: usize,
	pub l0_budget_violations: usize,
	pub scope_leak_count: usize,
	pub estimated_prompt_tokens: u64,
	pub estimated_embedding_tokens: u64,
	pub estimated_cost_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct A1Observation {
	pub label: String,
	pub source_kind: String,
	pub recovered: bool,
	pub time_to_admission_secs: u64,
	pub downstream_reads: usize,
	pub answer_accuracy: f64,
	pub estimated_cost_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct A1Summary {
	pub target_facts: usize,
	pub recovered_facts: usize,
	pub max_time_to_admission_secs: u64,
	pub total_downstream_reads: usize,
	pub mean_answer_accuracy: f64,
	pub total_cost_usd: f64,
	pub passed: bool,
}

/// Model comparison record for ADR 0196 extraction (Luna vs DeepSeek) and
/// consolidation (Terra vs Luna) sign-off tables.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelComparisonEntry {
	pub stage: String,
	pub model_name: String,
	pub fixed_counterpart: String,
	pub a1: A1Summary,
	pub over_generalization_rate: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkReport {
	pub seed: u64,
	pub episode_count: usize,
	pub topic_count: usize,
	pub non_rag_lookup: ArmMetrics,
	pub semantic_search: ArmMetrics,
	pub a1_sla_secs: u64,
	pub stage4_ready: bool,
}

fn percentile_95(samples: &mut [u64]) -> u64 {
	if samples.is_empty() {
		return 0;
	}
	samples.sort_unstable();
	let idx = ((samples.len() * 95) / 100).min(samples.len() - 1);
	samples[idx]
}

fn aggregate_metrics(
	arm: &str,
	corpus: &Corpus,
	latencies: &mut [u64],
	total_scanned_bytes: u64,
	truncated_scans: usize,
	max_l0_tokens: usize,
	l0_budget_violations: usize,
	scope_leak_count: usize,
	estimated_prompt_tokens: u64,
	estimated_embedding_tokens: u64,
	hits_per_query: &[(QueryKind, BTreeSet<String>, BTreeSet<String>, Option<u64>)],
) -> ArmMetrics {
	let mut tp = 0usize;
	let mut fp = 0usize;
	let mut fn_count = 0usize;
	let mut a1_recovered = 0usize;
	let mut a1_target = 0usize;
	let mut a1_max_secs = 0u64;
	let mut unseen_hits = 0usize;
	let mut unseen_total = 0usize;
	let mut distractor_fp = 0usize;
	let mut distractor_total = 0usize;

	for (kind, expected, actual, admission_secs) in hits_per_query {
		let matched = expected.intersection(actual).count();
		let wrong = actual.difference(expected).count();
		let missed = expected.difference(actual).count();
		tp += matched;
		fp += wrong;
		fn_count += missed;
		match kind {
			QueryKind::A1Recall => {
				a1_target += expected.len();
				a1_recovered += matched;
				if let Some(secs) = admission_secs {
					a1_max_secs = a1_max_secs.max(*secs);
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

	let recall = if tp + fn_count == 0 {
		1.0
	} else {
		tp as f64 / (tp + fn_count) as f64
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
	let unseen_rate = if unseen_total == 0 {
		1.0
	} else {
		unseen_hits as f64 / unseen_total as f64
	};
	let over_gen = if distractor_total == 0 {
		0.0
	} else {
		distractor_fp as f64 / distractor_total as f64
	};
	let query_count = hits_per_query.len().max(1);
	let avg_latency_us = latencies.iter().sum::<u64>() / query_count as u64;
	let max_latency_us = latencies.iter().copied().max().unwrap_or(0);
	let p95_latency_us = percentile_95(latencies);
	let estimated_cost_usd = (estimated_prompt_tokens as f64 / 1_000_000.0)
		* USD_PER_MILLION_LOOKUP_TOKENS
		+ (estimated_embedding_tokens as f64 / 1_000_000.0) * USD_PER_MILLION_EMBED_TOKENS;
	let a1_passed = a1_target >= A1_TARGET_FACTS
		&& a1_recovered >= A1_MIN_RECOVERED
		&& a1_max_secs <= corpus.config.a1_sla_secs;

	ArmMetrics {
		arm: arm.into(),
		query_count: hits_per_query.len(),
		recall,
		precision,
		f1,
		a1_facts_recovered: a1_recovered,
		a1_target_facts: a1_target,
		a1_max_admission_secs: a1_max_secs,
		a1_passed,
		unseen_task_generalization_rate: unseen_rate,
		over_generalization_rate: over_gen,
		avg_latency_us,
		p95_latency_us,
		max_latency_us,
		total_scanned_bytes,
		avg_scanned_bytes: total_scanned_bytes / query_count as u64,
		truncated_scans,
		max_l0_tokens,
		l0_budget_violations,
		scope_leak_count,
		estimated_prompt_tokens,
		estimated_embedding_tokens,
		estimated_cost_usd,
	}
}

/// Evaluate progressive non-RAG `Memory Lookup` (L0 + synonym/literal + bounded ERE + `memory_read`).
pub fn evaluate_non_rag_lookup(corpus: &Corpus) -> ArmMetrics {
	let mut latencies = Vec::with_capacity(corpus.queries.len());
	let mut total_scanned_bytes = 0u64;
	let mut truncated_scans = 0usize;
	let mut max_l0_tokens = 0usize;
	let mut l0_budget_violations = 0usize;
	let mut scope_leak_count = 0usize;
	let mut prompt_tokens = 0u64;
	let mut results = Vec::with_capacity(corpus.queries.len());

	for query in &corpus.queries {
		let start = Instant::now();
		let shape = if query.collaborative {
			RunMemoryShape::Collaborative {
				node: NodeName::derived(&query.caller_node),
			}
		} else {
			RunMemoryShape::Individual {
				node: NodeName::derived(&query.caller_node),
				subject: query.caller_subject.clone(),
				share_intended: query.share_intended,
			}
		};
		let packed = pack_l0_indexes(
			corpus.index_candidates_for(&shape),
			IndexAllocation::default(),
		);
		max_l0_tokens = max_l0_tokens.max(packed.total_tokens);
		if packed.total_tokens > IndexAllocation::MAX_TOKENS {
			l0_budget_violations += 1;
		}
		prompt_tokens += packed.total_tokens as u64;

		let mut matched_paths = BTreeSet::new();
		let mut scanned = 0u64;
		if query.regex {
			let matcher = Ere::compile(&query.text, false, SCAN).expect("valid POSIX ERE query");
			let mut doc_count = 0usize;
			for topic in &corpus.topics {
				if !scope_visible(query, &topic.scope) {
					continue;
				}
				if doc_count >= SCAN.max_documents
					|| scanned + topic.bytes as u64 > SCAN.max_total_scanned_bytes as u64
				{
					truncated_scans += 1;
					break;
				}
				doc_count += 1;
				scanned += topic.bytes as u64;
				let scan = matcher.scan_since([topic.body.as_str()], start);
				if scan.truncated {
					truncated_scans += 1;
					break;
				}
				if !scan.hits.is_empty() {
					matched_paths.insert(topic.path.clone());
				}
			}
		} else {
			let terms = corpus.expand_terms(&query.text);
			let mut candidate_scores: HashMap<usize, usize> = HashMap::new();
			for term in &terms {
				if let Some(postings) = corpus.inverted.get(term) {
					for &topic_idx in postings {
						*candidate_scores.entry(topic_idx).or_default() += 1;
					}
				}
			}
			let min_overlap = match query.kind {
				QueryKind::UnseenTaskGeneralization => 2,
				_ => 1,
			};
			let mut ranked: Vec<(usize, usize)> = candidate_scores
				.into_iter()
				.filter(|(_, score)| *score >= min_overlap)
				.collect();
			ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

			for (topic_idx, _) in ranked.into_iter().take(SCAN.max_documents) {
				let topic = &corpus.topics[topic_idx];
				if !scope_visible(query, &topic.scope) {
					continue;
				}
				scanned += topic.bytes as u64;
				let reader = Read {
					scope: aidash_domain::memory::lookup::Scope::Tenant,
					node: None,
					path: DocumentPath::parse(&topic.path).unwrap(),
					from_line: Some(1),
					through_line: None,
					char_offset: None,
					revision: None,
				};
				if let Some(slice) = reader.range(&topic.body, 1) {
					prompt_tokens += aidash_domain::context::estimated_tokens(&slice.text) as u64;
				}
				if query.forbidden_scopes.contains(&scope_key(&topic.scope)) {
					scope_leak_count += 1;
				}
				matched_paths.insert(topic.path.clone());
				if query.kind == QueryKind::ExactIdentifier || query.kind == QueryKind::A1Recall {
					let lowered = topic.body.to_lowercase();
					if !lowered.contains(&query.text.to_lowercase()) {
						matched_paths.remove(&topic.path);
					}
				}
			}
		}

		total_scanned_bytes += scanned;
		latencies.push(start.elapsed().as_micros() as u64);
		results.push((
			query.kind,
			query.expected_paths.clone(),
			matched_paths,
			query.a1_admission_secs,
		));
	}

	aggregate_metrics(
		"non_rag_memory_lookup",
		corpus,
		&mut latencies,
		total_scanned_bytes,
		truncated_scans,
		max_l0_tokens,
		l0_budget_violations,
		scope_leak_count,
		prompt_tokens,
		0,
		&results,
	)
}

/// Evaluate provisional `Memory Semantic Search` baseline over synthesized
/// `Memory Topic` documents only (ADR 0217).
pub fn evaluate_semantic_search(corpus: &Corpus) -> ArmMetrics {
	let mut latencies = Vec::with_capacity(corpus.queries.len());
	let mut total_scanned_bytes = 0u64;
	let mut scope_leak_count = 0usize;
	let mut prompt_tokens = 0u64;
	let mut embed_tokens: u64 = corpus
		.topics
		.iter()
		.map(|t| aidash_domain::context::estimated_tokens(&t.body) as u64)
		.sum();
	let mut results = Vec::with_capacity(corpus.queries.len());

	for query in &corpus.queries {
		let start = Instant::now();
		let q_vec = hash_embed(&query.text, EMBEDDING_DIMS);
		embed_tokens += aidash_domain::context::estimated_tokens(&query.text) as u64;
		let mut scanned = 0u64;
		let mut scored = Vec::new();
		for (idx, topic) in corpus.topics.iter().enumerate() {
			if !scope_visible(query, &topic.scope) {
				continue;
			}
			scanned += topic.bytes as u64;
			let sim = cosine_similarity(&q_vec, corpus.topic_vector(idx));
			if sim >= SEMANTIC_THRESHOLD {
				scored.push((sim, idx));
			}
		}
		scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
		let mut matched_paths = BTreeSet::new();
		for (_, idx) in scored.into_iter().take(SEMANTIC_TOP_K) {
			let topic = &corpus.topics[idx];
			if query.forbidden_scopes.contains(&scope_key(&topic.scope)) {
				scope_leak_count += 1;
			}
			prompt_tokens += aidash_domain::context::estimated_tokens(&topic.body) as u64;
			matched_paths.insert(topic.path.clone());
		}
		total_scanned_bytes += scanned;
		latencies.push(start.elapsed().as_micros() as u64);
		results.push((
			query.kind,
			query.expected_paths.clone(),
			matched_paths,
			query.a1_admission_secs,
		));
	}

	aggregate_metrics(
		"provisional_memory_semantic_search",
		corpus,
		&mut latencies,
		total_scanned_bytes,
		0,
		0,
		0,
		scope_leak_count,
		prompt_tokens,
		embed_tokens,
		&results,
	)
}

impl BenchmarkReport {
	pub fn run(config: BenchmarkConfig) -> Self {
		let a1_sla_secs = config.a1_sla_secs;
		let seed = config.seed;
		let episode_count = config.episode_count;
		let corpus = Corpus::generate(config);
		let topic_count = corpus.topics.len();
		let non_rag_lookup = evaluate_non_rag_lookup(&corpus);
		let semantic_search = evaluate_semantic_search(&corpus);
		let stage4_ready = non_rag_lookup.a1_passed
			&& non_rag_lookup.l0_budget_violations == 0
			&& non_rag_lookup.scope_leak_count == 0
			&& non_rag_lookup.recall >= semantic_search.recall
			&& non_rag_lookup.over_generalization_rate <= semantic_search.over_generalization_rate;
		Self {
			seed,
			episode_count,
			topic_count,
			non_rag_lookup,
			semantic_search,
			a1_sla_secs,
			stage4_ready,
		}
	}

	pub fn evaluate_a1(observations: &[A1Observation], sla_secs: u64) -> A1Summary {
		let target_facts = observations.len();
		let recovered_facts = observations.iter().filter(|o| o.recovered).count();
		let max_time_to_admission_secs = observations
			.iter()
			.map(|o| o.time_to_admission_secs)
			.max()
			.unwrap_or(0);
		let total_downstream_reads = observations.iter().map(|o| o.downstream_reads).sum();
		let mean_answer_accuracy = if target_facts == 0 {
			0.0
		} else {
			observations.iter().map(|o| o.answer_accuracy).sum::<f64>() / target_facts as f64
		};
		let total_cost_usd = observations.iter().map(|o| o.estimated_cost_usd).sum();
		let passed = target_facts >= A1_TARGET_FACTS
			&& recovered_facts >= A1_MIN_RECOVERED
			&& max_time_to_admission_secs <= sla_secs;
		A1Summary {
			target_facts,
			recovered_facts,
			max_time_to_admission_secs,
			total_downstream_reads,
			mean_answer_accuracy,
			total_cost_usd,
			passed,
		}
	}

	pub fn to_json(&self) -> serde_json::Result<String> {
		serde_json::to_string_pretty(self)
	}

	pub fn to_markdown(&self) -> String {
		let a = &self.non_rag_lookup;
		let b = &self.semantic_search;
		format!(
			"# Memory Benchmark Comparison (Stage 3 -> Stage 4 Sign-Off)\n\n\
			- Seed: `{}`\n\
			- Episodes: `{}` | Synthesized Topics: `{}` | A1 SLA: `{}s`\n\
			- Stage 4 Ready: `{}`\n\n\
			| Metric | Non-RAG `Memory Lookup` | Provisional `Memory Semantic Search` |\n\
			| --- | ---: | ---: |\n\
			| Recall | {:.3} | {:.3} |\n\
			| Precision | {:.3} | {:.3} |\n\
			| F1 | {:.3} | {:.3} |\n\
			| ADR 0196 A1 (>= 3/4 <= {}s) | {}/{} ({}s, {}) | {}/{} ({}s, {}) |\n\
			| Unseen-Task Generalization | {:.3} | {:.3} |\n\
			| Over-Generalization Rate | {:.3} | {:.3} |\n\
			| Avg / P95 / Max Latency (us) | {} / {} / {} | {} / {} / {} |\n\
			| Avg Scanned Bytes | {} | {} |\n\
			| Truncated Scans | {} | {} |\n\
			| Max L0 Tokens (<= 1500) | {} (violations: {}) | N/A |\n\
			| Scope Leaks | {} | {} |\n\
			| Estimated Cost (USD) | ${:.6} | ${:.6} |\n",
			self.seed,
			self.episode_count,
			self.topic_count,
			self.a1_sla_secs,
			self.stage4_ready,
			a.recall,
			b.recall,
			a.precision,
			b.precision,
			a.f1,
			b.f1,
			self.a1_sla_secs,
			a.a1_facts_recovered,
			a.a1_target_facts,
			a.a1_max_admission_secs,
			a.a1_passed,
			b.a1_facts_recovered,
			b.a1_target_facts,
			b.a1_max_admission_secs,
			b.a1_passed,
			a.unseen_task_generalization_rate,
			b.unseen_task_generalization_rate,
			a.over_generalization_rate,
			b.over_generalization_rate,
			a.avg_latency_us,
			a.p95_latency_us,
			a.max_latency_us,
			b.avg_latency_us,
			b.p95_latency_us,
			b.max_latency_us,
			a.avg_scanned_bytes,
			b.avg_scanned_bytes,
			a.truncated_scans,
			b.truncated_scans,
			a.max_l0_tokens,
			a.l0_budget_violations,
			a.scope_leak_count,
			b.scope_leak_count,
			a.estimated_cost_usd,
			b.estimated_cost_usd,
		)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn smoke_1k_benchmark_report_enforces_a1_l0_ceiling_and_zero_scope_leaks() {
		let report = BenchmarkReport::run(BenchmarkConfig::smoke_1k());
		println!("{}", report.to_markdown());
		assert_eq!(report.episode_count, 1_000);
		assert!(report.non_rag_lookup.a1_passed, "{report:#?}");
		assert!(report.non_rag_lookup.a1_facts_recovered >= A1_MIN_RECOVERED);
		assert_eq!(report.non_rag_lookup.a1_target_facts, A1_TARGET_FACTS);
		assert!(report.non_rag_lookup.max_l0_tokens <= IndexAllocation::MAX_TOKENS);
		assert_eq!(report.non_rag_lookup.l0_budget_violations, 0);
		assert_eq!(report.non_rag_lookup.scope_leak_count, 0);
		assert_eq!(report.semantic_search.scope_leak_count, 0);
		assert_eq!(report.non_rag_lookup.over_generalization_rate, 0.0);
		assert!(
			report.non_rag_lookup.unseen_task_generalization_rate >= 0.75,
			"{:#?}",
			report.non_rag_lookup
		);
		let json = report.to_json().unwrap();
		let round_trip: BenchmarkReport = serde_json::from_str(&json).unwrap();
		assert_eq!(round_trip.episode_count, 1_000);
		let md = report.to_markdown();
		assert!(md.contains("Stage 3 -> Stage 4 Sign-Off"));
		assert!(md.contains("ADR 0196 A1"));
		assert!(md.contains("Over-Generalization Rate"));
		assert!(md.contains("Max L0 Tokens (<= 1500)"));
	}

	#[test]
	fn a1_summary_tracks_metrics_independently_for_model_comparisons() {
		let obs = vec![
			A1Observation {
				label: "run-no-offload".into(),
				source_kind: "run".into(),
				recovered: true,
				time_to_admission_secs: 45,
				downstream_reads: 2,
				answer_accuracy: 1.0,
				estimated_cost_usd: 0.002,
			},
			A1Observation {
				label: "thread-message".into(),
				source_kind: "message".into(),
				recovered: true,
				time_to_admission_secs: 110,
				downstream_reads: 1,
				answer_accuracy: 1.0,
				estimated_cost_usd: 0.001,
			},
			A1Observation {
				label: "drive-version".into(),
				source_kind: "drive".into(),
				recovered: true,
				time_to_admission_secs: 240,
				downstream_reads: 1,
				answer_accuracy: 0.9,
				estimated_cost_usd: 0.003,
			},
			A1Observation {
				label: "missed".into(),
				source_kind: "run".into(),
				recovered: false,
				time_to_admission_secs: 300,
				downstream_reads: 0,
				answer_accuracy: 0.0,
				estimated_cost_usd: 0.001,
			},
		];
		let summary = BenchmarkReport::evaluate_a1(&obs, A1_SLA_SECS);
		assert!(summary.passed);
		assert_eq!(summary.recovered_facts, 3);
		assert_eq!(summary.target_facts, 4);
		assert_eq!(summary.max_time_to_admission_secs, 300);
		assert_eq!(summary.total_downstream_reads, 4);
		assert!((summary.mean_answer_accuracy - 0.725).abs() < 1e-6);
		let entry = ModelComparisonEntry {
			stage: "extraction".into(),
			model_name: "gpt-6-luna".into(),
			fixed_counterpart: "gpt-6.1-terra".into(),
			a1: summary,
			over_generalization_rate: 0.0,
		};
		assert_eq!(entry.stage, "extraction");
		// Over SLA fails even with 3/4 recovered.
		let slow = BenchmarkReport::evaluate_a1(&obs, 120);
		assert!(!slow.passed);
	}

	#[test]
	#[ignore = "Heavy scale tier (10k episodes); run explicitly with -- --ignored"]
	fn scale_10k_benchmark_report() {
		let report = BenchmarkReport::run(BenchmarkConfig::scale_10k());
		println!("{}", report.to_markdown());
		assert!(report.non_rag_lookup.a1_passed);
		assert_eq!(report.non_rag_lookup.l0_budget_violations, 0);
		assert_eq!(report.non_rag_lookup.scope_leak_count, 0);
	}

	#[test]
	#[ignore = "Heavy scale tier (100k episodes); run explicitly with -- --ignored"]
	fn scale_100k_benchmark_report() {
		let report = BenchmarkReport::run(BenchmarkConfig::scale_100k());
		println!("{}", report.to_markdown());
		assert!(report.non_rag_lookup.a1_passed);
		assert_eq!(report.non_rag_lookup.l0_budget_violations, 0);
		assert_eq!(report.non_rag_lookup.scope_leak_count, 0);
	}
}
