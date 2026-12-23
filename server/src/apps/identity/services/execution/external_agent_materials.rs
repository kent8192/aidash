//! The files a direct External Agent seat starts with (ADR 0252 §3): attachments of
//! the messages it answers, what its Work Queue item declares as input, and what
//! the item's participants wrote so far.
use super::{conductor::teams, *};
use aidash_application::{
	capabilities::pod::files as scratch,
	external_agent::{MaterialPlan, ResolvedMaterial, prepare_material, scratch_material},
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
	/// The Item Output Folder may still be absent.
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
				materials.push(known_material(&mut files, &metadata, source).await?);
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
			// An input may be a file reference or plain words. Words stage nothing,
			// also when a file has the same name. The seat gets them as text.
			QueueItemInputValue::Text(text) => roots.extend(input_root(text)?),
			QueueItemInputValue::Media(MediaSourceRef::Drive { node, path }) => {
				let (_, entry) =
					crate::apps::drives::tools::seat_file(store, access, run, node, path).await?;
				let source = Material::Drive {
					node: node.clone(),
					path: path.clone(),
					expected_digest: entry.file.digest,
				};
				let mut files = crate::bootstrap::file_scope(Some(store), access, Some(run));
				materials.push(known_material(&mut files, &metadata, source).await?);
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

/// A file the database knows: resolving it asks no Runner.
async fn known_material(
	files: &mut dyn aidash_application::ports::capabilities::files::FileScopePort,
	run: &crate::domain::RunMetadata,
	source: Material,
) -> aidash_application::Result<ResolvedMaterial> {
	match prepare_material(files, run, source).await? {
		MaterialPlan::Ready(material) => Ok(material),
		MaterialPlan::Scratch { .. } => Err(aidash_application::Error::Internal(
			"a Scratch Space file is no attachment or Drive file".into(),
		)),
	}
}

/// The current version of every Scratch Space file below `roots`. The caller holds
/// no transaction. Staging refuses a file that changes after this.
pub(super) async fn scratch_files(
	outside: &mut aidash_application::OutsideTx,
	pod: &PodContext,
	roots: &[Root],
) -> aidash_application::Result<Vec<ResolvedMaterial>> {
	let mut found = BTreeMap::new();
	for root in roots {
		list(outside, pod, &root.path, &mut found).await?;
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

/// The files a declared input names, or `None` when it is plain words. An explicit
/// reference starts with `/work/` and may contain spaces. Without that prefix, also when
/// it starts with `work/`, only a text without spaces counts, when it ends like a folder
/// or is a file with an extension inside a folder. Every ending after a dot counts, such
/// as `.001` or `.sqlite-wal`.
fn input_root(text: &str) -> Result<Option<Root>> {
	let text = text.trim();
	let explicit = text.starts_with("/work/");
	let Some(path) = work_path(text) else {
		return if explicit {
			Err(Error::Invalid(format!(
				"The declared input {text} of this item is no path inside /work"
			)))
		} else {
			Ok(None)
		};
	};
	let file_in_folder = text
		.rsplit_once('/')
		.and_then(|(_, name)| name.rsplit_once('.'))
		.is_some_and(|(_, extension)| !extension.is_empty());
	let names_files =
		explicit || !text.contains(char::is_whitespace) && (text.ends_with('/') || file_in_folder);
	Ok(names_files.then_some(Root {
		path,
		required: true,
	}))
}

/// Every file at or below `root` in its current version. Nothing, if it is absent.
async fn list(
	outside: &mut aidash_application::OutsideTx,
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
		let page = scratch::manifest_page(outside, pod, &request).await?;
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
	#[case::named("/work/input.pdf", "input.pdf")]
	#[case::relative("inputs/page-1.png", "inputs/page-1.png")]
	#[case::folder("inputs/", "inputs")]
	#[case::with_a_space(" /work/my input.pdf", "my input.pdf")]
	#[case::folder_with_a_space("/work/my inputs/", "my inputs")]
	#[case::relative_to_the_root("work/input.pdf", "input.pdf")]
	#[case::numbered_part("work/inputs/archive.001", "inputs/archive.001")]
	#[case::hyphen_in_the_extension("work/inputs/data.sqlite-wal", "inputs/data.sqlite-wal")]
	#[case::hidden_file("inputs/.env", "inputs/.env")]
	fn a_file_reference_must_exist(#[case] text: &str, #[case] path: &str) {
		let root = input_root(text).unwrap().unwrap();
		assert_eq!(root.path, path);
		let mut found = BTreeMap::new();
		// A neighbour with the same prefix is not the declared input.
		let near = format!("{}.old", root.path);
		found.insert(near.clone(), file(&near));
		assert!(require(&root, &found).is_err());
		found.insert(root.path.clone(), file(&root.path));
		assert!(require(&root, &found).is_ok());
		// The Item Output Folder is absent until somebody writes there.
		let output = Root {
			path: "queues/q/i".into(),
			required: false,
		};
		assert!(require(&output, &found).is_ok());
	}

	/// A file or folder with the same name must not reach the seat.
	#[rstest]
	#[case::word("Summarize")]
	#[case::words("Compare a.md and b/c.md")]
	#[case::file_name("README.md")]
	#[case::choice("and/or")]
	#[case::end_of_a_sentence("and/or.")]
	#[case::words_that_start_like_a_path("work/life balance")]
	#[case::spaced_file("work/my input.pdf")]
	#[case::spaced_folder("work/my inputs/")]
	#[case::choice_that_starts_like_a_path("work/life")]
	#[case::date("2026/12/23")]
	#[case::elsewhere("/etc/passwd")]
	fn plain_words_stage_no_file(#[case] text: &str) {
		assert_eq!(input_root(text).unwrap(), None);
	}

	#[rstest]
	#[case("/work/")]
	#[case("/work/../secret")]
	fn a_reference_that_leaves_the_scratch_space_is_refused(#[case] text: &str) {
		assert!(input_root(text).is_err());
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
