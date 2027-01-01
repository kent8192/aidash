//! What a member reads when a public Skill cannot be imported, and the shapes of a repository
//! that can.
use super::super::*;
use axum::{
	extract::{Request, State},
	http::StatusCode,
	response::{IntoResponse, Response},
};
use rstest::rstest;
use std::{collections::HashMap, sync::Arc};

const SHA: &str = "0123456789012345678901234567890123456789";
const REPOSITORY: &str = "https://github.com/acme/tools";

/// A public host that answers these paths and nothing else.
struct GitHub(HashMap<String, (u16, Vec<u8>)>);

impl GitHub {
	/// `acme/tools` with one Skill in its root directory.
	fn new() -> Self {
		Self(HashMap::new())
			.answer("/acme/tools", 200, "")
			.answer(
				"/repos/acme/tools",
				200,
				r#"{"default_branch":"main","private":false}"#,
			)
			.answer("/repos/acme/tools/commits/main", 200, SHA)
			.answer(
				&format!("/repos/acme/tools/git/commits/{SHA}"),
				200,
				format!(r#"{{"sha":"{SHA}","tree":{{"sha":"root"}}}}"#),
			)
			.tree("root", &[("SKILL.md", "blob")])
			.file("SKILL.md", "Read the notes.")
	}

	fn answer(mut self, path: &str, status: u16, body: impl Into<Vec<u8>>) -> Self {
		self.0.insert(path.into(), (status, body.into()));
		self
	}

	/// The id of a listed directory is its own name.
	fn tree(self, id: &str, entries: &[(&str, &str)]) -> Self {
		let entries: Vec<_> = entries
			.iter()
			.map(|(path, kind)| serde_json::json!({"path": path, "type": kind, "sha": path}))
			.collect();
		self.answer(
			&format!("/repos/acme/tools/git/trees/{id}"),
			200,
			serde_json::json!({"truncated": false, "tree": entries}).to_string(),
		)
	}

	fn file(self, path: &str, body: impl Into<Vec<u8>>) -> Self {
		self.answer(&format!("/acme/tools/{SHA}/{path}"), 200, body)
	}

	async fn start(self) -> GitHubEndpoints {
		async fn answer(State(answers): State<Arc<GitHub>>, request: Request) -> Response {
			match answers.0.get(request.uri().path()) {
				Some((status, body)) => {
					(StatusCode::from_u16(*status).unwrap(), body.clone()).into_response()
				}
				None => StatusCode::NOT_FOUND.into_response(),
			}
		}
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let origin = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
		let app = axum::Router::new()
			.fallback(answer)
			.with_state(Arc::new(self));
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		GitHubEndpoints {
			web: origin.clone(),
			api: origin.clone(),
			raw: origin,
		}
	}
}

async fn import(
	endpoints: &GitHubEndpoints,
	url: &str,
	skill_path: Option<&str>,
) -> Result<ImportResult> {
	let request = ImportRequest {
		url: url.into(),
		skill_path: skill_path.map(str::to_owned),
	};
	import_with_endpoints(request, endpoints).await
}

/// All of these name the same Skill, so a member may paste whichever page is open.
#[rstest]
#[case::skills_page("https://skills.sh/acme/tools")]
#[case::repository(REPOSITORY)]
#[case::clone_address("https://github.com/acme/tools.git")]
#[case::file_page("https://github.com/acme/tools/blob/main/SKILL.md")]
#[case::raw_file("https://raw.githubusercontent.com/acme/tools/main/SKILL.md")]
#[tokio::test]
async fn every_public_address_of_a_skill_imports_the_pinned_file(#[case] url: &str) {
	let selected = import(&GitHub::new().start().await, url, None)
		.await
		.unwrap()
		.selected
		.unwrap();
	assert_eq!(selected.path, "SKILL.md");
	assert_eq!(selected.instructions, "Read the notes.");
	assert_eq!(selected.source, format!("{REPOSITORY}/blob/{SHA}/SKILL.md"));
	assert!(selected.files.is_empty());
}

/// A repository that is itself a Skill also holds files that are not part of it.
#[tokio::test]
async fn a_root_skill_brings_its_resource_directories_and_leaves_the_rest() {
	let github = GitHub::new()
		.tree(
			"root",
			&[
				("SKILL.md", "blob"),
				("README.md", "blob"),
				("scripts", "tree"),
				("docs", "tree"),
			],
		)
		.tree("scripts", &[("run.sh", "blob"), ("table.bin", "blob")])
		.file("scripts/run.sh", "echo done")
		.file("scripts/table.bin", "a\0b");
	let url = "https://github.com/acme/tools/blob/main/SKILL.md";
	let selected = import(&github.start().await, url, None)
		.await
		.unwrap()
		.selected
		.unwrap();
	let files: Vec<_> = selected
		.files
		.iter()
		.map(|file| {
			(
				file.path.as_str(),
				file.content.as_str(),
				file.encoding.as_deref(),
			)
		})
		.collect();
	assert_eq!(
		files,
		[
			("scripts/run.sh", "echo done", None),
			("scripts/table.bin", "YQBi", Some("base64")),
		]
	);
}

#[tokio::test]
async fn a_repository_of_several_skills_asks_which_one() {
	let github = GitHub::new()
		.tree(
			"root",
			&[
				("skills/one/SKILL.md", "blob"),
				("skills/two/SKILL.md", "blob"),
			],
		)
		.file("skills/two/SKILL.md", "The second.")
		.start()
		.await;
	let listed = import(&github, REPOSITORY, None).await.unwrap();
	assert_eq!(
		listed.skills,
		["skills/one/SKILL.md", "skills/two/SKILL.md"]
	);
	assert!(listed.selected.is_none());

	let chosen = import(&github, REPOSITORY, Some("skills/two/SKILL.md"))
		.await
		.unwrap()
		.selected
		.unwrap();
	assert_eq!(chosen.instructions, "The second.");

	let error = import(&github, REPOSITORY, Some("skills/three/SKILL.md"))
		.await
		.unwrap_err();
	assert_eq!(error.to_string(), "selected SKILL.md is not in this source");
}

/// One answer of an otherwise good repository goes wrong.
#[rstest]
#[case::hidden("/acme/tools", 404, "", "public GitHub repository was not found")]
#[case::renamed("/repos/acme/tools", 404, "", "public GitHub repository was not found")]
#[case::private(
	"/repos/acme/tools",
	200,
	r#"{"default_branch":"main","private":true}"#,
	"only public GitHub repositories are supported"
)]
#[case::outage(
	"/repos/acme/tools",
	500,
	"",
	"GitHub returned 500 Internal Server Error for this Skill URL"
)]
#[case::rate_limit("/repos/acme/tools", 429, "", "GitHub API rate limit reached")]
#[case::empty_repository(
	"/repos/acme/tools/commits/main",
	422,
	"",
	"GitHub default branch was not found"
)]
#[case::no_commit_id(
	"/repos/acme/tools/commits/main",
	200,
	"main",
	"invalid GitHub commit SHA response"
)]
#[case::expanded_commit(
	"/repos/acme/tools/commits/main",
	200,
	"0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789",
	"GitHub API response exceeds the import size limit"
)]
#[case::moved_commit(
	"/repos/acme/tools/git/commits/0123456789012345678901234567890123456789",
	200,
	r#"{"sha":"other","tree":{"sha":"root"}}"#,
	"GitHub commit lookup returned a different revision"
)]
#[case::lost_tree(
	"/repos/acme/tools/git/trees/root",
	404,
	"",
	"GitHub tree was not found"
)]
#[case::huge_tree(
	"/repos/acme/tools/git/trees/root",
	200,
	r#"{"truncated":true,"tree":[]}"#,
	"GitHub tree is truncated; use a smaller source"
)]
#[case::no_skill(
	"/repos/acme/tools/git/trees/root",
	200,
	r#"{"truncated":false,"tree":[{"path":"README.md","type":"blob","sha":"readme"}]}"#,
	"no SKILL.md found at this GitHub URL"
)]
#[case::lost_file(
	"/acme/tools/0123456789012345678901234567890123456789/SKILL.md",
	404,
	"",
	"Skill source returned 404 Not Found for this URL"
)]
#[tokio::test]
async fn a_member_reads_why_a_repository_cannot_be_imported(
	#[case] path: &str,
	#[case] status: u16,
	#[case] body: &str,
	#[case] message: &str,
) {
	let github = GitHub::new().answer(path, status, body).start().await;
	match import(&github, REPOSITORY, None).await {
		Err(Error::Invalid(text)) => assert_eq!(text, message),
		other => panic!("the import was not refused as invalid: {other:?}"),
	}
}

