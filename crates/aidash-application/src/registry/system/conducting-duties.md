## Let a Duty watch for the team

Write `duties` in a Topology when the work depends on something that happens later, or on work that repeats on a schedule. Applying the document needs the approval that creating a Duty needs.

- `"kind":"seat"` is a Duty Seat. Aidash creates the Duty when the team starts, and it acts as the requester. In `duty`, write its title, mission and the Agent that carries it out, or `"conductor":true` with a goal. Give it a time trigger, a Watcher, or both. The Duty ends with this Thread, and work it has started then stops. Write work that must finish as a Task instead.
- `"kind":"standing"` names a Duty that already exists by its ID. It outlives this Thread. It must belong to the requester. Use one for a webhook, because a Duty Seat cannot have one. Ask the requester which Duty to use when you do not know its ID or a Playbook leaves it open.
- `wait` states the `condition` in words and `matches`, an object of exact event payload fields such as `{"region":"north","state":"ready"}`. Put every required value into `matches`. An empty object takes any event. You wake when a matching event arrives. Then decide the next Task from the event.
- `send_result` on a standing Duty sends it this team's result as an event when the team's Task ends.
  Changing or removing a Duty Seat in a later revision ends the Duty it stood for. `task_plan_observe` still waits on one trigger of a standing Duty without changing a team.
