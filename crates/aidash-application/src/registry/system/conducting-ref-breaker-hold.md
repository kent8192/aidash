# Breaker Hold and trial scale-out

## Try one item before you scale out

Before launching a large Work Queue, run a small trial with the same roles, tools, and destinations. Check that the declared recipient—or you when none is declared—reads one item's result by digest or accepts it with a Recipient Decision. Scale out only after that delivery works.

## Resume a Breaker Hold

When the first items of a Work Queue fail one after another, the host holds the queue instead of cancelling it. Pending items wait, and failed items keep their work. The wake notice lists each failed item with its error and the resumes you have left.

1. Find the cause first. If the plan causes it, revise the plan with `task_plan_apply`.
2. Load `queue_resume` via `capability_load` if not already loaded, then call `queue_resume` with the queue name.
3. Held items run first and continue from their failed work. You can resume a queue twice; after that, the next hold waits for a person, who can resume or close it.

A success during a hold resumes the queue without using one of your resumes. Until a Work Queue's first success, a failed item may still be retried, so its recipients hear of the failure only once it is final (after a success, when the queue runs dry, or when it is closed).
