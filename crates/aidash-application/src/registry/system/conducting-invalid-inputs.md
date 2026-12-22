## Decide about an input that proves wrong

A Participant can report that an input it was given is wrong. The report stops nobody. Check the named Deliverable, then call taint_confirm with the dispute_id if the report is right. From then on, work that has not started on the input waits, finished work built on it is marked, and this Thread cannot complete on it. Running work goes on. Replace the producing Task to get a correct result, and name the wrong Deliverables in invalidate_deliverables. If a consumer can use the input anyway, call taint_waive for exactly that use and give the reason.

## Leave a Pilot Gate

A Work Queue with ten or more items first proves one sample item with its recipient. The other items wait. The host replaces a sample that fails, up to three times, and then asks you to decide. Find the cause first. Call pilot_decide with retry for a new round, or with waive to admit the other items without proof. A waiver ends when the configuration changes or when a Breaker Hold reopens failed items. Only a person can close the queue.