#[tokio::test]
async fn a_repository_that_refuses_anonymous_readers_was_not_granted() {
	let github = GitHub::new()
		.answer("/repos/acme/tools", 401, "")
		.start()
		.await;
	assert!(matches!(
		import(&github, REPOSITORY, None).await,
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted
		))
	));
}

/// The repository is good; the URL names something in it that is no Skill.
#[rstest]
#[case::another_file("/blob/main/README.md", "GitHub blob URL must point to SKILL.md")]
#[case::no_directory("/tree/main/missing", "GitHub Skill directory was not found")]
#[case::no_reference("/tree/missing", "GitHub reference was not found")]
#[tokio::test]
async fn a_url_must_lead_to_a_skill(#[case] rest: &str, #[case] message: &str) {
	let github = GitHub::new().start().await;
	let error = import(&github, &format!("{REPOSITORY}{rest}"), None)
		.await
		.unwrap_err();
	assert_eq!(error.to_string(), message);
}

#[rstest]
#[case::no_url("skills", "enter a GitHub HTTPS URL")]
#[case::owner_only(
	"https://github.com/acme",
	"GitHub URL must identify an owner and repository"
)]
#[case::unusual_name(
	"https://github.com/acme/to+ols",
	"GitHub URL must identify an owner and repository"
)]
#[case::nameless("https://github.com/acme/.git", "invalid GitHub repository")]
#[case::other_page(
	"https://github.com/acme/tools/issues/1",
	"use a repository, tree, or SKILL.md blob URL"
)]
#[case::tree_without_reference(
	"https://github.com/acme/tools/tree",
	"use a repository, tree, or SKILL.md blob URL"
)]
#[case::blob_without_file(
	"https://github.com/acme/tools/blob/main",
	"use a repository, tree, or SKILL.md blob URL"
)]
fn a_url_that_names_no_source_says_what_to_enter(#[case] url: &str, #[case] message: &str) {
	let error = Source::parse(url).err().unwrap();
	assert_eq!(error.to_string(), message);
}

