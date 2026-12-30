//! Single writer of `authorization_publications`, `authorization_run_inputs`, and
//! `authorization_run_outputs` (ADR 0221).
use crate::{
	Error, Result,
	apps::identity::models::{
		AuthorizationPublication, AuthorizationRunInput, AuthorizationRunOutput,
	},
	database::scope::parent_tenant,
};
use aidash_domain::provenance::{
	self, Audience, Content, ContentKind, InputEdge, Ledger, Publication, Walk,
};
use chrono::Utc;
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model, QueryRow, execution::convert_values};
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, IntoValue, JoinType, OnConflict, Order,
	PostgresQueryBuilder, Query, QueryStatementBuilder, TableRef,
};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

const TERMINAL_PHASES: [&str; 3] = ["COMPLETED", "FAILED", "CANCELLED"];

fn audience_scope_and_id(audience: Audience) -> (&'static str, Uuid) {
	match audience {
		Audience::Run(id) => ("run", id),
		Audience::Item(id) => ("item", id),
		Audience::Subnode(id) => ("subnode", id),
		Audience::Thread(id) => ("thread", id),
	}
}

fn parse_audience(scope: &str, id: Uuid) -> Result<Audience> {
	match scope {
		"run" => Ok(Audience::Run(id)),
		"item" => Ok(Audience::Item(id)),
		"subnode" => Ok(Audience::Subnode(id)),
		"thread" => Ok(Audience::Thread(id)),
		other => Err(Error::Internal(format!("unknown audience scope: {other}"))),
	}
}

fn walk_str(walk: Walk) -> &'static str {
	match walk {
		Walk::Producer => "producer",
		Walk::Cut => "cut",
	}
}

fn parse_walk(walk: &str) -> Result<Walk> {
	match walk {
		"producer" => Ok(Walk::Producer),
		"cut" => Ok(Walk::Cut),
		other => Err(Error::Internal(format!("unknown run input walk: {other}"))),
	}
}

fn parse_content_kind(kind: &str) -> Result<ContentKind> {
	ContentKind::parse(kind).ok_or_else(|| Error::Internal(format!("unknown content kind: {kind}")))
}

async fn insert_edges(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	edges: Vec<(InputEdge, Uuid)>,
) -> Result<()> {
	let mut merged: BTreeMap<(Uuid, Content), (Walk, Uuid)> = BTreeMap::new();
	for (edge, thread_id) in edges {
		merged
			.entry((edge.run, edge.content))
			.and_modify(|(walk, _)| {
				if edge.walk == Walk::Producer {
					*walk = Walk::Producer;
				}
			})
			.or_insert((edge.walk, thread_id));
	}

	let now = Utc::now();
	let mut producer_rows = Vec::new();
	let mut cut_rows = Vec::new();
	for ((run, content), (walk, thread_id)) in merged {
		let entry = (run, content, thread_id, walk);
		match walk {
			Walk::Producer => producer_rows.push(entry),
			Walk::Cut => cut_rows.push(entry),
		}
	}

	for (rows, update_walk) in [(producer_rows, true), (cut_rows, false)] {
		for chunk in rows.chunks(256) {
			let mut query = Query::insert();
			query.into_table(Alias::new(AuthorizationRunInput::table_name()));
			query.columns(
				[
					"run_id",
					"resource_kind",
					"resource_id",
					"tenant",
					"thread_id",
					"walk",
					"created_at",
				]
				.map(Alias::new),
			);
			let conflict = OnConflict::columns(["run_id", "resource_kind", "resource_id"]);
			let conflict = if update_walk {
				conflict.update_columns([Alias::new("walk")])
			} else {
				conflict.do_nothing()
			};
			query.on_conflict(conflict);
			for &(run, content, thread_id, walk) in chunk {
				query.values_panic([
					IntoValue::into_value(run),
					IntoValue::into_value(content.kind.as_str()),
					IntoValue::into_value(content.id),
					IntoValue::into_value(tenant),
					IntoValue::into_value(thread_id),
					IntoValue::into_value(walk_str(walk)),
					IntoValue::into_value(now),
				]);
			}
			let (sql, values) = query.build(PostgresQueryBuilder);
			tx.execute(&sql, convert_values(values)).await?;
		}
	}
	Ok(())
}

