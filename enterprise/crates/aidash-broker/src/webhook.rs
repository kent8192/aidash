//! Verify Duty webhook HMACs inside the Workspace Secret broker's read boundary.
use crate::workspace_secret::{
	BROKER_REJECTED, BROKER_UNAVAILABLE, RATE_LIMITED, WorkspaceSecretBroker, broker_error,
};
use aidash_capability::{KeyMaterialError, webhook};
use aidash_domain::duties::events::MAX_EVENT_BYTES;
use axum::{
	Json,
	body::to_bytes,
	extract::{Request, State},
	http::StatusCode,
	response::{IntoResponse, Response},
};
use std::{
	sync::Arc,
	time::{SystemTime, UNIX_EPOCH},
};

pub(crate) async fn verify(
	State(broker): State<Arc<WorkspaceSecretBroker>>,
	request: Request,
) -> Response {
	let (parts, body) = request.into_parts();
	let token = parts
		.headers
		.get(webhook::TOKEN_HEADER)
		.and_then(|value| value.to_str().ok());
	let now = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_secs();
	let Some(claims) = token.and_then(|token| {
		broker
			.keys
			.verify_webhook(
				token,
				&broker.config.webhook_issuers,
				&webhook::audience(&broker.config.audience),
				now,
			)
			.ok()
	}) else {
		return broker_error(StatusCode::UNAUTHORIZED, BROKER_REJECTED, None);
	};
	let audit = |result: &str| tracing::info!(tenant_id = %claims.tenant_id, workspace_id = %claims.workspace_id, duty_id = %claims.duty_id, result, "webhook_verify");
	if !crate::take_token(
		&broker.buckets,
		(claims.tenant_id, claims.duty_id),
		broker.config.requests_per_second,
		broker.config.burst,
	) {
		audit("rate_limited");
		return broker_error(
			StatusCode::TOO_MANY_REQUESTS,
			RATE_LIMITED,
			Some(claims.jti),
		);
	}
	let Ok(body) = to_bytes(body, MAX_EVENT_BYTES).await else {
		audit("body_refused");
		return StatusCode::PAYLOAD_TOO_LARGE.into_response();
	};
	let resource = format!(
		"projects/{}/secrets/{}{}{}",
		broker.config.byok_project_number,
		broker.config.secret_prefix,
		webhook::SECRET_PREFIX,
		claims.duty_id
	);
	let signature = parts
		.headers
		.get(webhook::SIGNATURE_HEADER)
		.and_then(|value| value.to_str().ok());
	// Do not use the forwarder's payload cache: rotation disables the old version.
	let valid = match broker
		.source
		.access(claims.tenant_id, &resource, &claims.version)
		.await
	{
		Ok(secret) => webhook::verify_sealed(&claims, &secret, &body, signature),
		Err(KeyMaterialError::Unavailable) => false,
		Err(KeyMaterialError::StoreUnavailable) => {
			audit("unavailable");
			return broker_error(
				StatusCode::SERVICE_UNAVAILABLE,
				BROKER_UNAVAILABLE,
				Some(claims.jti),
			);
		}
	};
	audit(if valid { "valid" } else { "invalid" });
	Json(serde_json::json!({"valid": valid})).into_response()
}