#[test]
fn a_raw_url_with_a_query_is_no_public_file() {
	let error =
		raw_github_to_blob("https://raw.githubusercontent.com/acme/tools/main/SKILL.md?token=a")
			.unwrap_err();
	assert_eq!(error.to_string(), "invalid GitHub raw URL");
}

/// The website, the API and the file host fail apart from each other.
#[tokio::test]
async fn an_unreachable_host_is_an_outage_and_not_a_missing_skill() {
	let closed = Url::parse("http://127.0.0.1:1/").unwrap();
	let github = GitHub::new().start().await;
	for (endpoints, message) in [
		(
			GitHubEndpoints {
				web: closed.clone(),
				..github.clone()
			},
			"GitHub visibility check failed",
		),
		(
			GitHubEndpoints {
				api: closed.clone(),
				..github.clone()
			},
			"GitHub request failed",
		),
		(
			GitHubEndpoints {
				raw: closed,
				..github.clone()
			},
			"Skill source request failed",
		),
	] {
		let error = import(&endpoints, REPOSITORY, None).await.unwrap_err();
		assert!(matches!(error, Error::Upstream(_)), "{error:?}");
		assert!(error.to_string().starts_with(message), "{error}");
	}
}

/// A host that closes the connection before the length it announced.
async fn cut_short() -> String {
	use tokio::io::AsyncWriteExt;
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}/file", listener.local_addr().unwrap());
	tokio::spawn(async move {
		let (mut stream, _) = listener.accept().await.unwrap();
		let mut head = Vec::new();
		while !head.ends_with(b"\r\n\r\n") {
			head.push(stream.read_u8().await.unwrap());
		}
		stream
			.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\nhalf")
			.await
			.unwrap();
		stream.shutdown().await.unwrap();
	});
	url
}

