use std::collections::BTreeSet;

use aidash_application::{
	Error, Result,
	execution::media,
	ports::cache::MediaOmissions,
	ports::execution::{ExecutionAuthority, MediaRequest},
};
use aidash_domain::{
	context::{Context, ContextEvent},
	media::{
		MediaKey, MediaOmission, MediaReference, MediaReplay, ModelMedia, PageImageSelection,
		eviction_start,
	},
	model::ModelConfig,
	provider::{ContentPart, ModelRequest},
};

use super::ResolvedMedia;

/// An attachment can be visible to the tool even when the Home refuses
/// the bytes. Name the omission from the tool's authorized metadata, since
/// a text-only resolution has neither a media label nor a modality.
pub(super) fn tool_reference(
	selection: ModelMedia,
	parts: &[ContentPart],
	result: Option<&serde_json::Value>,
) -> MediaReference {
	let mut reference = reference(selection, parts);
	if reference.unavailable
		&& let ModelMedia::ThreadAttachment(attachment) = &reference.selection
		&& let Some(metadata) = result.and_then(|data| data.get("metadata"))
		&& let Ok(file) =
			serde_json::from_value::<aidash_domain::media::ThreadAttachment>(metadata.clone())
		&& file.id == attachment.attachment_id
	{
		reference.name = file.filename;
		reference.audio = file.media_type.starts_with("audio/");
	}
	reference
}

pub(super) fn reference(selection: ModelMedia, parts: &[ContentPart]) -> MediaReference {
	let name = match &selection {
		ModelMedia::PageImage(page) => {
			format!("Page {} of {}", page.page, page.origin.source_ref())
		}
		_ => parts
			.iter()
			.rev()
			.find_map(|part| {
				let ContentPart::Text(label) = part else {
					return None;
				};
				Some(
					label
						.split_once(": ")
						.map_or(label.as_str(), |(_, name)| name)
						.to_owned(),
				)
			})
			.unwrap_or_else(|| "Selected media".into()),
	};
	MediaReference {
		selection,
		name,
		audio: parts
			.last()
			.is_some_and(|part| part.route_format().is_some() && !part.is_image()),
		unavailable: !parts.iter().any(|part| part.route_format().is_some()),
		format: parts
			.iter()
			.rev()
			.find_map(ContentPart::route_format)
			.map(str::to_owned),
	}
}

#[derive(Default)]
pub(super) struct Selection {
	pub pending: BTreeSet<MediaKey>,
	pub delivered: Vec<ModelMedia>,
	pub omitted: Vec<(MediaKey, MediaOmission)>,
}
/// Independent of the tool call ID, anchor, and appended conversation.
/// A new source, rendition, route or materially rebuilt projection can try again.
pub(super) fn reread_key(context: &Context, model: &ModelConfig, selection: &ModelMedia) -> String {
	use aidash_domain::registry::rules::digest;
	use serde_json::json;
	let item = match selection {
		ModelMedia::PageImage(p) => json!([p.source_digest, p.page, p.visual, p.page_image]),
		other => json!(other),
	};
	digest(&json!([
		item,
		model.provider,
		model.provider_credential,
		model.plan_connection,
		model.model_id,
		model.endpoint,
		model.wire_api,
		model.provider_route,
		model.media_routes,
		context.compactions,
		context.exposure.visible_generation(),
		context.independent_pages
	]))
}

