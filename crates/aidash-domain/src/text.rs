//! Names: closed sets with each text in one place, and what people may call their own things.
use crate::{Error, Result};

const MAX_SLUG_BYTES: usize = 63;
const MAX_LABEL_CHARS: usize = 100;

/// Declares an enum together with the one name each variant has in the database, on the wire and
/// in a log. Naming a variant twice, once for serde and once for the column, lets them drift.
macro_rules! text_enum {
	($(
		$(#[$meta:meta])*
		$vis:vis enum $name:ident {
			$($(#[$variant_meta:meta])* $variant:ident => $text:literal),+ $(,)?
		}
	)+) => {$(
		$(#[$meta])*
		#[derive(
			Debug,
			Clone,
			Copy,
			PartialEq,
			Eq,
			PartialOrd,
			Ord,
			Hash,
			serde::Serialize,
			serde::Deserialize,
			schemars::JsonSchema,
		)]
		$vis enum $name {
			$($(#[$variant_meta])* #[serde(rename = $text)] $variant),+
		}

		impl $name {
			pub const ALL: &'static [Self] = &[$(Self::$variant),+];

			pub const fn as_str(self) -> &'static str {
				match self { $(Self::$variant => $text),+ }
			}
		}

		impl std::fmt::Display for $name {
			fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
				f.write_str(self.as_str())
			}
		}

		impl std::str::FromStr for $name {
			type Err = $crate::Error;

			fn from_str(text: &str) -> $crate::Result<Self> {
				match text {
					$($text => Ok(Self::$variant),)+
					_ => Err($crate::Error::Invalid(
						concat!("unknown ", stringify!($name)).into(),
					)),
				}
			}
		}

		impl TryFrom<String> for $name {
			type Error = $crate::Error;

			fn try_from(text: String) -> $crate::Result<Self> {
				text.parse()
			}
		}
	)+};
}
pub(crate) use text_enum;

/// Lowercase letters, digits and inner hyphens.
pub(crate) fn is_slug(text: &str) -> bool {
	!text.is_empty()
		&& text.len() <= MAX_SLUG_BYTES
		&& text
			.bytes()
			.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
		&& !text.starts_with('-')
		&& !text.ends_with('-')
}

/// Declares the name that a thing has in a URL.
macro_rules! slugs {
	($($(#[$meta:meta])* $name:ident of $thing:literal;)+) => {$(
		$(#[$meta])*
		#[derive(
			Debug,
			Clone,
			PartialEq,
			Eq,
			PartialOrd,
			Ord,
			Hash,
			serde::Serialize,
			serde::Deserialize,
			schemars::JsonSchema,
		)]
		#[serde(try_from = "String", into = "String")]
		pub struct $name(String);

		impl $name {
			pub fn parse(slug: impl Into<String>) -> $crate::Result<Self> {
				let slug = slug.into();
				if $crate::text::is_slug(&slug) {
					Ok(Self(slug))
				} else {
					Err($crate::Error::Invalid(
						concat!(
							"a ", $thing,
							" slug has 1 to 63 lowercase letters, digits or inner hyphens",
						)
						.into(),
					))
				}
			}

			pub fn as_str(&self) -> &str {
				&self.0
			}
		}

		impl TryFrom<String> for $name {
			type Error = $crate::Error;

			fn try_from(slug: String) -> $crate::Result<Self> {
				Self::parse(slug)
			}
		}

		impl From<$name> for String {
			fn from(slug: $name) -> Self {
				slug.0
			}
		}
	)+};
}
pub(crate) use slugs;

/// The label that a person gives to `thing`, if it can be shown.
pub(crate) fn label(thing: &str, label: impl Into<String>) -> Result<String> {
	let label = label.into();
	if label.trim().is_empty()
		|| label.chars().count() > MAX_LABEL_CHARS
		|| label.chars().any(char::is_control)
	{
		return Err(Error::Invalid(format!(
			"a {thing} label has 1 to {MAX_LABEL_CHARS} printable characters"
		)));
	}
	Ok(label)
}

/// Declares why a rule refuses, with the one code, repeat hint and sentence each reason has. People,
/// logs and Agents read the same sentence, so none of them can be told something else.
macro_rules! refusals {
	($(
		$(#[$meta:meta])*
		pub enum $name:ident {
			$(
				$(#[$variant_meta:meta])*
				$variant:ident $({ $($field:ident: $type:ty),+ $(,)? })?
					=> ($code:literal, $same:ident, $message:literal)
			),+ $(,)?
		}
	)+) => {$(
		$(#[$meta])*
		#[derive(
			Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, thiserror::Error,
		)]
		#[serde(rename_all = "snake_case")]
		pub enum $name {
			$(
				$(#[$variant_meta])*
				#[error($message)]
				$variant $({ $($field: $type),+ })?
			),+
		}

		impl $crate::agent_result::Explain for $name {
			fn explain(&self) -> $crate::agent_result::Explanation {
				match self {$(
					Self::$variant $({ $($field),+ })? => $crate::agent_result::Explanation::new(
						$crate::agent_code!($code),
						$crate::statement!($message $($(, $field = *$field)+)?),
						$crate::agent_result::SameCall::$same,
					)
				),+}
			}
		}
	)+};
}
pub(crate) use refusals;

#[cfg(test)]
mod tests {
	use crate::agent_result::{Explain, SameCall};
	use serde_json::json;

	text_enum! {
		enum Light {
			Red => "red",
			DeepGreen => "deep_green",
		}
	}

	#[test]
	fn one_name_serves_the_wire_the_column_and_the_parser() {
		for &light in Light::ALL {
			assert_eq!(serde_json::to_value(light).unwrap(), json!(light.as_str()));
			assert_eq!(light.as_str().parse::<Light>().unwrap(), light);
			assert_eq!(Light::try_from(light.to_string()).unwrap(), light);
		}
		assert!("green".parse::<Light>().is_err());
	}

	refusals! {
		pub enum Halted {
			Red => ("red_light", MaySucceed, "The light is red."),
			After { seconds: u64 } => ("late", FailsAgain, "The light changed {seconds} s ago."),
		}
	}

	#[test]
	fn a_person_and_an_agent_read_the_same_refusal() {
		for refusal in [Halted::Red, Halted::After { seconds: 3 }] {
			assert_eq!(refusal.explain().message().as_str(), refusal.to_string());
		}
		assert_eq!(Halted::Red.explain().code().as_str(), "red_light");
		assert_eq!(
			Halted::After { seconds: 3 }.explain().same_call(),
			SameCall::FailsAgain
		);
	}
}
