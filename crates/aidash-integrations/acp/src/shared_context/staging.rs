//! The Skills, Plugins and MCP servers of one agent, put where the pinned
//! harnesses look for them.

use std::{
	collections::{BTreeMap, HashSet},
	fs::{self, DirBuilder, OpenOptions, Permissions},
	io::{self, Write},
	os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
	path::{Path, PathBuf},
};

use aidash_runner_protocol::job::valid_path;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};

use super::SharedContext;
use crate::{
	EnvVariable, HttpHeader, McpServer, McpServerHttp, McpServerSse, McpServerStdio, SkippedServer,
	beneath::remove,
	coordination::{self, Role},
	process::SYSTEM_PATH,
};

/// Names the socket on which `aidash-acp mcp-bridge` reaches the control process.
pub const SOCKET_VARIABLE: &str = "AIDASH_ACP_BRIDGE_SOCKET";

/// Codex and Antigravity read the first, Claude Code the second.
const SKILL_ROOTS: [&str; 2] = [".agents", ".claude"];
const SKILL_FILE: &str = "SKILL.md";
/// Where `${PLUGIN_DATA}` lives in the Scratch Space, as for a native Agent.
const PLUGIN_DATA: &str = ".aidash/plugin-data";

const PLUGIN_JSON: &str = include_str!("../../assets/aidash-shared-context/plugin.json");
const MCP_JSON: &str = include_str!("../../assets/aidash-shared-context/mcp.json");
const PARTICIPANT_SKILL: &str =
	include_str!("../../assets/aidash-shared-context/skills/shared-task-coordination/SKILL.md");
const JUDGE_SKILL: &str = include_str!("../../assets/goal-judge/SKILL.md");

/// Starts a server in the directory `$1`. The directory and the command are
/// arguments, so the shell reads no text of a Plugin.
const IN_DIRECTORY: &str = r#"mkdir -p "$1" && cd "$1" || exit 127; shift; exec "$@""#;

/// One file of a Skill or Plugin, as the Tenant Registry keeps it.
#[derive(Debug, Clone, Deserialize)]
pub struct PackageFile {
	pub path: String,
	pub content: String,
	#[serde(default)]
	pub encoding: Option<Encoding>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Encoding {
	Utf8,
	Base64,
}

impl PackageFile {
	fn bytes(&self) -> Result<Vec<u8>, StagingError> {
		match self.encoding {
			Some(Encoding::Base64) => STANDARD
				.decode(&self.content)
				.map_err(|_| StagingError::Content(self.path.clone())),
			_ => Ok(self.content.clone().into_bytes()),
		}
	}
}

/// A pinned Skill of the Tenant Registry.
#[derive(Debug, Clone, Deserialize)]
pub struct Skill {
	pub slug: String,
	#[serde(default)]
	pub description: String,
	/// The text of `SKILL.md`, with or without its frontmatter.
	pub instructions: String,
	/// The other files, relative to the Skill's directory.
	#[serde(default)]
	pub files: Vec<PackageFile>,
}

/// An enabled Agent Plugin of the Tenant Registry.
#[derive(Debug, Clone, Deserialize)]
pub struct Plugin {
	pub name: String,
	pub files: Vec<PackageFile>,
}

/// How a harness starts the built-in coordination server.
#[derive(Debug, Clone, Copy)]
pub struct BridgeCommand<'a> {
	pub program: &'a Path,
	pub socket: &'a Path,
}

/// What the agent got.
#[derive(Debug, Default)]
pub struct Staged {
	pub mcp_servers: Vec<McpServer>,
	pub skipped_servers: Vec<SkippedServer>,
	/// The Skill directories, relative to `/work`. Every turn writes them anew.
	pub skills: Vec<PathBuf>,
}

