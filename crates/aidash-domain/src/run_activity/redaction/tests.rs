use super::*;
use rstest::rstest;
use serde_json::json;

const EVERY: [HarnessKind; 4] = [
	HarnessKind::InternalModel,
	HarnessKind::ClaudeCode,
	HarnessKind::Codex,
	HarnessKind::Antigravity,
];

#[rstest]
#[case("cat /profile/.codex/auth.json", "cat [REDACTED]")]
#[case("cat /profile", "cat [REDACTED]")]
#[case(
	"curl -d @/var/run/secrets/kubernetes.io/serviceaccount/token",
	"curl -d @[REDACTED]"
)]
#[case("--key=/run/secrets/key --out a", "--key=[REDACTED] --out a")]
#[case("/run/aidash/token", "[REDACTED]")]
#[case("/var/run/aidash/token", "[REDACTED]")]
#[case("/work/../profile/auth.json", "[REDACTED]")]
#[case("//profile//auth.json", "[REDACTED]")]
#[case("file:///profile/auth.json", "file:[REDACTED]")]
#[case("tar -C/run/secrets/app -c .", "tar -C[REDACTED] -c .")]
#[case("cat ../../profile/auth.json", "cat [REDACTED]")]
#[case("cat src/../../profile/auth.json | wc", "cat [REDACTED] | wc")]
#[case("/pro\u{7}file/auth.json", "[REDACTED]")]
#[case("/pro\u{1b}[31mfile/auth.json", "[REDACTED]")]
#[case("https://user:p@ss@host/a b", "https://[REDACTED]@host/a b")]
#[case(
	"git clone https://ci:hunter2@example.com/a.git",
	"git clone https://[REDACTED]@example.com/a.git"
)]
#[case("use sk-ant-api03-abcdefghijklmnop now", "use [REDACTED] now")]
#[case("ghp_0123456789abcdefABCDEF0123456789abcd", "[REDACTED]")]
#[case("x=github_pat_11ABCDEFG0123456789_abcdefghijklmnop", "x=[REDACTED]")]
#[case("AIzaSyA0123456789_abcdefghijklmn", "[REDACTED]")]
#[case(
	"curl -H 'Authorization: Bearer abc.def-1' https://example.com",
	"curl -H 'Authorization: [REDACTED]' https://example.com"
)]
#[case("Authorization: Basic dXNlcjpwYXNz", "Authorization: [REDACTED]")]
#[case("got Bearer abc.def==, ok", "got Bearer [REDACTED], ok")]
#[case("API_KEY=abc123 make all", "API_KEY=[REDACTED] make all")]
#[case(
	"export AWS_SECRET_ACCESS_KEY = a/b+c",
	"export AWS_SECRET_ACCESS_KEY = [REDACTED]"
)]
#[case("PASSWORD='two words' run", "PASSWORD='[REDACTED]' run")]
#[case(
	r#"{"password": "a \"b\" c", "n": 1}"#,
	r#"{"password": "[REDACTED]", "n": 1}"#
)]
#[case(
	r#"{\"token\":\"abc\",\"n\":1}"#,
	r#"{\"token\":\"[REDACTED]\",\"n\":1}"#
)]
#[case("DB_CREDENTIAL: abc; next", "DB_CREDENTIAL: [REDACTED]; next")]
#[case("PASSWORD=\"never closed\nls", "PASSWORD=\"[REDACTED]\nls")]
#[case("PASSWORD='never closed", "PASSWORD='[REDACTED]")]
#[case(r#"{\"token\":\"never closed"#, r#"{\"token\":\"[REDACTED]"#)]
#[case(
	"echo eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJl | wc",
	"echo [REDACTED] | wc"
)]
#[case(
	"a\n-----BEGIN RSA PRIVATE KEY-----\nMIIE+/=\nabc\n-----END RSA PRIVATE KEY-----\nb",
	"a\n[REDACTED]\nb"
)]
#[case("\"-----BEGIN PRIVATE KEY-----\\nMIIEvQ\\n\" b", "\"[REDACTED]\" b")]
#[case("aws AKIAIOSFODNN7EXAMPLE", "aws [REDACTED]")]
#[case("slack xoxb-123456789012-abcdef", "slack [REDACTED]")]
#[case(
	"mysql --db-password hunter2 --token 'a b' -secret \"c\" -h db",
	"mysql --db-password [REDACTED] --token '[REDACTED]' -secret \"[REDACTED]\" -h db"
)]
#[case(
	"run --password --token abc --verbose",
	"run --password --token [REDACTED] --verbose"
)]
#[case(
	"[\"--token\",\n  \"abc\", \"-v\"]",
	"[\"--token\",\n  \"[REDACTED]\", \"-v\"]"
)]
#[case("PASSWORD=-abc", "PASSWORD=[REDACTED]")]
// JSON and shells write the end of a line as letters.
#[case(r"cat\n/profile/.codex/auth.json", r"cat\n[REDACTED]")]
#[case(
	r"\u000a/run/secrets/key \x0a/run/secrets/key",
	r"\u000a[REDACTED] \x0a[REDACTED]"
)]
#[case(
	r"\012../../run/secrets/key\t-C/run/secrets",
	r"\012[REDACTED]\t-C[REDACTED]"
)]
#[case(r"a\\n/profile/a", r"a\\n[REDACTED]")]
#[case(r"key\nsk-ant-api03-abcdefghijklmnop", r"key\n[REDACTED]")]
#[case(r"got\tBearer abc.def", r"got\tBearer [REDACTED]")]
#[case(r"a \\\n--password hunter2", r"a \\\n--password [REDACTED]")]
#[case("TOKEN=\nNEXT=1", "TOKEN=\nNEXT=1")]
// The path that the key leaves behind would start at the root.
#[case("sk-abcdefghijklmnopqrst/profile/a", "[REDACTED][REDACTED]")]
fn a_secret_goes_and_the_rest_stays(#[case] text: &str, #[case] shown: &str) {
	for harness in EVERY {
		assert_eq!(redact_text(text, harness), shown);
		assert!(!text_names_credentials(shown, harness));
		assert_eq!(redact_text(shown, harness), shown, "again");
	}
}

