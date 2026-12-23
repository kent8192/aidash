Each entry in `threads` has a unique plan-local `id`. Use that same ID when naming the relationship in work and result calls. Here is a chain with a required review handoff.

```json
{
  "participants": [
    {
      "id": "author",
      "agent": "editor@1.0.0",
      "why": "Owns the first draft."
    },
    {
      "id": "review",
      "agent": "reviewer@1.0.0",
      "why": "Independently checks the result."
    }
  ],
  "shape": {
    "chain": ["author", "review"],
    "why": "The reviewer verifies the completed draft."
  },
  "threads": [
    {
      "id": "draft-review",
      "participants": ["author", "review"],
      "writers": ["author", "review"],
      "ask": [],
      "pass": [["author", "review"]],
      "why": "Review starts after the draft."
    }
  ],
  "entry_points": ["author"],
  "exit_points": ["review"],
  "why_entry_exit": "standard"
}
```
