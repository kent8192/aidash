//! End-to-end TCP HTTP, Unix socket (`clamd`), mTLS, and feed mirror tests for `aidash-inspector`.
use aidash_inspector::{
	Auth, FeedsConfig, FeedsService, InspectorConfig, InspectorService,
	config::{
		DEFAULT_MAX_COMPRESSED_BYTES_PER_PLATFORM, DEFAULT_MAX_FILE_BYTES,
		DEFAULT_MAX_UNCOMPRESSED_BYTES_PER_PLATFORM,
	},
	feeds::FeedsStatusFile,
	serve_feeds, serve_inspector,
};
use aidash_runner_protocol::inspection::{
	FileInspectRequest, FileInspectResponse, FileScanVerdictWire, INSPECTION_PROTOCOL,
	InspectPlatform, InspectPollResponse, InspectRequest, InspectorStatus, RematchResponse,
};
use axum::{Router, routing::get};
use flate2::{Compression, write::GzEncoder};
use rcgen::{
	BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
	Issuer, KeyPair, KeyUsagePurpose, SanType,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
	io::{Read, Write},
	net::SocketAddr,
	os::unix::{fs::PermissionsExt, net::UnixListener},
	path::{Path, PathBuf},
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};
use tokio::net::TcpListener;

const EICAR_MARKER: &[u8] =
	b"X5O!P%@AP[4\\PZX54(P^)7CC)7}$EICAR-STANDARD-ANTIVIRUS-TEST-FILE!$H+H*";

enum MockClamdBehavior {
	Standard,
	LimitExceeded,
	Delay(Duration),
	Gate(Arc<(Mutex<bool>, std::sync::Condvar)>),
}

struct MockClamd {
	socket_path: PathBuf,
	stop: Arc<AtomicBool>,
	seen_payloads: Arc<Mutex<Vec<Vec<u8>>>>,
	handle: Option<std::thread::JoinHandle<()>>,
}

impl MockClamd {
	fn start(dir: &Path, behavior: MockClamdBehavior) -> Self {
		let socket_path = dir.join("mock-clamd.sock");
		let _ = std::fs::remove_file(&socket_path);
		let listener = UnixListener::bind(&socket_path).expect("bind mock clamd socket");
		listener
			.set_nonblocking(true)
			.expect("nonblocking unix listener");
		let stop = Arc::new(AtomicBool::new(false));
		let stop_bg = Arc::clone(&stop);
		let seen_payloads = Arc::new(Mutex::new(Vec::new()));
		let seen_bg = Arc::clone(&seen_payloads);
		let behavior = Arc::new(behavior);

		let handle = std::thread::spawn(move || {
			while !stop_bg.load(Ordering::Relaxed) {
				match listener.accept() {
					Ok((stream, _)) => {
						let seen_conn = Arc::clone(&seen_bg);
						let beh_conn = Arc::clone(&behavior);
						std::thread::spawn(move || handle_clamd_conn(stream, seen_conn, beh_conn));
					}
					Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
						std::thread::sleep(Duration::from_millis(5));
					}
					Err(_) => break,
				}
			}
		});

		Self {
			socket_path,
			stop,
			seen_payloads,
			handle: Some(handle),
		}
	}
}

impl Drop for MockClamd {
	fn drop(&mut self) {
		self.stop.store(true, Ordering::Relaxed);
		if let Some(handle) = self.handle.take() {
			let _ = handle.join();
		}
		let _ = std::fs::remove_file(&self.socket_path);
	}
}

fn handle_clamd_conn(
	mut stream: std::os::unix::net::UnixStream,
	seen: Arc<Mutex<Vec<Vec<u8>>>>,
	behavior: Arc<MockClamdBehavior>,
) {
	let _ = stream.set_nonblocking(false);
	let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
	let mut cmd = Vec::new();
	let mut b = [0u8; 1];
	while stream.read_exact(&mut b).is_ok() {
		if b[0] == 0 {
			break;
		}
		cmd.push(b[0]);
	}
	match cmd.as_slice() {
		b"zVERSION" => {
			let _ = stream.write_all(b"ClamAV 1.5.5/27482/Fri Jan  1 08:25:12 2027\0");
		}
		b"zRELOAD" => {
			let _ = stream.write_all(b"RELOADING\0");
		}
		b"zINSTREAM" => {
			let mut payload = Vec::new();
			loop {
				let mut len_buf = [0u8; 4];
				if stream.read_exact(&mut len_buf).is_err() {
					return;
				}
				let len = u32::from_be_bytes(len_buf) as usize;
				if len == 0 {
					break;
				}
				let mut chunk = vec![0u8; len];
				if stream.read_exact(&mut chunk).is_err() {
					return;
				}
				payload.extend_from_slice(&chunk);
			}
			seen.lock().unwrap().push(payload.clone());
			match &*behavior {
				MockClamdBehavior::Standard => {
					if payload
						.windows(EICAR_MARKER.len())
						.any(|w| w == EICAR_MARKER)
					{
						let _ = stream.write_all(b"stream: Win.Test.EICAR_HDB-1 FOUND\0");
					} else {
						let _ = stream.write_all(b"stream: OK\0");
					}
				}
				MockClamdBehavior::LimitExceeded => {
					let _ =
						stream.write_all(b"stream: Heuristics.Limits.Exceeded.MaxScanSize FOUND\0");
				}
				MockClamdBehavior::Delay(dur) => {
					std::thread::sleep(*dur);
					let _ = stream.write_all(b"stream: OK\0");
				}
				MockClamdBehavior::Gate(gate) => {
					let (lock, cvar) = &**gate;
					let mut open = lock.lock().unwrap();
					while !*open {
						open = cvar.wait(open).unwrap();
					}
					let _ = stream.write_all(b"stream: OK\0");
				}
			}
		}
		_ => {
			let _ = stream.write_all(b"UNKNOWN COMMAND\0");
		}
	}
}