#[tokio::test]
async fn half_a_file_is_an_outage_and_never_a_skill() {
	let client = client().unwrap();
	let file = bounded_get(&client, &cut_short().await, 100).await;
	assert!(matches!(file, Err(Error::Upstream(_))), "{file:?}");
	let answer = api_get(&client, &cut_short().await, 100).await;
	assert!(matches!(answer, Err(Error::Upstream(_))), "{answer:?}");
}

#[test]
fn a_skill_directory_holds_at_most_64_files() {
	let tree = |count: usize| Tree {
		truncated: false,
		tree: (1..count)
			.map(|number| format!("skills/one/references/{number}.md"))
			.chain(["skills/one/SKILL.md".into()])
			.map(|path| TreeEntry {
				path,
				kind: "blob".into(),
				sha: "file".into(),
				mode: None,
				size: None,
			})
			.collect(),
	};
	assert_eq!(
		resource_paths(&tree(64), "skills/one/SKILL.md")
			.unwrap()
			.len(),
		64
	);
	let error = resource_paths(&tree(65), "skills/one/SKILL.md").unwrap_err();
	assert_eq!(error.to_string(), "Skill contains more than 64 files");
}

#[rstest]
#[case::too_many_files(65, 1, "Skill contains more than 64 files")]
#[case::too_large(3, 128_001, "registry Skill exceeds the import size limit")]
#[case::no_instructions(3, 1, "registry Skill has no SKILL.md")]
fn a_registry_skill_keeps_the_same_limits(
	#[case] count: usize,
	#[case] size: usize,
	#[case] message: &str,
) {
	let files = (0..count)
		.map(|number| SkillsShFile {
			path: format!("references/{number}.md"),
			contents: "a".repeat(size),
		})
		.collect();
	let error = imported_snapshot(
		"https://skills.sh/acme/tools/notes",
		SkillsShSnapshot { files },
	)
	.unwrap_err();
	assert_eq!(error.to_string(), message);
}

/// The CLI repeats a throttled request. It stands on `PATH`, so the test runs itself again with
/// a `PATH` that holds only a stand-in for it.
#[cfg(unix)]
#[tokio::test]
async fn the_github_cli_answers_as_the_api_would() {
	use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
	const CHILD: &str = "AIDASH_TEST_GH_ANSWERS";
	if std::env::var_os(CHILD).is_some() {
		let ask = async |path: &str| {
			gh_api(
				&format!("https://api.github.com/{path}"),
				128,
				"application/json",
				Refusal::RateLimited,
				"token",
			)
			.await
		};
		assert_eq!(
			ask("tree?recursive=1").await.unwrap().as_deref(),
			Some(&b"tree?recursive=1"[..])
		);
		assert_eq!(ask("missing").await.unwrap(), None);
		assert_eq!(ask("unprocessable").await.unwrap(), None);
		for (path, message) in [
			("broken", "GitHub API request failed"),
			("long", "GitHub API response exceeds"),
			("endless", "GitHub API response exceeds"),
		] {
			let error = ask(path).await.unwrap_err().to_string();
			assert!(error.starts_with(message), "{path}: {error}");
		}
		return;
	}
	assert!(!gh_environment_allowed(std::ffi::OsStr::from_bytes(
		b"GH_\xff"
	)));
	let dir = tempfile::tempdir().unwrap();
	let gh = dir.path().join("gh");
	std::fs::write(
		&gh,
		r#"#!/bin/sh
case "$2" in
missing) printf '{"status":"404"}'; exit 1 ;;
unprocessable) printf '{"status":422}'; exit 1 ;;
broken) printf '{"status":"500"}'; exit 1 ;;
long) printf '%0200d' 0 ;;
endless) printf '%0600d' 0 ;;
*) printf '%s' "$2" ;;
esac
"#,
	)
	.unwrap();
	std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
	let output = std::process::Command::new(std::env::current_exe().unwrap())
		.args([
			"--exact",
			"skill_import::tests::refusals::the_github_cli_answers_as_the_api_would",
			"--nocapture",
		])
		.env("PATH", dir.path())
		.env(CHILD, "1")
		.output()
		.unwrap();
	let printed = String::from_utf8_lossy(&output.stdout);
	assert!(
		output.status.success() && printed.contains("1 passed"),
		"{printed}{}",
		String::from_utf8_lossy(&output.stderr)
	);
}
