//! Bounded source discovery under a managed Duty's Requester authority.
use super::*;
use crate::apps::workspaces::models::Thread;
use crate::authorization::{access::Access, identity::SubjectIdentity};
use aidash_application::ports::semantic::visibility::SemanticDisclosureScope;
use aidash_domain::{drive::FileEvidence, nodes::NodeName};
use reinhardt::{
	core::exception::Error as FrameworkError,
	db::orm::Model,
	query::{IntoIden, SimpleExpr},
};

const PAGE: u64 = 8;

/// Seed cursor rows independently of a learning Duty. Empty selections confer
/// neither external OAuth access nor shared-memory billing authority.
async fn bootstrap(tx: &mut native::Transaction) -> Result<()> {
	for (table, owner, thread) in [
		("threads", "created_by", "id"),
		("messages", "sender", "thread_id"),
		("authorization_execution", "root_subject", "thread_id"),
	] {
		let mut query = Query::select();
		query
			.distinct()
			.columns([("threads", "tenant"), ("threads", "node"), (table, owner)])
			.from("threads");
		if table != "threads" {
			query.inner_join(table, Expr::col((table, thread)).equals(("threads", "id")));
		}
		query
			.inner_join(
				"authorization_credentials",
				reinhardt::query::Condition::all()
					.add(
						Expr::col(("authorization_credentials", "tenant"))
							.equals(("threads", "tenant")),
					)
					.add(
						Expr::col(("authorization_credentials", "subject")).equals((table, owner)),
					),
			)
			.left_join(
				"memory_learning_enrollments",
				reinhardt::query::Condition::all()
					.add(
						Expr::col(("memory_learning_enrollments", "tenant"))
							.equals(("threads", "tenant")),
					)
					.add(
						Expr::col(("memory_learning_enrollments", "node"))
							.equals(("threads", "node")),
					)
					.add(
						Expr::col(("memory_learning_enrollments", "requester"))
							.equals((table, owner)),
					),
			)
			.and_where(Expr::col(("memory_learning_enrollments", "id")).is_null())
			.and_where(Expr::col(("threads", "deleted_at")).is_null())
			.and_where(Expr::col(("authorization_credentials", "revoked_at")).is_null())
			.and_where(
				Expr::col(("authorization_credentials", "expires_at")).gt(Expr::value(Utc::now())),
			)
			.and_where(
				crate::apps::identity::repositories::nodes::live_node_condition(
					Expr::col(("threads", "tenant")).into(),
					Expr::col(("threads", "node")).into(),
				),
			)
			.and_where(SimpleExpr::FunctionCall(
				"public.aidash_node_writable".into_iden(),
				vec![
					Expr::col(("threads", "tenant")).into(),
					Expr::col(("threads", "node")).into(),
				],
			))
			.limit(PAGE);
		for row in native::query(&query.to_string(PostgresQueryBuilder))
			.fetch_all(&mut **tx)
			.await?
		{
			native::query(
				&Query::insert()
					.into_table("memory_learning_enrollments")
					.columns(["id", "tenant", "node", "requester", "revision"])
					.values_panic::<_, reinhardt::query::Value>([
						Uuid::new_v4().into(),
						row.try_get::<String>("tenant")?.into(),
						row.try_get::<String>("node")?.into(),
						row.try_get::<String>(owner)?.into(),
						0i64.into(),
					])
					.on_conflict(
						OnConflict::columns(["tenant", "node", "requester"])
							.do_nothing()
							.to_owned(),
					)
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
		}
	}
	Ok(())
}

pub(crate) async fn credential(
	tx: &mut native::Transaction,
	tenant: &str,
	node: &str,
	subject: &str,
) -> Result<Option<Uuid>> {
	if let Some(id) = native::query_scalar(
		&Query::select()
			.column(("duties", "credential_id"))
			.from("memory_learning_enrollments")
			.inner_join(
				"duties",
				Expr::col(("duties", "id")).equals(("memory_learning_enrollments", "duty_id")),
			)
			.and_where(Expr::col(("memory_learning_enrollments", "tenant")).eq(tenant))
			.and_where(Expr::col(("memory_learning_enrollments", "node")).eq(node))
			.and_where(Expr::col(("memory_learning_enrollments", "requester")).eq(subject))
			.and_where(Expr::col(("duties", "requester")).eq(subject))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?
	{
		return Ok(Some(id));
	}
	native::query_scalar(
		&Query::select()
			.column("id")
			.from("authorization_credentials")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("subject").eq(subject))
			.and_where(Expr::col("revoked_at").is_null())
			.and_where(Expr::col("expires_at").gt(Expr::value(Utc::now())))
			.order_by("created_at", Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await
}

pub(super) async fn schedule(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<()> {
	let rows =
		leased_settlement::settle!("engine_job_managed_schedule", SETTLE_POLICY, |deadline| {
			store.pool.scoped_with(outside, &MAINTENANCE, async |tx| {
				bootstrap(tx).await?;
				// A worker has no Directory access. Reject fenced copies before claiming
				// their scan interval, so they cannot displace work owned by this Cell.
				let tenant = Expr::col(("memory_learning_enrollments", "tenant"));
				let node = Expr::col(("memory_learning_enrollments", "node"));
				let mut schedule_query = Query::select();
				schedule_query
					.columns(
						[
							"id",
							"tenant",
							"node",
							"requester",
							"duty_id",
							"revision",
							"message_cursor",
							"drive_cursor",
							"run_cursor",
							"human_cursor",
							"external_cursor",
							"source_event_cursor",
							"published_drive_version",
							"published_drive_entry",
						]
						.map(Alias::new),
					)
					.from(Alias::new("memory_learning_enrollments"))
					.and_where(Expr::col("next_scan").lte(Expr::value(Utc::now())))
					.and_where(
						crate::apps::identity::repositories::nodes::live_node_condition(
							tenant.clone().into(),
							node.clone().into(),
						),
					)
					.and_where(SimpleExpr::FunctionCall(
						"public.aidash_node_writable".into_iden(),
						vec![tenant.into(), node.into()],
					))
					.order_by(Alias::new("next_scan"), Order::Asc)
					.order_by(Alias::new("id"), Order::Asc)
					.limit(4);
				let guard = deadline
					.begin_lock("engine_job_managed_schedule", tx.as_mut())
					.await?;
				let held = lock_order::query_all(
					tx.as_mut(),
					LockResource::MemoryLearningEnrollments,
					vec![LockKey::All],
					LockMode::Update,
					Some(NonBlocking::SkipLocked),
					schedule_query,
					None,
					Some("id"),
				)
				.await;
				let rows = guard.settle(tx.as_mut(), held).await?;
				let ids: Vec<Uuid> = rows
					.iter()
					.map(|row| row.try_get("id"))
					.collect::<Result<_>>()?;
				if !ids.is_empty() {
					native::query(
						&Query::update()
							.table(Alias::new("memory_learning_enrollments"))
							.value(Alias::new("next_scan"), Utc::now() + Duration::seconds(30))
							.and_where(Expr::col("id").is_in(ids.into_iter().map(Expr::value)))
							.to_string(PostgresQueryBuilder),
					)
					.execute(&mut **tx)
					.await?;
				}
				Ok(rows)
			})
		})
		.map_err(SettlementError::into_error)?;
	for row in rows {
		let result = scan(outside, store, &row).await;
		if !outside.is_usable() {
			return result;
		}
		match result {
			Ok(())
			| Err(
				Error::ForbiddenBecause(_)
				| Error::CredentialForbidden(_)
				| Error::Conflict(_)
				| Error::BudgetExhausted { .. },
			) => {}
			Err(error) => tracing::warn!(%error, "memory Duty discovery failed"),
		}
	}
	Ok(())
}

/// The Thread in whose name the files of a Node are learned.
async fn anchor(
	tx: &mut native::Transaction,
	tenant: &str,
	node: &NodeName,
	subject: &str,
	duty: Uuid,
) -> Result<Option<Uuid>> {
	if duty.is_nil() {
		return Ok(Thread::objects()
			.filter(Thread::field_node().eq(node.as_str()))
			.filter(Thread::field_created_by().eq(subject))
			.filter(Thread::field_deleted_at().is_null())
			.order_by(&["created_at"])
			.limit(1)
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?
			.pop()
			.map(|thread| thread.id));
	}
	let duty = crate::apps::workspaces::repositories::duties::load(&mut **tx, tenant, duty, false)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	if duty.halt.is_some() || duty.requester != subject {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	Ok(Some(duty.thread_id))
}

/// Queue the extraction of one published file now, before discovery reaches it.
/// Tells whether a job for it waits or runs, whoever queued it.
pub(crate) async fn queue_drive_revision(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	identity: &SubjectIdentity,
	node: &NodeName,
	file: FileEvidence,
) -> Result<bool> {
	let scope = TenancyScope::tenant(&identity.tenant)?;
	let evidence = serde_json::json!({
		"source": Evidence::DriveFile { file: file.clone() },
	});
	let waits = async |tx: &mut native::Transaction| -> Result<bool> {
		Ok(native::query(
			&Query::select()
				.column("id")
				.from("memory_engine_jobs")
				.and_where(Expr::col("tenant").eq(identity.tenant.as_str()))
				.and_where(Expr::col("kind").eq("learn"))
				.and_where(Expr::col("state").is_in(["pending", "running"]))
				.and_where(Expr::cust_with_values(
					"input @> ?",
					[Expr::value(evidence.clone())],
				))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **tx)
		.await?
		.is_some())
	};
	let learner = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			if waits(tx).await? {
				return Ok(None);
			}
			let enrollment = native::query(
				&Query::select()
					.columns(["duty_id", "revision"])
					.from("memory_learning_enrollments")
					.and_where(Expr::col("tenant").eq(identity.tenant.as_str()))
					.and_where(Expr::col("node").eq(node.as_str()))
					.and_where(Expr::col("requester").eq(identity.subject.as_str()))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **tx)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?;
			let pin = DutyPin {
				duty: enrollment
					.try_get::<Option<Uuid>>("duty_id")?
					.unwrap_or_default(),
				revision: enrollment.try_get("revision")?,
				stage: LearningStage::Extraction,
			};
			let thread = anchor(tx, &identity.tenant, node, &identity.subject, pin.duty)
				.await?
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
			Ok(Some((thread, pin)))
		})
		.await?;
	let Some((thread, pin)) = learner else {
		return Ok(true);
	};
	enqueue_source(
		outside,
		store,
		identity,
		node,
		thread,
		&pin,
		Candidate::File(file),
	)
	.await?;
	store
		.pool
		.scoped_with(outside, &scope, async |tx| waits(tx).await)
		.await
}

async fn scan(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	row: &native::Row,
) -> Result<()> {
	let tenant: String = row.try_get("tenant")?;
	let node = NodeName::parse(&row.try_get::<String>("node")?)?;
	let pin = DutyPin {
		duty: row.try_get::<Option<Uuid>>("duty_id")?.unwrap_or_default(),
		revision: row.try_get("revision")?,
		stage: LearningStage::Extraction,
	};
	let scope = TenancyScope::tenant(&tenant)?;
	let subject: String = row.try_get("requester")?;
	let (credential_id, anchor) = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let credential_id = credential(tx, &tenant, node.as_str(), &subject)
				.await?
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				))?;
			Ok((
				credential_id,
				anchor(tx, &tenant, &node, &subject, pin.duty).await?,
			))
		})
		.await?;
	let identity = SubjectIdentity {
		http_session: None,
		tenant: tenant.clone(),
		subject,
		credential_id,
	};
	let mut discovered = Access::scoped(outside, store, &identity, async |access| {
		access.worker();
		access.use_node(node.clone()).await?;
		if !crate::apps::identity::repositories::approval_preferences::is_person(
			&access.snapshot.bundle,
			&access.identity.subject,
		) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		let enrollment = super::super::memory_enrollment::read(access, &node).await?;
		memory_learning::dreaming::ensure(access, store, &node, &enrollment).await?;
		candidates(
			access,
			&node,
			anchor.unwrap_or_default(),
			row,
			enrollment.selection.as_ref(),
		)
		.await
	})
	.await?;
	for run in std::mem::take(&mut discovered.runs) {
		let scheduled = super::closing::schedule_run(outside, store, run).await;
		if !outside.is_usable() {
			return scheduled;
		}
		match scheduled {
			Ok(())
			| Err(
				Error::ForbiddenBecause(_) | Error::CredentialForbidden(_) | Error::Conflict(_),
			) => {}
			Err(error) if error.is_transient_database() => return Err(error),
			Err(error) => {
				tracing::warn!(run_id = %run, %error, "closing extraction discovery failed")
			}
		}
	}
	for (thread, kind) in std::mem::take(&mut discovered.sources) {
		let enqueued = enqueue_source(outside, store, &identity, &node, thread, &pin, kind).await;
		if !outside.is_usable() {
			return enqueued;
		}
		match enqueued {
			Ok(())
			| Err(
				Error::ForbiddenBecause(_)
				| Error::CredentialForbidden(_)
				| Error::Conflict(_)
				| Error::BudgetExhausted { .. },
			) => {}
			// Revisit the same page after a transient failure to persist a job.
			// Jobs already committed on this page have stable identities.
			Err(error) if error.is_transient_database() => return Err(error),
			Err(error) => tracing::warn!(%error, "memory Duty could not queue a source"),
		}
	}
	// Cursor updates from an obsolete enrollment cannot hide new work.
	let enrollment_id: Uuid = row.try_get("id")?;
	leased_settlement::settle!(
		"engine_job_managed_cursor",
		SETTLE_POLICY,
		|deadline| async {
			if deadline.remaining_lock_timeout().is_none() {
				return Err(Error::SweepBusy("engine_job_managed_cursor"));
			}
			store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					native::query(
						&Query::update()
							.table(Alias::new("memory_learning_enrollments"))
							.value(Alias::new("message_cursor"), discovered.message_cursor)
							.value(Alias::new("drive_cursor"), discovered.drive_cursor)
							.value(Alias::new("run_cursor"), discovered.run_cursor)
							.value(Alias::new("human_cursor"), discovered.human_cursor)
							.value(
								Alias::new("external_cursor"),
								discovered.external_cursor.clone(),
							)
							.value(
								Alias::new("source_event_cursor"),
								discovered.source_event_cursor,
							)
							.value(
								Alias::new("published_drive_version"),
								discovered.published_drive_version,
							)
							.value(
								Alias::new("published_drive_entry"),
								discovered.published_drive_entry,
							)
							.and_where(Expr::col("id").eq(Expr::value(enrollment_id)))
							.and_where(Expr::col("revision").eq(pin.revision))
							.to_string(PostgresQueryBuilder),
					)
					.execute(&mut **tx)
					.await?;
					Ok(())
				})
				.await
		}
	)
	.map_err(SettlementError::into_error)
}

