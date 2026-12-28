use super::*;

#[test]
fn unreferenced_blobs_page_query_orders_and_resumes_by_keyset_without_locking() {
	let first =
		unreferenced_blobs_page_query(None, BLOB_RECLAIM_BATCH).to_string(PostgresQueryBuilder);
	assert!(
		!first.contains(concat!("FOR ", "UPDATE"))
			&& !first.contains(concat!("FOR NO KEY ", "UPDATE")),
		"unreferenced blob discovery must stay unlocked: {first}"
	);
	assert!(
		first.ends_with(r#"ORDER BY "tenant" ASC, "digest" ASC LIMIT 16"#),
		"{first}"
	);
	assert!(!first.contains(r#""tenant" > 'acme'"#), "{first}");

	let resumed = unreferenced_blobs_page_query(Some(("acme", "sha256:abc")), BLOB_RECLAIM_BATCH)
		.to_string(PostgresQueryBuilder);
	assert!(resumed.contains(r#""tenant" > 'acme'"#), "{resumed}");
	assert!(
		resumed.contains(r#"("tenant" = 'acme' AND "digest" > 'sha256:abc')"#),
		"{resumed}"
	);
	assert!(
		resumed.ends_with(r#"ORDER BY "tenant" ASC, "digest" ASC LIMIT 16"#),
		"{resumed}"
	);
}
