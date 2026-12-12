//! Schemas for operations reserved to the built-in Conductor.
use super::Builtin;
use serde_json::json;

fn node_question() -> serde_json::Value {
	json!({"type":"object","properties":{"task":{"type":"string","format":"uuid"},"grant":{"type":"string","format":"uuid"},"request":{"type":"string","format":"uuid"}},"required":["task","grant","request"],"additionalProperties":false})
}

pub(super) fn builtins() -> impl Iterator<Item = Builtin> {
	let operations = aidash_domain::tool::conductor::TOOLS
		.iter()
		.chain(aidash_domain::tool::conductor::TASK_PLAN_TOOLS);
	operations.map(|&name| {
		let (description, properties, required) = match name {
			"goal_propose" => ("Propose the completion conditions for this Root Task. Use null or omit saved_topology unless selecting an exact result from topology_search.",json!({"goal":{"type":"string","minLength":1,"maxLength":4000}, "saved_topology":{"anyOf":[{"type":"object","properties":{"id":{"type":"string","minLength":1,"pattern":"^[A-Za-z0-9][A-Za-z0-9._-]*$"},"version":{"type":"string","minLength":1,"pattern":"^[0-9]+[.][0-9]+[.][0-9]+"}},"required":["id","version"],"additionalProperties":false},{"type":"null"}]}}),"goal"),
			"topology_search" => ("Find approved saved Topologies by the requests their reasons describe.",json!({"query":{"type":"string"}}),"query"),
			"topology_check" => ("Check a Topology against this Node and requester's authority. Set task_plan to validate a proposal containing Tasks and their Topologies.",json!({"document":{"type":"string"},"task_plan":{"type":"boolean","description":"Check a Task plan document instead of a single Topology."}}),"document"),
			"topology_apply" => ("Replace the whole team using the checked document. Supply its current revision on replacement. A replaced Participant's new Task continues in the old Task's Task Layer, so unfinished files carry over; set from to fresh to start the new Tasks from the Space Base instead.",json!({"document":{"type":"string"},"revision":{"type":"integer","minimum":0},"request":{"type":"string","description":"Message id of the Topology Request behind this replacement."},"from":{"type":"string","enum":["previous","fresh"],"description":"previous (default): a Participant replaced under the same id keeps its old Task's files. fresh: replacement Tasks start from the Space Base."}}),"document"),
			"work_handoff" => ("Hand work to the Entry Point with a null or omitted question. To answer an open question from a receiving Node, copy its exact question identifiers and put the answer in instruction.",json!({"instruction":{"type":"string","minLength":1},"question":{"anyOf":[node_question(),{"type":"null"}]}}),"instruction"),
			"task_plan_read" => ("Read the committed Tasks, revision, confirmed results, and external observations.",json!({}),""),
			"task_plan_apply" => ("Commit the next executable group atomically. Send JSON text for {revision,operations}. Operations append or edit a task, stop an id with a reason, or replace a stopped id with a reason and optional successor. For a Task that sets up a new Duty, include duty_observation with two fields: condition (a string) and matches (an object of exact event payload fields, e.g. {\"region\":\"north\",\"state\":\"ready\"}). Put every required payload value into matches. Use an empty object only when any event from the selected trigger satisfies the condition. The host registers the wait when its Duty has an external trigger. Use an empty operations array to wait for existing work or Duty observations.",json!({"document":{"type":"string"},"proposal":{"type":"string","format":"uuid"}}),"document"),
			"task_plan_confirm" => ("Confirm a named result from a producing Task at the exact Message ID you examined.",json!({"task":{"type":"string"},"result":{"type":"string"},"message":{"type":"string","format":"uuid"}}),"task,result,message"),
			"task_plan_reject" => ("Reject the currently reviewed Task Plan proposal and reopen review admission.",json!({"proposal":{"type":"string","format":"uuid"}}),"proposal"),
			"task_plan_observe" => ("Wait on a matching observation from an authorized Duty of the requester. The observation does not book or consume work delivery.",json!({"duty":{"type":"string","format":"uuid"},"trigger":{"type":"string","format":"uuid"},"condition":{"type":"string"},"matches":{"type":"object"},"observation_only":{"type":"boolean","description":"Stop a Duty created by this Task Plan when its last observation ends."}}),"duty,trigger,condition"),
			"team_stop" => ("Stop this Thread's own team: cancel its members' Runs, close its Work Queues and stop its Nodes. Use it before starting Task Plan work while the team still runs. The result lists the Runs that have not ended yet.",json!({"reason":{"type":"string","minLength":1}}),"reason"),
			_ => unreachable!()
		};
		Builtin{name,description,contract:aidash_domain::tool::builtin_contract(name).expect("declared Conductor tool"),schema:json!({"type":"object","properties":properties,"required":required.split(',').filter(|field| !field.is_empty()).collect::<Vec<_>>(),"additionalProperties":false})}
	})
}

