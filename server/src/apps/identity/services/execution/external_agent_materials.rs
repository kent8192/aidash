//! The files a direct External Agent seat starts with (ADR 0252 §3): attachments of
//! the messages it answers, what its Work Queue item declares as input, and what
//! the item's participants wrote so far.
use super::{conductor::teams, *};
use aidash_application::{
	capabilities::pod::files as scratch,
	external_agent::{ResolvedMaterial, resolve_material, scratch_material},
	ports::capabilities::{
		execution_pod::{FileManifestRequest, ManifestFile},
		files::FileScopePort as _,
		pod_operations::PodContext,
	},
};
use aidash_domain::{
	external_agent::Material, media::MediaSourceRef, registry::rules::validate_path,
	topology::QueueItemInputValue,
};
use std::collections::BTreeMap;

/// As many files as one job may carry.
const FILE_LIMIT: usize = 1024;

/// A file or folder of the Scratch Space whose files the seat gets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Root {
	path: String,
	/// The item declares this path as an input, so the seat never starts without it.
	/// The Item Output Folder may still be absent, and plain words name no file.
	required: bool,
}

/// What the database knows about the seat's files. The Scratch Space files below
/// `roots` are missing here: only the Runner can list them, and nobody waits for the
/// Runner while a transaction is open (ADR 0219).
pub(super) struct Plan {
	pub(super) materials: Vec<ResolvedMaterial>,
	pub(super) roots: Vec<Root>,
}

/// Resolve the files of the seat's messages and its item under the current authority.
pub(super) async fn plan(
	store: &Store,
	access: &mut Access,
	run: &Run,
	messages: &[Uuid],
) -> Result<Plan> {
	let metadata = run.metadata();
	let mut materials = Vec::new();
	let mut attached = BTreeMap::new();
	for message in messages {
		let thread = teams::recheck_input_message(access, run.id, run.thread_id, *message).await?;
		for (id, filename, digest) in attachments(access, thread, *message).await? {
			if attached.insert(id, filename).is_none() {
				let source = Material::Attachment {
					attachment_id: id,
					message_id: *message,
					expected_digest: digest,
				};
				let mut files = crate::bootstrap::file_scope(Some(store), access, Some(run));
				materials.push(resolve_material(&mut files, &metadata, source).await?);
			}
		}
	}
	let Some((inputs, output_dir)) = teams::seat_item(access, run).await? else {
		return Ok(Plan {
			materials,
			roots: Vec::new(),
		});
	};
	let mut roots = vec![Root {
		path: work_path(&output_dir)
			.ok_or_else(|| Error::Invalid("invalid Item Output Folder".into()))?,
		required: false,
	}];
	for input in &inputs {
		match input {
			// An input may be a path or plain words. Words name no file and stay in
			// the instruction, which the seat gets in full.
			QueueItemInputValue::Text(text) => roots.extend(input_root(text)),
			QueueItemInputValue::Media(MediaSourceRef::Drive { node, path }) => {
				let (_, entry) =
					crate::apps::drives::tools::seat_file(store, access, run, node, path).await?;
				let source = Material::Drive {
					node: node.clone(),
					path: path.clone(),
					expected_digest: entry.file.digest,
				};
				let mut files = crate::bootstrap::file_scope(Some(store), access, Some(run));
				materials.push(resolve_material(&mut files, &metadata, source).await?);
			}
			QueueItemInputValue::Media(MediaSourceRef::ThreadAttachment { filename })
				if attached.values().any(|name| name == filename) => {}
			// These belong to an Aidash Agent version or were not delivered to this
			// Run. Starting without a declared input would give a wrong result.
			QueueItemInputValue::Media(source) => {
				return Err(Error::Invalid(format!(
					"An External Agent seat cannot read the declared input {}",
					json!(source)
				)));
			}
		}
	}
	let mut files = crate::bootstrap::file_scope(Some(store), access, Some(run));
	let area = files.for_run(&metadata).await?;
	files.authorize(&area, "file.read").await?;
	Ok(Plan { materials, roots })
}

/// The Pod that lists the files of a plan with roots.
pub(super) async fn pod(store: &Store, access: &mut Access, run: &Run) -> Result<PodContext> {
	crate::bootstrap::file_scope(Some(store), access, Some(run))
		.pod(&run.metadata())
		.await?
		.ok_or_else(|| Error::Conflict("Scratch Space is unavailable".into()))
}

/// The current version of every Scratch Space file below `roots`. The caller holds
/// no transaction. Staging refuses a file that changes after this.
pub(super) async fn scratch_files(
	pod: &PodContext,
	roots: &[Root],
) -> aidash_application::Result<Vec<ResolvedMaterial>> {
	let mut found = BTreeMap::new();
	for root in roots {
		list(pod, &root.path, &mut found).await?;
		require(root, &found)?;
	}
	found.into_values().map(scratch_material).collect()
}

/// Refuse a declared input that names no file.
fn require(root: &Root, found: &BTreeMap<String, ManifestFile>) -> aidash_application::Result<()> {
	let present = found.keys().any(|path| {
		path.strip_prefix(&root.path)
			.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
	});
	if root.required && !present {
		return Err(aidash_application::Error::Invalid(format!(
			"The declared input /work/{} of this item is missing",
			root.path
		)));
	}
	Ok(())
}

