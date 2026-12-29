//! Deployment choices are evaluated once, at Run admission. The graph
//! pins an immutable model revision and its route, including provider pins.
use super::ProjectionVersion;
use crate::{context::Context, registry::EntityRef};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum ImageCap {
	#[serde(rename = "1")]
	One,
	#[serde(rename = "2")]
	Two,
	#[serde(rename = "4")]
	Four,
	#[serde(rename = "8")]
	Eight,
}

impl ImageCap {
	pub const fn count(self) -> usize {
		match self {
			Self::One => 1,
			Self::Two => 2,
			Self::Four => 4,
			Self::Eight => 8,
		}
	}
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Features {
	pub rendering: bool,
	/// Keep the unchanging service instructions with turn requirements,
	/// only on Runs that receive a discovery listing.
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub on_demand_service_guidance: bool,
	/// A request to use a probed route. This never bypasses ADR 0188.
	pub exposure: bool,
	pub images: Option<ImageCap>,
	/// Apply the ADR 0208 eviction batch to the retained-image pilot too.
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub batch_image_eviction: bool,
	pub model_calls: bool,
	pub tool_results: bool,
	/// A threshold selected offline from frozen route comparisons. It may
	/// only reduce the registered limit. Reply Room and recovery still win.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub compaction_tokens: Option<std::num::NonZeroU32>,
}

impl Features {
	pub(crate) fn valid(self) -> bool {
		(!self.batch_image_eviction || self.images.is_some())
			&& (!self.on_demand_service_guidance || self.rendering)
	}

	pub fn compaction_threshold(self, registered: usize) -> usize {
		self.compaction_tokens
			.map_or(registered, |target| registered.min(target.get() as usize))
	}
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
	pub model: EntityRef,
	pub features: Features,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Pin {
	pub features: Features,
	pub salt_version: u32,
	/// Older V5 Runs sent the complete Task in the first message. Keep their
	/// rendering on resume, including after compaction (ADR 0203).
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub task_state: bool,
}

impl Context {
	pub fn cache_features(&self) -> Features {
		self.cache_pin.map(|pin| pin.features).unwrap_or_default()
	}

