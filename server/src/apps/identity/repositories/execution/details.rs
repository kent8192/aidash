//! Native Run inspection preserves its exact ordered SQL projection and borrowed transaction.
use crate::{
	Result as NativeResult,
	apps::identity::services::{access::Access, identity::SubjectIdentity},
	federation::Federation,
	store::Invocation,
};
use aidash_application::{
	Result,
	ports::authorization::run_details::{
		InspectionPage, RunDetails, RunDetailsRepository, RunDetailsScope, StintPage,
	},
};
use aidash_domain::{
	RawRun, RunInspection, RunMetadata, invocation::InvocationSummary, policy::Resource,
};
use async_trait::async_trait;
use reinhardt::db::orm::Model;
use reinhardt::query::{
	Alias, ColumnRef::Asterisk, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::Value;
use uuid::Uuid;
pub(crate) struct Details<'a> {
	pub(crate) federation: &'a Federation,
	pub(crate) identity: &'a SubjectIdentity,
}
struct Scope<'a> {
	federation: &'a Federation,
	access: Held<'a>,
	state_preload: bool,
	// Both detail fields use the same authorized snapshot and transaction.
	journal: Option<(Uuid, Option<Vec<aidash_domain::context::HistoryEntry>>)>,
}

impl Scope<'_> {
	async fn archive(
		&mut self,
		id: Uuid,
	) -> Result<Option<&[aidash_domain::context::HistoryEntry]>> {
		if self.journal.as_ref().is_none_or(|(run, _)| *run != id) {
			let entries = self
				.federation
				.store
				.archived_entries(&mut **self.access.get().tx, id)
				.await?;
			self.journal = Some((id, entries));
		}
		Ok(self
			.journal
			.as_ref()
			.and_then(|(_, entries)| entries.as_deref()))
	}
}
/// The authorization transaction a scope reads through: its own, which it
/// finishes, or a caller's, which the caller goes on using and finishes.
enum Held<'a> {
	Own(Box<Access>),
	Borrowed(&'a mut Access),
}
impl Held<'_> {
	fn get(&mut self) -> &mut Access {
		match self {
			Self::Own(access) => access,
			Self::Borrowed(access) => access,
		}
	}
	async fn finish<T>(self, result: NativeResult<T>) -> NativeResult<T> {
		match self {
			Self::Own(access) => access.finish(result).await,
			Self::Borrowed(_) => result,
		}
	}
}
#[async_trait]
impl RunDetailsRepository for Details<'_> {
	async fn begin(&self) -> Result<Box<dyn RunDetailsScope + '_>> {
		let access = Access::begin(&self.federation.store, self.identity).await?;
		Ok(Box::new(Scope {
			federation: self.federation,
			access: Held::Own(Box::new(access)),
			state_preload: false,
			journal: None,
		}))
	}
}
/// Whether the subject of the caller's authorization transaction may see the
/// Run, decided exactly as `GET /api/executions/{id}` decides it but inside that
/// transaction, so the locks the decision takes also cover the caller's own
/// changes. The transaction's policy context is left as it was.
pub(crate) async fn visible_within(
	federation: &Federation,
	access: &mut Access,
	run: Uuid,
) -> Result<RunInspection> {
	visible_within_mode(federation, access, run, false).await
}

pub(crate) async fn visible_within_state(
	federation: &Federation,
	access: &mut Access,
	run: Uuid,
) -> Result<RunInspection> {
	visible_within_mode(federation, access, run, true).await
}

/// [`visible_within_state`] for many Runs at once, each `None` where it is
/// `Forbidden`. Each Thread's Runs are read and prepared together.
pub(crate) async fn visible_many_within_state(
	federation: &Federation,
	access: &mut Access,
	runs: &[Uuid],
) -> Result<aidash_application::ports::authorization::state::VisibleRuns> {
	let context = access.context.clone();
	let mut scope = Scope {
		federation,
		access: Held::Borrowed(&mut *access),
		state_preload: true,
		journal: None,
	};
	let result =
		aidash_application::authorization::run_details::visible_many_counted_in(&mut scope, runs)
			.await;
	scope.access.get().context = context;
	result
}

