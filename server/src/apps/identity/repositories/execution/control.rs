//! Exact Run/grant queries retain the original subject transaction and resume row lock.
use crate::{
	Result as NativeResult,
	apps::identity::{
		repositories::execution::Grant,
		services::{access::Access, identity::SubjectIdentity},
	},
	federation::Federation,
};
use aidash_application::{
	OutsideTx, Result,
	outside_tx::Within,
	ports::authorization::runs::{ControlPurpose, RunControlRepository, RunControlScope},
};
use aidash_domain::{
	RawRun, RunControlAction, RunInspection, RunMetadata,
	identity::execution::{ExecutionGrant, ExecutionPrincipal},
	policy::Resource,
	run_state::RunReadsBlock,
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use reinhardt::query::{
	Alias, ColumnRef::Asterisk, Expr, ExprTrait as _, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::Value;
use std::marker::PhantomData;
use uuid::Uuid;
pub(crate) struct Controls<'a> {
	pub(crate) federation: &'a Federation,
	pub(crate) identity: &'a SubjectIdentity,
}
struct Scope<'a> {
	federation: &'a Federation,
	access: &'a mut Access,
	renewal: Option<NativeResult<aidash_domain::accounts::DurableOrigin>>,
}
/// The local permissions a manual resume checks, under `access`, for the automatic resume that
/// an Authentication Administrator's choice stands in for (#876 decision 16).
pub(crate) async fn recheck_resume(
	federation: &Federation,
	access: &mut Access,
	id: Uuid,
) -> Result<()> {
	let mut scope = Scope {
		federation,
		access,
		renewal: None,
	};
	aidash_application::authorization::runs::authorize_resume(&mut scope, id)
		.await
		.map(|_| ())
}
impl RunControlRepository for Controls<'_> {
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		purpose: ControlPurpose,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn RunControlScope,
					Within<'s, 'o>,
				) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		let federation = self.federation;
		let store = &federation.store;
		let identity = self.identity;
		Box::pin(async move {
			// A decline by another holder never adopts this credential. Only
			// consume a failed preflight if the locked operation needs it.
			let renewal = if purpose == ControlPurpose::MayRenew
				&& let Some(session) = &identity.http_session
				&& let Some(authority) = store.pool.dashboard_policy().and_then(|p| p.authority)
			{
				Some(session.prepare_renewal(outside, authority.as_ref()).await)
			} else {
				None
			};
			Access::scoped_boxed_mode(outside, store, identity, false, move |access, _within| {
				Box::pin(async move {
					let mut scope = Scope {
						federation,
						access,
						renewal,
					};
					work(&mut scope, PhantomData)
						.await
						.map_err(crate::Error::from)
				})
			})
			.await
			.map_err(Into::into)
		})
	}
	fn committed(&self, run: &RunInspection) {
		self.federation
			.store
			.run_control_committed(run.id, run.control);
	}
	fn notify(&self) {
		self.federation.notify.notify_waiters();
	}
}
#[async_trait]
impl RunControlScope for Scope<'_> {
	fn node_id(&self) -> &str {
		self.federation.config.deployment.as_str()
	}
	fn identity(&self) -> ExecutionPrincipal {
		ExecutionPrincipal {
			tenant: self.access.identity.tenant.clone(),
			subject: self.access.identity.subject.clone(),
			credential_id: self.access.identity.credential_id,
		}
	}
	fn is_human(&self) -> bool {
		self.access.subjects.as_slice() == [self.access.identity.subject.as_str()]
			&& self
				.access
				.snapshot
				.bundle
				.subjects
				.get(&self.access.identity.subject)
				.is_some_and(|s| s.kind == aidash_domain::policy::SubjectKind::User)
	}
	fn set_context(&mut self, context: Value) {
		self.access.context = context;
	}
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		self.access.resource(kind, id, attributes)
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
				.fetch_optional(&mut **self.access.tx)
				.await?
			})
		}
		.await;
		result.map_err(Into::into)
	}
	async fn thread(&mut self, id: Uuid) -> Result<Resource> {
		self.access.thread(id).await.map_err(Into::into)
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.access
			.require(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn run_visible(&mut self, run: &RunInspection) -> Result<bool> {
		self.access.run_visible(run).await.map_err(Into::into)
	}
	async fn run_reads_block(&mut self, run: &RunInspection) -> Result<Option<RunReadsBlock>> {
		self.access.run_reads_block(run).await.map_err(Into::into)
	}
	async fn run_reads_stop(&mut self, run: &RunInspection) -> Result<Option<RunReadsBlock>> {
		self.access.run_reads_stop(run).await.map_err(Into::into)
	}
	async fn use_block(&mut self, run: &RunInspection) -> Result<Option<RunReadsBlock>> {
		let metadata = RunMetadata::from(run);
		// The Run uses its definitions as its own subject chain, not as the person who resumes
		// it: a dependency restricted to the Agent that uses it, or an Agent version restricted to
		// its delegating parent, would otherwise refuse the person (ADR 0095). The grant is
		// already locked by the resume's ownership check.
		let grant = self.lock_execution_grant(run.id).await?.ok_or_else(|| {
			aidash_application::Error::Internal("the resumed Run has no execution grant".into())
		})?;
		let person = std::mem::replace(&mut self.access.subjects, grant.subject_chain);
		let blocked = super::guard::use_block(self.access, &metadata, true).await;
		// Who may be told its name is decided as the person, so restore their subjects first.
		self.access.subjects = person;
		let Some(reference) = blocked? else {
			return Ok(None);
		};
		let entry = match crate::apps::registry::models::Definition::read_in(
			&mut **self.access.tx,
			&reference.id,
			&reference.version,
		)
		.await
		{
			Ok(entry) => Some(entry),
			Err(crate::Error::NotFound(_)) => None,
			Err(error) => return Err(error.into()),
		};
		aidash_application::authorization::catalog::use_block(
			&mut crate::bootstrap::catalog_scope(self.access),
			&reference,
			entry.as_ref(),
		)
		.await
		.map(Some)
	}
	async fn hold_own_grant(&mut self, id: Uuid) -> Result<()> {
		// orm-query-exception: the same statement also locks the row.
		let query = Query::select()
			.column(Alias::new("run_id"))
			.from(Alias::new("authorization_execution"))
			.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(id)))
			.and_where(
				Expr::col(Alias::new("tenant"))
					.eq(Expr::value(self.access.identity.tenant.clone())),
			)
			.and_where(
				Expr::col(Alias::new("root_subject"))
					.eq(Expr::value(self.access.identity.subject.clone())),
			)
			.to_owned();
		crate::database::lock_order::query_optional(
			&mut **self.access.tx,
			crate::database::lock_order::LockResource::AuthorizationExecution,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::Update,
			None,
			query,
			None,
		)
		.await
		.map(drop)
		.map_err(Into::into)
	}
	async fn lock_execution_grant(&mut self, id: Uuid) -> Result<Option<ExecutionGrant>> {
		let query = Query::select()
			.column(Asterisk)
			.from(Alias::new("authorization_execution"))
			.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(id)))
			.to_owned();
		let row = crate::database::lock_order::late::query_optional(
			&mut **self.access.tx,
			crate::database::lock_order::LockResource::AuthorizationExecution,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::Update,
			query,
		)
		.await?;
		row.map(|row| <Grant as crate::database::native::Decode>::decode(&row, &[]))
			.transpose()
			.map(|grant| grant.map(Into::into))
			.map_err(Into::into)
	}
	async fn update_credential(&mut self, id: Uuid, credential: Uuid) -> Result<()> {
		let result: NativeResult<()> = async {
			let policy = self.access.tx.pool().dashboard_policy();
			let checks = self.access.tx.origins.clone();
			crate::apps::identity::models::DashboardExecutionOrigin::renew_manual(
				&mut **self.access.tx,
				id,
				&self.access.identity,
				policy.as_ref(),
				checks.as_deref(),
				self.renewal.take(),
			)
			.await?;
			let query_bind_1 = id;
			let query_bind_2 = credential;
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("authorization_execution"))
					.value_expr(
						Alias::new("credential_id"),
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						),
					)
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
			.execute(&mut **self.access.tx)
			.await?;
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn resume_run(&mut self, id: Uuid) -> Result<RunInspection> {
		self.federation
			.store
			.control_in(&mut self.access.tx, id, RunControlAction::Resume)
			.await
			.map_err(Into::into)
	}
	async fn recompact_run(&mut self, id: Uuid, pause_id: Uuid) -> Result<RunInspection> {
		self.federation
			.store
			.recompact_in(&mut self.access.tx, id, pause_id)
			.await
			.map_err(Into::into)
	}
	async fn decline_call(
		&mut self,
		id: Uuid,
		call: &str,
		rest_of_run: bool,
	) -> Result<RunInspection> {
		let by = self.access.identity.subject.clone();
		self.federation
			.store
			.decline_call_in(&mut self.access.tx, id, call, &by, rest_of_run)
			.await
			.map(|declined| declined.run)
			.map_err(Into::into)
	}
}
