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

pub(super) fn second_cell_settings(url: &str) -> String {
	let second_url = reqwest::Url::parse(url).unwrap();
	let options: std::collections::BTreeMap<_, _> = second_url.query_pairs().into_owned().collect();
	format!(
		"[core.databases.cell_second]\nengine='postgresql'\nhost='{}'\nport={}\nname='cell_test'\nuser='{}'\n\n[core.databases.cell_second.options]\n{}",
		second_url.host_str().unwrap(),
		second_url.port().unwrap(),
		second_url.username(),
		toml::to_string(&options).unwrap(),
	)
}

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
	issue_for(admin, source, 3600).await
}

async fn issue_for(admin: &BrowserMapping, source: &PgPool, lifetime: i64) -> (Uuid, String) {
	let (status, body) = admin
		.send(
			"POST",
			CREDENTIALS,
			json!({"subject":"local-reader", "expires_in_seconds":lifetime}),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	let id = Uuid::parse_str(body["credential"]["id"].as_str().unwrap()).unwrap();
	assert_absent(source, id).await;
	(id, body["token"].as_str().unwrap().to_owned())
}

async fn assert_absent(source: &PgPool, id: Uuid) {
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
}

/// Use the same unprivileged login that the deployed host command requires.
/// The migration owner's certificate is not valid for this command.
pub(super) async fn host_issue(home_url: &str, destination_url: &str, source: &PgPool) -> String {
	let directory = tempfile::tempdir().unwrap();
	let mut command = super::deployment_command(home_url, directory.path());
	std::fs::write(
		directory.path().join("settings/container.toml"),
		second_cell_settings(destination_url),
	)
	.unwrap();
	let output = command
		.args([
			"issue-subject-credential",
			"--tenant",
			"acme",
			"--subject",
			"local-reader",
		])
		.output()
		.await
		.unwrap();
	assert!(
		output.status.success(),
		"{}",
		String::from_utf8_lossy(&output.stderr)
	);
	let result = String::from_utf8(output.stdout).unwrap();
	let mut credentials = result
		.lines()
		.filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
		.filter(|value| value["token"].is_string());
	let issued = credentials.next().expect("host must print its credential");
	assert!(credentials.next().is_none());
	assert_eq!(issued["credential"]["issued_by"], "host_access");
	assert_eq!(issued["credential"]["subject"], "local-reader");
	let id = Uuid::parse_str(issued["credential"]["id"].as_str().unwrap()).unwrap();
	assert_absent(source, id).await;
	issued["token"].as_str().unwrap().to_owned()
}

const MAXIMUM: &str = "/api/tenants/acme/credential-maximum";
const DAY: i64 = 86400;

/// Simulate a two-day-old credential without changing either Cell's clock.
/// Only its live owner has a row. The new deadline has already passed.
pub(super) async fn shorten_at_destination(
	admin: &BrowserMapping,
	source: &PgPool,
	destination: &PgPool,
) -> String {
	let (id, token) = issue_for(admin, source, 60 * DAY).await;
	let created = chrono::Utc::now() - chrono::Duration::days(2);
	let backdate = Query::update()
		.table("authorization_credentials")
		.value("created_at", created)
		.value("expires_at", created + chrono::Duration::days(60))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.to_string(PostgresQueryBuilder);
	let mut tx = aidash_server::database::scope::begin_fixture_deployment(destination)
		.await
		.unwrap();
	assert_eq!(
		sqlx::query(&backdate)
			.execute(&mut *tx)
			.await
			.unwrap()
			.rows_affected(),
		1
	);
	tx.commit().await.unwrap();
	let (status, body) = admin.send("PUT", MAXIMUM, json!({"seconds":DAY})).await;
	assert_eq!(status, 200, "{body}");
	let (status, listed) = admin.send("GET", CREDENTIALS, json!(null)).await;
	assert_eq!(status, 200, "{listed}");
	let row = listed
		.as_array()
		.unwrap()
		.iter()
		.find(|row| row["id"] == json!(id))
		.unwrap();
	assert_eq!(row["end_reason"], "lowered_maximum");
	let created =
		chrono::DateTime::parse_from_rfc3339(row["created_at"].as_str().unwrap()).unwrap();
	let expires =
		chrono::DateTime::parse_from_rfc3339(row["expires_at"].as_str().unwrap()).unwrap();
	assert_eq!((expires - created).num_seconds(), DAY);
	let (status, _) = admin
		.send(
			"POST",
			CREDENTIALS,
			json!({"subject":"local-reader","expires_in_seconds":DAY+1}),
		)
		.await;
	assert_eq!(status, 400);
	token
}

pub(super) async fn unavailable_owner_blocks_reduction(admin: &BrowserMapping) {
	let (status, body) = admin.send("PUT", MAXIMUM, json!({"seconds":DAY/2})).await;
	assert_eq!(status, 503, "{body}");
	let (status, body) = admin.send("GET", MAXIMUM, json!(null)).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["seconds"], DAY);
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

	pub async fn revoked(&self) {
		let path = format!("{}/api/uploads/{}", self.url, self.upload);
		let retry = self
			.client
			.patch(&path)
			.bearer_auth(self.token)
			.header("Tus-Resumable", "1.0.0")
			.header("Upload-Offset", EVIDENCE.len().to_string())
			.header("Content-Type", "application/offset+octet-stream")
			.body(Vec::<u8>::new());
		assert_eq!(retry.send().await.unwrap().status(), 401);
		assert_eq!(
			self.request(self.chat, self.token)
				.send()
				.await
				.unwrap()
				.status(),
			401
		);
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
