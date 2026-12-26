//! Persistence, dynamic `fences::admit` validity, revocation resurrection,
//! Erasure purges, and Fact-level Undo for Dreaming Memory Reconciliation (ADR 0262).
//!
//! Locks follow the order of publication: sources, topic, document rows in the
//! order of their IDs, and only then the rows of this module.
use super::*;
use crate::apps::knowledge::models::memory_documents::{
	MemoryFactSupersession as SupersessionRow, MemoryFactSupersessionSource as SupersessionSource,
	MemoryFactUndoPin as UndoPinRow, MemoryReconciliationState as StateRow,
	MemoryVerifiedCounterEvidence as CounterEvidenceRow,
};
use aidash_application::memory::reconciliation::{
	DEFAULT_MAX_RECONCILIATION_PAIRS, OpenPair, ReconciliationBatchInput, ReconciliationOutcome,
};
use aidash_domain::memory::{
	Learning,
	reconciliation::{
		DEFAULT_CONFIDENCE_THRESHOLD_MILLIONTHS, EpisodeFactRecord, ProvenanceRole, ReasonCode,
		SourceAuthority, VerdictKind, VerifiedAmendmentRef, pair_key,
	},
	synthesis::{ActiveCounterEvidence, ActiveSupersession, Verdicts},
};
use reinhardt::query::{BinOper, types::PgBinOper};

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ScopeCols {
	pub scope_kind: String,
	pub node: Option<String>,
	pub owner_kind: Option<String>,
	pub owner_id: Option<String>,
	pub home_node: Option<String>,
	pub thread_generation: Option<i64>,
}

pub(crate) fn scope_cols(scope: &MemoryScope) -> ScopeCols {
	match scope {
		MemoryScope::Tenant => ScopeCols {
			scope_kind: "tenant".into(),
			node: None,
			owner_kind: None,
			owner_id: None,
			home_node: None,
			thread_generation: None,
		},
		MemoryScope::Node(node) => ScopeCols {
			scope_kind: "node".into(),
			node: Some(node.as_str().to_owned()),
			owner_kind: None,
			owner_id: None,
			home_node: None,
			thread_generation: None,
		},
		MemoryScope::Personal(owner) => {
			let (owner_kind, owner_id, home_node, thread_generation) = match owner {
				PersonalOwner::Subject(s) => ("subject", s.clone(), None, None),
				PersonalOwner::Duty {
					duty_id,
					thread_generation,
				} => ("duty", duty_id.to_string(), None, Some(*thread_generation)),
				PersonalOwner::RemoteParticipant {
					home_node,
					participant,
				} => (
					"remote_participant",
					participant.clone(),
					Some(home_node.clone()),
					None,
				),
			};
			ScopeCols {
				scope_kind: "personal".into(),
				node: None,
				owner_kind: Some(owner_kind.into()),
				owner_id: Some(owner_id),
				home_node,
				thread_generation,
			}
		}
	}
}

/// The scope of a stored row.
trait Scoped {
	fn cols(&self) -> ScopeCols;
	fn scope(&self) -> Result<MemoryScope> {
		let cols = self.cols();
		parse_scope_cols(
			&cols.scope_kind,
			cols.node.as_deref(),
			cols.owner_kind.as_deref(),
			cols.owner_id.as_deref(),
			cols.home_node.as_deref(),
			cols.thread_generation,
		)
	}
}
macro_rules! scoped {
	($($row:ty),*) => {$(
		impl Scoped for $row {
			fn cols(&self) -> ScopeCols {
				ScopeCols {
					scope_kind: self.scope_kind.clone(),
					node: self.node.clone(),
					owner_kind: self.owner_kind.clone(),
					owner_id: self.owner_id.clone(),
					home_node: self.home_node.clone(),
					thread_generation: self.thread_generation,
				}
			}
		}
	)*};
}
scoped!(SupersessionRow, UndoPinRow, StateRow);

/// When the source of an episode took effect.
fn effective_at(episode: &Document) -> DateTime<Utc> {
	serde_json::from_value(episode.metadata.0["effective_at"].clone()).unwrap_or(episode.created_at)
}
fn source_kind(episode: &Document) -> &str {
	episode.metadata.0["action"].as_str().unwrap_or("run")
}

async fn active_pins(tx: &mut Tx, tenant: &str) -> Result<Vec<UndoPinRow>> {
	let mut pins = UndoPinRow::objects()
		.filter(UndoPinRow::field_tenant().eq(tenant))
		.order_by(&["pinned_at", "id"])
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?;
	pins.retain(|pin| pin.cleared_at.is_none());
	Ok(pins)
}

async fn load_pinned_fact_ids(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
) -> Result<BTreeSet<Uuid>> {
	let target = scope_cols(scope);
	Ok(active_pins(tx, tenant)
		.await?
		.into_iter()
		.filter(|pin| pin.cols() == target)
		.map(|pin| pin.fact_id)
		.collect())
}

/// Reads verdicts for one scope. A Tenant that learns from its Nodes also takes
/// over their verdicts.
struct Reader<'a> {
	tenant: &'a str,
	scope: &'a MemoryScope,
	target: ScopeCols,
	pins: Vec<UndoPinRow>,
	/// The Nodes a Tenant learns from, if it does.
	nodes: Option<BTreeSet<String>>,
}

/// What the validity of one verdict rests on.
struct Basis {
	admission: Admission,
	refs: Sources,
	support: Sources,
	winner_rank: (u8, DateTime<Utc>),
}

impl<'a> Reader<'a> {
	async fn new(tx: &mut Tx, tenant: &'a str, scope: &'a MemoryScope) -> Result<Self> {
		let learns = matches!(scope, MemoryScope::Tenant)
			&& candidates::tenant_dreaming_enabled(tx, tenant).await?;
		Ok(Self {
			tenant,
			scope,
			target: scope_cols(scope),
			pins: active_pins(tx, tenant).await?,
			nodes: if learns {
				Some(candidates::live_node_names(tx, tenant).await?)
			} else {
				None
			},
		})
	}

	/// The verdicts of this scope that nobody undid. A pin of the scope in which
	/// a verdict was reached, or of this one, protects the fact.
	async fn verdicts(&self, tx: &mut Tx, shadow: bool) -> Result<Vec<SupersessionRow>> {
		let mut rows = SupersessionRow::objects()
			.filter(SupersessionRow::field_tenant().eq(self.tenant))
			.order_by(&["created_at", "id"])
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?;
		rows.retain(|row| {
			let cols = row.cols();
			row.undone_at.is_none()
				&& (shadow || !row.shadow)
				&& (cols == self.target || (self.nodes.is_some() && cols.scope_kind == "node"))
				&& !self
					.pins_against(&cols)
					.any(|pin| pin.fact_id == row.loser_fact_id)
		});
		Ok(rows)
	}

