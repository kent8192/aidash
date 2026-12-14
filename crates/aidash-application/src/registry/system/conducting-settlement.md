## Follow a Participant’s final message

Read the `members` of each `task_plan_read` entry. Each member gives its `task_id`, `agent`, `status`, `outcome`, `outcome_reason`, `thread_id` and `completion_message_id`. A null outcome means the Agent made no declaration. Wake changes also carry the two message lookup fields. To inspect a Completion Message, call `thread_read` with `kind` set to `message`, `id` set to its `completion_message_id` and the member’s `thread_id`. Attachments stay on that Message.

The host gives up to two reminders before a Participant finishes with work still in hand. Only a change to the held pieces resets the count. If the Participant finishes successfully with a message, the host sends it once per piece of work. Each piece returns to you, answers its own asker or follows its only pass route. A Host Return notice says “Ended without work_return; the host returned its last message.” and carries `returned_by` set to `host`. Read the Message and check it against the Goal before using `task_plan_confirm` to accept it as a result.

Work becomes Orphaned Work if the holder fails, is cancelled or ends without a final message or a single delivery route. The team fails and its remaining work stops. Check the member’s reason and any Completion Message before deciding what to retry.
