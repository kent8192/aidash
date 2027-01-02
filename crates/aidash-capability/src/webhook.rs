//! A capability to verify one Duty webhook against a pinned Secret Manager version.
use crate::{Failure, PublicKeys, SignError, TOKEN_TTL_SECS, TokenSigner, jws};
use aidash_domain::ids::TenantId;
use hmac::{Hmac, Mac};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::BTreeMap;
use uuid::Uuid;
use zeroize::Zeroizing;

const TOKEN_TYPE: &str = "aidash-webhook-verify+jwt";
pub const VERIFY_PATH: &str = "/v1/webhooks/verify";
pub const TOKEN_HEADER: &str = "x-aidash-webhook-verify";
pub const SIGNATURE_HEADER: &str = "x-aidash-signature";
pub const SECRET_PREFIX: &str = "webhook-";

pub fn audience(workspace_secret_audience: &str) -> String {
	format!("{workspace_secret_audience}:webhook-verify")
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Claims {
	pub iss: String,
	pub aud: String,
	pub iat: u64,
	pub exp: u64,
	pub jti: Uuid,
	pub kid: String,
	pub tenant_id: TenantId,
	pub workspace_id: Uuid,
	pub duty_id: Uuid,
	pub version: String,
}

pub async fn mint(claims: &Claims, signer: &dyn TokenSigner) -> Result<SecretString, SignError> {
	jws::mint(claims, TOKEN_TYPE, &claims.kid, signer).await
}

impl PublicKeys {
	pub fn verify_webhook(
		&self,
		token: &str,
		issuers: &BTreeMap<String, String>,
		audience: &str,
		now: u64,
	) -> Result<Claims, Failure> {
		let (kid, claims): (String, Claims) =
			jws::verify(token, TOKEN_TYPE, self).map_err(Failure::from)?;
		if claims.kid != kid {
			return Err(Failure::UnknownKid);
		}
		if issuers.get(&kid).ok_or(Failure::UnknownKid)? != &claims.iss || claims.aud != audience {
			return Err(Failure::Audience);
		}
		if now >= claims.exp {
			return Err(Failure::Expired);
		}
		if claims.tenant_id.get().is_nil() {
			return Err(Failure::Tenant);
		}
		if claims.workspace_id.is_nil() {
			return Err(Failure::Workspace);
		}
		if claims.iat > now
			|| claims.exp <= claims.iat
			|| claims.exp - claims.iat > TOKEN_TTL_SECS
			|| claims.jti.is_nil()
			|| claims.duty_id.is_nil()
			|| !crate::connection::version_valid(&claims.version)
		{
			return Err(Failure::ClaimViolation);
		}
		Ok(claims)
	}
}

#[derive(Serialize)]
struct SecretPayload<'a> {
	tenant_id: TenantId,
	workspace_id: Uuid,
	duty_id: Uuid,
	value: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSecret {
	tenant_id: TenantId,
	workspace_id: Uuid,
	duty_id: Uuid,
	value: SecretString,
}

pub fn seal(
	tenant_id: TenantId,
	workspace_id: Uuid,
	duty_id: Uuid,
	value: &SecretString,
) -> Result<Zeroizing<Vec<u8>>, serde_json::Error> {
	serde_json::to_vec(&SecretPayload {
		tenant_id,
		workspace_id,
		duty_id,
		value: value.expose_secret(),
	})
	.map(Zeroizing::new)
}

pub fn verify_sealed(claims: &Claims, bytes: &[u8], body: &[u8], signature: Option<&str>) -> bool {
	serde_json::from_slice::<StoredSecret>(bytes).is_ok_and(|stored| {
		stored.tenant_id == claims.tenant_id
			&& stored.workspace_id == claims.workspace_id
			&& stored.duty_id == claims.duty_id
			&& signature_valid(stored.value.expose_secret(), body, signature)
	})
}

/// Check the HMAC over the exact request body in constant time.
pub fn signature_valid(secret: &str, body: &[u8], signature: Option<&str>) -> bool {
	let Some(tag) = signature.and_then(|value| value.trim().strip_prefix("sha256=")) else {
		return false;
	};
	if tag.len() != 64 {
		return false;
	}
	let mut bytes = [0; 32];
	for (index, byte) in bytes.iter_mut().enumerate() {
		let Some(decoded) = tag
			.get(index * 2..index * 2 + 2)
			.and_then(|hex| u8::from_str_radix(hex, 16).ok())
		else {
			return false;
		};
		*byte = decoded;
	}
	let mut mac =
		Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts every key length");
	mac.update(body);
	mac.verify_slice(&bytes).is_ok()
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::InMemorySigner;

	#[tokio::test]
	async fn a_webhook_requires_the_signed_tenant_workspace_duty_and_exact_body() {
		let signer = InMemorySigner::new("key".into(), [9; 32]);
		let mut keys = PublicKeys::default();
		keys.insert("key".into(), signer.public_key());
		let issuers = BTreeMap::from([("key".into(), "server".into())]);
		let mut claims = Claims {
			iss: "server".into(),
			aud: audience("workspace-secret"),
			iat: 100,
			exp: 160,
			jti: Uuid::new_v4(),
			kid: "key".into(),
			tenant_id: Uuid::new_v4().into(),
			workspace_id: Uuid::new_v4(),
			duty_id: Uuid::now_v7(),
			version: "2".into(),
		};
		let token = mint(&claims, &signer).await.unwrap();
		let verified = keys
			.verify_webhook(token.expose_secret(), &issuers, &claims.aud, 100)
			.unwrap();
		// HMAC-SHA256 test vector from RFC 4231, test case 2.
		let body = b"what do ya want for nothing?";
		let signature =
			Some("sha256=5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
		let (tenant, workspace, duty) = (claims.tenant_id, claims.workspace_id, claims.duty_id);
		for (tenant, workspace, duty, accepted) in [
			(tenant, workspace, duty, true),
			(Uuid::new_v4().into(), workspace, duty, false),
			(tenant, Uuid::new_v4(), duty, false),
			(tenant, workspace, Uuid::now_v7(), false),
		] {
			let bytes = seal(tenant, workspace, duty, &"Jefe".into()).unwrap();
			assert_eq!(verify_sealed(&verified, &bytes, body, signature), accepted);
			assert!(!verify_sealed(&verified, &bytes, b"changed", signature));
		}
		for invalid in ["latest", "01", "9223372036854775808"] {
			claims.version = invalid.into();
			let token = mint(&claims, &signer).await.unwrap();
			assert!(matches!(
				keys.verify_webhook(token.expose_secret(), &issuers, &claims.aud, 100),
				Err(Failure::ClaimViolation)
			));
		}
		claims.version = "2".into();
		claims.tenant_id = Uuid::nil().into();
		let token = mint(&claims, &signer).await.unwrap();
		assert!(matches!(
			keys.verify_webhook(token.expose_secret(), &issuers, &claims.aud, 100),
			Err(Failure::Tenant)
		));
	}
}