fn write_executable(path: &Path, body: &str) {
	std::fs::write(path, body).expect("write script");
	let mut perms = std::fs::metadata(path).unwrap().permissions();
	perms.set_mode(0o755);
	std::fs::set_permissions(path, perms).unwrap();
}

fn install_fake_syft_and_grype(dir: &Path) -> (PathBuf, PathBuf) {
	let syft = dir.join("fake-syft");
	write_executable(
		&syft,
		r#"#!/bin/sh
set -eu
cat <<'EOF'
{
  "artifacts": [
    {
      "name": "openssl",
      "version": "3.0.1",
      "type": "deb",
      "purl": "pkg:deb/debian/openssl@3.0.1",
      "metadata": { "source": "openssl" },
      "licenses": [{ "value": "Apache-2.0", "spdxExpression": "Apache-2.0" }]
    },
    {
      "name": "mystery-pkg",
      "version": "0.2.0",
      "type": "binary",
      "licenses": []
    }
  ]
}
EOF
"#,
	);

	let grype = dir.join("fake-grype");
	write_executable(
		&grype,
		r#"#!/bin/sh
set -eu
if [ "${GRYPE_DB_AUTO_UPDATE:-}" != "false" ]; then
  echo "GRYPE_DB_AUTO_UPDATE must be false" >&2
  exit 9
fi
if [ "${1:-}" = "db" ] && [ "${2:-}" = "status" ]; then
  cat <<'EOF'
{"schemaVersion":"v6.1.3","built":"2027-01-01T00:00:00Z","checksum":"sha256:1111111111111111111111111111111111111111111111111111111111111111","valid":true}
EOF
  exit 0
fi
cat <<'EOF'
{
  "matches": [
    {
      "vulnerability": {
        "id": "CVE-2027-9999",
        "severity": "High",
        "fix": { "versions": ["3.0.2"] }
      },
      "artifact": {
        "name": "openssl",
        "version": "3.0.1",
        "purl": "pkg:deb/debian/openssl@3.0.1"
      }
    }
  ],
  "descriptor": {
    "db": {
      "status": {
        "schemaVersion": "v6.1.3",
        "built": "2027-01-01T00:00:00Z",
        "checksum": "sha256:1111111111111111111111111111111111111111111111111111111111111111"
      }
    }
  }
}
EOF
"#,
	);
	(syft, grype)
}

fn build_tar_bytes(files: &[(&str, &[u8])]) -> Vec<u8> {
	let mut builder = tar::Builder::new(Vec::new());
	for (path, content) in files {
		let mut header = tar::Header::new_gnu();
		header.set_size(content.len() as u64);
		header.set_mode(0o644);
		header.set_cksum();
		builder.append_data(&mut header, *path, *content).unwrap();
	}
	builder.into_inner().unwrap()
}

fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
	let mut enc = GzEncoder::new(Vec::new(), Compression::default());
	enc.write_all(raw).unwrap();
	enc.finish().unwrap()
}

fn zstd_bytes(raw: &[u8]) -> Vec<u8> {
	zstd::stream::encode_all(raw, 3).unwrap()
}

fn sha256_hex(bytes: &[u8]) -> String {
	hex::encode(Sha256::digest(bytes))
}

async fn start_inspector(
	cfg: InspectorConfig,
	auth: Auth,
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	let svc = InspectorService::new(cfg).unwrap();
	let handle = tokio::spawn(async move {
		let _ = serve_inspector(listener, auth, svc).await;
	});
	(addr, handle)
}

async fn poll_until_done(client: &reqwest::Client, base: &str, op: &str) -> InspectPollResponse {
	for _ in 0..200 {
		let resp = client
			.get(format!("{base}/v1/inspections/{op}"))
			.send()
			.await
			.unwrap();
		assert_eq!(resp.status(), 200);
		let body: InspectPollResponse = resp.json().await.unwrap();
		if body.state != "running" {
			return body;
		}
		tokio::time::sleep(Duration::from_millis(25)).await;
	}
	panic!("inspection {op} did not finish in time");
}