	/// The pins that protect facts from a verdict that was reached in `scope`.
	fn pins_against(&self, scope: &ScopeCols) -> impl Iterator<Item = &UndoPinRow> {
		self.pins.iter().filter(move |pin| {
			let pinned = pin.cols();
			pinned == *scope || pinned == self.target
		})
	}

	/// Whether the text of an episode may be used in this scope.
	async fn admits(&self, tx: &mut Tx, doc: &Document, refs: &Sources) -> Result<Admission> {
		if doc.revoked || refs.is_empty() {
			return Ok(Admission::Refused);
		}
		if !matches!(self.scope, MemoryScope::Tenant) {
			return fences::decide(tx, self.tenant, refs, subject(self.scope), false).await;
		}
		match (&self.nodes, &doc.node) {
			(Some(live), Some(node)) if !live.contains(node) => Ok(Admission::Refused),
			(Some(_), _) => candidates::tenant_shareable(tx, self.tenant, doc, refs).await,
			(None, Some(_)) => Ok(Admission::Refused),
			(None, None) => fences::decide(tx, self.tenant, refs, None, false).await,
		}
	}

	/// A verdict counts only while its winner is there to be read.
	async fn basis(&self, tx: &mut Tx, row: &SupersessionRow) -> Result<Basis> {
		let mut basis = Basis {
			admission: Admission::Refused,
			refs: Sources::new(),
			support: Sources::new(),
			winner_rank: (0, row.created_at),
		};
		for source in SupersessionSource::objects()
			.filter(SupersessionSource::field_tenant().eq(self.tenant))
			.filter(SupersessionSource::field_supersession_id().eq(row.id))
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?
		{
			let r = ProvenanceRef {
				source_id: source.source_id,
				source_revision: source.source_revision,
				grant_id: source.grant_id,
			};
			match ProvenanceRole::parse(&source.role)? {
				ProvenanceRole::Winner => {
					basis.refs.insert(r);
				}
				ProvenanceRole::Support => {
					basis.refs.insert(r);
					basis.support.insert(r);
				}
				ProvenanceRole::Loser => {}
			}
		}
		if let Some(winner) = documents(tx, self.tenant, vec![row.winner_document_id])
			.await?
			.pop()
		{
			basis.admission = self.admits(tx, &winner, &basis.refs).await?;
			basis.winner_rank = (
				SourceAuthority::from_source_kind(source_kind(&winner)).rank(),
				effective_at(&winner),
			);
		}
		Ok(basis)
	}
}

/// The verdicts and the counter-evidence in force on one topic.
#[derive(Default)]
pub(super) struct Active {
	pub supersessions: Vec<ActiveSupersession>,
	pub counter_evidence: Vec<ActiveCounterEvidence>,
	pub read: Sources,
	/// Whether a verdict was left out that can turn out to be valid.
	pub undecided: bool,
	rows: Vec<Uuid>,
}
impl Active {
	/// Changes with every verdict, Undo, pin and acknowledgement on the topic.
	pub fn generation(&self) -> String {
		json!(self.rows).to_string()
	}
}

/// Derive the active enforced Fact Supersessions and the counter-evidence of a
/// topic from the current admission of their sources and the Undo pins.
pub(super) async fn load_active(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
	facts: &BTreeSet<Uuid>,
	amendments: &BTreeSet<Uuid>,
) -> Result<Active> {
	let mut active = Active::default();
	if facts.is_empty() && amendments.is_empty() {
		return Ok(active);
	}
	let reader = Reader::new(tx, tenant, scope).await?;
	let counter = if amendments.is_empty() {
		vec![]
	} else {
		CounterEvidenceRow::objects()
			.filter(CounterEvidenceRow::field_tenant().eq(tenant))
			.filter(
				CounterEvidenceRow::field_amendment_id()
					.is_in(amendments.iter().copied().collect::<Vec<_>>()),
			)
			.order_by(&["created_at", "id"])
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?
	};
	let counter: Vec<_> = counter
		.into_iter()
		.filter(|ce| !ce.shadow && ce.acknowledged_at.is_none())
		.collect();

	// Follow the verdicts from the facts of this topic. A class of duplicates can
	// reach through other topics.
	let mut rows = reader.verdicts(tx, false).await?;
	let mut reached = facts.clone();
	reached.extend(counter.iter().map(|ce| ce.fact_id));
	let mut related = vec![];
	loop {
		let (next, rest): (Vec<_>, Vec<_>) = rows.into_iter().partition(|row| {
			reached.contains(&row.winner_fact_id) || reached.contains(&row.loser_fact_id)
		});
		rows = rest;
		if next.is_empty() {
			break;
		}
		for row in &next {
			reached.extend([row.winner_fact_id, row.loser_fact_id]);
		}
		related.extend(next);
	}
	related.sort_by_key(|row| (row.created_at, row.id));
	let mut pinned = BTreeSet::new();
	for row in related {
		let basis = reader.basis(tx, &row).await?;
		active.undecided |= basis.admission == Admission::Undecided;
		if basis.admission != Admission::Granted {
			continue;
		}
		active.rows.push(row.id);
		let mut protected = BTreeSet::new();
		for pin in reader.pins_against(&row.cols()) {
			if reached.contains(&pin.fact_id) {
				protected.insert(pin.fact_id);
				pinned.insert(pin.id);
			}
		}
		active.read.extend(&basis.refs);
		active.supersessions.push(ActiveSupersession {
			winner_fact_id: row.winner_fact_id,
			loser_fact_id: row.loser_fact_id,
			kind: VerdictKind::parse(&row.verdict_kind)?,
			winner_rank: basis.winner_rank,
			support_sources: basis.support,
			protected,
		});
	}
	active.rows.extend(pinned);

	let verdicts = Verdicts::new(&active.supersessions);
	for ce in counter {
		// A fact that was replaced contradicts nothing any more.
		if verdicts.retires(Some(ce.fact_id)) {
			continue;
		}
		let Some(episode) = documents(tx, tenant, vec![ce.fact_document_id])
			.await?
			.pop()
		else {
			continue;
		};
		let refs = sources(tx, &episode).await?;
		let admission = reader.admits(tx, &episode, &refs).await?;
		active.undecided |= admission == Admission::Undecided;
		if admission != Admission::Granted {
			continue;
		}
		active.rows.push(ce.id);
		active.read.extend(&refs);
		active.counter_evidence.push(ActiveCounterEvidence {
			amendment_id: ce.amendment_id,
			fact_id: ce.fact_id,
			reason_code: ReasonCode::parse(&ce.reason_code)?,
			stage: ce.stage as u8,
			confidence_millionths: ce.confidence_millionths as u32,
			sources: refs,
		});
	}
	Ok(active)
}

