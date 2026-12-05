use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, de};
use std::{collections::BTreeMap, fmt};

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Topology {
	pub participants: Vec<Participant>,
	pub shape: Shape,
	pub threads: Vec<Thread>,
	pub entry_points: Vec<String>,
	pub exit_points: Vec<String>,
	#[schemars(length(min = 1, max = 500))]
	pub why_entry_exit: String,
}

// Keep each wire variant closed while giving callers a shared set of fields.
macro_rules! participants {
    ($($kind:ident($key:ident: $ty:ty)),+) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
        #[serde(rename_all = "snake_case")]
        pub enum ParticipantKind { $($kind),+ }

        impl ParticipantKind {
            pub fn name(self) -> &'static str {
                match self { $(Self::$kind => stringify!($key)),+ }
            }
        }

        #[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
        #[serde(untagged, deny_unknown_fields)]
        #[schemars(rename = "TopologyParticipant")]
        pub enum Participant {
            $($kind {
                $key: $ty,
                id: String,
                #[schemars(length(max = 2000))]
                role: String,
                #[schemars(length(min = 1, max = 500))]
                why: String,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                model: Option<String>,
                #[serde(default)]
                tools: Vec<String>,
                #[serde(default)]
                secrets: Vec<String>,
            }),+
        }

        impl Participant {
            pub fn id(&self) -> &str { match self { $(Self::$kind { id, .. } => id),+ } }
            pub fn why(&self) -> &str { match self { $(Self::$kind { why, .. } => why),+ } }
            pub fn role(&self) -> &str { match self { $(Self::$kind { role, .. } => role),+ } }
            pub fn tools(&self) -> &[String] { match self { $(Self::$kind { tools, .. } => tools),+ } }
            pub fn secrets(&self) -> &[String] { match self { $(Self::$kind { secrets, .. } => secrets),+ } }
            pub fn kind(&self) -> ParticipantKind {
                match self { $(Self::$kind { .. } => ParticipantKind::$kind),+ }
            }
        }
    }
}

participants!(Agent(agent: String), Draft(draft: Draft), Person(person: String), Node(node: String));

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "TopologyDraft")]
pub struct Draft {
	pub policy: String,
	pub instructions: String,
}

pub type Pair = [String; 2];

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "TopologyThread")]
pub struct Thread {
	pub id: String,
	pub participants: Vec<String>,
	pub writers: Vec<String>,
	pub ask: Vec<Pair>,
	pub pass: Vec<Pair>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub wake: Option<Wake>,
	#[schemars(length(min = 1, max = 500))]
	pub why: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Wake {
	Named,
	All,
	Moderator(String),
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Star {
	pub hub: String,
	pub spokes: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Tree {
	pub root: String,
	pub children: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Ring {
	pub order: Vec<String>,
	#[schemars(range(min = 1, max = u64::MAX))]
	pub rounds: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Mesh {
	/// Local interfaces when composition hides the points from the root.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub entry_points: Option<Vec<String>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub exit_points: Option<Vec<String>>,
	pub members: Vec<String>,
	pub pairs: Option<Vec<Pair>>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Board {
	/// Local interfaces when composition hides the points from the root.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub entry_points: Option<Vec<String>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub exit_points: Option<Vec<String>>,
	pub members: Vec<String>,
	pub wake: Wake,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Substitute {
	pub r#in: Box<Shape>,
	pub replace: String,
	pub with: Box<Shape>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Loop {
	pub body: Box<Shape>,
	#[schemars(range(min = 1, max = u64::MAX))]
	pub rounds: u64,
}

// Read the operator and its reason in either order without buffering a
// subtree or dropping duplicate keys. Derive the schema from the same list.
macro_rules! shapes {
    ($($op:ident($(#[$constraint:meta])* $key:ident: $ty:ty)),+) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
        #[serde(rename_all = "snake_case")]
        pub enum Operator { $($op),+ }

        impl Operator {
            pub fn name(self) -> &'static str {
                match self { $(Self::$op => stringify!($key).trim_start_matches("r#")),+ }
            }
        }

        #[derive(Clone, Debug, Serialize, JsonSchema)]
        #[serde(untagged, deny_unknown_fields)]
        pub enum Shape { $($op { $(#[$constraint])* $key: $ty, #[schemars(length(min = 1, max = 500))] why: String }),+ }
        impl Shape {
            pub fn operator(&self) -> Operator {
                match self { $(Self::$op { .. } => Operator::$op),+ }
            }
            pub fn why(&self) -> &str {
                match self { $(Self::$op { why, .. } => why),+ }
            }
        }
        impl<'de> Deserialize<'de> for Shape {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct Visitor;
                impl<'de> de::Visitor<'de> for Visitor {
                    type Value = Shape;
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        f.write_str("one shape or composition and its why")
                    }
                    fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<Shape,M::Error> {
                        enum Body { $($op($ty)),+ }
                        let mut body = None;
                        let mut reason = None;
                        #[derive(Deserialize)]
                        #[serde(field_identifier, rename_all = "snake_case")]
                        enum Key { Why, $($op),+ }
                        while let Some(key) = map.next_key::<Key>()? {
                            match key {
                                Key::Why if reason.is_none() => reason = Some(map.next_value()?),
                                Key::Why => return Err(de::Error::duplicate_field("why")),
                                $(Key::$op if body.is_none() => body = Some(Body::$op(map.next_value()?)),)+
                                $(Key::$op)|+ => return Err(de::Error::custom("use exactly one shape or composition per object")),
                            }
                        }
                        let why = reason.ok_or_else(|| de::Error::missing_field("why"))?;
                        match body {
                            $(Some(Body::$op(value)) => Ok(Shape::$op { $key: value, why }),)+
                            None => Err(de::Error::custom("add a shape or composition beside why")),
                        }
                    }
                }
                d.deserialize_map(Visitor)
            }
        }
    }
}

shapes!(One(one: String), Chain(chain: Vec<String>), Star(star: Star), Tree(tree: Tree),
        Ring(ring: Ring), Mesh(mesh: Mesh), Board(board: Board), Series(#[schemars(length(min = 2))] series: Vec<Shape>),
        Parallel(#[schemars(length(min = 2))] parallel: Vec<Shape>), Substitute(substitute: Substitute),
        Loop(r#loop: Loop), Overlay(overlay: [Box<Shape>; 2]));
