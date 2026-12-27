//! What the App API says a request failed with, in `extensions.code`.

/// Every code the App API sends. Apps turn them into HTTP statuses, so a new
/// one belongs in the `statusForErrorCode` of the shipped apps too, which the
/// tests check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppApiErrorCode {
	Unauthorized,
	Forbidden,
	Refused,
	BudgetExhausted,
	NotFound,
	Conflict,
	VersionConflict,
	Invalid,
	Unprocessable,
	RuleViolation,
	DuplicateKey,
	BrokenReference,
	QuotaExceeded,
	Unavailable,
	Internal,
}

impl AppApiErrorCode {
	pub const ALL: [Self; 15] = [
		Self::Unauthorized,
		Self::Forbidden,
		Self::Refused,
		Self::BudgetExhausted,
		Self::NotFound,
		Self::Conflict,
		Self::VersionConflict,
		Self::Invalid,
		Self::Unprocessable,
		Self::RuleViolation,
		Self::DuplicateKey,
		Self::BrokenReference,
		Self::QuotaExceeded,
		Self::Unavailable,
		Self::Internal,
	];

	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Unauthorized => "UNAUTHORIZED",
			Self::Forbidden => "FORBIDDEN",
			Self::Refused => "REFUSED",
			Self::BudgetExhausted => "BUDGET_EXHAUSTED",
			Self::NotFound => "NOT_FOUND",
			Self::Conflict => "CONFLICT",
			Self::VersionConflict => "VERSION_CONFLICT",
			Self::Invalid => "INVALID",
			Self::Unprocessable => "UNPROCESSABLE",
			Self::RuleViolation => "RULE_VIOLATION",
			Self::DuplicateKey => "DUPLICATE_KEY",
			Self::BrokenReference => "BROKEN_REFERENCE",
			Self::QuotaExceeded => "QUOTA_EXCEEDED",
			Self::Unavailable => "UNAVAILABLE",
			Self::Internal => "INTERNAL",
		}
	}
}