/// Pairs that need no judge, because a verdict or counter-evidence is in force.
/// A verdict that lost its winner or its support does not count, so the pair is
/// compared again. Enforcement does not take a shadow verdict for its own.
async fn load_resolved_pairs(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
	shadow: bool,
) -> Result<BTreeSet<String>> {
	let reader = Reader::new(tx, tenant, scope).await?;
	let mut pairs = BTreeSet::new();
	for row in reader.verdicts(tx, shadow).await? {
		// One that cannot be decided now may still be valid.
		if reader.basis(tx, &row).await?.admission != Admission::Refused {
			pairs.insert(pair_key(row.winner_fact_id, row.loser_fact_id));
		}
	}
	for ce in CounterEvidenceRow::objects()
		.filter(CounterEvidenceRow::field_tenant().eq(tenant))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
	{
		if shadow || !ce.shadow {
			pairs.insert(pair_key(ce.amendment_id, ce.fact_id));
		}
	}
	Ok(pairs)
}

/// Lock document rows in the order of their IDs and read them again. A
/// withdrawal does not change the revision, so a copy from before the lock could
/// bring withdrawn text back.
async fn hold(tx: &mut Tx, tenant: &str, ids: BTreeSet<Uuid>) -> Result<Vec<Document>> {
	if ids.is_empty() {
		return Ok(vec![]);
	}
	lock_order::late::query_all(
		&mut **tx,
		LockResource::MemoryDocuments,
		ids.iter().copied().map(LockKey::Uuid).collect(),
		LockMode::NoKeyUpdate,
		// orm-query-exception: `lock_order` adds the row lock to this query.
		Query::select()
			.column("id")
			.from("memory_documents")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
			.order_by("id", Order::Asc)
			.to_owned(),
		Some("id"),
	)
	.await?;
	documents(tx, tenant, ids.into_iter().collect()).await
}

/// Let the next sweep synthesize an episode into its topic again, also when that
/// topic is gone because the episode's facts were all replaced.
pub(super) async fn synthesize_again(tx: &mut Tx, tenant: &str, episode: Uuid) -> Result<()> {
	for mut doc in hold(tx, tenant, BTreeSet::from([episode])).await? {
		if !doc.revoked
			&& doc.doc_kind == "episode"
			&& let Some(meta) = doc.metadata.0.as_object_mut()
			&& meta.remove("processed").is_some()
		{
			publish::save_locked(tx, &doc).await?;
		}
	}
	Ok(())
}

/// Keep the publishers of these topics out. The caller holds every source that
/// it still needs.
async fn lock_topics<'t>(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
	topics: impl Iterator<Item = &'t String>,
) -> Result<()> {
	for path in topics {
		let job = Job {
			tenant: tenant.to_owned(),
			scope: scope.clone(),
			path: path.clone(),
		};
		publish::lock(tx, &job, path).await?;
	}
	Ok(())
}

/// The episodes of every fact that verdicts join to the seeds. A verdict acts on
/// whole classes, so a change to one can bring back or replace a statement in a
/// topic that the verdict does not name. A Tenant can learn the verdicts of its
/// Nodes, so those scopes are followed together. The result may name more than a
/// change reaches, but never less.
async fn joined_episodes(
	tx: &mut Tx,
	tenant: &str,
	target: &ScopeCols,
	mut seeds: BTreeSet<Uuid>,
) -> Result<BTreeSet<Uuid>> {
	let shared = |cols: &ScopeCols| cols.scope_kind != "personal";
	let mut rows = SupersessionRow::objects()
		.filter(SupersessionRow::field_tenant().eq(tenant))
		.order_by(&["created_at", "id"])
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?;
	rows.retain(|row| {
		let cols = row.cols();
		!row.shadow
			&& row.undone_at.is_none()
			&& (cols == *target || (shared(&cols) && shared(target)))
	});
	let mut episodes = BTreeSet::new();
	loop {
		let (next, rest): (Vec<_>, Vec<_>) = rows.into_iter().partition(|row| {
			seeds.contains(&row.winner_fact_id) || seeds.contains(&row.loser_fact_id)
		});
		rows = rest;
		if next.is_empty() {
			return Ok(episodes);
		}
		for row in next {
			seeds.extend([row.winner_fact_id, row.loser_fact_id]);
			episodes.extend([row.winner_document_id, row.loser_document_id]);
		}
	}
}

/// Keep the publishers of these topics, and of every topic that a change to the
/// verdicts on `seeds` reaches, out. Returns the episodes of the latter. A writer
/// that joined more facts to them held the topic of one of these facts, so its
/// verdicts are visible once that lock is granted.
async fn lock_joined(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
	topics: impl IntoIterator<Item = String>,
	seeds: &BTreeSet<Uuid>,
) -> Result<BTreeSet<Uuid>> {
	let target = scope_cols(scope);
	let mut held = BTreeSet::new();
	let own = serde_json::to_string(scope)?;
	let mut wanted: BTreeMap<(String, String), MemoryScope> = topics
		.into_iter()
		.map(|path| ((own.clone(), path), scope.clone()))
		.collect();
	loop {
		let episodes = joined_episodes(tx, tenant, &target, seeds.clone()).await?;
		for doc in documents(tx, tenant, episodes.iter().copied().collect()).await? {
			let owner = super::scope(&doc)?;
			wanted.insert((serde_json::to_string(&owner)?, root(&doc)), owner);
		}
		let mut grew = false;
		for ((key, path), owner) in &wanted {
			if held.insert((key.clone(), path.clone())) {
				grew = true;
				lock_topics(tx, tenant, owner, std::iter::once(path)).await?;
			}
		}
		if !grew {
			return Ok(episodes);
		}
	}
}

