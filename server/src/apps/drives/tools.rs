//! Agent Drive operations derive their scope from admitted executions.
use super::{jobs, repository as db, transfer};
use crate::apps::execution::capabilities::serializers::contracts::{
	ReadRepresentation as Representation, SearchMode, ToolFileRead,
};
use crate::apps::execution::capabilities::services::extraction;
use crate::{Error, Result, authorization::access::Access, store::Store};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::{
	Run,
	agent_result::Explain,
	drive::refusal::{DataRefusal, DriveItemError, DriveReason, DriveRefusal, PublicationFailure},
	nodes::NodeName,
	tool::ReceiptRefusal,
};
use reinhardt::query::{Alias, Expr, ExprTrait, Order};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

pub(super) const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);

pub(crate) fn handles(name: &str, input: &Value) -> bool {
	matches!(
		name,
		"drive_publish" | "drive_publish_status" | "drive_search" | "drive_copy"
	) || name == "file_read" && input.get("drive").is_some_and(|value| !value.is_null())
		|| name == "file_search" && input["scope"] == "drive"
}

/// Whether an authority refusal says that the caller may not know the resource exists.
fn hidden(error: &Error) -> bool {
	matches!(error, Error::ForbiddenBecause(reason)
		if reason.explain().code() == aidash_domain::forbidden::not_found().code())
}

