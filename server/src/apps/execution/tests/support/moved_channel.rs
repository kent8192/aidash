//! HTTP probes for the two-database Node move fixture.
#[path = "browser_context.rs"]
mod browser_context;
#[path = "tenant_roots.rs"]
mod tenant_roots;

use browser_context::BrowserMapping;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

const CREDENTIALS: &str = "/api/authorization/acme/credentials";

pub(super) async fn administrator(
	runtime: &aidash_server::federation::Federation,
	context: &reinhardt::InjectionContext,
	url: &str,
) -> BrowserMapping {
	BrowserMapping::on(
		runtime,
		context,
		std::sync::Arc::new(reinhardt::test::fixtures::api_client_from_url(url)),
		"acme",
		"alice",
	)
	.await
}

pub(super) async fn issue(admin: &BrowserMapping, source: &PgPool) -> (Uuid, String) {
	let (status, body) = admin
		.send(
			"POST",
			CREDENTIALS,
			json!({"subject":"local-reader", "expires_in_seconds":3600}),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	let id = Uuid::parse_str(body["credential"]["id"].as_str().unwrap()).unwrap();
	let query = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("authorization_credentials"))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.to_string(PostgresQueryBuilder);
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(source)
		.await
		.unwrap();
	assert!(
		sqlx::query(&query)
			.fetch_optional(&mut *tx)
			.await
			.unwrap()
			.is_none()
	);
	tx.commit().await.unwrap();
	(id, body["token"].as_str().unwrap().to_owned())
}

pub(super) async fn revoke(admin: &BrowserMapping, id: Uuid) {
	let (status, body) = admin
		.send("POST", &format!("{CREDENTIALS}/{id}/revoke"), json!({}))
		.await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["id"], json!(id));
	assert!(body["revoked_at"].is_string(), "{body}");
}

pub(super) async fn assert_active(admin: &BrowserMapping, live: Uuid, retired: Uuid) {
	let (status, page) = admin
		.send("GET", &format!("{CREDENTIALS}?active=true"), json!(null))
		.await;
	assert_eq!(status, 200, "{page}");
	let rows = page.as_array().unwrap();
	assert!(rows.iter().any(|row| row["id"] == json!(live)), "{page}");
	assert!(rows.iter().all(|row| row["id"] != json!(retired)), "{page}");
}
