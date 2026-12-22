//! The image build downloads the pin. Node repair never needs the release bucket.
use super::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const SHIM: &str = "containerd-shim-runsc-v1";
const REQUIRED: [&str; 3] = ["runsc", SHIM, "gvisor-bin/gvisor_sentry"];
const BIN: &str = "usr/local/bin";
const RECEIPT: &str = "usr/local/share/aidash/gvisor.json";
type Files = BTreeMap<String, Vec<u8>>;

struct Release {
	version: String,
	arch: &'static str,
	checksum: String,
	archive: PathBuf,
}
impl Release {
	fn pin(target: &str) -> Result<Self> {
		let arch = match target {
			"amd64" => "x86_64",
			"arm64" => "aarch64",
			_ => bail!("unsupported gVisor architecture"),
		};
		let pin: V = serde_json::from_str(include_str!("../../../gvisor.json"))?;
		let version = field(&pin, "version")?.to_owned();
		let checksum = digest(field(&pin["sha256"], arch)?)?.to_owned();
		let archive = Path::new("/opt/aidash/gvisor")
			.join(&version)
			.join(arch)
			.join("gvisor.tar.bz2");
		Ok(Self {
			version,
			arch,
			checksum,
			archive,
		})
	}
	fn bundle(&self) -> Result<()> {
		let dir = self.archive.parent().unwrap();
		fs::create_dir_all(dir)?;
		let tmp = tempfile::NamedTempFile::new_in(dir)?;
		let url = format!(
			"https://storage.googleapis.com/gvisor/releases/release/{}/{}/gvisor.tar.bz2",
			self.version, self.arch
		);
		run(
			Command::new("/usr/bin/curl")
				.args(["-q", "-fsS", "--max-time", "120", "-o"])
				.arg(tmp.path())
				.arg(url),
			125,
		)?;
		self.files(tmp.path())?;
		tmp.as_file()
			.set_permissions(fs::Permissions::from_mode(0o644))?;
		tmp.as_file().sync_all()?;
		tmp.persist(&self.archive)?;
		File::open(dir)?.sync_all()?;
		Ok(())
	}
	fn files(&self, path: &Path) -> Result<Files> {
		let data = fs::read(path)?;
		ensure!(
			sha(&data) == self.checksum,
			"runtime archive checksum mismatch"
		);
		let mut files = Files::new();
		let mut archive = tar::Archive::new(bzip2::read::BzDecoder::new(&data[..]));
		for entry in archive.entries()? {
			let mut entry = entry?;
			let path = entry.path()?;
			let name = path
				.to_str()
				.context("runtime archive name")?
				.trim_start_matches("./")
				.trim_end_matches('/');
			let name = relative(name)?.to_owned();
			if entry.header().entry_type().is_dir() {
				continue;
			}
			ensure!(
				entry.header().entry_type().is_file() && !files.contains_key(&name),
				"expected unique regular runtime files"
			);
			entry.read_to_end(files.entry(name).or_default())?;
		}
		ensure!(
			REQUIRED.iter().all(|n| files.contains_key(*n)),
			"incomplete runtime archive"
		);
		Ok(files)
	}
	fn installed(&self, root: &Path, shim_mode: u32) -> Result<bool> {
		let receipt = load(&destination(root, RECEIPT)?)?;
		let files = receipt["files"]
			.as_object()
			.context("invalid installed files")?;
		if receipt["version"] != self.version
			|| receipt["archive_sha"] != self.checksum
			|| !REQUIRED.iter().all(|n| files.contains_key(*n))
		{
			return Ok(false);
		}
		for (name, hash) in files {
			let path = destination(root, &format!("{BIN}/{name}"))?;
			if !mode(&path, if name == SHIM { shim_mode } else { 0o755 })
				|| hash != &sha(&fs::read(path)?)
			{
				return Ok(false);
			}
		}
		Ok(true)
	}
}

fn sha(data: &[u8]) -> String {
	hex::encode(Sha256::digest(data))
}
fn mode(path: &Path, expected: u32) -> bool {
	path.symlink_metadata()
		.is_ok_and(|m| m.is_file() && m.mode() & 0o7777 == expected)
}