	/// Only the admission constructor calls this before inserting the Run.
	/// Neither loading nor rechecking the graph can upgrade a resumed Run.
	pub fn pin_native_cache(&mut self, routes: &[Route], salt_version: u32) {
		if self.cache_pin.is_some()
			|| self.native_revision != ProjectionVersion::NativeV4
			|| !self.history.is_empty()
			|| self.usage.is_some()
			|| routes.is_empty()
		{
			return;
		}
		let Some(selected) = self.binding_snapshot.as_deref().and_then(|s| {
			s.definitions
				.iter()
				.find(|d| d.identity == s.agent)
				.and_then(|d| {
					serde_json::from_value::<EntityRef>(d.definition.config.get("model")?.clone())
						.ok()
				})
		}) else {
			return;
		};
		let mut matched = routes.iter().filter(|r| r.model == selected);
		let Some(route) = matched.next() else {
			return;
		};
		if matched.next().is_some()
			|| route.features == Features::default()
			|| !route.features.valid()
		{
			return;
		}
		if route.features.rendering {
			self.native_revision = ProjectionVersion::NativeV5;
		}
		self.cache_pin = Some(Pin {
			features: route.features,
			task_state: route.features.rendering,
			salt_version,
		});
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	#[case(ProjectionVersion::Native)]
	#[case(ProjectionVersion::NativeV4)]
	fn older_runs_have_no_new_rendering_or_fields(#[case] revision: ProjectionVersion) {
		let mut context = Context {
			native_revision: revision,
			..Default::default()
		};
		let original = serde_json::to_vec(&context).unwrap();
		context.pin_native_cache(&[], 2);
		assert_eq!(serde_json::to_vec(&context).unwrap(), original);
		assert!(
			serde_json::to_value(context)
				.unwrap()
				.get("cache_pin")
				.is_none()
		);
	}

	#[rstest]
	fn ordinary_image_replay_records_an_explicit_null_cap_in_the_witness() {
		let features = Features {
			rendering: true,
			on_demand_service_guidance: true,
			exposure: true,
			model_calls: true,
			tool_results: true,
			..Features::default()
		};
		let witness = serde_json::to_value(features).unwrap();
		assert_eq!(witness.get("images"), Some(&serde_json::Value::Null));
		assert!(witness.get("batch_image_eviction").is_none());
	}

	#[rstest]
	fn malformed_pins_cannot_change_a_recovered_run() {
		let mut stored = serde_json::to_value(Context::default()).unwrap();
		stored["native_revision"] = serde_json::json!("native_v5");
		assert!(serde_json::from_value::<Context>(stored.clone()).is_err());
		stored["cache_pin"] =
			serde_json::json!({"features":{"images":"4","rendering":true},"salt_version":7});
		let mut recovered: Context = serde_json::from_value(stored.clone()).unwrap();
		recovered.pin_native_cache(&[], 9);
		assert_eq!(recovered.cache_pin.unwrap().salt_version, 7);
		assert!(!recovered.cache_pin.unwrap().task_state);
		assert_eq!(recovered.cache_features().images, Some(ImageCap::Four));
		assert!(!recovered.cache_features().batch_image_eviction);
		assert!(
			serde_json::to_value(&recovered).unwrap()["cache_pin"]["features"]
				.get("batch_image_eviction")
				.is_none()
		);
		let mut invalid = stored.clone();
		invalid["cache_pin"]["features"] =
			serde_json::json!({"rendering":true,"batch_image_eviction":true});
		assert!(serde_json::from_value::<Context>(invalid).is_err());
		stored["native_revision"] = serde_json::json!("native_v4");
		assert!(serde_json::from_value::<Context>(stored).is_err());
	}
	#[rstest]
	fn cache_threshold_can_only_advance_a_registered_compaction() {
		let features: Features = serde_json::from_str(r#"{"compaction_tokens":80000}"#).unwrap();
		assert_eq!(features.compaction_threshold(128000), 80000);
		assert_eq!(features.compaction_threshold(64000), 64000);
		assert_eq!(Features::default().compaction_threshold(128000), 128000);
		assert!(serde_json::from_str::<Features>(r#"{"compaction_tokens":0}"#).is_err());
	}

	fn admit(model: EntityRef, routes: &[Route]) -> Context {
		use crate::registry::bindings::{BINDING_SCHEMA, BindingSnapshot, QualifiedRef};
		let snapshot = BindingSnapshot {
			schema_version: BINDING_SCHEMA,
			agent: QualifiedRef {

				id: "reader".into(),
				version: "1.0.0".into(),
			},
			workspace_id: uuid::Uuid::from_u128(1).into(),
			bindings: vec![],
			definitions: vec![crate::registry::bindings::ResolvedDefinition::new(
 QualifiedRef { id:"reader".into(), version:"1.0.0".into() },
 serde_json::from_value(serde_json::json!({"id":"reader","version":"1.0.0","kind":"agent","name":{"en":"Reader"},"description":{"en":"Research"},"config":{"model":model}})).unwrap()).unwrap()],
			agent_plugins: vec![],
		};
		let mut context = Context::admitted(snapshot, Default::default());
		context.pin_native_cache(routes, 7);
		context
	}

	#[rstest]
	#[case(Features{batch_image_eviction:true,..Features::default()})]
	#[case(Features{on_demand_service_guidance:true,..Features::default()})]
	fn dependent_settings_alone_cannot_activate_a_pilot(#[case] features: Features) {
		let model = EntityRef {
			id: "fixture".into(),
			version: "1.0.0".into(),
		};
		let routes = [Route {
			model: model.clone(),
			features,
		}];
		assert_eq!(admit(model, &routes).cache_pin, None);
	}

	#[rstest]
	#[case(Features{rendering:true,..Features::default()})]
	#[case(Features{rendering:true,on_demand_service_guidance:true,..Features::default()})]
	#[case(Features{exposure:true,..Features::default()})]
	#[case(Features{images:Some(ImageCap::Four),..Features::default()})]
	#[case(Features{images:Some(ImageCap::Four),batch_image_eviction:true,..Features::default()})]
	#[case(Features{model_calls:true,..Features::default()})]
	#[case(Features{tool_results:true,..Features::default()})]
	fn rollback_only_changes_new_admissions_for_the_selected_model(#[case] features: Features) {
		let model = EntityRef {
			id: "reader-model".into(),
			version: "1.0.0".into(),
		};
		let route = Route {
			model: model.clone(),
			features,
		};
		let selected = std::slice::from_ref(&route);
		let run = admit(model.clone(), selected);
		assert_eq!(run.cache_features(), features);
		assert_eq!(
			run.native_revision.number(),
			if features.rendering { 5 } else { 4 }
		);
		let saved = serde_json::to_vec(&run).unwrap();
		let mut restarted: Context = serde_json::from_slice(&saved).unwrap();
		restarted.pin_native_cache(&[], 8);
		assert_eq!(restarted.cache_pin, run.cache_pin);
		assert_eq!(restarted.cache_pin.unwrap().task_state, features.rendering);
		assert_eq!(restarted.cache_pin.unwrap().salt_version, 7);
		let newer = EntityRef {
			version: "1.0.1".into(),
			..model.clone()
		};
		assert_eq!(admit(newer, selected).cache_pin, None);
		assert_eq!(admit(model.clone(), &[]).cache_pin, None);
		assert_eq!(admit(model, &[route.clone(), route]).cache_pin, None);
	}
}