async fn visible_within_mode(
	federation: &Federation,
	access: &mut Access,
	run: Uuid,
	state_preload: bool,
) -> Result<RunInspection> {
	let context = access.context.clone();
	let mut scope = Scope {
		federation,
		access: Held::Borrowed(&mut *access),
		state_preload,
		journal: None,
	};
	let result = aidash_application::authorization::run_details::visible_in(&mut scope, run).await;
	scope.access.get().context = context;
	result
}
/// Whether the caller may decline the call the Run is paused on: the Run's person under
/// `run.control`, anyone else under `run.decline_call`. Decided without writing a denial.
pub(crate) async fn may_decline_run(
	access: &mut Access,
	run: &RunInspection,
) -> NativeResult<bool> {
	let grant: Option<super::Grant> = {
		let query_bind_1 = run.id;
		crate::database::native::query_as(
			&Query::select()
				.column(Asterisk)
				.from(Alias::new("authorization_execution"))
				.and_where(
					reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("run_id"))).eq(
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						),
					),
				)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **access.tx)
		.await?
	};
	let Some(grant) = grant else {
		return Ok(false);
	};
	let own =
		grant.tenant == access.identity.tenant && grant.root_subject == access.identity.subject;
	let thread = access.thread(run.thread_id).await?;
	let previous_context = std::mem::replace(&mut access.context, thread.attributes);
	let resource = access.resource("run", run.id, serde_json::json!({}));
	let result = access
		.decide(
			&resource,
			if own {
				"run.control"
			} else {
				"run.decline_call"
			},
		)
		.await;
	access.context = previous_context;
	result
}