fn destination(root: &Path, name: &str) -> Result<PathBuf> {
	let path = root.join(relative(name)?);
	for p in path.ancestors() {
		match p.symlink_metadata() {
			Ok(m) => ensure!(!m.is_symlink(), "runtime destination contains symlink"),
			Err(e) if e.kind() == io::ErrorKind::NotFound => {}
			Err(e) => return Err(e.into()),
		}
		if p == root {
			break;
		}
	}
	Ok(path)
}
fn write(path: &Path, data: &[u8], permissions: u32) -> Result<()> {
	if mode(path, permissions) && fs::read(path)? == data {
		return Ok(());
	}
	fs::create_dir_all(path.parent().unwrap())?;
	atomic(path, data, permissions)
}

fn configuration(root: &Path, runsc_root: &str) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
	ensure!(
		runsc_root.starts_with('/') && !runsc_root.split('/').any(|p| p == ".."),
		"absolute runsc root required"
	);
	let config_path = destination(root, "etc/containerd/config.toml")?;
	let mut text = fs::read_to_string(&config_path)?;
	let config: toml::Table = toml::from_str(&text)?;
	ensure!(
		config.get("version").and_then(toml::Value::as_integer) == Some(2),
		"containerd configuration version 2 required"
	);
	let empty = toml::Table::new();
	let mut runtimes = &config;
	for part in [
		"plugins",
		"io.containerd.grpc.v1.cri",
		"containerd",
		"runtimes",
	] {
		let Some(table) = runtimes.get(part) else {
			runtimes = &empty;
			break;
		};
		runtimes = table
			.as_table()
			.context("invalid containerd configuration")?;
	}
	let mut changes = BTreeMap::new();
	for name in ["runsc", "runsc-docker"] {
		let path = format!("etc/containerd/{name}.toml");
		let prefix = format!("plugins.\"io.containerd.grpc.v1.cri\".containerd.runtimes.{name}");
		let registration = "runtime_type = \"io.containerd.runsc.v1\"\n";
		let options =
			format!("TypeUrl = \"io.containerd.runsc.v1.options\"\nConfigPath = \"/{path}\"\n");
		if let Some(existing) = runtimes.get(name) {
			let expected: toml::Table =
				toml::from_str(&format!("{registration}[options]\n{options}"))?;
			ensure!(
				existing.as_table() == Some(&expected),
				"existing runsc registration differs"
			);
		} else {
			text.push_str(&format!(
				"\n[{prefix}]\n{registration}[{prefix}.options]\n{options}"
			));
			changes.insert(config_path.clone(), text.as_bytes().to_vec());
		}
		let mut content = format!(
			"root = {}\n[runsc_config]\nplatform = \"systrap\"\n",
			toml::Value::String(runsc_root.into())
		);
		if name == "runsc-docker" {
			content.push_str("net-raw = \"true\"\n")
		}
		let dest = destination(root, &path)?;
		if !mode(&dest, 0o644) || fs::read(&dest)? != content.as_bytes() {
			changes.insert(dest, content.into_bytes());
		}
	}
	toml::from_str::<toml::Table>(&text)?;
	Ok(changes)
}

fn live(root: &Path, proc_root: &Path) -> Result<bool> {
	let mut targets = Vec::new();
	for name in REQUIRED {
		let path = destination(root, &format!("{BIN}/{name}"))?;
		if path.try_exists()? {
			let m = fs::metadata(path)?;
			targets.push((m.dev(), m.ino()));
		}
	}
	for entry in fs::read_dir(proc_root)? {
		let entry = entry?;
		if entry.file_name().to_string_lossy().parse::<u32>().is_err() {
			continue;
		}
		match fs::metadata(entry.path().join("exe")) {
			Ok(m) if targets.contains(&(m.dev(), m.ino())) => return Ok(true),
			Ok(_) => {}
			Err(e) if e.kind() == io::ErrorKind::NotFound => {}
			Err(e) => return Err(e.into()),
		}
	}
	Ok(false)
}

fn drain(root: &Path) -> Result<()> {
	let timeout = Duration::from_secs(setting("AIDASH_GVISOR_DRAIN_SECONDS", "3600").parse()?);
	let started = Instant::now();
	let mut empty = false;
	loop {
		if live(root, Path::new("/proc"))? {
			empty = false;
			ensure!(
				started.elapsed() < timeout,
				"live gVisor sandboxes still use installed runtime"
			);
		} else if empty {
			return Ok(());
		} else {
			empty = true
		}
		thread::sleep(Duration::from_secs(5));
	}
}

