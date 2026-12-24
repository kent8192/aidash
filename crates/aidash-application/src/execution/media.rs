//! Ordered media batches preserve message boundaries, integrity, budgets and exact route approval.
use crate::{
	Error, Result,
	ports::execution::{
		HumanMediaBatch, MediaRequest,
		media::{AuthorizedMediaScope, MediaAttachments},
	},
};
use aidash_domain::{
	media::{MediaLimits, MediaReference, ModelMedia, ThreadAttachmentSelection},
	model::ModelConfig,
	provider::{ContentPart, InputFormat, ModelContext, ModelRequest},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Whether opening this attachment gives the model its Image Description and
/// message text instead of the image: an image, for a model whose Registry
/// modalities do not include images (#622 decision 6).
pub fn describes_instead(model: &ModelConfig, media_type: &str) -> bool {
	media_type.starts_with("image/") && !model.modalities.iter().any(|item| item == "image")
}

/// Select the original format or a WAV rendition using the current route evidence.
pub fn thread_attachment_wav(model: &ModelConfig, media_type: &str) -> Result<bool> {
	if model.require_media_types([media_type]).is_ok()
		&& ContentPart::modality_for_media_type(media_type).is_ok()
	{
		return Ok(false);
	}
	if media_type.starts_with("audio/") && model.require_media_types(["audio/wav"]).is_ok() {
		return Ok(true);
	}
	Err(Error::Invalid(format!(
		"this model cannot read {media_type} through any current route"
	)))
}

/// A later selection can change the rendition after the earlier read was journaled.
pub fn replay_wav(
	model: &ModelConfig,
	selection: &ModelMedia,
	parts: &[ContentPart],
	admitted: &[&str],
) -> Option<ModelMedia> {
	let ModelMedia::ThreadAttachment(attachment) = selection else {
		return None;
	};
	let format = match parts.last()? {
		ContentPart::Audio { format, .. } => format.as_str(),
		ContentPart::Handle(handle) if handle.is_audio() => handle.route_format()?,
		_ => return None,
	};
	let accepts =
		|format: &str| model.has_current_media_route(admitted.iter().copied().chain([format]));
	if attachment.wav || format == "wav" || accepts(format) || !accepts("wav") {
		return None;
	}
	Some(ModelMedia::ThreadAttachment(ThreadAttachmentSelection {
		wav: true,
		..attachment.clone()
	}))
}

pub fn run_message_label(sequence: i64, filename: &str) -> ContentPart {
	ContentPart::Text(format!("Run message {sequence} attachment: {filename}"))
}

/// Whether the model may be shown an attachment of `media_type`: it reads that
/// modality, and a route is declared for the format, or for WAV where audio
/// converts. A route whose evidence expired still counts, so the batch waits
/// for new evidence instead of losing the media.
fn shows(model: &ModelConfig, media_type: &str) -> bool {
	let (Ok(modality), Ok(format)) = (
		ContentPart::modality_for_media_type(media_type),
		ContentPart::format_for_media_type(media_type),
	) else {
		return false;
	};
	let declared = |format: &str| {
		model
			.media_routes
			.iter()
			.any(|route| route.formats.iter().any(|accepted| accepted == format))
	};
	model.modalities.iter().any(|item| item == modality)
		&& (model.uses_plan_connection()
			|| model.media_routes.is_empty()
			|| declared(format)
			|| (modality == "audio" && declared("wav")))
}

/// What stands in for an attachment the model is not shown (#1443): what it
/// is, and the tools that open it.
fn attachment_reference(
	model: &ModelConfig,
	sequence: i64,
	id: Uuid,
	filename: &str,
	media_type: &str,
	size_bytes: i64,
) -> ContentPart {
	let description = if describes_instead(model, media_type) {
		" thread_read with kind=attachment and representation=model_input gives its Image Description."
	} else {
		""
	};
	ContentPart::Text(format!(
		"Run message {sequence} attachment: {filename:?} ({media_type}, {size_bytes} bytes) is not shown here.{description} To open the file, copy it into the Scratch Space with attachment_copy id={id} and read the copy there."
	))
}

/// Split the first message's media when no single route takes all of it: in
/// order, what one route takes together, and the rest. `None` when one of them
/// has no current route at all, which waits for new route evidence.
fn split_by_route<T>(
	media: Vec<T>,
	select: impl Fn(&[T]) -> Option<Vec<bool>>,
) -> Option<(Vec<T>, Vec<T>)> {
	let (mut kept, mut left) = (Vec::new(), Vec::new());
	for item in media {
		select(std::slice::from_ref(&item))?;
		kept.push(item);
		if select(&kept).is_none() {
			left.extend(kept.pop());
		}
	}
	Some((kept, left))
}

/// Find a shared current route for explicitly selected media, converting only
/// Thread audio when needed. A deleted selection contributes a text notice.
pub fn route_selected_renditions(
	model: &ModelConfig,
	selections: &[aidash_domain::media::ModelMedia],
	parts: &[ContentPart],
) -> Option<Vec<aidash_domain::media::ModelMedia>> {
	use aidash_domain::media::ModelMedia;
	let mut candidates = Vec::new();
	let mut part = 0;
	for (index, selection) in selections.iter().enumerate() {
		if !matches!(parts.get(part), Some(ContentPart::Text(_))) {
			return None;
		}
		part += 1;
		if matches!(
			parts.get(part),
			Some(
				ContentPart::Image { .. }
					| ContentPart::EncodedImage { .. }
					| ContentPart::Audio { .. }
					| ContentPart::Handle(_)
			)
		) {
			if matches!(selection, ModelMedia::ThreadAttachment(value) if !value.wav)
				&& parts.get(part).is_some_and(|p| {
					p.route_format().is_some() && !p.is_image() && p.route_format() != Some("wav")
				}) {
				candidates.push((index, part));
			}
			part += 1;
		}
	}
	if part != parts.len() {
		return None;
	}
	let formats: Vec<_> = parts
		.iter()
		.map(|part| match part {
			ContentPart::Text(_) => ContentPart::Text(String::new()),
			part if part.is_image() => ContentPart::Image {
				media_type: part.route_format().unwrap_or("image/png").to_owned(),
				bytes: Vec::new(),
			},
			part => ContentPart::Audio {
				format: part.route_format().unwrap_or("wav").to_owned(),
				bytes: Vec::new(),
			},
		})
		.collect();
	let audio_format = |part: usize| match &parts[part] {
		ContentPart::Audio { format, .. } => format.as_str(),
		ContentPart::Handle(handle) if handle.is_audio() => handle.route_format().unwrap_or("wav"),
		_ => unreachable!("a candidate is an audio part"),
	};
	let plans = conversion_plans(candidates.iter().map(|(_, part)| audio_format(*part)))?;
	for converts in plans {
		let mut proposed = formats.clone();
		let mut selected = selections.to_vec();
		for (selection, part) in &candidates {
			if converts.contains(audio_format(*part)) {
				if let ContentPart::Audio { format, .. } = &mut proposed[*part] {
					*format = "wav".into();
				}
				if let ModelMedia::ThreadAttachment(value) = &mut selected[*selection] {
					value.wav = true;
				}
			}
		}
		if model.has_current_media_route_for_parts(&proposed) {
			return Some(selected);
		}
	}
	None
}

/// Choose the minimal set of audio format conversions to WAV so one current
/// route covers all `selections` using cached route-format metadata only
/// (without reloading previously selected items from `BlobStore`).
pub fn route_selected_renditions_for_formats(
	model: &ModelConfig,
	selections: &[aidash_domain::media::ModelMedia],
	formats: &[Option<&str>],
) -> Option<Vec<aidash_domain::media::ModelMedia>> {
	if selections.len() != formats.len() {
		return None;
	}
	let candidates: Vec<(usize, &str)> = selections
		.iter()
		.zip(formats.iter())
		.enumerate()
		.filter_map(|(index, (selection, format))| {
			let format = (*format)?;
			if matches!(selection, ModelMedia::ThreadAttachment(value) if !value.wav)
				&& format != "wav"
				&& !format.starts_with("image/")
			{
				Some((index, format))
			} else {
				None
			}
		})
		.collect();
	let plans = conversion_plans(candidates.iter().map(|(_, format)| *format))?;
	for converts in plans {
		let mut selected = selections.to_vec();
		let mut proposed = Vec::with_capacity(formats.len());
		for (index, format) in formats.iter().enumerate() {
			let Some(format) = *format else { continue };
			if candidates
				.iter()
				.any(|(ci, cf)| *ci == index && converts.contains(cf))
			{
				proposed.push("wav");
				if let ModelMedia::ThreadAttachment(value) = &mut selected[index] {
					value.wav = true;
				}
			} else {
				proposed.push(format);
			}
		}
		if model.has_current_media_route(proposed) {
			return Some(selected);
		}
	}
	None
}

/// The sets of audio formats to convert to WAV, fewest converted files first.
/// A route accepts or refuses a request by the formats it carries, so
/// converting only some files of a format never helps: plans choose among
/// the distinct formats, which the supported media types keep few, never
/// among the files, whose number has no cap (#1168 decision 12).
fn conversion_plans<'a>(
	formats: impl Iterator<Item = &'a str> + Clone,
) -> Option<Vec<std::collections::BTreeSet<&'a str>>> {
	let distinct: Vec<&str> = formats
		.clone()
		.collect::<std::collections::BTreeSet<_>>()
		.into_iter()
		.collect();
	// Every audio media type was validated against the supported formats, so
	// this only guards the enumeration below.
	if distinct.len() > 16 {
		return None;
	}
	let mut plans: Vec<std::collections::BTreeSet<&str>> = (0..(1_u32 << distinct.len()))
		.map(|plan| {
			distinct
				.iter()
				.enumerate()
				.filter(|(bit, _)| plan & (1 << bit) != 0)
				.map(|(_, format)| *format)
				.collect()
		})
		.collect();
	plans.sort_by_key(|plan| {
		formats
			.clone()
			.filter(|format| plan.contains(format))
			.count()
	});
	Some(plans)
}
/// Conservative media pre-admission in the selected provider input shape.
/// Native labels use the same provenance envelopes as the final request.
pub fn admission_request(
	model: &ModelConfig,
	context: serde_json::Value,
	content_parts: Vec<ContentPart>,
) -> ModelRequest {
	let input_format = InputFormat::for_model(model);
	let context = ModelContext::native_data(&context);
	ModelRequest {
		context,
		content_parts,
		input_format,
		..Default::default()
	}
}

