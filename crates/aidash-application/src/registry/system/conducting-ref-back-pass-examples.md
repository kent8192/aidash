# Back Pass and Work Queue Topology examples

Replace each `approved-model@1.0.0` placeholder with an approved model ID and version from this Node before calling `topology_check`.

## Bounded fixed Back Pass

Declare the closing pair in `back` and in `pass` (each pair at most once across the Topology). With `rounds` and omitted `control` (or `"fixed"`), a pass takes all enabled edges including the Back Pass until its rounds are exhausted per work piece. Select rounds within the Tenant's limit.

```json
{
  "participants": [
    {
      "id": "draft",
      "agent": "aidash.researcher@1.0.0",
      "model": "approved-model@1.0.0",
      "why": "Draft owns this stage."
    },
    {
      "id": "review",
      "agent": "aidash.researcher@1.0.0",
      "model": "approved-model@1.0.0",
      "why": "Review owns this stage."
    },
    {
      "id": "finish",
      "agent": "aidash.researcher@1.0.0",
      "model": "approved-model@1.0.0",
      "why": "Finish owns this stage."
    }
  ],
  "threads": [
    {
      "id": "draft-review",
      "participants": ["draft", "review"],
      "writers": ["draft", "review"],
      "ask": [],
      "pass": [
        ["draft", "review"],
        ["review", "draft"]
      ],
      "why": "Hand off the current result.",
      "back": [{ "pair": ["review", "draft"], "rounds": 2 }]
    },
    {
      "id": "review-finish",
      "participants": ["review", "finish"],
      "writers": ["review", "finish"],
      "ask": [],
      "pass": [["review", "finish"]],
      "why": "Hand off the current result."
    }
  ],
  "entry_points": ["draft"],
  "exit_points": ["finish"],
  "why_entry_exit": "Start with the inputs and return the checked result."
}
```

## Bounded break/continue

On `"break_continue"`, the holder calls `pass` with `loop: "continue"` to take enabled Back Passes or `loop: "break"` to take non-Back pass pairs (omitting `loop` breaks when exhausted).

```json
{
  "participants": [
    {
      "id": "draft",
      "agent": "aidash.researcher@1.0.0",
      "model": "approved-model@1.0.0",
      "why": "Draft owns this stage."
    },
    {
      "id": "review",
      "agent": "aidash.researcher@1.0.0",
      "model": "approved-model@1.0.0",
      "why": "Review owns this stage."
    },
    {
      "id": "finish",
      "agent": "aidash.researcher@1.0.0",
      "model": "approved-model@1.0.0",
      "why": "Finish owns this stage."
    }
  ],
  "threads": [
    {
      "id": "draft-review",
      "participants": ["draft", "review"],
      "writers": ["draft", "review"],
      "ask": [],
      "pass": [
        ["draft", "review"],
        ["review", "draft"]
      ],
      "why": "Hand off the current result.",
      "back": [
        {
          "pair": ["review", "draft"],
          "rounds": 3,
          "control": "break_continue"
        }
      ]
    },
    {
      "id": "review-finish",
      "participants": ["review", "finish"],
      "writers": ["review", "finish"],
      "ask": [],
      "pass": [["review", "finish"]],
      "why": "Hand off the current result."
    }
  ],
  "entry_points": ["draft"],
  "exit_points": ["finish"],
  "why_entry_exit": "Start with the inputs and return the checked result."
}
```

## While true with break, followed by a Work Queue

Omit `rounds` to run while true up to the Tenant emergency limit.

```json
{
  "participants": [
    {
      "id": "draft",
      "agent": "aidash.researcher@1.0.0",
      "model": "approved-model@1.0.0",
      "why": "Draft owns this stage."
    },
    {
      "id": "review",
      "agent": "aidash.researcher@1.0.0",
      "model": "approved-model@1.0.0",
      "why": "Review owns this stage."
    },
    {
      "id": "finish",
      "agent": "aidash.researcher@1.0.0",
      "model": "approved-model@1.0.0",
      "why": "Finish owns this stage."
    },
    {
      "id": "collect",
      "agent": "aidash.researcher@1.0.0",
      "model": "approved-model@1.0.0",
      "why": "Collect owns this stage."
    }
  ],
  "threads": [
    {
      "id": "draft-review",
      "participants": ["draft", "review"],
      "writers": ["draft", "review"],
      "ask": [],
      "pass": [
        ["draft", "review"],
        ["review", "draft"]
      ],
      "why": "Hand off the current result.",
      "back": [{ "pair": ["review", "draft"] }]
    },
    {
      "id": "review-finish",
      "participants": ["review", "finish"],
      "writers": ["review", "finish"],
      "ask": [],
      "pass": [["review", "finish"]],
      "why": "Hand off the current result."
    },
    {
      "id": "finish-collect",
      "participants": ["finish", "collect"],
      "writers": ["finish", "collect"],
      "ask": [],
      "pass": [["finish", "collect"]],
      "why": "Hand off the current result."
    }
  ],
  "entry_points": ["draft"],
  "exit_points": ["collect"],
  "why_entry_exit": "Start with the inputs and return the checked result.",
  "load_balancing": [
    {
      "queue": "checks",
      "members": ["finish"],
      "completion_criteria": "Check the draft against the requested criteria.",
      "why": "Run independent checks through the finish seat."
    }
  ]
}
```

## Work Queue with an internal Ask

```json
{
  "participants": [
    {
      "id": "feeder",
      "agent": "aidash.researcher@1.0.0",
      "model": "approved-model@1.0.0",
      "why": "Splits pages into Work Queue waves and hands off on the final wave."
    },
    {
      "id": "reader",
      "agent": "aidash.researcher@1.0.0",
      "model": "approved-model@1.0.0",
      "why": "Reads one assigned page item and checks findings with its reviewer."
    },
    {
      "id": "reviewer",
      "agent": "aidash.researcher@1.0.0",
      "model": "approved-model@1.0.0",
      "why": "Reviews one item's reading in isolation when asked by its reader."
    },
    {
      "id": "collector",
      "agent": "aidash.researcher@1.0.0",
      "model": "approved-model@1.0.0",
      "why": "Combines reviewed page items after each item completes."
    }
  ],
  "threads": [
    {
      "id": "feeder-reader",
      "participants": ["feeder", "reader"],
      "writers": ["feeder", "reader"],
      "ask": [],
      "pass": [["feeder", "reader"]],
      "why": "Feed independent page items into the queue."
    },
    {
      "id": "reader-reviewer",
      "participants": ["reader", "reviewer"],
      "writers": ["reader", "reviewer"],
      "ask": [["reader", "reviewer"]],
      "pass": [],
      "why": "Check each item's extraction independently before passing onward."
    },
    {
      "id": "reader-collector",
      "participants": ["reader", "collector"],
      "writers": ["reader", "collector"],
      "ask": [],
      "pass": [["reader", "collector"]],
      "why": "Deliver each settled item to the collector."
    }
  ],
  "entry_points": ["feeder"],
  "exit_points": ["collector"],
  "why_entry_exit": "Feeder dispatches waves into pages and Collector returns the combined deliverable.",
  "load_balancing": [
    {
      "queue": "pages",
      "members": ["reader", "reviewer"],
      "completion_criteria": "Extract and verify the assigned page against the item brief.",
      "why": "Isolate each page item's reading and review while scaling item concurrency."
    }
  ]
}
```