fn install(
	root: &Path,
	release: &Release,
	runsc_root: &str,
	wait: impl FnOnce(&Path) -> Result<()>,
	restart: impl FnOnce() -> Result<()>,
) -> Result<()> {
	let changes = configuration(root, runsc_root)?;
	let receipt = destination(root, RECEIPT)?;
	let pending = destination(root, "usr/local/share/aidash/containerd-restart.pending")?;
	let replacement = if release.installed(root, 0o755).unwrap_or(false) {
		None
	} else {
		let files = release.files(&release.archive)?;
		for name in files.keys() {
			destination(root, &format!("{BIN}/{name}"))?;
		}
		Some(files)
	};
	if replacement.is_none() && changes.is_empty() && !pending.try_exists()? {
		return Ok(());
	}

	// Never replace executable identities while the old shim can start a sandbox.
	let shim = destination(root, &format!("{BIN}/{SHIM}"))?;
	if shim.try_exists()? {
		fs::set_permissions(&shim, fs::Permissions::from_mode(0o644))?
	}
	wait(root)?;
	if let Some(files) = replacement {
		let mut hashes = json!({});
		for (name, data) in files {
			let path = destination(root, &format!("{BIN}/{name}"))?;
			write(&path, &data, if name == SHIM { 0o644 } else { 0o755 })?;
			hashes[&name] = json!(sha(&data));
		}
		write(
			&receipt,
			&serde_json::to_vec(
				&json!({"version":release.version,"archive_sha":release.checksum,"files":hashes}),
			)?,
			0o644,
		)?;
	}
	ensure!(
		release.installed(root, 0o644)?,
		"fenced gVisor verification failed"
	);
	// Crash recovery must restart containerd even when all files already match.
	if !changes.is_empty() {
		write(&pending, b"restart", 0o600)?;
		for (path, data) in changes {
			write(&path, &data, 0o644)?
		}
	}
	if pending.try_exists()? {
		restart()?;
		fs::remove_file(pending)?
	}
	fs::set_permissions(&shim, fs::Permissions::from_mode(0o755))?;
	ensure!(
		release.installed(root, 0o755)?,
		"gVisor verification failed"
	);
	Ok(())
}

fn label(labels: V) -> Result<()> {
	let account = Path::new("/var/run/secrets/kubernetes.io/serviceaccount");
	let host: std::net::IpAddr = env::var("KUBERNETES_SERVICE_HOST")?.parse()?;
	let port: u16 = env::var("KUBERNETES_SERVICE_PORT")?.parse()?;
	let node = env::var("CLUSTER_NODE_NAME")?;
	ensure!(node.split('.').all(host::label), "invalid node name");
	let address = std::net::SocketAddr::new(host, port);
	let token = fs::read_to_string(account.join("token"))?;
	let mut headers = tempfile::NamedTempFile::new()?;
	writeln!(headers, "Authorization: Bearer {}", token.trim())?;
	run(
		Command::new("/usr/bin/curl")
			.args(["-q", "-fsS", "--max-time", "30", "--cacert"])
			.arg(account.join("ca.crt"))
			.arg("-H")
			.arg(format!("@{}", headers.path().display()))
			.args([
				"-H",
				"Content-Type: application/merge-patch+json",
				"-X",
				"PATCH",
				"--data",
			])
			.arg(json!({"metadata":{"labels":labels}}).to_string())
			.arg(format!("https://{address}/api/v1/nodes/{node}")),
		35,
	)?;
	Ok(())
}