enum Candidate {
	ExternalSource(String),
	HumanResponse(Uuid),
	Message(Uuid),
	File(FileEvidence),
}

fn asks_to_remember(content: &str) -> bool {
	let text = content.trim_start().to_lowercase();
	[
		"remember ",
		"please remember ",
		"remember:",
		"覚えて",
		"記憶して",
		"メモリに保存して",
	]
	.iter()
	.any(|prefix| text.starts_with(prefix))
}

struct Discovery {
	sources: Vec<(Uuid, Candidate)>,
	runs: Vec<Uuid>,
	message_cursor: Option<Uuid>,
	drive_cursor: Option<Uuid>,
	run_cursor: Option<Uuid>,
	human_cursor: Option<Uuid>,
	external_cursor: Option<String>,
	source_event_cursor: Option<i64>,
	published_drive_version: Option<i64>,
	published_drive_entry: Option<Uuid>,
}

/// The existing event sequence is commit ordered. Its payload only identifies
/// the source; the ordinary source reader still verifies authority and bytes.
async fn changes(
	access: &mut Access,
	node: &NodeName,
	after: Option<i64>,
	sources: &mut Vec<(Uuid, Candidate)>,
) -> Result<Option<i64>> {
	let mut query = Query::select();
	query
		.columns(["sequence", "thread_id", "kind", "data"].map(Alias::new))
		.from(Alias::new("events"))
		.and_where(Expr::col("node").eq(node.as_str()))
		.and_where(Expr::col("thread_id").is_not_null())
		.and_where(Expr::col("kind").is_in(["human.answered", "message.created"]));
	if let Some(after) = after {
		query
			.and_where(Expr::col("sequence").gt(after))
			.order_by(Alias::new("sequence"), Order::Asc)
			.limit(PAGE);
	} else {
		// Existing messages and responses have an independent historical scan.
		query.order_by(Alias::new("sequence"), Order::Desc).limit(1);
	}
	let mut cursor = after;
	for row in native::query(&query.to_string(PostgresQueryBuilder))
		.fetch_all(&mut *access.tx)
		.await?
	{
		cursor = Some(row.try_get("sequence")?);
		let data: serde_json::Value = row.try_get("data")?;
		let Some(id) = data["id"].as_str().and_then(|id| Uuid::parse_str(id).ok()) else {
			continue;
		};
		let candidate = if row.try_get::<String>("kind")? == "human.answered" {
			Candidate::HumanResponse(id)
		} else {
			Candidate::Message(id)
		};
		sources.push((row.try_get("thread_id")?, candidate));
	}
	Ok(cursor)
}

