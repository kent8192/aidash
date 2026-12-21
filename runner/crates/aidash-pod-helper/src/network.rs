use super::*;
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
};
pub fn nonce(s: &str) -> Result<[u8; 16]> {
	ensure!(s.len() == 32 && s.is_ascii(), "invalid canary nonce");
	let mut b = [0; 16];
	for (i, v) in b.iter_mut().enumerate() {
		*v = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)?
	}
	Ok(b)
}
fn addr(host: &str, port: u16) -> Result<SocketAddr> {
	ensure!(port > 0, "invalid port");
	Ok(SocketAddr::new(host.parse()?, port))
}
fn connect(a: SocketAddr, t: u64) -> bool {
	TcpStream::connect_timeout(&a, Duration::from_secs(t)).is_ok()
}
pub fn target(t: &Value) -> Result<SocketAddr> {
	addr(
		t["address"].as_str().context("address")?,
		t["port"].as_u64().context("port")?.try_into()?,
	)
}
pub fn report(t: &Value) -> Result<Value> {
	let mut r = json!({});
	for name in ["gateway", "peer", "node", "metadata", "internet"] {
		r[name] = json!(connect(target(&t[name])?, 2))
	}
	Ok(r)
}
fn serve(tcp: u16, udp: u16, key: [u8; 16]) -> Result<()> {
	let socket = UdpSocket::bind(("0.0.0.0", udp))?;
	let server = TcpListener::bind(("0.0.0.0", tcp))?;
	let seen = Arc::new([AtomicBool::new(false), AtomicBool::new(false)]);
	let flags = seen.clone();
	std::thread::spawn(move || {
		let mut b = [0u8; 64];
		while let Ok((n, _)) = socket.recv_from(&mut b) {
			if b[..n] == key {
				flags[0].store(true, Ordering::Release)
			}
			if b[..n].strip_prefix(b"control") == Some(&key[..]) {
				flags[1].store(true, Ordering::Release)
			}
		}
		std::process::exit(1)
	});
	for stream in server.incoming() {
		let mut stream = stream?;
		let flags = seen.clone();
		std::thread::spawn(move || -> io::Result<()> {
			use std::io::BufRead;
			stream.set_read_timeout(Some(Duration::from_secs(2)))?;
			let mut line = String::new();
			let mut reader = io::BufReader::new((&stream).take(8192));
			if reader.read_line(&mut line)? == 0 {
				return Ok(());
			}
			loop {
				let mut header = String::new();
				if reader.read_line(&mut header)? == 0 || header.trim().is_empty() {
					break;
				}
			}
			let body = match line.split_whitespace().nth(1) {
				Some("/seen") => flags[0].load(Ordering::Acquire).to_string(),
				Some("/control-seen") => flags[1].load(Ordering::Acquire).to_string(),
				_ => "ready".to_owned(),
			};
			write!(
				stream,
				"HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
				body.len()
			)
		});
	}
	Ok(())
}
fn get(route: &str) -> Result<String> {
	let timeout = Duration::from_secs(2);
	let mut s = TcpStream::connect_timeout(&"127.0.0.1:18080".parse()?, timeout)?;
	s.set_read_timeout(Some(timeout))?;
	write!(s, "GET /{route} HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
	let mut reply = String::new();
	s.take(8192).read_to_string(&mut reply)?;
	Ok(reply
		.split_once("\r\n\r\n")
		.context("missing canary body")?
		.1
		.to_owned())
}
fn ingress() -> Result<()> {
	#[cfg(target_os = "linux")]
	check(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) })?;
	let server = TcpListener::bind(("0.0.0.0", 0))?;
	println!("{}", json!({"port":server.local_addr()?.port()}));
	io::stdout().flush()?;
	let end = Instant::now() + Duration::from_secs(90);
	while Instant::now() < end {
		let mut fds = [0, server.as_raw_fd()].map(|fd| libc::pollfd {
			fd,
			events: libc::POLLIN,
			revents: 0,
		});
		check(unsafe { libc::poll(fds.as_mut_ptr(), 2, 500) })?;
		if fds[0].revents != 0 {
			break;
		}
		if fds[1].revents != 0 {
			drop(server.accept()?)
		}
	}
	Ok(())
}
pub fn run(args: &[&str]) -> Result<()> {
	let result = match args {
		["ingress-listen"] => return ingress(),
		["port-check", uid, p, host @ ..] if host.len() < 2 => {
			pod(uid)?;
			json!({"ready":connect(addr(host.first().unwrap_or(&"127.0.0.1"),p.parse()?)?,1)})
		}
		["network-canary", "serve", tcp, udp, key] => {
			return serve(tcp.parse()?, udp.parse()?, nonce(key)?);
		}
		["network-canary", "connect", h, p] => json!({"connected":connect(addr(h,p.parse()?)?,2)}),
		["network-canary", "positive", t] => {
			let mut r = report(&serde_json::from_str(t)?)?;
			r["peer"] = json!(r["peer"] == true && get("ready").is_ok_and(|s| s == "ready"));
			r
		}
		["network-canary", "udp-control", h, p, key] => {
			let s = UdpSocket::bind(("0.0.0.0", 0))?;
			s.send_to(
				&[&b"control"[..], &nonce(key)?].concat(),
				addr(h, p.parse()?)?,
			)?;
			return Ok(());
		}
		["network-canary", route @ ("seen" | "control-seen")] => {
			json!(get(route)?.parse::<bool>()?)
		}
		_ => bail!("invalid network request"),
	};
	println!("{result}");
	Ok(())
}

#[test]
fn loopback_evidence() -> Result<()> {
	let server = TcpListener::bind(("127.0.0.1", 0))?;
	let addr = server.local_addr()?;
	let mut targets = json!({});
	for k in ["gateway", "peer", "node", "metadata", "internet"] {
		targets[k] = json!({"address":"127.0.0.1","port":addr.port()})
	}
	assert!(
		report(&targets)?
			.as_object()
			.unwrap()
			.values()
			.all(|v| v == true)
	);
	drop(server);
	assert!(
		report(&targets)?
			.as_object()
			.unwrap()
			.values()
			.all(|v| v == false)
	);
	assert!(nonce("00").is_err());
	assert!(target(&json!({"address":"localhost","port":1})).is_err());
	Ok(())
}