#[tokio::test]
async fn detects_eicar_in_lower_layer_hidden_by_upper_whiteout_and_handles_full_lifecycle() {
	let tmp = tempfile::tempdir().unwrap();
	let clamd = MockClamd::start(tmp.path(), MockClamdBehavior::Standard);
	let (syft, grype) = install_fake_syft_and_grype(tmp.path());

	let mut cfg = InspectorConfig::new(tmp.path().join("work"), clamd.socket_path.clone());
	cfg.syft_bin = syft;
	cfg.grype_bin = grype;
	assert_eq!(cfg.max_file_bytes, DEFAULT_MAX_FILE_BYTES);
	assert_eq!(
		cfg.max_uncompressed_bytes_per_platform,
		DEFAULT_MAX_UNCOMPRESSED_BYTES_PER_PLATFORM
	);
	assert_eq!(
		cfg.max_compressed_bytes_per_platform,
		DEFAULT_MAX_COMPRESSED_BYTES_PER_PLATFORM
	);

	let (addr, server_handle) = start_inspector(cfg, Auth::Loopback).await;
	let base = format!("http://{addr}");
	let client = reqwest::Client::new();

	// 1. Check /v1/status
	let status: InspectorStatus = client
		.get(format!("{base}/v1/status"))
		.send()
		.await
		.unwrap()
		.json()
		.await
		.unwrap();
	assert_eq!(status.protocol, INSPECTION_PROTOCOL);
	assert_eq!(status.provider.name, "aidash-bundled");
	assert_eq!(status.slots.total, 3);
	assert_eq!(status.slots.busy, 0);
	assert_eq!(status.rules.version, "ClamAV 1.5.5/27482");
	assert!(status.advisories.version.starts_with("sha256:"));

	// 2. Layer 0 (gzip) introduces EICAR; Layer 1 (zstd) deletes it with OCI whiteout `.wh.payload.bin`.
	let layer0 = gzip_bytes(&build_tar_bytes(&[
		("app/hello.txt", b"clean text"),
		("app/payload.bin", EICAR_MARKER),
	]));
	let layer1 = zstd_bytes(&build_tar_bytes(&[
		("app/.wh.payload.bin", b""),
		("app/readme.txt", b"after whiteout"),
	]));
	let config_blob = br#"{"architecture":"amd64","os":"linux"}"#.to_vec();
	let config_hex = sha256_hex(&config_blob);
	let layer0_hex = sha256_hex(&layer0);
	let layer1_hex = sha256_hex(&layer1);
	let manifest = serde_json::to_vec(&json!({
		"schemaVersion": 2,
		"mediaType": "application/vnd.oci.image.manifest.v1+json",
		"config": {
			"mediaType": "application/vnd.oci.image.config.v1+json",
			"digest": format!("sha256:{config_hex}"),
			"size": config_blob.len()
		},
		"layers": [
			{
				"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
				"digest": format!("sha256:{layer0_hex}"),
				"size": layer0.len()
			},
			{
				"mediaType": "application/vnd.oci.image.layer.v1.tar+zstd",
				"digest": format!("sha256:{layer1_hex}"),
				"size": layer1.len()
			}
		]
	}))
	.unwrap();
	let manifest_hex = sha256_hex(&manifest);

	let op = "op-whiteout-eicar";
	for (hex, bytes) in [
		(&config_hex, &config_blob),
		(&layer0_hex, &layer0),
		(&layer1_hex, &layer1),
		(&manifest_hex, &manifest),
	] {
		let put = client
			.put(format!("{base}/v1/inspections/{op}/blobs/{hex}"))
			.body(bytes.clone())
			.send()
			.await
			.unwrap();
		assert_eq!(put.status(), 204);
	}

	let req = InspectRequest {
		image_digest: format!("sha256:{manifest_hex}"),
		platforms: vec![InspectPlatform {
			os: "linux".into(),
			arch: "amd64".into(),
			manifest_digest: format!("sha256:{manifest_hex}"),
			layer_digests: vec![
				format!("sha256:{layer0_hex}"),
				format!("sha256:{layer1_hex}"),
			],
		}],
		files: true,
		inventory: true,
		priority: 1,
	};

	// Start + idempotent retry -> both 202.
	let start1 = client
		.post(format!("{base}/v1/inspections/{op}"))
		.json(&req)
		.send()
		.await
		.unwrap();
	assert_eq!(start1.status(), 202);
	let start2 = client
		.post(format!("{base}/v1/inspections/{op}"))
		.json(&req)
		.send()
		.await
		.unwrap();
	assert_eq!(start2.status(), 202);

	// Different body on same operation -> 409 Conflict.
	let mut different = req.clone();
	different.files = false;
	let conflict = client
		.post(format!("{base}/v1/inspections/{op}"))
		.json(&different)
		.send()
		.await
		.unwrap();
	assert_eq!(conflict.status(), 409);

	let poll = poll_until_done(&client, &base, op).await;
	assert_eq!(poll.state, "done", "error={:?}", poll.error);
	let result = poll.result.unwrap();
	assert_eq!(result.platforms.len(), 1);
	let p = &result.platforms[0];
	assert_eq!(
		p.scan.verdict,
		FileScanVerdictWire::Malware {
			signatures: vec!["Win.Test.EICAR_HDB-1".into()]
		}
	);
	assert_eq!(p.scan.files, 4);
	assert_eq!(p.components.len(), 2);
	assert_eq!(p.components[0].licenses, vec!["Apache-2.0"]);
	assert_eq!(p.components[1].licenses, vec!["NOASSERTION"]);
	assert_eq!(p.matches.len(), 1);
	assert_eq!(p.matches[0].id, "CVE-2027-9999");

	// Fetch SBOM and verify sha256 + length match PlatformInspectResult.
	let sbom_resp = client
		.get(format!("{base}/v1/inspections/{op}/sbom/linux-amd64"))
		.send()
		.await
		.unwrap();
	assert_eq!(sbom_resp.status(), 200);
	let sbom_bytes = sbom_resp.bytes().await.unwrap();
	assert_eq!(p.sbom_bytes, Some(sbom_bytes.len() as u64));
	assert_eq!(
		p.sbom_sha256.as_deref(),
		Some(sha256_hex(&sbom_bytes).as_str())
	);

	// DELETE cleans workspace and releases operation.
	let del = client
		.delete(format!("{base}/v1/inspections/{op}"))
		.send()
		.await
		.unwrap();
	assert_eq!(del.status(), 204);
	let after_del = client
		.get(format!("{base}/v1/inspections/{op}"))
		.send()
		.await
		.unwrap();
	assert_eq!(after_del.status(), 404);
	assert!(!tmp.path().join("work/ops").join(op).exists());

	server_handle.abort();
}

