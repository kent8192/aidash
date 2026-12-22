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

pub(super) async fn resolve(
	store: &Store,
	access: &mut Access,
	run: &Run,
	messages: &[Uuid],
) -> Result<Vec<ResolvedMaterial>> {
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
		return Ok(materials);
	};
	let mut roots = vec![
		work_path(&output_dir)
			.ok_or_else(|| Error::Invalid("invalid Item Output Folder".into()))?,
	];
	for input in &inputs {
		match input {
			// An input may be a path or plain words. Words name no file and stay in
			// the instruction, which the seat gets in full.
			QueueItemInputValue::Text(text) => roots.extend(work_path(text)),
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
	let pod = files
		.pod(&metadata)
		.await?
		.ok_or_else(|| Error::Conflict("Scratch Space is unavailable".into()))?;
	let mut found = BTreeMap::new();
	for root in roots {
		list(&pod, root, &mut found).await?;
	}
	for (_, file) in found {
		materials.push(scratch_material(file)?);
	}
	Ok(materials)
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

/// Every file at or below `root` in its current version. Nothing, if it is absent.
async fn list(
	pod: &PodContext,
	root: String,
	found: &mut BTreeMap<String, ManifestFile>,
) -> Result<()> {
	let mut request = FileManifestRequest {
		scratch_space_id: pod.scratch_space_id().to_owned(),
		root,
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
			return Err(Error::Invalid(format!(
				"The inputs of this item have more than {FILE_LIMIT} files"
			)));
		}
		if !page.truncated {
			return Ok(());
		}
		if next.is_none() || next == request.after {
			return Err(Error::Conflict(
				"Execution Pod manifest cursor did not advance".into(),
			));
		}
		request.after = next;
	}
}

#[cfg(test)]
mod tests {
	use super::work_path;
	use rstest::rstest;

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
