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
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub load_balancing: Vec<LoadBalancing>,
}

// Keep each wire variant closed while giving callers pure Registry or identity
// references. Agent instructions, roles, tools, Secrets, and models live on the
// Registry definition; work-specific instructions live on the Task (ADR 0193).
// The one exception is `model`: an Agent seat names an approved model only when
// its Agent definition leaves the model unset (ADR 0192). Validation refuses it
// on every other kind of seat.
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
                #[schemars(length(min = 1, max = 500))]
                why: String,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                model: Option<String>,
            }),+
        }

        impl Participant {
            pub fn id(&self) -> &str { match self { $(Self::$kind { id, .. } => id),+ } }
            pub fn why(&self) -> &str { match self { $(Self::$kind { why, .. } => why),+ } }
            pub fn model(&self) -> Option<&str> {
                match self { $(Self::$kind { model, .. } => model.as_deref()),+ }
            }
            pub fn kind(&self) -> ParticipantKind {
                match self { $(Self::$kind { .. } => ParticipantKind::$kind),+ }
            }
        }
    }
}

participants!(
	Agent(agent: String),
	ExternalAgent(external_agent: String),
	Person(person: String),
	Node(node: String)
);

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
pub struct QueuedShape {
	pub queue: String,
	pub body: Box<Shape>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum StarSpoke {
	Member(String),
	Queued(QueuedShape),
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Star {
	pub hub: String,
	pub spokes: Vec<StarSpoke>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum ParallelSpec {
	Parts(#[schemars(length(min = 2))] Vec<Shape>),
	Queued(QueuedShape),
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

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoadBalancing {
	pub queue: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub source: Option<QueueSource>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub scaling: Option<QueueScaling>,
	/// What done means for an item of this queue; an item's own
	/// `completion_criteria` overrides it (#1403).
	#[schemars(length(min = 1, max = 500))]
	pub completion_criteria: String,
	#[schemars(length(min = 1, max = 500))]
	pub why: String,
}

impl LoadBalancing {
	/// The criteria an item is judged against: its own when it states one,
	/// otherwise the queue's.
	pub fn effective_criteria<'a>(&'a self, item: &'a QueueItemSpec) -> &'a str {
		item.completion_criteria
			.as_deref()
			.filter(|own| !own.trim().is_empty())
			.unwrap_or(&self.completion_criteria)
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum QueueSource {
	Items { items: Vec<QueueItemInput> },
	ManifestPath { manifest_path: String },
	Glob { glob: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum QueueItemInput {
	Shorthand(String),
	Structured(QueueItemSpec),
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QueueItemSpec {
	pub item_id: String,
	pub instruction: String,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub inputs: Vec<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub completion_criteria: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScalingMode {
	#[default]
	Dynamic,
}

/// Host-managed dynamic scaling. The protective concurrency ceiling is not
/// part of this contract: a person owns it per (Thread, queue) through the
/// queue limit control, and the Conductor never chooses it (ADR 0193).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QueueScaling {
	#[serde(default)]
	pub mode: ScalingMode,
}

/// Drop a person-owned ceiling a Saved Topology saved before the limit moved
/// outside the document (ADR 0193). A saved team still names its queues with
/// their `source` and `mode`; a person sets the limit for the Thread after
/// starting it.
pub fn drop_person_limits(document: &mut serde_json::Value) {
	let Some(entries) = document
		.get_mut("load_balancing")
		.and_then(serde_json::Value::as_array_mut)
	else {
		return;
	};
	for entry in entries {
		let Some(scaling) = entry
			.get_mut("scaling")
			.and_then(serde_json::Value::as_object_mut)
		else {
			continue;
		};
		scaling.remove("max_concurrency");
		scaling.remove("why_limit");
	}
}

// Read the operator and its reason in either order without buffering a
// subtree or dropping duplicate keys. Derive the schema from the same list.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Operator {
	One,
	Chain,
	Star,
	Tree,
	Ring,
	Mesh,
	Board,
	Series,
	Parallel,
	Substitute,
	Loop,
	Overlay,
	Queue,
}

impl Operator {
	pub fn name(self) -> &'static str {
		match self {
			Self::One => "one",
			Self::Chain => "chain",
			Self::Star => "star",
			Self::Tree => "tree",
			Self::Ring => "ring",
			Self::Mesh => "mesh",
			Self::Board => "board",
			Self::Series => "series",
			Self::Parallel => "parallel",
			Self::Substitute => "substitute",
			Self::Loop => "loop",
			Self::Overlay => "overlay",
			Self::Queue => "queue",
		}
	}
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub enum Shape {
	One {
		one: String,
		#[schemars(length(min = 1, max = 500))]
		why: String,
	},
	Chain {
		chain: Vec<String>,
		#[schemars(length(min = 1, max = 500))]
		why: String,
	},
	Star {
		star: Star,
		#[schemars(length(min = 1, max = 500))]
		why: String,
	},
	Tree {
		tree: Tree,
		#[schemars(length(min = 1, max = 500))]
		why: String,
	},
	Ring {
		ring: Ring,
		#[schemars(length(min = 1, max = 500))]
		why: String,
	},
	Mesh {
		mesh: Mesh,
		#[schemars(length(min = 1, max = 500))]
		why: String,
	},
	Board {
		board: Board,
		#[schemars(length(min = 1, max = 500))]
		why: String,
	},
	Series {
		#[schemars(length(min = 2))]
		series: Vec<Shape>,
		#[schemars(length(min = 1, max = 500))]
		why: String,
	},
	Parallel {
		parallel: ParallelSpec,
		#[schemars(length(min = 1, max = 500))]
		why: String,
	},
	Substitute {
		substitute: Substitute,
		#[schemars(length(min = 1, max = 500))]
		why: String,
	},
	Loop {
		r#loop: Loop,
		#[schemars(length(min = 1, max = 500))]
		why: String,
	},
	Overlay {
		overlay: [Box<Shape>; 2],
		#[schemars(length(min = 1, max = 500))]
		why: String,
	},
	Queue {
		queue: String,
		body: Box<Shape>,
		#[schemars(length(min = 1, max = 500))]
		why: String,
	},
}

impl Shape {
	pub fn operator(&self) -> Operator {
		match self {
			Self::One { .. } => Operator::One,
			Self::Chain { .. } => Operator::Chain,
			Self::Star { .. } => Operator::Star,
			Self::Tree { .. } => Operator::Tree,
			Self::Ring { .. } => Operator::Ring,
			Self::Mesh { .. } => Operator::Mesh,
			Self::Board { .. } => Operator::Board,
			Self::Series { .. } => Operator::Series,
			Self::Parallel { .. } => Operator::Parallel,
			Self::Substitute { .. } => Operator::Substitute,
			Self::Loop { .. } => Operator::Loop,
			Self::Overlay { .. } => Operator::Overlay,
			Self::Queue { .. } => Operator::Queue,
		}
	}

	pub fn why(&self) -> &str {
		match self {
			Self::One { why, .. }
			| Self::Chain { why, .. }
			| Self::Star { why, .. }
			| Self::Tree { why, .. }
			| Self::Ring { why, .. }
			| Self::Mesh { why, .. }
			| Self::Board { why, .. }
			| Self::Series { why, .. }
			| Self::Parallel { why, .. }
			| Self::Substitute { why, .. }
			| Self::Loop { why, .. }
			| Self::Overlay { why, .. }
			| Self::Queue { why, .. } => why,
		}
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
			fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<Shape, M::Error> {
				enum Body {
					One(String),
					Chain(Vec<String>),
					Star(Star),
					Tree(Tree),
					Ring(Ring),
					Mesh(Mesh),
					Board(Board),
					Series(Vec<Shape>),
					Parallel(ParallelSpec),
					Substitute(Substitute),
					Loop(Loop),
					Overlay([Box<Shape>; 2]),
				}
				let mut op_body: Option<Body> = None;
				let mut queue_name: Option<String> = None;
				let mut queue_body: Option<Box<Shape>> = None;
				let mut reason: Option<String> = None;
				#[derive(Deserialize)]
				#[serde(field_identifier, rename_all = "snake_case")]
				enum Key {
					Why,
					One,
					Chain,
					Star,
					Tree,
					Ring,
					Mesh,
					Board,
					Series,
					Parallel,
					Substitute,
					Loop,
					Overlay,
					Queue,
					Body,
				}
				while let Some(key) = map.next_key::<Key>()? {
					match key {
						Key::Why if reason.is_none() => reason = Some(map.next_value()?),
						Key::Why => return Err(de::Error::duplicate_field("why")),
						Key::Queue if queue_name.is_none() && op_body.is_none() => {
							queue_name = Some(map.next_value()?);
						}
						Key::Queue => {
							return Err(de::Error::custom(
								"use exactly one shape or composition per object",
							));
						}
						Key::Body if queue_body.is_none() && op_body.is_none() => {
							queue_body = Some(map.next_value()?);
						}
						Key::Body => {
							return Err(de::Error::custom("body is valid only on a queue shape"));
						}
						other => {
							if op_body.is_some() || queue_name.is_some() || queue_body.is_some() {
								return Err(de::Error::custom(
									"use exactly one shape or composition per object",
								));
							}
							op_body = Some(match other {
								Key::One => Body::One(map.next_value()?),
								Key::Chain => Body::Chain(map.next_value()?),
								Key::Star => Body::Star(map.next_value()?),
								Key::Tree => Body::Tree(map.next_value()?),
								Key::Ring => Body::Ring(map.next_value()?),
								Key::Mesh => Body::Mesh(map.next_value()?),
								Key::Board => Body::Board(map.next_value()?),
								Key::Series => Body::Series(map.next_value()?),
								Key::Parallel => Body::Parallel(map.next_value()?),
								Key::Substitute => Body::Substitute(map.next_value()?),
								Key::Loop => Body::Loop(map.next_value()?),
								Key::Overlay => Body::Overlay(map.next_value()?),
								Key::Why | Key::Queue | Key::Body => unreachable!(),
							});
						}
					}
				}
				let why = reason.ok_or_else(|| de::Error::missing_field("why"))?;
				if let Some(queue) = queue_name {
					let body = queue_body.ok_or_else(|| de::Error::missing_field("body"))?;
					return Ok(Shape::Queue { queue, body, why });
				}
				if queue_body.is_some() {
					return Err(de::Error::missing_field("queue"));
				}
				match op_body {
					Some(Body::One(one)) => Ok(Shape::One { one, why }),
					Some(Body::Chain(chain)) => Ok(Shape::Chain { chain, why }),
					Some(Body::Star(star)) => Ok(Shape::Star { star, why }),
					Some(Body::Tree(tree)) => Ok(Shape::Tree { tree, why }),
					Some(Body::Ring(ring)) => Ok(Shape::Ring { ring, why }),
					Some(Body::Mesh(mesh)) => Ok(Shape::Mesh { mesh, why }),
					Some(Body::Board(board)) => Ok(Shape::Board { board, why }),
					Some(Body::Series(series)) => Ok(Shape::Series { series, why }),
					Some(Body::Parallel(parallel)) => Ok(Shape::Parallel { parallel, why }),
					Some(Body::Substitute(substitute)) => Ok(Shape::Substitute { substitute, why }),
					Some(Body::Loop(r#loop)) => Ok(Shape::Loop { r#loop, why }),
					Some(Body::Overlay(overlay)) => Ok(Shape::Overlay { overlay, why }),
					None => Err(de::Error::custom("add a shape or composition beside why")),
				}
			}
		}
		d.deserialize_map(Visitor)
	}
}