#[rstest]
#[case("cat ~/.claude/.credentials.json", "cat [REDACTED]")]
#[case("cat $HOME/.codex/auth.json", "cat [REDACTED]")]
#[case(r"cat\n~/.codex/a\t$HOME/.codex/b", r"cat\n[REDACTED]\t[REDACTED]")]
#[case("cat \"${HOME}/.codex/auth.json\"", "cat \"[REDACTED]\"")]
#[case("tar -C$HOME/.codex -c .", "tar -C[REDACTED] -c .")]
fn only_an_external_agent_keeps_its_account_at_home(#[case] text: &str, #[case] shown: &str) {
	assert_eq!(redact_text(text, HarnessKind::ClaudeCode), shown);
	assert_eq!(redact_text(text, HarnessKind::InternalModel), text);
}

#[rstest]
#[case("Open https://example.com/profile/settings")]
#[case("Edit /work/profile/page.tsx")]
#[case("Read src/profile/mod.rs and /context/files/run/secrets.md")]
#[case("Compare /profiles/a with /running/b")]
#[case("Compare ./profile/a with src/../profile/b")]
#[case("cc -I/work/profile/include")]
#[case("echo $HOMEBREW_PREFIX/bin")]
#[case("max_tokens: 4096, task-abcdefghijklmnopqrst")]
#[case("fn next(token: &str) { if token == other {} Token::new() }")]
#[case("type T = { token: string; password: null }")]
#[case("grep \"password:\" config.yml; echo 'token=' | wc")]
#[case("--- a\n+++ b\n-token ring\n-secret garden")]
#[case("npm publish --token-file ci.txt --max-tokens 4096 --password-stdin")]
#[case("if key.starts_with(\"PRIVATE KEY\") {}")]
#[case("1 行目\n\t2 行目\r\n")]
#[case(r"src\nprofile/a and C:\temp\run/secrets")]
fn what_only_sounds_like_a_secret_is_left_as_it_is(#[case] text: &str) {
	for harness in EVERY {
		assert_eq!(redact_text(text, harness), text);
	}
}

#[test]
fn a_redacted_step_can_be_recorded_wherever_the_secret_was() {
	let mut new = NewActivity {
		kind: RunActivityKind::ToolCall,
		label: "cat /profile/a".into(),
		status: Some("read /run/secrets/a".into()),
		started_at: DateTime::UNIX_EPOCH,
		finished_at: None,
		usage: ActivityUsage::default(),
		payload: Map::from_iter([
			("/profile/key".into(), json!(1)),
			(
				"content".into(),
				json!([{"locations": [{"../../profile/x": 1}, "~/.codex", 7, null]}]),
			),
		]),
	};
	redact_activity(&mut new, HarnessKind::Codex);
	assert_eq!(new.label, "cat [REDACTED]");
	assert_eq!(new.status.as_deref(), Some("read [REDACTED]"));
	assert_eq!(
		Value::Object(new.payload),
		json!({
			"[REDACTED]": 1,
			"content": [{"locations": [{"[REDACTED]": 1}, "[REDACTED]", 7, null]}],
		})
	);
}
