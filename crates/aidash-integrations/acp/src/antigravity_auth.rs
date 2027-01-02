//! Antigravity personal-subscription OAuth token bundle validation, staging,
//! monotonic CAS tracking, and zeroize-before-unlink cleanup (ADR 0298).

use std::{
	fs::File,
	io::{self, Read, Seek, SeekFrom, Write},
	path::Path,
};

use aidash_runner_protocol::job::{LocalAuthBundleUpload, MAX_AUTH_BUNDLE_BYTES};
use base64::{Engine, engine::general_purpose::STANDARD};
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::beneath::{Entry, open_file};

/// Relative path beneath `HOME` where `agy` (`AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1`)
/// reads and writes its consumer OAuth token JSON.
pub const ANTIGRAVITY_TOKEN_REL_PATH: &str = ".gemini/antigravity-cli/antigravity-oauth-token";

/// Compute the SHA-256 digest of a byte slice (used to detect in-turn token refresh).
pub fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
	Sha256::digest(bytes).into()
}

/// Parse an RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SS(.frac)?(Z|[+-]HH:MM)`) into
/// Unix epoch milliseconds without external date-time crate dependencies.
pub fn parse_rfc3339_to_unix_ms(input: &str) -> Option<i64> {
	let bytes = input.as_bytes();
	if bytes.len() < 20 {
		return None;
	}
	let parse_digits = |slice: &[u8]| -> Option<i64> {
		if slice.is_empty() || !slice.iter().all(u8::is_ascii_digit) {
			return None;
		}
		std::str::from_utf8(slice).ok()?.parse::<i64>().ok()
	};
	if bytes[4] != b'-'
		|| bytes[7] != b'-'
		|| !matches!(bytes[10], b'T' | b't' | b' ')
		|| bytes[13] != b':'
		|| bytes[16] != b':'
	{
		return None;
	}
	let year = parse_digits(&bytes[0..4])?;
	let month = parse_digits(&bytes[5..7])?;
	let day = parse_digits(&bytes[8..10])?;
	let hour = parse_digits(&bytes[11..13])?;
	let minute = parse_digits(&bytes[14..16])?;
	let second = parse_digits(&bytes[17..19])?;

	if !(1..=12).contains(&month)
		|| !(0..=23).contains(&hour)
		|| !(0..=59).contains(&minute)
		|| !(0..=60).contains(&second)
	{
		return None;
	}
	let leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
	let max_day = match month {
		1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
		4 | 6 | 9 | 11 => 30,
		2 if leap => 29,
		2 => 28,
		_ => return None,
	};
	if !(1..=max_day).contains(&day) {
		return None;
	}

	let mut pos = 19;
	let mut millis: i64 = 0;
	if bytes.get(pos) == Some(&b'.') {
		pos += 1;
		let start = pos;
		while pos < bytes.len() && bytes[pos].is_ascii_digit() {
			pos += 1;
		}
		let frac = &bytes[start..pos];
		if frac.is_empty() {
			return None;
		}
		let mut scale = 100_i64;
		for &b in frac.iter().take(3) {
			millis += i64::from(b - b'0') * scale;
			scale /= 10;
		}
	}

	let tz = &bytes[pos..];
	let offset_secs: i64 = match tz {
		[b'Z'] | [b'z'] => 0,
		[sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
			let tz_h = parse_digits(&[*h1, *h2])?;
			let tz_m = parse_digits(&[*m1, *m2])?;
			if tz_h > 23 || tz_m > 59 {
				return None;
			}
			let secs = tz_h * 3600 + tz_m * 60;
			if *sign == b'-' { -secs } else { secs }
		}
		_ => return None,
	};

	// Howard Hinnant's civil-from/to-days algorithm (exact for all proleptic Gregorian dates).
	let y = year - i64::from(month <= 2);
	let era = y.div_euclid(400);
	let yoe = y - era * 400; // [0, 399]
	let m = month + if month > 2 { -3 } else { 9 }; // [0, 11]
	let doy = (153 * m + 2) / 5 + day - 1; // [0, 365]
	let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
	let days_since_epoch = era * 146_097 + doe - 719_468;

	let secs = days_since_epoch
		.checked_mul(86_400)?
		.checked_add(hour * 3600 + minute * 60 + second)?
		.checked_sub(offset_secs)?;
	secs.checked_mul(1000)?.checked_add(millis)
}

#[derive(Deserialize)]
struct AntigravityTokenFile {
	#[serde(default)]
	id_token_email: Option<String>,
	token: AntigravityOAuthToken,
}