/// Drive entries and their publication version commit together under the
/// Drive's lock. Resume within a Version when its manifest exceeds one page.
async fn published_drive(
	access: &mut Access,
	node: &NodeName,
	thread: Uuid,
	row: &native::Row,
	sources: &mut Vec<(Uuid, Candidate)>,
) -> Result<(Option<i64>, Option<Uuid>)> {
	use reinhardt::query::Condition;
	let mut version: Option<i64> = row.try_get("published_drive_version")?;
	let mut entry: Option<Uuid> = row.try_get("published_drive_entry")?;
	let mut query = Query::select();
	query
		.columns([
			("drive_entries", "id"),
			("drive_entries", "drive_id"),
			("drive_entries", "added_in_version"),
			("drive_entries", "digest"),
		])
		.from(Alias::new("drive_entries"))
		.inner_join(
			Alias::new("drives"),
			Expr::col(("drives", "id")).equals(("drive_entries", "drive_id")),
		)
		.and_where(Expr::col(("drives", "node")).eq(node.as_str()))
		.and_where(Expr::col(("drive_entries", "removed_in_version")).is_null())
		.order_by(("drive_entries", "added_in_version"), Order::Asc)
		.order_by(("drive_entries", "id"), Order::Asc)
		.limit(PAGE);
	if let (Some(version), Some(entry)) = (version, entry) {
		query.cond_where(
			Condition::any()
				.add(Expr::col(("drive_entries", "added_in_version")).gt(version))
				.add(
					Condition::all()
						.add(Expr::col(("drive_entries", "added_in_version")).eq(version))
						.add(Expr::col(("drive_entries", "id")).gt(Expr::value(entry))),
				),
		);
	} else {
		query
			.and_where(Expr::col(("drive_entries", "added_in_version")).equals(("drives", "head")));
	}
	for row in native::query(&query.to_string(PostgresQueryBuilder))
		.fetch_all(&mut *access.tx)
		.await?
	{
		let publication = row.try_get("added_in_version")?;
		let id = row.try_get("id")?;
		version = Some(publication);
		entry = Some(id);
		sources.push((
			thread,
			Candidate::File(FileEvidence {
				drive_id: row.try_get("drive_id")?,
				version: publication,
				entry_id: id,
				digest: row.try_get("digest")?,
			}),
		));
	}
	Ok((version, entry))
}