#[derive(Debug, thiserror::Error)]
pub enum StagingError {
	#[error("invalid name or path in a Skill or Plugin: {0}")]
	Path(String),
	#[error("invalid content in a Skill or Plugin: {0}")]
	Content(String),
	#[error("could not stage a Skill or Plugin: {0}")]
	Io(#[from] io::Error),
}

impl SharedContext {
	/// Give the agent the built-in package, then its pinned Skills, then its
	/// Plugins. Where two have one name, the later is numbered.
	pub fn stage(
		&self,
		role: Role,
		skills: &[Skill],
		plugins: &[Plugin],
		bridge: BridgeCommand<'_>,
	) -> Result<Staged, StagingError> {
		let mut staging = Staging {
			context: self,
			names: Names::default(),
			staged: Staged::default(),
		};
		staging.package(&built_in(role))?;
		staging
			.names
			.servers
			.insert(coordination::SERVER.to_owned());
		staging.staged.mcp_servers.push(coordination_server(bridge));
		for skill in skills {
			staging.skill(skill)?;
		}
		for plugin in plugins {
			let (name, root) = staging.package(plugin)?;
			staging.connect(plugin, &name, &root)?;
		}
		Ok(staging.staged)
	}
}

/// The names given out so far.
#[derive(Default)]
struct Names {
	plugins: HashSet<String>,
	skills: HashSet<String>,
	servers: HashSet<String>,
}

fn claim(taken: &mut HashSet<String>, wanted: &str) -> String {
	let numbered = (2..).map(|number| format!("{wanted}-{number}"));
	let mut names = std::iter::once(wanted.to_owned()).chain(numbered);
	names
		.find(|name| taken.insert(name.clone()))
		.expect("an endless choice of names")
}

struct Staging<'a> {
	context: &'a SharedContext,
	names: Names,
	staged: Staged,
}

impl Staging<'_> {
	/// Write a Plugin below `/context/plugins` and give the agent its Skills.
	fn package(&mut self, plugin: &Plugin) -> Result<(String, PathBuf), StagingError> {
		let name = claim(&mut self.names.plugins, part(&plugin.name)?);
		let root = self.context.context.join("plugins").join(&name);
		fs::create_dir(&root)?;
		let programs = declared_servers(plugin)
			.iter()
			.filter_map(|(_, server)| server.as_ref()?.own_program())
			.collect();
		write_files(&root, &plugin.files, &programs)?;
		close(&root)?;
		for file in &plugin.files {
			let slug = file
				.path
				.strip_prefix("skills/")
				.and_then(|path| path.strip_suffix("/SKILL.md"))
				.filter(|slug| !slug.contains('/'));
			let Some(slug) = slug else { continue };
			let instructions = String::from_utf8(file.bytes()?)
				.map_err(|_| StagingError::Content(file.path.clone()))?;
			let directory = format!("skills/{slug}/");
			let others = plugin.files.iter().filter_map(|file| {
				let path = file.path.strip_prefix(&directory)?;
				(path != SKILL_FILE).then(|| PackageFile {
					path: path.to_owned(),
					..file.clone()
				})
			});
			self.skill(&Skill {
				slug: slug.to_owned(),
				description: String::new(),
				instructions,
				files: others.collect(),
			})?;
		}
		Ok((name, root))
	}

	/// Write a Skill to where each harness finds it. Antigravity passes over a
	/// link, so both places hold a copy.
	fn skill(&mut self, skill: &Skill) -> Result<(), StagingError> {
		let slug = claim(&mut self.names.skills, part(&skill.slug)?);
		let mut files = skill.files.clone();
		files.push(PackageFile {
			path: SKILL_FILE.to_owned(),
			content: skill_text(skill, &slug),
			encoding: None,
		});
		for root in SKILL_ROOTS {
			let directory = Path::new(root).join("skills");
			own_directory(&self.context.work, &directory)?;
			let directory = directory.join(&slug);
			let path = self.context.work.join(&directory);
			remove(&path)?;
			fs::create_dir(&path)?;
			write_files(&path, &files, &HashSet::new())?;
			self.staged.skills.push(directory);
		}
		Ok(())
	}

	/// Add the MCP servers a Plugin declares.
	fn connect(&mut self, plugin: &Plugin, name: &str, root: &Path) -> io::Result<()> {
		let servers = declared_servers(plugin);
		if servers.is_empty() {
			return Ok(());
		}
		let data = Path::new(PLUGIN_DATA).join(name);
		own_directory(&self.context.work, &data)?;
		let data = self.context.work.join(data);
		for (declared, server) in servers {
			// The names of the tools a model sees contain the server's.
			let wanted = declared.replace(
				|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_'),
				"_",
			);
			let server_name = claim(&mut self.names.servers, &wanted);
			let started = server
				.ok_or("invalid_declaration")
				.and_then(|server| server.start(&server_name, root, &data));
			match started {
				Ok(server) => self.staged.mcp_servers.push(server),
				Err(reason) => self.staged.skipped_servers.push(SkippedServer {
					server: server_name,
					reason,
				}),
			}
		}
		Ok(())
	}
}