async fn insert_output_row(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run: Uuid,
	thread: Uuid,
	kind: &str,
	id: Uuid,
) -> Result<()> {
	let (sql, values) = Query::insert()
		.into_table(Alias::new(AuthorizationRunOutput::table_name()))
		.columns(
			[
				"run_id",
				"thread_id",
				"resource_kind",
				"resource_id",
				"tenant",
			]
			.map(Alias::new),
		)
		.values_expr(vec![
			Expr::value(run).into(),
			Expr::value(thread).into(),
			Expr::value(kind).into(),
			Expr::value(id).into(),
			Expr::value(tenant).into(),
		])
		.expect("one value per column")
		.on_conflict(
			OnConflict::columns(["run_id", "resource_kind", "resource_id"])
				.do_nothing()
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

/// Legacy `delegated_task` output marker kept for `unfinished_owned_tasks` while callers migrate.
pub(crate) async fn record_delegated_task_output(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	thread: Uuid,
	task: Uuid,
) -> Result<()> {
	let tenant = parent_tenant(tx, "threads", "id", thread).await?;
	insert_output_row(tx, &tenant, run, thread, "delegated_task", task).await
}

/// Both local and transactional mutations follow the same handoff rule.
pub(crate) async fn publish_output(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	thread: Uuid,
	kind: &str,
	id: Uuid,
	audience: Audience,
) -> Result<()> {
	let delegated = kind == "delegated_task";
	let content_kind = if delegated {
		ContentKind::Task
	} else {
		ContentKind::parse(kind)
			.ok_or_else(|| Error::Invalid(format!("unknown output kind: {kind}")))?
	};
	// Membership alone is not a creator handoff (ADR 0110). An Item
	// narrows delivery without changing who created the Subnode.
	let subnode_handoff = if content_kind == ContentKind::Task
		&& matches!(audience, Audience::Subnode(_) | Audience::Item(_))
	{
		let mut owner = Query::select();
		owner
			.column("creator_run_id")
			.from("subnodes")
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)));
		if let Audience::Subnode(subnode) = audience {
			owner.and_where(Expr::col("id").eq(Expr::value(subnode)));
		}
		let creator: Option<Uuid> =
			crate::database::native::query_scalar(&owner.to_string(PostgresQueryBuilder))
				.scalar_optional(&mut *tx)
				.await?;
		creator == Some(run)
	} else {
		false
	};
	publish(
		&mut *tx,
		thread,
		&Publication {
			content: Content::new(content_kind, id),
			producer: Some(run),
			audience,
			subnode_handoff,
		},
	)
	.await?;
	if delegated {
		record_delegated_task_output(&mut *tx, run, thread, id).await?;
	}
	Ok(())
}

/// Persist one batch in the caller's transaction. Large Drive searches must
/// not require a round trip per file.
async fn insert_publications(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
	publications: &[Publication],
) -> Result<()> {
	insert_with_relays(tx, tenant, thread, publications, &[], None).await?;
	Ok(())
}

/// Only the requested content can confirm a new producer. An accompanying
/// workspace event stream can be inserted even when the content already exists.
async fn insert_with_relays(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
	publications: &[Publication],
	relays: &[Uuid],
	confirm: Option<(Content, Uuid)>,
) -> Result<bool> {
	let now = Utc::now();
	let mut confirmed = false;
	for chunk in publications.chunks(256) {
		// orm-query-exception: ON CONFLICT DO NOTHING with conditional RETURNING.
		let mut query = Query::insert();
		query
			.into_table(Alias::new(AuthorizationPublication::table_name()))
			.columns(
				[
					"resource_kind",
					"resource_id",
					"tenant",
					"thread_id",
					"producer_run_id",
					"relay_runs",
					"audience_scope",
					"audience_id",
					"subnode_handoff",
					"created_at",
				]
				.map(Alias::new),
			)
			.on_conflict(
				OnConflict::columns(["resource_kind", "resource_id"])
					.do_nothing()
					.to_owned(),
			);
		for publication in chunk {
			let (scope, audience) = audience_scope_and_id(publication.audience);
			query.values_panic([
				IntoValue::into_value(publication.content.kind.as_str()),
				IntoValue::into_value(publication.content.id),
				IntoValue::into_value(tenant),
				IntoValue::into_value(thread),
				IntoValue::into_value(publication.producer),
				IntoValue::into_value(
					(publication.content.kind == ContentKind::Message && !relays.is_empty())
						.then(|| serde_json::json!(relays)),
				),
				IntoValue::into_value(scope),
				IntoValue::into_value(audience),
				IntoValue::into_value(publication.subnode_handoff),
				IntoValue::into_value(now),
			]);
		}
		if let Some((content, producer)) = confirm {
			query.returning(["resource_kind", "resource_id", "producer_run_id"].map(Alias::new));
			let (sql, values) = query.build(PostgresQueryBuilder);
			let rows = tx.fetch_all(&sql, convert_values(values)).await?;
			confirmed |= rows.into_iter().any(|row| {
				let row = QueryRow::from_backend_row(row);
				row.get::<String>("resource_kind").as_deref() == Some(content.kind.as_str())
					&& row.get::<Uuid>("resource_id") == Some(content.id)
					&& row.get::<Uuid>("producer_run_id") == Some(producer)
			});
		} else {
			let (sql, values) = query.build(PostgresQueryBuilder);
			tx.execute(&sql, convert_values(values)).await?;
		}
	}
	Ok(confirmed)
}