/// Have topics of this scope rebuilt. Each one names the episodes that bring it
/// back when it has no live document. The topics of the `joined` episodes are
/// rebuilt too, in whichever scope they are. The caller holds [`lock_joined`].
async fn rebuild(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
	topics: BTreeMap<String, BTreeSet<Uuid>>,
	joined: BTreeSet<Uuid>,
) -> Result<()> {
	let mut ids = joined;
	for (path, episodes) in topics {
		let mut q = scoped_query(&Job {
			tenant: tenant.to_owned(),
			scope: scope.clone(),
			path: String::new(),
		});
		q.and_where(Expr::col("doc_kind").eq("topic"))
			.and_where(Expr::col("revoked").eq(false))
			.and_where(
				metadata("topic")
					.eq(path.as_str())
					.or(Expr::col("virtual_path").eq(path.as_str())),
			);
		let live: Vec<Uuid> = native::query_scalar(&q.to_string(PostgresQueryBuilder))
			.scalar_all(&mut **tx)
			.await?;
		if live.is_empty() {
			ids.extend(episodes);
		} else {
			ids.extend(live);
		}
	}
	for mut doc in hold(tx, tenant, ids).await? {
		if doc.revoked {
			continue;
		}
		let Some(meta) = doc.metadata.0.as_object_mut() else {
			continue;
		};
		if doc.doc_kind == "episode" {
			meta.remove("processed");
		} else {
			meta.insert("rebuild".into(), json!(true));
		}
		publish::save_locked(tx, &doc).await?;
	}
	Ok(())
}

/// The verdicts that a withdrawal reaches.
pub(super) struct Reached {
	/// Every verdict that names the source.
	pub named: BTreeSet<Uuid>,
	/// Episodes with a fact that one of the lost verdicts replaced, directly or as
	/// part of a class, and the episodes joined to them.
	pub revived: BTreeSet<Uuid>,
}