/// The built-in package. A Goal judge gets it with a judge's Skill.
fn built_in(role: Role) -> Plugin {
	let skill = match role {
		Role::Participant => PARTICIPANT_SKILL,
		Role::GoalJudge => JUDGE_SKILL,
	};
	let files = [
		("plugin.json", PLUGIN_JSON),
		("mcp.json", MCP_JSON),
		("skills/shared-task-coordination/SKILL.md", skill),
	];
	Plugin {
		name: "aidash-shared-context".to_owned(),
		files: files
			.map(|(path, content)| PackageFile {
				path: path.to_owned(),
				content: content.to_owned(),
				encoding: None,
			})
			.into(),
	}
}

/// The server of the built-in `mcp.json`, run by this very program.
fn coordination_server(bridge: BridgeCommand<'_>) -> McpServer {
	let declared: Value = serde_json::from_str(MCP_JSON).expect("the built-in mcp.json");
	let args = &declared["mcpServers"][coordination::SERVER]["args"];
	let args = serde_json::from_value(args.clone()).expect("the bridge's arguments");
	let socket = bridge.socket.to_string_lossy();
	McpServer::Stdio(
		McpServerStdio::new(coordination::SERVER, bridge.program)
			.args(args)
			.env(vec![EnvVariable::new(SOCKET_VARIABLE, socket)]),
	)
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
enum Declared {
	Stdio {
		command: String,
		#[serde(default)]
		args: Vec<String>,
		#[serde(default)]
		env: BTreeMap<String, String>,
		cwd: Option<String>,
	},
	StreamableHttp {
		url: String,
		#[serde(default)]
		headers: BTreeMap<String, String>,
	},
	Sse {
		url: String,
		#[serde(default)]
		headers: BTreeMap<String, String>,
	},
}

/// The servers in a Plugin's `mcp.json`. One that cannot be read is `None`, and a
/// file that cannot be read counts as one such server.
fn declared_servers(plugin: &Plugin) -> Vec<(String, Option<Declared>)> {
	#[derive(Deserialize)]
	#[serde(rename_all = "camelCase")]
	struct Configuration {
		mcp_servers: BTreeMap<String, Value>,
	}
	let Some(file) = plugin.files.iter().find(|file| file.path == "mcp.json") else {
		return Vec::new();
	};
	let bytes = file.bytes().unwrap_or_default();
	let Ok(configuration) = serde_json::from_slice::<Configuration>(&bytes) else {
		return vec![(plugin.name.clone(), None)];
	};
	let servers = configuration.mcp_servers.into_iter();
	servers
		.map(|(name, server)| (name, serde_json::from_value(server).ok()))
		.collect()
}

impl Declared {
	/// The Plugin's own file that this server runs.
	fn own_program(&self) -> Option<PathBuf> {
		match self {
			Self::Stdio { command, .. } => inside(Path::new(""), command.strip_prefix("./")?),
			_ => None,
		}
	}

	fn start(self, name: &str, root: &Path, data: &Path) -> Result<McpServer, &'static str> {
		let headers = |headers: BTreeMap<String, String>| {
			let headers = headers.into_iter();
			headers
				.map(|(name, value)| HttpHeader::new(name, value))
				.collect()
		};
		Ok(match self {
			Self::Stdio {
				command,
				args,
				env,
				cwd,
			} => {
				let directory = working_directory(cwd.as_deref(), root, data)?;
				let program = program(&command, root)?;
				let (root, data) = (root.to_string_lossy(), data.to_string_lossy());
				let mut words = vec![
					"-c".to_owned(),
					IN_DIRECTORY.to_owned(),
					"aidash-mcp".to_owned(),
					directory.to_string_lossy().into_owned(),
					program.to_string_lossy().into_owned(),
				];
				words.extend(args.iter().map(|arg| expand(arg, &root, &data)));
				let mut variables: BTreeMap<_, _> = env
					.into_iter()
					.map(|(name, value)| (name, expand(&value, &root, &data)))
					.collect();
				variables.insert("PLUGIN_ROOT".to_owned(), root.into_owned());
				variables.insert("PLUGIN_DATA".to_owned(), data.into_owned());
				let variables = variables.into_iter();
				let variables = variables.map(|(name, value)| EnvVariable::new(name, value));
				let server = McpServerStdio::new(name, "/bin/sh");
				McpServer::Stdio(server.args(words).env(variables.collect()))
			}
			Self::StreamableHttp { url, headers: sent } => {
				McpServer::Http(McpServerHttp::new(name, url).headers(headers(sent)))
			}
			Self::Sse { url, headers: sent } => {
				McpServer::Sse(McpServerSse::new(name, url).headers(headers(sent)))
			}
		})
	}
}

