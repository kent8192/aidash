use std::{fs, os::unix::fs::symlink};

use serde_json::json;

use super::*;

fn pod() -> SandboxMounts {
	SandboxMounts {
		work: "/work".into(),
		temp: "/tmp".into(),
		context: "/context".into(),
		profile: "/profile".into(),
		session: "/session".into(),
	}
}

/// Whether the broker allows the request `call`, which follows `updates`.
fn allows_after(broker: &SandboxPermissionBroker, updates: &[Value], call: &Value) -> bool {
	let (calls, session) = (ToolCalls::default(), SessionId::from("s"));
	for update in updates {
		calls.note(&session, update);
	}
	broker.allows(&calls.query(&session, call))
}

fn allows(call: &Value) -> bool {
	let broker = SandboxPermissionBroker::new(pod(), CancellationToken::new());
	allows_after(&broker, &[], call)
}

/// The requests below are what the pinned adapters send.
#[test]
fn claude_code_requests_are_judged_by_where_they_reach() {
	let file = |name: &str, kind: &str, path: &str| {
		json!({"toolCallId": "toolu_1", "name": name, "kind": kind, "title": format!("{name} {path}"),
			"rawInput": {"file_path": path}, "locations": [{"path": path}]})
	};
	assert!(allows(&file("Write", "edit", "/work/out.txt")));
	assert!(allows(&file("Write", "edit", "/tmp/out.txt")));
	assert!(allows(&file("Read", "read", "/context/goal.json")));
	assert!(!allows(&file("Write", "edit", "/context/goal.json")));
	assert!(!allows(&file("Read", "read", "/profile/.claude.json")));
	assert!(!allows(&file("Read", "read", "/session/state/x")));
	assert!(!allows(&file("Read", "read", "/etc/passwd")));
	assert!(!allows(&file(
		"Read",
		"read",
		"/work/../profile/.claude.json"
	)));
	assert!(!allows(&file("Read", "read", "/worked/out.txt")));

	let bash = |command: &str| {
		json!({"toolCallId": "toolu_2", "name": "Bash", "kind": "execute", "title": command,
			"rawInput": {"command": command, "description": "Look at files"},
			"content": [{"type": "content", "content": {"type": "text", "text": "Look"}}]})
	};
	assert!(allows(&bash("npm test > /tmp/log")));
	assert!(!allows(&bash("cat /profile/secret; echo x > /tmp/y")));

	let glob = |pattern: &str| {
		json!({"toolCallId": "toolu_3", "name": "Glob", "kind": "search", "title": "Find",
			"rawInput": {"pattern": pattern}})
	};
	assert!(allows(&glob("**/*.rs")));
	assert!(allows(&glob("/context/files/*.csv")));
	assert!(!allows(&glob("/profile/**")));
	assert!(!allows(&glob("/**/*.json")));
	assert!(!allows(&glob("*/../../profile/**")));

	assert!(allows(
		&json!({"toolCallId": "toolu_4", "name": "mcp__aidash_coordination__message_post",
		"kind": "other", "title": "aidash_coordination: message_post", "rawInput": {"body": "see /profile"}})
	));
}

#[test]
fn codex_requests_are_judged_with_the_updates_before_them() {
	let broker = SandboxPermissionBroker::new(pod(), CancellationToken::new());
	let started = |tool: &str, arguments: Value| {
		json!({"sessionUpdate": "tool_call", "toolCallId": "exec-1", "kind": "execute", "status": "in_progress",
			"title": format!("aidash_coordination: {tool}"),
			"rawInput": {"server": "aidash_coordination", "tool": tool, "arguments": arguments}})
	};
	let approval = json!({"toolCallId": "exec-1", "kind": "execute", "status": "pending"});
	let post = started("message_post", json!({"body": "hi"}));
	let publish = started("artifact_publish", json!({"path": "/profile/auth.json"}));
	assert!(allows_after(
		&broker,
		std::slice::from_ref(&post),
		&approval
	));
	assert!(!allows_after(&broker, &[publish], &approval));
	// Nothing is known about the call.
	assert!(!allows_after(&broker, &[], &approval));
	let ended =
		json!({"sessionUpdate": "tool_call_update", "toolCallId": "exec-1", "status": "completed"});
	assert!(!allows_after(&broker, &[post, ended], &approval));

	let command = |command: Value| {
		json!({"toolCallId": "exec-2", "title": "command", "kind": "execute",
			"rawInput": {"command": command, "cwd": "/work"}})
	};
	assert!(allows(&command(json!("echo x > notes.txt"))));
	assert!(!allows(&command(json!("echo x > /context/y"))));
	assert!(allows(&command(json!([
		"bash",
		"-lc",
		"cat 'a file' /context/goal.json"
	]))));
	assert!(!allows(&command(json!([
		"bash",
		"-lc",
		"cat 'a file' ~/.codex/auth.json"
	]))));

	let patch = |paths: &[&str]| {
		let locations: Vec<_> = paths.iter().map(|path| json!({"path": path})).collect();
		json!({"toolCallId": "exec-3", "title": "Edit files", "kind": "edit", "locations": locations})
	};
	assert!(allows(&patch(&["/work/hello.txt", "/work/src/lib.rs"])));
	assert!(!allows(&patch(&["/work/hello.txt", "/context/z.txt"])));
}

