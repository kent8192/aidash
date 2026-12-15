// reinhardt-migration-source: 1
// The model no longer accepts cluster references. Retain the historical database domain for retired definitions, as registry/0101 does for kinds.

use reinhardt::db::migrations::prelude::*;
pub(super) fn migration() -> Migration {
	Migration::new("0108_agent_resource_kind_state", "registry")
		.add_operation(Operation::DropConstraintDefinition {
			table: "registry_agent_resource_refs".to_string(),
			constraint: Constraint::EnumDomain {
				name: "registry_agent_resource_refs_required_kind_model_enum_check".to_string(),
				column: "required_kind".to_string(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("cluster".to_string()),
						ModelEnumValue::String("skill".to_string()),
						ModelEnumValue::String("tool".to_string()),
					],
				},
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "registry_agent_resource_refs".to_string(),
			constraint: Constraint::EnumDomain {
				name: "registry_agent_resource_refs_required_kind_model_enum_check".to_string(),
				column: "required_kind".to_string(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("skill".to_string()),
						ModelEnumValue::String("tool".to_string()),
					],
				},
			},
		})
		.add_dependency("registry", "0107_saved_topology_state")
		.add_dependency("registry", "0107_reply_room_state")
		.atomic(true)
		.with_initial(None)
		.state_only(true)
		.database_only(false)
}
