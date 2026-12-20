use aidash_runner_protocol::version::{SandboxManifest, SandboxProtocolVersion, SemVer};

#[path = "../../../cli.rs"]
mod cli;

const HAS_MANIFEST_COMMAND: bool = false;

fn manifest() -> serde_json::Value {
	serde_json::json!(SandboxManifest {
		protocol_version: SandboxProtocolVersion(SemVer {
			major: 1,
			minor: 0,
			patch: 0,
		}),
		capabilities: ["browser".into(), "render".into(), "overlay".into()].into(),
	})
}

mod browser;
mod overlay;
mod render;

use std::{io, process::ExitCode, time::Duration};
use tokio::process::{Child, Command};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

// A cancelled or timed-out operation must also stop grandchildren (e.g. soffice).
struct Group(Child);
impl Group {
	fn spawn(cmd: &mut Command) -> io::Result<Self> {
		cmd.process_group(0).kill_on_drop(true).spawn().map(Self)
	}
	fn signal(&self, signal: i32) {
		if let Some(pid) = self.0.id() {
			// SAFETY: this child leads its own group and has not been reaped.
			unsafe {
				libc::kill(-(pid as i32), signal);
			}
		}
	}
}

impl Drop for Group {
	fn drop(&mut self) {
		self.signal(libc::SIGKILL);
	}
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
	let args: Vec<_> = std::env::args().skip(1).collect();
	let args: Vec<_> = args.iter().map(String::as_str).collect();
	let result = match args.as_slice() {
		["render", rest @ ..] => {
			println!("{}", render::run(rest).await);
			Ok(())
		}
		["overlay", from, to] => overlay::publish(from.as_ref(), to.as_ref()).map_err(Into::into),
		["browser", rest @ ..] => browser::run(rest).await,
		_ => return cli::run(),
	};
	if result.is_err() {
		eprintln!("invalid request or sandbox operation failed");
		ExitCode::FAILURE
	} else {
		ExitCode::SUCCESS
	}
}

#[test]
fn reports_only_supported_capabilities() {
	cli::check_commands(
		"aidash-sandbox-tools",
		r#"{"capabilities":["browser","overlay","render"],"protocol_version":"1.0.0"}"#,
		false,
	);
}
