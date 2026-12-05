//! One bounded ACP job over stdin/stdout. Run inside a provisioned job.

use std::{
	env,
	error::Error,
	io::{self, Read, Write},
	net::SocketAddr,
	num::NonZeroU16,
	path::PathBuf,
};

use aidash_acp::{
	CancellationToken,
	process::{self, Job, JobRequest, Mounts},
};

const MAX_INPUT_BYTES: u64 = 1024 * 1024;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
	let mut args = env::args_os().skip(1).peekable();
	let terminal_login = args
		.peek()
		.is_some_and(|arg| arg == "claude-terminal-login");
	if terminal_login {
		args.next();
	}
	let [adapters, profile, work]: [PathBuf; 3] = args
		.map(PathBuf::from)
		.collect::<Vec<_>>()
		.try_into()
		.map_err(|_| "expected adapter, profile and workspace directory arguments")?;
	let authentication_browser_port = env::var_os("AIDASH_ACP_AUTH_BROWSER_PORT")
		.map(|port| {
			port.to_str()
				.and_then(|port| port.parse::<NonZeroU16>().ok())
				.ok_or("invalid ACP authentication browser port")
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
		authentication_browser_port,
		proxy,
	};
	if terminal_login {
		process::claude_terminal_login(mounts).await?;
		return Ok(());
	}
	let mut input = Vec::new();
	io::stdin()
		.take(MAX_INPUT_BYTES + 1)
		.read_to_end(&mut input)?;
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
	let run = process::run_observed(mounts, job, cancel.clone(), move |record| {
		if stream_history {
			let mut output = io::stdout().lock();
			// Keep the complete reply as the fallback when the stream fails.
			let _ = record
				.write_json_line(&mut output)
				.and_then(|()| output.flush());
		}
	});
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