#[tokio::test]
async fn heuristics_limit_exceeded_oversized_file_and_timeout_map_to_incomplete_not_malware() {
	let tmp = tempfile::tempdir().unwrap();
	let (syft, grype) = install_fake_syft_and_grype(tmp.path());

	// Case 1: clamd reports Heuristics.Limits.Exceeded.* FOUND -> Incomplete (never Malware).
	let c1_dir = tmp.path().join("case1");
	std::fs::create_dir_all(&c1_dir).unwrap();
	let clamd1 = MockClamd::start(&c1_dir, MockClamdBehavior::LimitExceeded);
	let mut cfg1 = InspectorConfig::new(c1_dir.join("work"), clamd1.socket_path.clone());
	cfg1.syft_bin = syft.clone();
	cfg1.grype_bin = grype.clone();
	let (addr1, h1) = start_inspector(cfg1, Auth::Loopback).await;
	let base1 = format!("http://{addr1}");
	let client = reqwest::Client::new();

	let layer = build_tar_bytes(&[("big.bin", b"some bytes")]);
	let layer_hex = sha256_hex(&layer);
	let manifest = serde_json::to_vec(&json!({"schemaVersion": 2, "layers": []})).unwrap();
	let manifest_hex = sha256_hex(&manifest);
	for (hex, data) in [(&layer_hex, &layer), (&manifest_hex, &manifest)] {
		assert_eq!(
			client
				.put(format!("{base1}/v1/inspections/op1/blobs/{hex}"))
				.body(data.clone())
				.send()
				.await
				.unwrap()
				.status(),
			204
		);
	}
	let req = InspectRequest {
		image_digest: format!("sha256:{manifest_hex}"),
		platforms: vec![InspectPlatform {
			os: "linux".into(),
			arch: "amd64".into(),
			manifest_digest: format!("sha256:{manifest_hex}"),
			layer_digests: vec![format!("sha256:{layer_hex}")],
		}],
		files: true,
		inventory: false,
		priority: 1,
	};
	assert_eq!(
		client
			.post(format!("{base1}/v1/inspections/op1"))
			.json(&req)
			.send()
			.await
			.unwrap()
			.status(),
		202
	);
	let poll1 = poll_until_done(&client, &base1, "op1").await;
	assert!(matches!(
		&poll1.result.unwrap().platforms[0].scan.verdict,
		FileScanVerdictWire::Incomplete { reason } if reason.contains("Heuristics.Limits.Exceeded")
	));
	h1.abort();

	// Case 2: file larger than max_file_bytes -> Incomplete (never Malware).
	let c2_dir = tmp.path().join("case2");
	std::fs::create_dir_all(&c2_dir).unwrap();
	let clamd2 = MockClamd::start(&c2_dir, MockClamdBehavior::Standard);
	let mut cfg2 = InspectorConfig::new(c2_dir.join("work"), clamd2.socket_path.clone());
	cfg2.syft_bin = syft.clone();
	cfg2.grype_bin = grype.clone();
	cfg2.max_file_bytes = 64; // Simulates > 2000 MiB boundary.
	let (addr2, h2) = start_inspector(cfg2, Auth::Loopback).await;
	let base2 = format!("http://{addr2}");
	let big_layer = build_tar_bytes(&[("huge-model.bin", &[b'A'; 128])]);
	let big_hex = sha256_hex(&big_layer);
	for (hex, data) in [(&big_hex, &big_layer), (&manifest_hex, &manifest)] {
		assert_eq!(
			client
				.put(format!("{base2}/v1/inspections/op2/blobs/{hex}"))
				.body(data.clone())
				.send()
				.await
				.unwrap()
				.status(),
			204
		);
	}
	let req2 = InspectRequest {
		image_digest: format!("sha256:{manifest_hex}"),
		platforms: vec![InspectPlatform {
			os: "linux".into(),
			arch: "amd64".into(),
			manifest_digest: format!("sha256:{manifest_hex}"),
			layer_digests: vec![format!("sha256:{big_hex}")],
		}],
		files: true,
		inventory: false,
		priority: 1,
	};
	assert_eq!(
		client
			.post(format!("{base2}/v1/inspections/op2"))
			.json(&req2)
			.send()
			.await
			.unwrap()
			.status(),
		202
	);
	let poll2 = poll_until_done(&client, &base2, "op2").await;
	assert!(matches!(
		&poll2.result.unwrap().platforms[0].scan.verdict,
		FileScanVerdictWire::Incomplete { reason } if reason.contains("exceeds max scan size")
	));
	assert!(clamd2.seen_payloads.lock().unwrap().is_empty());
	h2.abort();

	// Case 3: clamd scan timeout -> Incomplete.
	let c3_dir = tmp.path().join("case3");
	std::fs::create_dir_all(&c3_dir).unwrap();
	let clamd3 = MockClamd::start(&c3_dir, MockClamdBehavior::Delay(Duration::from_secs(2)));
	let mut cfg3 = InspectorConfig::new(c3_dir.join("work"), clamd3.socket_path.clone());
	cfg3.syft_bin = syft;
	cfg3.grype_bin = grype;
	cfg3.clamd_timeout = Duration::from_millis(100);
	let (addr3, h3) = start_inspector(cfg3, Auth::Loopback).await;
	let base3 = format!("http://{addr3}");
	for (hex, data) in [(&layer_hex, &layer), (&manifest_hex, &manifest)] {
		assert_eq!(
			client
				.put(format!("{base3}/v1/inspections/op3/blobs/{hex}"))
				.body(data.clone())
				.send()
				.await
				.unwrap()
				.status(),
			204
		);
	}
	assert_eq!(
		client
			.post(format!("{base3}/v1/inspections/op3"))
			.json(&req)
			.send()
			.await
			.unwrap()
			.status(),
		202
	);
	let poll3 = poll_until_done(&client, &base3, "op3").await;
	assert!(matches!(
		&poll3.result.unwrap().platforms[0].scan.verdict,
		FileScanVerdictWire::Incomplete { reason } if reason.contains("timed out")
	));
	h3.abort();
}

