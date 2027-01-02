//! ClamAV (`clamd`) Unix socket client (`zINSTREAM\0`), config rendering, and CVD header parsing.
use aidash_runner_protocol::inspection::FeedInfo;
use anyhow::{Context, Result};
use chrono::{NaiveDateTime, TimeZone, Utc};
use std::{
	fs::File,
	io::{ErrorKind, Read, Write},
	os::unix::net::UnixStream,
	path::Path,
	time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const INSTREAM_CHUNK_BYTES: usize = 64 * 1024;
const MAX_CLAMD_REPLY_BYTES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClamOutcome {
	Clean,
	Malware(String),
	Incomplete(String),
}

/// Parse a `clamd` `zINSTREAM\0` reply.
///
/// `Heuristics.Limits.Exceeded*` and `ERROR` replies MUST map to `Incomplete`,
/// never `Malware` (`notes/adr0295/IN.md` traps).
pub fn parse_instream_response(raw: &str) -> ClamOutcome {
	let trimmed = raw.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
	if trimmed.is_empty() {
		return ClamOutcome::Incomplete("empty clamd response".into());
	}
	let body = trimmed.strip_prefix("stream:").unwrap_or(trimmed).trim();
	if body == "OK" {
		return ClamOutcome::Clean;
	}
	if let Some(sig) = body.strip_suffix(" FOUND") {
		let sig = sig.trim();
		if sig.is_empty() {
			return ClamOutcome::Incomplete("empty clamd detection signature".into());
		}
		if sig.starts_with("Heuristics.Limits.Exceeded") {
			return ClamOutcome::Incomplete(format!("clamd limit exceeded: {sig}"));
		}
		return ClamOutcome::Malware(sig.to_owned());
	}
	if body.ends_with(" ERROR") || body == "ERROR" {
		return ClamOutcome::Incomplete(format!("clamd error: {body}"));
	}
	ClamOutcome::Incomplete(format!("unexpected clamd response: {body}"))
}

/// Stream a reader to `clamd` over its Unix socket using `zINSTREAM\0`.
pub fn scan_reader_sync<R: Read>(
	socket_path: &Path,
	reader: &mut R,
	max_bytes: u64,
	timeout: Duration,
) -> ClamOutcome {
	let mut stream = match UnixStream::connect(socket_path) {
		Ok(stream) => stream,
		Err(err) => {
			return ClamOutcome::Incomplete(format!("clamd socket connect failed: {err}"));
		}
	};
	if let Err(err) = stream.set_read_timeout(Some(timeout)) {
		return ClamOutcome::Incomplete(format!("clamd read timeout setup failed: {err}"));
	}
	if let Err(err) = stream.set_write_timeout(Some(timeout)) {
		return ClamOutcome::Incomplete(format!("clamd write timeout setup failed: {err}"));
	}
	if let Err(err) = stream.write_all(b"zINSTREAM\0") {
		return ClamOutcome::Incomplete(classify_io_error("clamd command write", err));
	}

	let mut buf = vec![0u8; INSTREAM_CHUNK_BYTES];
	let mut sent: u64 = 0;
	loop {
		let n = match reader.read(&mut buf) {
			Ok(0) => break,
			Ok(n) => n,
			Err(err) => {
				return ClamOutcome::Incomplete(format!("source read failed during scan: {err}"));
			}
		};
		sent = sent.saturating_add(n as u64);
		if sent > max_bytes {
			return ClamOutcome::Incomplete(format!(
				"file exceeds max scan size ({sent} > {max_bytes} bytes)"
			));
		}
		let len = (n as u32).to_be_bytes();
		if let Err(err) = stream
			.write_all(&len)
			.and_then(|()| stream.write_all(&buf[..n]))
		{
			// clamd may close early and send an error reply when a stream limit triggers.
			if let Some(reply) = read_reply_best_effort(&mut stream) {
				return parse_instream_response(&reply);
			}
			return ClamOutcome::Incomplete(classify_io_error("clamd stream write", err));
		}
	}

	if let Err(err) = stream
		.write_all(&0u32.to_be_bytes())
		.and_then(|()| stream.flush())
	{
		if let Some(reply) = read_reply_best_effort(&mut stream) {
			return parse_instream_response(&reply);
		}
		return ClamOutcome::Incomplete(classify_io_error("clamd stream finish", err));
	}

	match read_reply(&mut stream) {
		Ok(reply) => parse_instream_response(&reply),
		Err(err) => ClamOutcome::Incomplete(classify_io_error("clamd reply read", err)),
	}
}

fn classify_io_error(stage: &str, err: std::io::Error) -> String {
	if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
		format!("{stage} timed out")
	} else {
		format!("{stage} failed: {err}")
	}
}

