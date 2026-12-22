//! Persistence, dynamic `fences::admit` validity, revocation resurrection,
//! Erasure purges, and Fact-level Undo for Dreaming Memory Reconciliation (ADR 0252).
use super::*;
use crate::apps::knowledge::models::memory_documents::{
	MemoryFactSupersession as SupersessionRow, MemoryFactSupersessionSource as SupersessionSource,
	MemoryFactUndoPin as UndoPinRow, MemoryReconciliationState as StateRow,
	MemoryVerifiedCounterEvidence as CounterEvidenceRow,
};
use aidash_application::memory::reconciliation::ReconciliationOutcome;
use aidash_domain::memory::{
	reconciliation::{ProvenanceRole, ReasonCode, VerdictKind},
	synthesis::{ActiveCounterEvidence, ActiveSupersession},
};
use reinhardt::query::{BinOper, types::PgBinOper};

pub(super) struct ScopeCols {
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

pub(crate) fn row_matches_scope(
	scope_kind: &str,
	node: Option<&str>,
	owner_kind: Option<&str>,
	owner_id: Option<&str>,
	home_node: Option<&str>,
	thread_generation: Option<i64>,
	target: &MemoryScope,
) -> bool {
	let cols = scope_cols(target);
	scope_kind == cols.scope_kind
		&& node == cols.node.as_deref()
		&& owner_kind == cols.owner_kind.as_deref()
		&& owner_id == cols.owner_id.as_deref()
		&& home_node == cols.home_node.as_deref()
		&& thread_generation == cols.thread_generation
}

#[derive(Default)]
pub(super) struct ActiveReconciliation {
	pub supersessions: Vec<ActiveSupersession>,
	pub counter_evidence: Vec<ActiveCounterEvidence>,
	pub read_refs: Sources,
	pub generation_digest: String,
}

pub(crate) async fn load_pinned_fact_ids_pub(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
) -> Result<(BTreeSet<Uuid>, Vec<Uuid>)> {
	load_pinned_fact_ids(tx, tenant, scope).await
}

pub(super) async fn load_pinned_fact_ids(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
) -> Result<(BTreeSet<Uuid>, Vec<Uuid>)> {
	let pins = UndoPinRow::objects()
		.filter(UndoPinRow::field_tenant().eq(tenant))
		.order_by(&["pinned_at", "id"])
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?;
	let mut fact_ids = BTreeSet::new();
	let mut pin_ids = Vec::new();
	for pin in pins {
		if pin.cleared_at.is_some() {
			continue;
		}
		if row_matches_scope(
			&pin.scope_kind,
			pin.node.as_deref(),
			pin.owner_kind.as_deref(),
			pin.owner_id.as_deref(),
			pin.home_node.as_deref(),
			pin.thread_generation,
			scope,
		) {
			fact_ids.insert(pin.fact_id);
			pin_ids.push(pin.id);
		}
	}
	Ok((fact_ids, pin_ids))
}

/// Derive active enforced Fact Supersessions and Verified counter-evidence
/// dynamically from `fences::admit` and active Fact-level Undo pins.
pub(super) async fn load_active(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
	topic_doc_ids: &BTreeSet<Uuid>,
	include_node_for_tenant: bool,
) -> Result<ActiveReconciliation> {
	let (pinned_facts, pin_ids) = load_pinned_fact_ids(tx, tenant, scope).await?;
	let rows = SupersessionRow::objects()
		.filter(SupersessionRow::field_tenant().eq(tenant))
		.order_by(&["created_at", "id"])
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?;

	let mut active = ActiveReconciliation::default();
	let mut active_sup_ids = Vec::new();

	for row in rows {
		if row.shadow || row.undone_at.is_some() {
			continue;
		}
		let same_scope = row_matches_scope(
			&row.scope_kind,
			row.node.as_deref(),
			row.owner_kind.as_deref(),
			row.owner_id.as_deref(),
			row.home_node.as_deref(),
			row.thread_generation,
			scope,
		);
		let inherited_from_node = include_node_for_tenant && row.scope_kind == "node";
		if !same_scope && !inherited_from_node {
			continue;
		}
		if pinned_facts.contains(&row.loser_fact_id) {
			continue;
		}
		let src_rows = SupersessionSource::objects()
			.filter(SupersessionSource::field_tenant().eq(tenant))
			.filter(SupersessionSource::field_supersession_id().eq(row.id))
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?;
		let mut verify_refs = Sources::new();
		let mut support_sources = Sources::new();
		for sr in src_rows {
			let pref = ProvenanceRef {
				source_id: sr.source_id,
				source_revision: sr.source_revision,
				grant_id: sr.grant_id,
			};
			match ProvenanceRole::parse(&sr.role)? {
				ProvenanceRole::Winner => {
					verify_refs.insert(pref);
				}
				ProvenanceRole::Support => {
					verify_refs.insert(pref);
					support_sources.insert(pref);
				}
				ProvenanceRole::Loser => {}
			}
		}
		if verify_refs.is_empty() {
			continue;
		}
		if !admit(tx, tenant, &verify_refs, subject(scope), false).await? {
			continue;
		}
		if inherited_from_node
			&& !candidates::refs_tenant_shareable(tx, tenant, &verify_refs).await?
		{
			continue;
		}
		let kind = VerdictKind::parse(&row.verdict_kind)?;
		active.read_refs.extend(verify_refs);
		active_sup_ids.push(row.id);
		active.supersessions.push(ActiveSupersession {
			winner_fact_id: row.winner_fact_id,
			loser_fact_id: row.loser_fact_id,
			kind,
			support_sources,
		});
	}

	let mut active_ce_ids = Vec::new();
	if !topic_doc_ids.is_empty() {
		let ce_rows = CounterEvidenceRow::objects()
			.filter(CounterEvidenceRow::field_tenant().eq(tenant))
			.order_by(&["created_at", "id"])
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?;
		for ce in ce_rows {
			if ce.acknowledged_at.is_some() || !topic_doc_ids.contains(&ce.document_id) {
				continue;
			}
			let Some(fact_doc) = documents(tx, tenant, vec![ce.fact_document_id])
				.await?
				.pop()
			else {
				continue;
			};
			if fact_doc.revoked {
				continue;
			}
			let refs = sources(tx, &fact_doc).await?;
			if refs.is_empty() || !admit(tx, tenant, &refs, subject(scope), false).await? {
				continue;
			}
			let reason_code = ReasonCode::parse(&ce.reason_code)?;
			active.read_refs.extend(&refs);
			active_ce_ids.push(ce.id);
			active.counter_evidence.push(ActiveCounterEvidence {
				amendment_id: ce.amendment_id,
				fact_id: ce.fact_id,
				reason_code,
				stage: ce.stage as u8,
				confidence_millionths: ce.confidence_millionths as u32,
				sources: refs,
			});
		}
	}

	active.generation_digest = aidash_domain::semantic::indexing::content_digest(
		&json!({
			"supersessions": active_sup_ids,
			"pins": pin_ids,
			"counter_evidence": active_ce_ids,
		})
		.to_string(),
	);
	Ok(active)
}

/// Clear `metadata.processed` on an Episode document so `dirty_query()` picks it up
/// and deterministically rebuilds or recreates its Topic without ever setting
/// `rebuild=true` on a live Topic.
pub(crate) async fn clear_episode_processed(
	tx: &mut Tx,
	tenant: &str,
	document_id: Uuid,
) -> Result<()> {
	let Some(mut doc) = documents(tx, tenant, vec![document_id]).await?.pop() else {
		return Ok(());
	};
	if doc.revoked || doc.doc_kind != "episode" {
		return Ok(());
	}
	if let Some(obj) = doc.metadata.0.as_object_mut()
		&& obj.remove("processed").is_some()
	{
		publish::save_locked(tx, &doc).await?;
	}
	Ok(())
}

/// Called inside `fences::withdraw` in the same revocation transaction.
/// Resurrects superseded loser Episodes when a winner or supporting provenance
/// is revoked, and purges all reconciliation metadata on `Erasure`.
pub(super) async fn on_withdraw(
	tx: &mut Tx,
	tenant: &str,
	source_id: Uuid,
	action: &Kind,
	subject_filter: Option<&str>,
	erased_doc_ids: &BTreeSet<Uuid>,
) -> Result<()> {
	let src_rows = SupersessionSource::objects()
		.filter(SupersessionSource::field_tenant().eq(tenant))
		.filter(SupersessionSource::field_source_id().eq(source_id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?;

	let mut resurrect_sup_ids = BTreeSet::new();
	let mut erase_sup_ids = BTreeSet::new();
	for sr in src_rows {
		let pref = ProvenanceRef {
			source_id: sr.source_id,
			source_revision: sr.source_revision,
			grant_id: sr.grant_id,
		};
		if !fences::denies_ref(action, &pref, subject_filter) {
			continue;
		}
		erase_sup_ids.insert(sr.supersession_id);
		if matches!(sr.role.as_str(), "winner" | "support") {
			resurrect_sup_ids.insert(sr.supersession_id);
		}
	}

	let erase = matches!(action, Kind::Erasure);
	let mut affected_topics = BTreeSet::new();
	let lookup_ids: Vec<Uuid> = if erase {
		erase_sup_ids.iter().copied().collect()
	} else {
		resurrect_sup_ids.iter().copied().collect()
	};
	if !lookup_ids.is_empty() {
		let sups = SupersessionRow::objects()
			.filter(SupersessionRow::field_tenant().eq(tenant))
			.filter(SupersessionRow::field_id().is_in(lookup_ids))
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?;
		for sup in sups {
			if let Some(sub) = subject_filter
				&& sup.scope_kind == "personal"
				&& sup.owner_kind.as_deref() == Some("subject")
				&& sup.owner_id.as_deref() != Some(sub)
			{
				continue;
			}
			affected_topics.insert(sup.loser_topic.clone());
			affected_topics.insert(sup.winner_topic.clone());
			if resurrect_sup_ids.contains(&sup.id)
				&& !erased_doc_ids.contains(&sup.loser_document_id)
			{
				clear_episode_processed(tx, tenant, sup.loser_document_id).await?;
			}
		}
	}

	if erase {
		if !erase_sup_ids.is_empty() {
			native::query(
				&Query::delete()
					.from_table("memory_fact_supersessions")
					.and_where(Expr::col("tenant").eq(tenant))
					.and_where(
						Expr::col("id").is_in(erase_sup_ids.iter().copied().map(Expr::value)),
					)
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
		}
		if !erased_doc_ids.is_empty() {
			let doc_vals: Vec<_> = erased_doc_ids.iter().copied().map(Expr::value).collect();
			native::query(
				&Query::delete()
					.from_table("memory_fact_undo_pins")
					.and_where(Expr::col("tenant").eq(tenant))
					.and_where(Expr::col("document_id").is_in(doc_vals.clone()))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
			native::query(
				&Query::delete()
					.from_table("memory_verified_counter_evidence")
					.and_where(Expr::col("tenant").eq(tenant))
					.and_where(
						Expr::col("document_id")
							.is_in(doc_vals.clone())
							.or(Expr::col("fact_document_id").is_in(doc_vals)),
					)
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
		}
		if !affected_topics.is_empty() {
			let topic_vals: Vec<_> = affected_topics.iter().cloned().map(Expr::value).collect();
			native::query(
				&Query::delete()
					.from_table("memory_reconciliation_states")
					.and_where(Expr::col("tenant").eq(tenant))
					.and_where(
						Expr::col("first_topic")
							.is_in(topic_vals.clone())
							.or(Expr::col("second_topic").is_in(topic_vals)),
					)
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
		}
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

/// Fenced write transaction for a completed reconciliation batch (ADR 0224, ADR 0252).
pub(crate) async fn persist_outcome(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
	shadow: bool,
	outcome: &ReconciliationOutcome,
) -> Result<PersistedCounts> {
	let cols = scope_cols(scope);
	let (pinned_facts, _) = load_pinned_fact_ids(tx, tenant, scope).await?;
	let mut counts = PersistedCounts::default();
	let now = Utc::now();
	let mut episodes_to_dirty = BTreeSet::new();

	// Lock affected topic paths in deterministic order before persisting.
	let mut lock_topics = BTreeSet::new();
	for s in &outcome.validated.supersessions {
		lock_topics.insert(s.winner_topic.clone());
		lock_topics.insert(s.loser_topic.clone());
	}
	for topic in lock_topics {
		publish::lock(
			tx,
			&Job {
				tenant: tenant.into(),
				scope: scope.clone(),
				path: topic.clone(),
			},
			&topic,
		)
		.await?;
	}

	for s in &outcome.validated.supersessions {
		if pinned_facts.contains(&s.loser_fact_id) {
			continue;
		}
		let mut verify_refs = s.winner_sources.clone();
		verify_refs.extend(s.loser_sources.iter().copied());
		if !admit(tx, tenant, &verify_refs, subject(scope), true).await? {
			continue;
		}
		// Skip duplicate identical active supersession edge.
		let existing = SupersessionRow::objects()
			.filter(SupersessionRow::field_tenant().eq(tenant))
			.filter(SupersessionRow::field_winner_fact_id().eq(s.winner_fact_id))
			.filter(SupersessionRow::field_loser_fact_id().eq(s.loser_fact_id))
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?;
		if existing.iter().any(|row| {
			row.undone_at.is_none()
				&& row_matches_scope(
					&row.scope_kind,
					row.node.as_deref(),
					row.owner_kind.as_deref(),
					row.owner_id.as_deref(),
					row.home_node.as_deref(),
					row.thread_generation,
					scope,
				)
		}) {
			continue;
		}
		let sup_id = Uuid::new_v4();
		let row = SupersessionRow {
			id: sup_id,
			tenant: tenant.into(),
			scope_kind: cols.scope_kind.clone(),
			node: cols.node.clone(),
			owner_kind: cols.owner_kind.clone(),
			owner_id: cols.owner_id.clone(),
			home_node: cols.home_node.clone(),
			thread_generation: cols.thread_generation,
			winner_fact_id: s.winner_fact_id,
			winner_document_id: s.winner_document_id,
			winner_topic: s.winner_topic.clone(),
			loser_fact_id: s.loser_fact_id,
			loser_document_id: s.loser_document_id,
			loser_topic: s.loser_topic.clone(),
			verdict_kind: s.kind.as_str().into(),
			reason_code: s.reason_code.as_str().into(),
			stage: i16::from(s.stage),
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
							supersession_id: sup_id,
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
		if !shadow {
			episodes_to_dirty.insert(s.loser_document_id);
			episodes_to_dirty.insert(s.winner_document_id);
		}
	}

	for ce in &outcome.validated.counter_evidence {
		if !admit(tx, tenant, &ce.fact_sources, subject(scope), true).await? {
			continue;
		}
		let existing = CounterEvidenceRow::objects()
			.filter(CounterEvidenceRow::field_tenant().eq(tenant))
			.filter(CounterEvidenceRow::field_amendment_id().eq(ce.amendment_id))
			.filter(CounterEvidenceRow::field_fact_id().eq(ce.fact_id))
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?;
		if !existing.is_empty() {
			continue;
		}
		CounterEvidenceRow::objects()
			.insert_with_executor(
				&mut **tx,
				&CounterEvidenceRow {
					id: Uuid::new_v4(),
					tenant: tenant.into(),
					amendment_id: ce.amendment_id,
					document_id: ce.document_id,
					fact_id: ce.fact_id,
					fact_document_id: ce.fact_document_id,
					reason_code: ce.reason_code.as_str().into(),
					stage: i16::from(ce.stage),
					confidence_millionths: ce.confidence_millionths as i32,
					acknowledged_at: None,
					acknowledged_by: None,
					created_at: now,
				},
			)
			.await
			.map_err(FrameworkError::from)?;
		counts.counter_evidence += 1;
		if !shadow {
			episodes_to_dirty.insert(ce.fact_document_id);
		}
	}

	for u in &outcome.validated.unresolved {
		let fp = outcome
			.unresolved_fingerprints
			.get(&u.pair_key)
			.cloned()
			.unwrap_or_default();
		upsert_state(
			tx,
			tenant,
			&cols,
			&u.pair_key,
			"unresolved",
			u.reason_code.as_str(),
			i16::from(u.stage),
			&fp,
			&u.first_topic,
			&u.second_topic,
			now,
		)
		.await?;
		counts.unresolved += 1;
	}

	for d in &outcome.deferred_pairs {
		upsert_state(
			tx,
			tenant,
			&cols,
			&d.pair_key,
			"deferred",
			ReasonCode::NewerSourceRevision.as_str(),
			2,
			&d.canonical_source_key,
			&d.first_topic,
			&d.second_topic,
			now,
		)
		.await?;
		counts.deferred += 1;
	}

	for doc_id in episodes_to_dirty {
		clear_episode_processed(tx, tenant, doc_id).await?;
	}
	Ok(counts)
}

#[allow(clippy::too_many_arguments)]
async fn upsert_state(
	tx: &mut Tx,
	tenant: &str,
	cols: &ScopeCols,
	pair_key: &str,
	state: &str,
	reason_code: &str,
	max_stage: i16,
	fingerprint: &str,
	first_topic: &str,
	second_topic: &str,
	now: chrono::DateTime<Utc>,
) -> Result<()> {
	let existing = StateRow::objects()
		.filter(StateRow::field_tenant().eq(tenant))
		.filter(StateRow::field_scope_kind().eq(&cols.scope_kind))
		.filter(StateRow::field_pair_key().eq(pair_key))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?;
	for mut row in existing {
		if row.node == cols.node
			&& row.owner_kind == cols.owner_kind
			&& row.owner_id == cols.owner_id
			&& row.home_node == cols.home_node
			&& row.thread_generation == cols.thread_generation
		{
			row.state = state.into();
			row.reason_code = reason_code.into();
			row.max_stage = max_stage;
			row.evaluated_fingerprint = fingerprint.into();
			row.first_topic = first_topic.into();
			row.second_topic = second_topic.into();
			row.updated_at = now;
			StateRow::objects()
				.save_with_executor(&mut **tx, &row)
				.await
				.map_err(FrameworkError::from)?;
			return Ok(());
		}
	}
	StateRow::objects()
		.insert_with_executor(
			&mut **tx,
			&StateRow {
				id: Uuid::new_v4(),
				tenant: tenant.into(),
				scope_kind: cols.scope_kind.clone(),
				node: cols.node.clone(),
				owner_kind: cols.owner_kind.clone(),
				owner_id: cols.owner_id.clone(),
				home_node: cols.home_node.clone(),
				thread_generation: cols.thread_generation,
				pair_key: pair_key.into(),
				state: state.into(),
				reason_code: reason_code.into(),
				max_stage,
				evaluated_fingerprint: fingerprint.into(),
				first_topic: first_topic.into(),
				second_topic: second_topic.into(),
				updated_at: now,
			},
		)
		.await
		.map_err(FrameworkError::from)?;
	Ok(())
}

/// Load cached `unresolved` fingerprints for a scope.
pub(crate) async fn load_unresolved_cache(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
) -> Result<BTreeMap<String, String>> {
	let rows = StateRow::objects()
		.filter(StateRow::field_tenant().eq(tenant))
		.filter(StateRow::field_state().eq("unresolved"))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?;
	let mut map = BTreeMap::new();
	for row in rows {
		if row_matches_scope(
			&row.scope_kind,
			row.node.as_deref(),
			row.owner_kind.as_deref(),
			row.owner_id.as_deref(),
			row.home_node.as_deref(),
			row.thread_generation,
			scope,
		) {
			map.insert(row.pair_key, row.evaluated_fingerprint);
		}
	}
	Ok(map)
}

/// Human-only Fact-level Undo: marks the supersession undone, pins the loser Fact
/// so future paraphrased rivals cannot re-supersede it, and queues deterministic
/// Topic rebuild by clearing the loser Episode's `processed` watermark.
pub(crate) async fn undo_supersession(
	tx: &mut Tx,
	tenant: &str,
	supersession_id: Uuid,
	actor_subject: &str,
) -> Result<(SupersessionRow, UndoPinRow)> {
	let mut sup = SupersessionRow::objects()
		.filter(SupersessionRow::field_tenant().eq(tenant))
		.filter(SupersessionRow::field_id().eq(supersession_id))
		.select_for_update()
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
		.ok_or_else(|| Error::NotFound("memory fact supersession not found".into()))?;
	let now = Utc::now();
	if sup.undone_at.is_none() {
		sup.undone_at = Some(now);
		sup.undone_by = Some(actor_subject.to_owned());
		SupersessionRow::objects()
			.save_with_executor(&mut **tx, &sup)
			.await
			.map_err(FrameworkError::from)?;
	}
	// Ensure an active Fact-level Undo pin exists for `loser_fact_id`.
	let existing_pins = UndoPinRow::objects()
		.filter(UndoPinRow::field_tenant().eq(tenant))
		.filter(UndoPinRow::field_fact_id().eq(sup.loser_fact_id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?;
	let pin = if let Some(existing) = existing_pins.into_iter().find(|p| {
		p.cleared_at.is_none()
			&& p.scope_kind == sup.scope_kind
			&& p.node == sup.node
			&& p.owner_kind == sup.owner_kind
			&& p.owner_id == sup.owner_id
			&& p.home_node == sup.home_node
			&& p.thread_generation == sup.thread_generation
	}) {
		existing
	} else {
		let pin = UndoPinRow {
			id: Uuid::new_v4(),
			tenant: tenant.into(),
			scope_kind: sup.scope_kind.clone(),
			node: sup.node.clone(),
			owner_kind: sup.owner_kind.clone(),
			owner_id: sup.owner_id.clone(),
			home_node: sup.home_node.clone(),
			thread_generation: sup.thread_generation,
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
		pin
	};
	clear_episode_processed(tx, tenant, sup.loser_document_id).await?;
	if sup.winner_document_id != sup.loser_document_id {
		clear_episode_processed(tx, tenant, sup.winner_document_id).await?;
	}
	Ok((sup, pin))
}

pub(crate) async fn clear_undo_pin(tx: &mut Tx, tenant: &str, pin_id: Uuid) -> Result<UndoPinRow> {
	let mut pin = UndoPinRow::objects()
		.filter(UndoPinRow::field_tenant().eq(tenant))
		.filter(UndoPinRow::field_id().eq(pin_id))
		.select_for_update()
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
		.ok_or_else(|| Error::NotFound("memory fact undo pin not found".into()))?;
	if pin.cleared_at.is_none() {
		pin.cleared_at = Some(Utc::now());
		UndoPinRow::objects()
			.save_with_executor(&mut **tx, &pin)
			.await
			.map_err(FrameworkError::from)?;
	}
	Ok(pin)
}

pub(crate) async fn acknowledge_counter_evidence(
	tx: &mut Tx,
	tenant: &str,
	id: Uuid,
	actor_subject: &str,
) -> Result<CounterEvidenceRow> {
	let mut row = CounterEvidenceRow::objects()
		.filter(CounterEvidenceRow::field_tenant().eq(tenant))
		.filter(CounterEvidenceRow::field_id().eq(id))
		.select_for_update()
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
		.ok_or_else(|| Error::NotFound("verified counter-evidence not found".into()))?;
	if row.acknowledged_at.is_none() {
		row.acknowledged_at = Some(Utc::now());
		row.acknowledged_by = Some(actor_subject.to_owned());
		CounterEvidenceRow::objects()
			.save_with_executor(&mut **tx, &row)
			.await
			.map_err(FrameworkError::from)?;
		clear_episode_processed(tx, tenant, row.fact_document_id).await?;
	}
	Ok(row)
}

/// Helper for checking whether a document's scope is Personal(Subject(s)) etc.
pub(crate) fn parse_scope_cols(
	scope_kind: &str,
	node: Option<&str>,
	owner_kind: Option<&str>,
	owner_id: Option<&str>,
	home_node: Option<&str>,
	thread_generation: Option<i64>,
) -> Result<MemoryScope> {
	let required = |s: Option<&str>| s.map(str::to_owned).ok_or(Error::Forbidden);
	Ok(match scope_kind {
		"node" => MemoryScope::Node(NodeName::parse(&required(node)?)?),
		"personal" => MemoryScope::Personal(match owner_kind {
			Some("subject") => PersonalOwner::Subject(required(owner_id)?),
			Some("remote_participant") => PersonalOwner::RemoteParticipant {
				home_node: required(home_node)?,
				participant: required(owner_id)?,
			},
			Some("duty") => PersonalOwner::Duty {
				duty_id: required(owner_id)?.parse().map_err(|_| Error::Forbidden)?,
				thread_generation: thread_generation.ok_or(Error::Forbidden)?,
			},
			_ => return Err(Error::Forbidden),
		}),
		"tenant" => MemoryScope::Tenant,
		_ => return Err(Error::Forbidden),
	})
}

/// Remove any `unresolved` or `deferred` cache rows for a topic when fresh input arrives.
pub(crate) async fn invalidate_states_for_topic(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
	topic: &str,
) -> Result<()> {
	let cols = scope_cols(scope);
	let mut q = Query::delete();
	q.from_table("memory_reconciliation_states")
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("scope_kind").eq(cols.scope_kind.as_str()))
		.and_where(
			Expr::col("first_topic")
				.eq(topic)
				.or(Expr::col("second_topic").eq(topic)),
		);
	if let Some(node) = &cols.node {
		q.and_where(Expr::col("node").eq(node.as_str()));
	}
	if let Some(ok) = &cols.owner_kind {
		q.and_where(Expr::col("owner_kind").eq(ok.as_str()));
	}
	if let Some(oid) = &cols.owner_id {
		q.and_where(Expr::col("owner_id").eq(oid.as_str()));
	}
	native::query(&q.to_string(PostgresQueryBuilder))
		.execute(&mut **tx)
		.await?;
	Ok(())
}

/// Helper used by cross-domain reconciliation to find related Episode documents in
/// the same Memory Scope via PGroonga full-text search without touching legacy RAG.
pub(crate) async fn find_cross_domain_episode_ids(
	tx: &mut Tx,
	tenant: &str,
	scope: &MemoryScope,
	query_text: &str,
	limit: u64,
) -> Result<Vec<Uuid>> {
	let trimmed = query_text.trim();
	if trimmed.is_empty() || limit == 0 {
		return Ok(Vec::new());
	}
	let mut q = scoped_query(&Job {
		tenant: tenant.into(),
		scope: scope.clone(),
		path: String::new(),
	});
	q.and_where(Expr::col("doc_kind").eq("episode"))
		.and_where(Expr::col("revoked").eq(false))
		.and_where(Expr::cust_with_values("body &@ ?", [Expr::value(trimmed)]))
		.and_where(
			Expr::col("metadata")
				.binary(
					BinOper::PgOperator(PgBinOper::JsonGetByIndex),
					Expr::value("fact_ids"),
				)
				.is_not_null(),
		)
		.order_by("updated_at", Order::Desc)
		.limit(limit);
	native::query_scalar::<Uuid>(&q.to_string(PostgresQueryBuilder))
		.scalar_all(&mut **tx)
		.await
}
