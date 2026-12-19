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
	let Some(ContentPart::Audio { format, .. }) = parts.last() else {
		return None;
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
			)
		) {
			if matches!(selection, ModelMedia::ThreadAttachment(value) if !value.wav)
				&& matches!(parts.get(part), Some(ContentPart::Audio { format, .. }) if format != "wav")
			{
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
			ContentPart::Image { media_type, .. }
			| ContentPart::EncodedImage { media_type, .. } => ContentPart::Image {
				media_type: media_type.clone(),
				bytes: Vec::new(),
			},
			ContentPart::Audio { format, .. } => ContentPart::Audio {
				format: format.clone(),
				bytes: Vec::new(),
			},
		})
		.collect();
	let audio_format = |part: usize| match &parts[part] {
		ContentPart::Audio { format, .. } => format.as_str(),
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
	messages: &[(i64, Uuid, usize)],
	model: &ModelConfig,
) -> Result<HumanMediaBatch> {
	for (_, message, _) in messages {
		scope.authorize_message(thread, *message).await?;
	}
	load(scope, thread, messages, model).await
}
pub async fn load<S: MediaAttachments + ?Sized>(
	scope: &mut S,
	thread: Uuid,
	messages: &[(i64, Uuid, usize)],
	model: &ModelConfig,
) -> Result<HumanMediaBatch> {
	let mut parts = Vec::new();
	let mut documents = Vec::new();
	let mut accepted: Vec<(i64, Uuid, crate::ports::execution::media::MediaAttachment)> =
		Vec::new();
	let mut references = Vec::new();
	let mut memory = MediaMemory(0);
	let mut through_seq = None;
	let mut has_more = false;
	let request = run_media_budget_request(model, Vec::new());
	for (seq, id, headroom) in messages {
		let attachments = scope.attachments(thread, *id).await?;
		let size = attachments
			.iter()
			.map(|attachment| attachment.content.len() as u64)
			.fold(0, u64::saturating_add);
		if let Err(error) = memory.admit(size) {
			if through_seq.is_none() {
				return Err(error);
			}
			has_more = true;
			break;
		}
		// Admit whole messages. The model's declared cap and request headroom
		// apply to the combined, rendered batch.
		let old_len = accepted.len();
		for attachment in attachments {
			if attachment.size_bytes != attachment.content.len() as i64 {
				return Err(Error::Invalid("run media input size changed".into()));
			}
			if format!("{:x}", Sha256::digest(&attachment.content)) != attachment.sha256 {
				return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
			}
			if !attachment.media_type.starts_with("image/")
				&& !attachment.media_type.starts_with("audio/")
			{
				documents.push(ContentPart::Text(format!(
					"Run message {seq} attachment: {:?} ({} bytes). Open with file_read attachment_id={}",
					attachment.filename, attachment.size_bytes, attachment.id
				)));
				continue;
			}
			// Preserve the domain's MIME and signature error even if no route
			// accepts this attachment.
			ContentPart::from_media(&attachment.media_type, attachment.content.clone())?;
			accepted.push((*seq, *id, attachment));
		}
		let choice = select_renditions(model, &accepted);
		let Some(choice) = choice else {
			accepted.truncate(old_len);
			if through_seq.is_none() {
				return Err(Error::MediaRouteUnavailable {
					model: model.model_id.clone(),
					candidates: Vec::new(),
				});
			}
			has_more = true;
			break;
		};
		let mut proposed = documents.clone();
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
		if let Err(error) = check_limits(model, &proposed).and_then(|()| {
			request
				.ensure_fits_with_parts(*headroom, &proposed)
				.map_err(Error::from)
		}) {
			accepted.truncate(old_len);
			if through_seq.is_none() {
				return Err(error);
			}
			has_more = true;
			break;
		}
		parts = proposed;
		references = proposed_references;
		through_seq = Some(*seq);
	}
	Ok(HumanMediaBatch {
		references,
		parts,
		through_seq,
		has_more,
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

/// The most selected media one inference holds. It protects worker memory,
/// not a provider: the media sit in memory raw, base64-encoded and again in
/// the serialized request, about four copies, and a quarter of the worker's
/// 1 GiB limit (`deploy/helm/aidash/values.yaml`) leaves room for the rest of
/// the step (ADR 0146: a fixed resource, not a setting). It stays far above
/// what any provider accepts inline, so a provider still names its own limit
/// first (#1168 decision 12).
pub const MEDIA_MEMORY_BYTES: u64 = 256 * 1024 * 1024;

/// Counts the selected media's bytes against [`MEDIA_MEMORY_BYTES`].
struct MediaMemory(u64);

impl MediaMemory {
	/// Admits `bytes` more, before they are read where their size is known.
	fn admit(&mut self, bytes: u64) -> Result<()> {
		let total = self.0.saturating_add(bytes);
		if total > MEDIA_MEMORY_BYTES {
			return Err(Error::Invalid(format!(
				"MEDIA_MEMORY: the selected media need {total} bytes; one inference holds at most \
				 {MEDIA_MEMORY_BYTES} in worker memory. Select fewer or smaller files, or read a \
				 document a page at a time"
			)));
		}
		self.0 = total;
		Ok(())
	}
	fn remaining(&self) -> u64 {
		MEDIA_MEMORY_BYTES.saturating_sub(self.0)
	}
}

/// Resolve one inference's explicit file references and page images under its
/// current execution authority. A request of page images alone, the Run's own
/// evidence, needs no file access (ADR 0053).
pub async fn selected(
	scope: &mut dyn crate::ports::execution::media::SelectedMediaScope,
	request: MediaRequest<'_>,
) -> Result<Vec<ContentPart>> {
	let selections = request.selections();
	// Count provider limits once the attachments have known modalities.
	let mut memory = MediaMemory(0);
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
					if page.drive_entry.is_none() && page.reference_document.is_none())
		}) {
		scope.current_files().await?
	} else {
		Vec::new()
	};
	let mut parts = Vec::with_capacity(selections.len() * 2);
	for selection in selections {
		let (label, media_type, bytes) = match selection {
			ModelMedia::File(selection) => {
				let file = files
					.iter()
					.find(|file| file.file_id == selection.file_id)
					.ok_or_else(|| Error::NotFound("file unavailable".into()))?;
				if file.digest != selection.expected_digest {
					return Err(Error::Conflict("FILE_CHANGED".into()));
				}
				memory.admit(file.size)?;
				let bytes = scope.read(file.file_id).await?;
				// The size was admitted; a file that grew since counts in full.
				memory.admit((bytes.len() as u64).saturating_sub(file.size))?;
				(
					format!("Selected file: {}", file.path),
					file.media_type.clone(),
					bytes,
				)
			}
			ModelMedia::ScratchImage(selection) => {
				let (digest, bytes) = scope
					.scratch_snapshot(&selection.scratch_path, memory.remaining())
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
				memory.admit(bytes.len() as u64)?;
				(
					format!("Selected Scratch Space image: {}", selection.scratch_path),
					media_type.to_owned(),
					bytes,
				)
			}
			ModelMedia::DriveFile(selection) => {
				let (path, part) = scope.drive_file(selection).await?;
				memory.admit(part.memory_bytes() as u64)?;
				parts.push(ContentPart::Text(format!("Selected Drive file: {path}")));
				parts.push(part);
				continue;
			}
			ModelMedia::PageImage(selection) => {
				// The page shows a Reference file only while the Run can still
				// read it, and a Reference Document only to Runs of its Agent
				// version; a Drive source is checked by the scope (#1168).
				let readable = match (&selection.reference_document, selection.drive_entry) {
					(Some(source), _) => {
						scope
							.reference_document_readable(source, &selection.source_digest)
							.await?
					}
					(None, Some(_)) => true,
					(None, None) if selection.thread_attachment.is_some() => true,
					(None, None) => files
						.iter()
						.any(|file| file.digest == selection.source_digest),
				};
				if !readable {
					return Err(Error::NotFound("file unavailable".into()));
				}
				let bytes = scope.page_image(selection).await?;
				memory.admit(bytes.len() as u64)?;
				let path = &selection.source_path;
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
					scope.thread_attachment(selection).await?
				else {
					parts.push(ContentPart::Text(format!(
						"Thread Attachment unavailable: {} was deleted or is no longer accessible.",
						selection.attachment_id
					)));
					continue;
				};
				memory.admit(bytes.len() as u64)?;
				(
					format!("Selected Thread Attachment: {filename}"),
					media_type,
					bytes,
				)
			}
		};
		parts.push(ContentPart::Text(label));
		parts.push(ContentPart::from_media(&media_type, bytes)?);
	}
	Ok(parts)
}

pub fn limits(model: &ModelConfig, headroom: usize) -> MediaLimits {
	MediaLimits {
		tokens: headroom,
		images: model
			.max_images_per_request
			.map_or(usize::MAX, |cap| cap as usize),
		bytes: MEDIA_MEMORY_BYTES as usize,
	}
}

pub fn cost(input_format: InputFormat, parts: &[ContentPart]) -> Result<MediaLimits> {
	Ok(MediaLimits {
		tokens: ModelRequest::content_parts_reservation(parts, input_format)?,
		images: parts.iter().filter(|part| part.is_image()).count(),
		bytes: parts
			.iter()
			.map(ContentPart::memory_bytes)
			.fold(0, usize::saturating_add),
	})
}

pub fn check_limits(model: &ModelConfig, parts: &[ContentPart]) -> Result<()> {
	let mut limits = limits(model, usize::MAX);
	if !limits.admit(cost(InputFormat::for_model(model), parts)?) {
		return Err(Error::Invalid(
			"run media batch exceeds the image count or worker memory limit".into(),
		));
	}
	Ok(())
}

#[cfg(test)]
mod tests;
