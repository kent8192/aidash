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

#[path = "tus.rs"]
mod tus;

const EVIDENCE: &[u8] = b"Evidence for the moved channel";

pub(super) async fn upload(url: &str, token: &str) -> Uuid {
	let client = reinhardt::test::fixtures::api_client_from_url(url);
	client
		.set_header("Authorization", &format!("Bearer {token}"))
		.await
		.unwrap();
	tus::tus_upload(&client, "evidence.txt", "text/plain", EVIDENCE)
		.await
		.parse()
		.unwrap()
}

pub(super) struct Attachment<'a> {
	pub client: &'a reqwest::Client,
	pub url: &'a str,
	pub chat: Uuid,
	pub upload: Uuid,
	pub token: &'a str,
}

impl Attachment<'_> {
	fn request(&self, thread: Uuid, bearer: &str) -> reqwest::RequestBuilder {
		self.client
			.post(format!("{}/api/threads/{thread}/attachments", self.url))
			.bearer_auth(bearer)
			.json(&json!({"upload_id": self.upload, "description": null}))
	}

	async fn attach(&self) -> Uuid {
		let response = self.request(self.chat, self.token).send().await.unwrap();
		let status = response.status();
		let body = response.json::<serde_json::Value>().await.unwrap();
		assert_eq!(status, 200, "{body}");
		body["id"].as_str().unwrap().parse().unwrap()
	}

	pub async fn publish(&self, other_user: &str, other_thread: Uuid) -> Uuid {
		// A caller with the same channel permissions cannot take another
		// person's upload, nor can the owner spend it on a second Thread.
		assert_eq!(
			self.request(self.chat, other_user)
				.send()
				.await
				.unwrap()
				.status(),
			404
		);
		let id = self.attach().await;
		let denied = self.request(other_thread, self.token).send().await.unwrap();
		assert_eq!(denied.status(), 409);
		assert!(denied.text().await.unwrap().contains("UPLOAD_CLAIMED"));
		let message = self
			.client
			.post(format!(
				"{}/api/threads/{}/channel-messages",
				self.url, self.chat
			))
			.bearer_auth(self.token)
			.json(
				&json!({"content":"Evidence","idempotency_key":Uuid::new_v4(),"attachment_ids":[id]}),
			)
			.send()
			.await
			.unwrap()
			.error_for_status()
			.unwrap()
			.json::<serde_json::Value>()
			.await
			.unwrap();
		assert_eq!(message["attachments"][0]["id"], json!(id));
		id
	}

	pub async fn verify(&self, pool: &PgPool, id: Uuid) {
		assert_eq!(self.attach().await, id);
		let bytes = self
			.client
			.get(format!(
				"{}/api/threads/{}/attachments/{id}",
				self.url, self.chat
			))
			.bearer_auth(self.token)
			.send()
			.await
			.unwrap()
			.error_for_status()
			.unwrap()
			.bytes()
			.await
			.unwrap();
		assert_eq!(bytes.as_ref(), EVIDENCE);
		let query = Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("channel_attachments"))
			.and_where(Expr::col("thread_id").eq(Expr::value(self.chat)))
			.and_where(Expr::col("idempotency_key").eq(Expr::value(self.upload)))
			.to_string(PostgresQueryBuilder);
		let mut tx = aidash_server::database::scope::begin_fixture_deployment(pool)
			.await
			.unwrap();
		let records = sqlx::query_scalar::<_, Uuid>(&query)
			.fetch_all(&mut *tx)
			.await
			.unwrap();
		assert_eq!(records, [id]);
		// Both collectors must see the shared digest even after TUS expiry.
		let references = Query::select()
			.column("id")
			.from("core_blob_references")
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("holder_kind").eq("cell_attachment"))
			.and_where(
				Expr::col("digest").eq(aidash_server::capabilities::objects::digest(EVIDENCE)),
			)
			.to_string(PostgresQueryBuilder);
		assert_eq!(
			sqlx::query(&references)
				.fetch_all(&mut *tx)
				.await
				.unwrap()
				.len(),
			1
		);
		tx.commit().await.unwrap();
	}
}
