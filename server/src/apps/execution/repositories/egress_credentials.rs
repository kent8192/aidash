//! A gateway receives only a lookup secret. The database binds the digest to its owner.
use super::super::capabilities::models::egress::EgressCredential;
use crate::{Error, Result, database::native::Transaction, store::Store};
use aidash_application::tenancy::TenancyScope;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reinhardt::db::orm::Model;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub(super) const RUN: &str = "aidash-run-v1";
pub(super) const PREPARATION: &str = "aidash-preparation-v1";
pub(super) const BROWSER: &str = "aidash-browser-v1";
pub(super) const EXTERNAL: &str = "aidash-ea-gw-v1";

pub(super) struct Owner<'a> {
	pub kind: &'static str,
	pub tenant: &'a str,
	pub space: Option<Uuid>,
	pub run: Option<Uuid>,
	pub id: Uuid,
	pub subject: Option<&'a str>,
	/// Whose API key the Gateway injects for an External Agent.
	pub key_owner: Option<aidash_domain::external_agent::SecretOwnerScope>,
	pub expires: Option<i64>,
}

impl Owner<'_> {
	pub async fn issue(&self, tx: &mut Transaction) -> Result<String> {
		let mut random = [0; 32];
		getrandom::fill(&mut random)
			.map_err(|_| Error::Unavailable("Egress credential randomness unavailable".into()))?;
		// The tenant and space route the proxy request. Authentication covers the entire envelope.
		let token = format!(
			"{}.{}.{}.{}.{}",
			self.kind,
			self.space.unwrap_or(Uuid::nil()),
			URL_SAFE_NO_PAD.encode(self.tenant),
			self.id,
			URL_SAFE_NO_PAD.encode(random)
		);
		let row = EgressCredential::build()
			.digest(URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes())))
			.tenant(self.tenant.to_owned())
			.kind(self.kind.to_owned())
			.space_id(self.space)
			.run_id(self.run)
			.owner_id(self.id)
			.subject(self.subject.map(str::to_owned))
			.key_owner(
				self.key_owner
					.map(serde_json::to_value)
					.transpose()?
					.and_then(|owner| owner.as_str().map(str::to_owned)),
			)
			.expires(self.expires)
			.finish();
		EgressCredential::objects()
			.insert_with_executor(&mut **tx, &row)
			.await
			.map_err(reinhardt::core::exception::Error::from)?;
		Ok(token)
	}
}

pub(super) async fn lookup(store: &Store, token: &str) -> Result<EgressCredential> {
	if token.len() > 4096 {
		return Err(Error::Unauthorized);
	}
	let mut fields = token.split('.');
	let kind = fields.next().ok_or(Error::Unauthorized)?;
	let tenant = fields.nth(1).ok_or(Error::Unauthorized)?;
	let tenant = String::from_utf8(
		URL_SAFE_NO_PAD
			.decode(tenant)
			.map_err(|_| Error::Unauthorized)?,
	)
	.map_err(|_| Error::Unauthorized)?;
	let mut tx = store
		.pool
		.begin(&TenancyScope::tenant(&tenant).map_err(|_| Error::Unauthorized)?)
		.await?;
	let row = EgressCredential::objects()
		.filter(EgressCredential::field_tenant().eq(tenant))
		.filter(
			EgressCredential::field_digest()
				.eq(URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))),
		)
		.all_with_executor(&mut *tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.pop()
		.ok_or(Error::Unauthorized)?;
	if row.kind != kind
		|| row
			.expires
			.is_some_and(|expires| chrono::Utc::now().timestamp() >= expires)
	{
		return Err(Error::Unauthorized);
	}
	if let Some(run) = row.run_id() {
		use crate::apps::execution::models::Run;
		use crate::apps::execution::services::states::{RunControl, RunPhase};
		let active = Run::objects()
			.filter(Run::field_id().eq(run))
			.filter(Run::field_tenant().eq(row.tenant.clone()))
			.all_with_executor(&mut *tx)
			.await
			.map_err(reinhardt::core::exception::Error::from)?
			.pop()
			.is_some_and(|r| {
				// ADR 0148 lets Background processes keep the Run's command
				// credential after normal completion. Runner deadlines and the
				// gateway's Run revocation check still apply.
				!matches!(r.phase, RunPhase::Failed | RunPhase::Cancelled)
					&& r.control != RunControl::Cancelled
					&& (r.phase != RunPhase::Completed || kind == RUN)
			});
		if !active {
			return Err(Error::Forbidden);
		}
	}
	if row.kind == PREPARATION {
		use crate::apps::execution::capabilities::models::CoreOperations;
		let active = CoreOperations::objects()
			.filter(CoreOperations::field_id().eq(row.owner_id))
			.filter(CoreOperations::field_tenant().eq(row.tenant.clone()))
			.filter(CoreOperations::field_state().eq("running".to_owned()))
			.all_with_executor(&mut *tx)
			.await
			.map_err(reinhardt::core::exception::Error::from)?;
		if active.is_empty() {
			return Err(Error::Forbidden);
		}
	}
	tx.commit().await?;
	Ok(row)
}
