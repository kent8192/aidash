//! Skill and Agent Plugin imports through the HTTP API against a GitHub-like fake.
//!
//! `/api/skills/import` and `/api/agent-plugins/import` build the real public transports
//! (`PublicSkillSource`, and `PublicAgentPluginSource` behind the Marketplace `Sources`). The
//! `test-support` route sends their GitHub and skills.sh requests to an msw worker, so each
//! test observes what was requested, what was answered and what was stored.
use super::github::{GitHub, Repo, SHA};
use super::support::{EndpointFixture, endpoint};
use super::{post, refused, tenant};
use aidash_domain::agent_plugin::{MCP_SCHEMA, PLUGIN_SCHEMA};
use reinhardt::test::APIClient;
use rstest::rstest;
use serde_json::{Value, json};

const SKILL: &str =
	"---\nname: alpha\ndescription: Does alpha work.\n---\nFollow references/guide.md.";

async fn import_skill(client: &APIClient, body: Value) -> (u16, Value) {
	post(client, "/api/skills/import", body).await
}

async fn import_plugin(client: &APIClient, body: Value) -> (u16, Value) {
	post(client, "/api/agent-plugins/import", body).await
}

async fn copies(fixture: &EndpointFixture) -> i64 {
	sqlx::query_scalar::<_, i64>("SELECT count(*) FROM agent_plugin_copies WHERE tenant = 'acme'")
		.fetch_one(fixture.runtime.store.pool.fixture_driver())
		.await
		.unwrap()
}

#[rstest]
#[tokio::test]
async fn a_public_skill_is_pinned_to_its_commit_with_only_its_resource_files(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange: one Skill directory with resources, hidden files, metadata and a binary asset.
	let fixture = endpoint.await;
	let (owner, _) = tenant(&fixture).await;
	let github = GitHub::start().await;
	github.repo(
		"acme",
		"skills",
		Repo::public()
			.file("README.md", "# Skills")
			.file("skills/alpha/SKILL.md", SKILL)
			.file("skills/alpha/references/guide.md", "Guide")
			.file("skills/alpha/scripts/run.sh", "echo run")
			.file("skills/alpha/assets/blob.bin", "a\0b")
			.file("skills/alpha/.hidden/secret.md", "hidden")
			.file("skills/alpha/metadata.json", "{}"),
	);
	// Act
	let (status, body) = import_skill(
		&owner,
		json!({"url":"https://github.com/acme/skills","skill_path":null}),
	)
	.await;
	// Assert
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["skills"], json!(["skills/alpha/SKILL.md"]));
	let selected = &body["selected"];
	assert_eq!(selected["path"], "skills/alpha/SKILL.md");
	assert_eq!(
		selected["source"],
		format!("https://github.com/acme/skills/blob/{SHA}/skills/alpha/SKILL.md"),
		"the source names the resolved commit, never the moving branch"
	);
	assert_eq!(selected["instructions"], SKILL);
	let files: Vec<(&str, Option<&str>)> = selected["files"]
		.as_array()
		.unwrap()
		.iter()
		.map(|file| (file["path"].as_str().unwrap(), file["encoding"].as_str()))
		.collect();
	assert_eq!(
		files,
		[
			("assets/blob.bin", Some("base64")),
			("references/guide.md", None),
			("scripts/run.sh", None),
		],
		"hidden directories and metadata.json are left out; a NUL byte is carried as base64"
	);
	let downloads = github.downloads();
	assert_eq!(downloads.len(), 4, "{downloads:?}");
	assert!(downloads.iter().all(|url| !url.contains(".hidden")
		&& !url.contains("metadata.json")
		&& !url.contains("README.md")));
	// The fake is reached only through its fixed endpoints, so the web page check is the
	// first request and every API call stays under /repos/acme/skills.
	let requested = github.requested();
	assert_eq!(requested[0], "/acme/skills");
	assert!(
		requested
			.iter()
			.all(|url| url.starts_with("/acme/skills") || url.starts_with("/repos/acme/skills")),
		"{requested:?}"
	);
}

