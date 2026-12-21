use super::*;
use reinhardt::query::{IntoIden, SimpleExpr};

pub(super) async fn lock(tx: &mut Tx, job: &Job, path: &str) -> Result<()> {
	let identity = serde_json::to_string(&(&job.tenant, &job.scope, path))?;
	native::query(
		&Query::select()
			.expr(SimpleExpr::FunctionCall(
				"pg_advisory_xact_lock".into_iden(),
				vec![SimpleExpr::FunctionCall(
					"hashtextextended".into_iden(),
					vec![Expr::value(identity).into(), Expr::value(1976_i64).into()],
				)],
			))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(())
}

async fn matches_revision(tx: &mut Tx, d: &Document, expected_revision: i64) -> Result<bool> {
	matches_revision_lock(tx, d, expected_revision, LockType::Update).await
}
async fn matches_revision_share(tx: &mut Tx, d: &Document, expected_revision: i64) -> Result<bool> {
	matches_revision_lock(tx, d, expected_revision, LockType::Share).await
}
async fn matches_revision_lock(
	tx: &mut Tx,
	d: &Document,
	expected_revision: i64,
	lock_type: LockType,
) -> Result<bool> {
	Ok(native::query(
		&Query::select()
			.column("id")
			.from("memory_documents")
			.and_where(Expr::col("tenant").eq(d.tenant.as_str()))
			.and_where(Expr::col("id").eq(Expr::value(d.id)))
			.and_where(Expr::col("revision").eq(expected_revision))
			.lock(lock_type)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **tx)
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
		for d in &input.external_docs {
			if !matches_revision_share(tx, d, d.revision).await? {
				return Ok((Attempt::Changed, candidates::DraftStatus::Skipped));
			}
		}
		let mut current = BTreeMap::new();
		for mut d in input.docs {
			if !matches_revision(tx, &d, d.revision).await? {
				return Ok((Attempt::Changed, candidates::DraftStatus::Skipped));
			}
			if d.revoked {
				if d.metadata.0["rebuild"] == true {
					d.metadata.0["rebuild"] = json!(false);
					save_locked(tx, &d).await?;
				}
			} else if d.doc_kind == "episode" {
				if d.metadata.0["processed"] != d.revision {
					d.metadata.0["processed"] = json!(d.revision);
					d.metadata.0["topic"] = json!(job.path);
					save_locked(tx, &d).await?;
				}
			} else if d.doc_kind == "topic" {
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
		let split = pages.len() > 1 || current.values().any(|d| d.metadata.0["split"] == true);
		let digest = aidash_domain::semantic::indexing::content_digest(&job.path);
		let mut redirects = BTreeMap::new();
		struct QualifyingPage {
			doc: Document,
			sources: Sources,
			evidence: usize,
			nodes: BTreeSet<String>,
			procedure_like: bool,
			multi_task_like: bool,
			confirmed: bool,
		}
		let mut qualifying_pages: Vec<QualifyingPage> = Vec::new();
		for (i, page) in pages.into_iter().enumerate() {
			let path = if split {
				format!("parts/{}-{}.md", &digest[..32], i + 1)
			} else {
				job.path.clone()
			};
			if split && i == 0 {
				redirects.insert(job.path.clone(), path.clone());
				synthesis::resolve(&job.path, &redirects)?;
			}
			let mut doc = next(
				job,
				&mut current,
				&path,
				DocumentKind::Topic,
				&input.title,
				page.body.clone(),
			)?;
			doc.metadata.0["topic"] = json!(job.path);
			doc.metadata.0["split"] = json!(split);
			doc.metadata.0["redirects"] = json!(redirects);
			doc.metadata.0["edits"] = json!(page.edits);
			doc.metadata.0["independent_evidence"] = json!(page.evidence);
			let mut page_nodes: BTreeSet<String> = page
				.sources
				.iter()
				.filter_map(|r| input.source_nodes.get(&r.source_id))
				.flatten()
				.cloned()
				.collect();
			if !split && page_nodes.is_empty() {
				page_nodes = input.contributing_nodes.clone();
			}
			let page_procedure_like = aidash_domain::memory::tacit::is_procedure_text(&page.body)
				|| page
					.sources
					.iter()
					.any(|r| input.source_procedure.contains(&r.source_id))
				|| (!split && input.procedure_like);
			let page_multi_task_like = aidash_domain::memory::tacit::is_multi_task_text(&page.body)
				|| (!split && input.multi_task_like);
			let tenant_assessment = if input.tenant_dreaming_active {
				let nodes_vec: Vec<String> = page_nodes.iter().cloned().collect();
				doc.metadata.0["contributing_nodes"] = json!(nodes_vec);
				let assessment = aidash_domain::memory::tacit::evaluate_tenant_maturity(
					page.evidence,
					&page_nodes,
					page.contradiction,
					page_procedure_like,
					page_multi_task_like,
				);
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
				let verification = if page.confirmed {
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
				&& !page.confirmed
			{
				qualifying_pages.push(QualifyingPage {
					doc,
					sources: page.sources,
					evidence: page.evidence,
					nodes: page_nodes,
					procedure_like: page_procedure_like,
					multi_task_like: page_multi_task_like,
					confirmed: page.confirmed,
				});
			}
		}
		if !qualifying_pages.is_empty() {
			// Distill qualifying split pages as one unified candidate per topic (#2020).
			let mut agg_sources = Sources::new();
			let mut agg_nodes = BTreeSet::new();
			let mut agg_bodies = Vec::with_capacity(qualifying_pages.len());
			let mut agg_evidence = 0usize;
			let mut agg_procedure = false;
			let mut agg_multi_task = false;
			let mut agg_confirmed = false;
			for qp in &qualifying_pages {
				agg_sources.extend(&qp.sources);
				agg_nodes.extend(qp.nodes.iter().cloned());
				agg_bodies.push(qp.doc.body.as_str());
				agg_evidence = agg_evidence.max(qp.evidence);
				agg_procedure |= qp.procedure_like;
				agg_multi_task |= qp.multi_task_like;
				agg_confirmed |= qp.confirmed;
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
				combined_doc.body = agg_bodies.join("\n\n");
			}
			if !agg_confirmed {
				let status = candidates::maybe_draft(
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
		}
		for mut old in current.into_values() {
			old.revoked = true;
			old.metadata.0["topic"] = json!(job.path);
			save_locked(tx, &old).await?;
		}
	}
	index(tx, job).await?;
	Ok((Attempt::Published, draft_status))
}

pub(super) async fn index(tx: &mut Tx, job: &Job) -> Result<()> {
	lock(tx, job, "").await?;
	let mut q = scoped_query(job);
	q.and_where(Expr::col("revoked").eq(false))
		.and_where(Expr::col("doc_kind").is_in(["topic", "index"]));
	let ids = native::query_scalar(&q.to_string(PostgresQueryBuilder))
		.scalar_all(&mut **tx)
		.await?;
	let mut links = vec![];
	let mut current = BTreeMap::new();
	for mut doc in documents(tx, &job.tenant, ids).await? {
		if doc.doc_kind == "topic" {
			let refs = sources(tx, &doc).await?;
			if admit(tx, &job.tenant, &refs, subject(&job.scope), false).await? {
				links.push(Entry {
					title: doc.title,
					path: doc.virtual_path,
					sources: refs,
				});
			}
		} else if doc.metadata.0["processed"] != doc.revision {
			// Rotate the edited index and queue its trail for normal topic compression.
			// The original ID still owns the durable human amendments.
			doc.revoked = true;
			doc.metadata.0["topic"] = json!(format!("index-notes/{}.md", doc.id));
			doc.metadata.0["rebuild"] = json!(true);
			save_locked(tx, &doc).await?;
		} else if doc.virtual_path == "INDEX.md" || doc.metadata.0["navigation"] == true {
			current.insert(doc.virtual_path.clone(), doc);
		}
	}
	for (i, page) in synthesis::indexes(&job.scope, links)
		.into_iter()
		.enumerate()
	{
		let path = if i == 0 {
			"INDEX.md".into()
		} else {
			format!("indexes/{i}.md")
		};
		let mut doc = next(
			job,
			&mut current,
			&path,
			DocumentKind::Index,
			"Memory Index",
			page.body,
		)?;
		doc.metadata.0["navigation"] = json!(true);
		write(tx, &mut doc).await?;
		for (key, refs) in page.entries {
			record(tx, &doc, Some(&key), &refs).await?;
		}
	}
	for mut old in current.into_values() {
		old.revoked = true;
		save_locked(tx, &old).await?;
	}
	Ok(())
}
