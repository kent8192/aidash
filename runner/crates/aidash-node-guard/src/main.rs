use aidash_runner_protocol::version::{NodeGuardManifest, NodeGuardProtocolVersion, SemVer};

#[path = "../../../cli.rs"]
mod cli;

const HAS_MANIFEST_COMMAND: bool = false;

fn manifest() -> serde_json::Value {
	serde_json::json!(NodeGuardManifest {
		protocol_version: NodeGuardProtocolVersion(SemVer {
			major: 1,
			minor: 0,
			patch: 0,
		}),
		capabilities: Default::default(),
	})
}

fn main() -> std::process::ExitCode {
	cli::run()
}

#[test]
fn reports_only_supported_capabilities() {
	cli::check_commands(
		"aidash-node-guard",
		r#"{"capabilities":[],"protocol_version":"1.0.0"}"#,
		false,
	);
}