#[tokio::test]
async fn decompression_bomb_bad_digest_422_and_compressed_cap_413_are_enforced() {
	let tmp = tempfile::tempdir().unwrap();
	let clamd = MockClamd::start(tmp.path(), MockClamdBehavior::Standard);
	let (syft, grype) = install_fake_syft_and_grype(tmp.path());

	let mut cfg = InspectorConfig::new(tmp.path().join("work"), clamd.socket_path.clone());
	cfg.syft_bin = syft;
	cfg.grype_bin = grype;
	cfg.max_compressed_bytes_per_platform = 16 * 1024;
	cfg.max_uncompressed_bytes_per_platform = 256 * 1024;

	let (addr, handle) = start_inspector(cfg, Auth::Loopback).await;
	let base = format!("http://{addr}");
	let client = reqwest::Client::new();

	// 1. Digest mismatch -> 422 Unprocessable Entity.
	let wrong_hex = "a".repeat(64);
	let mismatch = client
		.put(format!("{base}/v1/inspections/op-bad/blobs/{wrong_hex}"))
		.body(b"not matching digest".to_vec())
		.send()
		.await
		.unwrap();
	assert_eq!(mismatch.status(), 422);
	assert!(
		!tmp.path()
			.join("work/ops/op-bad/blobs")
			.join(&wrong_hex)
			.exists()
	);

	// 2. Compressed blob exceeding cap -> 413 Payload Too Large.
	let oversized = vec![0x42u8; 20 * 1024];
	let oversized_hex = sha256_hex(&oversized);
	let too_large = client
		.put(format!(
			"{base}/v1/inspections/op-big/blobs/{oversized_hex}"
		))
		.body(oversized)
		.send()
		.await
		.unwrap();
	assert_eq!(too_large.status(), 413);

	// 3. Decompression bomb: ~2 KiB gzip expands to 1 MiB (> 256 KiB uncompressed limit) -> Incomplete.
	let bomb_raw = build_tar_bytes(&[("zeros.bin", &vec![0u8; 1024 * 1024])]);
	let bomb_gz = gzip_bytes(&bomb_raw);
	assert!(bomb_gz.len() < 8 * 1024);
	let bomb_hex = sha256_hex(&bomb_gz);
	let manifest = serde_json::to_vec(&json!({"schemaVersion": 2, "layers": []})).unwrap();
	let manifest_hex = sha256_hex(&manifest);

	for (hex, data) in [(&bomb_hex, &bomb_gz), (&manifest_hex, &manifest)] {
		assert_eq!(
			client
				.put(format!("{base}/v1/inspections/op-bomb/blobs/{hex}"))
				.body(data.clone())
				.send()
				.await
				.unwrap()
				.status(),
			204
		);
	}
	let req = InspectRequest {
		image_digest: format!("sha256:{manifest_hex}"),
		platforms: vec![InspectPlatform {
			os: "linux".into(),
			arch: "amd64".into(),
			manifest_digest: format!("sha256:{manifest_hex}"),
			layer_digests: vec![format!("sha256:{bomb_hex}")],
		}],
		files: true,
		inventory: false,
		priority: 1,
	};
	assert_eq!(
		client
			.post(format!("{base}/v1/inspections/op-bomb"))
			.json(&req)
			.send()
			.await
			.unwrap()
			.status(),
		202
	);
	let poll = poll_until_done(&client, &base, "op-bomb").await;
	assert!(matches!(
		&poll.result.unwrap().platforms[0].scan.verdict,
		FileScanVerdictWire::Incomplete { reason } if reason.contains("uncompressed layer size exceeded")
	));

	handle.abort();
}

