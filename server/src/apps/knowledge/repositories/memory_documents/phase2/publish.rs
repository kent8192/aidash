use super::*;
use reinhardt::query::{IntoIden, SimpleExpr};

pub(super) async fn lock(tx: &mut Tx, job: &Job, path: &str) -> Result<()> {
	let identity = serde_json::to_string(&(&job.tenant, &job.scope, path))?;
	let resource = if path.is_empty() {
		LockResource::AdvisoryMemoryIndex
	} else {
		LockResource::AdvisoryMemoryTopic
	};
	lock_order::queries::advisory_xact_late(
		&mut **tx,
		resource,
		LockKey::Text(identity.clone()),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![Expr::value(identity).into(), Expr::value(1976_i64).into()],
		)],
	)
	.await
}

async fn matches_revision(tx: &mut Tx, d: &Document, expected_revision: i64) -> Result<bool> {
	// No key column changes. Readers hold a key share lock on the row, and must
	// not turn two writers that both read it into a deadlock.
	matches_revision_lock(tx, d, expected_revision, LockMode::NoKeyUpdate).await
}
async fn matches_revision_lock(
	tx: &mut Tx,
	d: &Document,
	expected_revision: i64,
	mode: LockMode,
) -> Result<bool> {
	Ok(lock_order::late::query_optional(
		&mut **tx,
		LockResource::MemoryDocuments,
		vec![LockKey::Uuid(d.id)],
		mode,
		Query::select()
			.column("id")
			.from("memory_documents")
			.and_where(Expr::col("tenant").eq(d.tenant.as_str()))
			.and_where(Expr::col("id").eq(Expr::value(d.id)))
			.and_where(Expr::col("revision").eq(expected_revision))
			.to_owned(),
	)
	.await?
	.is_some())
}
pub(super) async fn save_locked(tx: &mut Tx, d: &Document) -> Result<()> {
	if !matches_revision(tx, d, d.revision).await? {
		return Err(Error::Conflict("memory revision changed".into()));
	}
	Document::objects()
		.save_with_executor(&mut **tx, d)
		.await
		.map_err(FrameworkError::from)?;
	Ok(())
}

pub(crate) async fn record(
	tx: &mut Tx,
	doc: &Document,
	key: Option<&str>,
	refs: &Sources,
) -> Result<()> {
	for r in refs {
		Link::objects()
			.insert_with_executor(
				&mut **tx,
				&Link {
					id: Uuid::new_v4(),
					tenant: doc.tenant.clone(),
					document: ForeignKeyField::new(),
					document_id: doc.id,
					document_revision: doc.revision,
					index_entry_key: key.map(str::to_owned),
					source: ForeignKeyField::new(),
					source_id: r.source_id,
					source_revision: r.source_revision,
					grant_id: r.grant_id,
				},
			)
			.await
			.map_err(FrameworkError::from)?;
	}
	Ok(())
}

