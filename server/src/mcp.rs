//! Streamable HTTP MCP Server (`/mcp`) under ADR 0297.
//!
//! An MCP client acts strictly for the signed-in person within their selected Tenants and joined
//! Workspaces. Protocol session state lives in PostgreSQL (`mcp_protocol_sessions`) so stateless
//! `aidash-server` replicas serve requests interchangeably.

mod auth;
mod elicitation;
mod instructions;
mod protocol;
mod tools;

#[cfg(test)]
mod tests;

use crate::{
	Error, Result, Store,
	http::{Request, ResponseBody},
	identity::{
		mcp_token::{authenticate_access_token, www_authenticate_challenge},
		public_origin,
	},
};
use aidash_application::OutsideTx;
use http::{HeaderMap, HeaderValue, StatusCode};
use serde_json::json;
use std::{future::Future, pin::Pin};

/// Execute a short database unit on an isolated `OutsideTx` root (ADR 0234).
pub(super) async fn run_with_outside<T, F>(work: F) -> Result<T>
where
	T: Send + 'static,
	F: for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>
		+ Send
		+ 'static,
{
	crate::database::provider_io::try_isolated_root(work)
		.await
		.map_err(|_| Error::Unavailable("server is shutting down".into()))?
}

/// Entrypoint for `POST /mcp`, `GET /mcp`, and `DELETE /mcp`.
pub async fn respond(store: Store, req: Request) -> Result<ResponseBody> {
	let Some(origin) = public_origin(&store)? else {
		return Err(Error::NotFound("sign-in is not configured".into()));
	};

	let store_auth = store.clone();
	let headers_auth = req.headers.clone();
	let client = run_with_outside(move |outside| {
		Box::pin(
			async move { authenticate_access_token(&store_auth, outside, &headers_auth).await },
		)
	})
	.await?;

	let Some(client) = client else {
		let mut headers = HeaderMap::new();
		let challenge = www_authenticate_challenge(&origin);
		if let Ok(val) = HeaderValue::from_str(&challenge) {
			headers.insert(http::header::WWW_AUTHENTICATE, val);
		}
		return Ok(protocol::json_response(
			StatusCode::UNAUTHORIZED,
			headers,
			json!({ "error": "unauthorized" }),
		));
	};

	match req.method.as_str() {
		"POST" => protocol::handle_post(store, client, req).await,
		"GET" => protocol::handle_get(store, client, req).await,
		"DELETE" => protocol::handle_delete(store, client, req).await,
		_ => {
			let mut headers = HeaderMap::new();
			headers.insert(
				http::header::ALLOW,
				HeaderValue::from_static("POST, GET, DELETE"),
			);
			Ok(protocol::json_response(
				StatusCode::METHOD_NOT_ALLOWED,
				headers,
				json!({ "error": "method not allowed" }),
			))
		}
	}
}