pub(super) fn team_tools() -> impl Iterator<Item = Builtin> {
	aidash_domain::topology::team::TOOLS.iter().map(|&name|{
        let text=json!({"type":"string","minLength":1});
        let item_spec = json!({
            "oneOf": [
                {"type": "string", "minLength": 1},
                {
                    "type": "object",
                    "required": ["item_id", "instruction"],
                    "properties": {
                        "item_id": {"type": "string", "minLength": 1, "maxLength": 128},
                        "instruction": {"type": "string", "minLength": 1},
                        "inputs": {"type": "array", "items": {"type": "string"}},
                        "completion_criteria": {"type": "string", "minLength": 1}
                    },
                    "additionalProperties": false
                }
            ]
        });
        let (description,mut properties,required)=match name {
            "ask"=>("Ask a Participant on a declared Thread and wait for the result. An outside Ask into a Work Queue is forbidden; use pass or queue_enqueue instead.",json!({"thread":text,"to":text,"content":text}),vec!["thread","to","content"]),
            "pass"=>("Pass held work along its declared routes. If you close a break/continue loop, set loop to continue to take its Back Passes or break to take its forward passes. Once its rounds are used up, only break is available and loop may be omitted. Omit loop elsewhere.",json!({"content":text,"loop":schemars::schema_for!(aidash_domain::topology::team::LoopChoice)}),vec!["content"]),
            "work_return"=>("Return held work, or answer the named question from a receiving Node. Set request_id when holding multiple open Ask requests.",json!({"content":text,"question":node_question(),"request_id":{"type":"string","minLength":1,"description":"Identifier of the open Ask request to answer when holding multiple open requests, including requests from Work Queue Items."},"result":{"type":"string","description":"A named result this planned Task's Exit Point confirms at this exact returned Message."},"continue_work":{"type":"boolean","description":"Confirm a named result without returning held work."}}),vec!["content"]),
            "write_note"=>("Write in a team Thread. Name the recipients on a named board.",json!({"thread":text,"named":{"type":"array","items":text},"content":text}),vec!["thread","content"]),
            "topology_request"=>("Ask the Conductor to change the Topology. To propose a Task Plan change, include the current revision and operations as JSON in task_plan.",json!({"reason":text,"task_plan":{"type":"object"}}),vec!["reason"]),
            "queue_enqueue"=>("Enqueue a wave of structured Task items into a named Work Queue you feed and wait for its aggregated manifest. Set final to true to hand off held work on admission instead of keeping it for another wave (default false). Not available inside a Work Queue Item.",json!({
                "queue":{"type":"string","pattern":"^[a-z][a-z0-9_-]{0,63}$"},
                "wave":{"type":"string","minLength":1,"maxLength":64},
                "items":{"type":"array","minItems":1,"items":item_spec},
                "source":{
                    "oneOf":[
                        {"type":"object","required":["manifest_path"],"properties":{"manifest_path":text},"additionalProperties":false},
                        {"type":"object","required":["glob"],"properties":{"glob":text},"additionalProperties":false}
                    ]
                },
                "final":{"type":"boolean","default":false,"description":"Default false: keep held work to submit additional waves. Set true to relinquish held work atomically on admission while still receiving its manifest."}
            }),vec!["queue"]),
            _=>unreachable!()
        };
        if matches!(name, "ask" | "pass" | "work_return" | "write_note") {
            properties["files"] = json!({
                "type":"array","minItems":1,"uniqueItems":true,
                "items":text, "description":"Paths in your Task Layer to attach to the local work message. Recipients receive immutable attachment IDs and SHA-256 digests."
            });
        }
        Builtin{name,description,contract:aidash_domain::tool::builtin_contract(name).expect("team operation"),schema:json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})}
    })
}