async fn write(tx: &mut Tx, d: &mut Document) -> Result<()> {
	d.metadata.0["processed"] = json!(d.revision);
	d.updated_at = Utc::now();
	if d.revision == 1 {
		Document::objects()
			.insert_with_executor(&mut **tx, d)
			.await
			.map_err(FrameworkError::from)?;
	} else {
		if !matches_revision(tx, d, d.revision - 1).await? {
			return Err(Error::Conflict("memory revision changed".into()));
		}
		Document::objects()
			.save_with_executor(&mut **tx, d)
			.await
			.map_err(FrameworkError::from)?;
	}
	let v = version(
		d,
		Audit {
			editor_kind: "dreaming",
			reason: "Phase 2 synthesis",
			idempotency_key: &format!("phase2:{}", d.revision),
		},
	);
	Version::objects()
		.insert_with_executor(&mut **tx, &v)
		.await
		.map_err(FrameworkError::from)?;
	if d.revision > 32 {
		native::query(
			&Query::delete()
				.from_table("memory_document_versions")
				.and_where(Expr::col("tenant").eq(d.tenant.as_str()))
				.and_where(Expr::col("document_id").eq(Expr::value(d.id)))
				.and_where(Expr::col("revision").lte(d.revision - 32))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
	}
	Ok(())
}
fn next(
	job: &Job,
	current: &mut BTreeMap<String, Document>,
	path: &str,
	kind: DocumentKind,
	title: &str,
	body: String,
) -> Result<Document> {
	if let Some(mut existing) = current.remove(path) {
		existing.revision += 1;
		existing.title = title.into();
		existing.body = body;
		return Ok(existing);
	}
	Ok(Address {
		tenant: &job.tenant,
		scope: &job.scope,
		path: &DocumentPath::parse(path)?,
	}
	.row(kind, title, &body))
}

pub(super) async fn commit(
	outside: &mut aidash_application::OutsideTx,
	tx: &mut Tx,
	job: &Job,
	input: Input,
	pages: Vec<synthesis::Page>,
) -> Result<(Attempt, candidates::DraftStatus)> {
	if !admit(tx, &job.tenant, &input.read, subject(&job.scope), true).await? {
		return Ok((Attempt::Withdrawn, candidates::DraftStatus::Skipped));
	}
	let mut draft_status = candidates::DraftStatus::Skipped;
	if !job.path.is_empty() {
		lock(tx, job, &job.path).await?;
		// The index follows the rows of the topic below, and every writer takes
		// its lock before any row.
		lock(tx, job, "").await?;
		// Several rows are locked in the order of their IDs.
		let mut rows: Vec<_> = input
			.external_docs
			.iter()
			.map(|d| (d, LockMode::Share))
			.chain(input.docs.iter().map(|d| (d, LockMode::NoKeyUpdate)))
			.collect();
		rows.sort_unstable_by_key(|(d, _)| d.id);
		for (d, mode) in rows {
			if !matches_revision_lock(tx, d, d.revision, mode).await? {
				return Ok((Attempt::Changed, candidates::DraftStatus::Skipped));
			}
		}
		let mut current = BTreeMap::new();
		for mut d in input.docs {
			if d.revoked {
				if d.metadata.0["rebuild"] == true {
					d.metadata.0["rebuild"] = json!(false);
					// The rebuilt topic holds them from now on.
					if let Some(meta) = d.metadata.0.as_object_mut() {
						meta.remove("edits");
					}
					save_locked(tx, &d).await?;
				}
			} else if d.doc_kind == "episode" {
				if d.metadata.0["processed"] != d.revision {
					d.metadata.0["processed"] = json!(d.revision);
					d.metadata.0["topic"] = json!(job.path);
					save_locked(tx, &d).await?;
				}
			} else if d.doc_kind == "topic" {
				// This run is the rebuild that a live topic was marked for.
				if let Some(meta) = d.metadata.0.as_object_mut() {
					meta.remove("rebuild");
				}
				current.insert(d.virtual_path.clone(), d);
			}
		}
		// A second worker may have created the first revision while this one
		// synthesized. Compare the complete live path set, including split pages.
		let mut q = scoped_query(job);
		q.and_where(Expr::col("doc_kind").eq("topic"))
			.and_where(Expr::col("revoked").eq(false))
			.and_where(
				metadata("topic")
					.eq(job.path.as_str())
					.or(Expr::col("virtual_path").eq(job.path.as_str())),
			);
		let live = native::query_scalar::<Uuid>(&q.to_string(PostgresQueryBuilder))
			.scalar_all(&mut **tx)
			.await?;
		if live.len() != current.len() || current.values().any(|d| !live.contains(&d.id)) {
			return Ok((Attempt::Changed, candidates::DraftStatus::Skipped));
		}
		// An Undo or a new verdict during the synthesis makes this output stale.
		let verdicts = reconciliation_store::load_active(
			tx,
			&job.tenant,
			&job.scope,
			&input.facts,
			&input.confirmed,
		)
		.await?;
		if verdicts.undecided || verdicts.generation() != input.reconciliation {
			return Ok((Attempt::Changed, candidates::DraftStatus::Skipped));
		}
		let mut pages = pages;
		let paths = synthesis::attach_part_links(&job.path, &mut pages)?;
		let split = pages.len() > 1;
		struct QualifyingPage {
			doc: Document,
			sources: Sources,
			exact_evidence: usize,
			nodes: BTreeSet<String>,
			procedure_like: bool,
			multi_task_like: bool,
		}
		let mut qualifying_pages: Vec<QualifyingPage> = Vec::new();
		for (i, mut page) in pages.into_iter().enumerate() {
			let path = &paths[i];
			// Only the facts on this part count, not what a verdict retired.
			let page_nodes = std::mem::take(&mut page.contributing_nodes);
			let page_procedure_like =
				page.procedure_like || aidash_domain::memory::tacit::is_procedure_text(&page.body);
			let page_multi_task_like = page.multi_task_like
				|| aidash_domain::memory::tacit::is_multi_task_text(&page.body);
			// This part repeats the topic's title and summary, so it also
			// inherits their sources. Withdrawing one of them must reach it.
			page.sources.extend(&input.title_sources);
			let confirmed = input
				.verified_summary
				.as_ref()
				.map(|(_, text, from)| (text, from));
			let plain = input.summary.as_ref().or(input.topic_summary.as_ref());
			let summary = match confirmed.or(plain.map(|(text, from)| (text, from))) {
				Some((summary, sources)) => {
					page.sources.extend(sources);
					Some(summary.clone())
				}
				None => excerpt_from_body(&page.body),
			};
			let mut doc = next(
				job,
				&mut current,
				path,
				DocumentKind::Topic,
				&input.title,
				page.body.clone(),
			)?;
			doc.metadata.0["topic"] = json!(job.path);
			doc.metadata.0["split"] = json!(split);
			if let Some(obj) = doc.metadata.0.as_object_mut() {
				obj.remove("redirects");
			}
			doc.metadata.0["edits"] = json!(page.edits);
			doc.metadata.0["confirmed"] = json!(page.confirmed);
			doc.metadata.0["independent_evidence"] = json!(page.evidence);
			if let Some(summary) = summary {
				doc.metadata.0["summary"] = json!(summary);
			}
			let tenant_assessment = if input.tenant_dreaming_active {
				let nodes_vec: Vec<String> = page_nodes.iter().cloned().collect();
				doc.metadata.0["contributing_nodes"] = json!(nodes_vec);
				let assess = |evidence| {
					aidash_domain::memory::tacit::evaluate_tenant_maturity(
						evidence,
						&page_nodes,
						page.contradiction,
						page_procedure_like,
						page_multi_task_like,
					)
				};
				let mut assessment = assess(page.evidence);
				// Duplicates that a model joined mature a topic, but do not draft a
				// Skill or Playbook (ADR 0262).
				if assessment.maturity == KnowledgeMaturity::Candidate
					&& assess(page.exact_evidence).maturity != KnowledgeMaturity::Candidate
				{
					assessment.maturity = KnowledgeMaturity::Convention;
					assessment.candidate_kind = None;
				}
				let initial_maturity = if assessment.maturity
					== aidash_domain::memory::documents::KnowledgeMaturity::Candidate
				{
					aidash_domain::memory::documents::KnowledgeMaturity::Convention
				} else {
					assessment.maturity
				};
				doc.maturity = json!(initial_maturity).as_str().unwrap().into();
				// Host-only Verified comes strictly from this Tenant document's
				// own confirmed memory_amendments, never from Dreaming or Nodes.
				let verification = if !page.confirmed.is_empty() {
					aidash_domain::memory::Verification::Verified
				} else {
					assessment.verification
				};
				doc.verification = json!(verification).as_str().unwrap().into();
				Some(assessment)
			} else {
				doc.maturity = json!(page.maturity()).as_str().unwrap().into();
				doc.verification = json!(page.verification()).as_str().unwrap().into();
				None
			};
			write(tx, &mut doc).await?;
			record(tx, &doc, None, &page.sources).await?;
			if let Some(assessment) = tenant_assessment
				&& assessment.maturity
					== aidash_domain::memory::documents::KnowledgeMaturity::Candidate
				&& !assessment.contradicted
				&& !assessment.verification.is_host_only()
			{
				qualifying_pages.push(QualifyingPage {
					doc,
					sources: page.sources,
					exact_evidence: page.exact_evidence,
					nodes: page_nodes,
					procedure_like: page_procedure_like,
					multi_task_like: page_multi_task_like,
				});
			}
		}
		if !qualifying_pages.is_empty() {
			// Distill qualifying split pages as one unified candidate per topic (#2020).
			let mut agg_sources = Sources::new();
			let mut agg_nodes = BTreeSet::new();
			let mut agg_bodies = Vec::new();
			let mut agg_evidence = 0usize;
			let mut agg_procedure = false;
			let mut agg_multi_task = false;
			for qp in &qualifying_pages {
				agg_sources.extend(&qp.sources);
				agg_nodes.extend(qp.nodes.iter().cloned());
				// The links between the parts mean nothing in one body.
				agg_bodies
					.extend((qp.doc.body.lines()).filter(|line| !line.starts_with("[Next part](")));
				agg_evidence = agg_evidence.max(qp.exact_evidence);
				agg_procedure |= qp.procedure_like;
				agg_multi_task |= qp.multi_task_like;
			}
			let assessment = aidash_domain::memory::tacit::evaluate_tenant_maturity(
				agg_evidence,
				&agg_nodes,
				false,
				agg_procedure,
				agg_multi_task,
			);
			let mut combined_doc = qualifying_pages[0].doc.clone();
			if qualifying_pages.len() > 1 {
				combined_doc.body = agg_bodies.join("\n");
			}
			let status = candidates::maybe_draft(
				outside,
				tx,
				&job.tenant,
				&combined_doc,
				&agg_sources,
				&assessment,
			)
			.await?;
			if matches!(
				status,
				candidates::DraftStatus::Drafted | candidates::DraftStatus::Reused
			) {
				for qp in &mut qualifying_pages {
					qp.doc.maturity = "candidate".into();
					save_locked(tx, &qp.doc).await?;
				}
			}
			draft_status = status;
		}
		for mut old in current.into_values() {
			old.revoked = true;
			old.metadata.0["topic"] = json!(job.path);
			save_locked(tx, &old).await?;
		}
	}
	index(outside, tx, job).await?;
	Ok((Attempt::Published, draft_status))
}

fn parse_maturity(raw: &str) -> KnowledgeMaturity {
	match raw {
		"candidate" => KnowledgeMaturity::Candidate,
		"convention" => KnowledgeMaturity::Convention,
		"pattern" => KnowledgeMaturity::Pattern,
		_ => KnowledgeMaturity::Episode,
	}
}

pub(super) async fn index(
	outside: &mut aidash_application::OutsideTx,
	tx: &mut Tx,
	job: &Job,
) -> Result<()> {
	lock(tx, job, "").await?;
	let mut q = scoped_query(job);
	q.and_where(Expr::col("revoked").eq(false))
		.and_where(Expr::col("doc_kind").is_in(["topic", "index"]));
	let ids = native::query_scalar(&q.to_string(PostgresQueryBuilder))
		.scalar_all(&mut **tx)
		.await?;
	let mut links = vec![];
	let mut current = BTreeMap::new();
	let docs = documents(tx, &job.tenant, ids).await?;
	let topics: BTreeSet<String> = docs
		.iter()
		.filter(|doc| doc.doc_kind == "topic")
		.map(|doc| doc.virtual_path.clone())
		.collect();
	for doc in docs {
		if doc.doc_kind == "topic" {
			// Only list canonical Part 1 entries in INDEX.md; sibling overflow
			// parts (`*-part2.md`) are navigated from Part 1's `[Next part]` link.
			// A topic split by an earlier release keeps its `parts/<hash>-1.md`
			// row until the sweep has rebuilt it at its own path.
			let legacy_first =
				!topics.contains(&root(&doc)) && legacy_part(&doc.virtual_path) == Some("1");
			if !is_canonical(&doc) && !legacy_first {
				continue;
			}
			let refs = sources(tx, &doc).await?;
			if admit(tx, &job.tenant, &refs, subject(&job.scope), false).await? {
				let summary = doc.metadata.0["summary"]
					.as_str()
					.and_then(sanitize_summary)
					.or_else(|| excerpt_from_body(&doc.body))
					.unwrap_or_default();
				let independent_evidence =
					doc.metadata.0["independent_evidence"].as_u64().unwrap_or(0) as usize;
				links.push(Entry {
					title: doc.title,
					path: doc.virtual_path,
					summary,
					verified: doc.verification == "verified",
					maturity: parse_maturity(&doc.maturity),
					independent_evidence,
					updated_at: doc.updated_at,
					sources: refs,
				});
			}
		} else {
			current.insert(doc.virtual_path.clone(), doc);
		}
	}
	let built = synthesis::index(links);
	let mut doc = next(
		job,
		&mut current,
		INDEX_PATH,
		DocumentKind::Index,
		"Memory Index",
		built.body,
	)?;
	doc.metadata.0["navigation"] = json!(true);
	doc.metadata.0["bytes"] = json!(built.bytes);
	doc.metadata.0["lines"] = json!(built.lines);
	doc.metadata.0["omitted_count"] = json!(built.omitted_count);
	doc.metadata.0["truncated"] = json!(built.truncated);
	write(tx, &mut doc).await?;
	for (key, refs) in built.entries {
		record(tx, &doc, Some(&key), &refs).await?;
	}
	// Retire any legacy overflow index pages (`indexes/1.md`, `MEMORY.md`, etc.).
	for mut old in current.into_values() {
		old.revoked = true;
		save_locked(tx, &old).await?;
	}
	Ok(())
}