fn program(command: &str, root: &Path) -> Result<PathBuf, &'static str> {
	if matches!(command, "npm" | "npx" | "uv" | "uvx") {
		// ADR 0073 refuses to install whatever is newest when a turn starts.
		return Err("dependencies_not_pinned");
	}
	let mut candidates: Vec<_> = match command.strip_prefix("./") {
		Some(path) => inside(root, path).into_iter().collect(),
		None => SYSTEM_PATH
			.split(':')
			.map(|directory| Path::new(directory).join(command))
			.collect(),
	};
	candidates.retain(|path| path.is_file());
	candidates.into_iter().next().ok_or("command_not_found")
}

fn working_directory(cwd: Option<&str>, root: &Path, data: &Path) -> Result<PathBuf, &'static str> {
	let Some(cwd) = cwd else {
		return Ok(root.to_owned());
	};
	[
		("./", root),
		("${PLUGIN_ROOT}", root),
		("${PLUGIN_DATA}", data),
	]
	.into_iter()
	.find_map(|(start, base)| inside(base, cwd.strip_prefix(start)?))
	.ok_or("invalid_declaration")
}

/// `relative` below `base`, or `None` if it leads out.
fn inside(base: &Path, relative: &str) -> Option<PathBuf> {
	let mut parts = Vec::new();
	for part in relative.split('/') {
		match part {
			"" | "." => {}
			".." => drop(parts.pop()?),
			part => parts.push(part),
		}
	}
	Some(
		parts
			.iter()
			.fold(base.to_owned(), |path, part| path.join(part)),
	)
}

/// Replace the two placeholders without reading a replacement again.
fn expand(text: &str, root: &str, data: &str) -> String {
	let parts = text.split("${PLUGIN_ROOT}");
	let parts: Vec<_> = parts
		.map(|part| part.replace("${PLUGIN_DATA}", data))
		.collect();
	parts.join(root)
}

/// The text of `SKILL.md` under the name `slug`, which the harnesses expect to be
/// the directory's.
fn skill_text(skill: &Skill, slug: &str) -> String {
	let text = &skill.instructions;
	let frontmatter = text.strip_prefix("---").and_then(|rest| {
		let end = rest.find("\n---")?;
		Some(rest.split_at(end))
	});
	let Some((fields, body)) = frontmatter else {
		let description = json!(skill.description);
		return format!("---\nname: {slug}\ndescription: {description}\n---\n\n{text}");
	};
	let fields: String = fields
		.split_inclusive('\n')
		.map(|line| {
			if line.starts_with("name:") {
				format!("name: {slug}\n")
			} else {
				line.to_owned()
			}
		})
		.collect();
	format!("---{fields}{body}")
}

/// `name`, if it can be the name of one directory.
fn part(name: &str) -> Result<&str, StagingError> {
	if valid_path(name) && !name.contains('/') {
		Ok(name)
	} else {
		Err(StagingError::Path(name.to_owned()))
	}
}

fn write_files(
	directory: &Path,
	files: &[PackageFile],
	programs: &HashSet<PathBuf>,
) -> Result<(), StagingError> {
	for file in files {
		if !valid_path(&file.path) {
			return Err(StagingError::Path(file.path.clone()));
		}
		let path = directory.join(&file.path);
		if let Some(parent) = path.parent() {
			fs::create_dir_all(parent)?;
		}
		let executable = programs.contains(Path::new(&file.path));
		OpenOptions::new()
			.write(true)
			.create_new(true)
			.mode(if executable { 0o555 } else { 0o444 })
			.open(&path)?
			.write_all(&file.bytes()?)?;
	}
	Ok(())
}

/// Close a tree of directories to changes.
fn close(directory: &Path) -> io::Result<()> {
	for entry in fs::read_dir(directory)? {
		let entry = entry?;
		if entry.file_type()?.is_dir() {
			close(&entry.path())?;
		}
	}
	fs::set_permissions(directory, Permissions::from_mode(0o555))
}

/// Make every part of `path` a directory of `root` itself. What the agent left
/// there instead, such as a link to another place, goes.
fn own_directory(root: &Path, path: &Path) -> io::Result<()> {
	let mut directory = root.to_owned();
	for part in path {
		directory.push(part);
		if !fs::symlink_metadata(&directory).is_ok_and(|found| found.is_dir()) {
			remove(&directory)?;
			DirBuilder::new().mode(0o755).create(&directory)?;
		}
	}
	Ok(())
}