pub(super) async fn verdicts_on(
	tx: &mut Tx,
	tenant: &str,
	source_id: Uuid,
	action: &Kind,
	reader: Option<&str>,
) -> Result<Reached> {
	let mut reached = Reached {
		named: BTreeSet::new(),
		revived: BTreeSet::new(),
	};
	let mut revoked = BTreeSet::new();
	for source in SupersessionSource::objects()
		.filter(SupersessionSource::field_tenant().eq(tenant))
		.filter(SupersessionSource::field_source_id().eq(source_id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
	{
		let r = ProvenanceRef {
			source_id: source.source_id,
			source_revision: source.source_revision,
			grant_id: source.grant_id,
		};
		if !fences::denies(action, &r, reader) {
			continue;
		}
		reached.named.insert(source.supersession_id);
		// An erasure deletes every verdict that names the source.
		if matches!(action, Kind::Erasure)
			|| ProvenanceRole::parse(&source.role)? != ProvenanceRole::Loser
		{
			revoked.insert(source.supersession_id);
		}
	}
	if revoked.is_empty() {
		return Ok(reached);
	}
	let mut lost = vec![];
	for row in SupersessionRow::objects()
		.filter(SupersessionRow::field_tenant().eq(tenant))
		.filter(SupersessionRow::field_id().is_in(revoked.into_iter().collect::<Vec<_>>()))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
	{
		// Only the person who lost access stops reading the winner.
		let concerned = reader.is_none() || subject(&row.scope()?) == reader;
		if concerned && !row.shadow && row.undone_at.is_none() {
			lost.push((row.cols(), row.winner_fact_id, row.loser_fact_id));
		}
	}
	for (cols, winner, loser) in lost {
		let seeds = BTreeSet::from([winner, loser]);
		(reached.revived).extend(joined_episodes(tx, tenant, &cols, seeds).await?);
	}
	Ok(reached)
}

/// Purge everything that names an erased source, document or confirmation.
pub(super) async fn erase(
	tx: &mut Tx,
	tenant: &str,
	verdicts: BTreeSet<Uuid>,
	erased: Vec<Uuid>,
	amendments: Vec<Uuid>,
) -> Result<()> {
	for id in verdicts {
		SupersessionRow::objects()
			.delete_with_executor(&mut **tx, id)
			.await
			.map_err(FrameworkError::from)?;
	}
	let mut evidence = BTreeSet::new();
	if !amendments.is_empty() {
		for row in CounterEvidenceRow::objects()
			.filter(CounterEvidenceRow::field_tenant().eq(tenant))
			.filter(CounterEvidenceRow::field_amendment_id().is_in(amendments))
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?
		{
			evidence.insert(row.id);
		}
	}
	if !erased.is_empty() {
		for row in CounterEvidenceRow::objects()
			.filter(CounterEvidenceRow::field_tenant().eq(tenant))
			.filter(CounterEvidenceRow::field_fact_document_id().is_in(erased.clone()))
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?
		{
			evidence.insert(row.id);
		}
		for pin in UndoPinRow::objects()
			.filter(UndoPinRow::field_tenant().eq(tenant))
			.filter(UndoPinRow::field_document_id().is_in(erased.clone()))
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?
		{
			UndoPinRow::objects()
				.delete_with_executor(&mut **tx, pin.id)
				.await
				.map_err(FrameworkError::from)?;
		}
		let mut states = BTreeSet::new();
		for side in [
			StateRow::field_first_document_id().is_in(erased.clone()),
			StateRow::field_second_document_id().is_in(erased),
		] {
			for state in StateRow::objects()
				.filter(StateRow::field_tenant().eq(tenant))
				.filter(side)
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?
			{
				states.insert(state.id);
			}
		}
		for id in states {
			StateRow::objects()
				.delete_with_executor(&mut **tx, id)
				.await
				.map_err(FrameworkError::from)?;
		}
	}
	for id in evidence {
		CounterEvidenceRow::objects()
			.delete_with_executor(&mut **tx, id)
			.await
			.map_err(FrameworkError::from)?;
	}
	Ok(())
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PersistedCounts {
	pub supersessions: usize,
	pub counter_evidence: usize,
	pub unresolved: usize,
	pub deferred: usize,
}

/// Fenced write transaction for a completed reconciliation batch (ADR 0224, ADR 0262).
pub(crate) async fn persist_outcome(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
	shadow: bool,
	outcome: &ReconciliationOutcome,
) -> Result<PersistedCounts> {
	let validated = &outcome.validated;
	let mut counts = PersistedCounts::default();
	let now = Utc::now();

	// Every source first, then every topic. Taking them verdict by verdict could
	// make two writers wait for each other.
	let mut refs = Sources::new();
	for s in &validated.supersessions {
		refs.extend(s.winner_sources.iter().chain(&s.loser_sources));
	}
	for ce in &validated.counter_evidence {
		refs.extend(&ce.fact_sources);
	}
	admit(tx, tenant, &refs, subject(scope), true).await?;
	let mut confirmations = BTreeMap::new();
	if !validated.counter_evidence.is_empty() {
		let ids: Vec<Uuid> = (validated.counter_evidence.iter())
			.map(|ce| ce.amendment_id)
			.collect();
		for a in Amendment::objects()
			.filter(Amendment::field_tenant().eq(tenant))
			.filter(Amendment::field_id().is_in(ids))
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?
		{
			if in_force(&a)
				&& let Some(doc) = documents(tx, tenant, vec![a.document_id]).await?.pop()
			{
				confirmations.insert(a.id, (doc.id, root(&doc)));
			}
		}
	}
	let paths: BTreeSet<String> = (validated.supersessions.iter())
		.flat_map(|s| [s.winner_topic.clone(), s.loser_topic.clone()])
		.chain(confirmations.values().map(|(_, path)| path.clone()))
		.collect();
	let seeds: BTreeSet<Uuid> = (validated.supersessions.iter())
		.flat_map(|s| [s.winner_fact_id, s.loser_fact_id])
		.collect();
	let joined = lock_joined(tx, tenant, scope, paths, &seeds).await?;

	let reader = Reader::new(tx, tenant, scope).await?;
	let mut topics = BTreeMap::<String, BTreeSet<Uuid>>::new();
	let mut decided = vec![];
	for s in &validated.supersessions {
		let pinned = (reader.pins.iter())
			.any(|pin| pin.fact_id == s.loser_fact_id && pin.cols() == reader.target);
		let refs = &s.winner_sources | &s.loser_sources;
		if pinned || !admit(tx, tenant, &refs, subject(scope), false).await? {
			continue;
		}
		if !make_room(tx, &reader, shadow, s.winner_fact_id, s.loser_fact_id).await? {
			continue;
		}
		let cols = reader.target.clone();
		let row = SupersessionRow {
			id: Uuid::new_v4(),
			tenant: tenant.into(),
			scope_kind: cols.scope_kind,
			node: cols.node,
			owner_kind: cols.owner_kind,
			owner_id: cols.owner_id,
			home_node: cols.home_node,
			thread_generation: cols.thread_generation,
			winner_fact_id: s.winner_fact_id,
			winner_document_id: s.winner_document_id,
			winner_topic: s.winner_topic.clone(),
			loser_fact_id: s.loser_fact_id,
			loser_document_id: s.loser_document_id,
			loser_topic: s.loser_topic.clone(),
			verdict_kind: s.kind.as_str().into(),
			reason_code: s.reason_code.as_str().into(),
			stage: i32::from(s.stage),
			confidence_millionths: s.confidence_millionths as i32,
			shadow,
			undone_at: None,
			undone_by: None,
			created_at: now,
		};
		SupersessionRow::objects()
			.insert_with_executor(&mut **tx, &row)
			.await
			.map_err(FrameworkError::from)?;
		for (role, refs) in [
			(ProvenanceRole::Winner, &s.winner_sources),
			(ProvenanceRole::Loser, &s.loser_sources),
		] {
			for r in refs {
				SupersessionSource::objects()
					.insert_with_executor(
						&mut **tx,
						&SupersessionSource {
							id: Uuid::new_v4(),
							tenant: tenant.into(),
							supersession: ForeignKeyField::new(),
							supersession_id: row.id,
							role: role.as_str().into(),
							source: ForeignKeyField::new(),
							source_id: r.source_id,
							source_revision: r.source_revision,
							grant_id: r.grant_id,
						},
					)
					.await
					.map_err(FrameworkError::from)?;
			}
		}
		counts.supersessions += 1;
		decided.push(pair_key(s.winner_fact_id, s.loser_fact_id));
		for (topic, episode) in [
			(&s.winner_topic, s.winner_document_id),
			(&s.loser_topic, s.loser_document_id),
		] {
			topics.entry(topic.clone()).or_default().insert(episode);
		}
	}

	for ce in &validated.counter_evidence {
		// Somebody may have cleared the confirmation during the model call.
		let Some((document_id, path)) = confirmations.get(&ce.amendment_id) else {
			continue;
		};
		if !admit(tx, tenant, &ce.fact_sources, subject(scope), false).await? {
			continue;
		}
		let existing = CounterEvidenceRow::objects()
			.filter(CounterEvidenceRow::field_tenant().eq(tenant))
			.filter(CounterEvidenceRow::field_amendment_id().eq(ce.amendment_id))
			.filter(CounterEvidenceRow::field_fact_id().eq(ce.fact_id))
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?
			.pop();
		if existing.as_ref().is_some_and(|row| shadow || !row.shadow) {
			continue;
		}
		let row = CounterEvidenceRow {
			id: existing.as_ref().map_or_else(Uuid::new_v4, |row| row.id),
			tenant: tenant.into(),
			amendment_id: ce.amendment_id,
			document_id: *document_id,
			fact_id: ce.fact_id,
			fact_document_id: ce.fact_document_id,
			reason_code: ce.reason_code.as_str().into(),
			stage: i32::from(ce.stage),
			confidence_millionths: ce.confidence_millionths as i32,
			shadow,
			acknowledged_at: None,
			acknowledged_by: None,
			created_at: now,
		};
		if existing.is_some() {
			CounterEvidenceRow::objects()
				.save_with_executor(&mut **tx, &row)
				.await
				.map_err(FrameworkError::from)?;
		} else {
			CounterEvidenceRow::objects()
				.insert_with_executor(&mut **tx, &row)
				.await
				.map_err(FrameworkError::from)?;
		}
		counts.counter_evidence += 1;
		decided.push(pair_key(ce.amendment_id, ce.fact_id));
		topics.entry(path.clone()).or_default();
	}

	let mut states = states(tx, tenant, &reader.target).await?;
	for key in decided {
		if let Some(state) = states.remove(&key) {
			StateRow::objects()
				.delete_with_executor(&mut **tx, state.id)
				.await
				.map_err(FrameworkError::from)?;
		}
	}
	for (state, pairs) in [
		("unresolved", &outcome.unresolved),
		("deferred", &outcome.deferred),
	] {
		for pair in pairs {
			let known = states.remove(&pair.pair_key);
			record_open(tx, tenant, &reader.target, state, pair, known, now).await?;
		}
	}
	counts.unresolved = outcome.unresolved.len();
	counts.deferred = outcome.deferred.len();
	if !shadow {
		let joined = if counts.supersessions > 0 {
			joined
		} else {
			BTreeSet::new()
		};
		rebuild(tx, tenant, scope, topics, joined).await?;
	}
	Ok(counts)
}

/// Whether a new verdict on this pair is needed. A verdict that enforcement does
/// not use, or that lost its basis, gives way to the new one.
async fn make_room(
	tx: &mut Tx,
	reader: &Reader<'_>,
	shadow: bool,
	first: Uuid,
	second: Uuid,
) -> Result<bool> {
	let rows = SupersessionRow::objects()
		.filter(SupersessionRow::field_tenant().eq(reader.tenant))
		.filter(SupersessionRow::field_winner_fact_id().is_in(vec![first, second]))
		.filter(SupersessionRow::field_loser_fact_id().is_in(vec![first, second]))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?;
	for row in rows {
		if row.undone_at.is_some() || row.cols() != reader.target {
			continue;
		}
		if (shadow || !row.shadow) && reader.basis(tx, &row).await?.admission != Admission::Refused
		{
			return Ok(false);
		}
		SupersessionRow::objects()
			.delete_with_executor(&mut **tx, row.id)
			.await
			.map_err(FrameworkError::from)?;
	}
	Ok(true)
}

/// The open pairs of one scope by their key.
async fn states(
	tx: &mut Tx,
	tenant: &str,
	target: &ScopeCols,
) -> Result<BTreeMap<String, StateRow>> {
	Ok(StateRow::objects()
		.filter(StateRow::field_tenant().eq(tenant))
		.filter(StateRow::field_scope_kind().eq(&target.scope_kind))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.into_iter()
		.filter(|row| row.cols() == *target)
		.map(|row| (row.pair_key.clone(), row))
		.collect())
}

async fn record_open(
	tx: &mut Tx,
	tenant: &str,
	target: &ScopeCols,
	state: &str,
	pair: &OpenPair,
	known: Option<StateRow>,
	now: DateTime<Utc>,
) -> Result<()> {
	let cols = target.clone();
	let row = StateRow {
		id: known.as_ref().map_or_else(Uuid::new_v4, |row| row.id),
		tenant: tenant.into(),
		scope_kind: cols.scope_kind,
		node: cols.node,
		owner_kind: cols.owner_kind,
		owner_id: cols.owner_id,
		home_node: cols.home_node,
		thread_generation: cols.thread_generation,
		pair_key: pair.pair_key.clone(),
		state: state.into(),
		reason_code: pair.reason_code.as_str().into(),
		max_stage: i32::from(pair.stage),
		evaluated_fingerprint: pair.fingerprint.clone(),
		first_topic: pair.first_topic.clone(),
		second_topic: pair.second_topic.clone(),
		first_document_id: pair.first_document_id,
		second_document_id: pair.second_document_id,
		updated_at: now,
	};
	if known.is_some() {
		StateRow::objects()
			.save_with_executor(&mut **tx, &row)
			.await
			.map_err(FrameworkError::from)?;
	} else {
		StateRow::objects()
			.insert_with_executor(&mut **tx, &row)
			.await
			.map_err(FrameworkError::from)?;
	}
	Ok(())
}

/// Load cached `unresolved` fingerprints for a scope.
async fn load_unresolved_cache(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
) -> Result<BTreeMap<String, String>> {
	Ok(states(tx, tenant, &scope_cols(scope))
		.await?
		.into_iter()
		.filter(|(_, row)| row.state == "unresolved")
		.map(|(key, row)| (key, row.evaluated_fingerprint))
		.collect())
}

async fn find_supersession(tx: &mut Tx, tenant: &str, id: Uuid) -> Result<SupersessionRow> {
	SupersessionRow::objects()
		.filter(SupersessionRow::field_tenant().eq(tenant))
		.filter(SupersessionRow::field_id().eq(id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
		.ok_or_else(|| Error::NotFound("memory fact supersession not found".into()))
}

/// Lock one row of this module. Everything else that the caller needs is held.
async fn hold_row(tx: &mut Tx, resource: LockResource, tenant: &str, id: Uuid) -> Result<()> {
	lock_order::late::query_optional(
		&mut **tx,
		resource,
		vec![LockKey::Uuid(id)],
		LockMode::NoKeyUpdate,
		Query::select()
			.column("id")
			.from(resource.name())
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_owned(),
	)
	.await?;
	Ok(())
}

/// Human-only Fact-level Undo: marks the supersession undone, pins the loser Fact
/// so future paraphrased rivals cannot re-supersede it, and queues the
/// deterministic rebuild of every topic that the verdict reached.
pub(crate) async fn undo_supersession(
	tx: &mut Tx,
	tenant: &str,
	supersession_id: Uuid,
	actor_subject: &str,
) -> Result<(SupersessionRow, UndoPinRow)> {
	let found = find_supersession(tx, tenant, supersession_id).await?;
	let scope = found.scope()?;
	let mut topics = BTreeMap::<String, BTreeSet<Uuid>>::new();
	for (topic, episode) in [
		(found.winner_topic, found.winner_document_id),
		(found.loser_topic, found.loser_document_id),
	] {
		topics.entry(topic).or_default().insert(episode);
	}
	let seeds = BTreeSet::from([found.winner_fact_id, found.loser_fact_id]);
	let joined = lock_joined(tx, tenant, &scope, topics.keys().cloned(), &seeds).await?;
	rebuild(tx, tenant, &scope, topics, joined).await?;
	hold_row(
		tx,
		LockResource::MemoryFactSupersessions,
		tenant,
		supersession_id,
	)
	.await?;
	let mut sup = find_supersession(tx, tenant, supersession_id).await?;
	let now = Utc::now();
	if sup.undone_at.is_none() {
		sup.undone_at = Some(now);
		sup.undone_by = Some(actor_subject.to_owned());
		SupersessionRow::objects()
			.save_with_executor(&mut **tx, &sup)
			.await
			.map_err(FrameworkError::from)?;
	}
	let cols = sup.cols();
	let known = active_pins(tx, tenant)
		.await?
		.into_iter()
		.find(|pin| pin.fact_id == sup.loser_fact_id && pin.cols() == cols);
	if let Some(pin) = known {
		return Ok((sup, pin));
	}
	let pin = UndoPinRow {
		id: Uuid::new_v4(),
		tenant: tenant.into(),
		scope_kind: cols.scope_kind,
		node: cols.node,
		owner_kind: cols.owner_kind,
		owner_id: cols.owner_id,
		home_node: cols.home_node,
		thread_generation: cols.thread_generation,
		fact_id: sup.loser_fact_id,
		document_id: sup.loser_document_id,
		topic: sup.loser_topic.clone(),
		pinned_by: actor_subject.to_owned(),
		pinned_at: now,
		cleared_at: None,
	};
	UndoPinRow::objects()
		.insert_with_executor(&mut **tx, &pin)
		.await
		.map_err(FrameworkError::from)?;
	Ok((sup, pin))
}

async fn find_undo_pin(tx: &mut Tx, tenant: &str, id: Uuid) -> Result<UndoPinRow> {
	UndoPinRow::objects()
		.filter(UndoPinRow::field_tenant().eq(tenant))
		.filter(UndoPinRow::field_id().eq(id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
		.ok_or_else(|| Error::NotFound("memory fact undo pin not found".into()))
}

/// End the protection of a fact. A verdict that the pin held back takes effect,
/// so the topics it reaches are rebuilt.
pub(crate) async fn clear_undo_pin(tx: &mut Tx, tenant: &str, pin_id: Uuid) -> Result<UndoPinRow> {
	let found = find_undo_pin(tx, tenant, pin_id).await?;
	let scope = found.scope()?;
	let seeds = BTreeSet::from([found.fact_id]);
	let joined = lock_joined(tx, tenant, &scope, [found.topic], &seeds).await?;
	rebuild(tx, tenant, &scope, BTreeMap::new(), joined).await?;
	hold_row(tx, LockResource::MemoryFactUndoPins, tenant, pin_id).await?;
	let mut pin = find_undo_pin(tx, tenant, pin_id).await?;
	if pin.cleared_at.is_none() {
		pin.cleared_at = Some(Utc::now());
		UndoPinRow::objects()
			.save_with_executor(&mut **tx, &pin)
			.await
			.map_err(FrameworkError::from)?;
		// Pairs that only the pin kept open are compared again.
		for state in states(tx, tenant, &pin.cols()).await?.into_values() {
			if state.reason_code == ReasonCode::PinnedByHuman.as_str()
				&& [state.first_document_id, state.second_document_id].contains(&pin.document_id)
			{
				StateRow::objects()
					.delete_with_executor(&mut **tx, state.id)
					.await
					.map_err(FrameworkError::from)?;
			}
		}
	}
	Ok(pin)
}

async fn find_counter_evidence(tx: &mut Tx, tenant: &str, id: Uuid) -> Result<CounterEvidenceRow> {
	CounterEvidenceRow::objects()
		.filter(CounterEvidenceRow::field_tenant().eq(tenant))
		.filter(CounterEvidenceRow::field_id().eq(id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
		.ok_or_else(|| Error::NotFound("verified counter-evidence not found".into()))
}

pub(crate) async fn acknowledge_counter_evidence(
	tx: &mut Tx,
	tenant: &str,
	id: Uuid,
	actor_subject: &str,
) -> Result<CounterEvidenceRow> {
	let found = find_counter_evidence(tx, tenant, id).await?;
	if let Some(doc) = documents(tx, tenant, vec![found.document_id]).await?.pop() {
		let scope = scope(&doc)?;
		let topics = BTreeMap::from([(root(&doc), BTreeSet::new())]);
		lock_topics(tx, tenant, &scope, topics.keys()).await?;
		rebuild(tx, tenant, &scope, topics, BTreeSet::new()).await?;
	}
	hold_row(tx, LockResource::MemoryVerifiedCounterEvidence, tenant, id).await?;
	let mut row = find_counter_evidence(tx, tenant, id).await?;
	if row.acknowledged_at.is_none() {
		row.acknowledged_at = Some(Utc::now());
		row.acknowledged_by = Some(actor_subject.to_owned());
		CounterEvidenceRow::objects()
			.save_with_executor(&mut **tx, &row)
			.await
			.map_err(FrameworkError::from)?;
	}
	Ok(row)
}

pub(super) fn parse_scope_cols(
	scope_kind: &str,
	node: Option<&str>,
	owner_kind: Option<&str>,
	owner_id: Option<&str>,
	home_node: Option<&str>,
	thread_generation: Option<i64>,
) -> Result<MemoryScope> {
	let invalid = || Error::Internal("stored memory document scope is invalid".into());
	let required = |s: Option<&str>| s.map(str::to_owned).ok_or_else(invalid);
	Ok(match scope_kind {
		"node" => MemoryScope::Node(NodeName::parse(&required(node)?)?),
		"personal" => MemoryScope::Personal(match owner_kind {
			Some("subject") => PersonalOwner::Subject(required(owner_id)?),
			Some("remote_participant") => PersonalOwner::RemoteParticipant {
				home_node: required(home_node)?,
				participant: required(owner_id)?,
			},
			Some("duty") => PersonalOwner::Duty {
				duty_id: required(owner_id)?.parse().map_err(|_| invalid())?,
				thread_generation: thread_generation.ok_or_else(invalid)?,
			},
			_ => return Err(invalid()),
		}),
		"tenant" => MemoryScope::Tenant,
		_ => return Err(invalid()),
	})
}

/// The newest episodes that every comparison starts from.
const NEWEST: u64 = 16;
/// Older episodes, chosen anew each time, so that every topic gets its turn.
const REVISITED: u64 = 16;
/// Episodes on the topics of those.
const RELATED: u64 = 96;
/// Facts of one comparison. The number of pairs grows with its square.
const MAX_FACTS: usize = 400;

impl Reader<'_> {
	/// Episodes with identified facts that this scope may learn from.
	fn episodes(&self) -> reinhardt::query::SelectStatement {
		let mut q =
			if let Some(live) = &self.nodes {
				// orm-query-exception: an OR across scope kinds and a JSONB condition.
				let mut q = Query::select();
				q.column("id")
					.from("memory_documents")
					.and_where(Expr::col("tenant").eq(self.tenant))
					.and_where(Expr::col("scope_kind").eq("tenant").or(
						Expr::col("scope_kind").eq("node").and(
							Expr::col("node").is_in(live.iter().map(|n| Expr::value(n.as_str()))),
						),
					));
				q
			} else {
				scoped_query(&Job {
					tenant: self.tenant.into(),
					scope: self.scope.clone(),
					path: String::new(),
				})
			};
		q.and_where(Expr::col("doc_kind").eq("episode"))
			.and_where(Expr::col("revoked").eq(false))
			.and_where(
				Expr::col("metadata")
					.binary(
						BinOper::PgOperator(PgBinOper::JsonGetByIndex),
						Expr::value("fact_ids"),
					)
					.is_not_null(),
			);
		q
	}

	async fn find(
		&self,
		tx: &mut Tx,
		q: &reinhardt::query::SelectStatement,
		found: &mut Vec<Uuid>,
	) -> Result<()> {
		for id in native::query_scalar::<Uuid>(&q.to_string(PostgresQueryBuilder))
			.scalar_all(&mut **tx)
			.await?
		{
			if !found.contains(&id) {
				found.push(id);
			}
		}
		Ok(())
	}

	/// Episodes to compare: the newest ones and some older ones, the rest of
	/// their topics, and episodes of other topics about the same subject. The
	/// first of them matter most.
	async fn select(&self, tx: &mut Tx) -> Result<Vec<Document>> {
		let mut found = vec![];
		let mut q = self.episodes();
		q.order_by("created_at", Order::Desc).limit(NEWEST);
		self.find(tx, &q, &mut found).await?;
		let mut q = self.episodes();
		q.and_where(Expr::col("id").gte(Expr::value(Uuid::new_v4())))
			.order_by("id", Order::Asc)
			.limit(REVISITED);
		self.find(tx, &q, &mut found).await?;
		let seeds = documents(tx, self.tenant, found.clone()).await?;
		if seeds.is_empty() {
			return Ok(seeds);
		}
		let topics: BTreeSet<String> = seeds.iter().map(root).collect();
		let mut q = self.episodes();
		q.and_where(metadata("topic").is_in(topics.iter().map(|path| Expr::value(path.as_str()))))
			.order_by("created_at", Order::Desc)
			.limit(RELATED);
		self.find(tx, &q, &mut found).await?;
		for seed in seeds.iter().rev().take(4) {
			let title = seed.title.trim();
			if title.is_empty() {
				continue;
			}
			let mut q = self.episodes();
			let pattern =
				crate::apps::knowledge::repositories::memory_lookup::escape_ilike_contains(title);
			q.and_where(Expr::cust_with_values(
				r"body ILIKE ? ESCAPE '\'",
				[Expr::value(pattern)],
			))
			.order_by("created_at", Order::Desc)
			.limit(8);
			self.find(tx, &q, &mut found).await?;
		}
		let mut docs = documents(tx, self.tenant, found.clone()).await?;
		docs.sort_by_key(|doc| found.iter().position(|id| *id == doc.id));
		Ok(docs)
	}

	/// Confirmations on these topics that are in force.
	async fn confirmations(
		&self,
		tx: &mut Tx,
		topics: &BTreeSet<String>,
	) -> Result<Vec<VerifiedAmendmentRef>> {
		if topics.is_empty() {
			return Ok(vec![]);
		}
		let paths = || topics.iter().map(|path| Expr::value(path.as_str()));
		let mut q = scoped_query(&Job {
			tenant: self.tenant.into(),
			scope: self.scope.clone(),
			path: String::new(),
		});
		q.and_where(Expr::col("doc_kind").eq("topic"))
			.and_where(Expr::col("revoked").eq(false))
			.and_where(
				metadata("topic")
					.is_in(paths())
					.or(Expr::col("virtual_path").is_in(paths())),
			);
		let mut ids = vec![];
		self.find(tx, &q, &mut ids).await?;
		let mut confirmed = vec![];
		for doc in documents(tx, self.tenant, ids).await? {
			for a in Amendment::objects()
				.filter(Amendment::field_tenant().eq(self.tenant))
				.filter(Amendment::field_document_id().eq(doc.id))
				.order_by(&["confirmed_at", "id"])
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?
			{
				let refs: Sources = a.inherited_provenance.0.iter().copied().collect();
				if !in_force(&a)
					|| fences::decide(tx, self.tenant, &refs, subject(self.scope), false).await?
						!= Admission::Granted
				{
					continue;
				}
				confirmed.push(VerifiedAmendmentRef {
					amendment_id: a.id,
					document_id: doc.id,
					topic: root(&doc),
					wording: a.exact_wording,
					applicability: a.applicability,
				});
			}
		}
		Ok(confirmed)
	}
}

/// The identified facts of one episode.
fn records(doc: &Document, refs: &Sources) -> Result<Vec<EpisodeFactRecord>> {
	let meta = &doc.metadata.0;
	let (Some(facts), Some(ids)) = (meta["facts"].as_array(), meta["fact_ids"].as_array()) else {
		return Ok(vec![]);
	};
	if facts.len() != ids.len() {
		return Ok(vec![]);
	}
	let scope = scope(doc)?;
	let mut records = vec![];
	for (fact, id) in facts.iter().zip(ids) {
		let (Ok(fact_id), Some(text)) = (
			serde_json::from_value::<Uuid>(id.clone()),
			fact["text"].as_str(),
		) else {
			continue;
		};
		records.push(EpisodeFactRecord {
			fact_id,
			document_id: doc.id,
			topic: root(doc),
			text: text.to_owned(),
			learning: serde_json::from_value(fact["learning"].clone()).unwrap_or(Learning::Fact),
			occurred: serde_json::from_value(fact["occurred"].clone()).unwrap_or(None),
			effective_at: effective_at(doc),
			source_kind: source_kind(doc).to_owned(),
			canonical_source_key: meta["canonical_source_key"].as_str().map(str::to_owned),
			origin_node: (doc.node.clone())
				.or_else(|| meta["origin_node"].as_str().map(str::to_owned)),
			scope: scope.clone(),
			case_id: serde_json::from_value(meta["origin_case_id"].clone()).unwrap_or(doc.id),
			run_id: serde_json::from_value(meta["origin_run_id"].clone()).unwrap_or(None),
			sources: refs.clone(),
		});
	}
	Ok(records)
}

/// Read what one comparison needs. Only text that this scope may use leaves here,
/// because the model sees all of it.
pub(crate) async fn gather_batch(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
	shadow: bool,
) -> Result<ReconciliationBatchInput> {
	let reader = Reader::new(tx, tenant, scope).await?;
	let mut facts = vec![];
	for doc in reader.select(tx).await? {
		let refs = sources(tx, &doc).await?;
		if reader.admits(tx, &doc, &refs).await? != Admission::Granted {
			continue;
		}
		facts.extend(records(&doc, &refs)?);
		if facts.len() >= MAX_FACTS {
			facts.truncate(MAX_FACTS);
			break;
		}
	}
	let topics = facts.iter().map(|fact| fact.topic.clone()).collect();
	Ok(ReconciliationBatchInput {
		scope: scope.clone(),
		facts,
		amendments: reader.confirmations(tx, &topics).await?,
		pinned_fact_ids: load_pinned_fact_ids(tx, tenant, scope).await?,
		cached_unresolved: load_unresolved_cache(tx, tenant, scope).await?,
		resolved_pairs: load_resolved_pairs(tx, tenant, scope, shadow).await?,
		threshold_millionths: DEFAULT_CONFIDENCE_THRESHOLD_MILLIONTHS,
		max_pairs: DEFAULT_MAX_RECONCILIATION_PAIRS,
	})
}