/// Budget Native media with the same wire framing as a Run request.
pub(super) fn run_media_budget_request(
	model: &ModelConfig,
	content_parts: Vec<ContentPart>,
) -> ModelRequest {
	let input_format = InputFormat::for_model(model);
	let context = ModelContext::Native(aidash_domain::projection::native::native_context(
		&Default::default(),
		&Value::Null,
	));
	ModelRequest {
		input_format,
		context,
		content_parts,
		..Default::default()
	}
}
pub async fn authorized<S: AuthorizedMediaScope + ?Sized>(
	scope: &mut S,
	thread: Uuid,
	messages: &[(i64, Uuid)],
	model: &ModelConfig,
) -> Result<HumanMediaBatch> {
	for (_, message) in messages {
		scope.authorize_message(thread, *message).await?;
	}
	load(scope, thread, messages, model).await
}
fn original_handle(
	meta: &crate::ports::execution::media::MediaAttachmentMeta,
) -> aidash_domain::media::MediaHandle {
	aidash_domain::media::MediaHandle {
		media_type: meta.media_type.clone(),
		size_bytes: meta.size_bytes as u64,
		sha256: meta.sha256.clone(),
		source: meta.source.clone(),
		rendition: aidash_domain::media::MediaRendition::Original,
		anchor: None,
	}
}
pub async fn load<S: MediaAttachments + ?Sized>(
	scope: &mut S,
	thread: Uuid,
	messages: &[(i64, Uuid)],
	model: &ModelConfig,
) -> Result<HumanMediaBatch> {
	let mut parts = Vec::new();
	let mut accepted_handles: Vec<(
		i64,
		Uuid,
		crate::ports::execution::media::MediaAttachmentMeta,
	)> = Vec::new();
	let mut accepted: Vec<(i64, Uuid, crate::ports::execution::media::MediaAttachment)> =
		Vec::new();
	let mut references = Vec::new();
	// References to the attachments the model is not shown. They follow the
	// media, whose labels and contents pair up with `references` by position.
	let mut notices = Vec::new();
	let mut not_shown = Vec::new();
	let mut withheld = Vec::new();
	let unavailable = || Error::MediaRouteUnavailable {
		model: model.model_id.clone(),
		candidates: Vec::new(),
	};
	let mut through_seq = None;
	let mut has_more = false;
	let mut use_handles: Option<bool> = None;

	for (seq, id) in messages {
		let refer_meta = |meta: &crate::ports::execution::media::MediaAttachmentMeta| {
			let (name, media_type) = (&meta.filename, &meta.media_type);
			attachment_reference(model, *seq, meta.id, name, media_type, meta.size_bytes)
		};
		let refer = |file: &crate::ports::execution::media::MediaAttachment| {
			let (name, media_type) = (&file.filename, &file.media_type);
			attachment_reference(model, *seq, file.id, name, media_type, file.size_bytes)
		};
		let metas = if use_handles == Some(false) {
			None
		} else {
			scope.attachment_metas(thread, *id).await?
		};
		if let Some(metas) = metas {
			use_handles = Some(true);
			let old_len = accepted_handles.len();
			for meta in metas {
				if meta.size_bytes < 0 {
					return Err(Error::Invalid("run media input size changed".into()));
				}
				// Validate only the 12-byte magic header signature and metadata
				// without loading full attachment bytes into worker memory (ADR 0246).
				let is_media = ContentPart::modality_for_media_type(&meta.media_type).is_ok();
				if let Some(header) = &meta.header
					&& is_media
				{
					aidash_domain::provider::validate_media_header(&meta.media_type, header)?;
				}
				if !aidash_domain::media::valid_sha256_hex(&meta.sha256) {
					return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
				}
				if !shows(model, &meta.media_type) {
					notices.push(refer_meta(&meta));
					if is_media && meta.header.is_none() {
						not_shown.push(original_handle(&meta));
					}
					continue;
				}
				accepted_handles.push((*seq, *id, meta));
			}
			let mut choice = select_renditions_meta(model, &accepted_handles);
			if choice.is_none() && through_seq.is_none() {
				let (kept, left) = split_by_route(accepted_handles, |media| {
					select_renditions_meta(model, media)
				})
				.ok_or_else(unavailable)?;
				notices.extend(left.iter().map(|(_, _, meta)| refer_meta(meta)));
				not_shown.extend(
					left.iter()
						.filter(|(_, _, meta)| meta.header.is_none())
						.map(|(_, _, meta)| original_handle(meta)),
				);
				accepted_handles = kept;
				choice = select_renditions_meta(model, &accepted_handles);
			}
			let Some(choice) = choice else {
				accepted_handles.truncate(old_len);
				has_more = true;
				break;
			};
			let mut proposed = Vec::new();
			let mut proposed_references = Vec::with_capacity(accepted_handles.len());
			for (index, (sequence, message_id, meta)) in accepted_handles.iter().enumerate() {
				let wav = choice[index];
				proposed_references.push((
					*sequence,
					MediaReference {
						selection: ModelMedia::ThreadAttachment(ThreadAttachmentSelection {
							attachment_id: meta.id,
							message_id: *message_id,
							expected_digest: meta.sha256.clone(),
							wav,
						}),
						name: meta.filename.clone(),
						audio: meta.media_type.starts_with("audio/"),
						unavailable: false,
						format: None,
					},
				));
				let handle = if wav {
					scope
						.wav_rendition_handle(thread, meta, *message_id)
						.await?
						.ok_or_else(|| Error::NotFound("WAV rendition unavailable".into()))?
				} else {
					original_handle(meta)
				};
				proposed.push(run_message_label(*sequence, &meta.filename));
				proposed.push(ContentPart::Handle(Box::new(handle)));
			}
			if let Err(error) = check_limits(model, &proposed) {
				accepted_handles.truncate(old_len);
				if through_seq.is_none() {
					return Err(error);
				}
				has_more = true;
				break;
			}
			parts = proposed;
			parts.extend(notices.iter().cloned());
			withheld.clone_from(&not_shown);
			references = proposed_references;
			through_seq = Some(*seq);
			continue;
		}
		use_handles = Some(false);
		let attachments = scope.attachments(thread, *id).await?;
		// Admit whole messages. Image count and route limits apply to the
		// combined, rendered batch. Media bytes stream under the process-wide
		// working-memory budget rather than per-step MEDIA_MEMORY_BYTES (ADR 0246).
		let old_len = accepted.len();
		for attachment in attachments {
			if attachment.size_bytes != attachment.content.len() as i64 {
				return Err(Error::Invalid("run media input size changed".into()));
			}
			if format!("{:x}", Sha256::digest(&attachment.content)) != attachment.sha256 {
				return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
			}
			// Preserve the domain's signature error even if no route accepts
			// this attachment.
			if ContentPart::modality_for_media_type(&attachment.media_type).is_ok() {
				ContentPart::from_media(&attachment.media_type, attachment.content.clone())?;
			}
			if !shows(model, &attachment.media_type) {
				notices.push(refer(&attachment));
				continue;
			}
			accepted.push((*seq, *id, attachment));
		}
		let mut choice = select_renditions(model, &accepted);
		if choice.is_none() && through_seq.is_none() {
			let (kept, left) = split_by_route(accepted, |media| select_renditions(model, media))
				.ok_or_else(unavailable)?;
			notices.extend(left.iter().map(|(_, _, file)| refer(file)));
			accepted = kept;
			choice = select_renditions(model, &accepted);
		}
		let Some(choice) = choice else {
			accepted.truncate(old_len);
			has_more = true;
			break;
		};
		let mut proposed = Vec::new();
		let mut proposed_references = Vec::with_capacity(accepted.len());
		for (index, (sequence, message_id, attachment)) in accepted.iter().enumerate() {
			let wav = choice[index];
			proposed_references.push((
				*sequence,
				MediaReference {
					selection: ModelMedia::ThreadAttachment(ThreadAttachmentSelection {
						attachment_id: attachment.id,
						message_id: *message_id,
						expected_digest: attachment.sha256.clone(),
						wav,
					}),
					name: attachment.filename.clone(),
					audio: attachment.media_type.starts_with("audio/"),
					unavailable: false,
					format: None,
				},
			));
			let bytes = if wav {
				scope.wav_rendition(thread, attachment).await?
			} else {
				attachment.content.clone()
			};
			proposed.push(run_message_label(*sequence, &attachment.filename));
			proposed.push(ContentPart::from_media(
				if wav {
					"audio/wav"
				} else {
					&attachment.media_type
				},
				bytes,
			)?);
		}
		if let Err(error) = check_limits(model, &proposed) {
			accepted.truncate(old_len);
			if through_seq.is_none() {
				return Err(error);
			}
			has_more = true;
			break;
		}
		parts = proposed;
		parts.extend(notices.iter().cloned());
		references = proposed_references;
		through_seq = Some(*seq);
	}
	Ok(HumanMediaBatch {
		references,
		parts,
		withheld,
		through_seq,
		has_more,
	})
}