fn read_reply(stream: &mut UnixStream) -> std::io::Result<String> {
	let mut out = Vec::with_capacity(128);
	let mut chunk = [0u8; 256];
	while out.len() < MAX_CLAMD_REPLY_BYTES {
		let n = stream.read(&mut chunk)?;
		if n == 0 {
			break;
		}
		out.extend_from_slice(&chunk[..n]);
		if chunk[..n].contains(&0) {
			break;
		}
	}
	Ok(String::from_utf8_lossy(&out).into_owned())
}

fn read_reply_best_effort(stream: &mut UnixStream) -> Option<String> {
	let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
	read_reply(stream)
		.ok()
		.filter(|s| !s.trim_matches('\0').trim().is_empty())
}

/// Query `clamd` via `zVERSION\0` to obtain live signature database version and build time.
pub async fn query_version(socket_path: &Path, timeout: Duration) -> Option<FeedInfo> {
	let run = async {
		let mut stream = tokio::net::UnixStream::connect(socket_path).await.ok()?;
		stream.write_all(b"zVERSION\0").await.ok()?;
		let mut buf = Vec::with_capacity(128);
		let mut tmp = [0u8; 256];
		while buf.len() < MAX_CLAMD_REPLY_BYTES {
			let n = stream.read(&mut tmp).await.ok()?;
			if n == 0 {
				break;
			}
			buf.extend_from_slice(&tmp[..n]);
			if tmp[..n].contains(&0) {
				break;
			}
		}
		let raw = String::from_utf8_lossy(&buf);
		parse_version_reply(&raw)
	};
	tokio::time::timeout(timeout, run).await.ok().flatten()
}

pub fn parse_version_reply(raw: &str) -> Option<FeedInfo> {
	let text = raw.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
	if text.is_empty() {
		return None;
	}
	let mut parts = text.splitn(3, '/');
	let engine = parts.next()?.trim();
	let db_ver = parts.next().map(str::trim).filter(|s| !s.is_empty());
	let built_raw = parts.next().map(str::trim).filter(|s| !s.is_empty());
	let version = match db_ver {
		Some(v) => format!("{engine}/{v}"),
		None => engine.to_owned(),
	};
	let built_at = built_raw.map(normalize_clamav_timestamp);
	Some(FeedInfo {
		version,
		built_at,
		checked_at: None,
	})
}

fn normalize_clamav_timestamp(raw: &str) -> String {
	// ClamAV formats dates like "Fri Jan  1 08:25:12 2027" or "01 Jan 2027 08-25 +0000".
	let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
	if let Ok(dt) = NaiveDateTime::parse_from_str(&collapsed, "%a %b %-d %H:%M:%S %Y")
		.or_else(|_| NaiveDateTime::parse_from_str(raw.trim(), "%a %b %e %H:%M:%S %Y"))
	{
		return Utc.from_utc_datetime(&dt).to_rfc3339();
	}
	if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw.trim()) {
		return dt.with_timezone(&Utc).to_rfc3339();
	}
	if let Ok(dt) = chrono::DateTime::parse_from_str(&collapsed, "%d %b %Y %H-%M %z") {
		return dt.with_timezone(&Utc).to_rfc3339();
	}
	raw.to_owned()
}

/// Ask a running `clamd` to reload signature databases after `freshclam` updates them.
pub async fn send_reload(socket_path: &Path, timeout: Duration) -> Result<()> {
	let run = async {
		let mut stream = tokio::net::UnixStream::connect(socket_path)
			.await
			.context("connect clamd socket for reload")?;
		stream.write_all(b"zRELOAD\0").await?;
		let mut buf = [0u8; 64];
		let _ = stream.read(&mut buf).await?;
		Ok::<(), anyhow::Error>(())
	};
	tokio::time::timeout(timeout, run)
		.await
		.context("clamd reload timed out")??;
	Ok(())
}

/// Render `clamd.conf` with the exact ADR 0295 limits (`IN.md` §1).
pub fn render_clamd_conf(socket_path: &Path, db_dir: &Path) -> String {
	format!(
		"LocalSocket {}\n\
DatabaseDirectory {}\n\
Foreground yes\n\
LogTime yes\n\
StreamMaxLength 2000M\n\
MaxFileSize 2000M\n\
MaxScanSize 4000M\n\
MaxFiles 0\n\
MaxRecursion 30\n\
MaxScanTime 600000\n\
AlertExceedsMax yes\n\
DetectPUA no\n",
		socket_path.display(),
		db_dir.display(),
	)
}