async fn candidates(
	access: &mut Access,
	node: &NodeName,
	duty_thread: Uuid,
	row: &native::Row,
	selection: Option<&aidash_domain::memory::enrollment::Selection>,
) -> Result<Discovery> {
	use reinhardt::query::Condition;
	let scopes = selection.map_or(&[][..], |s| s.external_scopes.as_slice());
	let mut versions =
		Condition::any().add(Expr::col(("drive_entries", "removed_in_version")).is_null());
	for version in selection
		.into_iter()
		.flat_map(|s| &s.historical_drive_versions)
	{
		versions = versions.add(
			Condition::all()
				.add(Expr::col(("drives", "head")).gte(*version))
				.add(Expr::col(("drive_entries", "added_in_version")).lte(*version))
				.add(Expr::col(("drive_entries", "removed_in_version")).gt(*version)),
		);
	}
	let mut sources = Vec::new();
	let source_event_cursor = changes(
		access,
		node,
		row.try_get("source_event_cursor")?,
		&mut sources,
	)
	.await?;
	let mut human = Query::select();
	human
		.columns([("human_requests", "id"), ("human_requests", "thread_id")])
		.from(Alias::new("human_requests"))
		.inner_join(
			Alias::new("threads"),
			Expr::col(("threads", "id")).equals(("human_requests", "thread_id")),
		)
		.and_where(Expr::col(("threads", "node")).eq(node.as_str()))
		.and_where(Expr::col(("threads", "deleted_at")).is_null())
		.and_where(Expr::col(("human_requests", "answered_by")).is_not_null())
		.and_where(Expr::col(("human_requests", "response")).is_not_null())
		.and_where(Expr::col(("human_requests", "kind")).is_in([
			"APPROVAL_REQUIRED",
			"QUESTION",
			"CONFIRMATION",
			"INFORMATION_REQUEST",
		]))
		.order_by(("human_requests", "id"), Order::Asc)
		.limit(PAGE);
	if let Some(cursor) = row.try_get::<Option<Uuid>>("human_cursor")? {
		human.and_where(Expr::col(("human_requests", "id")).gt(Expr::value(cursor)));
	}
	let mut human_cursor = None;
	for row in native::query(&human.to_string(PostgresQueryBuilder))
		.fetch_all(&mut *access.tx)
		.await?
	{
		let id = row.try_get("id")?;
		human_cursor = Some(id);
		sources.push((row.try_get("thread_id")?, Candidate::HumanResponse(id)));
	}
	let mut messages = Query::select();
	messages
		.columns([("messages", "id"), ("messages", "thread_id")])
		.from(Alias::new("messages"))
		.inner_join(
			Alias::new("threads"),
			Expr::col(("threads", "id")).equals(("messages", "thread_id")),
		)
		.and_where(Expr::col(("threads", "node")).eq(node.as_str()))
		.and_where(Expr::col(("threads", "deleted_at")).is_null())
		.cond_where(
			reinhardt::query::Condition::any()
				.add(Expr::col(("messages", "run_id")).is_null())
				.add(Expr::col(("messages", "completion")).is_not_null()),
		)
		.order_by(("messages", "id"), Order::Asc)
		.limit(PAGE);
	if let Some(cursor) = row.try_get::<Option<Uuid>>("message_cursor")? {
		messages.and_where(Expr::col(("messages", "id")).gt(Expr::value(cursor)));
	}
	let mut message_cursor = None;
	for row in native::query(&messages.to_string(PostgresQueryBuilder))
		.fetch_all(&mut *access.tx)
		.await?
	{
		let id = row.try_get("id")?;
		message_cursor = Some(id);
		sources.push((row.try_get("thread_id")?, Candidate::Message(id)));
	}
	let (published_drive_version, published_drive_entry) =
		published_drive(access, node, duty_thread, row, &mut sources).await?;
	let mut files = Query::select();
	files
		.columns([
			("drive_entries", "id"),
			("drive_entries", "drive_id"),
			("drive_entries", "added_in_version"),
			("drive_entries", "digest"),
		])
		.from(Alias::new("drive_entries"))
		.inner_join(
			Alias::new("drives"),
			Expr::col(("drives", "id")).equals(("drive_entries", "drive_id")),
		)
		.and_where(Expr::col(("drives", "node")).eq(node.as_str()))
		.cond_where(versions)
		.order_by(("drive_entries", "id"), Order::Asc)
		.limit(PAGE);
	if let Some(cursor) = row.try_get::<Option<Uuid>>("drive_cursor")? {
		files.and_where(Expr::col(("drive_entries", "id")).gt(Expr::value(cursor)));
	}
	let mut drive_cursor = None;
	for row in native::query(&files.to_string(PostgresQueryBuilder))
		.fetch_all(&mut *access.tx)
		.await?
	{
		let entry_id = row.try_get("id")?;
		drive_cursor = Some(entry_id);
		sources.push((
			duty_thread,
			Candidate::File(FileEvidence {
				drive_id: row.try_get("drive_id")?,
				version: row.try_get("added_in_version")?,
				entry_id,
				digest: row.try_get("digest")?,
			}),
		));
	}
	let mut runs = Query::select();
	runs.column(("task_executions", "id"))
		.from(Alias::new("task_executions"))
		.inner_join(
			Alias::new("authorization_execution"),
			Expr::col(("authorization_execution", "run_id")).equals(("task_executions", "id")),
		)
		.and_where(Expr::col(("task_executions", "node")).eq(node.as_str()))
		.and_where(
			Expr::col(("authorization_execution", "root_subject"))
				.eq(access.identity.subject.as_str()),
		)
		.and_where(Expr::col(("task_executions", "phase")).is_in(["COMPLETED", "FAILED"]))
		.order_by(("task_executions", "id"), Order::Asc)
		.limit(PAGE);
	if let Some(cursor) = row.try_get::<Option<Uuid>>("run_cursor")? {
		runs.and_where(Expr::col(("task_executions", "id")).gt(Expr::value(cursor)));
	}
	let runs: Vec<Uuid> = native::query_scalar(&runs.to_string(PostgresQueryBuilder))
		.scalar_all(&mut *access.tx)
		.await?;
	let mut external_cursor = None;
	if !scopes.is_empty() {
		let mut invocations = Query::select();
		invocations
			.columns([
				("invocations", "idempotency_key"),
				("task_executions", "thread_id"),
			])
			.from(Alias::new("invocations"))
			.inner_join(
				Alias::new("task_executions"),
				Expr::col(("task_executions", "id")).equals(("invocations", "run_id")),
			)
			.and_where(Expr::col(("task_executions", "node")).eq(node.as_str()))
			.and_where(Expr::col(("invocations", "status")).eq("COMPLETED"))
			.and_where(
				Expr::col(("invocations", "connection_id"))
					.is_in(scopes.iter().map(|scope| Expr::value(scope.connection))),
			)
			.order_by(("invocations", "idempotency_key"), Order::Asc)
			.limit(PAGE);
		if let Some(cursor) = row.try_get::<Option<String>>("external_cursor")? {
			invocations.and_where(Expr::col(("invocations", "idempotency_key")).gt(cursor));
		}
		for row in native::query(&invocations.to_string(PostgresQueryBuilder))
			.fetch_all(&mut *access.tx)
			.await?
		{
			let key: String = row.try_get("idempotency_key")?;
			external_cursor = Some(key.clone());
			sources.push((row.try_get("thread_id")?, Candidate::ExternalSource(key)));
		}
	}
	Ok(Discovery {
		sources,
		message_cursor,
		drive_cursor,
		run_cursor: runs.last().copied(),
		human_cursor,
		external_cursor,
		source_event_cursor,
		published_drive_version,
		published_drive_entry,
		runs,
	})
}

