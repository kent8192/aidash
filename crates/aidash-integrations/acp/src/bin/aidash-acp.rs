//! One bounded ACP job over stdin/stdout. Run inside a provisioned job.

use std::{
	env,
	error::Error,
	io::{self, BufRead, Read, Write},
	path::PathBuf,
	sync::Arc,
	time::Instant,
};

use aidash_acp::{
	CancellationToken, PermissionBroker,
	process::{self, Job, JobRequest, Mounts},
	stdio_permissions::StdioPermissions,
};

#[path = "helpers/archive.rs"]
mod archive;
#[path = "helpers/bridge.rs"]
mod bridge;
#[path = "helpers/client.rs"]
mod client;
#[path = "helpers/control.rs"]
mod control;
#[path = "helpers/files.rs"]
mod files;
#[path = "helpers/forward.rs"]
mod forward;
#[path = "helpers/pod.rs"]
mod pod;
#[path = "helpers/scratch_ignore.rs"]
mod scratch_ignore;
#[path = "helpers/sign_in.rs"]
mod sign_in;
#[path = "helpers/storage.rs"]
mod storage;

const MAX_INPUT_BYTES: u64 = 1024 * 1024;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
	use aidash_runner_protocol::version::{AcpManifest, AcpProtocolVersion, SemVer};
	let mut argv = env::args_os();
	let argv0 = argv.next();
	let args: Vec<_> = argv.collect();

	// Multicall shell forwarder when invoked via `/opt/aidash/forward-bin/{sh,bash,zsh}`.
	if let Some(prog) = argv0.as_deref()
		&& let Some(shell_name) = PathBuf::from(prog)
			.file_name()
			.and_then(|name| name.to_str())
			.filter(|name| matches!(*name, "sh" | "bash" | "zsh"))
	{
		match forward::run_shell_multicall(shell_name, &args).await {
			Ok(code) => std::process::exit(code),
			Err(err) => {
				eprintln!("{err}");
				std::process::exit(126);
			}
		}
	}

	match args.first().and_then(|arg| arg.to_str()) {
		Some("--version") if args.len() == 1 => {
			println!("aidash-acp {}", env!("CARGO_PKG_VERSION"));
			return Ok(());
		}
		Some("--capabilities") if args.len() == 1 => {
			let manifest = AcpManifest {
				protocol_version: AcpProtocolVersion(SemVer {
					major: 1,
					minor: 0,
					patch: 0,
				}),
				capabilities: [
					"account_sign_in",
					"job_files",
					"acp_process",
					"direct_control",
				]
				.map(String::from)
				.into(),
			};
			println!("{}", serde_json::to_string(&manifest)?);
			return Ok(());
		}
		Some("control") if args.len() == 1 => return control::run().await,
		Some("mcp-bridge") if args.len() == 1 => return bridge::run().await,
		Some("idle") if args.len() == 1 => return forward::run_idle().await,
		Some("terminate-all") if args.len() == 1 => {
			if let Err(err) = forward::run_terminate_all() {
				eprintln!("{err}");
				std::process::exit(1);
			}
			return Ok(());
		}
		Some("forward-exec") => match forward::run_forward_exec(&args[1..]).await {
			Ok(code) => std::process::exit(code),
			Err(err) => {
				eprintln!("{err}");
				std::process::exit(126);
			}
		},
		Some("agy-pre-tool-hook") if args.len() == 1 => match forward::run_agy_pre_tool_hook() {
			Ok(code) => std::process::exit(code),
			Err(err) => {
				eprintln!("{err}");
				std::process::exit(1);
			}
		},
		Some("files") => {
			if files::run(&args[1..]).is_err() {
				eprintln!("External Agent file transfer failed");
				std::process::exit(1);
			}
			return Ok(());
		}
		Some("account-sign-in") => {
			if let Err(code) = sign_in::run(&args[1..]).await {
				std::process::exit(code);
			}
			return Ok(());
		}
		_ => {}
	}
	let [adapters, profile, work]: [PathBuf; 3] = args
		.into_iter()
		.map(PathBuf::from)
		.collect::<Vec<_>>()
		.try_into()
		.map_err(|_| "expected adapter, profile and workspace directory arguments")?;
	let session_dir = env::var_os("AIDASH_ACP_SESSION_DIR")
		.map(|value| {
			let path = PathBuf::from(value);
			if path.is_absolute() {
				Ok(path)
			} else {
				Err("invalid ACP session directory")
			}
		})
		.transpose()?;
	let authentication_challenge_file = env::var_os("AIDASH_ACP_AUTH_CHALLENGE_FILE")
		.map(|value| {
			let path = PathBuf::from(value);
			if path.is_absolute() {
				Ok(path)
			} else {
				Err("invalid ACP authentication challenge file")
			}
		})
		.transpose()?;
	let proxy = pod::proxy()?;
	let mounts = Mounts {
		adapters: &adapters,
		profile: &profile,
		work: &work,
		session: session_dir.as_deref(),
		authentication_challenge_file: authentication_challenge_file.as_deref(),
		proxy: proxy.as_deref(),
	};
	// The job is the first line of stdin (or all of it, up to end of input). The
	// Runner keeps stdin open for a prompt job and writes permission answers on
	// the lines after it.
	let mut input = Vec::new();
	io::stdin()
		.lock()
		.take(MAX_INPUT_BYTES + 1)
		.read_until(b'\n', &mut input)?;
	if input.len() as u64 > MAX_INPUT_BYTES {
		return Err("ACP job request too large".into());
	}
	let job: Job = serde_json::from_slice(&input).map_err(|_| "invalid ACP job request")?;
	let stream_history = env::var_os("AIDASH_ACP_STREAM_HISTORY").is_some_and(|value| value == "1")
		&& matches!(
			job.request,
			JobRequest::Prompt { .. } | JobRequest::RecoverHistory { .. }
		);
	let cancel = CancellationToken::new();
	let permissions = matches!(job.request, JobRequest::Prompt { .. }).then(|| {
		let deadline = Instant::now() + std::time::Duration::from_secs(job.timeout_seconds);
		let broker = Arc::new(StdioPermissions::new(
			io::stdout(),
			deadline,
			job.permission_wait(),
		));
		let answers = Arc::clone(&broker);
		// A blocking thread reads the answers: stdin was opened through std, whose
		// buffer holds what follows the job line.
		std::thread::spawn(move || {
			for line in io::stdin().lock().lines() {
				match line {
					Ok(line) => answers.answer_line(&line),
					Err(_) => break,
				}
			}
			// End of input or a broken pipe: nothing more will be allowed.
			answers.close();
		});
		broker as Arc<dyn PermissionBroker>
	});
	let run = process::run_with_permissions(
		mounts,
		job,
		cancel.clone(),
		move |record| {
			if stream_history {
				let mut output = io::stdout().lock();
				// Keep the complete reply as the fallback when the stream fails.
				let _ = record
					.write_json_line(&mut output)
					.and_then(|()| output.flush());
			}
		},
		permissions,
	);
	let stopped = pod::termination()?;
	tokio::pin!(run);
	let reply = tokio::select! {
		result = &mut run => result?,
		() = stopped => {
			cancel.cancel();
			run.await?
		}
	};
	let mut output = io::stdout().lock();
	serde_json::to_writer(&mut output, &reply)?;
	output.write_all(b"\n")?;
	Ok(())
}
