mod proxy;
mod session;
mod tabs;
mod tokens;

use crate::{Command, Duration, Group, Result};
use serde_json::{Value, json};
use std::{
	fs,
	io::{Read, Write},
	os::unix::fs::DirBuilderExt,
	path::{Path, PathBuf},
	process::Stdio,
};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	time::timeout,
};

const ROOT: &str = "/tmp/aidash-browser";
const LIMIT: u64 = 4 << 20;
fn valid(value: &str, min: usize, max: usize) -> bool {
	(min..=max).contains(&value.len())
		&& value
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn directory(path: &Path) -> Result<()> {
	fs::DirBuilder::new()
		.recursive(true)
		.mode(0o700)
		.create(path)?;
	if !path.symlink_metadata()?.is_dir() {
		return Err("directory".into());
	}
	Ok(())
}

fn atomic(path: &Path, text: &str) -> Result<()> {
	let mut file = tempfile::NamedTempFile::new_in(path.parent().ok_or("directory")?)?;
	file.write_all(text.as_bytes())?;
	file.persist(path)?;
	Ok(())
}

fn input() -> Result<Value> {
	let mut data = vec![];
	std::io::stdin().take(LIMIT + 1).read_to_end(&mut data)?;
	if data.len() as u64 > LIMIT {
		return Err("limit".into());
	}
	Ok(serde_json::from_slice(&data)?)
}

fn validate(req: &Value) -> Result<(&str, u16)> {
	let token = req["token"]
		.as_str()
		.filter(|s| valid(s, 32, 128))
		.ok_or("token")?;
	let port = req["handover_port"]
		.as_u64()
		.filter(|p| (1024..=65535).contains(p))
		.ok_or("port")?;
	let state = &req["storage_state"];
	if !state.is_null()
		&& (!state.is_object()
			|| ["origins", "cookies"]
				.iter()
				.any(|k| state.get(k).is_some_and(|a| !a.is_array())))
	{
		return Err("storage state".into());
	}
	Ok((token, port as u16))
}

fn command(bin: impl AsRef<std::ffi::OsStr>) -> Command {
	let mut cmd = Command::new(bin);
	for key in proxy::VARIABLES {
		cmd.env_remove(key);
	}
	cmd.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null());
	cmd
}

fn bridge() -> Result<Command> {
	let bin = Path::new("/.aidash-helpers/aidash-pod-helper");
	if bin.is_file() {
		let manifest: aidash_runner_protocol::version::HelperManifest =
			serde_json::from_slice(&fs::read("/.aidash-helpers/manifest.json")?)?;
		if !matches!(manifest.protocol_version.0.major, 1 | 2)
			|| !manifest.capabilities.contains("mcp_session")
		{
			return Err("incompatible MCP bridge".into());
		}
		let mut cmd = command(bin);
		cmd.arg("mcp");
		return Ok(cmd);
	}
	let mut cmd = command("/.aidash-helpers/loader");
	let mounted = "/.aidash-helpers/mcp_session.py";
	cmd.args([
		"--library-path",
		"/.aidash-helpers/lib:/.aidash-helpers/python/lib",
		"/.aidash-helpers/python/bin/python3",
		"-I",
		if Path::new(mounted).is_file() {
			mounted
		} else {
			"/opt/aidash/mcp_session.py"
		},
	]);
	Ok(cmd)
}

fn socket(run: &str) -> String {
	format!("/run/aidash/mcp-browser-{run}.sock")
}

async fn communicate(cmd: &mut Command, data: Option<&Value>, seconds: u64) -> Result<Vec<u8>> {
	let mut child = Group::spawn(cmd.stdin(Stdio::piped()).stdout(Stdio::piped()))?;
	timeout(Duration::from_secs(seconds), async {
		let mut stdin = child.0.stdin.take().ok_or("stdin")?;
		if let Some(value) = data {
			stdin.write_all(format!("{value}\n").as_bytes()).await?;
		}
		drop(stdin);
		let mut bytes = vec![];
		child
			.0
			.stdout
			.take()
			.ok_or("stdout")?
			.take(LIMIT + 4096)
			.read_to_end(&mut bytes)
			.await?;
		if !child.0.wait().await?.success() {
			return Err("bridge failed".into());
		}
		Ok(bytes)
	})
	.await?
}

async fn ping_bridge(cmd: &mut Command, sock: &str) -> bool {
	let Ok(bytes) = communicate(cmd.args(["ping", sock]), None, 3).await else {
		return false;
	};
	serde_json::from_slice::<Value>(&bytes).is_ok_and(|v| v["ready"] == true)
}

