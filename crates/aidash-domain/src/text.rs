//! Closed sets of names, each with its text in one place.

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
