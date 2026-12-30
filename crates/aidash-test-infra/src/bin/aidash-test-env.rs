//! External container lifecycle CLI for `scripts/test-rust.sh` and CI shards (ADR 0269).
//!
//! Usage:
//!   aidash-test-env start --state-file <path> [--no-nats]
//!   aidash-test-env stop --state-file <path>

use aidash_test_infra::nats::CertifiedNats;
use aidash_test_infra::postgres::{PostgresDurability, start_in};
use aidash_test_infra::{ENV_NATS_URL, ENV_PKI_DIR, ENV_POSTGRES_URL, pki};
use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::ExitCode;

#[path = "aidash-test-env/state.rs"]
mod state;
use state::State;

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
			let pki_dir = pki_temp.path().to_owned();
			let mut state = State {
				pki_dir: pki_dir.clone(),
				containers: Vec::new(),
				database_url: String::new(),
				nats_url: None,
			};
			if let Err(error) = state::begin(&state_file, &state) {
				eprintln!("aidash-test-env: begin state: {error}");
				return ExitCode::FAILURE;
			}

			let (postgres, pool, _port, database_url) =
				start_in(pki_dir.clone(), false, PostgresDurability::Fast).await;
			state.containers.push(postgres.container_id());
			state.database_url.clone_from(&database_url);
			if let Err(error) = state::record(&state_file, &state) {
				eprintln!("aidash-test-env: record PostgreSQL: {error}");
				return ExitCode::FAILURE;
			}
			pool.close().await;
			let nats = if no_nats {
				None
			} else {
				let nats = CertifiedNats::start_in(
					CertifiedNats::default_config(),
					false,
					pki_dir.clone(),
				)
				.await;
				state.containers.push(nats.container_id());
				Some(nats)
			};
			let nats_url = nats.as_ref().map(|nats| nats.url("server"));
			state.nats_url.clone_from(&nats_url);
			if let Err(error) =
				state::persist_ownership(&state_file, &state, pki_temp, postgres, nats)
			{
				eprintln!("aidash-test-env: write state: {error}");
				return ExitCode::FAILURE;
			}

			if let Err(error) = aidash_test_infra::container_owner::transfer_to_runner() {
				eprintln!("aidash-test-env: transfer ownership: {error}");
				return ExitCode::FAILURE;
			}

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
		"stop" => match state::stop(&state_file, OsStr::new("docker")) {
			Ok(()) => ExitCode::SUCCESS,
			Err(error) => {
				eprintln!("aidash-test-env: cleanup incomplete: {error}");
				ExitCode::FAILURE
			}
		},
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