/// The Drive adapter has already authorized the immutable entries. Their
/// version producers are checked by the Drive source policy on every walk.
pub(crate) async fn publish_drive_files(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
	run: Uuid,
	entries: &[Uuid],
) -> Result<()> {
	let publications: Vec<_> = entries
		.iter()
		.map(|&id| Publication {
			content: Content::new(ContentKind::DriveFile, id),
			producer: None,
			audience: Audience::Run(run),
			subnode_handoff: false,
		})
		.collect();
	insert_publications(tx, tenant, thread, &publications).await?;
	let members = BTreeSet::new();
	let edges = publications
		.iter()
		.flat_map(|p| provenance::deliver(p, &members))
		.map(|edge| (edge, thread))
		.collect();
	insert_edges(tx, tenant, edges).await
}

/// Record a Run disclosed by an authorized findings, evidence or journal lookup.
/// A Run resource points to its own journal, independently of who disclosed it.
pub(crate) async fn record_run_read(
	tx: &mut dyn TransactionExecutor,
	reader: Uuid,
	thread: Uuid,
	source: Uuid,
) -> Result<()> {
	publish(
		tx,
		thread,
		&Publication {
			content: Content::new(ContentKind::Run, source),
			producer: None,
			audience: Audience::Run(reader),
			subnode_handoff: false,
		},
	)
	.await?;
	crate::apps::identity::models::AuthorizationRunRead::record_sources(
		tx,
		reader,
		thread,
		&[("run".into(), source)],
	)
	.await
}

/// Deliver the records of `thread` that `reader` was just shown under its own
/// authority, and record that it depends on them. A read that is only recorded
/// never counts as delivered, and hides what the Run makes of it (ADR 0221).
pub(crate) async fn record_reads(
	tx: &mut dyn TransactionExecutor,
	reader: Uuid,
	thread: Uuid,
	contents: &[Content],
) -> Result<()> {
	if contents.is_empty() {
		return Ok(());
	}
	let tenant = parent_tenant(tx, "threads", "id", thread).await?;
	let publications: Vec<_> = contents
		.iter()
		.map(|&content| Publication {
			content,
			producer: None,
			audience: Audience::Run(reader),
			subnode_handoff: false,
		})
		.collect();
	insert_publications(tx, &tenant, thread, &publications).await?;
	let edges = publications
		.iter()
		.flat_map(|publication| provenance::deliver(publication, &BTreeSet::new()))
		.map(|edge| (edge, thread))
		.collect();
	insert_edges(tx, &tenant, edges).await?;
	let sources: Vec<_> = contents
		.iter()
		.map(|content| (content.kind.as_str().to_owned(), content.id))
		.collect();
	crate::apps::identity::models::AuthorizationRunRead::record_sources(
		tx, reader, thread, &sources,
	)
	.await
}

/// The stream has no single producer. Its events are filtered by each
/// record's own delivery and by thread.events before disclosure.
fn event_stream(thread: Uuid) -> Publication {
	Publication {
		content: Content::new(ContentKind::WorkspaceEvents, thread),
		audience: Audience::Thread(thread),
		producer: None,
		subnode_handoff: false,
	}
}

/// Publish content and its Run Inputs in the caller's transaction.
pub(crate) async fn publish(
	tx: &mut dyn TransactionExecutor,
	thread: Uuid,
	publication: &Publication,
) -> Result<Vec<InputEdge>> {
	let tenant = parent_tenant(tx, "threads", "id", thread).await?;
	publish_in_tenant(tx, &tenant, thread, publication, true, &[]).await
}

/// Publish a newly inserted Message or one of its remote attachments.
/// A system message combining several Runs is no individual Run's own output.
/// Every recipient must walk all contributors, including on later admission.
pub(crate) async fn publish_message_input(
	tx: &mut dyn TransactionExecutor,
	message_thread: &crate::apps::workspaces::models::MessageThread,
	publication: &Publication,
	relays: &[Uuid],
) -> Result<Vec<InputEdge>> {
	let (tenant, thread) = message_thread.owner();
	publish_in_tenant(tx, tenant, thread, publication, true, relays).await
}

