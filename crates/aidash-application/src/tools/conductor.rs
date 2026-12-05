//! Schemas for operations reserved to the built-in Conductor.
use super::Builtin;
use serde_json::json;

fn node_question() -> serde_json::Value {
	json!({"type":"object","properties":{"task":{"type":"string","format":"uuid"},"grant":{"type":"string","format":"uuid"},"request":{"type":"string","format":"uuid"}},"required":["task","grant","request"],"additionalProperties":false})
}

pub(super) fn builtins() -> impl Iterator<Item = Builtin> {
	aidash_domain::tool::conductor::TOOLS.iter().map(|&name| {
		let (description, properties, required) = match name {
			"goal_propose" => ("Propose the completion conditions for this Root Task. Use null or omit saved_topology unless selecting an exact result from topology_search.",json!({"goal":{"type":"string","minLength":1,"maxLength":4000}, "saved_topology":{"anyOf":[{"type":"object","properties":{"id":{"type":"string","minLength":1,"pattern":"^[A-Za-z0-9][A-Za-z0-9._-]*$"},"version":{"type":"string","minLength":1,"pattern":"^[0-9]+[.][0-9]+[.][0-9]+"}},"required":["id","version"],"additionalProperties":false},{"type":"null"}]}}),"goal"),
			"topology_search" => ("Find approved saved Topologies by the requests their reasons describe.",json!({"query":{"type":"string"}}),"query"),
			"topology_check" => ("Check a Topology against this Node and requester's authority. Set task_plan to validate a proposal containing Tasks and their Topologies.",json!({"document":{"type":"string"},"task_plan":{"type":"boolean","description":"Check a Task plan document instead of a single Topology."}}),"document"),
			"topology_apply" => ("Replace the whole team using the checked document. Supply its current revision on replacement.",json!({"document":{"type":"string"},"revision":{"type":"integer","minimum":0},"request":{"type":"string","description":"Message id of the Topology Request behind this replacement."}}),"document"),
			"work_handoff" => ("Hand work to the Entry Point with a null or omitted question. To answer an open question from a receiving Node, copy its exact question identifiers and put the answer in instruction.",json!({"instruction":{"type":"string","minLength":1},"question":{"anyOf":[node_question(),{"type":"null"}]}}),"instruction"),
			_ => unreachable!()
		};
		Builtin{name,description,contract:aidash_domain::tool::builtin_contract(name).expect("declared Conductor tool"),schema:json!({"type":"object","properties":properties,"required":[required],"additionalProperties":false})}
	})
}

pub(super) fn team_tools() -> impl Iterator<Item = Builtin> {
	aidash_domain::topology::team::TOOLS.iter().map(|&name|{
        let text=json!({"type":"string","minLength":1});
        let (description,properties,required)=match name {
            "ask"=>("Ask a Participant on a declared Thread and wait for the result.",json!({"thread":text,"to":text,"content":text}),vec!["thread","to","content"]),
            "pass"=>("Pass every piece held to all available pass targets.",json!({"content":text}),vec!["content"]),
            "work_return"=>("Return held work, or answer the named question from a receiving Node.",json!({"content":text,"question":node_question()}),vec!["content"]),
            "write_note"=>("Write in a team Thread. Name the recipients on a named board.",json!({"thread":text,"named":{"type":"array","items":text},"content":text}),vec!["thread","content"]),
            "topology_request"=>("Ask the Conductor to change the Topology and give the reason.",json!({"reason":text}),vec!["reason"]),
            _=>unreachable!()
        };
        Builtin{name,description,contract:aidash_domain::tool::builtin_contract(name).expect("team operation"),schema:json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})}
    })
}
