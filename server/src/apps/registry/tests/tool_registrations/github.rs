//! A GitHub-like fake on an msw worker: the visibility page, the repository, commit and Git
//! tree REST endpoints, raw file downloads and the skills.sh snapshot endpoint, all on one
//! loopback origin. `aidash_integrations::skill_import::test_support` routes every public
//! import host there; Tenants still submit `https://github.com/...` URLs.
//!
//! The fake never answers 401, 403 or 429 on an API path: those make the importer retry
//! through the real `gh` CLI against github.com.
use reinhardt_test::msw::{MockResponse, MockServiceWorker, UrlMatcher, rest};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

/// The commit every reference of a fake repository resolves to.
pub const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

/// One file of a repository: its contents and Git mode (`100644`, `120000` for a symlink,
/// `160000` for a submodule).
#[derive(Clone)]
pub struct Blob {
	pub contents: String,
	pub mode: &'static str,
	/// The size the tree announces; the contents' length unless overridden.
	pub size: Option<u64>,
}

#[derive(Clone, Default)]
pub struct Repo {
	/// Whether the anonymous web page answers 200.
	pub hidden: bool,
	/// What the REST API says about visibility.
	pub private: bool,
	pub default_branch: String,
	/// References that resolve to [`SHA`].
	pub references: BTreeSet<String>,
	/// The body of the SHA media type answer, when it is not [`SHA`].
	pub sha_body: Option<String>,
	/// Tree ids whose answer claims GitHub truncated it.
	pub truncated: bool,
	pub files: BTreeMap<String, Blob>,
}

impl Repo {
	pub fn public() -> Self {
		Self {
			default_branch: "main".into(),
			references: ["main".to_owned()].into(),
			..Self::default()
		}
	}
	pub fn file(mut self, path: &str, contents: &str) -> Self {
		self.files.insert(
			path.into(),
			Blob {
				contents: contents.into(),
				mode: "100644",
				size: None,
			},
		);
		self
	}
	pub fn special(mut self, path: &str, contents: &str, mode: &'static str) -> Self {
		self.files.insert(
			path.into(),
			Blob {
				contents: contents.into(),
				mode,
				size: None,
			},
		);
		self
	}
	/// A file whose tree entry announces `size` bytes.
	pub fn announced(mut self, path: &str, contents: &str, size: u64) -> Self {
		self.files.insert(
			path.into(),
			Blob {
				contents: contents.into(),
				mode: "100644",
				size: Some(size),
			},
		);
		self
	}

	/// The tree id of `directory`; the root is the empty path.
	fn tree_id(directory: &str) -> String {
		format!("tree-{}", directory.replace('/', "~"))
	}

	/// Every directory of the repository, the root included.
	fn directories(&self) -> BTreeSet<String> {
		let mut directories = BTreeSet::from([String::new()]);
		for path in self.files.keys() {
			let mut parts: Vec<&str> = path.split('/').collect();
			parts.pop();
			while !parts.is_empty() {
				directories.insert(parts.join("/"));
				parts.pop();
			}
		}
		directories
	}

	/// The Git tree answer for `directory`, its entries relative to it.
	fn tree(&self, directory: &str, recursive: bool) -> Value {
		let prefix = if directory.is_empty() {
			String::new()
		} else {
			format!("{directory}/")
		};
		let mut entries = Vec::new();
		for sub in self.directories() {
			let Some(relative) = sub.strip_prefix(&prefix) else {
				continue;
			};
			if sub.is_empty() || sub == directory || (!recursive && relative.contains('/')) {
				continue;
			}
			entries.push(
				json!({"path":relative,"type":"tree","sha":Self::tree_id(&sub),"mode":"040000"}),
			);
		}
		for (path, blob) in &self.files {
			let Some(relative) = path.strip_prefix(&prefix) else {
				continue;
			};
			if !recursive && relative.contains('/') {
				continue;
			}
			let kind = if blob.mode == "160000" {
				"commit"
			} else {
				"blob"
			};
			entries.push(
				json!({"path":relative,"type":kind,"sha":format!("blob-{path}"),"mode":blob.mode,
				"size":blob.size.unwrap_or(blob.contents.len() as u64)}),
			);
		}
		json!({"sha":Self::tree_id(directory),"truncated":self.truncated,"tree":entries})
	}

	fn directory_of(&self, tree: &str) -> Option<String> {
		self.directories()
			.into_iter()
			.find(|directory| Self::tree_id(directory) == tree)
	}
}

