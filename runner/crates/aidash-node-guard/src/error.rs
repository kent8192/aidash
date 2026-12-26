use std::{env, fs, io, net, num, path, str, string, sync::mpsc};
use thiserror::Error;

pub(crate) type Result<T> = std::result::Result<T, GuardError>;

#[derive(Debug, Error)]
pub(crate) enum GuardError {
	#[error("{0}")]
	Message(String),
	#[error("{context}: {source}")]
	Context {
		context: &'static str,
		#[source]
		source: Box<GuardError>,
	},
	#[error("node cache full: {0}")]
	CacheFull(String),
	#[error("resource busy")]
	Busy,
	#[error("cleanup owner mismatch: {0}")]
	OwnerMismatch(String),
	#[error("sandbox binding mismatch: foreign namespace ({0})")]
	ForeignNamespace(String),
	#[error("{0}")]
	CleanupCorrupt(String),
	#[error(transparent)]
	Io(#[from] io::Error),
	#[error(transparent)]
	Json(#[from] serde_json::Error),
	#[error(transparent)]
	Toml(#[from] toml::de::Error),
	#[error(transparent)]
	Uuid(#[from] uuid::Error),
	#[error(transparent)]
	Hex(#[from] hex::FromHexError),
	#[error(transparent)]
	Utf8(#[from] str::Utf8Error),
	#[error(transparent)]
	FromUtf8(#[from] string::FromUtf8Error),
	#[error(transparent)]
	ParseInt(#[from] num::ParseIntError),
	#[error(transparent)]
	AddrParse(#[from] net::AddrParseError),
	#[error(transparent)]
	Env(#[from] env::VarError),
	#[error(transparent)]
	TryFromInt(#[from] num::TryFromIntError),
	#[error(transparent)]
	StripPrefix(#[from] path::StripPrefixError),
	#[error(transparent)]
	Errno(#[from] rustix::io::Errno),
	#[error(transparent)]
	RecvTimeout(#[from] mpsc::RecvTimeoutError),
	#[error(transparent)]
	Persist(#[from] tempfile::PersistError),
}

impl From<fs::TryLockError> for GuardError {
	fn from(err: fs::TryLockError) -> Self {
		match err {
			fs::TryLockError::WouldBlock => Self::Busy,
			fs::TryLockError::Error(io_err) => Self::Io(io_err),
		}
	}
}

impl GuardError {
	pub(crate) fn msg(message: impl Into<String>) -> Self {
		Self::Message(message.into())
	}

	pub(crate) fn is_not_found(&self) -> bool {
		match self {
			Self::Io(err) => err.kind() == io::ErrorKind::NotFound,
			Self::Errno(rustix::io::Errno::NOENT) => true,
			Self::Context { source, .. } => source.is_not_found(),
			_ => false,
		}
	}

	pub(crate) fn is_cache_full(&self) -> bool {
		match self {
			Self::CacheFull(_) => true,
			Self::Context { source, .. } => source.is_cache_full(),
			_ => false,
		}
	}

	pub(crate) fn is_enospc_or_edquot(&self) -> bool {
		match self {
			Self::Io(err) => matches!(err.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT)),
			Self::Context { source, .. } => source.is_enospc_or_edquot(),
			_ => false,
		}
	}
}

pub(crate) trait OptionContext<T> {
	fn context(self, message: &'static str) -> Result<T>;
	fn with_context<F: FnOnce() -> String>(self, f: F) -> Result<T>;
}

impl<T> OptionContext<T> for Option<T> {
	fn context(self, message: &'static str) -> Result<T> {
		self.ok_or_else(|| GuardError::msg(message))
	}

	fn with_context<F: FnOnce() -> String>(self, f: F) -> Result<T> {
		self.ok_or_else(|| GuardError::msg(f()))
	}
}

pub(crate) trait ResultContext<T> {
	fn with_context<F: FnOnce() -> &'static str>(self, f: F) -> Result<T>;
}

impl<T> ResultContext<T> for Result<T> {
	fn with_context<F: FnOnce() -> &'static str>(self, f: F) -> Result<T> {
		self.map_err(|source| GuardError::Context {
			context: f(),
			source: Box::new(source),
		})
	}
}

macro_rules! bail {
	($($arg:tt)*) => {
		return Err($crate::error::GuardError::msg(format!($($arg)*)))
	};
}

macro_rules! ensure {
	($cond:expr, $($arg:tt)*) => {
		if !($cond) {
			return Err($crate::error::GuardError::msg(format!($($arg)*)));
		}
	};
}

pub(crate) use {bail, ensure};
