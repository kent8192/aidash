use super::*;
use rstest::rstest;
use std::path::Path;

fn limits() -> Limits {
	Limits {
		cpu_seconds: 5,
		memory_bytes: None,
		deadline: Duration::from_secs(10),
		max_output: 1024,
	}
}

#[cfg(not(target_os = "linux"))]
#[rstest]
#[tokio::test]
async fn a_requested_memory_limit_fails_closed() {
	let mut limits = limits();
	limits.memory_bytes = Some(512 * 1024 * 1024);
	let error = shell("printf unsafe", b"", limits).await.unwrap_err();
	assert!(
		matches!(error, Failure::Io(ref error) if error.kind() == std::io::ErrorKind::Unsupported),
		"{error:?}"
	);
}

async fn shell(script: &str, input: &[u8], limits: Limits) -> Result<Vec<u8>, Failure> {
	run(Path::new("/bin/sh"), &["-c", script], input, limits).await
}

#[rstest]
#[tokio::test]
async fn a_child_inherits_no_environment() {
	// HOME is set for the test process; the child must not see it, or any
	// Deployment secret the parent holds.
	assert!(std::env::var_os("HOME").is_some());
	let output = shell("printf %s \"$HOME\"", b"", limits()).await.unwrap();
	assert!(output.is_empty(), "{}", String::from_utf8_lossy(&output));
}
