//! Cross-Thread message search within one conducted Card. Every disclosed hit
//! records its source on the calling Run under its current subject chain.
use crate::{Result, authorization::access::Access, database::native};
use aidash_domain::{Message, Run, threads::references::Reference};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) async fn scope(access: &mut Access, run: &Run) -> Result<Vec<Uuid>> {
	let row = native::query(
		&Query::select()
			.columns(["card_thread_id", "conducted"].map(Alias::new))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(run.thread_id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?;
	let Some(row) = row else {
		return Ok(vec![]);
	};
	let parent: Option<Uuid> = row.try_get("card_thread_id")?;
	let root = match parent {
		Some(root) => root,
		None if row.try_get::<bool>("conducted")? => run.thread_id,
		None => return Ok(vec![]),
	};
	let references: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("reference_snapshots"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(root)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await?;
	let children: Vec<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("card_thread_id").eq(Expr::value(root)))
			.and_where(Expr::col("deleted_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **access.tx)
	.await?;
	let refs: Vec<Reference> = references
		.map(serde_json::from_value)
		.transpose()?
		.unwrap_or_default();
	Ok(children
		.into_iter()
		.chain([root])
		.chain(refs.into_iter().map(|r| r.thread_id))
		.filter(|id| *id != run.thread_id)
		.collect())
}

pub(crate) async fn search(
	access: &mut Access,
	run: &Run,
	input: &Value,
) -> Result<Option<Vec<Value>>> {
	let ids = scope(access, run).await?;
	let Some(query) = input["query"].as_str().filter(|s| !s.trim().is_empty()) else {
		return Ok(None);
	};
	if ids.is_empty() {
		return Ok(None);
	}
	let old = access.context.clone();
	access.context["subnode_read_threads"] = json!(ids);
	let result = read_hits(access, run, input, query, ids).await;
	access.context = old;
	result.map(Some)
}

async fn read_hits(
	access: &mut Access,
	run: &Run,
	input: &Value,
	query: &str,
	ids: Vec<Uuid>,
) -> Result<Vec<Value>> {
	let limit = input["limit"].as_u64().unwrap_or(5).clamp(1, 20) as usize;
	let mut readable = vec![];
	for id in ids {
		let thread = match access.thread(id).await {
			Ok(thread) => thread,
			Err(
				crate::Error::NotFound(_)
				| crate::Error::Forbidden
				| crate::Error::ForbiddenBecause(_),
			) => continue,
			Err(error) => return Err(error),
		};
		if access.decide(&thread, "thread.read").await?
			&& access.decide(&thread, "semantic.search").await?
		{
			readable.push(id);
		}
	}
	if readable.is_empty() {
		return Ok(vec![]);
	}
	let rows: Vec<Message> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("messages"))
			.and_where(Expr::col("thread_id").is_in(readable.into_iter().map(Expr::value)))
			.and_where(reinhardt::query::SimpleExpr::CustomWithExpr(
				"strpos(lower(content), lower(?)) > 0".into(),
				vec![Expr::value(query).into()],
			))
			.order_by(Alias::new("created_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.limit(100)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	use aidash_domain::provenance::{Content, ContentKind, shows};
	let ledger =
		crate::apps::identity::services::run_inputs::ledger(&mut **access.tx, run.id).await?;
	let mut hits = vec![];
	for message in rows {
		if shows(&ledger, &Content::new(ContentKind::Message, message.id))
			&& access.message_visible(&message).await?
		{
			crate::apps::identity::models::AuthorizationRunRead::record_sources(
				&mut **access.tx,
				run.id,
				message.thread_id,
				&[("message".into(), message.id)],
			)
			.await?;
			hits.push(json!({"thread_id":message.thread_id,"message_id":message.id,"content":message.content.chars().take(512).collect::<String>()}));
			if hits.len() == limit {
				break;
			}
		}
	}
	Ok(hits)
}
