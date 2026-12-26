//! Authorize the ACP reporter and readers through the execution's normal authority.

use aidash_domain::deliverable::ExternalAgentFindingsRequest;
use reinhardt::db::orm::Model;
use uuid::Uuid;

use crate::{
	Error, Result,
	apps::identity::{
		models::AuthorizationExecution,
		repositories::execution::details,
		services::{access::Access, identity::Actor},
	},
	federation::Federation,
};

use super::super::{
	repositories::external_agent_history as repository,
	serializers::external_agent_history::{ExchangeDetail, HistoryQuery, Page, Report},
};

async fn with_visible<T>(
	outside: &mut aidash_application::OutsideTx,
	runtime: &Federation,
	actor: Actor,
	run: Uuid,
	work: impl for<'a> AsyncFnOnce(&'a mut Access) -> Result<T>,
) -> Result<T> {
	let Actor::Subject(identity) = actor else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	};
	Access::scoped(outside, &runtime.store, &identity, async |access| {
		details::visible_within(runtime, access, run).await?;
		work(access).await
	})
	.await
}

/// Only a finished Run in this Thread may be the source of a follow-up extraction.
pub(crate) async fn findings_source(
	access: &mut Access,
	thread: Uuid,
	request: ExternalAgentFindingsRequest,
) -> Result<ExchangeDetail> {
	let context = access.context.clone();
	let original = access.run_for_interaction(request.run_id).await;
	access.context = context;
	let original = original?;
	if original.thread_id != thread || !original.metadata().is_local(&access.node_id) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	if !original.phase().is_terminal() {
		return Err(Error::Conflict(
			"External Agent source Run is still active".into(),
		));
	}
	let report = repository::get(
		&mut access.tx,
		&access.identity.tenant,
		request.run_id,
		request.exchange_id,
	)
	.await?;
	if report.records.is_empty() {
		return Err(Error::Invalid("No ACP records to extract".into()));
	}
	Ok(report)
}

pub(crate) async fn page(
	outside: &mut aidash_application::OutsideTx,
	runtime: &Federation,
	actor: Actor,
	run: Uuid,
	query: HistoryQuery,
) -> Result<Page> {
	with_visible(outside, runtime, actor, run, async |access| {
		repository::page(&mut access.tx, &access.identity.tenant, run, query.before).await
	})
	.await
}

pub(crate) async fn get(
	outside: &mut aidash_application::OutsideTx,
	runtime: &Federation,
	actor: Actor,
	run: Uuid,
	exchange: Uuid,
) -> Result<ExchangeDetail> {
	with_visible(outside, runtime, actor, run, async |access| {
		let tenant = access.identity.tenant.clone();
		let result = repository::get(&mut access.tx, &tenant, run, exchange).await;
		if matches!(result, Err(Error::NotFound(_)))
			&& repository::has_managed_exchange(&mut access.tx, &tenant, run, exchange).await?
		{
			// A report may have arrived since the initial lookup.
			return match repository::get(&mut access.tx, &tenant, run, exchange).await {
				Err(Error::NotFound(_)) => Ok(ExchangeDetail {
					records: Vec::new(),
					findings: None,
				}),
				result => result,
			};
		}
		result
	})
	.await
}

pub(crate) async fn write(
	outside: &mut aidash_application::OutsideTx,
	runtime: &Federation,
	actor: Actor,
	run: Uuid,
	exchange: Uuid,
	report: Report,
) -> Result<()> {
	with_visible(outside, runtime, actor, run, async |access| {
		let tenant = access.identity.tenant.clone();
		let requested = AuthorizationExecution::objects()
			.filter(AuthorizationExecution::field_tenant().eq(tenant.clone()))
			.filter(AuthorizationExecution::field_run_id().eq(run))
			.filter(
				AuthorizationExecution::field_root_subject().eq(access.identity.subject.clone()),
			)
			.limit(1)
			.all_with_executor(access.tx.native_mut())
			.await
			.map_err(reinhardt::core::exception::Error::from)?;
		if requested.is_empty() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
		if repository::has_managed_exchange(&mut access.tx, &tenant, run, exchange).await? {
			return Err(Error::Conflict(
				"The Runner supplies the history for this exchange".into(),
			));
		}
		report.validate()?;
		repository::insert(&mut access.tx, &tenant, run, exchange, &report).await
	})
	.await
}