async fn mcp_with(cmd: &mut Command, sock: &str, msg: Value, seconds: u64) -> Result<Value> {
	if !(1..=3600).contains(&seconds) {
		return Err("timeout".into());
	}
	let bytes = communicate(
		cmd.args(["call", sock, &seconds.to_string()]),
		Some(&msg),
		seconds + 2,
	)
	.await?;
	let mut reply: Value = serde_json::from_slice(&bytes)?;
	Ok(reply
		.get_mut("message")
		.ok_or("missing MCP response")?
		.take())
}

async fn mcp(run: &str, msg: Value, seconds: u64) -> Result<Value> {
	mcp_with(&mut bridge()?, &socket(run), msg, seconds).await
}

async fn state(action: &str, port: u16, data: Option<&Value>) -> Result<Vec<u8>> {
	communicate(
		command("node").args(["/opt/aidash/browser/state.mjs", action, &port.to_string()]),
		data,
		if data.is_some() { 120 } else { 60 },
	)
	.await
}

fn status(dir: &Path) -> Result<Value> {
	match fs::read(dir.join("status.json")) {
		Ok(data) => Ok(serde_json::from_slice(&data)?),
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({"state":"absent"})),
		Err(e) => Err(e.into()),
	}
}

fn cdp(dir: &Path) -> Result<u16> {
	Ok(serde_json::from_value(status(dir)?["cdp_port"].clone())?)
}

async fn cap(dir: &Path) -> Result<usize> {
	tabs::cap(dir, cdp(dir)?).await
}

async fn call(run: &str, dir: &Path, seconds: u64, req: Value) -> Result<Value> {
	let tool = req["tool"].as_str().ok_or("tool")?;
	let args = req.get("arguments").cloned().unwrap_or(json!({}));
	if !args.is_object() {
		return Err("arguments".into());
	}
	let reply = mcp(
		run,
		json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":tool,"arguments":args}}),
		seconds,
	)
	.await?;
	let (mut content, error) = if let Some(err) = reply.get("error") {
		let text: String = err["message"]
			.as_str()
			.unwrap_or("tool call failed")
			.chars()
			.take(2000)
			.collect();
		(vec![json!({"type":"text","text":text})], true)
	} else {
		let result = reply.get("result").ok_or("missing result")?;
		(
			result["content"].as_array().cloned().unwrap_or_default(),
			result["isError"] == true,
		)
	};
	if let Ok(n) = cap(dir).await
		&& n > 0
	{
		let suffix = if n == 1 { "" } else { "s" };
		content.push(
			json!({"type":"text","text":format!("Closed {n} newest tab{suffix}: at most 5 tabs per Run.")}),
		);
	}
	Ok(json!({"content":content,"is_error":error}))
}

pub async fn run(args: &[&str]) -> Result<()> {
	if args == ["proxy"] {
		let port = proxy::start().await?;
		println!("{}", json!({"port":port}));
		std::io::stdout().flush()?;
		tokio::signal::ctrl_c().await?;
		return Ok(());
	}
	let run = match args {
		["session" | "tabs", run] | ["ctl" | "tokens", _, run, ..]
			if valid(run, 1, 64) && !matches!(*run, "tokens" | "slots") =>
		{
			*run
		}
		_ => return Err("invalid browser control request".into()),
	};
	let dir = Path::new(ROOT).join(run);
	let result = match args {
		["session", _] => return session::run(run, &dir).await,
		["tokens", rest @ ..] => tokens::command(rest)?,
		["tabs", _] => json!({"closed":cap(&dir).await?}),
		["ctl", "prepare", _] => {
			let req = input()?;
			let (token, port) = validate(&req)?;
			directory(&dir)?;
			atomic(
				&dir.join("request.json"),
				&json!({"token":token,"handover_port":port,"storage_state":req["storage_state"]})
					.to_string(),
			)?;
			json!({"prepared":true})
		}
		["ctl", "status", _] => status(&dir)?,
		["ctl", "call", _, seconds] => call(run, &dir, seconds.parse()?, input()?).await?,
		["ctl", "state", _] => {
			json!({"storage_state":serde_json::from_slice::<Value>(&state("export",cdp(&dir)?,None).await?)?})
		}
		["ctl", "cleanup", _] => {
			tokens::remove(run);
			let _ = fs::remove_dir_all(dir);
			json!({"cleaned":true})
		}
		_ => return Err("invalid browser control request".into()),
	};
	print!("{result}");
	Ok(())
}
