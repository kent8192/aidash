//! Resumable uploads (tus 1.0, ADR 0168) through the real router.
use super::*;
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};

async fn count(c: &CoreFixture, table: &str) -> i64 {
	sqlx::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::count(
				Expr::col(Alias::new("id")).into(),
			))
			.from(Alias::new(table))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(c.f.store.pool.fixture_driver())
	.await
	.unwrap()
}

fn body(response: &reinhardt::test::TestResponse) -> String {
	String::from_utf8_lossy(response.body()).into_owned()
}

const OCTETS: (&str, &str) = ("Content-Type", "application/offset+octet-stream");

#[rstest::rstest]
#[tokio::test]
async fn an_upload_resumes_at_the_server_offset_and_assembles_once(
	#[future] capability_fixture: CoreFixture,
) {
	// Arrange: a file larger than one part, named in Japanese as the books are.
	let c = Box::pin(capability_fixture).await;
	let bytes = [vec![b'x'; 4 << 20], b"end".to_vec()].concat();
	let length = bytes.len().to_string();
	let metadata = tus_metadata("ビジネス書.txt", "text/plain", &bytes);
	let discovery = c
		.app
		.api_http
		.request("OPTIONS".parse().unwrap(), "/api/uploads")
		.send()
		.await
		.unwrap();
	assert_eq!(discovery.header("Tus-Version"), Some("1.0.0"));
	assert_eq!(
		discovery.header("Tus-Extension"),
		Some("creation,termination,expiration")
	);
	let unversioned = c
		.app
		.api_http
		.request("POST".parse().unwrap(), "/api/uploads")
		.header("Authorization", format!("Bearer {}", c.token))
		.header("Upload-Length", length.clone())
		.send()
		.await
		.unwrap();
	assert_eq!(unversioned.status_code(), 412, "{}", body(&unversioned));

	// Act + Assert: creation.
	let created = tus_request(
		&c.app,
		&c.token,
		"POST",
		"/api/uploads",
		&[("Upload-Length", &length), ("Upload-Metadata", &metadata)],
		&[],
	)
	.await;
	assert_eq!(created.status_code(), 201, "{}", body(&created));
	assert_eq!(created.header("Tus-Resumable"), Some("1.0.0"));
	assert!(created.header("Upload-Expires").unwrap().ends_with(" GMT"));
	let location = created.header("Location").unwrap().to_owned();
	let upload_id: Uuid = location
		.strip_prefix("/api/uploads/")
		.unwrap()
		.parse()
		.unwrap();
	let status = tus_request(&c.app, &c.token, "HEAD", &location, &[], &[]).await;
	assert_eq!(status.status_code(), 200);
	assert_eq!(status.header("Upload-Offset"), Some("0"));
	assert_eq!(status.header("Upload-Length"), Some(length.as_str()));
	assert_eq!(status.header("Cache-Control"), Some("no-store"));

	// A PATCH must say what it carries and start where the server is.
	let untyped = tus_request(
		&c.app,
		&c.token,
		"PATCH",
		&location,
		&[("Upload-Offset", "0")],
		b"x",
	)
	.await;
	assert_eq!(untyped.status_code(), 415, "{}", body(&untyped));
	let ahead = tus_request(
		&c.app,
		&c.token,
		"PATCH",
		&location,
		&[("Upload-Offset", "5"), OCTETS],
		b"x",
	)
	.await;
	assert_eq!(ahead.status_code(), 409, "{}", body(&ahead));

	let first = tus_request(
		&c.app,
		&c.token,
		"PATCH",
		&location,
		&[("Upload-Offset", "0"), OCTETS],
		&bytes[..4 << 20],
	)
	.await;
	assert_eq!(first.status_code(), 204, "{}", body(&first));
	assert_eq!(
		first.header("Upload-Offset"),
		Some((4 << 20).to_string().as_str())
	);
	assert_eq!(count(&c, "core_tus_upload_parts").await, 1);
	// A replay of a part the server already has is not appended again.
	let replay = tus_request(
		&c.app,
		&c.token,
		"PATCH",
		&location,
		&[("Upload-Offset", "0"), OCTETS],
		&bytes[..4 << 20],
	)
	.await;
	assert_eq!(replay.status_code(), 409, "{}", body(&replay));
	let past = tus_request(
		&c.app,
		&c.token,
		"PATCH",
		&location,
		&[("Upload-Offset", &(4 << 20).to_string()), OCTETS],
		b"end and more",
	)
	.await;
	assert_eq!(past.status_code(), 400, "{}", body(&past));
	let last = tus_request(
		&c.app,
		&c.token,
		"PATCH",
		&location,
		&[("Upload-Offset", &(4 << 20).to_string()), OCTETS],
		&bytes[4 << 20..],
	)
	.await;
	assert_eq!(last.status_code(), 204, "{}", body(&last));
	assert_eq!(last.header("Upload-Offset"), Some(length.as_str()));
	// Assembly verified the digest and dropped the parts.
	assert_eq!(count(&c, "core_tus_upload_parts").await, 0);
	let digest: Option<String> = sqlx::query_scalar("SELECT digest FROM core_tus_uploads")
		.fetch_one(c.f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(
		digest.as_deref(),
		Some(aidash_server::capabilities::objects::digest(&bytes).as_str())
	);

	// Another person of the same Tenant cannot see it.
	let bob = common::issued_credential(&c.f.store, "acme", "bob").await;
	let other = tus_request(
		&c.app,
		bob["token"].as_str().unwrap(),
		"HEAD",
		&location,
		&[],
		&[],
	)
	.await;
	assert_eq!(other.status_code(), 404);

	// A consumer takes it once; taking it again answers the same.
	let take = json!({"upload_id": upload_id, "path": "books/ビジネス書.txt"});
	let (status, added) = request(&c.app, &c.token, "POST", "/api/references", take.clone()).await;
	assert_eq!(status, 200, "{added}");
	assert_eq!(added["reused"], false);
	assert_eq!(added["reference"]["state"], "ready");
	assert_eq!(added["reference"]["name"], "ビジネス書.txt");
	assert_eq!(added["reference"]["size"], bytes.len());
	assert_eq!(added["attachment"]["path"], "books/ビジネス書.txt");
	let (status, again) = request(&c.app, &c.token, "POST", "/api/references", take).await;
	assert_eq!(status, 200, "{again}");
	assert_eq!(
		again["reference"]["reference_id"],
		added["reference"]["reference_id"]
	);
	assert_eq!(
		count(&c, "core_objects").await,
		1,
		"the original is adopted once"
	);

	// The same content uploaded again returns the existing Reference.
	let (status, reused) = tus_reference(&c.app, &c.token, "copy.txt", "text/plain", &bytes).await;
	assert_eq!(status, 200, "{reused}");
	assert_eq!(reused["reused"], true);
	assert_eq!(
		reused["reference"]["reference_id"],
		added["reference"]["reference_id"]
	);

	// Termination removes the upload.
	let removed = tus_request(&c.app, &c.token, "DELETE", &location, &[], &[]).await;
	assert_eq!(removed.status_code(), 204, "{}", body(&removed));
	let gone = tus_request(&c.app, &c.token, "HEAD", &location, &[], &[]).await;
	assert_eq!(gone.status_code(), 404);
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn corrupt_storage_does_not_discard_a_resumable_upload(
	#[future] capability_fixture: CoreFixture,
) {
	let c = Box::pin(capability_fixture).await;
	let metadata = tus_metadata("recover.txt", "text/plain", b"abcd");
	let created = tus_request(
		&c.app,
		&c.token,
		"POST",
		"/api/uploads",
		&[("Upload-Length", "4"), ("Upload-Metadata", &metadata)],
		&[],
	)
	.await;
	assert_eq!(created.status_code(), 201, "{}", body(&created));
	let location = created.header("Location").unwrap();
	let send = async |offset: &str, bytes: &[u8]| {
		tus_request(
			&c.app,
			&c.token,
			"PATCH",
			location,
			&[("Upload-Offset", offset), OCTETS],
			bytes,
		)
		.await
	};
	let first = send("0", b"ab").await;
	assert_eq!(first.status_code(), 204, "{}", body(&first));
	// A same-length storage fault passes the span checks. The user's digest
	// is correct and must still be usable after the part is restored.
	let hash = aidash_server::capabilities::objects::digest(b"ab");
	let path = super::lifecycle_tests::blob_path(&c, &hash);
	tokio::fs::write(&path, b"xx").await.unwrap();
	let failed = send("2", b"cd").await;
	assert_eq!(failed.status_code(), 409, "{}", body(&failed));
	assert!(body(&failed).contains("UPLOAD_PART_UNAVAILABLE"));
	let head = tus_request(&c.app, &c.token, "HEAD", location, &[], &[]).await;
	assert_eq!(head.header("Upload-Offset"), Some("4"));
	assert_eq!(count(&c, "core_tus_upload_parts").await, 2);
	tokio::fs::write(&path, b"ab").await.unwrap();
	tokio::time::timeout(std::time::Duration::from_secs(10), async {
		while count(&c, "core_blob_uploads").await != 0 {
			tokio::time::sleep(std::time::Duration::from_millis(25)).await;
		}
	})
	.await
	.expect("failed transfer did not release ownership");
	let resumed = send("4", &[]).await;
	assert_eq!(resumed.status_code(), 204, "{}", body(&resumed));
	assert_eq!(count(&c, "core_tus_upload_parts").await, 0);
	let whole = aidash_server::capabilities::objects::digest(b"abcd");
	assert_eq!(
		tokio::fs::read(super::lifecycle_tests::blob_path(&c, &whole))
			.await
			.unwrap(),
		b"abcd"
	);
	c.close().await;
}

/// An assembly that finds its upload expired when it comes to publish gives
/// its reservation back: the Tenant's next assembly need not wait for the lease.
#[rstest::rstest]
#[tokio::test]
async fn an_assembly_that_publishes_nothing_returns_the_tenants_turn(
	#[future] capability_fixture: CoreFixture,
) {
	let c = Box::pin(capability_fixture).await;
	// Only the owner may change the schema.
	let owner = common::owner_pool(c.f.store.pool.fixture_driver()).await;
	for statement in [
		"CREATE FUNCTION expire_assembled() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
		 UPDATE core_tus_uploads SET expires_at = created_at + interval '1 microsecond' \
		 WHERE tenant = NEW.tenant AND id = NEW.tus_id; RETURN NEW; END $$",
		"CREATE TRIGGER expire_assembled AFTER UPDATE OF digest ON core_blob_uploads \
		 FOR EACH ROW WHEN (NEW.assembling AND NEW.digest IS NOT NULL) \
		 EXECUTE FUNCTION expire_assembled()",
	] {
		sqlx::query(statement).execute(&owner).await.unwrap();
	}
	owner.close().await;
	let metadata = tus_metadata("late.txt", "text/plain", b"abcd");
	let created = tus_request(
		&c.app,
		&c.token,
		"POST",
		"/api/uploads",
		&[("Upload-Length", "4"), ("Upload-Metadata", &metadata)],
		&[],
	)
	.await;
	assert_eq!(created.status_code(), 201, "{}", body(&created));
	let expired = tus_request(
		&c.app,
		&c.token,
		"PATCH",
		created.header("Location").unwrap(),
		&[("Upload-Offset", "0"), OCTETS],
		b"abcd",
	)
	.await;
	assert_ne!(expired.status_code(), 204, "{}", body(&expired));
	assert_eq!(count(&c, "core_objects").await, 0);
	tokio::time::timeout(std::time::Duration::from_secs(10), async {
		while count(&c, "core_blob_uploads").await != 0 {
			tokio::time::sleep(std::time::Duration::from_millis(25)).await;
		}
	})
	.await
	.expect("an assembly that published nothing kept its reservation");
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn an_upload_whose_bytes_miss_its_digest_is_removed(
	#[future] capability_fixture: CoreFixture,
) {
	let c = Box::pin(capability_fixture).await;
	let metadata = tus_metadata("claimed.txt", "text/plain", b"what was promised");
	let created = tus_request(
		&c.app,
		&c.token,
		"POST",
		"/api/uploads",
		&[("Upload-Length", "8"), ("Upload-Metadata", &metadata)],
		&[],
	)
	.await;
	let location = created.header("Location").unwrap().to_owned();
	let mismatch = tus_request(
		&c.app,
		&c.token,
		"PATCH",
		&location,
		&[("Upload-Offset", "0"), OCTETS],
		b"tampered",
	)
	.await;
	assert_eq!(mismatch.status_code(), 422, "{}", body(&mismatch));
	assert!(body(&mismatch).contains("UPLOAD_DIGEST_MISMATCH"));
	let gone = tus_request(&c.app, &c.token, "HEAD", &location, &[], &[]).await;
	assert_eq!(gone.status_code(), 404);
	assert_eq!(count(&c, "core_objects").await, 0);
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn an_empty_upload_is_assembled_at_once_but_is_no_reference(
	#[future] capability_fixture: CoreFixture,
) {
	let c = Box::pin(capability_fixture).await;
	let upload_id = tus_upload(&c.app, &c.token, "empty.txt", "text/plain", b"").await;
	let (status, refused) = request(
		&c.app,
		&c.token,
		"POST",
		"/api/references",
		json!({"upload_id": upload_id}),
	)
	.await;
	assert_eq!(status, 400, "{refused}");
	assert_eq!(refused["error"]["code"], "INVALID_REFERENCE_UPLOAD");
	c.close().await;
}

#[rstest::rstest]
#[case(".")]
#[case("..")]
#[case("nested/name.txt")]
#[tokio::test]
async fn reference_names_cannot_create_dot_segment_mounts(
	#[future] capability_fixture: CoreFixture,
	#[case] name: &str,
) {
	let c = Box::pin(capability_fixture).await;
	let metadata = tus_metadata(name, "text/plain", b"x");
	let refused = tus_request(
		&c.app,
		&c.token,
		"POST",
		"/api/uploads",
		&[("Upload-Length", "1"), ("Upload-Metadata", &metadata)],
		&[],
	)
	.await;
	assert_eq!(refused.status_code(), 400, "{}", body(&refused));
	assert!(body(&refused).contains("UPLOAD_METADATA"));
	assert_eq!(count(&c, "core_tus_uploads").await, 0);
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_whole_book_is_accepted_without_a_reference_file_size_cap(
	#[future] capability_fixture: CoreFixture,
) {
	// #1168 decision 5: a 182 MB book starts an upload; Tenant storage, not a
	// fixed size, bounds it.
	let c = Box::pin(capability_fixture).await;
	let length = (182_u64 << 20).to_string();
	let metadata = tus_metadata("book.pdf", "application/pdf", b"");
	let book = tus_request(
		&c.app,
		&c.token,
		"POST",
		"/api/uploads",
		&[("Upload-Length", &length), ("Upload-Metadata", &metadata)],
		&[],
	)
	.await;
	assert_eq!(book.status_code(), 201, "{}", body(&book));
	let location = book.header("Location").unwrap().to_owned();
	let removed = tus_request(&c.app, &c.token, "DELETE", &location, &[], &[]).await;
	assert_eq!(removed.status_code(), 204, "{}", body(&removed));
	assert_eq!(count(&c, "core_tus_uploads").await, 0);
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_large_file_arrives_in_many_parts(#[future] capability_fixture: CoreFixture) {
	// 64 parts of 1 KiB stand in for a long book sent part by part.
	let c = Box::pin(capability_fixture).await;
	let bytes: Vec<u8> = (0..64 * 1024).map(|index| (index % 251) as u8).collect();
	let upload_id = tus_upload_in_parts(&c.app, &c.token, "book.bin", "", &bytes, 1024).await;
	let digest: Option<String> =
		sqlx::query_scalar("SELECT digest FROM core_tus_uploads WHERE id = $1")
			.bind(upload_id)
			.fetch_one(c.f.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(
		digest.as_deref(),
		Some(aidash_server::capabilities::objects::digest(&bytes).as_str())
	);
	assert_eq!(count(&c, "core_tus_upload_parts").await, 0);
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_whole_of_repeated_parts_cannot_pass_tenant_storage(
	#[future] capability_fixture: CoreFixture,
) {
	// Arrange: storage for 3 KiB more; identical parts are stored once.
	let mut c = Box::pin(capability_fixture).await;
	let used: i64 = sqlx::query_scalar("SELECT used_bytes FROM core_quotas WHERE tenant='acme'")
		.fetch_optional(c.f.store.pool.fixture_driver())
		.await
		.unwrap()
		.unwrap_or(0);
	let limit = used as u64 + 3 * 1024;
	let mut profile = (*c.f.store.capabilities.0).clone();
	profile.working_bytes = limit;
	c.f.store.capabilities = Runtime::new(profile).unwrap();
	c.app.context.set_singleton(c.f.clone());
	// A Deployment Administrator limits the Tenant's storage (#1168 decision 2).
	sqlx::query(
		"INSERT INTO core_capacity_limits (tenant, retained_bytes, revision) VALUES ('acme', $1, 1)",
	)
	.bind(limit as i64)
	.execute(c.f.store.pool.fixture_driver())
	.await
	.unwrap();
	let whole = vec![b'r'; 8 * 1024];
	let metadata = tus_metadata("repeated.bin", "", &whole);
	let created = tus_request(
		&c.app,
		&c.token,
		"POST",
		"/api/uploads",
		&[("Upload-Length", "8192"), ("Upload-Metadata", &metadata)],
		&[],
	)
	.await;
	let location = created.header("Location").unwrap().to_owned();
	// Act: seven parts fit, as each repeats the first.
	for index in 0..7 {
		let offset = (index * 1024).to_string();
		let sent = tus_request(
			&c.app,
			&c.token,
			"PATCH",
			&location,
			&[("Upload-Offset", &offset), OCTETS],
			&whole[..1024],
		)
		.await;
		assert_eq!(sent.status_code(), 204, "{}", body(&sent));
	}
	let last = tus_request(
		&c.app,
		&c.token,
		"PATCH",
		&location,
		&[("Upload-Offset", "7168"), OCTETS],
		&whole[..1024],
	)
	.await;
	// Assert: the 8 KiB whole would add 7 KiB, more than storage holds.
	assert_eq!(last.status_code(), 409, "{}", body(&last));
	assert!(body(&last).contains("STORAGE_QUOTA"));
	let digest: Option<String> = sqlx::query_scalar("SELECT digest FROM core_tus_uploads")
		.fetch_one(c.f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(digest, None, "the whole was not assembled");
	c.close().await;
}

use reinhardt::query::QueryStatementBuilder as _;