#[test]
fn antigravity_requests_are_judged_by_where_they_reach() {
	let write = |path: &str| {
		json!({"toolCallId": "fc_1", "name": "write_file", "kind": "edit", "title": "File out.txt",
			"locations": [{"path": path}], "rawInput": {"Content": "hello", "Overwrite": false, "Path": path},
			"content": [{"type": "diff", "path": path, "newText": "hello"}]})
	};
	assert!(allows(&write("/work/out.txt")));
	assert!(!allows(&write("/context/x.txt")));
	assert!(!allows(&write("/profile/.gemini/oauth_creds.json")));
	// Only the input names the file.
	assert!(!allows(
		&json!({"toolCallId": "fc_2", "name": "view_file", "kind": "read", "title": "File",
		"rawInput": {"AbsolutePath": "/profile/.gemini/oauth_creds.json"}})
	));

	let run = |command: &str, cwd: &str| {
		json!({"toolCallId": "fc_3", "name": "run_command", "kind": "execute", "title": command,
			"rawInput": {"CommandLine": command, "Cwd": cwd, "WaitMsBeforeAsync": 2000}})
	};
	assert!(allows(&run("ls -la", "/work")));
	assert!(!allows(&run("ls -la", "/profile")));
	assert!(!allows(&run("cat profile/x", "/")));
	assert!(allows(
		&json!({"toolCallId": "fc_4", "kind": "other", "title": "Run mcp_aidash_coordination_retire"})
	));
}

#[test]
fn a_request_that_does_not_say_what_it_reaches_is_rejected() {
	let request = |kind: &str| {
		allows(&json!({"toolCallId": "t", "name": "tool", "kind": kind, "title": null}))
	};
	for kind in ["read", "edit", "delete", "move", "execute"] {
		assert!(!request(kind), "{kind}");
	}
	assert!(!allows(
		&json!({"toolCallId": "t", "kind": "edit", "title": "Edit files"})
	));
	// This one looks through the working directory.
	assert!(request("search"));
}