async fn attachments(
	access: &mut Access,
	thread: Uuid,
	message: Uuid,
) -> Result<Vec<(Uuid, String, String)>> {
	use reinhardt::query::{Alias, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query};
	let rows = crate::database::native::query(
		&Query::select()
			.columns(["id", "filename", "sha256"].map(Alias::new))
			.from(Alias::new("channel_attachments"))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(Expr::col("message_id").eq(Expr::value(message)))
			.order_by(Alias::new("position"), Order::Asc)
			.order_by(Alias::new("id"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	rows.into_iter()
		.map(|row| {
			Ok((
				row.try_get("id")?,
				row.try_get("filename")?,
				row.try_get("sha256")?,
			))
		})
		.collect()
}

/// `text` as a path inside the Scratch Space, when it can be one.
fn work_path(text: &str) -> Option<String> {
	let text = text.trim();
	let path = text
		.strip_prefix("/work/")
		.or_else(|| text.strip_prefix("work/"))
		.unwrap_or(text)
		.trim_end_matches('/');
	(!path.is_empty() && validate_path(path).is_ok()).then(|| path.to_owned())
}

/// A declared input as a place to look for files, unless it can only be plain words.
/// Text is surely a path when it names `/work`, ends like a folder, or is a file with
/// an extension inside a folder. A single word may be either, so its absence is no error.
fn input_root(text: &str) -> Option<Root> {
	let path = work_path(text)?;
	let text = text.trim();
	let file_in_folder = path
		.rsplit_once('/')
		.and_then(|(_, name)| name.rsplit_once('.'))
		.is_some_and(|(stem, extension)| {
			!stem.is_empty()
				&& extension.chars().all(|c| c.is_ascii_alphanumeric())
				&& extension.chars().any(|c| c.is_ascii_alphabetic())
		});
	let required = !text.contains(char::is_whitespace)
		&& (text.starts_with("/work/")
			|| text.starts_with("work/")
			|| text.ends_with('/')
			|| file_in_folder);
	Some(Root { path, required })
}

/// Every file at or below `root` in its current version. Nothing, if it is absent.
async fn list(
	pod: &PodContext,
	root: &str,
	found: &mut BTreeMap<String, ManifestFile>,
) -> aidash_application::Result<()> {
	let mut request = FileManifestRequest {
		scratch_space_id: pod.scratch_space_id().to_owned(),
		root: root.to_owned(),
		ignore_files: Vec::new(),
		include: Vec::new(),
		exclude: Vec::new(),
		max_files: Some(800),
		after: Some(String::new()),
		missing_ok: true,
	};
	loop {
		let page = scratch::manifest_page(pod, &request).await?;
		let next = page.files.last().map(|file| file.path.clone());
		found.extend(page.files.into_iter().map(|file| (file.path.clone(), file)));
		if found.len() > FILE_LIMIT {
			return Err(aidash_application::Error::Invalid(format!(
				"The inputs of this item have more than {FILE_LIMIT} files"
			)));
		}
		if !page.truncated {
			return Ok(());
		}
		if next.is_none() || next == request.after {
			return Err(aidash_application::Error::Conflict(
				"Execution Pod manifest cursor did not advance".into(),
			));
		}
		request.after = next;
	}
}

#[cfg(test)]
mod tests {
	use super::{ManifestFile, Root, input_root, require, work_path};
	use rstest::rstest;
	use std::collections::BTreeMap;

	#[rstest]
	#[case::named("/work/input.pdf", true)]
	#[case::relative("inputs/page-1.png", true)]
	#[case::folder("inputs/", true)]
	#[case::with_a_space("/work/my input.pdf and more", false)]
	#[case::word("Summarize", false)]
	#[case::words("Compare a.md and b/c.md", false)]
	#[case::choice("and/or", false)]
	#[case::date("2026/12/23", false)]
	fn a_missing_file_is_an_error_only_when_the_input_is_surely_a_path(
		#[case] text: &str,
		#[case] required: bool,
	) {
		let root = input_root(text).unwrap();
		assert_eq!(root.required, required);
		let mut found = BTreeMap::new();
		// A neighbour with the same prefix is not the declared input.
		let near = format!("{}.old", root.path);
		found.insert(near.clone(), file(&near));
		assert_eq!(require(&root, &found).is_err(), required);
		found.insert(root.path.clone(), file(&root.path));
		assert!(require(&root, &found).is_ok());
		// The Item Output Folder is absent until somebody writes there.
		let output = Root {
			path: "queues/q/i".into(),
			required: false,
		};
		assert!(require(&output, &found).is_ok());
	}

	fn file(path: &str) -> ManifestFile {
		ManifestFile {
			path: path.into(),
			size: 1,
			sha256: "0".repeat(64),
		}
	}

	#[rstest]
	#[case("inputs/a.md", Some("inputs/a.md"))]
	#[case("/work/inputs/a.md", Some("inputs/a.md"))]
	#[case(" work/inputs/ ", Some("inputs"))]
	#[case("../secret", None)]
	#[case("/etc/passwd", None)]
	#[case("", None)]
	#[case("/work/", None)]
	fn an_input_is_a_path_only_inside_the_scratch_space(
		#[case] text: &str,
		#[case] path: Option<&str>,
	) {
		assert_eq!(work_path(text).as_deref(), path);
	}
}