fn select_renditions_meta(
	model: &ModelConfig,
	attachments: &[(
		i64,
		Uuid,
		crate::ports::execution::media::MediaAttachmentMeta,
	)],
) -> Option<Vec<bool>> {
	let convertible = |media_type: &str| {
		media_type.starts_with("audio/") && !matches!(media_type, "audio/wav" | "audio/x-wav")
	};
	let candidates = attachments
		.iter()
		.map(|(_, _, attachment)| attachment.media_type.as_str())
		.filter(|media_type| convertible(media_type));
	conversion_plans(candidates)?
		.into_iter()
		.map(|converts| {
			attachments
				.iter()
				.map(|(_, _, attachment)| converts.contains(attachment.media_type.as_str()))
				.collect::<Vec<_>>()
		})
		.find(|wav| {
			let formats = attachments
				.iter()
				.zip(wav)
				.map(|((_, _, attachment), wav)| {
					if *wav {
						"audio/wav"
					} else {
						attachment.media_type.as_str()
					}
				});
			model.require_media_types(formats).is_ok()
		})
}

/// Find one current route for the whole batch, preferring fewer conversions.
/// Which attachments to send as WAV, by index, so one current route accepts
/// the whole batch with the fewest conversions.
fn select_renditions(
	model: &ModelConfig,
	attachments: &[(i64, Uuid, crate::ports::execution::media::MediaAttachment)],
) -> Option<Vec<bool>> {
	let convertible = |media_type: &str| {
		media_type.starts_with("audio/") && !matches!(media_type, "audio/wav" | "audio/x-wav")
	};
	let candidates = attachments
		.iter()
		.map(|(_, _, attachment)| attachment.media_type.as_str())
		.filter(|media_type| convertible(media_type));
	conversion_plans(candidates)?
		.into_iter()
		.map(|converts| {
			attachments
				.iter()
				.map(|(_, _, attachment)| converts.contains(attachment.media_type.as_str()))
				.collect::<Vec<_>>()
		})
		.find(|wav| {
			let formats = attachments
				.iter()
				.zip(wav)
				.map(|((_, _, attachment), wav)| {
					if *wav {
						"audio/wav"
					} else {
						attachment.media_type.as_str()
					}
				});
			model.require_media_types(formats).is_ok()
		})
}