pub(super) fn bind_new(
	context: &mut Context,
	selections: &[ModelMedia],
	media: &mut ResolvedMedia,
	request: &mut ModelRequest,
	limit: usize,
	model: &ModelConfig,
) -> Selection {
	let tool_anchors = context
		.history
		.iter()
		.enumerate()
		.rev()
		.filter(|(_, entry)| matches!(entry.event, ContextEvent::Tool { .. }))
		.filter_map(|(index, entry)| Some((index, entry.media().next()?)))
		.collect::<Vec<_>>();
	let mut pending = BTreeSet::new();
	// A reread produces a new anchor even when it selects the same immutable bytes.
	let keys = selections
		.iter()
		.rev()
		.map(|selection| {
			let (index, anchor) = tool_anchors.iter().find(|(_, anchor)| {
				!pending.contains(&anchor.key) && anchor.reference.selection.same_source(selection)
			})?;
			// A later read may have switched earlier audio to WAV. Keep the
			// admitted rendition in the projection at this particular read.
			if !media.defer_selected
				&& anchor.reference.selection != *selection
				&& let ContextEvent::Tool {
					media: Some(reference),
					..
				} = &mut context.history[*index].event
			{
				reference.selection.clone_from(selection);
			}
			pending.insert(anchor.key);
			Some(anchor.key)
		})
		.collect::<Vec<_>>();

	let mut delivered = Vec::new();
	let mut omitted = Vec::new();
	let mut parts = std::mem::take(&mut media.parts);
	let human_parts = parts.split_off(media.selected_part_count);
	if !parts.is_empty() {
		let mut parts = parts.into_iter().peekable();
		for (index, key) in keys.into_iter().rev().enumerate() {
			let Some(label) = parts.next() else { break };
			let mut group = vec![label];
			if parts
				.peek()
				.is_some_and(|part| part.route_format().is_some())
			{
				group.extend(parts.next());
			}
			let reason = if group.len() == 1 {
				Some(MediaOmission::Unavailable)
			} else if context.rejected_media.contains(&reread_key(
				context,
				model,
				&selections[index],
			)) {
				Some(MediaOmission::TooLarge)
			} else if delivered.len() >= limit {
				Some(
					if limit == 0 && !omitted.iter().any(|(_, r)| *r == MediaOmission::TooLarge) {
						MediaOmission::TooLarge
					} else {
						MediaOmission::Limit
					},
				)
			} else {
				None
			};
			if let Some(reason) = reason {
				if let Some((_, anchor)) = tool_anchors
					.iter()
					.find(|(_, anchor)| Some(anchor.key) == key)
				{
					group = vec![anchor.reference.omission(reason)];
					omitted.push((anchor.key, reason));
				} else if group.len() > 1 {
					group = vec![ContentPart::Text(
						"[This media could not fit in the rejected request. Do not retry this item unchanged. Choose a smaller input.]"
							.into(),
					)];
				}
			} else {
				delivered.push(selections[index].clone());
			}
			place(request, key, group);
		}
		request.content_parts.extend(parts);
	}

	let message_anchors = context
		.history
		.iter()
		.filter(|entry| matches!(entry.event, ContextEvent::Evidence { .. }))
		.flat_map(|entry| entry.media())
		.collect::<Vec<_>>();
	let mut human_parts = human_parts.into_iter();
	for (_, reference) in &media.human_references {
		let key = message_anchors
			.iter()
			.find(|anchor| anchor.reference == *reference && !pending.contains(&anchor.key))
			.map(|anchor| anchor.key);
		if let Some(key) = key {
			pending.insert(key);
		}
		place(request, key, human_parts.by_ref().take(2));
	}
	request.content_parts.extend(human_parts);
	Selection {
		pending,
		delivered,
		omitted,
	}
}

fn place(
	request: &mut ModelRequest,
	key: Option<MediaKey>,
	parts: impl IntoIterator<Item = ContentPart>,
) {
	let start = request.content_parts.len();
	request.content_parts.extend(parts);
	if let Some(key) = key {
		request
			.media_anchors
			.insert(key, start..request.content_parts.len());
	}
}

pub(super) struct Replay {
	pub state: MediaReplay,
	pub omissions: MediaOmissions,
}

