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
use aidash_domain::{
	Run,
	drive::refusal::{DataRefusal, DriveReason, DriveRefusal, PublicationFailure},
	nodes::NodeName,
	tool::ReceiptRefusal,
};
use reinhardt::query::{Expr, ExprTrait};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::ops::Range;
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

/// The Drive refusal `error` stands for, or `None` for a failure that is not the call's to
/// answer, such as a database that does not respond.
pub(super) fn refusal_of(error: &Error) -> Option<DriveRefusal> {
	Some(match error {
		Error::ToolRefused(refusal) => match refusal.as_ref() {
			ReceiptRefusal::Data(DataRefusal::Drive(refusal)) => refusal.clone(),
			_ => return None,
		},
		Error::ForbiddenBecause(reason) => DriveRefusal::authority(*reason),
		// Raised below the tool or shared with the HTTP API: the words are quoted, not read.
		Error::Invalid(reason) => DriveRefusal::Invalid {
			detail: reason.clone(),
		},
		Error::Conflict(reason) => DriveRefusal::Conflict {
			detail: reason.clone(),
		},
		Error::NotFound(_) => DriveRefusal::NotFound,
		Error::ScratchAccessDenied(_) => DriveRefusal::ScratchAccess,
		_ => return None,
	})
}

/// The error of a Drive call refused before it had any effect.
pub(super) fn raise(refusal: DriveRefusal) -> Error {
	Error::ToolRefused(refusal.into())
}

/// [`raise`] for a condition with fixed words.
pub(super) fn because(reason: DriveReason) -> Error {
	raise(DriveRefusal::Reason(reason))
}

/// The receipt of a Drive call refused with `error`, when `error` is a refusal.
pub(crate) fn refused(key: &str, error: &Error) -> Option<Value> {
	let mut receipt = DataRefusal::Drive(refusal_of(error)?).receipt();
	receipt["operation_id"] = json!(key);
	Some(receipt)
}

/// The receipt of a publication whose job exists although `error` kept this call from
/// reading how it stands.
pub(super) fn unread(job: Uuid, error: &Error) -> Value {
	let mut receipt = DataRefusal::Drive(DriveRefusal::PublicationUnread {
		job,
		detail: error.words(),
	})
	.receipt();
	receipt["job_id"] = json!(job);
	receipt
}

/// Name the refusal of a publication that ended without a Drive version. The job's stored
/// result keeps its own fields, which the HTTP API and Goal evidence read.
fn publication(mut result: Value) -> Value {
	let refusal = match result["status"].as_str() {
		Some("failed") => result["job_id"]
			.as_str()
			.and_then(|job| Uuid::parse_str(job).ok())
			.map(|job| DriveRefusal::PublicationFailed {
				job,
				failure: PublicationFailure::read(
					result["error_code"].as_str().unwrap_or_default(),
				),
				detail: result["error"].as_str().unwrap_or_default().into(),
			}),
		Some("conflict") => Some(DriveRefusal::PublicationConflict {
			detail: json!({"paths": result["paths"], "evidence": result["evidence"]}).to_string(),
		}),
		_ => None,
	};
	if let Some(refusal) = refusal {
		result["refusal"] = json!(ReceiptRefusal::Data(DataRefusal::Drive(refusal)));
	}
	result
}

pub(crate) use super::index::Search;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Status {
	pub job_id: Uuid,
}

/// A worker's admission runs under the step lease. The byte transfer must
/// end that lease too, not only the transaction opened for admission.
pub(crate) enum CopyAuthority<'a> {
	Worker(&'a mut crate::apps::identity::services::execution::AuthoritySlot),
	Standalone(Box<Access>),
}