/// A peer Task and Thread live at Home. Only the admitted Run and its Tenant
/// are local, even if a local Thread happens to have the same UUID.
pub(crate) async fn publish_peer_task(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run: Uuid,
	thread: Uuid,
	task: Uuid,
) -> Result<()> {
	publish_in_tenant(
		tx,
		tenant,
		thread,
		&Publication {
			content: Content::new(ContentKind::Task, task),
			producer: None,
			audience: Audience::Run(run),
			subnode_handoff: false,
		},
		false,
		&[],
	)
	.await?;
	// Only Run-addressed history can belong to a peer admission. Its Thread is
	// at Home, so no local workspace event stream is replayed for it.
	admit_history(tx, run, &BTreeSet::from([Audience::Run(run)]), false).await?;
	Ok(())
}

// Transaction scoped, independent of the compatible locks on threads.
// Acquire before publication inserts and before the admission history snapshot.
// A pass that tells several Runs reaches a later Thread after an inbox head.
pub(crate) async fn guard_thread(tx: &mut dyn TransactionExecutor, thread: Uuid) -> Result<()> {
	let key = format!("aidash:thread-audience:{thread}");
	crate::database::lock_order::queries::advisory_xact_late(
		tx,
		crate::database::lock_order::LockResource::AdvisoryRunInput,
		crate::database::lock_order::LockKey::Uuid(thread),
		vec![reinhardt::query::SimpleExpr::FunctionCall(
			reinhardt::query::IntoIden::into_iden("hashtextextended"),
			vec![Expr::value(key).into(), Expr::value(71_500_221_i64).into()],
		)],
	)
	.await
}

async fn publish_in_tenant(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
	publication: &Publication,
	local_thread: bool,
	relays: &[Uuid],
) -> Result<Vec<InputEdge>> {
	let stream = (local_thread
		&& matches!(
			publication.content.kind,
			ContentKind::Message | ContentKind::Task
		))
	.then(|| event_stream(thread));
	if let Audience::Thread(id) = publication.audience {
		guard_thread(tx, id).await?;
	} else if stream.is_some() {
		guard_thread(tx, thread).await?;
	}
	let confirm = publication
		.producer
		.map(|producer| (publication.content, producer));
	let producer_inserted = if let Some(ref events) = stream {
		insert_with_relays(
			tx,
			tenant,
			thread,
			&[publication.clone(), events.clone()],
			relays,
			confirm,
		)
		.await?
	} else {
		insert_with_relays(
			tx,
			tenant,
			thread,
			std::slice::from_ref(publication),
			relays,
			confirm,
		)
		.await?
	};
	if !local_thread {
		require_peer_publication(tx, tenant, thread, publication.content).await?;
	}
	let members = audience_members(tx, publication.audience).await?;
	let edges = provenance::deliver(publication, &members);
	let mut edge_rows: Vec<_> = edges.iter().copied().map(|edge| (edge, thread)).collect();
	if let Some(events) = stream {
		// Include the producer when it is a member: it owns the record but
		// still needs the system's stream to see its event.
		edge_rows.extend(
			provenance::deliver(&events, &members)
				.into_iter()
				.map(|edge| (edge, thread)),
		);
	}
	insert_edges(tx, tenant, edge_rows).await?;

	// The first publication names the producer. A later publication of the same record by
	// another Run delivers it but never makes it that Run's own output (ADR 0221).
	if let Some(producer) = publication.producer
		&& (producer_inserted || stored_producer(tx, publication.content).await? == Some(producer))
	{
		insert_output_row(
			tx,
			tenant,
			producer,
			thread,
			publication.content.kind.as_str(),
			publication.content.id,
		)
		.await?;
	}
	Ok(edges)
}

/// A peer names the Task ID, and `authorization_publications` keys it across
/// Tenants. A conflicting row that this Tenant cannot see, or that belongs to
/// another Tenant or Thread, refuses the admission instead of delivering
/// another record's ID to the admitted Run.
async fn require_peer_publication(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
	content: Content,
) -> Result<()> {
	let (sql, values) = Query::select()
		.column(Alias::new("tenant"))
		.column(Alias::new("thread_id"))
		.from(Alias::new(AuthorizationPublication::table_name()))
		.and_where(Expr::col("resource_kind").eq(Expr::value(content.kind.as_str())))
		.and_where(Expr::col("resource_id").eq(Expr::value(content.id)))
		.build(PostgresQueryBuilder);
	let owner = tx
		.fetch_optional(&sql, convert_values(values))
		.await?
		.map(|row| {
			let row = QueryRow::from_backend_row(row);
			(row.get::<String>("tenant"), row.get::<Uuid>("thread_id"))
		});
	match owner {
		Some((Some(owner_tenant), Some(owner_thread)))
			if owner_tenant == tenant && owner_thread == thread =>
		{
			Ok(())
		}
		_ => Err(Error::Conflict(format!(
			"{} {} is published elsewhere",
			content.kind.as_str(),
			content.id
		))),
	}
}

