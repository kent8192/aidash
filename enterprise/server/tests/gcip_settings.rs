// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

use std::process::Command;

#[rstest::rstest]
#[case::origin(
	"http://dashboard.example.test",
	None,
	"invalid dashboard.gcip.public_origin"
)]
#[case::direct_oidc("https://dashboard.example.test", Some(("AIDASH_OIDC_CLIENT_ID", "client")), "GCIP cannot be combined")]
#[case::common("https://dashboard.example.test", Some(("REINHARDT_ENV", "managed-common-auth")), "GCIP cannot be combined")]
fn managed_gcip_settings_are_validated_at_startup(
	#[case] origin: &str,
	#[case] second: Option<(&str, &str)>,
	#[case] refusal: &str,
) {
	let directory = tempfile::tempdir().unwrap();
	let managed = directory.path().join("settings.json");
	std::fs::write(
		&managed,
		serde_json::to_vec(&serde_json::json!({"dashboard": {"gcip": {
			"project_id": "fixture-project",
			"web_api_key": "public-fixture-key",
			"public_origin": origin,
			"shared_pool": "shared"
		}}}))
		.unwrap(),
	)
	.unwrap();
	let mut command = Command::new(env!("CARGO_BIN_EXE_aidash"));
	command
		.arg("server")
		.env_clear()
		.env("AIDASH_GCIP_SETTINGS", managed)
		.env("DATABASE_URL", "postgres://127.0.0.1:1/unreachable");
	if let Some((key, value)) = second {
		command.env(key, value);
	}
	let output = command.output().unwrap();
	let stderr = String::from_utf8_lossy(&output.stderr);
	assert!(!output.status.success());
	assert!(stderr.contains(refusal), "{stderr}");
	assert!(!stderr.contains("public-fixture-key"));
}
