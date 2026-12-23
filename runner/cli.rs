//! Common command-line handling compiled into each binary with its own package metadata.
use std::process::ExitCode;

use aidash_runner_protocol::canonical::canonical_json;

fn output(arg: Option<&str>) -> Option<String> {
	match arg {
		Some("--version") => {
			Some(concat!(env!("CARGO_PKG_NAME"), " ", env!("CARGO_PKG_VERSION")).into())
		}
		Some("--capabilities") => Some(canonical_json(&super::manifest(), false)),
		Some("manifest") if super::HAS_MANIFEST_COMMAND => {
			Some(canonical_json(&super::manifest(), false))
		}
		_ => None,
	}
}

pub fn run() -> ExitCode {
	let mut args = std::env::args_os().skip(1);
	let arg = args.next();
	if args.next().is_none()
		&& let Some(text) = output(arg.as_deref().and_then(|s| s.to_str()))
	{
		println!("{text}");
		ExitCode::SUCCESS
	} else {
		let extra = if super::HAS_MANIFEST_COMMAND {
			" | manifest"
		} else {
			""
		};
		eprintln!(
			"usage: {} --version | --capabilities{extra}",
			env!("CARGO_PKG_NAME")
		);
		ExitCode::from(2)
	}
}

#[cfg(test)]
pub fn check_commands(name: &str, expected: &str, has_manifest: bool) {
	assert_eq!(output(Some("--capabilities")).as_deref(), Some(expected));
	assert_eq!(
		output(Some("manifest")).as_deref(),
		has_manifest.then_some(expected)
	);
	assert_eq!(
		output(Some("--version")),
		Some(format!("{name} {}", env!("CARGO_PKG_VERSION")))
	);
	assert_eq!(output(Some("unknown")), None);
	assert_eq!(output(None), None);
}
