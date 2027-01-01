use crate::{ArchiveError, Fingerprint, Options, Written, walk::Walk};
use flate2::{Compression, write::GzEncoder};
use std::{
	io::{self, Write},
	path::Path,
};
use tar::Builder;

/// Write an archive of `root` to `output`. An error leaves a part of an archive
/// there, which no reader accepts as a whole one.
pub fn write(root: &Path, options: &Options, output: impl Write) -> Result<Written, ArchiveError> {
	// Learn the size and initial tree state first, so a save over the quota writes nothing
	// and a mutation to an entry ahead of the reader is caught as Unstable.
	let before = survey(root, options)?;
	before.within_quota()?;
	let before_fingerprint = before.fingerprint().digest;
	let encoder = GzEncoder::new(output, Compression::fast());
	let mut walk = Walk::over(root, options, Some(Builder::new(encoder)))?;
	let fingerprint = walk.fingerprint().digest;
	// Each file is whole, and only the same tree before and afterwards shows that they belong
	// together. Private files have no common state to lose.
	if options.faithful
		&& (walk.pre_fingerprint() != before_fingerprint
			|| survey(root, options)?.fingerprint().digest != fingerprint)
	{
		return Err(ArchiveError::Unstable);
	}
	let encoder = walk.close()?.expect("the walk has an output");
	encoder.finish()?.flush()?;
	Ok(Written {
		sha256: std::mem::take(&mut walk.tree).finish(),
		bytes: walk.bytes,
		excluded: walk.excluded,
		excluded_more: walk.excluded_more,
		fingerprint,
	})
}

/// Look at a directory without reading its files.
pub fn fingerprint(root: &Path, options: &Options) -> Result<Fingerprint, ArchiveError> {
	Ok(survey(root, options)?.fingerprint())
}

fn survey<'a>(root: &Path, options: &'a Options) -> Result<Walk<'a, io::Sink>, ArchiveError> {
	Walk::over(root, options, None)
}