#[tokio::test]
async fn reserved_slot_admits_only_priority_zero_and_rejects_normal_with_429() {
	let tmp = tempfile::tempdir().unwrap();
	let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
	let clamd = MockClamd::start(tmp.path(), MockClamdBehavior::Gate(Arc::clone(&gate)));
	let (syft, grype) = install_fake_syft_and_grype(tmp.path());

	let mut cfg = InspectorConfig::new(tmp.path().join("work"), clamd.socket_path.clone());
	cfg.syft_bin = syft;
	cfg.grype_bin = grype;
	cfg.slots = 2;
	cfg.reserved_slots = 1; // Normal (priority > 0) capped at 1; emergency (priority == 0) up to 2.

	let (addr, handle) = start_inspector(cfg, Auth::Loopback).await;
	let base = format!("http://{addr}");
	let client = reqwest::Client::new();

	let layer = build_tar_bytes(&[("file.txt", b"hello")]);
	let layer_hex = sha256_hex(&layer);
	let manifest = serde_json::to_vec(&json!({"schemaVersion": 2, "layers": []})).unwrap();
	let manifest_hex = sha256_hex(&manifest);

	for op in [
		"op-normal-1",
		"op-normal-2",
		"op-emergency-1",
		"op-emergency-2",
	] {
		for (hex, data) in [(&layer_hex, &layer), (&manifest_hex, &manifest)] {
			assert_eq!(
				client
					.put(format!("{base}/v1/inspections/{op}/blobs/{hex}"))
					.body(data.clone())
					.send()
					.await
					.unwrap()
					.status(),
				204
			);
		}
	}

	let make_req = |priority| InspectRequest {
		image_digest: format!("sha256:{manifest_hex}"),
		platforms: vec![InspectPlatform {
			os: "linux".into(),
			arch: "amd64".into(),
			manifest_digest: format!("sha256:{manifest_hex}"),
			layer_digests: vec![format!("sha256:{layer_hex}")],
		}],
		files: true,
		inventory: false,
		priority,
	};

	// First normal inspection takes slot 1/1 -> 202.
	assert_eq!(
		client
			.post(format!("{base}/v1/inspections/op-normal-1"))
			.json(&make_req(1))
			.send()
			.await
			.unwrap()
			.status(),
		202
	);
	// Second normal inspection cannot take the reserved slot -> 429.
	assert_eq!(
		client
			.post(format!("{base}/v1/inspections/op-normal-2"))
			.json(&make_req(1))
			.send()
			.await
			.unwrap()
			.status(),
		429
	);
	// Emergency (priority == 0) CAN take the reserved slot -> 202.
	assert_eq!(
		client
			.post(format!("{base}/v1/inspections/op-emergency-1"))
			.json(&make_req(0))
			.send()
			.await
			.unwrap()
			.status(),
		202
	);
	// Both slots are now busy -> even emergency returns 429.
	assert_eq!(
		client
			.post(format!("{base}/v1/inspections/op-emergency-2"))
			.json(&make_req(0))
			.send()
			.await
			.unwrap()
			.status(),
		429
	);

	let status: InspectorStatus = client
		.get(format!("{base}/v1/status"))
		.send()
		.await
		.unwrap()
		.json()
		.await
		.unwrap();
	assert_eq!(status.slots.total, 2);
	assert_eq!(status.slots.busy, 2);

	// Release gate and confirm both running inspections complete and free all slots.
	{
		let (lock, cvar) = &*gate;
		*lock.lock().unwrap() = true;
		cvar.notify_all();
	}
	assert_eq!(
		poll_until_done(&client, &base, "op-normal-1").await.state,
		"done"
	);
	assert_eq!(
		poll_until_done(&client, &base, "op-emergency-1")
			.await
			.state,
		"done"
	);
	let status_after: InspectorStatus = client
		.get(format!("{base}/v1/status"))
		.send()
		.await
		.unwrap()
		.json()
		.await
		.unwrap();
	assert_eq!(status_after.slots.busy, 0);

	handle.abort();
}

#[tokio::test]
async fn rematch_and_single_file_inspection_enforce_limits_and_digests() {
	let tmp = tempfile::tempdir().unwrap();
	let clamd = MockClamd::start(tmp.path(), MockClamdBehavior::Standard);
	let (syft, grype) = install_fake_syft_and_grype(tmp.path());

	let mut cfg = InspectorConfig::new(tmp.path().join("work"), clamd.socket_path.clone());
	cfg.syft_bin = syft;
	cfg.grype_bin = grype;
	cfg.max_rematch_bytes = 2048;

	let (addr, handle) = start_inspector(cfg, Auth::Loopback).await;
	let base = format!("http://{addr}");
	let client = reqwest::Client::new();

	// 1. POST /v1/matches valid Syft SBOM JSON -> 200 RematchResponse.
	let sbom = serde_json::to_vec(&json!({ "artifacts": [] })).unwrap();
	let rematch: RematchResponse = client
		.post(format!("{base}/v1/matches"))
		.body(sbom)
		.send()
		.await
		.unwrap()
		.json()
		.await
		.unwrap();
	assert_eq!(rematch.matches.len(), 1);
	assert_eq!(rematch.matches[0].id, "CVE-2027-9999");

	// 2. POST /v1/matches over size limit -> 413.
	let big_sbom = vec![b' '; 4096];
	assert_eq!(
		client
			.post(format!("{base}/v1/matches"))
			.body(big_sbom)
			.send()
			.await
			.unwrap()
			.status(),
		413
	);

	// 3. POST /v1/files/{sha256} streaming clean archive.
	let pkg = gzip_bytes(&build_tar_bytes(&[(
		"pkg/index.js",
		b"export const ok = 1;",
	)]));
	let pkg_hex = sha256_hex(&pkg);
	let file_resp: FileInspectResponse = client
		.post(format!(
			"{base}/v1/files/{pkg_hex}?ecosystem=npm&name=demo&version=1.0.0&source=https://registry.npmjs.org"
		))
		.header("content-type", "application/octet-stream")
		.body(pkg)
		.send()
		.await
		.unwrap()
		.json()
		.await
		.unwrap();
	assert_eq!(file_resp.scan.verdict, FileScanVerdictWire::Clean);
	assert_eq!(file_resp.components[0].source.as_deref(), Some("openssl"));
	assert_eq!(
		file_resp.components[1].source.as_deref(),
		Some("https://registry.npmjs.org")
	);
	assert_eq!(file_resp.components[1].licenses, vec!["NOASSERTION"]);
	assert_eq!(file_resp.matches[0].id, "CVE-2027-9999");

	// 4. PUT /v1/files/{sha256} + POST /v1/files/{sha256} JSON FileInspectRequest containing EICAR.
	let bad_file = EICAR_MARKER.to_vec();
	let bad_hex = sha256_hex(&bad_file);
	assert_eq!(
		client
			.put(format!("{base}/v1/files/{bad_hex}"))
			.body(bad_file)
			.send()
			.await
			.unwrap()
			.status(),
		204
	);
	let req = FileInspectRequest {
		sha256: bad_hex.clone(),
		ecosystem: Some("pypi".into()),
		name: Some("evil".into()),
		version: Some("0.1.0".into()),
		source: Some("https://pypi.org".into()),
	};
	let bad_resp: FileInspectResponse = client
		.post(format!("{base}/v1/files/{bad_hex}"))
		.json(&req)
		.send()
		.await
		.unwrap()
		.json()
		.await
		.unwrap();
	assert_eq!(
		bad_resp.scan.verdict,
		FileScanVerdictWire::Malware {
			signatures: vec!["Win.Test.EICAR_HDB-1".into()]
		}
	);

	handle.abort();
}

