use std::process::Command;

#[test]
fn guard_cli() {
	assert!(
		Command::new("python3")
			.arg("tests/guard_cli.py")
			.env(
				"AIDASH_NODE_GUARD_BINARY",
				env!("CARGO_BIN_EXE_aidash-node-guard")
			)
			.status()
			.unwrap()
			.success()
	);
}
