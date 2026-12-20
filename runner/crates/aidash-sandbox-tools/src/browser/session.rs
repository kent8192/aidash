use super::*;
use std::{
	fs::{File, TryLockError},
	os::unix::fs::OpenOptionsExt,
};
use tokio::{
	net::TcpStream,
	signal::unix::{SignalKind, signal},
	time::{Instant, sleep},
};

fn claim(path: &Path) -> Result<Option<File>> {
	let file = File::options()
		.write(true)
		.create(true)
		.truncate(false)
		.mode(0o600)
		.custom_flags(libc::O_NOFOLLOW)
		.open(path)?;
	match file.try_lock() {
		Ok(()) => Ok(Some(file)),
		Err(TryLockError::WouldBlock) => Ok(None),
		Err(TryLockError::Error(e)) => Err(e.into()),
	}
}

// Locks follow the supervisor lifetime, including abrupt exits.
fn allocate(root: &Path) -> Result<(u16, File)> {
	let slots = root.join("slots");
	directory(&slots)?;
	for slot in 0..8 {
		if let Some(lock) = claim(&slots.join(format!("{slot}.lock")))? {
			return Ok((slot, lock));
		}
	}
	Err("no free browser slot in this Pod".into())
}

fn chromium() -> Result<PathBuf> {
	let root = std::env::var_os("PLAYWRIGHT_BROWSERS_PATH")
		.unwrap_or_else(|| "/opt/playwright-browsers".into());
	let mut paths = vec![];
	for build in fs::read_dir(root)?
		.flatten()
		.filter(|b| b.file_name().as_encoded_bytes().starts_with(b"chromium-"))
	{
		for item in fs::read_dir(build.path())?.flatten() {
			let path = item.path().join("chrome");
			if item
				.file_name()
				.as_encoded_bytes()
				.starts_with(b"chrome-linux")
				&& path.is_file()
			{
				paths.push(path)
			}
		}
	}
	paths
		.into_iter()
		.max()
		.ok_or_else(|| "Chromium is not installed in this image".into())
}

async fn open(port: u16) -> bool {
	matches!(
		timeout(
			Duration::from_secs(1),
			TcpStream::connect(("127.0.0.1", port))
		)
		.await,
		Ok(Ok(_))
	)
}