#[derive(Deserialize)]
struct AntigravityOAuthToken {
	access_token: String,
	refresh_token: String,
	expiry: String,
}

/// Validate raw `antigravity-oauth-token` JSON bytes and convert them into a
/// [`LocalAuthBundleUpload`] for `PUT auth/bundle`.
pub fn parse_antigravity_bundle(
	raw: &[u8],
	base_generation: Option<i64>,
) -> io::Result<LocalAuthBundleUpload> {
	let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidData, msg);
	if raw.is_empty() || raw.len() > MAX_AUTH_BUNDLE_BYTES {
		return Err(invalid("Antigravity auth bundle exceeds size bounds"));
	}
	let parsed: AntigravityTokenFile =
		serde_json::from_slice(raw).map_err(|_| invalid("invalid Antigravity OAuth token JSON"))?;
	if parsed.token.access_token.trim().is_empty() || parsed.token.refresh_token.trim().is_empty() {
		return Err(invalid(
			"Antigravity OAuth token missing access_token or refresh_token",
		));
	}
	let expires_at_ms = parse_rfc3339_to_unix_ms(parsed.token.expiry.trim())
		.filter(|&ms| ms > 0)
		.ok_or_else(|| invalid("Antigravity OAuth token has invalid RFC 3339 expiry"))?;
	let account_label = parsed
		.id_token_email
		.map(|email| email.trim().to_owned())
		.filter(|email| !email.is_empty());
	Ok(LocalAuthBundleUpload {
		bundle_b64: STANDARD.encode(raw),
		expires_at_ms,
		account_label,
		base_generation,
	})
}

/// Read `$HOME/.gemini/antigravity-cli/antigravity-oauth-token` without following symlinks,
/// bounded by [`MAX_AUTH_BUNDLE_BYTES`].
pub fn read_antigravity_token(home: &Path) -> io::Result<Vec<u8>> {
	let file = Entry::find(home, ANTIGRAVITY_TOKEN_REL_PATH, false)?.open()?;
	if file.metadata()?.len() > MAX_AUTH_BUNDLE_BYTES as u64 {
		return Err(io::Error::new(
			io::ErrorKind::InvalidData,
			"Antigravity OAuth token file exceeds MAX_AUTH_BUNDLE_BYTES",
		));
	}
	let mut bytes = Vec::new();
	file.take((MAX_AUTH_BUNDLE_BYTES + 1) as u64)
		.read_to_end(&mut bytes)?;
	if bytes.is_empty() || bytes.len() > MAX_AUTH_BUNDLE_BYTES {
		return Err(io::Error::new(
			io::ErrorKind::InvalidData,
			"Antigravity OAuth token file size out of bounds",
		));
	}
	Ok(bytes)
}

/// Decode, validate, and write `bundle_b64` into
/// `$HOME/.gemini/antigravity-cli/antigravity-oauth-token` (`0o600`), returning the raw bytes.
pub fn write_antigravity_token(home: &Path, bundle_b64: &str) -> io::Result<Vec<u8>> {
	let raw = STANDARD
		.decode(bundle_b64)
		.map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid base64 auth bundle"))?;
	let _ = parse_antigravity_bundle(&raw, None)?;
	let target = Entry::find(home, ANTIGRAVITY_TOKEN_REL_PATH, true)?;
	let temp_name = format!(".antigravity-oauth-token.tmp.{}", std::process::id());
	let temp = target.beside(temp_name)?;
	let _ = temp.remove();
	let mut file = temp.create()?;
	file.write_all(&raw)?;
	file.sync_all()?;
	drop(file);
	if let Err(err) = temp.rename(&target) {
		let _ = temp.remove();
		return Err(err);
	}
	Ok(raw)
}

/// Overwrite an open regular file with zeros and flush to storage.
pub fn zeroize_open_file(file: &mut File) -> io::Result<()> {
	let len = file.metadata()?.len();
	if len == 0 {
		return Ok(());
	}
	file.seek(SeekFrom::Start(0))?;
	let zeros = [0u8; 4096];
	let mut remaining = len;
	while remaining > 0 {
		let chunk = (remaining as usize).min(zeros.len());
		file.write_all(&zeros[..chunk])?;
		remaining -= chunk as u64;
	}
	let _ = file.sync_data();
	Ok(())
}

