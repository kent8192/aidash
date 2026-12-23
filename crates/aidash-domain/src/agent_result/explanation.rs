//! Why a call did not end in a result.

use super::{Statement, StaticText, ToolName};
use serde::Serialize;
use std::collections::BTreeMap;

/// A stable name for one kind of outcome, built by [`agent_code!`](crate::agent_code). The
/// repeat guard compares refusals by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct AgentCode(&'static str);

impl AgentCode {
	#[doc(hidden)]
	pub const fn of<T: StaticText>() -> Self {
		Self(T::TEXT)
	}

	pub const fn as_str(self) -> &'static str {
		self.0
	}
}

/// What making the same call again would do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SameCall {
	FailsAgain,
	MaySucceed,
	Unknown,
}

/// A tool this Run can call, offered as a way forward.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Means(ToolName);

impl Means {
	pub fn as_str(&self) -> &str {
		self.0.as_str()
	}

	/// `name`, if it is one of the Run's bound `tools`.
	pub fn bound<T>(name: &str, tools: &BTreeMap<String, T>) -> Option<Self> {
		ToolName::parse(name)
			.filter(|_| tools.contains_key(name))
			.map(Self)
	}
}

/// Who wrote quoted words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QuoteAuthor {
	/// A tool from outside Aidash: a Tenant HTTP or MCP tool, or an external Agent.
	Tool {
		name: ToolName,
	},
	/// The parser that read the call's arguments.
	InputDecoder,
	Database,
	/// An outside service that is not called as a tool.
	Service,
	Node,
	Person,
	/// An Agent of Aidash, this one or another: words it wrote. An external Agent called as a
	/// tool is a [`Tool`](Self::Tool). Which Participant it was is named beside the quote.
	Agent,
	/// A tool that still answers in the old, untyped form (#2199). Removed with
	/// [`AgentResult::from_untyped`](super::AgentResult::from_untyped).
	Untyped,
}

/// Words that are not Aidash's, kept apart from the message and never rewritten.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Quote {
	author: QuoteAuthor,
	text: String,
}

impl Quote {
	pub fn new(author: QuoteAuthor, text: impl Into<String>) -> Self {
		Self {
			author,
			text: text.into(),
		}
	}

	pub fn author(&self) -> &QuoteAuthor {
		&self.author
	}

	pub fn text(&self) -> &str {
		&self.text
	}
}

/// What an Agent is told about a call that was rejected, failed, or has an unknown outcome.
///
/// ```
/// use aidash_domain::{agent_code, statement};
/// use aidash_domain::agent_result::{Explanation, SameCall};
/// let code = agent_code!("FILE_MISSING");
/// let message = statement!("The file is not there.");
/// let _ = Explanation::new(code, message, SameCall::FailsAgain);
/// ```
///
/// Every required field is given.
///
/// ```compile_fail
/// use aidash_domain::{agent_code, statement};
/// use aidash_domain::agent_result::Explanation;
/// let code = agent_code!("FILE_MISSING");
/// let message = statement!("The file is not there.");
/// let _ = Explanation::new(code, message);
/// ```
///
/// The constructor is the only way to build one.
///
/// ```compile_fail
/// use aidash_domain::{agent_code, statement};
/// use aidash_domain::agent_result::Explanation;
/// let code = agent_code!("FILE_MISSING");
/// let message = statement!("The file is not there.");
/// let _ = Explanation { code, message };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Explanation {
	code: AgentCode,
	message: Statement,
	/// Set by the status constructors. An explanation outside a result says nothing about it.
	#[serde(skip_serializing_if = "Option::is_none")]
	may_have_run: Option<bool>,
	same_call: SameCall,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	available: Vec<Means>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	quotes: Vec<Quote>,
}

impl Explanation {
	/// Whether the call may have run is not said here: each constructor of
	/// [`AgentResult`](super::AgentResult) states it.
	pub fn new(code: AgentCode, message: Statement, same_call: SameCall) -> Self {
		Self {
			code,
			message,
			may_have_run: None,
			same_call,
			available: Vec::new(),
			quotes: Vec::new(),
		}
	}

	/// Add ways forward that this Run has.
	pub fn offering(mut self, means: impl IntoIterator<Item = Means>) -> Self {
		self.available.extend(means);
		self
	}

	pub fn quoting(mut self, quote: Quote) -> Self {
		self.quotes.push(quote);
		self
	}

	pub(super) fn having_run(mut self, may_have_run: bool) -> Self {
		self.may_have_run = Some(may_have_run);
		self
	}

	pub fn code(&self) -> AgentCode {
		self.code
	}

	pub fn message(&self) -> &Statement {
		&self.message
	}

	/// `None` until the explanation is in a result.
	pub fn may_have_run(&self) -> Option<bool> {
		self.may_have_run
	}

	pub fn same_call(&self) -> SameCall {
		self.same_call
	}

	pub fn available(&self) -> &[Means] {
		&self.available
	}

	pub fn quotes(&self) -> &[Quote] {
		&self.quotes
	}
}

/// The text an error type gives an Agent. A type without it cannot become a result.
///
/// Implementations match their variants without a catch-all arm, so a new variant does not
/// compile until it has text:
///
/// ```
/// use aidash_domain::{agent_code, statement};
/// use aidash_domain::agent_result::{Explain, Explanation, SameCall};
/// enum Lost { File, Volume }
/// impl Explain for Lost {
///     fn explain(&self) -> Explanation {
///         let message = match self {
///             Self::File => statement!("The file is not there."),
///             Self::Volume => statement!("The volume is not there."),
///         };
///         Explanation::new(agent_code!("LOST"), message, SameCall::FailsAgain)
///     }
/// }
/// ```
///
/// ```compile_fail
/// use aidash_domain::{agent_code, statement};
/// use aidash_domain::agent_result::{Explain, Explanation, SameCall};
/// enum Lost { File, Volume }
/// impl Explain for Lost {
///     fn explain(&self) -> Explanation {
///         let message = match self {
///             Self::File => statement!("The file is not there."),
///         };
///         Explanation::new(agent_code!("LOST"), message, SameCall::FailsAgain)
///     }
/// }
/// ```
pub trait Explain {
	fn explain(&self) -> Explanation;
}

impl Explain for Explanation {
	fn explain(&self) -> Explanation {
		self.clone()
	}
}