#[derive(Default)]
struct Children {
	groups: Vec<(&'static str, Group)>,
	web_lock: Option<File>,
}

impl Children {
	fn spawn(&mut self, name: &'static str, cmd: &mut Command) -> Result<()> {
		self.groups.push((name, Group::spawn(cmd)?));
		Ok(())
	}
	fn check(&mut self) -> Result<()> {
		for (name, child) in &mut self.groups {
			if child.0.try_wait()?.is_some() {
				return Err(format!("{name} exited").into());
			}
		}
		Ok(())
	}
	async fn wait(&mut self, seconds: u64, mut ready: impl AsyncFnMut() -> bool) -> Result<()> {
		timeout(Duration::from_secs(seconds), async {
			loop {
				self.check()?;
				if ready().await {
					return Ok(());
				}
				sleep(Duration::from_millis(250)).await;
			}
		})
		.await?
	}
	async fn web(&mut self, port: u16, api: u16) -> Result<()> {
		if let Some(i) = self
			.groups
			.iter()
			.position(|(name, _)| *name == "websockify")
		{
			if self.groups[i].1.0.try_wait()?.is_none() {
				return Ok(());
			}
			self.groups.remove(i);
			self.web_lock = None;
		}
		if open(port).await {
			return Ok(());
		}
		self.web_lock = claim(&Path::new(ROOT).join("slots/web.lock"))?;
		if self.web_lock.is_some() {
			self.spawn(
				"websockify",
				command("websockify").args([
					"--web",
					"/usr/share/novnc",
					"--token-plugin",
					"JSONTokenApi",
					"--token-source",
					&format!("http://127.0.0.1:{api}/%s"),
					&format!("0.0.0.0:{port}"),
				]),
			)?;
		}
		Ok(())
	}
	async fn stop(&mut self) {
		for (_, child) in self.groups.iter().rev() {
			child.signal(libc::SIGTERM)
		}
		let deadline = Instant::now() + Duration::from_secs(5);
		for (_, child) in self.groups.iter_mut().rev() {
			if tokio::time::timeout_at(deadline, child.0.wait())
				.await
				.is_err()
			{
				child.signal(libc::SIGKILL);
				let _ = child.0.wait().await;
			}
		}
	}
	async fn supervise(&mut self, run: &str, dir: &Path, slot: u16) -> Result<()> {
		let path = dir.join("request.json");
		self.wait(120, async || path.exists()).await?;
		let req: Value = serde_json::from_slice(&fs::read(&path)?)?;
		fs::remove_file(path)?;
		let (token, port) = validate(&req)?;
		let display = format!(":{}", 100 + slot);
		let cdp = 9300 + slot;
		let vnc = 5900 + slot;
		let report = |state: &str| {
			let status = json!({
				"state": state, "error": null, "slot": slot, "display": display,
				"cdp_port": cdp, "vnc_port": vnc, "handover_port": port
			});
			atomic(&dir.join("status.json"), &status.to_string())
		};
		report("starting")?;
		let proxy = proxy::start().await?;
		let home = dir.join("home");
		directory(&home)?;
		directory(&dir.join("out"))?;
		fs::DirBuilder::new()
			.recursive(true)
			.mode(0o1777)
			.create("/tmp/.X11-unix")?;
		let desktop = |bin: PathBuf| {
			let mut cmd = command(bin);
			cmd.env("DISPLAY", &display).env("HOME", &home);
			cmd
		};
		self.spawn(
			"xvfb",
			desktop("Xvfb".into()).args([
				&display,
				"-screen",
				"0",
				"1280x800x24",
				"-nolisten",
				"tcp",
			]),
		)?;
		self.wait(15, async || {
			Path::new(&format!("/tmp/.X11-unix/X{}", 100 + slot)).exists()
		})
		.await?;
		self.spawn(
			"chromium",
			desktop(chromium()?).args([
				"--no-sandbox",
				"--no-first-run",
				"--no-default-browser-check",
				"--disable-gpu",
				"--disable-breakpad",
				"--disable-component-update",
				"--disable-sync",
				"--password-store=basic",
				"--noerrdialogs",
				"--disable-background-networking",
				"--disable-domain-reliability",
				"--disable-default-apps",
				"--renderer-process-limit=2",
				"--disable-features=IsolateOrigins,site-per-process,Translate,MediaRouter,OptimizationHints",
				"--remote-debugging-address=127.0.0.1",
				&format!("--remote-debugging-port={cdp}"),
				&format!("--user-data-dir={}/profile", dir.display()),
				&format!("--proxy-server=http://127.0.0.1:{proxy}"),
				"--window-size=1280,800",
				"--window-position=0,0",
				"about:blank",
			]),
		)?;
		self.wait(45, async || tabs::get(cdp, "version", 2).await.is_ok())
			.await?;
		if !req["storage_state"].is_null() {
			state("import", cdp, Some(&req["storage_state"])).await?;
		}
		tokens::revoke_port(vnc)?;
		self.spawn(
			"x11vnc",
			desktop("x11vnc".into()).args([
				"-display",
				&display,
				"-rfbport",
				&vnc.to_string(),
				"-localhost",
				"-nopw",
				"-forever",
				"-shared",
				"-noxdamage",
				"-noipv6",
				"-quiet",
			]),
		)?;
		self.wait(15, async || open(vnc).await).await?;
		let api = tokens::serve().await?;
		self.web(port, api).await?;
		self.wait(15, async || open(port).await).await?;
		let sock = socket(run);
		let _ = fs::remove_file(&sock);
		let config = json!({
			"install": "", "plugin_data": ".", "env": {"HOME": home},
			"command": ["node", "/opt/playwright-mcp/node_modules/@playwright/mcp/cli.js",
			"--cdp-endpoint", format!("http://127.0.0.1:{cdp}"), "--output-dir", dir.join("out")]
		});
		self.spawn("mcp", bridge()?.args(["serve", &sock, &config.to_string()]))?;
		self.wait(30, async || Path::new(&sock).exists()).await?;
		let init = json!({
			"jsonrpc":"2.0", "id":1, "method":"initialize",
			"params":{"protocolVersion":"2025-06-18", "capabilities":{},
			"clientInfo":{"name":"aidash-agent-browser","version":"1"}}
		});
		if mcp(run, init, 60).await?.get("result").is_none() {
			return Err("MCP initialization failed".into());
		}
		mcp(
			run,
			json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
			10,
		)
		.await?;
		tokens::write(run, token, vnc)?;
		report("ready")?;
		let mut renewed = Instant::now();
		loop {
			sleep(Duration::from_secs(2)).await;
			self.web(port, api).await?;
			self.check()?;
			if renewed.elapsed() >= Duration::from_secs(20) {
				tokens::renew(run)?;
				renewed = Instant::now();
			}
		}
	}
}

pub async fn run(run: &str, dir: &Path) -> Result<()> {
	let mut term = signal(SignalKind::terminate())?;
	let mut interrupt = signal(SignalKind::interrupt())?;
	directory(dir)?;
	let (slot, _lock) = allocate(Path::new(ROOT))?;
	let mut children = Children::default();
	let result = tokio::select! {
		result = children.supervise(run, dir, slot) => result,
		_ = term.recv() => Ok(()),
		_ = interrupt.recv() => Ok(())
	};
	tokens::remove(run);
	children.stop().await;
	let _ = fs::remove_file(socket(run));
	let _ = fs::remove_dir_all(dir);
	if result.is_err() {
		directory(dir)?;
		atomic(
			&dir.join("status.json"),
			&json!({"state":"failed","error":"browser start failed or child exited"}).to_string(),
		)?;
	}
	result
}

#[test]
fn slots_reclaim_on_close() {
	let tmp = tempfile::tempdir().unwrap();
	let (slot, lock) = allocate(tmp.path()).unwrap();
	assert_eq!(slot, 0);
	assert_eq!(allocate(tmp.path()).unwrap().0, 1);
	drop(lock);
	assert_eq!(allocate(tmp.path()).unwrap().0, 0);
}
