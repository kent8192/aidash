//! Current-source reads adapt a leased native transaction to retrieval ports.
use super::mutations::Entries;
use crate::apps::knowledge::services::core::{self as native, service};
use crate::{
	Result as NativeResult,
	database::lock_order::{self, LockKey, LockMode, LockResource},
	store::Store,
};
use aidash_application::{
	Result,
	ports::semantic::{
		embedding::PendingEmbedding, mutations::SemanticEntriesSession,
		retrieval::SemanticRetrievalSession,
	},
};
use aidash_domain::semantic::{
	EmbeddingConfig, Source,
	mutations::{Entry, Index},
	retrieval::Search,
};
use async_trait::async_trait;
use reinhardt::query::{Alias, ColumnRef, Expr, Query, QueryStatementBuilder as _, SimpleExpr};
use uuid::Uuid;

pub(crate) struct Retrieval<'a, 'scope> {
	pub entries: Entries<'a, 'scope>,
	pub store: Store,
}
impl aidash_application::ports::authorization::visibility::RowOutcome for Retrieval<'_, '_> {
	fn begin_row(&mut self) {
		self.entries.lease.begin_row();
	}
	fn row_silence(&self) -> Option<String> {
		self.entries.lease.row_silence()
	}
	fn take_row_silence(&mut self) -> Option<String> {
		self.entries.lease.take_row_silence()
	}
}
#[async_trait]
impl SemanticRetrievalSession for Retrieval<'_, '_> {
	async fn thread(&mut self, thread: Uuid, action: &str) -> Result<()> {
		self.entries.thread(thread, action).await
	}
	async fn index(&mut self, thread: Uuid) -> Result<Index> {
		self.entries.index(thread, false).await
	}
	async fn permits(&mut self, entry: &Entry, action: &str) -> Result<bool> {
		self.entries.permits(entry, action).await
	}
	async fn source(&mut self, thread: Uuid, source: &Source) -> Result<Option<String>> {
		self.entries.source(thread, source).await
	}
	async fn image_pointer(
		&mut self,
		thread: Uuid,
		source: &Source,
	) -> Result<Option<serde_json::Value>> {
		if !matches!(source, Source::AttachmentImage { .. }) {
			return Ok(None);
		}
		super::attachment_images::pointer(self.entries.lease, thread, source)
			.await
			.map_err(Into::into)
	}
	async fn attachment_seen(
		&mut self,
		input: &aidash_domain::semantic::retrieval::AttachmentImageQuery,
	) -> Result<bool> {
		let access = self.entries.lease.require_access()?;
		let run =
			crate::apps::execution::models::RunInput::read_run(&mut **access.tx, input.run_id)
				.await?;
		Ok(aidash_domain::media::selected_attachment(
			&run.context.history,
			input.attachment_id,
			&input.expected_digest,
		)
		.is_some_and(|selection| selection.message_id == input.message_id))
	}
	async fn query_attachment(
		&mut self,
		thread: Uuid,
		input: &aidash_domain::semantic::retrieval::AttachmentImageQuery,
		max_bytes: usize,
	) -> Result<aidash_application::ports::semantic::PlannedImage> {
		let access = self.entries.lease.require_access()?;
		let run =
			crate::apps::execution::models::RunInput::read_run(&mut **access.tx, input.run_id)
				.await?;
		if run.thread_id != thread {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		super::attachment_images::query(self.entries.lease, thread, input, max_bytes)
			.await
			.map_err(Into::into)
	}
	async fn prepare_embed_image(
		&mut self,
		thread: Uuid,
		config: &EmbeddingConfig,
		image: &aidash_application::ports::semantic::IndexImage,
		run: Option<Uuid>,
	) -> Result<Box<dyn PendingEmbedding>> {
		let call = service::prepare_embedding_input(
			&self.store,
			self.entries.lease,
			thread,
			config,
			image.input(),
			crate::generation::embedding::Origin::Query(run),
			None,
		)
		.await?;
		Ok(Box::new(call))
	}
	async fn configured(&mut self, thread: Uuid) -> Result<Option<Index>> {
		let lease = &mut *self.entries.lease;
		let result: NativeResult<Option<native::Index>> = async {
			let mut query = Query::select();
			query
				.expr(SimpleExpr::from(Expr::col(ColumnRef::Asterisk)))
				.from(Alias::new("semantic_indexes"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(thread_id = ?)".to_owned(),
					vec![Expr::value(thread).into()],
				));
			// See `candidates`: the caller's authority can hold later rows.
			let keys = vec![LockKey::Uuid(thread)];
			let behavior = lock_order::late(lease.tx(), LockResource::SemanticIndexes, &keys);
			lock_order::queries::query_optional_as(
				lease.tx().as_mut(),
				LockResource::SemanticIndexes,
				keys,
				LockMode::Share,
				behavior,
				query,
			)
			.await
		}
		.await;
		result
			.map(|index| index.map(Into::into))
			.map_err(Into::into)
	}
	async fn candidates(&mut self, thread: Uuid) -> Result<Vec<Entry>> {
		let lease = &mut *self.entries.lease;
		let result: NativeResult<Vec<native::Entry>> = async {
			let mut query = reinhardt::query::Query::select();
			query
				.expr(reinhardt::query::SimpleExpr::from(
					reinhardt::query::Expr::col(reinhardt::query::ColumnRef::Asterisk),
				))
				.from(reinhardt::query::Alias::new("semantic_entries"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(thread_id = ? AND NOT deleted AND source->>'kind' <> 'working_image' AND (source->>'kind' <> 'attachment_image' OR state = 'READY'))".to_owned(),
					vec![Expr::value(thread).into()],
				))
				.order_by_expr(
					reinhardt::query::SimpleExpr::from(reinhardt::query::Expr::col(
						reinhardt::query::Alias::new("id"),
					)),
					reinhardt::query::Order::Asc,
				);
			// Authorizing the task of a remote search can already have locked
			// single entries its producers disclosed, and a generated executor's
			// authority later rows still (ADR 0256).
			let keys = vec![LockKey::All];
			let behavior = lock_order::late(lease.tx(), LockResource::SemanticEntries, &keys);
			lock_order::queries::query_all_as(
				lease.tx().as_mut(),
				LockResource::SemanticEntries,
				keys,
				LockMode::Share,
				behavior,
				query,
				Some("id"),
			)
			.await
		}
		.await;
		result
			.map(|rows| rows.into_iter().map(Into::into).collect())
			.map_err(Into::into)
	}
	async fn digest(&mut self, point: Uuid) -> Result<String> {
		let lease = &mut *self.entries.lease;
		let result: NativeResult<String> = async {
			let digest: String = {
				let query_bind_1 = point;
				crate::database::native::query_scalar(
					&reinhardt::query::Query::select()
						.expr(reinhardt::query::Expr::cust("COALESCE(content_digest, '')"))
						.from(reinhardt::query::Alias::new("semantic_points"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(id = ? AND NOT retired)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(reinhardt::query::PostgresQueryBuilder),
				)
				.scalar_optional(&mut **lease.tx())
				.await?
			}
			.unwrap_or_default();

			Ok(digest)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn prepare_embed(
		&mut self,
		thread: Uuid,
		config: &EmbeddingConfig,
		text: &str,
		run: Option<Uuid>,
	) -> Result<Box<dyn PendingEmbedding>> {
		let call = service::prepare_embedding(
			&self.store,
			self.entries.lease,
			thread,
			config,
			text,
			crate::generation::embedding::Origin::Query(run),
		)
		.await?;
		Ok(Box::new(call))
	}
}
impl From<&native::Search> for Search {
	fn from(input: &native::Search) -> Self {
		Self {
			query: input.query.clone(),
			attachment: input.attachment.clone(),
			agent: input.agent.clone(),
			metadata: input.metadata.clone(),
			limit: input.limit,
			max_tokens: input.max_tokens,
		}
	}
}
