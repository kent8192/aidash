//! Where a process keeps its files: a bucket, a shared directory or, at a developer's, a local one.
use super::*;
use aidash_application::ports::blob_store::{BlobReader, FencedBlobs, StorageGeneration};
use aidash_domain::{WorkspaceId, capabilities::Digest};
use aidash_test_infra::isolated::isolated_process;
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use rstest::rstest;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

const BYTES: &[u8] = b"report";

fn digest() -> Digest {
	Digest::from_bytes(Sha256::digest(BYTES).into())
}

/// The capability profile wins over the variables, which remain for a server without one.
#[rstest]
#[case::google("gcs", "AIDASH_BLOB_GCS_BUCKET", false)]
#[case::amazon("s3", "AIDASH_BLOB_S3_BUCKET", true)]
#[tokio::test]
async fn a_bucket_comes_from_the_profile_or_else_from_a_variable(
	#[case] kind: &str,
	#[case] variable: &str,
	#[case] signed: bool,
) {
	if std::env::var("AIDASH_TEST_CHILD").ok().as_deref() != std::thread::current().name() {
		let storage = MockServiceWorker::new();
		let objects = regex::Regex::new("^/(profile|variable)/workspaces").unwrap();
		storage.handle(rest::get(objects).respond_with(|_| {
			MockResponse::text("report")
				.with_header("etag", "\"1\"")
				.with_header("last-modified", "Thu, 01 Jan 2026 00:00:00 GMT")
		}));
		storage.start().await;
		let folder = tempfile::tempdir().unwrap();
		let profile = folder.path().join("profile.json");
		std::fs::write(&profile, "{}").unwrap();
		assert!(
			!isolated_process(&[
				("AIDASH_CAPABILITY_PROFILE", profile.to_str().unwrap()),
				(variable, "variable"),
				("AWS_ENDPOINT", storage.url().as_str()),
				("AWS_ALLOW_HTTP", "true"),
				("AWS_REGION", "us-east-1"),
				("AWS_ACCESS_KEY_ID", "key"),
				("AWS_SECRET_ACCESS_KEY", "secret"),
				("GOOGLE_BASE_URL", storage.url().as_str()),
				("GOOGLE_ALLOW_HTTP", "true"),
				("GOOGLE_SKIP_SIGNATURE", "true"),
			])
			.await
		);
		let calls = storage.all_calls();
		assert_eq!(calls.len(), 2);
		for (call, bucket) in calls.iter().zip(["profile", "variable"]) {
			// Google's client escapes the rest of the key, the separators with it.
			let expected = format!("/{bucket}/workspaces");
			assert!(call.url.contains(&expected), "{}", call.url);
			// Only Amazon asks for this signature.
			let signature = call.headers.get("authorization");
			assert_eq!(
				signature.is_some_and(|value| value.starts_with("AWS4-HMAC-SHA256")),
				signed
			);
		}
		return;
	}
	let profile = env::var("AIDASH_CAPABILITY_PROFILE").unwrap();
	for content in [
		json!({"blob_storage": {"type": kind, "bucket": "profile"}}),
		json!({"blob_storage": null}),
	] {
		std::fs::write(&profile, content.to_string()).unwrap();
		let store = blobs().unwrap();
		let found = database::test_root(async |outside| {
			store
				.verify_generation(
					outside,
					Uuid::new_v4().into(),
					digest(),
					StorageGeneration::UNFENCED,
					BYTES.len() as u64,
				)
				.await
		})
		.await;
		assert!(found.unwrap(), "{content}");
	}
}

#[tokio::test]
async fn a_runner_needs_storage_that_it_can_share() {
	if std::env::var("AIDASH_TEST_CHILD").ok().as_deref() != std::thread::current().name() {
		let folder = tempfile::tempdir().unwrap();
		let profile = folder.path().join("profile.json");
		let local = folder.path().join("local/blobs");
		assert!(
			!isolated_process(&[
				("AIDASH_CAPABILITY_PROFILE", profile.to_str().unwrap()),
				("AIDASH_BLOB_DIR", local.to_str().unwrap()),
			])
			.await
		);
		return;
	}
	let profile = PathBuf::from(env::var("AIDASH_CAPABILITY_PROFILE").unwrap());
	let refusal = || blobs().err().expect("no storage").to_string();

	// A profile that is named and is not there is no reason to fall back on a directory.
	assert!(matches!(
		blobs().err().unwrap(),
		Error::Io(error) if error.kind() == std::io::ErrorKind::NotFound
	));
	for (content, reason) in [
		(
			json!({"blob_storage": {"type": "s3"}}),
			"invalid blob_storage bucket",
		),
		(
			json!({"blob_storage": {"type": "s3", "bucket": ""}}),
			"invalid blob_storage bucket",
		),
		(
			json!({"blob_storage": {"type": "s3", "bucket": " files"}}),
			"invalid blob_storage bucket",
		),
		(
			json!({"blob_storage": {"type": "gcs", "bucket": "files/aidash"}}),
			"invalid blob_storage bucket",
		),
		(
			json!({"blob_storage": {"type": "azure", "bucket": "files"}}),
			"blob_storage type must be gcs or s3",
		),
		(
			json!({"admission": true}),
			"Runner requires shared blob storage",
		),
		(
			json!({"admission": true, "storage": ""}),
			"Runner requires shared blob storage",
		),
	] {
		std::fs::write(&profile, content.to_string()).unwrap();
		assert_eq!(refusal(), reason, "{content}");
	}

	// A directory is made when it is first needed, and another process finds the files in it.
	let shared = profile.with_file_name("shared");
	let local = PathBuf::from(env::var("AIDASH_BLOB_DIR").unwrap());
	for (content, directory, other) in [
		(
			json!({"admission": true, "storage": &shared}),
			&shared,
			&local,
		),
		(json!({"admission": false}), &local, &shared),
	] {
		std::fs::write(&profile, content.to_string()).unwrap();
		let ws: WorkspaceId = Uuid::new_v4().into();
		let input: BlobReader = Box::pin(BYTES);
		blobs()
			.unwrap()
			.put_if_absent(ws, digest(), BYTES.len() as u64, input)
			.await
			.unwrap();
		let kept_in = |path: &PathBuf| LocalBlobStore::new(path).unwrap();
		assert!(kept_in(directory).exists(ws, digest()).await.unwrap());
		if other.exists() {
			assert!(!kept_in(other).exists(ws, digest()).await.unwrap());
		}
	}
}
