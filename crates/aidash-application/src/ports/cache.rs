//! Optional per-dispatch witness hand-off. No sink can request another inference.
use super::InferenceProgressSink;
use aidash_domain::{
	media::MediaKey,
	projection::CacheScope,
	provider::{
		cache::{Diagnostic, Previous},
		progress::InferenceProgress,
	},
};
use std::sync::{Mutex, PoisonError};

/// Anchors omitted by this request's replay checks. Only their keyed
/// digests survive the request, so a continuing denial is not a new rewrite.
#[derive(Default)]
pub struct MediaOmissions {
	pub unavailable: Vec<MediaKey>,
	pub unsupported: Vec<MediaKey>,
}

/// Transient labels for portions of the Request Head. Neither this structure
/// nor any of its inputs is serialized or submitted to the diagnostic store.
pub struct CacheProbe {
	pub previous: Previous,
	pub scope: CacheScope,
	pub compactions: u64,
	pub generation: u64,
	pub fallback: bool,
	pub media_epoch: u64,
	pub omissions: MediaOmissions,
	/// Count of authorized Journal definitions at the end of the function
	/// list. Only V5 head-rebuild routes can gain them after first offload.
	pub journal_tools: Option<usize>,
	pub rebuild: bool,
	pub strict: bool,
	/// Bytes of the immutable instruction contract, excluding the transport's salt.
	pub fixed_instruction_bytes: usize,
	pub index: String,
	pub skills: Vec<String>,
	witness: Mutex<Option<Diagnostic>>,
}

impl CacheProbe {
	pub fn new(scope: CacheScope, previous: Previous) -> Self {
		Self {
			previous,
			scope,
			compactions: 0,
			generation: 0,
			fallback: false,
			media_epoch: 0,
			omissions: MediaOmissions::default(),
			journal_tools: None,
			rebuild: false,
			strict: false,
			fixed_instruction_bytes: 0,
			index: String::new(),
			skills: Vec::new(),
			witness: Mutex::new(None),
		}
	}

	pub fn offer(&self, diagnostic: Diagnostic) {
		*self.witness.lock().unwrap_or_else(PoisonError::into_inner) = Some(diagnostic);
	}

	pub fn take(&self) -> Option<Diagnostic> {
		self.witness
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.take()
	}
}

impl InferenceProgressSink for CacheProbe {
	fn offer(&self, _: InferenceProgress) {}
	fn cache_probe(&self) -> Option<&CacheProbe> {
		Some(self)
	}
}