/// Resolve one inference's explicit file references and page images under its
/// current execution authority. A request of page images alone, the Run's own
/// evidence, needs no file access (ADR 0053).
///
/// Per-step `MEDIA_MEMORY_BYTES` (256 MiB) is retired under ADR 0246: media
/// stream from reopenable [`aidash_domain::media::MediaHandle`]s under the
/// process-wide working-memory and disk-spool budgets.
pub async fn selected(
	outside: &mut crate::OutsideTx,
	scope: &mut dyn crate::ports::execution::media::SelectedMediaScope,
	request: MediaRequest<'_>,
) -> Result<Vec<ContentPart>> {
	let selections = request.selections();
	if selections.iter().any(|selection| {
        matches!(selection, ModelMedia::File(file) if file.thread_id.is_some() || file.area_id.is_some())
    }) {
        return Err(Error::NotFound("file unavailable".into()));
    }
	// Only page images, the Run's own evidence, skip the file authority; an
	// empty request still requires it.
	let files = if selections.is_empty()
		|| selections.iter().any(|selection| {
			matches!(selection, ModelMedia::File(_))
				|| matches!(selection, ModelMedia::PageImage(page)
					if matches!( page.origin,aidash_domain::media::PageImageOrigin::Reference{..}))
		}) {
		scope.current_files(outside).await?
	} else {
		Vec::new()
	};
	let mut parts = Vec::with_capacity(selections.len() * 2);
	let mut raw_bytes: usize = 0;
	for selection in selections {
		match scope.resolve_handle(outside, selection, &files).await? {
			crate::ports::execution::media::HandleResolution::Handle(label, handle) => {
				handle.validate_metadata()?;
				parts.push(ContentPart::Text(label));
				parts.push(ContentPart::Handle(handle));
				continue;
			}
			crate::ports::execution::media::HandleResolution::Unavailable => {
				if let ModelMedia::ThreadAttachment(attachment) = selection {
					parts.push(ContentPart::Text(format!(
						"Thread Attachment unavailable: {} was deleted or is no longer accessible.",
						attachment.attachment_id
					)));
					continue;
				}
				return Err(Error::NotFound("file unavailable".into()));
			}
			crate::ports::execution::media::HandleResolution::Unsupported => {}
		}
		let (label, media_type, bytes) = match selection {
			ModelMedia::File(selection) => {
				let file = files
					.iter()
					.find(|file| file.file_id == selection.file_id)
					.ok_or_else(|| Error::NotFound("file unavailable".into()))?;
				if file.digest != selection.expected_digest {
					return Err(Error::Conflict("FILE_CHANGED".into()));
				}
				let bytes = scope.read(file.file_id).await?;
				(
					format!("Selected file: {}", file.path),
					file.media_type.clone(),
					bytes,
				)
			}
			ModelMedia::ScratchImage(selection) => {
				let remaining = RAW_MEDIA_MEMORY_BYTES.saturating_sub(raw_bytes) as u64;
				let (digest, bytes) = scope
					.scratch_snapshot(outside, &selection.scratch_path, remaining)
					.await?;
				// A complete new version is distinct from a change during the read.
				if digest != selection.expected_digest {
					return Err(match request {
						MediaRequest::Selected(_) => Error::Conflict("FILE_CHANGED".into()),
						MediaRequest::Replay(_) => Error::NotFound("Scratch image version".into()),
					});
				}
				let media_type =
					aidash_domain::provider::detect_image(&bytes).ok_or_else(|| {
						Error::Invalid("Scratch Space file must be a supported image".into())
					})?;
				(
					format!("Selected Scratch Space image: {}", selection.scratch_path),
					media_type.to_owned(),
					bytes,
				)
			}
			ModelMedia::DriveFile(selection) => {
				let (path, part) = scope.drive_file(selection).await?;
				raw_bytes = raw_bytes.saturating_add(part.memory_bytes());
				if raw_bytes > RAW_MEDIA_MEMORY_BYTES {
					return Err(Error::Invalid(
						"selected raw-byte media exceeds the worker fallback memory limit".into(),
					));
				}
				parts.push(ContentPart::Text(format!("Selected Drive file: {path}")));
				parts.push(part);
				continue;
			}
			ModelMedia::PageImage(selection) => {
				// The page shows a Reference file only while the Run can still
				// read it, and a Reference Document only to Runs of its Agent
				// version; a Drive source is checked by the scope (#1168).
				use aidash_domain::media::PageImageOrigin::*;
				let readable = match &selection.origin {
					ReferenceDocument { source, .. } => {
						scope
							.reference_document_readable(outside, source, &selection.source_digest)
							.await?
					}
					Drive { .. } | ThreadAttachment { .. } => true,
					Reference { path } => files
						.iter()
						.any(|file| file.path == *path && file.digest == selection.source_digest),
				};
				if !readable {
					return Err(Error::NotFound("file unavailable".into()));
				}
				let bytes = scope.page_image(selection).await?;
				let path = selection.origin.source_ref();
				let page = selection.page;
				let label = match selection.visual.as_ref() {
					Some(visual) if let Some(sheet) = &visual.sheet => match &visual.cell_range {
						Some(cells) => format!("{path}, {sheet}!{cells}"),
						None => format!("Printed page {page} of {path}, sheet {sheet}"),
					},
					_ => format!(
						"Page {page} of {path} (drawn at {} dpi)",
						aidash_domain::capabilities::extraction::PAGE_IMAGE_DPI
					),
				};
				(
					label,
					aidash_domain::capabilities::extraction::PAGE_IMAGE_MEDIA_TYPE.to_owned(),
					bytes,
				)
			}
			ModelMedia::ThreadAttachment(selection) => {
				let Some((filename, media_type, bytes)) =
					scope.thread_attachment(outside, selection).await?
				else {
					parts.push(ContentPart::Text(format!(
						"Thread Attachment unavailable: {} was deleted or is no longer accessible.",
						selection.attachment_id
					)));
					continue;
				};
				(
					format!("Selected Thread Attachment: {filename}"),
					media_type,
					bytes,
				)
			}
		};
		raw_bytes = raw_bytes.saturating_add(bytes.len());
		if raw_bytes > RAW_MEDIA_MEMORY_BYTES {
			return Err(Error::Invalid(
				"selected raw-byte media exceeds the worker fallback memory limit".into(),
			));
		}
		parts.push(ContentPart::Text(label));
		parts.push(ContentPart::from_media(&media_type, bytes)?);
	}
	Ok(parts)
}

