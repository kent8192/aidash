//! Keep vendor output private. Only the public challenge and terminal status
//! cross the Pod boundary.
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
	collections::HashMap,
	env,
	ffi::OsString,
	fs::{self, OpenOptions},
	io::{self, Read},
	os::unix::fs::{DirBuilderExt, OpenOptionsExt},
	path::Path,
	process::Stdio,
	time::Duration,
};
use tokio::{
	io::AsyncWriteExt,
	process::Command,
	time::{sleep, timeout},
};

use super::client::{ControlClient, Patience};

#[derive(Deserialize)]
pub(crate) struct Challenge {
	#[serde(flatten)]
	pub(crate) public: Public,
	state: String,
}

#[derive(Deserialize, serde::Serialize)]
pub(crate) struct Public {
	pub(crate) flow: String,
	pub(crate) harness: String,
	pub(crate) authorization_url: String,
	pub(crate) callback_host: String,
	pub(crate) callback_port: u16,
	pub(crate) callback_path: String,
}

fn loopback(host: &str) -> bool {
	matches!(host, "localhost" | "127.0.0.1")
}

pub(crate) fn load(dir: &Path) -> Option<Challenge> {
	let file = OpenOptions::new()
		.read(true)
		.custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
		.open(dir.join("challenge.json"))
		.ok()?;
	if !file.metadata().ok()?.is_file() {
		return None;
	}
	let c: Challenge = serde_json::from_reader(file.take(super::MAX_INPUT_BYTES)).ok()?;
	let p = &c.public;
	(p.flow == "loopback_redirect"
		&& matches!(p.harness.as_str(), "codex" | "antigravity" | "claude_code")
		&& loopback(&p.callback_host)
		&& p.callback_port >= 1024
		&& p.callback_path.starts_with('/')
		&& !c.state.is_empty())
	.then_some(c)
}

fn control(s: &str) -> bool {
	s.bytes().any(|b| b.is_ascii_control())
}

fn target(url: &str, port: u16, host: Option<&str>) -> Option<String> {
	if url.len() > 8192 || control(url) || url.contains('#') || url.contains('\\') {
		return None;
	}
	let uri = url.parse::<http::Uri>().ok()?;
	if url.starts_with('/') {
		if host.is_some() || url.starts_with("//") {
			return None;
		}
	} else {
		let authority = uri.authority()?;
		if uri.scheme_str() != Some("http")
			|| authority.as_str().contains('@')
			|| !loopback(authority.host())
			|| host.is_some_and(|h| h != authority.host())
			|| authority.port_u16() != Some(port)
		{
			return None;
		}
	}
	let path = uri.path_and_query()?.as_str();
	(path.starts_with('/') && !path.starts_with("//")).then(|| path.to_owned())
}

pub(crate) fn validate(c: &Challenge, url: &str) -> Option<String> {
	let p = &c.public;
	let request = target(url, p.callback_port, Some(&p.callback_host))?;
	let (path, query) = request.split_once('?')?;
	if path != p.callback_path || query.split('&').any(|pair| !pair.contains('=')) {
		return None;
	}
	let mut params = HashMap::new();
	for (key, value) in form_urlencoded::parse(query.as_bytes()) {
		if control(&key)
			|| control(&value)
			|| matches!(
				key.to_ascii_lowercase().as_str(),
				"access_token" | "refresh_token" | "id_token" | "token"
			) || params.insert(key, value).is_some()
		{
			return None;
		}
	}
	if params.get("state")? != &c.state {
		return None;
	}
	match (params.get("code"), params.get("error")) {
		(Some(code), None) if (1..=4096).contains(&code.chars().count()) => {}
		(None, Some(error)) if (1..=256).contains(&error.chars().count()) => {}
		_ => return None,
	}
	Some(request)
}

pub(crate) async fn deliver(p: &Public, mut request: String) -> Result<(), reqwest::Error> {
	let client = reqwest::Client::builder()
		.no_proxy()
		.redirect(reqwest::redirect::Policy::none())
		.build()?;
	let port = p.callback_port;
	for _ in 0..=3 {
		let response = client
			.get(format!("http://127.0.0.1:{port}{request}"))
			.header("Host", format!("{}:{port}", p.callback_host))
			.header("Connection", "close")
			.send()
			.await?;
		if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
			break;
		}
		let Some(next) = response
			.headers()
			.get("location")
			.and_then(|v| v.to_str().ok())
			.and_then(|url| target(url, port, None))
		else {
			break;
		};
		request = next;
	}
	Ok(())
}

/// Publish the vendor's challenge to Aidash and hand the person's callback to the
/// harness that waits for it.
pub(crate) async fn relay(control: &ControlClient, dir: &Path) {
	const PAUSE: Duration = Duration::from_millis(250);

	#[derive(Deserialize)]
	struct Callback {
		callback_url: Option<String>,
	}

	let send = async |path: &str, json: Value| {
		let patience = Patience::once(Duration::from_secs(30));
		control.post(path, json.to_string(), patience).await.is_ok()
	};
	let challenge = loop {
		if let Some(challenge) = load(dir)
			&& send("auth/challenge", json!(challenge.public)).await
		{
			break challenge;
		}
		sleep(PAUSE).await;
	};
	loop {
		let patience = Patience::once(Duration::from_secs(20));
		if let Ok(Some(callback)) = control.get::<Callback>("auth/callback", patience).await
			&& let Some(url) = callback.callback_url
			&& let Some(request) = validate(&challenge, &url)
			&& let Ok(Ok(())) =
				timeout(Duration::from_secs(12), deliver(&challenge.public, request)).await
		{
			break;
		}
		sleep(PAUSE).await;
	}
	while !send("auth/callback/ack", json!({"delivered": true})).await {
		sleep(PAUSE).await;
	}
}

