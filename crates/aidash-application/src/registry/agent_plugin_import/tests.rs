use super::*;
use crate::{Error, ports::registry::FetchedPlugin};
use aidash_domain::agent_plugin::{Component, MCP_SCHEMA, Outcome, PLUGIN_SCHEMA};
use async_trait::async_trait;
use serde_json::json;
use std::sync::Mutex;

struct FakeSource {
	answer: Mutex<Option<Result<PluginFetch>>>,
	requests: Mutex<Vec<PluginImportRequest>>,
}

impl FakeSource {
	fn answering(answer: Result<PluginFetch>) -> Arc<Self> {
		Arc::new(Self {
			answer: Mutex::new(Some(answer)),
			requests: Mutex::new(Vec::new()),
		})
	}
}

#[async_trait]
impl AgentPluginSource for FakeSource {
	async fn fetch(&self, request: PluginImportRequest) -> Result<PluginFetch> {
		self.requests.lock().unwrap().push(request);
		self.answer
			.lock()
			.unwrap()
			.take()
			.expect("one fetch per source")
	}
}

fn request(plugin_path: Option<&str>) -> PluginImportRequest {
	PluginImportRequest {
		url: "https://github.com/acme/plugins".into(),
		plugin_path: plugin_path.map(str::to_owned),
	}
}

fn file(path: &str, content: &str) -> PluginFile {
	PluginFile {
		path: path.into(),
		bytes: content.as_bytes().to_vec(),
	}
}

fn manifest(name: &str) -> PluginFile {
	file(
		"plugin.json",
		&json!({"$schema": PLUGIN_SCHEMA, "name": name}).to_string(),
	)
}

fn fetched(files: Vec<PluginFile>) -> PluginFetch {
	PluginFetch::Fetched(FetchedPlugin {
		entitlement_expires_at:None,
		root: "plugins/review".into(),
		source: "https://github.com/acme/plugins/tree/0123456789012345678901234567890123456789/plugins/review".into(),
		files,
		denied: vec!["escape".into(), "vendor/lib".into()],
	})
}

#[tokio::test]
async fn a_valid_directory_is_loaded_and_its_provenance_passes_through() {
	let files = vec![
		manifest("review"),
		file(
			"mcp.json",
			&json!({"$schema": MCP_SCHEMA, "mcpServers": {"docs": {"type": "streamable-http", "url": "https://example.com/mcp"}}})
				.to_string(),
		),
		file(
			"skills/triage/SKILL.md",
			"---\nname: triage\ndescription: Sorts issues.\n---\n\nSort them.\n",
		),
	];
	let source = FakeSource::answering(Ok(fetched(files.clone())));
	let result = AgentPluginImport::new(source.clone())
		.import(request(Some("plugins/review")))
		.await
		.unwrap();
	let PluginImport::Loaded {
		source: provenance,
		root,
		denied,
		plugin,
		files: passed,
		..
	} = result
	else {
		panic!("a single plugin is loaded");
	};
	assert_eq!(
		provenance,
		"https://github.com/acme/plugins/tree/0123456789012345678901234567890123456789/plugins/review"
	);
	assert_eq!(root, "plugins/review");
	assert_eq!(denied, ["escape", "vendor/lib"]);
	assert_eq!(passed, files);
	assert_eq!(*plugin, agent_plugin::load(&files).unwrap());
	assert_eq!(plugin.manifest.name.as_str(), "review");
	assert_eq!(plugin.skills.len(), 1);
	assert_eq!(plugin.servers.len(), 1);
	assert_eq!(
		source.requests.lock().unwrap().as_slice(),
		[request(Some("plugins/review"))]
	);
}