/// How `content` was published, or `None` when it never was.
pub(crate) async fn published(
	tx: &mut dyn TransactionExecutor,
	content: Content,
) -> Result<Option<(Publication, Vec<Uuid>)>> {
	// orm-query-exception: projects publication audience and relay_runs over dyn TransactionExecutor.
	let (sql, values) = Query::select()
		.columns(
			[
				"producer_run_id",
				"relay_runs",
				"audience_scope",
				"audience_id",
				"subnode_handoff",
			]
			.map(Alias::new),
		)
		.from(Alias::new(AuthorizationPublication::table_name()))
		.and_where(Expr::col("resource_kind").eq(Expr::value(content.kind.as_str())))
		.and_where(Expr::col("resource_id").eq(Expr::value(content.id)))
		.build(PostgresQueryBuilder);
	let Some(row) = tx.fetch_optional(&sql, convert_values(values)).await? else {
		return Ok(None);
	};
	let scope: String = row.get("audience_scope").map_err(FrameworkError::from)?;
	let audience: Uuid = row.get("audience_id").map_err(FrameworkError::from)?;
	let subnode_handoff: bool = row.get("subnode_handoff").map_err(FrameworkError::from)?;
	let relays =
		crate::apps::identity::repositories::node_registrations::optional_json::<Vec<Uuid>>(
			&row,
			"relay_runs",
		)?
		.unwrap_or_default();
	let producer = match row.data.get("producer_run_id") {
		None | Some(reinhardt::db::backends::QueryValue::Null) => None,
		Some(_) => Some(
			row.get::<Uuid>("producer_run_id")
				.map_err(FrameworkError::from)?,
		),
	};
	Ok(Some((
		Publication {
			content,
			producer,
			audience: parse_audience(&scope, audience)?,
			subnode_handoff,
		},
		relays,
	)))
}

async fn stored_producer(
	tx: &mut dyn TransactionExecutor,
	content: Content,
) -> Result<Option<Uuid>> {
	let (sql, values) = Query::select()
		.column(Alias::new("producer_run_id"))
		.from(Alias::new(AuthorizationPublication::table_name()))
		.and_where(Expr::col("resource_kind").eq(Expr::value(content.kind.as_str())))
		.and_where(Expr::col("resource_id").eq(Expr::value(content.id)))
		.build(PostgresQueryBuilder);
	let Some(row) = tx.fetch_optional(&sql, convert_values(values)).await? else {
		return Ok(None);
	};
	Ok(QueryRow::from_backend_row(row).get("producer_run_id"))
}

/// At Run admission and whenever a Run joins an Audience. Reads `authorization_publications`
/// for those audiences and inserts what `provenance::admit` returns.
pub(crate) async fn admit(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	audiences: &BTreeSet<Audience>,
) -> Result<Vec<InputEdge>> {
	admit_history(tx, run, audiences, true).await
}