/// `drive_copy`, which streams with no transaction open, so it takes the
/// access. A copy places the Task Pod outside every transaction (ADR 0255
/// §4): without `placed`, what its lease's owner places, it hands the
/// placement back as [`crate::Error::OutsideTransaction`].
pub(crate) async fn copy(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	authority: CopyAuthority<'_>,
	run: &Run,
	input: Value,
	placed: Option<crate::apps::execution::repositories::operations::pods::OutsideDone>,
) -> Result<Value> {
	let (access, owner) = match authority {
		CopyAuthority::Worker(slot) => (Access::under_lease(slot.active_ref()?).await?, Some(slot)),
		CopyAuthority::Standalone(access) => (*access, None),
	};
	let input = match serde_json::from_value(input) {
		Ok(input) => input,
		Err(error) => return access.finish(Err(error.into())).await,
	};
	super::copy::copy(outside, store, access, owner, run, input, placed).await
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
		return access
			.finish(Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::LocalRunOnly,
			)))
			.await;
	}
	if name == "drive_publish" {
		let input = serde_json::from_value(input)?;
		return jobs::publish(outside, store, access, run, input, key)
			.await
			.map(publication);
	}
	if name == "drive_copy" {
		return copy(
			outside,
			store,
			CopyAuthority::Standalone(Box::new(access)),
			run,
			input,
			None,
		)
		.await;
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
			jobs::status(&mut access, run, input.job_id)
				.await
				.map(publication)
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
		return Err(because(DriveReason::Selector));
	};
	let prefix = input.snapshot_prefix.unwrap_or(false);
	let pin = prefix || input.pin_snapshot.unwrap_or(false);
	let node = store.deployment.parse_tool_node(&location.node)?;
	let (mut drive, grant) = db::drive(access, &node, false).await?;
	let file = (!prefix).then_some(location.path.as_str());
	let version = if pin {
		// Pinning contends with retention. Release that lock before loading a
		// manifest, streaming file bytes or drawing a PDF page.
		let mut lease = Access::under_lease_on(access, &store.control_pool).await?;
		drive = db::by_node(lease.tx.as_mut(), &grant.tenant, &node, true).await?;
		let path = location.path.trim_matches('/');
		if !grant.authority().reads(drive.closed, path) {
			return lease
				.finish(Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::DriveAccessDenied,
				)))
				.await;
		}
		let result = super::dependencies::version(
			&mut lease,
			run,
			&drive,
			&grant,
			location.version,
			true,
			file,
		)
		.await;
		lease.finish(result).await?.0
	} else {
		super::dependencies::version(access, run, &drive, &grant, location.version, false, file)
			.await?
			.0
	};
	if prefix {
		return super::dependencies::prefix(access, run, &drive, &grant, &location.path, version)
			.await
			.map(Step::Ready);
	}
	let path = aidash_domain::drive::path(&location.path)?;
	let entry = match db::named_file(access, &drive, &grant, path, Some(version)).await? {
		db::Named::Found(entry) => *entry,
		named @ (db::Named::Absent | db::Named::Hidden) => {
			// A dependency on a hidden file would fail the Run's next revalidation, which
			// would tell it that the file is there.
			if matches!(named, db::Named::Absent) {
				super::dependencies::record(access, run, &drive, path, version, false, &[]).await?;
			}
			if drawn.is_some() {
				return Err(because(DriveReason::FileChanged));
			}
			return Ok(Step::Ready(
				json!({"status":"absent","path":path,"version":version}),
			));
		}
	};
	// A replacement can have the same bytes but a new publication and
	// source grant. Keep the original entry as well as the page digest.
	let drawn = match drawn {
		Some((expected, _)) if expected != entry.id => {
			return Err(because(DriveReason::FileChanged));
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
		return Err(because(DriveReason::DigestChanged));
	}
	db::record_reads(access, run, [entry.id]).await?;
	if (input.page.is_some() || input.visual.is_some())
		&& input.representation != Some(Representation::PageImage)
	{
		return Err(because(DriveReason::PageWithoutImage));
	}
	match input.representation.unwrap_or(Representation::Text) {
		Representation::PageImage => {
			if input.offset.is_some() || input.max_bytes.is_some() {
				return Err(because(DriveReason::PageImageByteRange));
			}
			let model = run
				.context
				.binding_snapshot
				.as_deref()
				.and_then(|snapshot| snapshot.model())
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				))?;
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
				return Err(because(DriveReason::ReadRange));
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
				json!({"file":entry.file, "content":text, "encoding":"utf8", "version":version,"bytes":text.len(),
					"offset":start, "next_offset": (next < size).then_some(next)}),
			))
		}
		Representation::ModelInput => {
			// No size of its own: a provider that refuses the image says so as
			// provider_input_too_large (#1168 decision 12, ADR 0146).
			if input.expected_digest.as_deref() != Some(entry.file.digest.as_str())
				|| !entry.file.media_type.starts_with("image/")
			{
				return Err(because(DriveReason::ModelInputImage));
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
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::LocalRunOnly,
		));
	}
	let node = store.deployment.parse_tool_node(node)?;
	let (drive, grant) = db::drive(access, &node, false).await?;
	let (version, _) =
		super::dependencies::version(access, run, &drive, &grant, None, false, None).await?;
	let path = aidash_domain::drive::path(path)?;
	// A hidden file answers as an absent one, as in `file_read`.
	let db::Named::Found(entry) =
		db::named_file(access, &drive, &grant, path, Some(version)).await?
	else {
		return Err(Error::NotFound("Drive file not found".into()));
	};
	let entry = *entry;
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
pub(crate) fn drive_text_range(
	bytes: &[u8],
	requested: usize,
	limit: usize,
	eof: bool,
) -> Result<(usize, &str)> {
	fn invalid() -> Error {
		because(DriveReason::NotUtf8)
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
/// Metadata-only lookup for a selected Drive image (no full bytes loaded, ADR 0246).
pub(crate) async fn model_file_metadata(
	access: &mut Access,
	selection: &aidash_domain::media::DriveFileSelection,
) -> Result<aidash_domain::drive::File> {
	if !db::source_visible(access, selection.drive_entry).await? {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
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

#[cfg(test)]
mod tests;