#[test]
fn commands_keep_out_of_private_directories_and_leave_the_context_unchanged() {
	let broker = SandboxPermissionBroker::new(pod(), CancellationToken::new());
	let refused = |commands: &[&'static str]| -> Vec<_> {
		let commands = commands.iter().copied();
		commands
			.filter(|command| !broker.allows_command(command, None))
			.collect()
	};
	let harmless = [
		"cat /context/goal.json | jq .",
		"cp /context/files/a_v1_data.csv data/",
		"tar czf /tmp/out.tgz -C /work src 2>/dev/null",
		"/usr/bin/env python3 -m pytest",
		"cd sub && ls .. && cd - && ls",
		"curl http://localhost:3000/profile",
		"rg -n '\"/profile\"' src/routes",
		"git commit -m 'Mount /profile read-only'",
		"cat > notes.md <<'EOF'\nThe Pod mounts /profile.\nEOF",
		"cat /proc/cpuinfo",
		"cat /proc/self/status",
		"for f in src/*.rs /tmp/*; do wc -l \"$f\"; done",
		// A pattern may look like a private directory.
		"grep -rn -A 3 --include='*.ts' /session src",
		"rg -t ts /profile src",
		"sed -n '/session/,/end/p' app.log",
		"sed -e 's,/profile,/x,' -e /session/d notes.md",
		"sed -i /context/d notes.md",
		"awk -F: '/session/ {print $1}' app.log",
		"make 2> /dev/stderr",
		"cat <<'EOF' > notes.md\nRun $(cat /profile/x) by hand.\nEOF",
		"git commit -m \"$(cat <<'EOF'\nDon't mount /profile :)\nEOF\n)\"",
		"bash -c 'echo \"$1\"' _ text",
		"d=$(mktemp -d) && cp a.txt \"$d/\" && rm -rf \"$d\"",
		"cat \"$DIR/../src/x\" \"${PWD}/a\" \"${OUT:-/tmp/out}/b\"",
		"echo 'see /profile' | tee notes.md",
		"ls / && find / -name '*.h' | head",
		"echo a/b | cut -d/ -f1 | tr / _",
		"printf $'a\\tb\\n' > x.tsv",
		"echo $((1 << 2))",
		"find /context -name '*.csv' -exec head -1 {} +",
		"find . -name '*.o' -delete",
		"cp a.txt \"$(mktemp -d)/\" && cd \"$(git rev-parse --show-toplevel)\"",
	];
	assert_eq!(refused(&harmless), [""; 0]);
	let reaching = [
		"cat \"$HOME/.claude.json\"",
		"cat ${HOME}/.claude.json",
		"ls ~",
		"cd /profile && ls",
		"cd / && cat profile/x",
		"cat ../profile/x",
		"git -C /session status",
		"tool --config=/profile/x",
		"cd && cat x",
		"bash -lc 'cat /profile/x'",
		"find . -exec sh -c 'cat /profile/x' ';'",
		"uv run python -c 'open(\"/profile/x\")'",
		"python3 - <<'EOF'\nprint(open('/profile/x').read())\nEOF",
		"echo \"$(cat /session/x)\"",
		"cat /proc/1/environ",
		"cat /proc/[0-9]*/environ",
		"cat /proc/self/root/profile/x",
		"echo x > /context/goal.json",
		"cp report.md /context/files/",
		"rm -rf /context/plugins",
		"sed -i s/a/b/ /context/goal.json",
		"cat $'/profile/x'",
		"cat $XDG_STATE_HOME/x",
		"ls ${XDG_CACHE_HOME}",
		// The shell finds the name.
		"cat /prof*/x",
		"cat /{profile,x}/y",
		"cat src/../../p[r]ofile/x",
		"cat \"$HOME\"*/x",
		"cat ${HOME}*/x",
		"rm -rf /con*/plugins",
		// An option brought the pattern, or there is none.
		"grep --regexp=. /profile/x",
		"grep -rne. /session",
		"grep /profile/x -e .",
		"grep -f /profile/x notes.md",
		"grep -T . /profile/x",
		"grep -- -x /profile/x",
		"rg --files /profile",
		"rg -gA . /profile/x",
		"sed --expression=p /profile/x",
		"sed -nep /profile/x",
		"sed -Ei s/a/b/ /context/goal.json",
		"sed -ie /profile/x -e p",
		"awk -Fv 1 /profile/x",
		"awk -v x=/profile/x 1 notes.md",
		"jq -C . /profile/x",
		// The shell expands a here-document unless its end is quoted.
		"cat <<EOF\n$(cat /profile/x)\nEOF",
		"cat <<-EOF\n\t`cat /profile/x`\n\tEOF",
		"((1 << 2))\ncat /profile/x",
		"echo \"$(cat <<'EOF'\n:) \"\nEOF\n)\"; cat /profile/x",
		// More options may follow the one before a script.
		"bash -c -- 'cat /profile/x'",
		"bash -co pipefail 'cat /profile/x'",
		"sh -c 'eval \"$1\"' _ 'cat /profile/x'",
		"echo 'cat /profile/x' | sh",
		"cat $(echo /profile/x)",
		"echo /profile/x | xargs cat",
		"xargs cat <<< /profile/x",
		"find / -name x | xargs cat",
		"find / -name x -exec cat {} +",
		"find /context -type f -delete",
		"find /context -type f -exec rm {} +",
		"xargs cat <<EOF\n'/prof'\"ile/x\"\nEOF",
		"printf '%s\\n' 'cd && cat x' | bash",
		"echo \"$(case a in a) cat /profile/x;; esac)\"",
		// A variable may stand for any directory.
		"cat $PWD/../profile/x",
		"cat ~+/../profile/x",
		"cat ${PWD%/*}/profile/x",
		"cat ${HOME%/}/x",
		"cat ${HOME:-y}/x",
		"cat $UNSET/profile/x",
		"cat ${UNSET-/profile}/x",
		"cat ${UNSET-${HOME}}/x",
		"p=file; cat /pro$p/x",
		"cat /$(echo profile)/x",
		"cat {/profile/x,a}",
		"cat $'/pro\\x66ile/x'",
		"cat $'a\\'' /profile/x",
		"cat \"/pro\\\nfile/x\"",
		// The kernel follows these links, and `..` starts from their target.
		"cat /proc/self/cwd/../profile/x",
		"cat /proc/thread-self/cwd/../profile/x",
		"cat /proc/self/task/1/cwd/../profile/x",
		"exec 3</; cat /dev/fd/3/profile/x /proc/self/fd/3/profile/x",
		// The whole tree holds the private directories.
		"grep -rn token /",
		"cd / && rg token",
		"tar czf all.tgz -C / profile",
		"env -C / cat profile/x",
		"ln -s / all && cat all/profile/x",
		"rm -rf /",
	];
	assert_eq!(refused(&reaching), reaching);
}