/// `local_threads` is false only for a peer admission, whose publications
/// name Home Threads that this Node does not hold.
async fn admit_history(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	audiences: &BTreeSet<Audience>,
	local_threads: bool,
) -> Result<Vec<InputEdge>> {
	if audiences.is_empty() {
		return Ok(Vec::new());
	}
	let tenant = parent_tenant(tx, "task_executions", "id", run).await?;
	for &audience in audiences {
		if let Audience::Thread(id) = audience {
			guard_thread(tx, id).await?;
		}
	}
	let mut any_audience = Condition::any();
	for &audience in audiences {
		let (scope, id) = audience_scope_and_id(audience);
		any_audience = any_audience.add(
			Condition::all()
				.add(Expr::col("audience_scope").eq(Expr::value(scope)))
				.add(Expr::col("audience_id").eq(Expr::value(id))),
		);
	}
	let (sql, values) = Query::select()
		.columns(
			[
				"resource_kind",
				"resource_id",
				"thread_id",
				"producer_run_id",
				"audience_scope",
				"audience_id",
				"subnode_handoff",
			]
			.map(Alias::new),
		)
		.from(Alias::new(AuthorizationPublication::table_name()))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant.as_str())))
		.cond_where(any_audience)
		.order_by(Alias::new("created_at"), Order::Asc)
		.order_by(Alias::new("resource_kind"), Order::Asc)
		.order_by(Alias::new("resource_id"), Order::Asc)
		.build(PostgresQueryBuilder);
	let rows = tx.fetch_all(&sql, convert_values(values)).await?;

	let mut history = Vec::with_capacity(rows.len());
	let mut threads_by_content = BTreeMap::new();
	for row in rows {
		let kind_str: String = row.get("resource_kind").map_err(FrameworkError::from)?;
		let kind = parse_content_kind(&kind_str)?;
		let resource_id: Uuid = row.get("resource_id").map_err(FrameworkError::from)?;
		let thread_id: Uuid = row.get("thread_id").map_err(FrameworkError::from)?;
		let scope: String = row.get("audience_scope").map_err(FrameworkError::from)?;
		let audience_id: Uuid = row.get("audience_id").map_err(FrameworkError::from)?;
		let subnode_handoff: bool = row.get("subnode_handoff").map_err(FrameworkError::from)?;
		let producer: Option<Uuid> = QueryRow::from_backend_row(row).get("producer_run_id");
		let content = Content::new(kind, resource_id);
		threads_by_content.insert(content, thread_id);
		history.push(Publication {
			content,
			producer,
			audience: parse_audience(&scope, audience_id)?,
			subnode_handoff,
		});
	}

	let edges = provenance::admit(run, audiences, &history);
	let mut edge_rows: Vec<(InputEdge, Uuid)> = edges
		.iter()
		.filter_map(|edge| {
			threads_by_content
				.get(&edge.content)
				.map(|&thread_id| (*edge, thread_id))
		})
		.collect();
	// An Item or Subnode can deliver a record from a link Thread the
	// recipient did not join directly. Replay its stream as well.
	let streams: BTreeSet<_> = edge_rows
		.iter()
		.filter(|_| local_threads)
		.filter(|(edge, _)| matches!(edge.content.kind, ContentKind::Message | ContentKind::Task))
		.map(|(_, thread)| *thread)
		.collect();
	for thread in streams {
		if !audiences.contains(&Audience::Thread(thread)) {
			edge_rows.extend(
				provenance::deliver(&event_stream(thread), &BTreeSet::from([run]))
					.into_iter()
					.map(|edge| (edge, thread)),
			);
		}
	}
	insert_edges(tx, &tenant, edge_rows).await?;
	Ok(edges)
}

async fn active_runs_in_thread(
	tx: &mut dyn TransactionExecutor,
	thread_id: Uuid,
) -> Result<Vec<Uuid>> {
	let (sql, values) = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("thread_id").eq(Expr::value(thread_id)))
		.and_where(Expr::col("phase").is_not_in(TERMINAL_PHASES))
		.build(PostgresQueryBuilder);
	tx.fetch_all(&sql, convert_values(values))
		.await?
		.into_iter()
		.map(|row| {
			row.get("id")
				.map_err(FrameworkError::from)
				.map_err(Into::into)
		})
		.collect()
}

async fn filter_active_runs(
	tx: &mut dyn TransactionExecutor,
	candidates: &BTreeSet<Uuid>,
) -> Result<Vec<Uuid>> {
	if candidates.is_empty() {
		return Ok(Vec::new());
	}
	let (sql, values) = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("id").is_in(candidates.iter().copied().map(Expr::value)))
		.and_where(Expr::col("phase").is_not_in(TERMINAL_PHASES))
		.build(PostgresQueryBuilder);
	tx.fetch_all(&sql, convert_values(values))
		.await?
		.into_iter()
		.map(|row| {
			row.get("id")
				.map_err(FrameworkError::from)
				.map_err(Into::into)
		})
		.collect()
}