pub(super) async fn replay(
	outside: &mut aidash_application::OutsideTx,
	context: &Context,
	guard: Option<&dyn ExecutionAuthority>,
	model: &ModelConfig,
	selection: &Selection,
	request: &mut ModelRequest,
) -> Result<Replay> {
	let pending = &selection.pending;
	let mut omissions = MediaOmissions::default();
	let mut replay = context.media_replay.clone();
	let anchors = context
		.history
		.iter()
		.flat_map(|entry| entry.media())
		.map(|anchor| (anchor.key, anchor.reference))
		.collect::<std::collections::BTreeMap<_, _>>();
	if !context.is_independent_reading() {
		replay.omitted.retain(|(key, _)| anchors.contains_key(key));
	}
	for (key, reason) in &replay.omitted {
		if !pending.contains(key)
			&& let Some(reference) = anchors.get(key)
		{
			place(request, Some(*key), [reference.omission(*reason)]);
		}
	}
	replay.omitted.extend_from_slice(&selection.omitted);

	let mut residents = context
		.history
		.iter()
		.flat_map(|entry| entry.media_with_message_seq())
		.filter(|(anchor, _)| !pending.contains(&anchor.key) && replay.retains(anchor.key))
		.collect::<Vec<_>>();
	residents.sort_unstable_by_key(|(anchor, _)| std::cmp::Reverse(anchor.key));
	if !context.recovery.is_initial() {
		if let Some((anchor, _)) = residents.first() {
			replay.omit_through(anchor.key, pending);
		}
		return Ok(Replay {
			state: replay,
			omissions,
		});
	}
	let mut limits = media::limits(model);
	let new = media::cost(&request.content_parts);
	limits.images = limits.images.saturating_sub(new.images);
	limits.bytes = limits.bytes.saturating_sub(new.bytes);
	// The pilot budget applies only to retained history. New selections
	// have already been admitted against the route and the full window.
	let mut image_history =
		context
			.cache_features()
			.images
			.map(|cap| aidash_domain::media::MediaLimits {
				images: cap.count(),
				bytes: usize::MAX,
			});
	let mut resolved: Vec<(MediaKey, Vec<ContentPart>)> = Vec::new();
	for (index, (anchor, sequence)) in residents.iter().enumerate() {
		let reference = &anchor.reference;
		let unsupported = !model
			.modalities
			.iter()
			.any(|kind| kind == reference.modality());
		let parts = if unsupported {
			omissions.unsupported.push(anchor.key);
			vec![reference.omission(MediaOmission::Unsupported)]
		} else {
			let admitted = request
				.content_parts
				.iter()
				.chain(resolved.iter().flat_map(|(_, parts)| parts))
				.filter_map(ContentPart::route_format)
				.collect::<Vec<_>>();
			let resolution = async {
				let guard = guard.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				))?;
				let parts = guard
					.model_media(outside, MediaRequest::Replay(&reference.selection))
					.await?;
				if let Some(wav) = media::replay_wav(model, &reference.selection, &parts, &admitted)
				{
					drop(parts);
					return guard.model_media(outside, MediaRequest::Replay(&wav)).await;
				}
				Ok(parts)
			}
			.await;
			match resolution {
				Ok(mut parts) if parts.iter().any(|part| part.route_format().is_some()) => {
					if model.has_current_media_route(
						admitted
							.into_iter()
							.chain(parts.iter().filter_map(ContentPart::route_format)),
					) {
						if let Some(seq) = sequence {
							parts[0] = media::run_message_label(*seq, &reference.name);
						}
						parts
					} else {
						omissions.unsupported.push(anchor.key);
						vec![reference.omission(MediaOmission::Unsupported)]
					}
				}
				Err(Error::Invalid(reason)) if reason.starts_with("this model cannot read") => {
					omissions.unsupported.push(anchor.key);
					vec![reference.omission(MediaOmission::Unsupported)]
				}
				Err(error) if !source_gone(&error) => return Err(error),
				Ok(_) | Err(_) => {
					omissions.unavailable.push(anchor.key);
					vec![reference.omission(MediaOmission::Unavailable)]
				}
			}
		};
		let cost = media::cost(&parts);
		// The route limit comes first: an item over both limits is evicted by the
		// rule that covers more.
		if (cost.images > 0 || cost.bytes > 0) && !limits.admit(cost) {
			replay.omit_through(
				residents[eviction_start(residents.len(), index)].0.key,
				pending,
			);
			break;
		}
		if cost.images > 0
			&& image_history
				.as_mut()
				.is_some_and(|budget| !budget.admit(cost))
		{
			// Amortize a genuine overflow the same way as the route limit.
			// Never evict extra audio to make room in an image-only budget.
			// Old pins still replace only the images beyond their limit.
			let start = eviction_start(residents.len(), index);
			let batch = context.cache_features().batch_image_eviction
				&& residents[start..index]
					.iter()
					.all(|(item, _)| !item.reference.audio);
			let through = if batch {
				residents[start].0.key
			} else {
				anchor.key
			};
			replay.omit_through(through, pending);
			break;
		}
		if parts.iter().all(|part| part.route_format().is_none()) {
			let reason = if matches!(parts.first(),Some(ContentPart::Text(text)) if *text==reference.omission_text(MediaOmission::Unsupported))
			{
				MediaOmission::Unsupported
			} else {
				MediaOmission::Unavailable
			};
			replay.omitted.push((anchor.key, reason));
			place(request, Some(anchor.key), parts);
		} else {
			resolved.push((anchor.key, parts));
		}
	}
	for (key, parts) in resolved {
		if replay.retains(key) {
			place(request, Some(key), parts);
		}
	}
	Ok(Replay {
		state: replay,
		omissions,
	})
}

/// Retain only lightweight remote handles and labels across a Plan refresh.
/// The provider digest binds content and positions but not storage identity.
pub(super) struct RetryMedia {
	digest: String,
	remote: Vec<RemotePart>,
}

struct RemotePart {
	key: MediaKey,
	start: usize,
	label: String,
	handle: Box<aidash_domain::media::MediaHandle>,
}

impl RetryMedia {
	pub fn capture(request: &ModelRequest) -> Self {
		let remote = request
			.media_anchors
			.iter()
			.filter_map(|(&key, range)| {
				let [ContentPart::Text(label), ContentPart::Handle(handle)] =
					request.content_parts.get(range.clone())?
				else {
					return None;
				};
				matches!(
					handle.source,
					aidash_domain::media::MediaSource::RemoteAttachment { .. }
				)
				.then(|| RemotePart {
					key,
					start: range.start,
					label: label.clone(),
					handle: handle.clone(),
				})
			})
			.collect();
		Self {
			digest: request.inference_digest(),
			remote,
		}
	}

