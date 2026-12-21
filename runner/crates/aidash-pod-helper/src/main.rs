use aidash_runner_protocol::version::{HelperManifest, HelperProtocolVersion, SemVer};

#[path = "../../../cli.rs"]
mod cli;

const HAS_MANIFEST_COMMAND: bool = true;

fn manifest() -> serde_json::Value {
	serde_json::json!(HelperManifest {
		protocol_version: HelperProtocolVersion(SemVer {
			major: 1,
			minor: 0,
			patch: 0,
		}),
		capabilities: ["manifest".into()].into(),
	})
}

fn main() -> std::process::ExitCode {
	cli::run()
}

#[test]
fn reports_only_supported_capabilities() {
	cli::check_commands(
		"aidash-pod-helper",
		r#"{"capabilities":["manifest"],"protocol_version":"1.0.0"}"#,
		true,
	);
}
