//! Reconcile from a receipt only while the same caller still has write authority.
use super::{
	channel_attachments::tus_upload,
	channel_fixtures::{ScopedChannel, request, scoped_channel},
};
use aidash_domain::nodes::NodeName;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::{Value, json};
use uuid::Uuid;

async fn published(s: &ScopedChannel) -> (String, Value, Value) {
	let id = tus_upload(&s.app, &s.token, "page.txt", "text/plain", b"one").await;
	let url = format!("/api/nodes/{}/drive", NodeName::derived("acme"));
	let body = json!({
		"upload_id": id,
		"path":"books/page.txt",
		"base_version":"new",
		"index":false,
	});
	let (status, receipt) = request(
		&s.app,
		&s.token,
		"POST",
		&format!("{url}/uploads"),
		body.clone(),
	)
	.await;
	assert_eq!(status, 200, "{receipt}");
	assert_eq!(receipt["status"], "published", "{receipt}");
	(url, body, receipt)
}

#[rstest::rstest]
#[tokio::test]
async fn drive_upload_replay_binds_inputs_and_current_authority(
	#[future] scoped_channel: ScopedChannel,
) {
	let mut s = Box::pin(scoped_channel).await;
	let (url, body, receipt) = published(&s).await;
	let uploads = format!("{url}/uploads");
	// The client loses the response, then submits the same completed upload.
	let replay = request(&s.app, &s.token, "POST", &uploads, body.clone()).await;
	assert_eq!(replay, (200, receipt.clone()));
	for (field, value) in [
		("base_version", json!(1)),
		("index", json!(true)),
		("path", json!("other.txt")),
	] {
		let mut changed = body.clone();
		changed[field] = value;
		let (status, error) = request(&s.app, &s.token, "POST", &uploads, changed).await;
		assert_eq!(status, 409, "changed {field}: {error}");
		assert!(error.to_string().contains("UPLOAD_CLAIMED"), "{error}");
	}
	let (status, state) = request(&s.app, &s.token, "GET", &url, Value::Null).await;
	assert_eq!(status, 200, "{state}");
	assert_eq!(state["drive"]["head"], receipt["version"]["version"]);
	assert_eq!(state["files"].as_array().unwrap().len(), 1);

	let admin = crate::endpoint::administrator_token(&s.app.runtime.store.pool).await;
	s.policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"deny-drive-write", "effect":"deny", "subjects":{"ids":["alice"]},
		"actions":["node.use"],"resources":{"kinds":["node"]}
	}));
	let (status, result) = request(
		&s.app,
		&admin,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":1,"bundle":s.policy}),
	)
	.await;
	assert_eq!(status, 200, "{result}");
	let (status, error) = request(&s.app, &s.token, "POST", &uploads, body).await;
	assert_eq!(status, 403, "{error}");
	assert!(error.get("version").is_none(), "{error}");
}

#[rstest::rstest]
#[tokio::test]
async fn missing_receipt_cannot_publish_an_empty_drive_version(
	#[future] scoped_channel: ScopedChannel,
) {
	let s = Box::pin(scoped_channel).await;
	let (url, body, receipt) = published(&s).await;
	// Simulate a claim surviving without a matching operation receipt.
	let operation: Uuid = body["upload_id"].as_str().unwrap().parse().unwrap();
	let missing = Query::update()
		.table(Alias::new("drive_versions"))
		.value_expr(Alias::new("operation_id"), Expr::value(None::<Uuid>))
		.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value("acme")))
		.and_where(Expr::col(Alias::new("operation_id")).eq(Expr::value(operation)))
		.to_string(PostgresQueryBuilder);
	assert_eq!(
		sqlx::query(&missing)
			.execute(s.app.runtime.store.pool.fixture_driver())
			.await
			.unwrap()
			.rows_affected(),
		1
	);
	let (status, error) = request(&s.app, &s.token, "POST", &format!("{url}/uploads"), body).await;
	assert_eq!(status, 409, "{error}");
	assert!(
		error.to_string().contains("DRIVE_PUBLICATION_UNCONFIRMED"),
		"{error}"
	);
	let (status, state) = request(&s.app, &s.token, "GET", &url, Value::Null).await;
	assert_eq!(status, 200, "{state}");
	assert_eq!(state["drive"]["head"], receipt["version"]["version"]);
	assert_eq!(state["versions"].as_array().unwrap().len(), 1);
}

#[rstest::rstest]
#[tokio::test]
async fn a_drive_restore_can_be_checked_by_reading_after_a_lost_reply(
	#[future] scoped_channel: ScopedChannel,
) {
	let s = Box::pin(scoped_channel).await;
	let (url, _, receipt) = published(&s).await;
	let base = receipt["version"]["version"].as_i64().unwrap();
	let (status, trash) = request(
		&s.app,
		&s.token,
		"POST",
		&url,
		json!({"action":"trash","path":"books/page.txt","base_version":base}),
	)
	.await;
	assert_eq!(status, 200, "{trash}");
	assert_eq!(trash["status"], "published");
	let (status, state) = request(&s.app, &s.token, "GET", &url, Value::Null).await;
	assert_eq!(status, 200, "{state}");
	let id = state["trash"][0]["id"].as_str().unwrap();
	// Discard the reply. No reliable request ID exists for this manual change.
	drop(
		request(
			&s.app,
			&s.token,
			"POST",
			&url,
			json!({"action":"restore","id":id,"base_version":"new"}),
		)
		.await,
	);
	let (status, after) = request(
		&s.app,
		&s.token,
		"GET",
		&format!("{url}?prefix=books"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{after}");
	assert_eq!(after["drive"]["head"], base + 2);
	assert_eq!(after["files"][0]["path"], "books/page.txt");
	assert_eq!(after["trash"], json!([]));
}
