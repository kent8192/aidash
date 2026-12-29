use crate::nats::CertifiedNats;
use std::process::Stdio;
use tokio::{
	io::{AsyncBufReadExt, BufReader},
	process::Command,
	time::{Duration, sleep, timeout},
};

#[tokio::test]
async fn killed_owner_releases_its_broker_and_spares_other_owners() {
	const CHILD: &str = "AIDASH_BROKER_OWNER_CHILD";
	let broker = CertifiedNats::start(CertifiedNats::default_config(), false).await;
	if std::env::var(CHILD).as_deref() == Ok("1") {
		println!("\nbroker={}", broker.container_id());
		std::future::pending::<()>().await;
	}

	let scratch = tempfile::tempdir().unwrap();
	let mut command = Command::new(std::env::current_exe().unwrap());
	// Fail the first removal in the child scope only. The parent uses the
	// real Docker CLI to verify that the watcher recovered.
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		let wrapper = scratch.path().join("docker");
		std::fs::write(
			&wrapper,
			r#"#!/bin/sh
if [ "$1" = rm ] && mkdir "$TMPDIR/failed-once" 2>/dev/null; then
    exit 1
fi
PATH="$ORIGINAL_PATH" exec docker "$@"
"#,
		)
		.unwrap();
		std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
		let path = std::env::var_os("PATH").unwrap();
		let paths = std::iter::once(scratch.path().to_owned()).chain(std::env::split_paths(&path));
		command
			.env("PATH", std::env::join_paths(paths).unwrap())
			.env("ORIGINAL_PATH", path);
	}
	let mut child = command
		.args([
			"--exact",
			std::thread::current().name().unwrap(),
			"--nocapture",
		])
		.env(CHILD, "1")
		.env("TMPDIR", scratch.path())
		.kill_on_drop(true)
		.stdout(Stdio::piped())
		.spawn()
		.unwrap();
	let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
	let id = timeout(Duration::from_secs(120), async {
		while let Some(line) = lines.next_line().await.unwrap() {
			if let Some(id) = line.strip_prefix("broker=") {
				return id.to_owned();
			}
		}
		panic!("child stopped before starting its broker");
	})
	.await
	.unwrap();
	assert!(id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()));
	child.kill().await.unwrap();

	let removed = timeout(Duration::from_secs(60), async {
		loop {
			let result = Command::new("docker")
				.args(["ps", "-aq", "--filter", &format!("id={id}")])
				.kill_on_drop(true)
				.output()
				.await
				.unwrap();
			if result.status.success() && result.stdout.is_empty() {
				return;
			}
			sleep(Duration::from_millis(200)).await;
		}
	})
	.await;
	if removed.is_err() {
		let _ = Command::new("docker")
			.args(["rm", "-fv", &id])
			.status()
			.await;
		panic!("orphaned test broker {id} survived owner death");
	}
	#[cfg(unix)]
	assert!(scratch.path().join("failed-once").is_dir());
	assert_eq!(
		broker.reported_server_user().await,
		"server.workload.aidash.internal"
	);
}