/// Fallback per-step RAM cap for media paths that still materialize raw bytes
/// instead of streaming [`aidash_domain::media::MediaHandle`]s (e.g. remote
/// Thread Attachment WAV conversion). Streaming handles report 0 `memory_bytes`
/// and remain bounded process-wide by `WorkingMemoryBudget` (ADR 0246).
pub const RAW_MEDIA_MEMORY_BYTES: usize = 256 * 1024 * 1024;

pub fn limits(model: &ModelConfig) -> MediaLimits {
	MediaLimits {
		images: model
			.max_images_per_request
			.map_or(usize::MAX, |cap| cap as usize),
		// Streaming handles report 0 `memory_bytes`; this cap only bounds
		// raw-byte fallback paths until all paths stream from spool/handles.
		bytes: RAW_MEDIA_MEMORY_BYTES,
	}
}

pub fn cost(parts: &[ContentPart]) -> MediaLimits {
	MediaLimits {
		images: parts.iter().filter(|part| part.is_image()).count(),
		bytes: parts
			.iter()
			.map(ContentPart::memory_bytes)
			.fold(0, usize::saturating_add),
	}
}

pub fn check_limits(model: &ModelConfig, parts: &[ContentPart]) -> Result<()> {
	let limits = limits(model);
	let batch = cost(parts);
	if batch.images > limits.images {
		return Err(Error::Invalid(
			"run media batch exceeds the model's image count limit".into(),
		));
	}
	if batch.bytes > limits.bytes {
		return Err(Error::Invalid(
			"run media batch exceeds the worker raw-byte fallback memory limit".into(),
		));
	}
	Ok(())
}

#[cfg(test)]
mod tests;
