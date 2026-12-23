//! Agent Drive operations derive their scope from admitted executions.
use super::{jobs, repository as db};
use crate::apps::execution::capabilities::serializers::contracts::{
	ReadRepresentation as Representation, ToolFileRead,
};
use crate::apps::execution::{
	capabilities::services::extraction, repositories::stored_files::StoredBlob,
};
use crate::{Error, Result, authorization::access::Access, store::Store};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::{Run, nodes::NodeName};
use reinhardt::query::{Expr, ExprTrait};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::ops::Range;
use tokio::io::AsyncReadExt;
use uuid::Uuid;

mod search;

pub(super) const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);

pub(crate) fn handles(name: &str, input: &Value) -> bool {
	matches!(
		name,
		"drive_publish" | "drive_publish_status" | "drive_search" | "drive_copy"
	) || name == "file_read" && input.get("drive").is_some_and(|value| !value.is_null())
		|| name == "file_search" && input["scope"] == "drive"
}

pub(crate) use super::index::Search;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Status {
	pub job_id: Uuid,
}

/// `drive_copy`, which streams with no transaction open, so it takes the
/// access. A copy places the Task Pod outside every transaction (ADR 0255
/// §4): without `placed`, what its lease's owner places, it hands the
/// placement back as [`crate::Error::OutsideTransaction`].
pub(crate) async fn copy(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	access: Access,
	run: &Run,
	input: Value,
	placed: Option<crate::apps::execution::repositories::operations::pods::OutsideDone>,
) -> Result<Value> {
	let input = match serde_json::from_value(input) {
		Ok(input) => input,
		Err(error) => return access.finish(Err(error.into())).await,
	};
	super::copy::copy(outside, store, access, run, input, placed).await
}

pub(crate) async fn invoke(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	mut access: Access,
	run: &Run,
	name: &str,
	input: Value,
	key: &str,
) -> Result<Value> {
	if !run.is_local(store.deployment.as_str()) {
		return access.finish(Err(Error::Forbidden)).await;
	}
	if name == "drive_publish" {
		let input = serde_json::from_value(input)?;
		return jobs::publish(outside, store, access, run, input, key).await;
	}
	if name == "drive_copy" {
		return copy(outside, store, access, run, input, None).await;
	}
	let result = match name {
		"drive_search" => Err(Error::Invalid(
			"drive_search must run through its phased executor".into(),
		)),
		"file_read" | "file_search" => Err(Error::Invalid(
			"Drive files must be read through their phased executor".into(),
		)),
		"drive_publish_status" => {
			let input: Status = serde_json::from_value(input)?;
			jobs::status(&mut access, run, input.job_id).await
		}
		_ => Err(Error::Invalid("unknown Drive operation".into())),
	};
	access.finish(result).await
}

/// A `file_read` or `file_search` of Drive files, up to where it needs bytes.
pub(crate) enum Step {
	Ready(Value),
	Outside(Fetch),
}

/// Bytes a step asks for. Its authority planned them; they are read with no
/// transaction open (ADR 0234), and the step then runs again under a fresh one.
pub(crate) enum Fetch {
	Page {
		entry: Uuid,
		plan: Box<extraction::DrawPage>,
	},
	Text {
		entry: Uuid,
		blob: StoredBlob,
		range: Range<u64>,
	},
	Search(search::Scan),
}

/// What a [`Fetch`] brought back.
pub(crate) enum Fetched {
	Page {
		entry: Uuid,
		page: Box<extraction::DrawnPage>,
	},
	Text {
		entry: Uuid,
		range: Range<u64>,
		bytes: Vec<u8>,
	},
	Search(search::Found),
}

