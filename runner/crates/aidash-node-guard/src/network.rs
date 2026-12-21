use super::*;
use std::{
	io::BufRead,
	net::{Ipv4Addr, TcpListener, TcpStream, UdpSocket},
	os::unix::process::CommandExt,
};
fn nonce(s: &str) -> Result<Vec<u8>> {
	ensure!(
		s.len() == 32
			&& s.bytes()
				.all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
		"invalid probe nonce"
	);
	Ok(hex::decode(s)?)
}
fn receipt(s: &str, control: bool) -> PathBuf {
	root().join(format!(
		"network-{s}.seen{}",
		if control { ".control" } else { "" }
	))
}
pub fn listen(s: &str) -> Result<()> {
	let probe = nonce(s)?;
	let control = [b"control".as_slice(), &probe].concat();
	let tcp = TcpListener::bind(("0.0.0.0", 0))?;
	tcp.set_nonblocking(true)?;
	let port = tcp.local_addr()?.port();
	let udp = UdpSocket::bind(("0.0.0.0", port))?;
	udp.set_read_timeout(Some(Duration::from_millis(100)))?;
	println!("{port}");
	io::stdout().flush()?;
	let end = Instant::now() + Duration::from_secs(90);
	let mut buf = [0; 65536];
	while Instant::now() < end {
		let _ = tcp.accept();
		match udp.recv_from(&mut buf) {
			Ok((n, _)) => {
				let data = &buf[..n];
				if data == probe || data == control {
					File::create(receipt(s, data == control))?;
				}
			}
			Err(e)
				if matches!(
					e.kind(),
					io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
				) => {}
			Err(e) => return Err(e.into()),
		}
	}
	Ok(())
}
fn start(s: &str) -> Result<V> {
	nonce(s)?;
	ensure!(
		!receipt(s, false).try_exists()? && !receipt(s, true).try_exists()?,
		"nonce reused"
	);
	let mut child = Command::new("/usr/bin/nsenter")
		.args(["-t", "1", "-n", "--"])
		.arg(env::current_exe()?)
		.args(["listen", s])
		.stdin(Stdio::null())
		.stderr(Stdio::null())
		.stdout(Stdio::piped())
		.process_group(0)
		.spawn()?;
	let output = child.stdout.take().context("listener stdout")?;
	let (tx, rx) = std::sync::mpsc::channel();
	thread::spawn(move || {
		let mut line = String::new();
		if io::BufReader::new(output).read_line(&mut line).is_ok() {
			let _ = tx.send(line);
		}
	});
	let result = (|| -> Result<V> {
		let port = rx
			.recv_timeout(Duration::from_secs(10))?
			.trim()
			.parse::<u16>()?;
		ensure!(
			port != 0 && child.try_wait()?.is_none(),
			"listener unavailable"
		);
		let pid = u64::from(child.id());
		Ok(json!({"nonce":s,"pid":pid,"start":host::identity(pid)?.0,"port":port}))
	})();
	if result.is_err() {
		let _ = child.kill();
		let _ = child.wait();
	}
	result
}
pub fn handle(r: &V, path: &Path, b: &mut V) -> Result<V> {
	let listener = &b["network_listener"];
	let op = field(r, "action")?;
	match op {
		"v2_network_start" => {
			ensure!(listener.is_null(), "listener already active");
			b["network_listener"] = start(field(r, "nonce")?)?;
			save(path, b)?;
			Ok(json!({"port":b["network_listener"]["port"]}))
		}
		"v2_network_reach" | "v2_network_udp_control" => {
			let address = field(r, "address")?.parse::<Ipv4Addr>()?;
			let tcp = op == "v2_network_reach";
			let port = if tcp { 18080 } else { 18081 };
			ensure!(
				address.is_private() && r["port"] == port,
				"invalid network canary target"
			);
			if tcp {
				Ok(
					json!({"reachable":TcpStream::connect_timeout(&(address,port).into(),Duration::from_secs(2)).is_ok()}),
				)
			} else {
				let mut data = b"control".to_vec();
				data.extend(nonce(field(listener, "nonce")?)?);
				UdpSocket::bind(("0.0.0.0", 0))?.send_to(&data, (address, port))?;
				Ok(json!({"sent":true}))
			}
		}
		"v2_network_seen" => {
			let s = field(listener, "nonce")?;
			nonce(s)?;
			Ok(
				json!({"seen":receipt(s,false).try_exists()?,"control_seen":receipt(s,true).try_exists()?}),
			)
		}
		"v2_network_stop" => {
			if !listener.is_null() {
				let s = field(listener, "nonce")?;
				nonce(s)?;
				host::kill(number(listener, "pid")?, field(listener, "start")?, false)?;
				for control in [false, true] {
					optional(fs::remove_file(receipt(s, control)).map_err(Into::into))?;
				}
				b["network_listener"] = V::Null;
				save(path, b)?
			}
			Ok(json!({"stopped":true}))
		}
		_ => bail!("invalid network action"),
	}
}
