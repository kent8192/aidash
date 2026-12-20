use super::*;
use subtle::ConstantTimeEq;
use tokio::{
	io::BufReader,
	net::{TcpListener, TcpStream},
};

// The domain owns the human handover deadline. The supervisor renews this
// shorter routing lease while alive so even SIGKILL cannot leave a stale route.
const LEASE: Duration = Duration::from_secs(60);
fn path(run: &str) -> PathBuf {
	Path::new(ROOT).join(format!("tokens/{run}.tok"))
}

pub fn write(run: &str, token: &str, port: u16) -> Result<()> {
	if !valid(token, 32, 128) || port < 1024 {
		return Err("invalid token".into());
	}
	let file = path(run);
	directory(file.parent().unwrap())?;
	atomic(&file, &format!("{token}: 127.0.0.1:{port}\n"))
}
// Update only the existing inode. Removal must permanently revoke a live route.
pub fn renew(run: &str) -> Result<()> {
	match fs::File::open(path(run)) {
		Ok(file) => file.set_modified(std::time::SystemTime::now())?,
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
		Err(e) => return Err(e.into()),
	}
	Ok(())
}

pub fn remove(run: &str) {
	let _ = fs::remove_file(path(run));
}

// A slot can be reused sooner than the routing lease expires after SIGKILL.
pub fn revoke_port(port: u16) -> Result<()> {
	let dir = Path::new(ROOT).join("tokens");
	directory(&dir)?;
	for entry in fs::read_dir(dir)? {
		let entry = entry?;
		let file = entry.path();
		if file.extension().is_some_and(|s| s == "tok")
			&& entry.file_type()?.is_file()
			&& fs::read_to_string(&file)
				.is_ok_and(|line| line.ends_with(&format!(": 127.0.0.1:{port}\n")))
		{
			fs::remove_file(file)?;
		}
	}
	Ok(())
}

fn verify(path: &Path, token: &str) -> Option<u16> {
	if !valid(token, 32, 128) {
		return None;
	}
	let f = fs::File::open(path).ok()?;
	if f.metadata().ok()?.modified().ok()?.elapsed().ok()? >= LEASE {
		return None;
	}
	let mut text = String::new();
	f.take(256).read_to_string(&mut text).ok()?;
	let (key, port) = text.trim_end().split_once(": 127.0.0.1:")?;
	if !bool::from(key.as_bytes().ct_eq(token.as_bytes())) {
		return None;
	}
	port.parse().ok()
}

fn lookup(dir: &Path, token: &str) -> Option<u16> {
	fs::read_dir(dir)
		.ok()?
		.flatten()
		.filter(|e| {
			e.path().extension().is_some_and(|s| s == "tok")
				&& e.file_type().is_ok_and(|t| t.is_file())
		})
		.find_map(|entry| verify(&entry.path(), token))
}

// websockify's JSONTokenApi is local only. No request URL reaches a log.
pub async fn serve() -> Result<u16> {
	let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
	let port = listener.local_addr()?.port();
	tokio::spawn(async move {
		while let Ok((stream, _)) = listener.accept().await {
			tokio::spawn(timeout(Duration::from_secs(5), answer(stream)));
		}
	});
	Ok(port)
}

async fn answer(stream: TcpStream) -> Result<()> {
	let mut stream = BufReader::new(stream);
	let head = proxy::head(&mut stream).await?;
	let token = std::str::from_utf8(&head)?
		.strip_prefix("GET /")
		.and_then(|s| s.split_once(' '))
		.ok_or("request")?
		.0;
	let (status, body) = match lookup(&Path::new(ROOT).join("tokens"), token) {
		Some(port) => (
			"200 OK",
			json!({"host":"127.0.0.1","port":port}).to_string(),
		),
		None => ("404 Not Found", String::new()),
	};
	stream
		.write_all(
			format!(
				"HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
				body.len()
			)
			.as_bytes(),
		)
		.await?;
	Ok(())
}

pub fn command(args: &[&str]) -> Result<Value> {
	match args {
		["remove", run] => {
			remove(run);
			Ok(json!({"removed":true}))
		}
		["write", run, port] => {
			let v = input()?;
			write(run, v["token"].as_str().ok_or("token")?, port.parse()?)?;
			Ok(json!({"written":true}))
		}
		["verify", run] => {
			let v = input()?;
			let token = v["token"].as_str().ok_or("token")?;
			Ok(json!({"valid":verify(&path(run),token).is_some()}))
		}
		_ => Err("tokens".into()),
	}
}
