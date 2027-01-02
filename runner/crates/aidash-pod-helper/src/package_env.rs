//! Lowest-priority package manager configuration files and guest environment variables
//! routing package downloads through `http://<origin>.packages.aidash.internal/` without
//! overriding project-local registries or writing `.aidash.internal` into lockfiles
//! (ADR 0295 Slice S5).
use super::{atomic, directory};
use anyhow::Result;
use std::io;
use std::path::Path;

pub(crate) const APT_SANDBOX_CONFIG: &[u8] =
	b"APT::Sandbox::User \"root\";\nAcquire::CompressionTypes::Order:: \"gz\";\n";

pub(crate) const NPMRC_CONFIG: &[u8] =
	b"registry=http://registry.npmjs.org.packages.aidash.internal/\nfetch-timeout=600000\n";

pub(crate) const PIP_CONF: &[u8] = b"[global]\nindex-url = http://pypi.org.packages.aidash.internal/simple/\ntrusted-host = pypi.org.packages.aidash.internal\n    files.pythonhosted.org.packages.aidash.internal\ntimeout = 600\n";

fn is_dir(path: &Path) -> bool {
	path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
}

fn present(path: &Path) -> Result<bool> {
	match path.symlink_metadata() {
		Err(err)
			if matches!(
				err.kind(),
				io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
			) =>
		{
			Ok(false)
		}
		Ok(_) => Ok(true),
		Err(err) => Err(err.into()),
	}
}

/// Write `99-aidash-sandbox` (when apt is present) and, when an Egress proxy is configured,
/// write global `/usr/local/etc/npmrc` and `/etc/pip.conf` only where absent and their parent
/// directory exists (custom images may omit npm, pip, or apt).
pub(crate) fn configure_root(root: &Path, proxy_enabled: bool) -> Result<()> {
	let apt = root.join("etc/apt/apt.conf.d");
	if apt.try_exists()? {
		directory(&apt)?;
		atomic(&apt.join("99-aidash-sandbox"), 0o644, APT_SANDBOX_CONFIG)?;
	}
	if !proxy_enabled {
		return Ok(());
	}
	let npm_dir = root.join("usr/local/etc");
	if is_dir(&npm_dir) {
		let npmrc = npm_dir.join("npmrc");
		if !present(&npmrc)? {
			directory(&npm_dir)?;
			atomic(&npmrc, 0o644, NPMRC_CONFIG)?;
		}
	}
	let etc_dir = root.join("etc");
	if is_dir(&etc_dir) {
		let pip_conf = etc_dir.join("pip.conf");
		if !present(&pip_conf)? {
			directory(&etc_dir)?;
			atomic(&pip_conf, 0o644, PIP_CONF)?;
		}
	}
	Ok(())
}

/// Environment variables injected into guest processes whenever an Egress proxy is configured.
pub(crate) fn proxy_package_vars(inspect_downloads: bool) -> Vec<(&'static str, &'static str)> {
	let mut vars = vec![
		("UV_PREVIEW_FEATURES", "proxy-index"),
		(
			"UV_PROXY_INDEX",
			"aidash=http://pypi.org.packages.aidash.internal/simple/",
		),
		("UV_PROXY_INDEX_AIDASH_PROXY_FOR", "https://pypi.org/simple"),
		(
			"UV_PROXY_INDEX_AIDASH_ARTIFACT_BASE_URL",
			"http://files.pythonhosted.org.packages.aidash.internal/",
		),
		("UV_HTTP_TIMEOUT", "600"),
	];
	if inspect_downloads {
		vars.extend([
			("GIT_CONFIG_COUNT", "1"),
			(
				"GIT_CONFIG_KEY_0",
				"url.http://github.com.packages.aidash.internal/.insteadOf",
			),
			("GIT_CONFIG_VALUE_0", "https://github.com/"),
		]);
	}
	vars
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::fs;

	#[test]
	fn configure_root_writes_apt_gz_order_and_global_npmrc_pip_only_when_proxy_enabled_and_absent()
	{
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path().canonicalize().unwrap();
		let root = root.as_path();
		fs::create_dir_all(root.join("etc/apt/apt.conf.d")).unwrap();
		fs::create_dir_all(root.join("usr/local/etc")).unwrap();

		// Without proxy: only apt config is written.
		configure_root(root, false).unwrap();
		let apt_cfg =
			fs::read_to_string(root.join("etc/apt/apt.conf.d/99-aidash-sandbox")).unwrap();
		assert!(apt_cfg.contains("APT::Sandbox::User \"root\";"));
		assert!(apt_cfg.contains("Acquire::CompressionTypes::Order:: \"gz\";"));
		assert!(!root.join("usr/local/etc/npmrc").exists());
		assert!(!root.join("etc/pip.conf").exists());

		// Pre-existing pip.conf must not be overwritten; absent npmrc is created.
		fs::write(
			root.join("etc/pip.conf"),
			"[global]\nindex-url = https://custom.example/simple/\n",
		)
		.unwrap();
		configure_root(root, true).unwrap();
		let npmrc = fs::read_to_string(root.join("usr/local/etc/npmrc")).unwrap();
		assert!(npmrc.contains("registry=http://registry.npmjs.org.packages.aidash.internal/"));
		assert!(npmrc.contains("fetch-timeout=600000"));
		let pip_conf = fs::read_to_string(root.join("etc/pip.conf")).unwrap();
		assert!(pip_conf.contains("https://custom.example/simple/"));

		// Removing custom pip.conf lets configure_root install the default proxy pip.conf.
		fs::remove_file(root.join("etc/pip.conf")).unwrap();
		configure_root(root, true).unwrap();
		let pip_conf = fs::read_to_string(root.join("etc/pip.conf")).unwrap();
		assert!(pip_conf.contains("index-url = http://pypi.org.packages.aidash.internal/simple/"));
		assert!(pip_conf.contains("pypi.org.packages.aidash.internal"));
		assert!(pip_conf.contains("files.pythonhosted.org.packages.aidash.internal"));
		assert!(pip_conf.contains("timeout = 600"));
	}

	#[test]
	fn configure_root_skips_missing_tool_directories_on_minimal_images() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path().canonicalize().unwrap();
		configure_root(&root, true).unwrap();
		assert!(!root.join("etc").exists());
		assert!(!root.join("usr").exists());
	}

	#[test]
	fn proxy_package_vars_adds_git_rewrite_only_under_inspection() {
		let default_vars = proxy_package_vars(false);
		assert!(default_vars.contains(&("UV_PREVIEW_FEATURES", "proxy-index")));
		assert!(default_vars.contains(&("UV_HTTP_TIMEOUT", "600")));
		assert!(
			!default_vars
				.iter()
				.any(|(k, _)| k.starts_with("GIT_CONFIG_"))
		);

		let inspect_vars = proxy_package_vars(true);
		assert!(inspect_vars.contains(&("GIT_CONFIG_COUNT", "1")));
		assert!(inspect_vars.contains(&(
			"GIT_CONFIG_KEY_0",
			"url.http://github.com.packages.aidash.internal/.insteadOf"
		)));
		assert!(inspect_vars.contains(&("GIT_CONFIG_VALUE_0", "https://github.com/")));
	}
}
