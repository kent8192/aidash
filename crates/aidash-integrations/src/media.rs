//! Bounded decoded validation of media supplied as Workspace files.
use std::io::Cursor;
use symphonia::core::{
	audio::SampleBuffer,
	codecs::{CODEC_TYPE_OPUS, CodecParameters, Decoder, DecoderOptions},
	errors::Error as AudioError,
	formats::FormatOptions,
	io::{MediaSourceStream, MediaSourceStreamOptions},
	meta::MetadataOptions,
	probe::Hint,
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Measurements {
	pub width: Option<i32>,
	pub height: Option<i32>,
	pub duration_ms: Option<i64>,
}

/// The longest audio the decoder reads, in milliseconds. It bounds the
/// decoder's work within its 20 s deadline, and with it every WAV rendition:
/// 16 kHz mono 16-bit PCM of ten minutes is at most [`MAX_WAV_BYTES`].
pub const MAX_AUDIO_MILLIS: u64 = 600_000;
/// The largest WAV rendition the decoder can produce, from [`MAX_AUDIO_MILLIS`].
pub const MAX_WAV_BYTES: u64 = 44 + MAX_AUDIO_MILLIS * 32;
/// Maximum byte size of an image inspected visually by an internal model (`file_read` `as: "image"`, ADR 0295 AC8).
pub const MAX_VISUAL_IMAGE_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
	Undecodable,
	TooLarge,
}

/// Detect and decode-validate a PNG, JPEG, or WebP image for visual inspection by an internal model.
/// Enforces [`MAX_VISUAL_IMAGE_BYTES`] (5 MiB) and sniffs the true container format from bytes.
pub fn validate_visual_image(bytes: &[u8]) -> Result<(&'static str, Measurements), Refusal> {
	if bytes.is_empty() {
		return Err(Refusal::Undecodable);
	}
	if bytes.len() > MAX_VISUAL_IMAGE_BYTES {
		return Err(Refusal::TooLarge);
	}
	let media_type = match image::guess_format(bytes).map_err(|_| Refusal::Undecodable)? {
		image::ImageFormat::Png => "image/png",
		image::ImageFormat::Jpeg => "image/jpeg",
		image::ImageFormat::WebP => "image/webp",
		_ => return Err(Refusal::Undecodable),
	};
	let measurements = validate(media_type, bytes)?;
	Ok((media_type, measurements))
}

pub fn validate(media_type: &str, bytes: &[u8]) -> Result<Measurements, Refusal> {
	// SVG attachments are served as opaque files. The File preview handles
	// them as images, and model inputs still require a supported raster format.
	if media_type == "image/svg+xml" {
		return Ok(Measurements::default());
	}
	if (media_type.starts_with("image/") || media_type.starts_with("audio/"))
		&& aidash_domain::provider::ContentPart::from_media(media_type, bytes.to_vec()).is_err()
	{
		return Err(Refusal::Undecodable);
	}
	if media_type.starts_with("image/") {
		return image(media_type, bytes);
	}
	if media_type.starts_with("audio/") {
		return audio(media_type, bytes, false).map(|(measurements, _)| measurements);
	}
	Ok(Measurements::default())
}

fn image(media_type: &str, bytes: &[u8]) -> Result<Measurements, Refusal> {
	let format = match media_type {
		"image/png" => image::ImageFormat::Png,
		"image/jpeg" => image::ImageFormat::Jpeg,
		"image/gif" => image::ImageFormat::Gif,
		"image/webp" => image::ImageFormat::WebP,
		_ => return Err(Refusal::Undecodable),
	};
	if image::guess_format(bytes).map_err(|_| Refusal::Undecodable)? != format {
		return Err(Refusal::Undecodable);
	}
	let reader = image::ImageReader::with_format(Cursor::new(bytes), format);
	let (width, height) = reader.into_dimensions().map_err(|_| Refusal::Undecodable)?;
	if u64::from(width) * u64::from(height) > 40_000_000 {
		return Err(Refusal::TooLarge);
	}
	let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
	let mut limits = image::Limits::default();
	limits.max_alloc = Some(256 * 1024 * 1024);
	reader.limits(limits);
	reader.decode().map_err(|_| Refusal::Undecodable)?;
	Ok(Measurements {
		width: Some(i32::try_from(width).map_err(|_| Refusal::TooLarge)?),
		height: Some(i32::try_from(height).map_err(|_| Refusal::TooLarge)?),
		duration_ms: None,
	})
}