impl Fetch {
	pub(crate) async fn execute(
		self,
		store: &Store,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Fetched> {
		Ok(match self {
			Self::Page { entry, plan } => Fetched::Page {
				entry,
				page: plan.execute(store, outside).await?,
			},
			Self::Text {
				entry,
				mut blob,
				range,
			} => {
				let bytes = blob
					.read(store, outside, range.clone())
					.await?
					.ok_or_else(bytes_gone)?;
				Fetched::Text {
					entry,
					range,
					bytes,
				}
			}
			Self::Search(scan) => Fetched::Search(scan.run(store, outside).await?),
		})
	}
}

fn bytes_gone() -> Error {
	Error::NotFound("Drive file bytes not found".into())
}

/// Run `file_read` or `file_search` on Drive files with what the step before
/// asked for, if there was one.
pub(crate) async fn step(
	store: &Store,
	mut access: Access,
	run: &Run,
	name: &str,
	input: Value,
	fetched: Option<Fetched>,
) -> Result<Step> {
	let result = match (name, fetched) {
		("file_search", None) => search::files(&mut access, run, input, None).await,
		("file_search", Some(Fetched::Search(found))) => {
			search::files(&mut access, run, input, Some(found)).await
		}
		("file_read", None) => read(store, &mut access, run, input, None, None).await,
		("file_read", Some(Fetched::Page { entry, page })) => {
			read(store, &mut access, run, input, Some((entry, page)), None).await
		}
		(
			"file_read",
			Some(Fetched::Text {
				entry,
				range,
				bytes,
			}),
		) => {
			read(
				store,
				&mut access,
				run,
				input,
				None,
				Some((entry, range, bytes)),
			)
			.await
		}
		_ => Err(Error::Invalid("unknown Drive operation".into())),
	};
	access.finish(result).await
}

async fn read(
	store: &Store,
	access: &mut Access,
	run: &Run,
	input: Value,
	drawn: Option<(Uuid, Box<extraction::DrawnPage>)>,
	text: Option<(Uuid, Range<u64>, Vec<u8>)>,
) -> Result<Step> {
	let input: ToolFileRead = serde_json::from_value(input)?;
	let Some(location) = input.drive.filter(|_| {
		input.file_id.is_none()
			&& input.path.is_none()
			&& input.attachment_id.is_none()
			&& input.scope.is_none()
	}) else {
		return Err(Error::Invalid(
			"provide only the Drive file selector".into(),
		));
	};
	let prefix = input.snapshot_prefix.unwrap_or(false);
	let pin = prefix || input.pin_snapshot.unwrap_or(false);
	let node = store.deployment.parse_tool_node(&location.node)?;
	let (mut drive, grant) = db::drive(access, &node, false).await?;
	let version = if pin {
		// Pinning contends with retention. Release that lock before loading a
		// manifest, streaming file bytes or drawing a PDF page.
		let mut lease = Access::under_lease_on(access, &store.control_pool).await?;
		drive = db::by_node(lease.tx.as_mut(), &grant.tenant, &node, true).await?;
		let path = location.path.trim_matches('/');
		if !grant.authority().reads(drive.closed, path) {
			return lease.finish(Err(Error::Forbidden)).await;
		}
		let result =
			super::dependencies::version(&mut lease, run, &drive, &grant, location.version, true)
				.await;
		lease.finish(result).await?.0
	} else {
		super::dependencies::version(access, run, &drive, &grant, location.version, false)
			.await?
			.0
	};
	if prefix {
		return super::dependencies::prefix(access, run, &drive, &grant, &location.path, version)
			.await
			.map(Step::Ready);
	}
	let path = aidash_domain::drive::path(&location.path)?;
	let Some(entry) = db::find_file(access, &drive, &grant, path, Some(version)).await? else {
		super::dependencies::record(access, run, &drive, path, version, false, &[]).await?;
		if drawn.is_some() {
			return Err(Error::Conflict("FILE_CHANGED".into()));
		}
		return Ok(Step::Ready(
			json!({"status":"absent","path":path,"version":version}),
		));
	};
	// A replacement can have the same bytes but a new publication and
	// source grant. Keep the original entry as well as the page digest.
	let drawn = match drawn {
		Some((expected, _)) if expected != entry.id => {
			return Err(Error::Conflict("FILE_CHANGED".into()));
		}
		Some((_, page)) => Some(page),
		None => None,
	};
	super::dependencies::record(
		access,
		run,
		&drive,
		path,
		version,
		false,
		std::slice::from_ref(&entry),
	)
	.await?;
	if input
		.expected_digest
		.as_ref()
		.is_some_and(|expected| expected != &entry.file.digest)
	{
		return Err(Error::Conflict("Drive file digest changed".into()));
	}
	db::record_reads(access, run, [entry.id]).await?;
	if (input.page.is_some() || input.visual.is_some())
		&& input.representation != Some(Representation::PageImage)
	{
		return Err(Error::Invalid(
			"page applies only to representation=page_image".into(),
		));
	}
	match input.representation.unwrap_or(Representation::Text) {
		Representation::PageImage => {
			if input.offset.is_some() || input.max_bytes.is_some() {
				return Err(Error::Invalid("a page image has no byte range".into()));
			}
			let model = run
				.context
				.binding_snapshot
				.as_deref()
				.and_then(|snapshot| snapshot.model())
				.ok_or(Error::Forbidden)?;
			let target = aidash_domain::capabilities::extraction::PageTarget::new(
				input.page,
				input.visual.unwrap_or_default(),
				model.require_media_types(["image/png"]).is_err(),
			)?;
			page_image(store, access, &grant, &entry, &node, &target, drawn).await
		}
		Representation::Metadata => Ok(Step::Ready(serde_json::to_value(entry.file)?)),
		Representation::Text => {
			let offset = input.offset.unwrap_or(0) as u64;
			let size = entry.file.size as u64;
			let limit = input.max_bytes.unwrap_or(64 * 1024);
			if offset > size || !(1..=1024 * 1024).contains(&limit) {
				return Err(Error::Invalid("invalid Drive read range".into()));
			}
			let (start, text) = if offset == size {
				(offset, String::new())
			} else {
				// A UTF-8 boundary can be up to three bytes before the requested offset.
				let start = offset.saturating_sub(3);
				let end = size.min(offset.saturating_add(limit as u64).saturating_add(3));
				// The path can name another entry since these bytes were read.
				let bytes = match text {
					Some((read, range, bytes)) if read == entry.id && range == (start..end) => {
						bytes
					}
					_ => {
						return Ok(Step::Outside(Fetch::Text {
							entry: entry.id,
							blob: StoredBlob::new(&grant.tenant, &entry.file.digest, size),
							range: start..end,
						}));
					}
				};
				let (adjustment, text) = drive_text_range(
					&bytes,
					(offset - start) as usize,
					limit as usize,
					end == size,
				)?;
				(start + adjustment as u64, text.to_owned())
			};
			let next = start + text.len() as u64;
			Ok(Step::Ready(
				json!({"file":entry.file, "content":text, "encoding":"utf8",
					"offset":start, "next_offset": (next < size).then_some(next)}),
			))
		}
		Representation::ModelInput => {
			// No size of its own: a provider that refuses the image says so as
			// provider_input_too_large (#1168 decision 12, ADR 0146).
			if input.expected_digest.as_deref() != Some(entry.file.digest.as_str())
				|| !entry.file.media_type.starts_with("image/")
			{
				return Err(Error::Invalid(
					"model_input requires an image and its exact digest".into(),
				));
			}
			Ok(Step::Ready(
				json!({"status": "completed", "metadata": entry.file, "selection": {
					"drive_entry": entry.id, "expected_digest": entry.file.digest
				}}),
			))
		}
	}
}

/// The Drive file an External Agent seat's item declares as input, read as the
/// seat's own Run. Like `file_read`, it records what the Run depends on.
pub(crate) async fn seat_file(
	store: &Store,
	access: &mut Access,
	run: &Run,
	node: &str,
	path: &str,
) -> Result<(db::Grant, db::Entry)> {
	if !run.is_local(store.deployment.as_str()) {
		return Err(Error::Forbidden);
	}
	let node = store.deployment.parse_tool_node(node)?;
	let (drive, grant) = db::drive(access, &node, false).await?;
	let (version, _) =
		super::dependencies::version(access, run, &drive, &grant, None, false).await?;
	let path = aidash_domain::drive::path(path)?;
	let entry = db::file(access, &drive, &grant, path, Some(version)).await?;
	super::dependencies::record(
		access,
		run,
		&drive,
		path,
		version,
		false,
		std::slice::from_ref(&entry),
	)
	.await?;
	db::record_reads(access, run, [entry.id]).await?;
	Ok((grant, entry))
}

/// Return the effective start relative to the fetched window and a complete UTF-8 slice.
fn drive_text_range(
	bytes: &[u8],
	requested: usize,
	limit: usize,
	eof: bool,
) -> Result<(usize, &str)> {
	fn invalid() -> Error {
		Error::Invalid("Drive file is not readable as UTF-8 at that offset".into())
	}
	let mut start = requested;
	while bytes.get(start).is_some_and(|byte| byte & 0xc0 == 0x80) {
		start = start.checked_sub(1).ok_or_else(invalid)?;
	}
	let bytes = bytes
		.get(start..)
		.filter(|range| !range.is_empty())
		.ok_or_else(invalid)?;
	let wanted = (requested + limit - start).min(bytes.len());
	let valid = match std::str::from_utf8(bytes) {
		Ok(text) => text,
		Err(error)
			if error.valid_up_to() >= wanted
				|| (error.error_len().is_none() && !eof && error.valid_up_to() > 0) =>
		{
			std::str::from_utf8(&bytes[..error.valid_up_to()]).map_err(|_| invalid())?
		}
		Err(_) => return Err(invalid()),
	};
	if start < requested && valid.is_char_boundary(requested - start) {
		return Err(invalid());
	}
	let end = valid.floor_char_boundary(wanted.min(valid.len()));
	// If the first character alone crosses the limit, consume it to ensure progress.
	let end = if end == 0 {
		valid.chars().next().ok_or_else(invalid)?.len_utf8()
	} else {
		end
	};
	Ok((start, &valid[..end]))
}

#[cfg(test)]
#[test]
fn drive_text_range_recovers_inside_a_character_and_paginates() {
	let bytes = "a日本語".as_bytes();
	assert_eq!(drive_text_range(bytes, 2, 4, true).unwrap(), (1, "日"));
	assert_eq!(drive_text_range(bytes, 4, 5, true).unwrap(), (4, "本"));
	assert_eq!(drive_text_range(bytes, 1, 1, true).unwrap(), (1, "日"));
	assert!(drive_text_range(&[b'a', 0x80, b'b'], 1, 1, true).is_err());
	assert!(drive_text_range(&[0xe6, 0x97], 0, 2, true).is_err());
}

/// Draw one page of a Drive PDF on the Runner for the next inference (#1168
/// decision 8). The image is a cached object the reading Run's Tenant owns.
async fn page_image(
	store: &Store,
	access: &mut Access,
	grant: &db::Grant,
	entry: &db::Entry,
	node: &NodeName,
	target: &aidash_domain::capabilities::extraction::PageTarget,
	drawn: Option<Box<extraction::DrawnPage>>,
) -> Result<Step> {
	let source = extraction::BlobSource::new(
		store,
		&grant.tenant,
		&entry.file.digest,
		entry.file.size as u64,
	);
	let view = match extraction::render_page(store, access, source, drawn, target).await? {
		extraction::Page::Ready(view) => view,
		extraction::Page::Draw(plan) => {
			return Ok(Step::Outside(Fetch::Page {
				entry: entry.id,
				plan,
			}));
		}
	};

	Ok(Step::Ready(drive_page_result(entry, node, target, view)))
}
fn drive_page_result(
	entry: &db::Entry,
	node: &NodeName,
	target: &aidash_domain::capabilities::extraction::PageTarget,
	view: aidash_domain::capabilities::extraction::PageView,
) -> Value {
	let mut result =
		aidash_application::capabilities::files::document_view(target, view, |page_image| {
			aidash_domain::media::PageImageSelection {
				page_image,
				page: target.page,
				origin: aidash_domain::media::PageImageOrigin::Drive {
					node: node.to_string(),
					path: entry.file.path.trim_matches('/').into(),
					entry_id: entry.id,
				},
				visual: (target.visual != Default::default()).then(|| target.visual.clone()),
				source_digest: entry.file.digest.clone(),
			}
		});
	result["status"] = json!("completed");
	result["file"] = json!(entry.file);
	result
}
#[test]
fn rendered_drive_page_binds_only_the_requested_node_and_version() {
	use aidash_domain::{
		capabilities::extraction::{PageTarget, PageView, RenderedPage},
		media::ModelMedia,
		tool::builtin_contract,
		topology::{EvidenceRequirement, EvidenceSource},
	};
	let node = NodeName::parse("able-oak-abcd1234").unwrap();
	let entry = db::Entry {
		id: Uuid::new_v4(),
		file: aidash_domain::drive::File {
			path: "books/a.pdf".into(),
			digest: "doc".into(),
			size: 512,
			media_type: "application/pdf".into(),
			added_in_version: 1,
		},
		removed_in_version: None,
		indexed: true,
	};
	let target = PageTarget::new(Some(2), Default::default(), false).unwrap();
	let view = PageView::Image(RenderedPage {
		digest: "image".into(),
		size: 64,
		page_count: Some(3),
	});
	let mut result = drive_page_result(&entry, &node, &target, view);
	let mut call = json!({"drive":{"node":node,"path":"/books/a.pdf/"},"page":2,"representation":"page_image","expected_digest":"doc"});
	let behavior = builtin_contract("file_read").unwrap().behavior;
	let Some(ModelMedia::PageImage(selection)) =
		behavior.model_media_selection(&call, &result).unwrap()
	else {
		panic!("missing rendered page")
	};
	let req:EvidenceRequirement=serde_json::from_value(json!({"kind":"independent_reading","source":{"kind":"drive","node":node,"path":"books/a.pdf"},"page":2,"participants":["a","b"]})).unwrap();
	assert!(
		matches!(req,EvidenceRequirement::IndependentReading{source:EvidenceSource::Bound(source),page,..} if source==selection.origin.source_ref()&&page==selection.page)
	);
	call["drive"]["node"] = json!("able-oak-abcd1235");
	assert!(behavior.model_media_selection(&call, &result).is_err());
	call["drive"]["node"] = json!(node);
	result["selection"]["source_digest"] = json!("new");
	assert!(behavior.model_media_selection(&call, &result).is_err());
	result["selection"] = json!({});
	assert!(behavior.model_media_selection(&call, &result).is_err());
}
/// A selected Drive image for the next inference, read in parts straight
/// into its base64 request part so only that copy is held, never the bytes
/// beside it (#1168). The request body still carries the whole image: no size
/// of Aidash's own bounds it, and a provider that refuses it says so as
/// `provider_input_too_large` (#1168 decision 12, ADR 0146).
/// Metadata-only lookup for a selected Drive image (no full bytes loaded, ADR 0246).
pub(crate) async fn model_file_metadata(
	access: &mut Access,
	selection: &aidash_domain::media::DriveFileSelection,
) -> Result<aidash_domain::drive::File> {
	if !db::source_visible(access, selection.drive_entry).await? {
		return Err(Error::Forbidden);
	}
	let tenant = access.identity.tenant.clone();
	let query = db::select("drive_entries", &tenant)
		.and_where(db::col("id").eq(Expr::value(selection.drive_entry)))
		.to_owned();
	let file = db::rows::<db::Entry>(access.tx.as_mut(), &query)
		.await?
		.pop()
		.ok_or_else(|| Error::NotFound("Drive file not found".into()))?
		.file;
	if file.digest != selection.expected_digest || !file.media_type.starts_with("image/") {
		return Err(Error::Conflict("Drive model image changed".into()));
	}
	Ok(file)
}

pub(crate) async fn model_file(
	store: &Store,
	access: &mut Access,
	selection: &aidash_domain::media::DriveFileSelection,
) -> Result<(String, aidash_domain::provider::ContentPart)> {
	if !db::source_visible(access, selection.drive_entry).await? {
		return Err(Error::Forbidden);
	}
	let tenant = access.identity.tenant.clone();
	let query = db::select("drive_entries", &tenant)
		.and_where(db::col("id").eq(Expr::value(selection.drive_entry)))
		.to_owned();
	let file = db::rows::<db::Entry>(access.tx.as_mut(), &query)
		.await?
		.pop()
		.ok_or_else(|| Error::NotFound("Drive file not found".into()))?
		.file;
	if file.digest != selection.expected_digest || !file.media_type.starts_with("image/") {
		return Err(Error::Conflict("Drive model image changed".into()));
	}
	let digest = file
		.digest
		.parse()
		.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
	let blobs = store.capabilities.blob_store().await?;
	let reader = blobs
		.get(&tenant, digest, None)
		.await?
		.ok_or_else(|| Error::NotFound("Drive file bytes not found".into()))?;
	let part = encode_image(&file.media_type, reader).await?;
	// The bytes read must be the file the selection named.
	if !matches!(&part, aidash_domain::provider::ContentPart::EncodedImage { sha256, .. } if *sha256 == file.digest)
	{
		return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
	}
	Ok((file.path, part))
}

/// Encode an image as it is read, a part at a time.
pub(super) async fn encode_image(
	media_type: &str,
	mut reader: impl tokio::io::AsyncRead + Unpin,
) -> Result<aidash_domain::provider::ContentPart> {
	let mut builder = aidash_domain::provider::EncodedImageBuilder::new(media_type)?;
	// A multiple of 3 keeps every part but the last on whole base64 groups.
	let mut buffer = vec![0_u8; 3 * 21_846];
	loop {
		let read = reader.read(&mut buffer).await?;
		if read == 0 {
			break;
		}
		builder.push(&buffer[..read])?;
	}
	builder.finish().map_err(Into::into)
}

#[cfg(test)]
mod tests;
