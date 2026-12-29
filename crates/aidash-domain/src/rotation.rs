//! A provider may consume a refresh token even when no answer returns.
//! Only the adapter can match journal entries to the locked connection,
//! revision and pin. Never send a refresh while that base is uncertain.
#[derive(Debug, PartialEq, Eq)]
pub enum Recovery<T> {
	Current,
	Reconnect,
	Commit(T),
}
/// A written Intent, a provider Receipt, then its durable Secret Version.
/// Both adapters store the receipt inside that version. An in-memory receipt
/// alone cannot advance the connection pin.
pub struct Intent<'a>(&'a str);
pub struct Receipt<'a, T> {
	intent: Intent<'a>,
	value: T,
}
pub struct SecretVersion<'a, T> {
	pin: String,
	receipt: Receipt<'a, T>,
}
impl<'a> Intent<'a> {
	pub fn written(version: &'a str) -> Self {
		Self(version)
	}
	pub fn received<T>(self, value: T) -> Receipt<'a, T> {
		Receipt {
			intent: self,
			value,
		}
	}
}
impl<'a, T> Receipt<'a, T> {
	pub fn value(&self) -> &T {
		&self.value
	}
	pub fn persisted(self, pin: String) -> SecretVersion<'a, T> {
		SecretVersion { pin, receipt: self }
	}
}
impl<'a, T> SecretVersion<'a, T> {
	pub fn value(&self) -> &T {
		self.receipt.value()
	}
	pub fn pin(&self) -> &str {
		&self.pin
	}
	/// Return the resolved intent and credentials only after the DB commit.
	pub fn committed(self) -> (&'a str, T) {
		(self.receipt.intent.0, self.receipt.value)
	}
}
impl<T> Recovery<T> {
	/// OAuth embeds the exact base in its receipt. The intent can already
	/// have been cleaned up. Conflicting replacements are never picked by order.
	pub fn oauth(intent: bool, mut receipts: Vec<T>) -> Self {
		match receipts.len() {
			0 if !intent => Self::Current,
			1 => Self::Commit(receipts.remove(0)),
			_ => Self::Reconnect,
		}
	}
	/// Plan rotations additionally bind the intent version and require the
	/// old pin to survive. A missing pin can be partial revocation.
	pub fn plan(
		pinned: bool,
		intents: &[String],
		mut replacements: Vec<T>,
		intent_of: impl Fn(&T) -> &str,
	) -> Self {
		match (pinned, intents, replacements.as_slice()) {
			(true, [], []) => Self::Current,
			(true, [intent], [receipt]) if intent_of(receipt) == intent => {
				Self::Commit(replacements.remove(0))
			}
			_ => Self::Reconnect,
		}
	}
}

#[test]
fn a_crash_never_spends_the_base_twice() {
	use Recovery::*;
	let intents = ["v2".to_owned()];
	let plan = |pin, versions: Vec<&'static str>| Recovery::plan(pin, &intents, versions, |s| *s);
	assert_eq!(plan(true, vec![]), Reconnect);
	assert_eq!(plan(false, vec!["v2"]), Reconnect);
	assert_eq!(plan(true, vec!["other"]), Reconnect);
	assert_eq!(plan(true, vec!["v2", "v2"]), Reconnect);
	assert_eq!(plan(true, vec!["v2"]), Commit("v2"));
	assert_eq!(Recovery::<u8>::oauth(true, vec![]), Reconnect);
	assert_eq!(Recovery::oauth(true, vec![3]), Commit(3));
	assert_eq!(Recovery::oauth(false, vec![3, 4]), Reconnect);
	// After commit the old journal entries no longer match the new base.
	assert_eq!(Recovery::<u8>::oauth(false, vec![]), Current);
}