	pub fn verify(
		self,
		mut request: ModelRequest,
		selected: &Selection,
		replay: &Replay,
	) -> Result<ModelRequest> {
		let refused = || Error::ForbiddenBecause(aidash_domain::ForbiddenReason::ReadRecheckFailed);
		let mut lost = Vec::new();
		for part in self.remote {
			let key = part.key;
			let range = request.media_anchors.get(&key).ok_or_else(refused)?;
			match request.content_parts.get(range.clone()) {
				Some([ContentPart::Text(_), ContentPart::Handle(current)])
					if current == &part.handle => {}
				Some([ContentPart::Text(_)])
					if selected
						.omitted
						.contains(&(key, MediaOmission::Unavailable))
						|| replay.omissions.unavailable.contains(&key) =>
				{
					lost.push((range.start, part));
				}
				_ => return Err(refused()),
			}
		}
		if lost.is_empty() {
			return if self.digest == request.inference_digest() {
				Ok(request)
			} else {
				Err(refused())
			};
		}

		// Replay places omissions ahead of retained media. Undo only these
		// replacements to verify every other position and byte. This temporary
		// comparison must never escape as an authorized retry.
		lost.sort_unstable_by_key(|item| std::cmp::Reverse(item.0));
		for (at, part) in &lost {
			request.content_parts.remove(*at);
			request.media_anchors.remove(&part.key);
			for range in request.media_anchors.values_mut().filter(|r| r.start > *at) {
				range.start -= 1;
				range.end -= 1;
			}
		}
		lost.sort_unstable_by_key(|(_, part)| part.start);
		for (
			_,
			RemotePart {
				start,
				key,
				label,
				handle,
			},
		) in lost
		{
			if start > request.content_parts.len() {
				return Err(refused());
			}
			for range in request
				.media_anchors
				.values_mut()
				.filter(|r| r.start >= start)
			{
				range.start += 2;
				range.end += 2;
			}
			request.content_parts.splice(
				start..start,
				[ContentPart::Text(label), ContentPart::Handle(handle)],
			);
			request.media_anchors.insert(key, start..start + 2);
		}
		if self.digest != request.inference_digest() {
			return Err(refused());
		}
		Err(Error::Port(Box::new(
			aidash_application::ports::execution::media::RemoteAttachmentChanged,
		)))
	}
}

pub(super) fn accepted_page_images(request: &ModelRequest) -> Vec<PageImageSelection> {
	aidash_domain::context::page_images::delivered_page_images(request)
}

/// Whether the source of a replayed item no longer exists for the Run. The
/// request then names the item instead of failing the step.
fn source_gone(error: &Error) -> bool {
	match error {
		Error::NotFound(_)
		| Error::ForbiddenBecause(_)
		| Error::Unauthorized
		| Error::AuthorityRefused(_) => true,
		Error::ToolRefused(refusal) => refusal.hides_record(),
		_ => false,
	}
}

#[cfg(test)]
mod reference_tests {
	use super::*;

	fn attachment() -> ModelMedia {
		ModelMedia::ThreadAttachment(aidash_domain::media::ThreadAttachmentSelection {
			attachment_id: uuid::Uuid::nil(),
			message_id: uuid::Uuid::nil(),
			expected_digest: "digest".into(),
			wav: false,
		})
	}

	#[test]
	fn an_unavailable_recording_keeps_its_name_and_modality_without_a_handle() {
		let result = serde_json::json!({"metadata": {
			"id": uuid::Uuid::nil(), "filename": "note.wav",
			"media_type": "audio/wav", "size_bytes": 100
		}});
		let omitted = tool_reference(
			attachment(),
			&[ContentPart::Text("Thread Attachment unavailable".into())],
			Some(&result),
		);
		assert!(omitted.unavailable && omitted.audio);
		assert_eq!(omitted.name, "note.wav");
		assert!(omitted.format.is_none());
	}

	/// An unavailable Thread Attachment resolves to its omission text only and
	/// takes no image capacity; a resolved image still does.
	#[test]
	fn an_omission_only_selection_is_unavailable_but_an_image_is_not() {
		let omitted = reference(
			attachment(),
			&[ContentPart::Text("Attachment unavailable".into())],
		);
		assert!(omitted.unavailable && !omitted.audio);
		let image = reference(
			attachment(),
			&[
				ContentPart::Text("Attachment: plot.png".into()),
				ContentPart::Image {
					media_type: "image/png".into(),
					bytes: vec![0; 4],
				},
			],
		);
		assert!(!image.unavailable && !image.audio);
	}
}
