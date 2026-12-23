// reinhardt-migration-source: 1
// The model enum accepts `playbook` and no longer accepts `topology`;
// registry/0119 carries the same change physically.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0120_playbooks_state", "registry")
		.add_dependency("registry", "0119_playbooks")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::DropConstraintDefinition {
			table: "registry".into(),
			constraint: Constraint::EnumDomain {
				name: "registry_kind_model_enum_check".into(),
				column: "kind".into(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("agent".into()),
						ModelEnumValue::String("bundle".into()),
						ModelEnumValue::String("embedding".into()),
						ModelEnumValue::String("external_agent".into()),
						ModelEnumValue::String("external_service".into()),
						ModelEnumValue::String("model".into()),
						ModelEnumValue::String("skill".into()),
						ModelEnumValue::String("source".into()),
						ModelEnumValue::String("tool".into()),
						ModelEnumValue::String("topology".into()),
					],
				},
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "registry".into(),
			constraint: Constraint::EnumDomain {
				name: "registry_kind_model_enum_check".into(),
				column: "kind".into(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("agent".into()),
						ModelEnumValue::String("bundle".into()),
						ModelEnumValue::String("embedding".into()),
						ModelEnumValue::String("external_agent".into()),
						ModelEnumValue::String("external_service".into()),
						ModelEnumValue::String("model".into()),
						ModelEnumValue::String("playbook".into()),
						ModelEnumValue::String("skill".into()),
						ModelEnumValue::String("source".into()),
						ModelEnumValue::String("tool".into()),
					],
				},
			},
		})
}