fn repair(root: &Path, runsc_root: &str) -> Result<()> {
	let admission = setting("AIDASH_GVISOR_LABEL", "aidash.run/gvisor");
	let installed = setting(
		"AIDASH_GVISOR_INSTALLED_LABEL",
		"aidash.run/gvisor-installed",
	);
	let ready = PathBuf::from(setting("AIDASH_GVISOR_READY", "/tmp/gvisor-ready"));
	let lock_path = destination(root, "run/lock/aidash-gvisor-installer.lock")?;
	fs::create_dir_all(lock_path.parent().unwrap())?;
	let _lock = lock(&lock_path, true)?;
	if ready.try_exists()? {
		fs::remove_file(&ready)?
	}
	label(json!({(admission.clone()):null}))?;
	let release = Release::pin(match env::consts::ARCH {
		"aarch64" => "arm64",
		"x86_64" => "amd64",
		_ => bail!("unsupported host architecture"),
	})?;
	ensure!(
		setting("AIDASH_GVISOR_VERSION", &release.version) == release.version
			&& setting("AIDASH_GVISOR_SHA", &release.checksum) == release.checksum,
		"gVisor pin differs from bundled version"
	);
	install(root, &release, runsc_root, drain, || {
		run(
			Command::new("/usr/bin/nsenter").args([
				"-t",
				"1",
				"-m",
				"-u",
				"-i",
				"-n",
				"-p",
				"--",
				"systemctl",
				"restart",
				"containerd",
			]),
			120,
		)?;
		Ok(())
	})?;
	if let Err(e) = label(json!({(admission.clone()):release.version,(installed):"true"}))
		.and_then(|_| atomic(&ready, b"", 0o644))
	{
		let _ = fs::remove_file(&ready);
		label(json!({(admission):null}))?;
		return Err(e);
	}
	Ok(())
}

pub fn execute(args: &[&str]) -> Result<()> {
	let root = PathBuf::from(setting("AIDASH_HOST_ROOT", "/host"));
	let runsc_root = setting("AIDASH_RUNSC_ROOT", "/run/containerd/runsc");
	match args {
		["bundle", arch] => Release::pin(arch)?.bundle(),
		["validate", arch] => {
			let release = Release::pin(arch)?;
			let changes = configuration(&root, &runsc_root)?;
			println!(
				"{}",
				json!({"arch":release.arch,"version":release.version,"archive_sha":release.checksum,"changes":changes.len()})
			);
			Ok(())
		}
		["install"] => {
			repair(&root, &runsc_root)?;
			loop {
				thread::park()
			}
		}
		_ => bail!("expected bundle <arch>, validate <arch> or install"),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn restart_failure_keeps_the_shim_fenced_until_retry() -> Result<()> {
		let tmp = tempfile::tempdir()?;
		let host = tmp.path();
		fs::create_dir_all(host.join("etc/containerd"))?;
		fs::write(host.join("etc/containerd/config.toml"), "version = 2\n")?;
		let mut tar = tar::Builder::new(bzip2::write::BzEncoder::new(
			Vec::new(),
			bzip2::Compression::fast(),
		));
		for name in REQUIRED {
			let mut h = tar::Header::new_gnu();
			h.set_size(name.len() as u64);
			h.set_cksum();
			tar.append_data(&mut h, name, name.as_bytes())?;
		}
		let data = tar.into_inner()?.finish()?;
		let mut release = Release::pin("amd64")?;
		release.archive = host.join("archive");
		fs::write(&release.archive, &data)?;
		assert!(release.files(&release.archive).is_err());
		release.checksum = sha(&data);
		let shim = host.join(BIN).join(SHIM);
		let runtime = "/run/containerd/runsc";
		let failed = install(
			host,
			&release,
			runtime,
			|_| Ok(()),
			|| bail!("restart failed"),
		);
		assert_eq!(failed.unwrap_err().to_string(), "restart failed");
		assert!(mode(&shim, 0o644));
		let mut restarted = false;
		install(
			host,
			&release,
			runtime,
			|_| Ok(()),
			|| {
				assert!(mode(&shim, 0o644));
				restarted = true;
				Ok(())
			},
		)?;
		assert!(restarted && mode(&shim, 0o755));
		for name in ["runsc", "runsc-docker"] {
			let t: toml::Table = toml::from_str(&fs::read_to_string(
				host.join(format!("etc/containerd/{name}.toml")),
			)?)?;
			assert_eq!(t["runsc_config"]["platform"].as_str(), Some("systrap"));
			assert_eq!(
				t["runsc_config"]
					.get("net-raw")
					.and_then(toml::Value::as_str),
				(name == "runsc-docker").then_some("true")
			);
		}
		install(
			host,
			&release,
			runtime,
			|_| panic!("unnecessary drain"),
			|| panic!("unnecessary restart"),
		)?;
		let proc = host.join("proc/123");
		fs::create_dir_all(&proc)?;
		fs::hard_link(&shim, proc.join("exe"))?;
		assert!(live(host, &host.join("proc"))?);
		Ok(())
	}
}