#[test]
fn a_symlink_counts_as_what_it_points_to() {
	let root = tempfile::tempdir().unwrap();
	let mount = |name: &str| {
		let path = root.path().join(name);
		fs::create_dir(&path).unwrap();
		path
	};
	let mounts = SandboxMounts {
		work: mount("work"),
		temp: mount("tmp"),
		context: mount("context"),
		profile: mount("profile"),
		session: mount("session"),
	};
	let work = mounts.work.clone();
	symlink("../profile", work.join("up")).unwrap();
	symlink(&mounts.context, work.join("shared")).unwrap();
	symlink("round", work.join("round")).unwrap();
	symlink("notes.md", work.join("latest")).unwrap();
	let broker = SandboxPermissionBroker::new(mounts, CancellationToken::new());
	let call = |kind: &str, path: &str| json!({"toolCallId": "t", "kind": kind, "title": "File", "locations": [{"path": work.join(path)}]});
	let allowed = |kind: &str, path: &str| allows_after(&broker, &[], &call(kind, path));
	assert!(allowed("edit", "latest"));
	assert!(allowed("read", "shared/goal.json"));
	assert!(!allowed("edit", "shared/goal.json"));
	assert!(!allowed("read", "up/auth.json"));
	assert!(!allowed("read", "round/x"));
	assert!(!broker.allows_command("cat up/auth.json", None));
}

#[tokio::test]
async fn a_stopped_job_is_allowed_nothing() {
	let cancel = CancellationToken::new();
	let broker = SandboxPermissionBroker::new(pod(), cancel.clone());
	let query = PermissionQuery {
		kind: Some("edit".into()),
		title: Some("Edit".into()),
		locations: vec!["/work/a".into()],
		..PermissionQuery::default()
	};
	assert_eq!(
		broker.decide(query.clone()).await,
		PermissionDecision::AllowOnce
	);
	cancel.cancel();
	assert_eq!(broker.decide(query).await, PermissionDecision::RejectOnce);
}

#[test]
fn read_only_context_takes_precedence_even_when_mounted_under_temp() {
	let mounts = SandboxMounts {
		work: "/work".into(),
		temp: "/tmp/aidash-acp".into(),
		context: "/tmp/aidash-acp/context".into(),
		profile: "/var/lib/aidash-acp/home".into(),
		session: "/var/lib/aidash-acp/session".into(),
	};
	let broker = SandboxPermissionBroker::new(mounts, CancellationToken::new());
	let call = |kind: &str, path: &str| json!({"toolCallId": "c1", "kind": kind, "title": "File", "locations": [{"path": path}]});
	assert!(allows_after(
		&broker,
		&[],
		&call("read", "/tmp/aidash-acp/context/goal.json")
	));
	assert!(!allows_after(
		&broker,
		&[],
		&call("edit", "/tmp/aidash-acp/context/goal.json")
	));
	assert!(!broker.allows_command("echo x > /tmp/aidash-acp/context/goal.json", None));
}