#[rstest]
#[tokio::test]
async fn several_skills_are_offered_for_a_choice_that_must_be_one_of_them(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let fixture = endpoint.await;
	let (owner, _) = tenant(&fixture).await;
	let github = GitHub::start().await;
	github.repo(
		"acme",
		"multi",
		Repo::public()
			.file("other/deep/nest/c/SKILL.md", SKILL)
			.file("skills/b/SKILL.md", SKILL)
			.file("skills/a/SKILL.md", SKILL)
			.file("skills/a/notes.md", "A notes"),
	);
	let url = "https://github.com/acme/multi";
	// Act
	let (listed_status, listed) = import_skill(&owner, json!({"url":url})).await;
	let downloads_after_listing = github.downloads().len();
	let (chosen_status, chosen) =
		import_skill(&owner, json!({"url":url,"skill_path":"skills/b/SKILL.md"})).await;
	let unlisted = import_skill(&owner, json!({"url":url,"skill_path":"skills/z/SKILL.md"})).await;
	let (tree_status, tree) = import_skill(
		&owner,
		json!({"url":"https://github.com/acme/multi/tree/main/skills/a"}),
	)
	.await;
	// Assert
	assert_eq!(listed_status, 200, "{listed}");
	assert_eq!(
		listed,
		json!({"skills":["skills/a/SKILL.md","skills/b/SKILL.md","other/deep/nest/c/SKILL.md"],"selected":null}),
		"conventional Skill directories come first, and nothing is chosen for the caller"
	);
	assert_eq!(downloads_after_listing, 0, "listing reads no file contents");
	assert_eq!(chosen_status, 200, "{chosen}");
	assert_eq!(chosen["selected"]["path"], "skills/b/SKILL.md");
	assert_eq!(unlisted.0, 400, "{}", unlisted.1);
	assert_eq!(tree_status, 200, "{tree}");
	assert_eq!(
		tree["selected"]["path"], "skills/a/SKILL.md",
		"a tree URL selects the Skill of its directory after resolving the longest real reference"
	);
	assert_eq!(tree["selected"]["files"][0]["path"], "notes.md");
	assert!(
		github
			.requested()
			.iter()
			.any(|url| url.ends_with("/commits/main%2Fskills%2Fa")),
		"the longest reference candidate is tried first"
	);
}

#[rstest]
#[tokio::test]
async fn a_raw_skill_url_imports_the_root_skill_with_its_conventional_resources(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let fixture = endpoint.await;
	let (owner, _) = tenant(&fixture).await;
	let github = GitHub::start().await;
	github.repo(
		"acme",
		"rooted",
		Repo::public()
			.file("SKILL.md", SKILL)
			.file("references/notes.md", "Notes")
			.file("templates/form.md", "Form")
			.file("docs/ignored.md", "Not a Skill resource"),
	);
	// Act
	let (status, body) = import_skill(
		&owner,
		json!({"url":"https://raw.githubusercontent.com/acme/rooted/main/SKILL.md"}),
	)
	.await;
	// Assert
	assert_eq!(status, 200, "{body}");
	assert_eq!(
		body["selected"]["source"],
		format!("https://github.com/acme/rooted/blob/{SHA}/SKILL.md")
	);
	let paths: Vec<&str> = body["selected"]["files"]
		.as_array()
		.unwrap()
		.iter()
		.map(|file| file["path"].as_str().unwrap())
		.collect();
	assert_eq!(paths, ["references/notes.md", "templates/form.md"]);
	assert!(github.downloads().iter().all(|url| !url.contains("docs/")));
}