#[async_trait]
impl RunDetailsScope for Scope<'_> {
	fn node_id(&self) -> &str {
		self.federation.config.deployment.as_str()
	}
	fn set_context(&mut self, context: Value) {
		self.access.get().context = context;
	}
	fn begin_run_check(&mut self) {
		self.access.get().begin_row();
	}
	fn take_run_silence(&mut self) -> Option<String> {
		self.access.get().take_row_silence()
	}
	async fn run(&mut self, id: Uuid) -> Result<Option<RawRun>> {
		let result: NativeResult<Option<RawRun>> = async {
			Ok({
				let query_bind_1 = id;
				aidash_server::database::query_as(
					&Query::select()
						.column(Asterisk)
						.from(Alias::new("task_executions"))
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **self.access.get().tx)
				.await?
			})
		}
		.await;
		result.map_err(Into::into)
	}
	async fn runs(&mut self, ids: &[Uuid]) -> Result<Vec<RawRun>> {
		if ids.is_empty() {
			return Ok(Vec::new());
		}
		let query = Query::select()
			.column(Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col(Alias::new("id")).is_in(ids.iter().copied().map(Expr::value)))
			.to_string(PostgresQueryBuilder);
		let result: NativeResult<Vec<RawRun>> = async {
			aidash_server::database::query_as(&query)
				.fetch_all(&mut **self.access.get().tx)
				.await
		}
		.await;
		result.map_err(Into::into)
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		self.access.get().thread(id).await.map_err(Into::into)
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.access
			.get()
			.require(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn prepare_visible(&mut self, runs: &[RunInspection]) -> Result<()> {
		if self.state_preload {
			self.access.get().prepare_state_inspections(runs).await?;
		}
		Ok(())
	}
	async fn run_visible(&mut self, run: &RunInspection) -> Result<bool> {
		self.access.get().run_visible(run).await.map_err(Into::into)
	}
	async fn run_reads_block(
		&mut self,
		run: &RunInspection,
	) -> Result<Option<aidash_domain::run_state::RunReadsBlock>> {
		self.access
			.get()
			.run_reads_block(run)
			.await
			.map_err(Into::into)
	}
	async fn may_decline(&mut self, run: &RunInspection) -> Result<bool> {
		may_decline_run(self.access.get(), run)
			.await
			.map_err(Into::into)
	}
	async fn egress_requests(
		&mut self,
		id: Uuid,
		offset: u64,
	) -> Result<Vec<aidash_domain::egress::RequestRecord>> {
		use crate::apps::execution::capabilities::models::EgressRequest;
		let records = EgressRequest::objects()
			.filter(EgressRequest::field_run_id().eq(id))
			.order_by(&["id"])
			.offset(offset as usize)
			.limit(100)
			.all_with_executor(&mut **self.access.get().tx)
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(crate::Error::from)?;
		Ok(records
			.into_iter()
			.map(|row| serde_json::from_value(serde_json::to_value(row)?))
			.collect::<std::result::Result<_, _>>()?)
	}
	async fn egress_waits(
		&mut self,
		run: &RunMetadata,
		offset: u64,
	) -> Result<Vec<aidash_application::ports::authorization::run_details::EgressWait>> {
		use crate::apps::execution::capabilities::models::egress::ScopeConnection;
		use aidash_application::ports::authorization::run_details::EgressWait;
		if self.federation.store.capabilities.0.egress.is_none() {
			return Ok(vec![]);
		}
		let access = self.access.get();
		let records = ScopeConnection::objects()
			.filter(ScopeConnection::field_tenant().eq(access.identity.tenant.clone()))
			.filter(ScopeConnection::field_node().eq(run.node.to_string()))
			.filter(ScopeConnection::field_run_id().eq(Some(run.id)))
			.filter(ScopeConnection::field_wait_ms().gt(Some(0)))
			.order_by(&["created_at", "id"])
			.offset(offset as usize)
			.limit(100)
			.all_with_executor(&mut **access.tx)
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(crate::Error::from)?;
		Ok(records
			.into_iter()
			.filter_map(|row| {
				Some(EgressWait {
					id: row.id,
					host: row.host,
					wait_ms: u64::try_from(row.wait_ms?).ok()?,
				})
			})
			.collect())
	}
	async fn stints(&mut self, id: Uuid, page: &InspectionPage) -> Result<StintPage> {
		let access = self.access.get();
		crate::apps::execution::repositories::model_calls::stints(
			&mut **access.tx,
			&access.identity.tenant,
			id,
			page,
		)
		.await
		.map_err(Into::into)
	}
	async fn memory_notice_received(&mut self, id: Uuid) -> Result<bool> {
		if let Some(entries) = self.archive(id).await? {
			return Ok(entries.iter().any(|entry| {
				matches!(
					entry.event,
					aidash_domain::context::ContextEvent::MemoryDeletionNotice { .. }
				)
			}));
		}
		crate::apps::execution::repositories::context_journal::has_memory_notice(
			&mut **self.access.get().tx,
			id,
		)
		.await
		.map_err(Into::into)
	}
	async fn provider_tool_activity(
		&mut self,
		id: Uuid,
		offset: u64,
	) -> Result<Vec<aidash_domain::tool::provider_tools::Activity>> {
		if let Some(entries) = self.archive(id).await? {
			use aidash_domain::{context::ContextEvent, tool::provider_tools::Activity};
			return Ok(entries
				.iter()
				.rev()
				.filter_map(|entry| match &entry.event {
					ContextEvent::Assistant {
						epoch,
						provider_activity,
						..
					} if !provider_activity.is_empty() => Some(Activity::inspect(
						entry.seq,
						*epoch,
						provider_activity.clone(),
					)),
					_ => None,
				})
				.skip(offset as usize)
				.take(100)
				.collect());
		}
		crate::apps::execution::models::context_journal::RunContextEvent::provider_activity_page(
			&mut **self.access.get().tx,
			id,
			offset,
		)
		.await
		.map_err(Into::into)
	}
	async fn invocations(&mut self, id: Uuid, offset: u64) -> Result<Vec<InvocationSummary>> {
		let result: NativeResult<Vec<Invocation>> = async {
			Ok({
				let query_bind_1 = id;
				crate::database::native::query_as(
					&crate::store::invocation_summary(None)
						.from(Alias::new("invocations"))
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("run_id"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.order_by(Alias::new("created_at"), Order::Asc)
						.order_by(Alias::new("idempotency_key"), Order::Asc)
						.limit(100)
						.offset(offset)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_all(&mut **self.access.get().tx)
				.await?
			})
		}
		.await;
		result
			.map(|rows| rows.into_iter().map(Into::into).collect())
			.map_err(Into::into)
	}
	async fn memory(
		&mut self,
		run: &RunMetadata,
	) -> Result<Option<aidash_domain::memory::Binding>> {
		crate::semantic::repositories::bindings::load(&mut self.access.get().tx, run)
			.await
			.map_err(Into::into)
	}
	async fn media_input_routes(&mut self, run: &RunMetadata) -> Result<Vec<Vec<String>>> {
		self.federation
			.run_media_input_routes(run)
			.await
			.map_err(Into::into)
	}
	async fn finish(self: Box<Self>, result: Result<RunDetails>) -> Result<RunDetails> {
		self.access
			.finish(result.map_err(Into::into))
			.await
			.map_err(Into::into)
	}
	async fn finish_visible(
		self: Box<Self>,
		result: Result<RunInspection>,
	) -> Result<RunInspection> {
		self.access
			.finish(result.map_err(Into::into))
			.await
			.map_err(Into::into)
	}
}