#[tokio::test]
async fn feeds_mode_verifies_grype_checksums_atomically_and_serves_clamav_and_status() {
	let tmp = tempfile::tempdir().unwrap();

	let good_archive = b"valid-grype-v6-db-archive-bytes".to_vec();
	let good_hex = sha256_hex(&good_archive);
	let good_latest = serde_json::to_vec(&json!({
		"status": "active",
		"schemaVersion": "v6.1.3",
		"built": "2027-01-01T00:00:00Z",
		"path": "vulnerability-db_v6_good.tar.zst",
		"checksum": format!("sha256:{good_hex}")
	}))
	.unwrap();

	let bad_latest = serde_json::to_vec(&json!({
		"status": "active",
		"schemaVersion": "v6.1.3",
		"built": "2027-01-02T00:00:00Z",
		"path": "vulnerability-db_v6_corrupt.tar.zst",
		"checksum": format!("sha256:{}", "f".repeat(64))
	}))
	.unwrap();

	let serve_bad = Arc::new(AtomicBool::new(false));
	let serve_bad_latest = Arc::clone(&serve_bad);
	let good_latest_c = good_latest.clone();
	let bad_latest_c = bad_latest.clone();
	let good_archive_c = good_archive.clone();

	let upstream_router = Router::new()
		.route(
			"/v6/latest.json",
			get(move || {
				let flag = Arc::clone(&serve_bad_latest);
				let g = good_latest_c.clone();
				let b = bad_latest_c.clone();
				async move { if flag.load(Ordering::Relaxed) { b } else { g } }
			}),
		)
		.route(
			"/v6/vulnerability-db_v6_good.tar.zst",
			get(move || {
				let a = good_archive_c.clone();
				async move { a }
			}),
		)
		.route(
			"/v6/vulnerability-db_v6_corrupt.tar.zst",
			get(|| async { b"tampered-bytes".to_vec() }),
		);

	let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let upstream_addr = upstream_listener.local_addr().unwrap();
	let upstream_handle = tokio::spawn(async move {
		let _ = axum::serve(upstream_listener, upstream_router).await;
	});

	// Fake freshclam writes a valid 512-byte ClamAV CVD header into the DatabaseDirectory.
	let fake_freshclam = tmp.path().join("fake-freshclam");
	write_executable(
		&fake_freshclam,
		r#"#!/bin/sh
set -eu
conf=""
for arg in "$@"; do
  case "$arg" in
    --config-file=*) conf="${arg#--config-file=}" ;;
  esac
done
dbdir="$(awk '/^DatabaseDirectory / {print $2}' "$conf")"
mkdir -p "$dbdir"
printf 'ClamAV-VDB:01 Jan 2027 08-25 +0000:27482:123456:90:md5:dsig:builder:1798791912' > "$dbdir/daily.cvd"
"#,
	);

	let mut feeds_cfg = FeedsConfig::new(
		tmp.path().join("feeds-data"),
		format!("http://{upstream_addr}/v6/latest.json"),
	);
	feeds_cfg.freshclam_bin = fake_freshclam;
	let feeds_svc = FeedsService::new(feeds_cfg).unwrap();

	// Initial sync succeeds for both Grype and ClamAV.
	feeds_svc.sync_grype_once().await.unwrap();
	feeds_svc.sync_clamav_once().await.unwrap();

	let feeds_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let feeds_addr = feeds_listener.local_addr().unwrap();
	let feeds_svc_serve = Arc::clone(&feeds_svc);
	let feeds_handle = tokio::spawn(async move {
		let _ = serve_feeds(feeds_listener, Auth::Loopback, feeds_svc_serve).await;
	});

	let client = reqwest::Client::new();
	let base = format!("http://{feeds_addr}");

	// Verify served Grype latest.json, verified archive, ClamAV file, and status.json.
	let served_latest = client
		.get(format!("{base}/grype/v6/latest.json"))
		.send()
		.await
		.unwrap()
		.bytes()
		.await
		.unwrap();
	assert_eq!(served_latest.as_ref(), good_latest.as_slice());

	let served_archive = client
		.get(format!("{base}/grype/v6/vulnerability-db_v6_good.tar.zst"))
		.send()
		.await
		.unwrap()
		.bytes()
		.await
		.unwrap();
	assert_eq!(served_archive.as_ref(), good_archive.as_slice());

	let served_clam = client
		.get(format!("{base}/clamav/daily.cvd"))
		.send()
		.await
		.unwrap();
	assert_eq!(served_clam.status(), 200);

	let status: FeedsStatusFile = client
		.get(format!("{base}/feeds/status.json"))
		.send()
		.await
		.unwrap()
		.json()
		.await
		.unwrap();
	assert_eq!(
		status.grype.version.as_deref(),
		Some(format!("sha256:{good_hex}").as_str())
	);
	assert!(status.grype.checked_at.is_some());
	assert!(status.grype.last_error.is_none());
	assert_eq!(status.clamav.version.as_deref(), Some("27482"));
	assert!(status.clamav.checked_at.is_some());

	// Switch upstream to a corrupt archive whose checksum does not match latest.json.
	serve_bad.store(true, Ordering::Relaxed);
	let err = feeds_svc.sync_grype_once().await.unwrap_err();
	assert!(err.to_string().contains("sha256 mismatch"), "{err}");

	// latest.json MUST still point to the previous verified archive; corrupt archive must NOT exist.
	let still_good = client
		.get(format!("{base}/grype/v6/latest.json"))
		.send()
		.await
		.unwrap()
		.bytes()
		.await
		.unwrap();
	assert_eq!(still_good.as_ref(), good_latest.as_slice());
	assert_eq!(
		client
			.get(format!(
				"{base}/grype/v6/vulnerability-db_v6_corrupt.tar.zst"
			))
			.send()
			.await
			.unwrap()
			.status(),
		404
	);
	let status_after: FeedsStatusFile = client
		.get(format!("{base}/feeds/status.json"))
		.send()
		.await
		.unwrap()
		.json()
		.await
		.unwrap();
	assert!(
		status_after
			.grype
			.last_error
			.as_deref()
			.is_some_and(|e| e.contains("sha256 mismatch"))
	);

	// Traversal attempts are rejected.
	assert_eq!(
		client
			.get(format!("{base}/grype/v6/..%2Fstatus.json"))
			.send()
			.await
			.unwrap()
			.status(),
		400
	);

	feeds_handle.abort();
	upstream_handle.abort();
}