#[rstest]
#[tokio::test]
async fn a_skills_sh_page_imports_its_snapshot_and_refuses_what_a_registry_skill_cannot_hold(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let fixture = endpoint.await;
	let (owner, _) = tenant(&fixture).await;
	let github = GitHub::start().await;
	github.snapshot(
		"acme/skills/alpha",
		json!({"files":[{"path":"SKILL.md","contents":SKILL},{"path":"references/a.md","contents":"A"}]}),
	);
	github.snapshot(
		"acme/skills/twice",
		json!({"files":[{"path":"SKILL.md","contents":SKILL},{"path":"SKILL.md","contents":SKILL}]}),
	);
	github.snapshot(
		"acme/skills/headless",
		json!({"files":[{"path":"references/a.md","contents":"A"}]}),
	);
	github.repo("acme", "skills", Repo::public().file("SKILL.md", SKILL));
	// Act
	let (status, body) =
		import_skill(&owner, json!({"url":"https://skills.sh/acme/skills/alpha"})).await;
	let (repository_status, repository) =
		import_skill(&owner, json!({"url":"https://www.skills.sh/acme/skills"})).await;
	// Assert
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["skills"], json!(["SKILL.md"]));
	assert_eq!(
		body["selected"]["source"], "https://skills.sh/acme/skills/alpha",
		"a registry snapshot keeps the page it came from"
	);
	assert_eq!(body["selected"]["files"][0]["path"], "references/a.md");
	assert_eq!(repository_status, 200, "{repository}");
	assert_eq!(
		repository["selected"]["source"],
		format!("https://github.com/acme/skills/blob/{SHA}/SKILL.md"),
		"a skills.sh repository page imports from the GitHub repository it names"
	);
	refused(
		import_skill(&owner, json!({"url":"https://skills.sh/acme/skills/twice"})).await,
		"registry Skill has an invalid file path",
	);
	refused(
		import_skill(
			&owner,
			json!({"url":"https://skills.sh/acme/skills/headless"}),
		)
		.await,
		"registry Skill has no SKILL.md",
	);
	refused(
		import_skill(
			&owner,
			json!({"url":"https://skills.sh/acme/skills/alpha","skill_path":"other/SKILL.md"}),
		)
		.await,
		"selected Skill does not match this registry page",
	);
	let before = github.requested().len();
	refused(
		import_skill(&owner, json!({"url":"https://skills.sh/p/pack"})).await,
		"skills.sh pack URLs are not supported yet",
	);
	refused(
		import_skill(
			&owner,
			json!({"url":"https://skills.sh/acme/skills/alpha?x=1"}),
		)
		.await,
		"use a public https://skills.sh/owner/repo/skill URL",
	);
	assert_eq!(
		github.requested().len(),
		before,
		"a refused page URL is never fetched"
	);
}

#[rstest]
#[tokio::test]
async fn a_skill_import_refuses_hidden_private_oversized_and_misaimed_sources(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let fixture = endpoint.await;
	let (owner, reader) = tenant(&fixture).await;
	let github = GitHub::start().await;
	let skill = Repo::public().file("SKILL.md", SKILL);
	github.repo(
		"acme",
		"hidden",
		Repo {
			hidden: true,
			..skill.clone()
		},
	);
	github.repo(
		"acme",
		"private",
		Repo {
			private: true,
			..skill.clone()
		},
	);
	github.repo(
		"acme",
		"badsha",
		Repo {
			sha_body: Some("not-a-sha".into()),
			..skill.clone()
		},
	);
	github.repo(
		"acme",
		"truncated",
		Repo {
			truncated: true,
			..skill.clone()
		},
	);
	github.repo("acme", "empty", Repo::public().file("README.md", "none"));
	let mut crowded = Repo::public().file("SKILL.md", SKILL);
	for index in 0..64 {
		crowded = crowded.file(&format!("references/{index}.md"), "x");
	}
	github.repo("acme", "crowded", crowded);
	github.repo(
		"acme",
		"large",
		Repo::public().file("SKILL.md", &"x".repeat(256_001)),
	);
	github.repo("acme", "blank", Repo::public().file("SKILL.md", "  \n"));
	github.repo("acme", "readme", skill.clone().file("README.md", "readme"));
	let url = |repo: &str| json!({"url":format!("https://github.com/acme/{repo}")});
	// Act + Assert: each refusal names its reason and stores nothing.
	refused(
		import_skill(&owner, url("hidden")).await,
		"public GitHub repository was not found",
	);
	assert_eq!(
		github.requested(),
		["/acme/hidden"],
		"a repository whose public page is missing is not read through the API"
	);
	refused(
		import_skill(&owner, url("private")).await,
		"only public GitHub repositories are supported",
	);
	refused(
		import_skill(&owner, url("badsha")).await,
		"invalid GitHub commit SHA response",
	);
	refused(
		import_skill(&owner, url("truncated")).await,
		"GitHub tree is truncated",
	);
	refused(
		import_skill(&owner, url("empty")).await,
		"no SKILL.md found at this GitHub URL",
	);
	refused(
		import_skill(&owner, url("crowded")).await,
		"Skill contains more than 64 files",
	);
	refused(
		import_skill(&owner, url("large")).await,
		"Skill exceeds the import size limit",
	);
	refused(
		import_skill(&owner, url("blank")).await,
		"Skill instructions are empty",
	);
	refused(
		import_skill(&owner, url("missing")).await,
		"public GitHub repository was not found",
	);
	refused(
		import_skill(
			&owner,
			json!({"url":"https://github.com/acme/readme/tree/release/skills"}),
		)
		.await,
		"GitHub reference was not found",
	);
	refused(
		import_skill(
			&owner,
			json!({"url":"https://github.com/acme/readme/blob/main/README.md"}),
		)
		.await,
		"GitHub blob URL must point to SKILL.md",
	);
	let before = github.requested().len();
	for (request, reason) in [
		(
			json!({"url":"https://gitlab.com/acme/skills"}),
			"use a GitHub or skills.sh Skill URL",
		),
		(
			json!({"url":"https://github.com/acme/skills?tab=readme"}),
			"only public github.com HTTPS URLs are supported",
		),
		(
			json!({"url":"https://github.com/acme"}),
			"GitHub URL must identify an owner and repository",
		),
		(
			json!({"url":"https://github.com/acme/skills/pulls/1"}),
			"use a repository, tree, or SKILL.md blob URL",
		),
		(
			json!({"url":"https://raw.githubusercontent.com/acme/skills/main/README.md"}),
			"GitHub raw URL must point to SKILL.md",
		),
	] {
		refused(import_skill(&owner, request).await, reason);
	}
	assert_eq!(
		github.requested().len(),
		before,
		"a URL refused by its shape never reaches the network"
	);
	let (status, body) = import_skill(&reader, url("readme")).await;
	assert_eq!(
		status, 403,
		"importing serves registration, so it needs registry.create: {body}"
	);
	assert_eq!(
		github.requested().len(),
		before,
		"authorization is decided before any request"
	);
}