/// The Drive refusal `error` stands for, or `None` for a failure that is not the call's to
/// answer, such as a database that does not respond.
pub(super) fn refusal_of(error: &Error) -> Option<DriveRefusal> {
	Some(match error {
		Error::ToolRefused(refusal) => match refusal.as_ref() {
			ReceiptRefusal::Data(DataRefusal::Drive(refusal)) => refusal.clone(),
			_ => return None,
		},
		// What is hidden from the caller reads as what is not there.
		Error::ForbiddenBecause(_) if hidden(error) => DriveRefusal::NotFound,
		Error::ForbiddenBecause(_) => DriveRefusal::Access,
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
		detail: error.to_string(),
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
		return copy(outside, store, access, run, input, None).await;
	}
	let result = match name {
		"drive_search" => Err(Error::Invalid(
			"drive_search must run through its phased executor".into(),
		)),
		"file_read" => read(store, &mut access, run, input, None)
			.await
			.and_then(Read::ready),
		"file_search" => files(store, &mut access, run, input).await,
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

pub(crate) enum Read {
	Ready(Value),
	Draw {
		entry: Uuid,
		plan: Box<extraction::DrawPage>,
	},
}

impl Read {
	/// Only the worker owning the outer lease can dispatch a draw. A
	/// settlement must finish with a value, never a second Runner request.
	pub(crate) fn ready(self) -> Result<Value> {
		match self {
			Self::Ready(value) => Ok(value),
			Self::Draw { .. } => Err(because(DriveReason::FileChanged)),
		}
	}
}

pub(crate) async fn read(
	store: &Store,
	access: &mut Access,
	run: &Run,
	input: Value,
	drawn: Option<(Uuid, Box<extraction::DrawnPage>)>,
) -> Result<Read> {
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
			.map(Read::Ready);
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
			return Ok(Read::Ready(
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
		Representation::Metadata => Ok(Read::Ready(serde_json::to_value(entry.file)?)),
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
				let mut reader = transfer::open(store, &grant, &entry, Some(start..end)).await?;
				let mut bytes = Vec::new();
				reader.read_to_end(&mut bytes).await?;
				let (adjustment, text) = drive_text_range(
					&bytes,
					(offset - start) as usize,
					limit as usize,
					end == size,
				)?;
				(start + adjustment as u64, text.to_owned())
			};
			let next = start + text.len() as u64;
			Ok(Read::Ready(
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
				return Err(because(DriveReason::ModelInputImage));
			}
			Ok(Read::Ready(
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
fn drive_text_range(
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
) -> Result<Read> {
	let source = extraction::BlobSource::new(
		store,
		&grant.tenant,
		&entry.file.digest,
		entry.file.size as u64,
	)
	.await?;
	let view = match extraction::render_page(store, access, source, drawn, target).await? {
		extraction::Page::Ready(view) => view,
		extraction::Page::Draw(plan) => {
			return Ok(Read::Draw {
				entry: entry.id,
				plan,
			});
		}
	};

	Ok(Read::Ready(drive_page_result(entry, node, target, view)))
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
/// Drive content one `file_search` call reads. Above it the call returns what
/// it found with a cursor, so a search of a large Drive answers in parts
/// instead of holding one call open; nothing is skipped.
const SEARCH_SCAN_BYTES: u64 = 16 * 1024 * 1024;
/// Longest line a match shows, in characters.
const SNIPPET_CHARS: usize = 2000;

/// Where a Drive search continues: the next line of one file in Drive order.
#[derive(serde::Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct SearchCursor {
	pub query: String,
	pub node: String,
	pub path: String,
	pub line: usize,
}

impl SearchCursor {
	pub(super) fn encode(&self) -> String {
		use base64::Engine as _;
		base64::engine::general_purpose::URL_SAFE_NO_PAD
			.encode(serde_json::to_vec(self).expect("cursor serialization"))
	}
	pub(super) fn decode(encoded: &str, query: &str) -> Result<Self> {
		use base64::Engine as _;
		let invalid = || because(DriveReason::CursorInvalid);
		let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
			.decode(encoded)
			.map_err(|_| invalid())?;
		let cursor: Self = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
		if cursor.query != query {
			return Err(because(DriveReason::CursorStale));
		}
		Ok(cursor)
	}
	/// Whether a file comes before this cursor in Drive order.
	pub(super) fn passed(&self, node: &str, path: &str) -> bool {
		(node, path) < (self.node.as_str(), self.path.as_str())
	}
}

async fn files(store: &Store, access: &mut Access, run: &Run, input: Value) -> Result<Value> {
	use crate::apps::execution::capabilities::serializers::contracts::ToolFileSearch;
	let input: ToolFileSearch = serde_json::from_value(input)?;
	let limit = input.limit.unwrap_or(50);
	if input.query.len() > 1024 || !(1..=100).contains(&limit) {
		return Err(because(DriveReason::FileSearchLimit));
	}
	let matcher = match input.mode {
		SearchMode::Regex => Some(regex::Regex::new(&input.query).map_err(|error| {
			raise(DriveRefusal::PatternInvalid {
				detail: error.to_string(),
			})
		})?),
		_ => None,
	};
	let query = crate::registry::digest(&json!([input.query, input.mode, input.path, input.glob]));
	let resume = input
		.cursor
		.as_deref()
		.filter(|cursor| !cursor.trim().is_empty())
		.map(|cursor| SearchCursor::decode(cursor, &query))
		.transpose()?;
	let tenant = access.identity.tenant.clone();
	let drives_query = db::select("drives", &tenant)
		.order_by(Alias::new("node"), Order::Asc)
		.to_owned();
	let mut drives = db::rows::<db::Drive>(access.tx.as_mut(), &drives_query).await?;
	// The cursor compares bytes, so the walk sorts by bytes too, whatever the
	// database collation orders.
	drives.sort_by(|a, b| a.node.cmp(&b.node));
	let glob = input.glob.as_deref().map(simple_glob).transpose()?;
	let mut matches = Vec::new();
	let mut unavailable = Vec::new();
	let mut reads = BTreeSet::new();
	let mut scanned = 0_u64;
	let mut next: Option<SearchCursor> = None;
	'drives: for drive in drives {
		if resume
			.as_ref()
			.is_some_and(|cursor| drive.node.as_str() < cursor.node.as_str())
		{
			continue;
		}
		let grant = match db::grant(access, &NodeName::parse(&drive.node)?).await {
			Ok(grant) if grant.authority().reads(drive.closed, "") => grant,
			Ok(_) | Err(Error::NotFound(_) | Error::ForbiddenBecause(_)) => {
				continue;
			}
			Err(error) => return Err(error),
		};
		let mut entries_query = db::snapshot(&drive, &grant.tenant, drive.head)?;
		db::readable(&mut entries_query, &grant);
		if let Some(prefix) = &input.path {
			let prefix = prefix.trim_matches('/');
			if !prefix.is_empty() {
				aidash_domain::registry::rules::validate_path(prefix)?;
				entries_query.cond_where(
					reinhardt::query::Condition::any()
						.add(db::col("path").eq(Expr::value(prefix)))
						.add(db::col("path").like(format!("{}/%", db::escape_like(prefix)))),
				);
			}
		}
		entries_query.order_by(Alias::new("path"), Order::Asc);
		let mut readable = BTreeMap::new();
		let mut entries = db::rows::<db::Entry>(access.tx.as_mut(), &entries_query).await?;
		entries.sort_by(|a, b| a.file.path.cmp(&b.file.path));
		for entry in entries {
			let path = entry.file.path.clone();
			if resume
				.as_ref()
				.is_some_and(|cursor| cursor.passed(&drive.node, &path))
			{
				continue;
			}
			let version = entry.file.added_in_version;
			if let std::collections::btree_map::Entry::Vacant(slot) = readable.entry(version) {
				slot.insert(db::producer_readable(access, &tenant, drive.id, version).await?);
			}
			if !readable[&version] || glob.as_ref().is_some_and(|glob| !glob.is_match(&path)) {
				continue;
			}
			let location = json!({"node": drive.node, "path": path, "version": version});
			if matches!(input.mode, SearchMode::Path) {
				if path.contains(&input.query) {
					if matches.len() + unavailable.len() >= limit {
						next = Some(SearchCursor {
							query: query.clone(),
							node: drive.node.clone(),
							path,
							line: 0,
						});
						break 'drives;
					}
					reads.insert(entry.id);
					matches.push(
						json!({"drive":location,"digest":entry.file.digest,"size":entry.file.size}),
					);
				}
				continue;
			}
			// A file without text says so; it is never skipped silently. Every
			// other file is read until it shows it is not UTF-8 text.
			if binary_media(&entry.file.media_type) {
				if matches.len() + unavailable.len() >= limit {
					next = Some(SearchCursor {
						query: query.clone(),
						node: drive.node.clone(),
						path,
						line: 0,
					});
					break 'drives;
				}
				unavailable.push(json!({"drive":location,"error":DriveItemError::NoText.explain(),"media_type":entry.file.media_type}));
				continue;
			}
			let start_line = resume
				.as_ref()
				.filter(|cursor| cursor.node == drive.node && cursor.path == path)
				.map_or(0, |cursor| cursor.line);
			let mut reader =
				tokio::io::BufReader::new(transfer::open(store, &grant, &entry, None).await?);
			let mut line = Vec::new();
			let mut index = 0_usize;
			loop {
				let read = bounded_line(&mut reader, &mut line).await?;
				let unreadable = match read {
					Line::End => break,
					Line::Read(_) => None,
					// One very long line, such as minified JSON, names its file
					// and the search goes on with the next one.
					Line::TooLong => Some(DriveItemError::LineTooLong),
				};
				index += 1;
				if unreadable.is_none() && index <= start_line {
					continue;
				}
				let unreadable = unreadable.or_else(|| {
					std::str::from_utf8(&line)
						.is_err()
						.then_some(DriveItemError::NoText)
				});
				if let Some(error) = unreadable {
					if matches.len() + unavailable.len() >= limit {
						next = Some(SearchCursor {
							query: query.clone(),
							node: drive.node.clone(),
							path: path.clone(),
							line: index - 1,
						});
						break 'drives;
					}
					unavailable
						.push(json!({"drive":location,"error":error.explain(),"line":index}));
					break;
				}
				let Line::Read(read) = read else {
					unreachable!("an unreadable line ended the file above")
				};
				scanned += read as u64;
				let text = std::str::from_utf8(&line).expect("checked above");
				let body = text.trim_end_matches(['\n', '\r']);
				let found = matcher
					.as_ref()
					.map_or_else(|| body.contains(&input.query), |regex| regex.is_match(body));
				if found {
					if matches.len() + unavailable.len() >= limit {
						next = Some(SearchCursor {
							query: query.clone(),
							node: drive.node.clone(),
							path: path.clone(),
							line: index - 1,
						});
						break 'drives;
					}
					reads.insert(entry.id);
					matches.push(json!({"drive":location,"digest":entry.file.digest,"line":index,"text":body.chars().take(SNIPPET_CHARS).collect::<String>()}));
				}
				if scanned >= SEARCH_SCAN_BYTES {
					next = Some(SearchCursor {
						query: query.clone(),
						node: drive.node.clone(),
						path: path.clone(),
						line: index,
					});
					break 'drives;
				}
			}
		}
	}
	db::record_reads(access, run, reads).await?;
	Ok(json!({
		"matches": matches,
		"unavailable": unavailable,
		"truncated": next.is_some(),
		"next_cursor": next.map(|cursor| cursor.encode()),
	}))
}

/// The longest line a Drive search holds: one line is read into memory whole,
/// so a file without line breaks cannot make the server hold all of it.
const SEARCH_LINE_BYTES: usize = 64 * 1024;

enum Line {
	End,
	Read(usize),
	TooLong,
}

/// Read the next line, with its line break, into `line`, holding at most
/// [`SEARCH_LINE_BYTES`] of it.
async fn bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
	reader: &mut R,
	line: &mut Vec<u8>,
) -> std::io::Result<Line> {
	use tokio::io::AsyncBufReadExt as _;
	line.clear();
	loop {
		let buffer = reader.fill_buf().await?;
		if buffer.is_empty() {
			return Ok(if line.is_empty() {
				Line::End
			} else {
				Line::Read(line.len())
			});
		}
		let end = buffer.iter().position(|byte| *byte == b'\n');
		let count = end.map_or(buffer.len(), |at| at + 1);
		if line.len() + count > SEARCH_LINE_BYTES {
			return Ok(Line::TooLong);
		}
		line.extend_from_slice(&buffer[..count]);
		reader.consume(count);
		if end.is_some() {
			return Ok(Line::Read(line.len()));
		}
	}
}

/// Media types whose files never hold searchable text.
fn binary_media(media_type: &str) -> bool {
	media_type.starts_with("image/")
		|| media_type.starts_with("audio/")
		|| media_type.starts_with("video/")
		|| matches!(
			media_type,
			"application/pdf" | "application/zip" | "application/gzip" | "application/x-tar"
		) || media_type.starts_with("application/vnd.")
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

pub(crate) async fn model_file(
	store: &Store,
	access: &mut Access,
	selection: &aidash_domain::media::DriveFileSelection,
) -> Result<(String, aidash_domain::provider::ContentPart)> {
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

fn simple_glob(pattern: &str) -> Result<regex::Regex> {
	if pattern.len() > 1024 {
		return Err(because(DriveReason::GlobTooLong));
	}
	let mut regex = String::from("^");
	let mut chars = pattern.chars().peekable();
	while let Some(ch) = chars.next() {
		match ch {
			'*' if chars.next_if_eq(&'*').is_some() => regex.push_str(".*"),
			'*' => regex.push_str("[^/]*"),
			'?' => regex.push_str("[^/]"),
			ch => regex.push_str(&regex::escape(&ch.to_string())),
		}
	}
	regex.push('$');
	regex::Regex::new(&regex).map_err(|error| {
		raise(DriveRefusal::PatternInvalid {
			detail: error.to_string(),
		})
	})
}

#[cfg(test)]
mod tests;
