# Verify Worker activation from zero

Use a disposable cluster. Record the Git revision, image digests, rendered
chart, test inputs, and timestamps. Capture the [demand fields](worker-activation.md),
replica counts, Run IDs, execution generations, Artifact versions, and
settlement receipts. Exclude secret values.

1. Start the server and KEDA. Wait for zero Worker replicas. Confirm the
   demand endpoint responds while no Worker can publish metrics.
2. Introduce one condition from the table. Keep the other sources idle.
   Observe positive demand, Worker startup, and the indicated result.
3. Let Workers reach zero again. Repeat for each remaining condition.

| Condition                                  | Required result                                                      |
| ------------------------------------------ | -------------------------------------------------------------------- |
| Submit a Task                              | Its first eligible Run starts.                                       |
| A Duty becomes due without another event   | The poll or delivery runs once.                                      |
| Answer a pending question                  | The waiting Run resumes.                                             |
| Lose a Pod after acknowledgement           | The server reports demand at lease expiry and the same Run recovers. |
| Leave only an undelivered terminal outcome | A Worker delivers the outcome once.                                  |

Increase load while a Task is active. Observe scale-out, drain, and
scale-in. Verify that published results, charges, and completed operations
survive. Check that the previous generation cannot write or send after
takeover. Leave only a human wait and verify scale-to-zero and resumption.

The [historical register](../history/worker-activation-verification.md)
and [recorded results](../history/worker-activation-results.json) cover
earlier images. Record results for the current release separately.