/// Parse the 512-byte ASCII header of a ClamAV `.cvd` or `.cld` database file.
/// Header layout: `ClamAV-VDB:<build_time>:<version>:<sigs>:<fl>:<md5>:<dsig>:<builder>:<stime>`
pub fn parse_cvd_header(path: &Path) -> Option<(String, Option<String>)> {
	let mut file = File::open(path).ok()?;
	let mut header = [0u8; 512];
	let n = file.read(&mut header).ok()?;
	let text = std::str::from_utf8(&header[..n]).ok()?;
	let text = text.trim_end_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
	let mut fields = text.split(':');
	if fields.next()? != "ClamAV-VDB" {
		return None;
	}
	let build_time = fields.next()?.trim();
	let version = fields.next()?.trim();
	if version.is_empty() {
		return None;
	}
	let built_at = (!build_time.is_empty()).then(|| normalize_clamav_timestamp(build_time));
	Some((version.to_owned(), built_at))
}

/// Read the latest ClamAV database version from `daily.cld`/`daily.cvd`/`main.cld`/`main.cvd`.
pub fn read_db_dir_info(db_dir: &Path) -> Option<FeedInfo> {
	for filename in ["daily.cld", "daily.cvd", "main.cld", "main.cvd"] {
		let path = db_dir.join(filename);
		if let Some((version, built_at)) = parse_cvd_header(&path) {
			return Some(FeedInfo {
				version,
				built_at,
				checked_at: None,
			});
		}
	}
	None
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn classifies_clean_malware_limits_and_errors() {
		assert_eq!(parse_instream_response("stream: OK\0"), ClamOutcome::Clean);
		assert_eq!(
			parse_instream_response("stream: Win.Test.EICAR_HDB-1 FOUND\0"),
			ClamOutcome::Malware("Win.Test.EICAR_HDB-1".into())
		);
		assert!(matches!(
			parse_instream_response("stream: Heuristics.Limits.Exceeded.MaxFileSize FOUND\0"),
			ClamOutcome::Incomplete(reason) if reason.contains("Heuristics.Limits.Exceeded.MaxFileSize")
		));
		assert!(matches!(
			parse_instream_response("stream: Heuristics.Limits.Exceeded FOUND\0"),
			ClamOutcome::Incomplete(reason) if reason.contains("Heuristics.Limits.Exceeded")
		));
		assert!(matches!(
			parse_instream_response("INSTREAM size limit exceeded. ERROR\0"),
			ClamOutcome::Incomplete(reason) if reason.contains("ERROR")
		));
	}

	#[test]
	fn parses_version_and_cvd_headers() {
		let info = parse_version_reply("ClamAV 1.5.5/27482/Fri Jan  1 08:25:12 2027\0").unwrap();
		assert_eq!(info.version, "ClamAV 1.5.5/27482");
		assert_eq!(info.built_at.as_deref(), Some("2027-01-01T08:25:12+00:00"));

		let dir = tempfile::tempdir().unwrap();
		let cvd = dir.path().join("daily.cvd");
		let mut header =
			b"ClamAV-VDB:01 Jan 2027 08-25 +0000:27482:123456:90:md5:dsig:builder:1798791912"
				.to_vec();
		header.resize(512, b' ');
		std::fs::write(&cvd, header).unwrap();
		let (ver, built) = parse_cvd_header(&cvd).unwrap();
		assert_eq!(ver, "27482");
		assert_eq!(built.as_deref(), Some("2027-01-01T08:25:00+00:00"));
	}

	#[test]
	fn renders_required_clamd_conf_directives() {
		let conf = render_clamd_conf(Path::new("/work/clamd.sock"), Path::new("/work/db"));
		for directive in [
			"LocalSocket /work/clamd.sock",
			"DatabaseDirectory /work/db",
			"StreamMaxLength 2000M",
			"MaxFileSize 2000M",
			"MaxScanSize 4000M",
			"MaxFiles 0",
			"MaxRecursion 30",
			"MaxScanTime 600000",
			"AlertExceedsMax yes",
			"DetectPUA no",
		] {
			assert!(conf.contains(directive), "missing {directive}");
		}
	}
}
