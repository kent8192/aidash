//! Deployment Administrators' capacity limits (#1168 decisions 1 and 2).
use super::reference_set_tests::{add, file};
use super::*;

#[rstest::rstest]
#[tokio::test]
async fn only_deployment_administrators_set_tenant_storage_and_a_write_over_it_names_usage_and_limit(
	#[future] capability_fixture: CoreFixture,
) {
	let c = Box::pin(capability_fixture).await;
	let admin = common::administrator_token(&c.f.store.pool).await;

	// Unset means no limit, and a Subject can neither read nor set one.
	let (status, body) =
		request(&c.app, &c.token, "GET", "/api/capacity-limits", Value::Null).await;
	assert_eq!(status, 403, "{body}");
	let override_path = "/api/capacity-limits/tenants/acme";
	let (status, body) = request(
		&c.app,
		&c.token,
		"PUT",
		override_path,
		json!({"retained_bytes": 8, "expected_revision": 0}),
	)
	.await;
	assert_eq!(status, 403, "{body}");
	let (status, body) = request(&c.app, &admin, "GET", "/api/capacity-limits", Value::Null).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["deployment"]["retained_bytes"], Value::Null);
	assert_eq!(body["deployment"]["revision"], 0);
	assert_eq!(body["tenants"], json!([]));

	// The Deployment's row, then a Tenant override that comes before it.
	let (status, body) = request(
		&c.app,
		&admin,
		"PUT",
		"/api/capacity-limits/deployment",
		json!({"retained_bytes": 1_u64 << 40, "expected_revision": 0}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["revision"], 1);
	let (status, body) = request(
		&c.app,
		&admin,
		"PUT",
		"/api/capacity-limits/deployment",
		json!({"retained_bytes": 1_u64 << 40, "expected_revision": 0}),
	)
	.await;
	assert_eq!(status, 409, "{body}");
	let (status, body) = request(
		&c.app,
		&admin,
		"PUT",
		override_path,
		json!({"retained_bytes": 0, "expected_revision": 0}),
	)
	.await;
	assert_eq!(status, 400, "{body}");
	let (status, body) = request(
		&c.app,
		&admin,
		"PUT",
		override_path,
		json!({"retained_bytes": 8, "expected_revision": 0}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let (_, listed) = request(&c.app, &admin, "GET", "/api/capacity-limits", Value::Null).await;
	assert_eq!(listed["tenants"][0]["tenant"], "acme");
	assert_eq!(listed["tenants"][0]["retained_bytes"], 8);

	// A write over the override is refused with the usage it would reach and
	// the limit. The upload itself counts against Tenant storage (ADR 0168),
	// so the refusal comes while its bytes arrive.
	let text = "x".repeat(64);
	let metadata = tus_metadata("big.txt", "text/plain", text.as_bytes());
	let length = text.len().to_string();
	let created = tus_request(
		&c.app,
		&c.token,
		"POST",
		"/api/uploads",
		&[("Upload-Length", &length), ("Upload-Metadata", &metadata)],
		&[],
	)
	.await;
	let refused = if created.status_code() == 201 {
		let location = created.header("Location").unwrap().to_owned();
		tus_request(
			&c.app,
			&c.token,
			"PATCH",
			&location,
			&[
				("Upload-Offset", "0"),
				("Content-Type", "application/offset+octet-stream"),
			],
			text.as_bytes(),
		)
		.await
	} else {
		created
	};
	let message = String::from_utf8_lossy(refused.body()).into_owned();
	assert_eq!(refused.status_code(), 409, "{message}");
	assert!(message.contains("STORAGE_QUOTA"), "{message}");
	assert!(message.contains("limit of 8 bytes"), "{message}");

	// Without the override the Deployment's 1 TiB applies.
	let (status, body) = request(&c.app, &admin, "DELETE", override_path, Value::Null).await;
	assert_eq!(status, 200, "{body}");
	let (status, added) = add(&c, &c.token, vec![file("big.txt", &text)]).await;
	assert_eq!(status, 200, "{added}");
	c.close().await;
}