enum AudioDecoder {
	Symphonia(Box<dyn Decoder>),
	Opus(Box<opus_rs::OpusDecoder>, usize),
	OpusMulti(Box<opus_rs::multistream::MultistreamDecoder>, usize),
}

impl AudioDecoder {
	fn new(params: &CodecParameters) -> Result<Self, Refusal> {
		if params.codec != CODEC_TYPE_OPUS {
			return symphonia::default::get_codecs()
				.make(params, &DecoderOptions::default())
				.map(Self::Symphonia)
				.map_err(|_| Refusal::Undecodable);
		}
		let header = params.extra_data.as_deref().ok_or(Refusal::Undecodable)?;
		if header.len() < 19 || &header[..8] != b"OpusHead" {
			return Err(Refusal::Undecodable);
		}
		let channels = usize::from(header[9]);
		if !(1..=8).contains(&channels) {
			return Err(Refusal::Undecodable);
		}
		match header[18] {
			0 if channels <= 2 => Ok(Self::Opus(
				Box::new(
					opus_rs::OpusDecoder::new(48_000, channels)
						.map_err(|_| Refusal::Undecodable)?,
				),
				channels,
			)),
			1 => {
				let table = opus_rs::multistream::ChannelMappingTable::parse(
					1,
					channels as u8,
					&header[19..],
				)
				.ok_or(Refusal::Undecodable)?;
				let decoded_channels =
					usize::from(table.stream_count) + usize::from(table.coupled_count);
				if table.stream_count == 0
					|| table.stream_count as usize > channels
					|| table.coupled_count > table.stream_count
					|| decoded_channels > channels
					|| table
						.mapping
						.iter()
						.any(|&c| c != 255 && usize::from(c) >= decoded_channels)
				{
					return Err(Refusal::Undecodable);
				}
				Ok(Self::OpusMulti(
					Box::new(
						opus_rs::multistream::MultistreamDecoder::new(48_000, table)
							.map_err(|_| Refusal::Undecodable)?,
					),
					channels,
				))
			}
			_ => Err(Refusal::Undecodable),
		}
	}
	fn samples(
		&mut self,
		packet: &symphonia::core::formats::Packet,
	) -> Result<(Vec<f32>, u32, usize), Refusal> {
		match self {
			Self::Symphonia(decoder) => {
				let decoded = decoder.decode(packet).map_err(|_| Refusal::Undecodable)?;
				let rate = decoded.spec().rate;
				let channels = decoded.spec().channels.count();
				let mut samples =
					SampleBuffer::<f32>::new(decoded.capacity() as u64, *decoded.spec());
				samples.copy_interleaved_ref(decoded);
				Ok((samples.samples().to_vec(), rate, channels))
			}
			Self::Opus(decoder, channels) => {
				let mut samples = vec![0.0; 5760 * *channels];
				let frames = decoder
					.decode(packet.buf(), 5760, &mut samples)
					.map_err(|_| Refusal::Undecodable)?;
				trim_opus(samples, frames, *channels, packet)
			}
			Self::OpusMulti(decoder, channels) => {
				let mut samples = vec![0.0; 5760 * *channels];
				let frames = decoder
					.decode(packet.buf(), 5760, &mut samples)
					.map_err(|_| Refusal::Undecodable)?;
				trim_opus(samples, frames, *channels, packet)
			}
		}
	}
}

fn trim_opus(
	samples: Vec<f32>,
	frames: usize,
	channels: usize,
	packet: &symphonia::core::formats::Packet,
) -> Result<(Vec<f32>, u32, usize), Refusal> {
	let start = packet.trim_start() as usize;
	let end = frames
		.checked_sub(packet.trim_end() as usize)
		.ok_or(Refusal::Undecodable)?;
	if start > end {
		return Err(Refusal::Undecodable);
	}
	Ok((
		samples[start * channels..end * channels].to_vec(),
		48_000,
		channels,
	))
}

