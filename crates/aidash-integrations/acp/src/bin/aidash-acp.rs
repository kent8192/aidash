//! One bounded ACP job over stdin/stdout. Run inside a provisioned job.

use std::{
	env,
	error::Error,
	io::{self, BufRead, Read, Write},
	net::SocketAddr,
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
#[path = "helpers/control.rs"]
mod control;
#[path = "helpers/files.rs"]
mod files;
#[path = "helpers/sign_in.rs"]
mod sign_in;

const MAX_INPUT_BYTES: u64 = 1024 * 1024;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
	use aidash_runner_protocol::version::{AcpManifest, AcpProtocolVersion, SemVer};
	let args: Vec<_> = env::args_os().skip(1).collect();
	if args.len() != 3 {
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
			Some("control") if args.len() == 1 => {
				control::run().await?;
				return Ok(());
			}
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
	let proxy = env::var_os("AIDASH_ACP_HTTPS_PROXY")
		.map(|value| {
			value
				.to_str()
				.and_then(|value| value.strip_prefix("http://"))
				.and_then(|address| address.parse::<SocketAddr>().ok())
				.filter(|address| address.port() != 0)
				.ok_or("invalid ACP HTTPS proxy")
		})
		.transpose()?;
	let mounts = Mounts {
		adapters: &adapters,
		profile: &profile,
		work: &work,
		session: session_dir.as_deref(),
		authentication_challenge_file: authentication_challenge_file.as_deref(),
		proxy,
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
	#[cfg(unix)]
	let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
	let stopped = async {
		#[cfg(unix)]
		tokio::select! {
			_ = tokio::signal::ctrl_c() => {},
			_ = terminate.recv() => {},
		}
		#[cfg(not(unix))]
		let _ = tokio::signal::ctrl_c().await;
	};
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
