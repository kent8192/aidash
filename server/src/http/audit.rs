//! HTTP handler for the append-only Tenant audit log (`/api/tenants/{t}/audit`, ADR 0295).

use super::*;
use aidash_application::ports::inspection::{AuditFilter, AuditLog as _};
use aidash_domain::TenantId;
use uuid::Uuid;

pub(super) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: TenantId,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	if req.method.as_str() != "GET" || path != ["audit"] {
		return Err(absent());
	}
	store
		.read_tenant(outside, tenant, move |state, _| {
			state.access(person)?.require_administrator(tenant)?;
			Ok(())
		})
		.await?;
	let before = req
		.query
		.get("before")
		.filter(|s| !s.is_empty())
		.map(|s| {
			s.parse::<Uuid>()
				.map_err(|_| Error::Invalid("Invalid `before` cursor UUID".into()))
		})
		.transpose()?;
	let limit = match req.query.get("limit").filter(|s| !s.is_empty()) {
		Some(raw) => {
			let n: u32 = raw
				.parse()
				.map_err(|_| Error::Invalid("Invalid `limit` query parameter".into()))?;
			if !(1..=200).contains(&n) {
				return Err(Error::Invalid("`limit` must be between 1 and 200".into()));
			}
			n
		}
		None => 50,
	};
	let subject_id = req
		.query
		.get("subject_id")
		.map(|s| s.trim().to_owned())
		.filter(|s| !s.is_empty());
	let page = store
		.page(
			outside,
			tenant,
			AuditFilter {
				subject_id,
				before,
				limit,
			},
		)
		.await?;
	Reply::json(page)
}