/// Runs in an Audience now:
/// - `Run(r)` -> `{r}`
/// - `Item(i)` -> the Runs of the item's Participants
/// - `Subnode(s)` -> `creator_run_id` + the members' current Runs
/// - `Thread(t)` -> the Runs of the Thread's Participants that are not finished
pub(crate) async fn audience_members(
	tx: &mut dyn TransactionExecutor,
	audience: Audience,
) -> Result<BTreeSet<Uuid>> {
	let mut members = BTreeSet::new();
	match audience {
		Audience::Run(run) => {
			members.insert(run);
		}
		Audience::Item(item_task_id) => {
			let (sql, values) = Query::select()
				.column((Alias::new("r"), Alias::new("id")))
				.from_as(Alias::new("task_executions"), Alias::new("r"))
				.join(
					JoinType::InnerJoin,
					TableRef::table_alias(Alias::new("tasks"), Alias::new("t")),
					Condition::all()
						.add(Expr::col(("t", "id")).equals(("r", "task_id")))
						.add(Expr::col(("t", "tenant")).equals(("r", "tenant"))),
				)
				.and_where(
					Expr::col(("t", "work_queue_item_task_id")).eq(Expr::value(item_task_id)),
				)
				.and_where(Expr::col(("r", "phase")).is_not_in(TERMINAL_PHASES))
				.build(PostgresQueryBuilder);
			for row in tx.fetch_all(&sql, convert_values(values)).await? {
				members.insert(row.get("id").map_err(FrameworkError::from)?);
			}

			let (sql, values) = Query::select()
				.column((Alias::new("th"), Alias::new("id")))
				.column((Alias::new("th"), Alias::new("card_thread_id")))
				.from_as(Alias::new("tasks"), Alias::new("t"))
				.join(
					JoinType::InnerJoin,
					TableRef::table_alias(Alias::new("threads"), Alias::new("th")),
					Condition::all()
						.add(Expr::col(("th", "id")).equals(("t", "thread_id")))
						.add(Expr::col(("th", "tenant")).equals(("t", "tenant"))),
				)
				.and_where(Expr::col(("t", "id")).eq(Expr::value(item_task_id)))
				.build(PostgresQueryBuilder);
			if let Some(row) = tx.fetch_optional(&sql, convert_values(values)).await? {
				let thread_id: Uuid = row.get("id").map_err(FrameworkError::from)?;
				let card_thread: Option<Uuid> =
					QueryRow::from_backend_row(row).get("card_thread_id");
				let journal_thread = card_thread.unwrap_or(thread_id);
				if let Some(saved) =
					super::execution::conductor::journal::read(tx, journal_thread).await?
				{
					for queue in saved.runtime.queues.values() {
						for (item_id, rec) in &queue.state.items {
							if rec.child_task_id == Some(item_task_id)
								&& let Some(exec) = queue.executions.get(item_id)
							{
								for participant in exec.participants.values() {
									if let Some(run_id) = participant.run {
										members.insert(run_id);
									}
								}
							}
						}
					}
				}
			}
		}
		Audience::Subnode(subnode_id) => {
			let (sql, values) = Query::select()
				.columns(["creator_run_id", "thread_id"].map(Alias::new))
				.from(Alias::new("subnodes"))
				.and_where(Expr::col("id").eq(Expr::value(subnode_id)))
				.build(PostgresQueryBuilder);
			if let Some(row) = tx.fetch_optional(&sql, convert_values(values)).await? {
				let creator_run_id: Uuid =
					row.get("creator_run_id").map_err(FrameworkError::from)?;
				let thread_id: Uuid = row.get("thread_id").map_err(FrameworkError::from)?;
				members.insert(creator_run_id);
				members.extend(active_runs_in_thread(tx, thread_id).await?);
			}
		}
		Audience::Thread(thread_id) => {
			members.extend(active_runs_in_thread(tx, thread_id).await?);

			let (sql, values) = Query::select()
				.column(Alias::new("card_thread_id"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").eq(Expr::value(thread_id)))
				.build(PostgresQueryBuilder);
			if let Some(row) = tx.fetch_optional(&sql, convert_values(values)).await?
				&& let Some(card) = QueryRow::from_backend_row(row).get::<Uuid>("card_thread_id")
				&& let Some(saved) = super::execution::conductor::journal::read(tx, card).await?
			{
				let mut link_candidates = BTreeSet::new();
				for spec in &saved.document.threads {
					if saved.runtime.links.get(&spec.id) == Some(&thread_id) {
						for participant in &spec.participants {
							let member = saved
								.runtime
								.members
								.get(participant)
								.or_else(|| saved.runtime.draining_members.get(participant));
							if let Some(run_id) = member.and_then(|m| m.run) {
								link_candidates.insert(run_id);
							}
						}
					}
				}
				members.extend(filter_active_runs(tx, &link_candidates).await?);
			}
		}
	}
	Ok(members)
}

/// The Audiences a Run belongs to now: `Run(self)`, its `Thread`, its `Item` if any,
/// its `Subnode` if any.
pub(crate) async fn audiences_of(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
) -> Result<BTreeSet<Audience>> {
	let mut audiences = BTreeSet::from([Audience::Run(run)]);
	let (sql, values) = Query::select()
		.column((Alias::new("r"), Alias::new("task_id")))
		.column((Alias::new("r"), Alias::new("thread_id")))
		.column((Alias::new("t"), Alias::new("work_queue_item_task_id")))
		.column((Alias::new("th"), Alias::new("card_thread_id")))
		.from_as(Alias::new("task_executions"), Alias::new("r"))
		.join(
			JoinType::InnerJoin,
			TableRef::table_alias(Alias::new("tasks"), Alias::new("t")),
			Condition::all()
				.add(Expr::col(("t", "id")).equals(("r", "task_id")))
				.add(Expr::col(("t", "tenant")).equals(("r", "tenant"))),
		)
		.join(
			JoinType::InnerJoin,
			TableRef::table_alias(Alias::new("threads"), Alias::new("th")),
			Condition::all()
				.add(Expr::col(("th", "id")).equals(("r", "thread_id")))
				.add(Expr::col(("th", "tenant")).equals(("r", "tenant"))),
		)
		.and_where(Expr::col(("r", "id")).eq(Expr::value(run)))
		.build(PostgresQueryBuilder);
	let Some(row) = tx.fetch_optional(&sql, convert_values(values)).await? else {
		return Ok(audiences);
	};
	let task_id: Uuid = row.get("task_id").map_err(FrameworkError::from)?;
	let thread_id: Uuid = row.get("thread_id").map_err(FrameworkError::from)?;
	let parsed_row = QueryRow::from_backend_row(row);
	let item_task_id: Option<Uuid> = parsed_row.get("work_queue_item_task_id");
	let card_thread_id: Option<Uuid> = parsed_row.get("card_thread_id");

	audiences.insert(Audience::Thread(thread_id));
	if let Some(item) = item_task_id {
		audiences.insert(Audience::Item(item));
	}

	let (sql, values) = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("subnodes"))
		.cond_where(
			Condition::any()
				.add(Expr::col("creator_run_id").eq(Expr::value(run)))
				.add(Expr::col("thread_id").eq(Expr::value(thread_id))),
		)
		.build(PostgresQueryBuilder);
	for row in tx.fetch_all(&sql, convert_values(values)).await? {
		audiences.insert(Audience::Subnode(
			row.get("id").map_err(FrameworkError::from)?,
		));
	}

	if let Some(card) = card_thread_id
		&& let Some(saved) = super::execution::conductor::journal::read(tx, card).await?
	{
		let seat_ids: BTreeSet<&str> = saved
			.runtime
			.members
			.iter()
			.chain(saved.runtime.draining_members.iter())
			.filter(|(_, member)| member.run == Some(run) || member.task == task_id)
			.map(|(id, _)| id.as_str())
			.collect();
		if !seat_ids.is_empty() {
			for spec in &saved.document.threads {
				if spec
					.participants
					.iter()
					.any(|participant| seat_ids.contains(participant.as_str()))
					&& let Some(&link_thread_id) = saved.runtime.links.get(&spec.id)
				{
					audiences.insert(Audience::Thread(link_thread_id));
				}
			}
		}
	}

	Ok(audiences)
}

/// Ledger of one Run (Run Inputs + outputs) for `provenance::shows` and the `Recheck` journal.
pub(crate) async fn ledger(tx: &mut dyn TransactionExecutor, run: Uuid) -> Result<Ledger> {
	let (sql, values) = Query::select()
		.columns(["resource_kind", "resource_id", "walk"].map(Alias::new))
		.from(Alias::new(AuthorizationRunInput::table_name()))
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.build(PostgresQueryBuilder);
	let mut inputs: Vec<(String, Uuid, String)> = Vec::new();
	for row in tx.fetch_all(&sql, convert_values(values)).await? {
		inputs.push((
			row.get("resource_kind").map_err(FrameworkError::from)?,
			row.get("resource_id").map_err(FrameworkError::from)?,
			row.get("walk").map_err(FrameworkError::from)?,
		));
	}

	let (sql, values) = Query::select()
		.columns(["resource_kind", "resource_id"].map(Alias::new))
		.from(Alias::new(AuthorizationRunOutput::table_name()))
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.build(PostgresQueryBuilder);
	let mut outputs: Vec<(String, Uuid)> = Vec::new();
	for row in tx.fetch_all(&sql, convert_values(values)).await? {
		outputs.push((
			row.get("resource_kind").map_err(FrameworkError::from)?,
			row.get("resource_id").map_err(FrameworkError::from)?,
		));
	}

	ledger_from_rows(run, inputs, outputs)
}

/// One Run's ledger from its `authorization_run_inputs` rows (kind, id, walk)
/// and `authorization_run_outputs` rows (kind, id). The state page loads these
/// rows for a whole page at once and builds each ledger here.
pub(crate) fn ledger_from_rows(
	run: Uuid,
	inputs: impl IntoIterator<Item = (String, Uuid, String)>,
	outputs: impl IntoIterator<Item = (String, Uuid)>,
) -> Result<Ledger> {
	let mut result = Ledger::default();
	for (kind, id, walk) in inputs {
		result.receive(&InputEdge {
			run,
			content: Content::new(parse_content_kind(&kind)?, id),
			walk: parse_walk(&walk)?,
		});
	}
	for (kind, id) in outputs {
		let kind = if kind == "delegated_task" {
			ContentKind::Task
		} else {
			parse_content_kind(&kind)?
		};
		result.outputs.insert(Content::new(kind, id));
	}
	Ok(result)
}
