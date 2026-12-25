//! External container lifecycle CLI for `scripts/test-rust.sh` and CI shards (ADR 0263).
//!
//! Usage:
//!   aidash-test-env start --state-file <path> [--no-nats]
//!   aidash-test-env stop --state-file <path>

use aidash_test_infra::nats::CertifiedNats;
use aidash_test_infra::postgres::{PostgresDurability, start_in};
use aidash_test_infra::{ENV_NATS_URL, ENV_PKI_DIR, ENV_POSTGRES_URL, pki};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Serialize, Deserialize)]
struct State {
	pki_dir: PathBuf,
	containers: Vec<String>,
	database_url: String,
	nats_url: Option<String>,
}

fn shell_quote(value: &str) -> String {
	format!("'{}'", value.replace('\'', "'\\''"))
}

fn parse_args(args: &[String]) -> Result<(String, PathBuf, bool), String> {
	let Some(subcommand) = args.first() else {
		return Err("expected `start` or `stop`".into());
	};
	let mut state_file = None;
	let mut no_nats = false;
	let mut idx = 1;
	while idx < args.len() {
		match args[idx].as_str() {
			"--state-file" => {
				idx += 1;
				let value = args
					.get(idx)
					.ok_or_else(|| "--state-file requires a path".to_owned())?;
				state_file = Some(PathBuf::from(value));
			}
			"--no-nats" => no_nats = true,
			other => return Err(format!("unknown argument: {other}")),
		}
		idx += 1;
	}
	let state_file = state_file.ok_or_else(|| "--state-file is required".to_owned())?;
	Ok((subcommand.clone(), state_file, no_nats))
}

#[tokio::main]
async fn main() -> ExitCode {
	let args: Vec<String> = std::env::args().skip(1).collect();
	let (subcommand, state_file, no_nats) = match parse_args(&args) {
		Ok(parsed) => parsed,
		Err(error) => {
			eprintln!("aidash-test-env: {error}");
			return ExitCode::from(2);
		}
	};

	match subcommand.as_str() {
		"start" => {
			let pki_temp = pki::provision();
			let pki_dir = pki_temp.keep();
			let mut containers = Vec::new();

			let (postgres, pool, _port, database_url) =
				start_in(pki_dir.clone(), false, PostgresDurability::Fast).await;
			pool.close().await;
			containers.push(postgres.container_id());
			// Leave the container running after `aidash-test-env start` exits; `stop` removes it.
			std::mem::forget(postgres);

			let nats_url = if no_nats {
				None
			} else {
				let nats = CertifiedNats::start_in(
					CertifiedNats::default_config(),
					false,
					pki_dir.clone(),
				)
				.await;
				let url = nats.url("server");
				containers.push(nats.container_id());
				std::mem::forget(nats);
				Some(url)
			};

			let state = State {
				pki_dir: pki_dir.clone(),
				containers,
				database_url: database_url.clone(),
				nats_url: nats_url.clone(),
			};
			if let Some(parent) = state_file.parent() {
				let _ = std::fs::create_dir_all(parent);
			}
			std::fs::write(&state_file, serde_json::to_vec_pretty(&state).unwrap())
				.expect("write aidash-test-env state file");

			println!("export {ENV_POSTGRES_URL}={}", shell_quote(&database_url));
			println!(
				"export {ENV_PKI_DIR}={}",
				shell_quote(&pki_dir.to_string_lossy())
			);
			if let Some(nats_url) = nats_url {
				println!("export {ENV_NATS_URL}={}", shell_quote(&nats_url));
			} else {
				println!("unset {ENV_NATS_URL}");
			}
			ExitCode::SUCCESS
		}
		"stop" => {
			let Ok(bytes) = std::fs::read(&state_file) else {
				return ExitCode::SUCCESS;
			};
			if let Ok(state) = serde_json::from_slice::<State>(&bytes) {
				for id in state.containers {
					let _ = std::process::Command::new("docker")
						.args(["rm", "-f", &id])
						.stdout(std::process::Stdio::null())
						.stderr(std::process::Stdio::null())
						.status();
				}
				let _ = std::fs::remove_dir_all(&state.pki_dir);
			}
			let _ = std::fs::remove_file(&state_file);
			ExitCode::SUCCESS
		}
		other => {
			eprintln!("aidash-test-env: unknown subcommand `{other}`");
			ExitCode::from(2)
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn shell_quote_escapes_single_quotes() {
		assert_eq!(shell_quote("abc"), "'abc'");
		assert_eq!(shell_quote("a'b"), "'a'\\''b'");
	}
}
