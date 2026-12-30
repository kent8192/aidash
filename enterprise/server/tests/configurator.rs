// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! The Enterprise build lends the Tenant Configurator the same model as the Community build.
use aidash_enterprise_server::BUILD;
use serde_json::json;
use std::{env, process::Command};

/// The settings are those of a process, so this test runs itself again in one of its own.
#[test]
fn the_configurator_gets_the_model_of_the_deployment() {
	const CHILD: &str = "AIDASH_TEST_CONFIGURATOR_MODEL_CHILD";
	if env::var_os(CHILD).is_some() {
		let lent = BUILD.extension.configurator_model().unwrap();
		assert_eq!(lent.unwrap().model.label, "Aidash");
		return;
	}
	let settings = json!({
		"label": "Aidash",
		"definition": {
			"provider": "openrouter",
			"provider_credential": "openrouter",
			"model_id": "vendor/model",
			"endpoint": "https://openrouter.ai/api/v1",
			"modalities": ["text"],
			"context_window": 128_000,
			"provider_max_output_tokens": 16_384,
			"cost": {},
		},
	});
	let child = Command::new(env::current_exe().unwrap())
		.args([
			"--exact",
			"the_configurator_gets_the_model_of_the_deployment",
		])
		.env(CHILD, "1")
		.env("AIDASH_CONFIGURATOR_MODEL", settings.to_string())
		.env("AIDASH_CONFIGURATOR_MODEL_KEY", "operator-key")
		.output()
		.unwrap();
	let told = String::from_utf8_lossy(&child.stdout);
	assert!(
		child.status.success() && told.contains("1 passed"),
		"{told}"
	);
}