#[tokio::test]
async fn workload_mtls_admits_only_server_workload_and_rejects_worker() {
	let tmp = tempfile::tempdir().unwrap();
	let clamd = MockClamd::start(tmp.path(), MockClamdBehavior::Standard);
	let (syft, grype) = install_fake_syft_and_grype(tmp.path());

	// Issue test CA, inspector server leaf, server client leaf, and worker client leaf.
	let ca_key = KeyPair::generate().unwrap();
	let mut ca_params = CertificateParams::default();
	ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
	ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
	let ca_cert = ca_params.self_signed(&ca_key).unwrap();
	let ca_issuer = Issuer::new(ca_params, ca_key);

	let issue_leaf = |role: &str, cell: Option<&str>| -> (String, String) {
		let key = KeyPair::generate().unwrap();
		let mut params = CertificateParams::default();
		let mut dn = DistinguishedName::new();
		if let Some(c) = cell {
			dn.push(DnType::OrganizationalUnitName, c);
		}
		dn.push(DnType::CommonName, role);
		params.distinguished_name = dn;
		let dns = match cell {
			Some(c) => format!("{role}.{c}.workload.aidash.internal"),
			None => format!("{role}.workload.aidash.internal"),
		};
		params.subject_alt_names = vec![SanType::DnsName(dns.try_into().unwrap())];
		params.extended_key_usages = vec![
			ExtendedKeyUsagePurpose::ServerAuth,
			ExtendedKeyUsagePurpose::ClientAuth,
		];
		let cert = params.signed_by(&key, &ca_issuer).unwrap();
		(cert.pem(), key.serialize_pem())
	};

	let (insp_pem, insp_key) = issue_leaf("inspector", Some("cell-a"));
	let (server_pem, server_key) = issue_leaf("server", None);
	let (worker_pem, worker_key) = issue_leaf("worker", Some("cell-a"));

	let workload_dir = tmp.path().join("workload");
	std::fs::create_dir_all(&workload_dir).unwrap();
	std::fs::write(workload_dir.join("ca.pem"), ca_cert.pem()).unwrap();
	std::fs::write(workload_dir.join("tls.crt"), &insp_pem).unwrap();
	std::fs::write(workload_dir.join("tls.key"), &insp_key).unwrap();

	let mut cfg = InspectorConfig::new(tmp.path().join("work"), clamd.socket_path.clone());
	cfg.syft_bin = syft;
	cfg.grype_bin = grype;
	let (addr, handle) = start_inspector(cfg, Auth::Workload(workload_dir)).await;

	let build_client = |cert_pem: &str, key_pem: &str| {
		let mut combined = Vec::new();
		combined.extend_from_slice(cert_pem.as_bytes());
		combined.extend_from_slice(key_pem.as_bytes());
		let id = reqwest::Identity::from_pem(&combined).unwrap();
		let root = reqwest::Certificate::from_pem(ca_cert.pem().as_bytes()).unwrap();
		reqwest::Client::builder()
			.add_root_certificate(root)
			.identity(id)
			.resolve("inspector.cell-a.workload.aidash.internal", addr)
			.build()
			.unwrap()
	};

	let url = format!(
		"https://inspector.cell-a.workload.aidash.internal:{}/v1/status",
		addr.port()
	);

	let server_client = build_client(&server_pem, &server_key);
	let ok = server_client.get(&url).send().await.unwrap();
	assert_eq!(ok.status(), 200);

	let worker_client = build_client(&worker_pem, &worker_key);
	let denied = worker_client.get(&url).send().await.unwrap();
	assert_eq!(denied.status(), 403);

	handle.abort();
}
