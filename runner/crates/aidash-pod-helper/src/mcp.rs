use super::*;
use std::os::fd::AsFd;
use std::{
	io::{BufRead, BufReader},
	os::unix::{
		net::{UnixListener, UnixStream},
		process::CommandExt,
	},
	process::{Child, Command, Stdio},
	sync::atomic::{AtomicBool, Ordering},
};
const LIMIT: usize = 4 << 20;
const FRAME: usize = LIMIT + 4096;
static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: i32) {
	STOP.store(true, Ordering::Relaxed)
}
fn seconds(n: u64) -> Result<Duration> {
	ensure!((1..=3600).contains(&n), "invalid MCP timeout");
	Ok(Duration::from_secs(n))
}
fn encode(v: &Value, max: usize) -> Result<Vec<u8>> {
	let mut b = serde_json::to_vec(v)?;
	ensure!(b.len() <= max, "MCP message exceeds 4 MiB");
	b.push(b'\n');
	Ok(b)
}
fn nonblocking(fd: &impl AsRawFd) -> Result<()> {
	let fd = fd.as_raw_fd();
	let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
	check(flags)?;
	check(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) })?;
	Ok(())
}
fn wait(fd: i32, event: i16, end: Instant) -> Result<()> {
	loop {
		ensure!(!STOP.load(Ordering::Relaxed), "session stopped");
		let ms = end.saturating_duration_since(Instant::now()).as_millis();
		ensure!(ms > 0, "MCP call timed out; session closed");
		let mut p = libc::pollfd {
			fd,
			events: event,
			revents: 0,
		};
		let n = unsafe { libc::poll(&mut p, 1, ms.min(100) as i32) };
		check(n)?;
		if n > 0 {
			return Ok(());
		}
	}
}
fn send(mut out: impl Write + AsFd, v: &Value, max: usize, end: Instant) -> Result<()> {
	let bytes = encode(v, max)?;
	let mut data = &bytes[..];
	while !data.is_empty() {
		wait(out.as_fd().as_raw_fd(), libc::POLLOUT, end)?;
		match out.write(data) {
			Ok(0) => bail!("MCP process closed stdin"),
			Ok(n) => data = &data[n..],
			Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
			Err(e) => return Err(e.into()),
		}
	}
	Ok(())
}
fn line<T: Read + AsFd>(reader: &mut BufReader<T>, max: usize, end: Instant) -> Result<Value> {
	let mut data = Vec::new();
	loop {
		if reader.buffer().is_empty() {
			wait(reader.get_ref().as_fd().as_raw_fd(), libc::POLLIN, end)?
		}
		let b = reader.fill_buf()?;
		ensure!(!b.is_empty(), "MCP process exited");
		let len = b
			.iter()
			.position(|c| *c == b'\n')
			.map_or(b.len(), |i| i + 1);
		ensure!(data.len() + len <= max + 1, "MCP response exceeds 4 MiB");
		data.extend_from_slice(&b[..len]);
		reader.consume(len);
		if data.last() == Some(&b'\n') {
			return Ok(serde_json::from_slice(&data)?);
		}
	}
}
struct Server(Child);
impl Drop for Server {
	fn drop(&mut self) {
		if self.0.try_wait().ok().flatten().is_none() {
			let pid = self.0.id() as i32;
			unsafe {
				libc::kill(-pid, libc::SIGTERM);
			}
			let until = Instant::now() + Duration::from_secs(5);
			while Instant::now() < until && self.0.try_wait().ok().flatten().is_none() {
				sleep(Duration::from_millis(20))
			}
			unsafe {
				libc::kill(-pid, libc::SIGKILL);
			}
			let _ = self.0.wait();
		}
	}
}
fn spawn(c: &mut Command) -> Result<Server> {
	match c.process_group(0).spawn() {
		Ok(p) => Ok(Server(p)),
		Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => std::process::exit(75),
		Err(e) => Err(e.into()),
	}
}
fn start(config: &Value) -> Result<Server> {
	let args = config["command"]
		.as_array()
		.context("missing command")?
		.iter()
		.map(|v| {
			v.as_str()
				.filter(|s| !s.is_empty() && !s.contains('\0'))
				.context("invalid command")
		})
		.collect::<Result<Vec<_>>>()?;
	ensure!(!args.is_empty(), "empty command");
	let install = config["install"].as_str().context("missing install")?;
	let data = config["plugin_data"]
		.as_str()
		.context("missing plugin_data")?;
	let root = env::current_dir()?;
	let relative = Path::new(data)
		.strip_prefix("/scratch")
		.unwrap_or(Path::new(data));
	let relative = relative.to_str().context("invalid plugin_data")?;
	let relative = if relative.is_empty() { "." } else { relative };
	let target = root.join(relative);
	files::open_dir(&File::open(&root)?, relative, Some(0o700))?;
	let target = target.canonicalize()?;
	ensure!(target.starts_with(&root), "invalid plugin_data");

	let mut vars = std::collections::BTreeMap::new();
	for (k, v) in config["env"].as_object().context("missing env")? {
		let value = v.as_str().context("invalid environment")?;
		ensure!(
			!k.is_empty() && !k.contains(['=', '\0']) && !value.contains('\0'),
			"invalid environment"
		);
		if !matches!(
			k.as_str(),
			"HTTP_PROXY"
				| "HTTPS_PROXY"
				| "http_proxy"
				| "https_proxy"
				| "NO_PROXY" | "no_proxy"
				| "NODE_USE_ENV_PROXY"
				| "PLUGIN_DATA"
		) {
			vars.insert(k, value);
		}
	}
	unsafe {
		libc::signal(libc::SIGTERM, stop as *const () as usize);
	}
	if !install.is_empty() {
		let mut child = spawn(
			Command::new("/bin/sh")
				.args(["-c", install])
				.envs(&vars)
				.env("PLUGIN_DATA", &target),
		)?;
		let end = Instant::now() + Duration::from_secs(300);
		loop {
			if let Some(status) = child.0.try_wait()? {
				ensure!(status.success(), "MCP installation failed");
				break;
			}
			ensure!(
				Instant::now() < end && !STOP.load(Ordering::Relaxed),
				"MCP install interrupted"
			);
			sleep(Duration::from_millis(50))
		}
	}
	spawn(
		Command::new(args[0])
			.args(&args[1..])
			.envs(vars)
			.env("PLUGIN_DATA", target)
			.stdin(Stdio::piped())
			.stdout(Stdio::piped()),
	)
}
fn relay(
	request: &Value,
	input: &mut std::process::ChildStdin,
	output: &mut BufReader<std::process::ChildStdout>,
) -> Result<Value> {
	let m = &request["message"];
	ensure!(m.is_object(), "invalid MCP call");
	let end = Instant::now()
		+ seconds(
			request["timeout_seconds"]
				.as_u64()
				.context("missing timeout")?,
		)?;
	send(&mut *input, m, LIMIT, end)?;
	let Some(id) = m.get("id") else {
		return Ok(json!({}));
	};
	loop {
		let reply = line(output, LIMIT, end)?;
		ensure!(reply.is_object(), "invalid MCP response");
		if reply.get("method").is_none()
			&& (reply.get("result").is_some() || reply.get("error").is_some())
			&& reply["id"] == *id
		{
			return Ok(reply);
		}
		if reply.get("method").is_some() && reply.get("id").is_some() {
			let mut answer = json!({"jsonrpc":"2.0","id":reply["id"]});
			if reply["method"] == "ping" {
				answer["result"] = json!({})
			} else {
				answer["error"] = json!({"code":-32601,"message":"Method not found"})
			}
			send(&mut *input, &answer, LIMIT, end)?;
		}
	}
}
struct SocketPath<'a>(&'a str);
impl Drop for SocketPath<'_> {
	fn drop(&mut self) {
		let _ = fs::remove_file(self.0);
	}
}
fn serve(path: &str, config: Value) -> Result<()> {
	let mut child = start(&config)?;
	let mut input = child.0.stdin.take().unwrap();
	let mut output = BufReader::new(child.0.stdout.take().unwrap());
	nonblocking(&input)?;
	nonblocking(output.get_ref())?;
	unsafe {
		libc::umask(0o177);
	}
	let server = UnixListener::bind(path)?;
	let _cleanup = SocketPath(path);
	fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
	server.set_nonblocking(true)?;
	let mut ready = false;
	while !STOP.load(Ordering::Relaxed) {
		if let Some(status) = child.0.try_wait()? {
			ensure!(
				ready || status.code().unwrap_or(0) == 0,
				"MCP startup failed"
			);
			break;
		}
		let (stream, _) = match server.accept() {
			Ok(v) => v,
			Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
				sleep(Duration::from_millis(20));
				continue;
			}
			Err(e) => return Err(e.into()),
		};
		stream.set_nonblocking(true)?;
		let mut end = Instant::now() + Duration::from_secs(3601);
		let result = (|| -> Result<()> {
			let req = line(&mut BufReader::new(&stream), FRAME, end)?;
			let response = if req["ping"] == true {
				ready = child.0.try_wait()?.is_none();
				json!({"ready":ready})
			} else {
				end = Instant::now()
					+ seconds(req["timeout_seconds"].as_u64().context("missing timeout")?)?
					+ Duration::from_secs(1);
				json!({"message":relay(&req,&mut input,&mut output)?})
			};
			send(&stream, &response, FRAME, end)
		})();
		if let Err(e) = result {
			let _ = send(
				&stream,
				&json!({"error":e.to_string()}),
				FRAME,
				end.min(Instant::now() + Duration::from_secs(1)),
			);
			break;
		}
	}
	Ok(())
}
pub fn run(args: &[&str]) -> Result<()> {
	let (path, request, timeout) = match args {
		["serve", p, c] => return serve(p, serde_json::from_str(c)?),
		["ping", p] => (*p, json!({"ping":true}), Duration::from_secs(2)),
		["call", p, t] => {
			let n = t.parse()?;
			let duration = seconds(n)?;
			let message = line(
				&mut BufReader::new(io::stdin()),
				LIMIT,
				Instant::now() + duration,
			)?;
			ensure!(message.is_object(), "invalid MCP call");
			(
				*p,
				json!({"message":message,"timeout_seconds":n}),
				duration + Duration::from_secs(1),
			)
		}
		_ => bail!("invalid MCP session request"),
	};
	let end = Instant::now() + timeout;
	let stream = UnixStream::connect(path)?;
	stream.set_nonblocking(true)?;
	send(&stream, &request, FRAME, end)?;
	let response = line(&mut BufReader::new(stream), FRAME, end)?;
	ensure!(response.get("error").is_none(), "{}", response["error"]);
	println!("{response}");
	Ok(())
}