/// The copy's `plugin.json` and an `mcp.json` naming one remote server.
fn plugin(repo: Repo, root: &str, name: &str) -> Repo {
	let prefix = if root.is_empty() {
		String::new()
	} else {
		format!("{root}/")
	};
	repo.file(
		&format!("{prefix}plugin.json"),
		&json!({"$schema":PLUGIN_SCHEMA,"name":name,"version":"1.0.0"}).to_string(),
	)
	.file(
		&format!("{prefix}mcp.json"),
		&json!({"$schema":MCP_SCHEMA,"mcpServers":{"docs":{"type":"streamable-http","url":"https://mcp.example.com/mcp"}}}).to_string(),
	)
}

#[rstest]
#[tokio::test]
async fn an_agent_plugin_copy_is_stored_once_with_its_links_resolved_and_forbidden_entries_denied(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange: a root plugin with an in-root symlink, an escaping symlink and a submodule.
	let fixture = endpoint.await;
	let (owner, _) = tenant(&fixture).await;
	let github = GitHub::start().await;
	github.repo(
		"acme",
		"plugin",
		plugin(Repo::public(), "", "acme-docs")
			.file("docs/guide.md", "Guide")
			.special("guide-link.md", "docs/guide.md", "120000")
			.special("escape.md", "../../outside.md", "120000")
			.special("vendor/lib", "", "160000"),
	);
	let request = json!({"url":"https://github.com/acme/plugin"});
	// Act
	let (status, body) = import_plugin(&owner, request.clone()).await;
	let downloads = github.downloads();
	let (again_status, again) = import_plugin(&owner, request).await;
	// Assert
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["plugins"], json!([""]));
	let reference = &body["selected"]["reference"];
	assert_eq!(reference["name"], "acme-docs");
	assert_eq!(
		reference["source"],
		format!("https://github.com/acme/plugin/tree/{SHA}"),
		"the copy records the commit it was fetched at"
	);
	assert!(reference["servers"]["docs"].is_object(), "{reference}");
	assert_eq!(
		body["selected"]["denied"],
		json!(["escape.md", "vendor/lib"]),
		"a link out of the plugin root and a submodule are left out and named"
	);
	assert!(
		!downloads.iter().any(|url| url.ends_with("/vendor/lib")),
		"a submodule is never downloaded: {downloads:?}"
	);
	assert_eq!(again_status, 200, "{again}");
	assert_eq!(
		again["selected"]["reference"]["digest"],
		reference["digest"]
	);
	assert_eq!(
		copies(&fixture).await,
		1,
		"the same tree is kept as one immutable copy"
	);
}

