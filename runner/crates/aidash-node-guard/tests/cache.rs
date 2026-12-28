use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
	fs,
	io::Write,
	path::Path,
	process::{Command, Output, Stdio},
};
const SPACE: &str = "62b5efab-c657-4e54-8641-75e4bb2a6691";
const UID: &str = "92a8d027-945c-4b51-bacd-afac73936d11";
const LIMIT: u64 = 32 << 20;
fn cache(root: &Path, op: &str, data: &[u8], limit: u64, code: i32) -> Output {
	let mut child = Command::new(env!("CARGO_BIN_EXE_aidash-node-guard"))
		.args(["node-cache", op])
		.env("AIDASH_NODE_CACHE", root)
		.env("AIDASH_NODE_CACHE_BYTES", limit.to_string())
		.env("AIDASH_KUBELET_PODS", root.join("pods"))
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.unwrap();
	child.stdin.take().unwrap().write_all(data).unwrap();
	let output = child.wait_with_output().unwrap();
	assert_eq!(output.status.code(), Some(code), "{output:?}");
	output
}
fn hash(data: &[u8]) -> String {
	hex::encode(Sha256::digest(data))
}
fn transfer() -> (Value, Vec<u8>, Vec<u8>) {
	let blobs: [&[u8]; 2] = [b"first", b"last"];
	let manifest = format!(r#"{{"z":"{}","a/b":"{}"}}"#, hash(blobs[0]), hash(blobs[1]));
	let request = json!({"uid":UID,"space":SPACE,"version":hash(manifest.as_bytes()),"manifest_bytes":manifest.len(),"source":"imageVolume"});
	let header = format!("{request}\n{manifest}").into_bytes();
	let mut body = header.clone();
	for data in blobs {
		body.extend_from_slice(&(data.len() as u64).to_be_bytes());
		body.extend_from_slice(data)
	}
	(request, header, body)
}
fn has(root: &Path, r: &Value) -> bool {
	let result = cache(root, "has", r.to_string().as_bytes(), LIMIT, 0);
	serde_json::from_slice::<Value>(&result.stdout).unwrap()["has"]
		.as_bool()
		.unwrap()
}
#[test]
fn locked_space_stream_requests_the_body_only_before_installation() {
	let tmp = tempfile::tempdir().unwrap();
	let root = tmp.path();
	let (request, header, body) = transfer();
	assert!(!has(root, &request));
	assert_eq!(
		cache(root, "space-stream", &body, LIMIT, 0).stdout,
		b"send\n"
	);
	assert_eq!(
		cache(root, "space-stream", &header, LIMIT, 0).stdout,
		b"hit\n"
	);
	assert!(has(root, &request));
}
#[test]
fn ordered_transfer_early_hit_and_pinned_eviction() {
	let tmp = tempfile::tempdir().unwrap();
	let root = tmp.path();
	let (r, header, body) = transfer();
	assert!(!has(root, &r));
	fs::create_dir_all(root.join("pods").join(UID)).unwrap();
	cache(root, "pin", r.to_string().as_bytes(), LIMIT, 0);
	cache(root, "put", &body, LIMIT, 0);
	assert!(has(root, &r));
	let work = root
		.join("spaces")
		.join(SPACE)
		.join(r["version"].as_str().unwrap())
		.join("work");
	assert_eq!(fs::read(work.join("z")).unwrap(), b"first");
	assert_eq!(fs::read(work.join("a/b")).unwrap(), b"last");
	cache(root, "space", &header, LIMIT, 0);
	cache(root, "sweep", &[], 1, 75);
	assert!(has(root, &r));
	fs::remove_dir(root.join("pods").join(UID)).unwrap();
	cache(root, "sweep", &[], 1, 0);
	assert!(!has(root, &r));
	assert!(!work.exists());
	assert!(!root.join(format!("pins/{UID}.json")).exists());
}
#[test]
fn failed_transfers_do_not_publish_partial_files() {
	let tmp = tempfile::tempdir().unwrap();
	let root = tmp.path();
	let (r, header, mut body) = transfer();
	for offset in [header.len() - 2, body.len() - 1] {
		body[offset] ^= 1;
		cache(root, "space", &body, LIMIT, 1);
		assert!(!root.join(".installing").exists());
		assert!(!has(root, &r));
		body[offset] ^= 1;
	}
	cache(root, "space", &body[..body.len() - 1], LIMIT, 1);
	assert!(!has(root, &r));
	cache(root, "space", &body, LIMIT, 0);
	assert!(has(root, &r));
}
#[test]
fn sweep_recovers_a_promotion_after_rename() {
	let tmp = tempfile::tempdir().unwrap();
	let root = tmp.path();
	let (r, _, body) = transfer();
	cache(root, "space", &body, LIMIT, 0);
	let marker = fs::read_dir(root.join("metadata"))
		.unwrap()
		.next()
		.unwrap()
		.unwrap()
		.path();
	fs::rename(&marker, root.join(".install.json")).unwrap();
	cache(root, "sweep", &[], LIMIT, 0);
	assert!(has(root, &r));
	assert!(!root.join(".install.json").exists());
}