fn episode_key(source: &Evidence, episode: &episodes::Source) -> Result<String> {
	Ok(aidash_domain::semantic::indexing::content_digest(
		&serde_json::to_string(&(source, episode.id))?,
	))
}

/// The job UUID is the lock key. Keep the original part index for replay
/// because its digest-derived UUID need not follow the source order.
fn part_jobs(seed: Uuid, count: usize) -> Result<lock_order::SortedIds<(Uuid, usize)>> {
	(0..count)
		.map(|part| {
			let id = crate::semantic::native_memory::request_id(seed, &format!("part:{part}"))?;
			Ok((id, part))
		})
		.collect()
}

async fn enqueue_source(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	identity: &SubjectIdentity,
	node: &NodeName,
	thread: Uuid,
	duty: &DutyPin,
	candidate: Candidate,
) -> Result<()> {
	use aidash_domain::registry::bindings::memory_defaults;
	let bank = Bank {
		home: store.deployment.node(node.clone()).to_string(),
		tenant: identity.tenant.clone(),
		thread,
		participant: None,
	};
	let provider = EntityRef {
		id: memory_defaults::MEMORY_ID.into(),
		version: memory_defaults::VERSION.into(),
	};
	let authorize = async |access: &mut Access| {
		access.use_node(node.clone()).await?;
		access.require_thread(thread, "thread.read").await?;
		access.worker();
		let enrollment = super::super::memory_enrollment::read(access, node).await?;
		if enrollment.revision != duty.revision || enrollment.duty.unwrap_or_default() != duty.duty
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		Ok(enrollment)
	};
	let mut prepared = None;
	if let Candidate::File(proof) = &candidate {
		let file_to_read = Access::scoped(outside, store, identity, async |access| {
			let _ = authorize(access).await?;
			let mut lease = Lease::Inherited(access);
			repository::lock_thread(&mut lease, thread, true).await?;
			repository::bank_id(&mut lease, &bank, true).await?;
			crate::semantic::native_memory::scope(store, &mut lease, &bank, "memory.write").await?;
			let source = Evidence::DriveFile {
				file: proof.clone(),
			};
			let episode = episodes::describe(&mut lease, &bank, None, Some(&source)).await?;
			let key = episode_key(&source, &episode)?;
			if already_queued(&mut lease, &bank, &key).await? {
				return Ok(None);
			}
			Ok(Some(
				super::super::learning::prepare_drive_file(&mut lease, thread, proof).await?,
			))
		})
		.await?;
		let Some((tenant, file)) = file_to_read else {
			return Ok(());
		};
		prepared = Some(
			super::super::learning::drive_text_outside(
				store,
				outside,
				&tenant,
				&file,
				proof,
				MAX_VERSIONED_SOURCE_BYTES,
			)
			.await?,
		);
	}
	Access::scoped(outside, store, identity, async |access| {
		let enrollment = authorize(access).await?;
		let mut lease = Lease::Inherited(access);
		let (source, priority) = match candidate {
			Candidate::ExternalSource(key) => {
				let (source, _) =
					super::super::external_memory::source(&mut lease, thread, &key).await?;
				if let Evidence::ExternalCall { scope, .. } = &source
					&& !enrollment
						.selection
						.as_ref()
						.is_some_and(|selection| selection.external_scopes.contains(scope))
				{
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					));
				}
				(source, false)
			}
			Candidate::HumanResponse(id) => {
				let (record, text) =
					super::super::learning::human_response(&mut lease, thread, id).await?;
				(
					Evidence::HumanResponse {
						id,
						run_id: record.run_id,
						revision: 1,
						digest: aidash_domain::semantic::indexing::content_digest(&text),
					},
					true,
				)
			}
			Candidate::Message(id) => {
				let mut disclosure = super::super::disclosure::Disclosure { lease: &mut lease };
				let message =
					disclosure
						.message(id, thread)
						.await?
						.ok_or(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						))?;
				if !disclosure.message_visible(&message).await? {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					));
				}
				if message.completion.is_some() {
					let text = super::super::learning::deliverable_text(&message)?;
					(
						Evidence::Deliverable {
							id,
							revision: 1,
							digest: aidash_domain::semantic::indexing::content_digest(&text),
						},
						false,
					)
				} else {
					let priority = asks_to_remember(&message.content)
						|| super::super::memory_reads::is_correction(&mut lease, thread, id, 32)
							.await?;
					(
						Evidence::Message {
							id,
							revision: 1,
							digest: aidash_domain::semantic::indexing::content_digest(
								&message.content,
							),
						},
						priority,
					)
				}
			}
			Candidate::File(file) => (Evidence::DriveFile { file }, false),
		};
		let enqueue_deadline = SettlementDeadline::from_policy(SETTLE_POLICY);
		lock_thread_with_deadline(
			&mut lease,
			Some(&enqueue_deadline),
			"engine_job_managed_enqueue",
			thread,
			true,
		)
		.await?;
		repository::bank_id(&mut lease, &bank, true).await?;
		crate::semantic::native_memory::scope(store, &mut lease, &bank, "memory.write").await?;
		let policy =
			crate::semantic::native_memory::policy(&mut lease, &bank.tenant, &provider).await?;
		// Lock and re-verify the enrollment (2950) after Threads (1560),
		// and source locks, before enqueue (3070).
		let verified = {
			let access = lease.require_access()?;
			super::super::memory_enrollment::read_for_dispatch(access, node).await?
		};
		if verified.revision != duty.revision || verified.duty.unwrap_or_default() != duty.duty {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		let episode = episodes::describe(&mut lease, &bank, None, Some(&source)).await?;
		if !episode.pending(&mut lease, &bank, Some(&source)).await? {
			return Ok(());
		}
		let source_key = episode_key(&source, &episode)?;
		let job_seed = crate::semantic::native_memory::request_id(
			thread,
			&format!("source:{source_key}:{}:{}", duty.duty, duty.revision),
		)?;
		if already_queued(&mut lease, &bank, &source_key).await? {
			return Ok(());
		}
		let text = super::super::learning::versioned_text(
			prepared,
			&mut lease,
			&bank,
			&source,
			MAX_VERSIONED_SOURCE_BYTES,
		)
		.await?;
		let partition = text
			.as_deref()
			.and_then(|text| OffloadVersion::from_text(text, policy.bounds.max_input_bytes));
		let count = partition.as_ref().map_or(1, OffloadVersion::part_count);
		for &(id, part) in part_jobs(job_seed, count)?.iter() {
			enqueue_with_deadline(
				&mut lease,
				&bank,
				&provider,
				&policy,
				id,
				Input::VersionedSource {
					episode: Some(episode.clone()),
					duty: duty.clone(),
					source: source.clone(),
					source_key: source_key.clone(),
					part,
					partition: partition.clone(),
					priority,
				},
				aidash_domain::memory::pipeline::EngineState::Pending,
				None,
				Some(&enqueue_deadline),
			)
			.await?;
		}
		Ok(())
	})
	.await
}