/// Metadata of a WAV rendition written directly to disk-backed spool storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedWav {
	pub size_bytes: u64,
	pub sha256: String,
	pub duration_ms: i64,
}

/// Transcode audio from a file on disk directly to a disk-backed WAV spool file
/// (never holding the full uncompressed PCM WAV in worker RAM, ADR 0246).
pub fn render_wav_to_spool(
	media_type: &str,
	input_path: &std::path::Path,
	output_path: &std::path::Path,
) -> Result<RenderedWav, Refusal> {
	use sha2::{Digest as _, Sha256};
	use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
	if !media_type.starts_with("audio/") {
		return Err(Refusal::Undecodable);
	}
	let mut header = [0u8; aidash_domain::provider::MEDIA_HEADER_BYTES];
	let input_file = std::fs::File::open(input_path).map_err(|_| Refusal::Undecodable)?;
	let file_len = input_file
		.metadata()
		.map_err(|_| Refusal::Undecodable)?
		.len();
	let mut reader = input_file;
	let head_len = reader.read(&mut header).map_err(|_| Refusal::Undecodable)?;
	if aidash_domain::provider::validate_media_header(media_type, &header[..head_len]).is_err() {
		return Err(Refusal::Undecodable);
	}
	if matches!(media_type, "audio/wav" | "audio/x-wav") {
		let declared = header
			.get(4..8)
			.and_then(|value| <[u8; 4]>::try_from(value).ok())
			.map(u32::from_le_bytes)
			.ok_or(Refusal::Undecodable)?;
		if u64::from(declared) + 8 > file_len {
			return Err(Refusal::Undecodable);
		}
	}
	reader
		.seek(SeekFrom::Start(0))
		.map_err(|_| Refusal::Undecodable)?;
	let extension = audio_extension(media_type)?;
	let source = MediaSourceStream::new(Box::new(reader), MediaSourceStreamOptions::default());
	let mut hint = Hint::new();
	hint.with_extension(extension);
	let mut format = symphonia::default::get_probe()
		.format(
			&hint,
			source,
			&FormatOptions {
				enable_gapless: true,
				..Default::default()
			},
			&MetadataOptions::default(),
		)
		.map_err(|_| Refusal::Undecodable)?
		.format;
	let track = format.default_track().ok_or(Refusal::Undecodable)?;
	let id = track.id;
	let mut decoder = AudioDecoder::new(&track.codec_params)?;
	let mut output = std::fs::OpenOptions::new()
		.read(true)
		.write(true)
		.create_new(true)
		.open(output_path)
		.map_err(|_| Refusal::Undecodable)?;
	// Write placeholder 44-byte RIFF/WAVE header; patch exact sizes at EOF.
	output
		.write_all(&[0u8; 44])
		.map_err(|_| Refusal::Undecodable)?;
	let mut writer = std::io::BufWriter::with_capacity(64 * 1024, output);
	let mut pcm_bytes = 0_u64;
	let mut nanos = 0_u128;
	let mut frames = 0_u64;
	let mut phase = 0_u64;
	let mut previous_rate = None;
	loop {
		let packet = match format.next_packet() {
			Ok(packet) => packet,
			Err(AudioError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
			Err(_) => return Err(Refusal::Undecodable),
		};
		if packet.track_id() != id {
			continue;
		}
		let (samples, sample_rate, channels) = decoder.samples(&packet)?;
		if sample_rate == 0 || channels == 0 || !samples.len().is_multiple_of(channels) {
			return Err(Refusal::Undecodable);
		}
		let count = (samples.len() / channels) as u64;
		frames = frames.checked_add(count).ok_or(Refusal::TooLarge)?;
		nanos = nanos
			.checked_add(u128::from(count) * 1_000_000_000 / u128::from(sample_rate))
			.ok_or(Refusal::TooLarge)?;
		if nanos > u128::from(MAX_AUDIO_MILLIS) * 1_000_000 {
			return Err(Refusal::TooLarge);
		}
		if previous_rate.is_some_and(|rate| rate != sample_rate) {
			return Err(Refusal::Undecodable);
		}
		previous_rate = Some(sample_rate);
		for frame in samples.chunks_exact(channels) {
			let mono = frame.iter().copied().sum::<f32>() / channels as f32;
			if !mono.is_finite() {
				return Err(Refusal::Undecodable);
			}
			phase += 16_000;
			while phase >= u64::from(sample_rate) {
				phase -= u64::from(sample_rate);
				let sample = (mono.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
				writer
					.write_all(&sample.to_le_bytes())
					.map_err(|_| Refusal::Undecodable)?;
				pcm_bytes = pcm_bytes.checked_add(2).ok_or(Refusal::TooLarge)?;
			}
		}
	}
	if frames == 0 {
		return Err(Refusal::Undecodable);
	}
	let size = u32::try_from(pcm_bytes).map_err(|_| Refusal::TooLarge)?;
	let mut file = writer.into_inner().map_err(|_| Refusal::Undecodable)?;
	file.seek(SeekFrom::Start(0))
		.map_err(|_| Refusal::Undecodable)?;
	file.write_all(&wav_header(size))
		.map_err(|_| Refusal::Undecodable)?;
	file.sync_all().map_err(|_| Refusal::Undecodable)?;
	file.seek(SeekFrom::Start(0))
		.map_err(|_| Refusal::Undecodable)?;
	let mut hasher = Sha256::new();
	let mut buf = [0u8; 64 * 1024];
	let mut total = 0_u64;
	loop {
		let n = file.read(&mut buf).map_err(|_| Refusal::Undecodable)?;
		if n == 0 {
			break;
		}
		hasher.update(&buf[..n]);
		total = total.checked_add(n as u64).ok_or(Refusal::TooLarge)?;
	}
	Ok(RenderedWav {
		size_bytes: total,
		sha256: format!("{:x}", hasher.finalize()),
		duration_ms: nanos.div_ceil(1_000_000) as i64,
	})
}

fn wav_header(size: u32) -> [u8; 44] {
	let mut riff_header = [0u8; 44];
	riff_header[..4].copy_from_slice(b"RIFF");
	riff_header[4..8].copy_from_slice(&(36 + size).to_le_bytes());
	riff_header[8..12].copy_from_slice(b"WAVE");
	riff_header[12..16].copy_from_slice(b"fmt ");
	riff_header[16..20].copy_from_slice(&16_u32.to_le_bytes());
	riff_header[20..22].copy_from_slice(&1_u16.to_le_bytes());
	riff_header[22..24].copy_from_slice(&1_u16.to_le_bytes());
	riff_header[24..28].copy_from_slice(&16_000_u32.to_le_bytes());
	riff_header[28..32].copy_from_slice(&32_000_u32.to_le_bytes());
	riff_header[32..34].copy_from_slice(&2_u16.to_le_bytes());
	riff_header[34..36].copy_from_slice(&16_u16.to_le_bytes());
	riff_header[36..40].copy_from_slice(b"data");
	riff_header[40..44].copy_from_slice(&size.to_le_bytes());
	riff_header
}

fn audio_extension(media_type: &str) -> Result<&'static str, Refusal> {
	match media_type {
		"audio/wav" | "audio/x-wav" => Ok("wav"),
		"audio/mpeg" => Ok("mp3"),
		"audio/mp4" | "audio/x-m4a" => Ok("m4a"),
		"audio/aac" => Ok("aac"),
		"audio/ogg" => Ok("ogg"),
		"audio/webm" => Ok("webm"),
		"audio/flac" | "audio/x-flac" => Ok("flac"),
		_ => Err(Refusal::Undecodable),
	}
}

/// Render a bounded input as little-endian 16-bit mono PCM at 16 kHz.
pub fn render_wav(media_type: &str, bytes: &[u8]) -> Result<Vec<u8>, Refusal> {
	if !media_type.starts_with("audio/") {
		return Err(Refusal::Undecodable);
	}
	if aidash_domain::provider::ContentPart::from_media(media_type, bytes.to_vec()).is_err() {
		return Err(Refusal::Undecodable);
	}
	let (_, wav) = audio(media_type, bytes, true)?;
	wav.ok_or(Refusal::Undecodable)
}

fn audio(
	media_type: &str,
	bytes: &[u8],
	render: bool,
) -> Result<(Measurements, Option<Vec<u8>>), Refusal> {
	if matches!(media_type, "audio/wav" | "audio/x-wav") {
		let declared = bytes
			.get(4..8)
			.and_then(|value| <[u8; 4]>::try_from(value).ok())
			.map(u32::from_le_bytes)
			.ok_or(Refusal::Undecodable)?;
		if u64::from(declared) + 8 > bytes.len() as u64 {
			return Err(Refusal::Undecodable);
		}
	}
	let extension = audio_extension(media_type)?;
	let source = MediaSourceStream::new(
		Box::new(Cursor::new(bytes.to_vec())),
		MediaSourceStreamOptions::default(),
	);
	let mut hint = Hint::new();
	hint.with_extension(extension);
	let mut format = symphonia::default::get_probe()
		.format(
			&hint,
			source,
			&FormatOptions {
				enable_gapless: true,
				..Default::default()
			},
			&MetadataOptions::default(),
		)
		.map_err(|_| Refusal::Undecodable)?
		.format;
	let track = format.default_track().ok_or(Refusal::Undecodable)?;
	let id = track.id;
	let mut decoder = AudioDecoder::new(&track.codec_params)?;
	let mut nanos = 0_u128;
	let mut frames = 0_u64;
	let mut pcm = Vec::new();
	let mut phase = 0_u64;
	let mut previous_rate = None;
	loop {
		let packet = match format.next_packet() {
			Ok(packet) => packet,
			Err(AudioError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
			Err(_) => return Err(Refusal::Undecodable),
		};
		if packet.track_id() != id {
			continue;
		}
		let (samples, sample_rate, channels) = decoder.samples(&packet)?;
		if sample_rate == 0 || channels == 0 || !samples.len().is_multiple_of(channels) {
			return Err(Refusal::Undecodable);
		}
		let count = (samples.len() / channels) as u64;
		frames = frames.checked_add(count).ok_or(Refusal::TooLarge)?;
		nanos = nanos
			.checked_add(u128::from(count) * 1_000_000_000 / u128::from(sample_rate))
			.ok_or(Refusal::TooLarge)?;
		if nanos > u128::from(MAX_AUDIO_MILLIS) * 1_000_000 {
			return Err(Refusal::TooLarge);
		}
		if render {
			if previous_rate.is_some_and(|rate| rate != sample_rate) {
				return Err(Refusal::Undecodable);
			}
			previous_rate = Some(sample_rate);
			for frame in samples.chunks_exact(channels) {
				let mono = frame.iter().copied().sum::<f32>() / channels as f32;
				if !mono.is_finite() {
					return Err(Refusal::Undecodable);
				}
				phase += 16_000;
				while phase >= u64::from(sample_rate) {
					phase -= u64::from(sample_rate);
					let sample = (mono.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
					// The duration check above bounds this at MAX_WAV_BYTES.
					pcm.extend_from_slice(&sample.to_le_bytes());
				}
			}
		}
	}
	if frames == 0 {
		return Err(Refusal::Undecodable);
	}
	let wav = if render {
		let size = u32::try_from(pcm.len()).map_err(|_| Refusal::TooLarge)?;
		let mut output = Vec::with_capacity(44 + pcm.len());
		output.extend_from_slice(&wav_header(size));
		output.extend_from_slice(&pcm);
		Some(output)
	} else {
		None
	};
	Ok((
		Measurements {
			width: None,
			height: None,
			duration_ms: Some(nanos.div_ceil(1_000_000) as i64),
		},
		wav,
	))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn pcm_wav(seconds: u32) -> Vec<u8> {
		let data = seconds * 8_000;
		let mut bytes = vec![0; 44 + data as usize];
		bytes[..4].copy_from_slice(b"RIFF");
		bytes[4..8].copy_from_slice(&(36 + data).to_le_bytes());
		bytes[8..12].copy_from_slice(b"WAVE");
		bytes[12..16].copy_from_slice(b"fmt ");
		bytes[16..20].copy_from_slice(&16_u32.to_le_bytes());
		bytes[20..22].copy_from_slice(&1_u16.to_le_bytes());
		bytes[22..24].copy_from_slice(&1_u16.to_le_bytes());
		bytes[24..28].copy_from_slice(&8_000_u32.to_le_bytes());
		bytes[28..32].copy_from_slice(&8_000_u32.to_le_bytes());
		bytes[32..34].copy_from_slice(&1_u16.to_le_bytes());
		bytes[34..36].copy_from_slice(&8_u16.to_le_bytes());
		bytes[36..40].copy_from_slice(b"data");
		bytes[40..44].copy_from_slice(&data.to_le_bytes());
		bytes
	}

	#[test]
	fn decodes_supported_audio_containers() {
		for (mime, bytes) in [
			(
				"audio/aac",
				include_bytes!("media/fixtures/short.aac").as_slice(),
			),
			(
				"audio/mp4",
				include_bytes!("media/fixtures/short.m4a").as_slice(),
			),
			(
				"audio/mpeg",
				include_bytes!("media/fixtures/short.mp3").as_slice(),
			),
			(
				"audio/flac",
				include_bytes!("media/fixtures/short.flac").as_slice(),
			),
			(
				"audio/ogg",
				include_bytes!("media/fixtures/short.ogg").as_slice(),
			),
		] {
			let measured = validate(mime, bytes).unwrap_or_else(|e| panic!("{mime}: {e:?}"));
			assert!(measured.duration_ms.unwrap() > 0, "{mime}: {measured:?}");
		}
	}

	#[test]
	fn decodes_opus_in_ogg_and_webm() {
		for (mime, bytes) in [
			(
				"audio/ogg",
				include_bytes!("media/fixtures/short-opus.ogg").as_slice(),
			),
			(
				"audio/webm",
				include_bytes!("media/fixtures/short-opus.webm").as_slice(),
			),
		] {
			let measured = validate(mime, bytes).unwrap();
			assert!(
				(90..=120).contains(&measured.duration_ms.unwrap()),
				"{mime}: {measured:?}"
			);
		}
	}

	#[test]
	fn a_rendition_is_bounded_by_the_longest_decodable_audio() {
		// No byte cap of its own (#1168): ten minutes render, within MAX_WAV_BYTES.
		let longest = render_wav("audio/wav", &pcm_wav(600)).unwrap();
		assert!(longest.len() as u64 <= MAX_WAV_BYTES);
		assert!(longest.len() > 8 * 1024 * 1024);
		assert_eq!(
			render_wav("audio/wav", &pcm_wav(601)),
			Err(Refusal::TooLarge)
		);
	}

	#[test]
	fn wav_rendition_is_mono_16khz_pcm_and_keeps_decoded_duration() {
		for (mime, bytes) in [
			("audio/wav", pcm_wav(1)),
			(
				"audio/ogg",
				include_bytes!("media/fixtures/short-opus.ogg").to_vec(),
			),
			(
				"audio/mpeg",
				include_bytes!("media/fixtures/short.mp3").to_vec(),
			),
		] {
			let wav = render_wav(mime, &bytes).unwrap();
			assert_eq!(&wav[..4], b"RIFF");
			assert_eq!(&wav[20..24], &[1, 0, 1, 0]);
			assert_eq!(&wav[24..28], &16_000_u32.to_le_bytes());
			assert_eq!(&wav[34..36], &16_u16.to_le_bytes());
			let original = validate(mime, &bytes).unwrap().duration_ms.unwrap();
			let rendered = validate("audio/wav", &wav).unwrap().duration_ms.unwrap();
			assert!(
				(original - rendered).abs() <= 1,
				"{mime}: {original} {rendered}"
			);
		}
	}

	#[test]
	fn svg_attachments_can_be_stored_without_raster_measurements() {
		let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="3"/>"#;
		assert_eq!(validate("image/svg+xml", svg), Ok(Measurements::default()));
	}

	#[test]
	fn decoded_images_record_dimensions_and_reject_wrong_or_corrupt_content() {
		for (mime, format) in [
			("image/png", image::ImageFormat::Png),
			("image/jpeg", image::ImageFormat::Jpeg),
			("image/gif", image::ImageFormat::Gif),
			("image/webp", image::ImageFormat::WebP),
		] {
			let mut bytes = Cursor::new(Vec::new());
			image::DynamicImage::new_rgb8(2, 3)
				.write_to(&mut bytes, format)
				.unwrap();
			assert_eq!(
				validate(mime, bytes.get_ref()),
				Ok(Measurements {
					width: Some(2),
					height: Some(3),
					duration_ms: None
				})
			);
			assert_eq!(
				validate("image/png", b"\x89PNG\r\n\x1a\ntruncated"),
				Err(Refusal::Undecodable)
			);
		}
		let oversized = [
			0x89, 0x50, 0x4e, 0x47, 0xd, 0xa, 0x1a, 0xa, 0, 0, 0, 0xd, 0x49, 0x48, 0x44, 0x52, 0,
			0, 0x27, 0x10, 0, 0, 0xf, 0xa1, 8, 2, 0, 0, 0, 0x18, 0xe8, 0x42, 0x5b, 0, 0, 0, 0xc,
			0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0, 0, 3, 1, 1, 0, 0xc9,
			0xfe, 0x92, 0xef, 0, 0, 0, 0, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
		];
		assert_eq!(validate("image/png", &oversized), Err(Refusal::TooLarge));
	}

	#[test]
	fn decoded_audio_measures_samples_and_enforces_ten_minutes() {
		assert_eq!(
			validate("audio/wav", &pcm_wav(1)),
			Ok(Measurements {
				width: None,
				height: None,
				duration_ms: Some(1000)
			})
		);
		assert_eq!(
			validate("audio/wav", &pcm_wav(600)).unwrap().duration_ms,
			Some(600_000)
		);
		assert_eq!(validate("audio/wav", &pcm_wav(601)), Err(Refusal::TooLarge));
		assert_eq!(
			validate("audio/wav", b"RIFF\0\0\0\0WAVEbad"),
			Err(Refusal::Undecodable)
		);
		assert_eq!(
			validate("audio/mpeg", &pcm_wav(1)),
			Err(Refusal::Undecodable)
		);
	}

	#[test]
	fn render_wav_to_spool_writes_valid_wav_and_matching_sha256() {
		use sha2::{Digest as _, Sha256};
		let dir = tempfile::tempdir().unwrap();
		let input_path = dir.path().join("input.mp3");
		let output_path = dir.path().join("output.wav");
		std::fs::write(&input_path, include_bytes!("media/fixtures/short.mp3")).unwrap();
		let rendered = render_wav_to_spool("audio/mpeg", &input_path, &output_path).unwrap();
		let bytes = std::fs::read(&output_path).unwrap();
		assert_eq!(bytes.len() as u64, rendered.size_bytes);
		assert_eq!(format!("{:x}", Sha256::digest(&bytes)), rendered.sha256);
		let measured = validate("audio/wav", &bytes).unwrap();
		assert!((measured.duration_ms.unwrap() - rendered.duration_ms).abs() <= 1);
	}

	#[test]
	fn visual_image_validation_accepts_png_jpeg_webp_and_rejects_oversized_or_other_formats() {
		for (expected_mime, format) in [
			("image/png", image::ImageFormat::Png),
			("image/jpeg", image::ImageFormat::Jpeg),
			("image/webp", image::ImageFormat::WebP),
		] {
			let mut buf = Cursor::new(Vec::new());
			image::DynamicImage::new_rgb8(4, 3)
				.write_to(&mut buf, format)
				.unwrap();
			let (mime, measured) = validate_visual_image(buf.get_ref()).unwrap();
			assert_eq!(mime, expected_mime);
			assert_eq!(measured.width, Some(4));
			assert_eq!(measured.height, Some(3));
		}

		// GIF is intentionally excluded from visual inspection (only png/jpeg/webp).
		let mut gif = Cursor::new(Vec::new());
		image::DynamicImage::new_rgb8(2, 2)
			.write_to(&mut gif, image::ImageFormat::Gif)
			.unwrap();
		assert_eq!(
			validate_visual_image(gif.get_ref()),
			Err(Refusal::Undecodable)
		);

		assert_eq!(validate_visual_image(b""), Err(Refusal::Undecodable));
		assert_eq!(
			validate_visual_image(b"not an image"),
			Err(Refusal::Undecodable)
		);
		let oversized = vec![0u8; MAX_VISUAL_IMAGE_BYTES + 1];
		assert_eq!(validate_visual_image(&oversized), Err(Refusal::TooLarge));
	}
}
