//! Pins chosen by a person. Connection credentials and provider endpoints
//! never come from a client-supplied model configuration.
use super::*;
use crate::{
	models::{Plugins, WorkspaceAgents},
	store,
};
use aidash_application::{
	coordination::WorkspaceState,
	definitions::{SavedAgent, WorkspaceModel, WorkspaceSkill},
};
use aidash_domain::{
	ids::ConnectionId,
	task::{AgentRef, specialist::NewSpecialist},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

fn model(m: &WorkspaceModel) -> Value {
	let source = match m.connection_id {
		Some(id) => json!({"kind":"connection","connection_id":id}),
		None => json!({"kind":"chatgpt_plan"}),
	};
	json!({"id":m.id,"version":"1","slug":m.definition.model_id,"label":m.name,"provider":m.definition.provider,"source":source})
}
fn skill(s: &WorkspaceSkill) -> Value {
	json!({"id":s.id,"version":s.definition.version,"name":s.definition.name.values().next(),
        "description":s.definition.description.values().next(),"created_at":s.created_at})
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Agent {
	name: String,
	#[serde(default)]
	description: String,
	instructions: String,
	model_id: Uuid,
	#[serde(default)]
	skill_ids: Vec<Uuid>,
	#[serde(default)]
	plugin_ids: Vec<Uuid>,
	#[serde(default)]
	removed_default_tools: Vec<String>,
}
fn agent(state: &WorkspaceState, a: &SavedAgent, meta: Option<&Value>) -> Value {
	let d = &a.definition;
	let model = d
		.uses
		.models
		.iter()
		.next()
		.and_then(|k| state.models.get(k));
	let skills = d
		.uses
		.skills
		.iter()
		.filter_map(|k| state.skills.get(k).map(|s| s.id))
		.collect::<Vec<_>>();
	let mut data = json!({"id":d.agent.agent_id,"version":d.agent.agent_version,"name":d.name,
        "description":"","instructions":d.instructions,"model_id":model.map(|m|m.id),"skill_ids":skills,
        "plugin_ids":d.uses.plugins,"removed_default_tools":[],"created_at":a.created_at});
	if let Some(extra) = meta {
		for key in ["description", "removed_default_tools"] {
			if let Some(value) = extra.get(key) {
				data[key] = value.clone()
			}
		}
	}
	data
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Source {
	Connection { connection_id: ConnectionId },
	ChatgptPlan,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewModel {
	slug: String,
	label: String,
	source: Source,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewSkill {
	name: String,
	description: String,
	instructions: String,
}

pub(super) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	by: &Actor,
	ws: WorkspaceId,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	let body = req.json()?;
	let person = by.person;
	store.pool.atomic_with(outside,&database::scope::DatabaseScope::of(ws),async move |tx|{
        let now=crate::lock_workspace(tx,ws).await?;
        let (mut state,mut meta)=Box::pin(store::load(tx,ws)).await?;
        state.access(person)?;
        if let Some(auth)=by.run{state.participant(auth,now)?;}
        let before=state.clone();

        let value=match (req.method.as_str(),path){
            ("GET",["models"])=>json!({"models":state.models.values().map(model).collect::<Vec<_>>()}),
            ("GET",["skills"])=>json!(state.skills.values().map(skill).collect::<Vec<_>>()),
            ("GET",["agents"])=>{
                let rows=WorkspaceAgents::rows(tx,ws.get()).await?;
                json!(state.agents.values().map(|a|agent(&state,a,rows.iter().find(|r|r.id==a.id).map(|r|&r.definition))).collect::<Vec<_>>())
            }
            ("POST",["models"])=>{
                let input:NewModel=serde_json::from_value(body)?;
                let mut config=json!({"model_id":input.slug,"modalities":["text"],"context_window":128000,"provider_max_output_tokens":16384,"cost":{}});
                let id=match input.source {
                    Source::ChatgptPlan=>{
                        config["provider"]=json!("chatgpt");
                        config["plan_connection"]=json!("chatgpt");
                        config["endpoint"]=json!(aidash_domain::provider_credentials::Provider::Chatgpt.base_url());
                        None
                    }
                    Source::Connection{connection_id}=>{
                        let c=state.connections.iter().find(|c|c.connection_id==connection_id&&c.revoked_at.is_none()).ok_or_else(|| Error::Unprocessable("invalid reference".into()))?;
                        if !c.destinations.contains("openrouter.ai"){return Err(denied())}
                        config["provider"]=json!("openrouter");
                        config["provider_credential"]=json!("openrouter");
                        config["endpoint"]=json!("https://openrouter.ai/api/v1");
                        Some(connection_id)
                    }
                };
                model(&state.register_model(person,input.label,serde_json::from_value(config)?,id,now)?)
            }
            ("POST",["skills"])=>{
                let s:NewSkill=serde_json::from_value(body)?;
                let d=serde_json::from_value(json!({"id":Uuid::new_v4(),"version":"1.0.0","kind":"skill","name":{"en":s.name},
                    "description":{"en":s.description},"config":{"instructions":s.instructions}}))?;
                skill(&state.save_skill(person,d,now)?)
            }
            ("POST",["agents"])=>{
                let a:Agent=serde_json::from_value(body)?;
                let selected=state.models.values().find(|m|m.id==a.model_id && m.enabled).ok_or_else(|| Error::Unprocessable("invalid reference".into()))?;
                let mut uses=aidash_domain::task::specialist::WorkingSet::default();
                uses.models.insert(selected.name.clone());
                uses.connections.extend(selected.connection_id);
                for id in a.skill_ids{
                    let (key,_)=state.skills.iter().find(|(_,s)|s.id==id && s.enabled).ok_or_else(|| Error::Unprocessable("invalid reference".into()))?;
                    uses.skills.insert(key.clone());
                }
                let plugins=Plugins::rows(tx,ws.get()).await?;
                for id in a.plugin_ids{
                    if !plugins.iter().any(|p|p.id==id&&p.enabled){return Err(Error::Unprocessable("Plugin is missing or disabled".into()))}
                    uses.plugins.insert(id.to_string());
                }
                let agent_id=Uuid::new_v4().to_string();
                let pin=state.register_agent(person,NewSpecialist{agent:AgentRef{agent_id,agent_version:"1".into()},name:a.name,instructions:a.instructions,uses},now)?;
                let extra=json!({"description":a.description,"removed_default_tools":a.removed_default_tools});
                let row=&state.agents[&pin];
                let data=agent(&state,row,Some(&extra));
                meta.agent=Some((row.id,extra));
                data
            }
            _=>return Err(absent()),
        };
        if req.method=="POST" {
            Box::pin(store::save(tx,&before,&state,meta,now)).await?;
        }
        Reply::json(value)
    }).await
}
