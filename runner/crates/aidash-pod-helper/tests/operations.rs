use aidash_runner_protocol::canonical::receipt_wire;
use serde_json::Value;
use std::process::Command;

#[path = "../src/receipt.rs"]
mod receipt;

#[test]
fn proof_fixtures() {
	let fixture: Value =
		serde_json::from_str(include_str!("../../../fixtures/wire-parity-golden.json")).unwrap();
	for row in fixture["proofs"].as_array().unwrap() {
		assert_eq!(receipt_wire(&row["result"]), row["wire"]);
		assert_eq!(
			receipt::sign_receipt(&row["result"], row["key"].as_str().unwrap().as_bytes()),
			row["auth"]
		);
	}
}
fn interoperability(case: &str) {
	let status = Command::new("python3")
		.env("PYTHONPATH", "../..:../../browser")
		.args([
			"-B",
			"tests/interop.py",
			env!("CARGO_BIN_EXE_aidash-pod-helper"),
			case,
		])
		.status()
		.unwrap();
	assert!(status.success(), "{case} failed");
}
#[test]
fn browser_and_stdio() {
	interoperability("bridge")
}
#[test]
fn broken_mcp_stream() {
	interoperability("disconnect")
}
#[test]
fn canary_loopback() {
	interoperability("canary")
}