/// Zero-overwrite and unlink a regular file inside `parent_fd` without following symlinks.
pub fn zeroize_and_unlink_at(
	parent: &std::os::fd::OwnedFd,
	name: &std::ffi::CStr,
) -> io::Result<()> {
	if let Ok(mut file) = open_file(parent, name, OFlags::WRONLY) {
		let _ = zeroize_open_file(&mut file);
	} else if let Ok(st) = rustix::fs::statat(parent, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
		&& rustix::fs::FileType::from_raw_mode(st.st_mode) == rustix::fs::FileType::RegularFile
	{
		let _ = rustix::fs::chmodat(
			parent,
			name,
			Mode::from_raw_mode(0o600),
			rustix::fs::AtFlags::empty(),
		);
		if let Ok(mut file) = open_file(parent, name, OFlags::WRONLY) {
			let _ = zeroize_open_file(&mut file);
		}
	}
	match rustix::fs::unlinkat(parent, name, rustix::fs::AtFlags::empty()) {
		Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
		Err(err) => Err(err.into()),
	}
}

/// Zero-overwrite and unlink `$HOME/.gemini/antigravity-cli/antigravity-oauth-token`
/// without following symlinks. Succeeds if the file is already absent.
pub fn zeroize_and_unlink_antigravity_token(home: &Path) -> io::Result<()> {
	let entry = match Entry::find(home, ANTIGRAVITY_TOKEN_REL_PATH, false) {
		Ok(entry) => entry,
		Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
		Err(err) => return Err(err),
	};
	if let Ok(mut file) = entry.open_write_for_zeroize() {
		let _ = zeroize_open_file(&mut file);
	}
	match entry.remove() {
		Ok(()) => Ok(()),
		Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
		Err(err) => Err(err),
	}
}

#[cfg(test)]
mod tests {
	use std::{fs, os::unix::fs::symlink};

	use serde_json::json;

	use super::*;

	#[test]
	fn rfc3339_parser_handles_utc_offsets_fractional_seconds_and_leap_years() {
		assert_eq!(parse_rfc3339_to_unix_ms("1970-01-01T00:00:00Z"), Some(0));
		assert_eq!(
			parse_rfc3339_to_unix_ms("2026-06-15T12:34:56.789Z"),
			Some(1_781_526_896_789)
		);
		assert_eq!(
			parse_rfc3339_to_unix_ms("2026-06-15T21:34:56+09:00"),
			Some(1_781_526_896_000)
		);
		assert_eq!(
			parse_rfc3339_to_unix_ms("2024-02-29T00:00:00Z"),
			Some(1_709_164_800_000)
		);
		assert_eq!(parse_rfc3339_to_unix_ms("2025-02-29T00:00:00Z"), None);
		assert_eq!(parse_rfc3339_to_unix_ms("not-a-timestamp"), None);
	}

	#[test]
	fn antigravity_bundle_validates_fields_size_and_nofollow() {
		let valid = json!({
			"auth_method": "consumer",
			"id_token_email": "alice@example.com",
			"token": {
				"access_token": "ya29.access",
				"refresh_token": "1//refresh",
				"token_type": "Bearer",
				"expiry": "2027-01-02T10:00:00Z",
				"expires_in": 3599
			}
		});
		let raw = serde_json::to_vec(&valid).unwrap();
		let upload = parse_antigravity_bundle(&raw, Some(5)).unwrap();
		assert_eq!(upload.account_label.as_deref(), Some("alice@example.com"));
		assert_eq!(upload.base_generation, Some(5));
		assert_eq!(upload.expires_at_ms, 1_798_884_000_000);
		assert_eq!(STANDARD.decode(&upload.bundle_b64).unwrap(), raw);

		// Reject empty access/refresh token and oversized bundles
		let empty_refresh = json!({
			"token": {
				"access_token": "a",
				"refresh_token": "",
				"expiry": "2027-01-02T10:00:00Z"
			}
		});
		assert!(
			parse_antigravity_bundle(&serde_json::to_vec(&empty_refresh).unwrap(), None).is_err()
		);
		assert!(parse_antigravity_bundle(&vec![b' '; MAX_AUTH_BUNDLE_BYTES + 1], None).is_err());

		// Write, read, zeroize & unlink, and reject symlinks
		let home = tempfile::tempdir().unwrap();
		let written = write_antigravity_token(home.path(), &upload.bundle_b64).unwrap();
		assert_eq!(written, raw);
		assert_eq!(read_antigravity_token(home.path()).unwrap(), raw);
		zeroize_and_unlink_antigravity_token(home.path()).unwrap();
		assert!(read_antigravity_token(home.path()).is_err());

		let outside = tempfile::tempdir().unwrap();
		let outside_token = outside.path().join("tok");
		fs::write(&outside_token, &raw).unwrap();
		symlink(&outside_token, home.path().join(ANTIGRAVITY_TOKEN_REL_PATH)).unwrap();
		assert!(read_antigravity_token(home.path()).is_err());
	}
}