/// A second Requester may take over after a blocked attempt. Prior work covers
/// a source only when every immutable part completed without dropped facts.
async fn already_queued(lease: &mut Lease<'_>, bank: &Bank, key: &str) -> Result<bool> {
	use reinhardt::query::{BinOper, types::PgBinOper};
	use std::collections::{BTreeMap, BTreeSet};
	let bank_id = repository::require_bank_id(lease, bank).await?;
	let rows = native::query(
		&Query::select()
			.columns(["input", "state", "dropped_facts"].map(Alias::new))
			.from(Alias::new("memory_engine_jobs"))
			.and_where(Expr::col("bank_id").eq(Expr::value(bank_id)))
			.and_where(Expr::col("kind").eq("learn"))
			.and_where(
				Expr::col("input")
					.binary(
						BinOper::PgOperator(PgBinOper::JsonGetAsText),
						Expr::value("source_key"),
					)
					.eq(key),
			)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **lease.tx())
	.await?;
	let mut batches = BTreeMap::<(Uuid, i64), (Option<OffloadVersion>, BTreeSet<usize>)>::new();
	for row in rows {
		let state: aidash_domain::memory::pipeline::EngineState = row.try_get("state")?;
		if state.in_progress() {
			return Ok(true);
		}
		if state != aidash_domain::memory::pipeline::EngineState::Complete
			|| row.try_get::<i32>("dropped_facts")? != 0
		{
			continue;
		}
		if let Input::VersionedSource {
			duty,
			part,
			partition,
			..
		} = row.try_get("input")?
		{
			let (version, parts) = batches
				.entry((duty.duty, duty.revision))
				.or_insert_with(|| (partition.clone(), BTreeSet::new()));
			if *version != partition
				|| part >= partition.as_ref().map_or(1, OffloadVersion::part_count)
			{
				return Err(Error::Conflict("versioned source coverage changed".into()));
			}
			parts.insert(part);
		}
	}
	Ok(batches.values().any(|(partition, parts)| {
		parts.len() == partition.as_ref().map_or(1, OffloadVersion::part_count)
	}))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use crate::database::fixture::{AccessFixture as _, PoolFixture as _};

	#[rstest::rstest]
	#[tokio::test]
	async fn managed_parts_lock_by_job_id_and_keep_their_source_indices(
		#[future] database: DatabaseFixture,
	) {
		let db = database.await;
		db.tenant("acme").await;
		let store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			aidash_domain::nodes::DeploymentId::parse("aidash://managed-parts").unwrap(),
		)
		.await
		.unwrap();
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let mut tx = store.pool.begin(&scope).await.unwrap();
		let seed = Uuid::nil();
		let id = |part| {
			crate::semantic::native_memory::request_id(seed, &format!("part:{part}")).unwrap()
		};
		assert!(id(0) > id(1));
		let single = part_jobs(seed, 1).unwrap();
		assert_eq!(single.as_slice(), &[(id(0), 0)]);
		let jobs = part_jobs(seed, 3).unwrap();
		assert_eq!(jobs.as_slice(), &[(id(2), 2), (id(1), 1), (id(0), 0)]);
		for &(job, _) in jobs.iter() {
			let row =
				lock_job_with_deadline(tx.as_mut(), None, "engine_job_enqueue", job, None, None)
					.await
					.unwrap();
			assert!(row.is_none());
		}
		tx.rollback().await.unwrap();
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn publication_incremental_learning_resumes_after_a_late_message_commit(
		#[future] database: DatabaseFixture,
	) {
		let db = database.await;
		db.tenant("acme").await;
		let store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			aidash_domain::nodes::DeploymentId::parse("aidash://learning-cursor").unwrap(),
		)
		.await
		.unwrap();
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let first = store.create_thread(&scope, "alice", "First").await.unwrap();
		let second = store
			.create_thread(&scope, "alice", "Second")
			.await
			.unwrap();
		assert_eq!(first.node, second.node);
		let mut tx = store.pool.begin_elsewhere(&scope).await.unwrap();
		let early = store
			.message_in(&mut tx, first.id, "alice", "Remember A", Some("key-a"))
			.await
			.unwrap();
		let fast = tokio::time::timeout(
			std::time::Duration::from_secs(3),
			store.message_record(&scope, second.id, "alice", "Remember B", Some("key-b")),
		)
		.await
		.expect("uncommitted message held the sequence")
		.unwrap();

		let read = async |cursor: Option<i64>, thread: Uuid, message: Uuid| {
			let mut access = Access::begin_subject(&store, "acme", "alice", false)
				.await
				.unwrap();
			let mut sources = Vec::new();
			let next = changes(&mut access, &first.node, cursor, &mut sources)
				.await
				.unwrap();
			access.finish(Ok(())).await.unwrap();
			assert!(
				matches!(sources.as_slice(), [(id, Candidate::Message(m))] if *id == thread && *m == message)
			);
			let rows = crate::database::test_root(async |outside| {
				store
					.events(outside, &scope, cursor.unwrap(), Some(thread), 100)
					.await
			})
			.await
			.unwrap();
			let published = rows
				.iter()
				.find(|event| {
					event.kind == "message.created" && event.data["id"] == message.to_string()
				})
				.unwrap();
			assert_eq!(next, Some(published.sequence));
			assert!(next > cursor);
			next
		};
		let cursor = read(Some(0), second.id, fast.id).await;
		tx.commit().await.unwrap();
		let cursor = read(cursor, first.id, early.id).await;
		let mut access = Access::begin_subject(&store, "acme", "alice", false)
			.await
			.unwrap();
		let mut sources = Vec::new();
		assert_eq!(
			changes(&mut access, &first.node, cursor, &mut sources)
				.await
				.unwrap(),
			cursor
		);
		assert!(sources.is_empty());
		access.finish(Ok(())).await.unwrap();
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn already_queued_succeeds_after_bank_id_creates_the_shared_bank(
		#[future] database: DatabaseFixture,
	) {
		let db = database.await;
		db.tenant("acme").await;
		let store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			aidash_domain::nodes::DeploymentId::parse("aidash://managed-bank").unwrap(),
		)
		.await
		.unwrap();
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let thread = store
			.create_thread(&scope, "alice", "Fresh thread")
			.await
			.unwrap();
		let bank = Bank {
			home: store.deployment.node(thread.node.clone()).to_string(),
			tenant: "acme".into(),
			thread: thread.id,
			participant: None,
		};
		let mut access = Access::begin_subject(&store, "acme", "alice", false)
			.await
			.unwrap();
		let mut lease = Lease::Inherited(&mut access);
		repository::lock_thread(&mut lease, thread.id, true)
			.await
			.unwrap();
		assert!(matches!(
			already_queued(&mut lease, &bank, "source:fresh").await,
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible
			))
		));
		repository::bank_id(&mut lease, &bank, true).await.unwrap();
		assert!(
			!already_queued(&mut lease, &bank, "source:fresh")
				.await
				.unwrap()
		);
		access.finish(Ok(())).await.unwrap();
	}
}
