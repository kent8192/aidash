use std::{fs, process::Command};
#[test]
fn validates_registration_before_changing_the_host() {
	let temp = tempfile::tempdir().unwrap();
	let dir = temp.path().join("etc/containerd");
	fs::create_dir_all(&dir).unwrap();
	let config = dir.join("config.toml");
	for (arch, machine) in [("amd64", "x86_64"), ("arm64", "aarch64")] {
		let mut cmd = Command::new(env!("CARGO_BIN_EXE_aidash-node-guard"));
		cmd.env("AIDASH_HOST_ROOT", temp.path())
			.env("AIDASH_RUNSC_ROOT", "/run/containerd/runsc")
			.args(["gvisor-installer", "validate", arch]);
		fs::write(&config, "version = 2\n").unwrap();
		let result = cmd.output().unwrap();
		assert!(result.status.success(), "{:?}", result.stderr);
		let v: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
		let pin: serde_json::Value =
			serde_json::from_str(include_str!("../../../gvisor.json")).unwrap();
		assert_eq!(v["archive_sha"], pin["sha256"][machine]);
		assert_eq!(v["arch"], machine);
		assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
		for invalid in [
			"version = 3",
			"version = 2\n[plugins.\"io.containerd.grpc.v1.cri\".containerd.runtimes.runsc]\nruntime_type='other'",
		] {
			fs::write(&config, invalid).unwrap();
			assert!(!cmd.output().unwrap().status.success());
			assert_eq!(fs::read_to_string(&config).unwrap(), invalid);
		}
	}
}
