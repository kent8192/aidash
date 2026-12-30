//! The token that the Pod of one External Agent turn shows to the internal control API (ADR 0288).
//!
//! The server signs it for one Operation and is the only one to read it, so its own signing key is
//! enough and no broker takes part. The token proves which Run asks. Whether that Run may still act
//! is in the database: check [`AcpOperationClaims::authority`] against the lease on every call.
use crate::{Failure, jws};
use aidash_domain::RunAuthority;
use aidash_domain::ids::{ExecutionGeneration, OperationId, RunId, TaskId, TenantId, WorkspaceId};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

/// The signature covers it, so no other token of the same key passes as this kind.
const PREFIX: &str = "acp.v1.";
/// A turn takes an hour at most, and its Pod then has nine minutes to save its files and report.
pub const MAX_LIFETIME_SECS: u64 = 3_600 + 540;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpOperationClaims {
	pub tenant_id: TenantId,
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub run_id: RunId,
	pub execution_generation: ExecutionGeneration,
	/// The one Operation whose control routes accept the token.
	pub operation_id: OperationId,
	pub iat: u64,
	pub exp: u64,
}

impl AcpOperationClaims {
	/// The lease under which the Run asks.
	pub fn authority(&self) -> RunAuthority {
		RunAuthority {
			workspace_id: self.workspace_id,
			task_id: self.task_id,
			run_id: self.run_id,
			generation: self.execution_generation,
		}
	}

	fn validate(&self) -> Result<(), Failure> {
		if self.tenant_id.get().is_nil() {
			return Err(Failure::Tenant);
		}
		if self.workspace_id.get().is_nil() {
			return Err(Failure::Workspace);
		}
		if self.task_id.get().is_nil()
			|| self.run_id.get().is_nil()
			|| self.operation_id.get().is_nil()
			|| self.execution_generation == ExecutionGeneration::FIRST
			|| self.exp <= self.iat
			|| self.exp - self.iat > MAX_LIFETIME_SECS
		{
			return Err(Failure::ClaimViolation);
		}
		Ok(())
	}
}

/// Refuses to sign what [`verify`] would refuse.
pub fn mint(claims: &AcpOperationClaims, key: &[u8; 32]) -> Result<SecretString, Failure> {
	claims.validate()?;
	let payload = jws::encode(claims).map_err(|_| Failure::ClaimViolation)?;
	let tag = URL_SAFE_NO_PAD.encode(mac(key, &payload).finalize().into_bytes());
	Ok(format!("{PREFIX}{payload}.{tag}").into())
}

/// `operation` is the one that the request names.
pub fn verify(
	token: &str,
	key: &[u8; 32],
	operation: OperationId,
	now: u64,
) -> Result<AcpOperationClaims, Failure> {
	let (payload, tag) = token
		.strip_prefix(PREFIX)
		.filter(|rest| rest.len() <= jws::MAX_TOKEN_LEN)
		.and_then(|rest| rest.split_once('.'))
		.ok_or(Failure::InvalidSignature)?;
	let tag = URL_SAFE_NO_PAD
		.decode(tag)
		.map_err(|_| Failure::InvalidSignature)?;
	mac(key, payload)
		.verify_slice(&tag)
		.map_err(|_| Failure::InvalidSignature)?;
	let claims: AcpOperationClaims = jws::decode(payload)?;
	if now >= claims.exp {
		return Err(Failure::Expired);
	}
	if claims.iat > now {
		return Err(Failure::ClaimViolation);
	}
	claims.validate()?;
	if claims.operation_id != operation {
		return Err(Failure::Operation);
	}
	Ok(claims)
}

fn mac(key: &[u8; 32], payload: &str) -> Hmac<Sha256> {
	let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts every key length");
	mac.update(PREFIX.as_bytes());
	mac.update(payload.as_bytes());
	mac
}

#[cfg(test)]
mod tests;
