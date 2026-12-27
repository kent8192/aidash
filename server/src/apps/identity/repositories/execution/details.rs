//! Native Run inspection preserves its exact ordered SQL projection and borrowed transaction.
use crate::{
	Result as NativeResult,
	apps::execution::models::context_journal::{LockedJournal, RunContextEvent},
	apps::execution::repositories::context_journal,
	apps::identity::services::{access::Access, identity::SubjectIdentity},
	federation::Federation,
	store::Invocation,
};
use aidash_application::{
	OutsideTx, Result,
	outside_tx::Within,
	ports::authorization::run_details::{
		InspectionPage, RunDetailsRepository, RunDetailsScope, StintPage,
	},
};
use aidash_domain::{
	RawRun, RunInspection, RunMetadata, context::lifecycle::JournalState,
	invocation::InvocationSummary, policy::Resource,
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use reinhardt::db::orm::Model;
use reinhardt::query::{
	Alias, ColumnRef::Asterisk, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::Value;
use std::marker::PhantomData;
use uuid::Uuid;
pub(crate) struct Details<'a> {
	pub(crate) federation: &'a Federation,
	pub(crate) identity: &'a SubjectIdentity,
}
struct Scope<'a> {
	federation: &'a Federation,
	access: &'a mut Access,
	state_preload: bool,
	journal: Option<LockedJournal>,
}
impl Scope<'_> {
	fn access_mut(&mut self) -> &mut Access {
		self.access
	}
}
#[async_trait]
impl RunDetailsRepository for Details<'_> {
	async fn media_input_routes(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &RunMetadata,
	) -> Result<Vec<Vec<String>>> {
		self.federation
			.run_media_input_routes(outside, run)
			.await
			.map_err(Into::into)
	}
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn RunDetailsScope,
					Within<'s, 'o>,
				) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		let federation = self.federation;
		let store = &federation.store;
		let identity = self.identity;
		let fut =
			Access::scoped_boxed_mode(outside, store, identity, false, move |access, _within| {
				Box::pin(async move {
					let mut scope = Scope {
						federation,
						access,
						state_preload: false,
						journal: None,
					};
					work(&mut scope, PhantomData)
						.await
						.map_err(crate::Error::from)
				})
			});
		Box::pin(async move { fut.await.map_err(Into::into) })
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
		access,
		state_preload: true,
		journal: None,
	};
	let result =
		aidash_application::authorization::run_details::visible_many_counted_in(&mut scope, runs)
			.await;
	scope.access.context = context;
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
		access,
		state_preload,
		journal: None,
	};
	let result = aidash_application::authorization::run_details::visible_in(&mut scope, run).await;
	scope.access.context = context;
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
		.decide_shown(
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
		self.access_mut().context = context;
	}
	fn begin_run_check(&mut self) {
		self.access_mut().begin_row();
	}
	fn take_run_silence(&mut self) -> Option<String> {
		self.access_mut().take_row_silence()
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
				.fetch_optional(&mut **self.access_mut().tx)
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
				.fetch_all(&mut **self.access_mut().tx)
				.await
		}
		.await;
		result.map_err(Into::into)
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		self.access_mut().thread(id).await.map_err(Into::into)
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.access_mut()
			.require(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn prepare_visible(&mut self, runs: &[RunInspection]) -> Result<()> {
		if self.state_preload {
			self.access_mut().prepare_state_inspections(runs).await?;
		}
		Ok(())
	}
	async fn intervention(
		&mut self,
		id: Uuid,
		local: bool,
	) -> Result<Option<(aidash_domain::intervention::Summary, Option<String>)>> {
		let tx = &mut **self.access_mut().tx;
		let Some(summary) =
			crate::apps::execution::repositories::interventions::summaries(tx, &[id])
				.await?
				.remove(&id)
		else {
			return Ok(None);
		};
		let detail = if local {
			crate::database::native::query_scalar::<String>(
				&Query::select()
					.column("detail")
					.from("run_interventions")
					.and_where(
						Expr::col("intervention_id").eq(Expr::value(summary.intervention_id)),
					)
					.and_where(Expr::col("state").eq("open"))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(tx)
			.await?
			.filter(|s| !s.is_empty())
		} else {
			None
		};
		Ok(Some((summary, detail)))
	}
	async fn run_visible(&mut self, run: &RunInspection) -> Result<bool> {
		self.access_mut().run_visible(run).await.map_err(Into::into)
	}
	async fn run_reads_block(
		&mut self,
		run: &RunInspection,
	) -> Result<Option<aidash_domain::run_state::RunReadsBlock>> {
		self.access_mut()
			.run_reads_block(run)
			.await
			.map_err(Into::into)
	}
	async fn may_decline(&mut self, run: &RunInspection) -> Result<bool> {
		may_decline_run(self.access_mut(), run)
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
			.all_with_executor(&mut **self.access_mut().tx)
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
		let access = self.access_mut();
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
		let access = self.access_mut();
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
		let tx = self.access.tx.native_mut();
		match self.journal.as_ref().filter(|row| row.current(tx, id)) {
			Some(row) if row.kept_notice => Ok(true),
			Some(_) => context_journal::has_notice_event(&mut **tx, id).await,
			None => context_journal::has_memory_notice(&mut **tx, id).await,
		}
		.map_err(Into::into)
	}
	async fn journal_state(&mut self, id: Uuid) -> Result<Option<JournalState>> {
		self.journal = LockedJournal::read(&mut self.access.tx, id).await?;
		Ok(self.journal.as_ref().and_then(LockedJournal::removed_state))
	}
	async fn provider_tool_activity(
		&mut self,
		id: Uuid,
		offset: u64,
	) -> Result<Vec<aidash_domain::tool::provider_tools::Activity>> {
		RunContextEvent::provider_activity_page(
			&mut self.access.tx,
			self.journal.as_ref(),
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
				.fetch_all(&mut **self.access_mut().tx)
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
		crate::semantic::repositories::bindings::load(&mut self.access_mut().tx, run)
			.await
			.map_err(Into::into)
	}
}