/// The fake and the lock that keeps the process-wide import route to one test at a time.
pub struct GitHub {
	pub worker: MockServiceWorker,
	repos: Arc<Mutex<BTreeMap<(String, String), Repo>>>,
	snapshots: Arc<Mutex<BTreeMap<String, Value>>>,
	_route: tokio::sync::MutexGuard<'static, ()>,
}

static ROUTE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

impl GitHub {
	pub async fn start() -> Self {
		let route = ROUTE.lock().await;
		let worker = MockServiceWorker::new();
		let repos: Arc<Mutex<BTreeMap<(String, String), Repo>>> = Arc::default();
		let snapshots: Arc<Mutex<BTreeMap<String, Value>>> = Arc::default();
		let (served, skills) = (repos.clone(), snapshots.clone());
		worker.handle(
			rest::get(UrlMatcher::regex("^/.*$")).respond_with(move |request| {
				let (path, query) = request
					.url
					.split_once('?')
					.unwrap_or((request.url.as_str(), ""));
				let parts: Vec<String> = path
					.split('/')
					.filter(|part| !part.is_empty())
					.map(|part| part.replace("%2F", "/"))
					.collect();
				let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
				respond(
					&served.lock().unwrap(),
					&skills.lock().unwrap(),
					&parts,
					query,
				)
			}),
		);
		worker.start().await;
		aidash_integrations::skill_import::test_support::route_public_sources(Some(
			reqwest::Url::parse(&format!("{}/", worker.url())).unwrap(),
		));
		Self {
			worker,
			repos,
			snapshots,
			_route: route,
		}
	}

	pub fn repo(&self, owner: &str, name: &str, repo: Repo) {
		self.repos
			.lock()
			.unwrap()
			.insert((owner.into(), name.into()), repo);
	}

	/// A skills.sh snapshot answer for `owner/repo/skill`.
	pub fn snapshot(&self, page: &str, snapshot: Value) {
		self.snapshots.lock().unwrap().insert(page.into(), snapshot);
	}

	/// The paths requested so far, in order.
	pub fn requested(&self) -> Vec<String> {
		self.worker
			.all_calls()
			.into_iter()
			.map(|call| call.url)
			.collect()
	}

	/// Raw file downloads so far.
	pub fn downloads(&self) -> Vec<String> {
		self.requested()
			.into_iter()
			.filter(|url| url.contains(&format!("/{SHA}/")))
			.collect()
	}
}

impl Drop for GitHub {
	fn drop(&mut self) {
		aidash_integrations::skill_import::test_support::route_public_sources(None);
	}
}

fn not_found() -> MockResponse {
	MockResponse::json(json!({"message":"Not Found"})).with_status(404)
}

fn respond(
	repos: &BTreeMap<(String, String), Repo>,
	snapshots: &BTreeMap<String, Value>,
	parts: &[&str],
	query: &str,
) -> MockResponse {
	if let ["api", "download", owner, repo, skill] = parts {
		return snapshots
			.get(&format!("{owner}/{repo}/{skill}"))
			.map_or_else(not_found, |snapshot| MockResponse::json(snapshot.clone()));
	}
	if parts.first() == Some(&"repos") {
		let Some(repo) = parts
			.get(1..3)
			.and_then(|key| repos.get(&(key[0].to_owned(), key[1].to_owned())))
		else {
			return not_found();
		};
		return match &parts[3..] {
			[] => MockResponse::json(
				json!({"default_branch":repo.default_branch,"private":repo.private}),
			),
			["commits", reference @ ..] => {
				if repo.references.contains(&reference.join("/")) {
					MockResponse::text(repo.sha_body.clone().unwrap_or_else(|| SHA.into()))
				} else {
					MockResponse::json(json!({"message":"No commit found","status":"422"}))
						.with_status(422)
				}
			}
			["git", "commits", sha] if *sha == SHA => {
				MockResponse::json(json!({"sha":SHA,"tree":{"sha":Repo::tree_id("")}}))
			}
			["git", "trees", tree] => repo.directory_of(tree).map_or_else(not_found, |directory| {
				MockResponse::json(repo.tree(&directory, query.contains("recursive=1")))
			}),
			_ => not_found(),
		};
	}
	let Some(repo) = parts
		.get(0..2)
		.and_then(|key| repos.get(&(key[0].to_owned(), key[1].to_owned())))
	else {
		return not_found();
	};
	match &parts[2..] {
		[] if repo.hidden => not_found(),
		[] => MockResponse::text("<html>public repository</html>"),
		[sha, path @ ..] if *sha == SHA => repo
			.files
			.get(&path.join("/"))
			.map_or_else(not_found, |blob| MockResponse::text(blob.contents.clone())),
		_ => not_found(),
	}
}