#[rstest]
#[tokio::test]
async fn several_agent_plugins_are_offered_for_a_choice_before_anything_is_stored(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let fixture = endpoint.await;
	let (owner, _) = tenant(&fixture).await;
	let github = GitHub::start().await;
	let repo = plugin(Repo::public(), "plugins/a", "plugin-a");
	let repo = plugin(repo, "plugins/b", "plugin-b");
	let repo = plugin(repo, "node_modules/x", "vendored");
	github.repo("acme", "many", repo);
	let url = "https://github.com/acme/many";
	// Act
	let (listed_status, listed) = import_plugin(&owner, json!({"url":url})).await;
	let downloads_after_listing = github.downloads().len();
	let copies_after_listing = copies(&fixture).await;
	let (chosen_status, chosen) =
		import_plugin(&owner, json!({"url":url,"plugin_path":"plugins/b/"})).await;
	let missing = import_plugin(&owner, json!({"url":url,"plugin_path":"plugins/z"})).await;
	let (blob_status, blob) = import_plugin(
		&owner,
		json!({"url":"https://github.com/acme/many/blob/main/plugins/a/plugin.json"}),
	)
	.await;
	// Assert
	assert_eq!(listed_status, 200, "{listed}");
	assert_eq!(
		listed,
		json!({"plugins":["plugins/a","plugins/b"],"selected":null}),
		"a plugin under node_modules is never offered"
	);
	assert_eq!(downloads_after_listing, 0);
	assert_eq!(copies_after_listing, 0);
	assert_eq!(chosen_status, 200, "{chosen}");
	assert_eq!(chosen["plugins"], json!(["plugins/b"]));
	assert_eq!(
		chosen["selected"]["reference"]["source"],
		format!("https://github.com/acme/many/tree/{SHA}/plugins/b")
	);
	refused(missing, "AGENT_PLUGIN_NOT_FOUND: plugins/z");
	assert_eq!(blob_status, 200, "{blob}");
	assert_eq!(blob["selected"]["reference"]["name"], "plugin-a");
	assert_eq!(copies(&fixture).await, 2);
}

#[rstest]
#[tokio::test]
async fn an_agent_plugin_import_refuses_other_hosts_oversized_packages_and_invalid_manifests(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let fixture = endpoint.await;
	let (owner, reader) = tenant(&fixture).await;
	let github = GitHub::start().await;
	github.repo(
		"acme",
		"heavy",
		plugin(Repo::public(), "", "heavy").announced("data.bin", "x", 9 * 1024 * 1024),
	);
	github.repo(
		"acme",
		"broken",
		Repo::public().file("plugin.json", "{\"name\":42}"),
	);
	github.repo("acme", "bare", Repo::public().file("README.md", "none"));
	github.repo("acme", "docs", plugin(Repo::public(), "", "docs"));
	// Act + Assert
	refused(
		import_plugin(&owner, json!({"url":"https://github.com/acme/heavy"})).await,
		"AGENT_PLUGIN_PACKAGE_LIMIT",
	);
	assert!(
		github.downloads().is_empty(),
		"announced sizes are checked before the first download"
	);
	let (status, body) =
		import_plugin(&owner, json!({"url":"https://github.com/acme/broken"})).await;
	assert_eq!(status, 400, "{body}");
	assert!(
		body["error"].as_str().unwrap().contains("AGENT_PLUGIN"),
		"{body}"
	);
	refused(
		import_plugin(&owner, json!({"url":"https://github.com/acme/bare"})).await,
		"AGENT_PLUGIN_NOT_FOUND",
	);
	refused(
		import_plugin(
			&owner,
			json!({"url":"https://github.com/acme/docs/tree/main/missing"}),
		)
		.await,
		"AGENT_PLUGIN_NOT_FOUND: missing",
	);
	refused(
		import_plugin(
			&owner,
			json!({"url":"https://github.com/acme/docs/blob/main/README.md"}),
		)
		.await,
		"a blob URL must point to plugin.json",
	);
	assert_eq!(copies(&fixture).await, 0);
	let before = github.requested().len();
	refused(
		import_plugin(&owner, json!({"url":"https://gitlab.com/acme/docs"})).await,
		"AGENT_PLUGIN_SOURCE",
	);
	let (status, body) =
		import_plugin(&reader, json!({"url":"https://github.com/acme/docs"})).await;
	assert_eq!(
		status, 403,
		"a copy only serves Agent definitions, so it needs registry.create: {body}"
	);
	assert_eq!(
		github.requested().len(),
		before,
		"neither another host nor an unauthorized caller reaches the network"
	);
	assert_eq!(copies(&fixture).await, 0);
}
