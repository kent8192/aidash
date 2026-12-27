//! Paginated generation disclosure always rechecks current subject authority.
//! Generation requests are Tenant content: a Deployment Administrator reads none (#484).
use super::visibility;
use crate::{Error, Result, ports::generation::reads::GenerationReads};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	generation::{
		policy::Spec,
		requests::{History, Request, Usage},
	},
	identity::Principal,
};
use uuid::Uuid;
fn same_tenant(principal: &Principal, tenant: &str) -> Result<()> {
	match principal {
		Principal::Subject { tenant: caller, .. } if caller == tenant => Ok(()),
		Principal::Subject { .. } => Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope)),
		_ => Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed)),
	}
}
pub async fn list(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationReads,
	tenant: &str,
) -> Result<Vec<Request>> {
	let mut pages = repository.pages().await?;
	same_tenant(repository.principal(), tenant)?;
	// Subject reads scan until 200 visible rows or EOF. Each page is read before
	// the scope that decides on its rows opens, and the scope opens also for an
	// empty page, so a caller without authority is always refused. When a
	// response draws from more than one scope, revalidate every buffered row in
	// one final short scope so pre- and post-withdrawal permissions never mix.
	let mut visible = vec![];
	let mut offset = 0;
	let mut scopes = 0usize;
	loop {
		let requests = pages.page(outside, tenant, offset).await?;
		let exhausted = requests.len() < 200;
		let wanted = 200 - visible.len();
		scopes += 1;
		visible.extend(
			crate::ports::generation::reads::in_scope(repository, outside, move |scope, _| {
				Box::pin(async move {
					let mut allowed = vec![];
					for request in requests {
						if visibility::visible(scope, &request).await? {
							allowed.push(request);
						}
						if allowed.len() == wanted {
							break;
						}
					}
					Ok(allowed)
				})
			})
			.await?,
		);
		if exhausted || visible.len() == 200 {
			if scopes <= 1 || visible.is_empty() {
				return Ok(visible);
			}
			let candidates = visible;
			return crate::ports::generation::reads::in_scope(
				repository,
				outside,
				move |scope, _| {
					Box::pin(async move {
						let mut allowed = vec![];
						for request in candidates {
							if visibility::visible(scope, &request).await? {
								allowed.push(request);
							}
						}
						Ok(allowed)
					})
				},
			)
			.await;
		}
		offset += 200;
	}
}
pub async fn history(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationReads,
	tenant: &str,
	id: Uuid,
) -> Result<Vec<History>> {
	same_tenant(repository.principal(), tenant)?;
	crate::ports::generation::reads::in_scope(repository, outside, move |scope, _| {
		Box::pin(async move {
			let job = scope
				.job(tenant, id)
				.await?
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
			if !visibility::visible(scope, &job).await? {
				return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
			}
			scope.history(tenant, id).await
		})
	})
	.await
}
pub async fn usage(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationReads,
	tenant: &str,
	id: Uuid,
) -> Result<Usage> {
	same_tenant(repository.principal(), tenant)?;
	crate::ports::generation::reads::in_scope(repository, outside, move |scope, _| {
		Box::pin(async move {
			let job = scope
				.job(tenant, id)
				.await?
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
			if !visibility::visible(scope, &job).await? {
				return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
			}
			scope.usage(tenant, id).await
		})
	})
	.await
}
pub async fn specification(
	outside: &mut crate::OutsideTx,
	repository: &dyn GenerationReads,
	tenant: &str,
	id: Uuid,
) -> Result<Spec> {
	same_tenant(repository.principal(), tenant)?;
	crate::ports::generation::reads::in_scope(repository, outside, move |scope, _| {
		Box::pin(async move {
			let job = scope
				.job(tenant, id)
				.await?
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
			if !visibility::visible(scope, &job).await? {
				return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
			}
			Ok(serde_json::from_value(
				scope.specification(tenant, id).await?,
			)?)
		})
	})
	.await
}
#[cfg(test)]
mod tests;