fn input() -> Option<Value> {
	let mut bytes = Vec::new();
	io::stdin()
		.lock()
		.take(super::MAX_INPUT_BYTES + 1)
		.read_to_end(&mut bytes)
		.ok()?;
	if bytes.len() as u64 > super::MAX_INPUT_BYTES {
		return None;
	}
	serde_json::from_slice(&bytes).ok()
}

async fn launch(dir: &Path, job: &Value) -> Option<&'static str> {
	let mut child = Command::new(env::current_exe().ok()?)
		.args([
			"/opt/aidash/adapters/node_modules/.bin",
			"/profile",
			"/work",
		])
		.env_clear()
		.env("AIDASH_ACP_AUTH_CHALLENGE_FILE", dir.join("challenge.json"))
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::null())
		.kill_on_drop(true)
		.spawn()
		.ok()?;
	child
		.stdin
		.take()?
		.write_all(job.to_string().as_bytes())
		.await
		.ok()?;
	let output = child.wait_with_output().await.ok()?;
	if !output.status.success() {
		return None;
	}
	let reply: Value = serde_json::from_slice(&output.stdout).ok()?;
	match reply["status"].as_str()? {
		"authenticated" => Some("authenticated"),
		_ => Some("sign_in_failed"),
	}
}

async fn authenticate(dir: &Path) -> Option<&'static str> {
	let payload = input()?;
	let job = &payload["job"];
	if job["request"] != json!({"operation":"authenticate"}) {
		return None;
	}
	let seconds = job["timeout_seconds"].as_u64()?;
	if seconds > 3600 {
		return None;
	}
	rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
	let _ = fs::remove_dir_all(dir);
	fs::DirBuilder::new().mode(0o700).create(dir).ok()?;
	let result = if seconds == 0 {
		Some("timed_out")
	} else {
		timeout(Duration::from_secs(seconds), launch(dir, job))
			.await
			.unwrap_or(Some("timed_out"))
	};
	fs::remove_dir_all(dir).ok()?;
	result
}

pub async fn run(args: &[OsString]) -> Result<(), i32> {
	let dir = env::temp_dir().join("acp-sign-in");
	let marker = dir.join("delivered");
	if args.is_empty() {
		let result = authenticate(&dir)
			.await
			.unwrap_or("authentication_unavailable");
		let success = result == "authenticated";
		println!(
			"{}",
			json!({
				"status": if success { "authenticated" } else { "failed" },
				"reason": (!success).then_some(result),
				"records": [],
				"prompt_queued": false,
				"history_truncated": false,
			})
		);
	} else if args == ["--read-challenge"] {
		if marker.exists() {
			return Err(2);
		}
		let challenge = load(&dir).ok_or(1)?;
		println!("{}", json!(challenge.public));
	} else if args == ["--deliver-callback"] {
		let challenge = load(&dir).ok_or(1)?;
		let payload = input().ok_or(3)?;
		let request = validate(&challenge, payload["callback_url"].as_str().ok_or(3)?).ok_or(3)?;
		OpenOptions::new()
			.write(true)
			.create_new(true)
			.mode(0o600)
			.open(marker)
			.map_err(|e| {
				if e.kind() == io::ErrorKind::AlreadyExists {
					2
				} else {
					1
				}
			})?;
		timeout(Duration::from_secs(12), deliver(&challenge.public, request))
			.await
			.map_err(|_| 4)?
			.map_err(|_| 4)?;
		println!("{}", json!({"delivered":true}));
	} else {
		return Err(1);
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn reject_ambiguous_callbacks_and_credentials() {
		let challenge: Challenge = serde_json::from_value(json!({
			"state": "s", "flow": "loopback_redirect", "harness": "codex",
			"authorization_url": "https://auth.openai.com/",
			"callback_host": "localhost", "callback_port": 1455, "callback_path": "/cb",
		}))
		.unwrap();
		let base = "http://localhost:1455/cb?state=s&";
		assert!(validate(&challenge, &format!("{base}error=access_denied")).is_some());
		for suffix in [
			"code=",
			"code=x&error=y",
			"code=x&%73tate=s",
			"code=x&ToKeN=a",
			"code=x&id_token=",
			"code=x&refresh_token=y",
			"code=x&access_token=y",
			"code=%0d",
			"code=x#frag",
			"code=x&bad",
		] {
			assert!(
				validate(&challenge, &format!("{base}{suffix}")).is_none(),
				"{suffix}"
			);
		}
		assert!(validate(&challenge, &format!("{base}code={}", "a".repeat(4097))).is_none());
	}

	#[test]
	fn redirects_stay_on_the_listener() {
		assert_eq!(
			target("/success?ok=1", 1455, None).as_deref(),
			Some("/success?ok=1")
		);
		for location in [
			"//other/",
			"http://localhost:1456/",
			"http://user@localhost:1455/",
			"https://localhost:1455/",
			"http://other:1455/",
			"/a\r\n",
		] {
			assert!(target(location, 1455, None).is_none());
		}
	}
}
