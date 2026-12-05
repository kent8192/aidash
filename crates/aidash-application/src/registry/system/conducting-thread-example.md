Each entry in `threads` has a unique plan-local `id`. Use that same ID when naming the relationship in work and result calls. Here is a chain with a required review handoff.

```json
{
  "participants": [
    {
      "id": "draft",
      "agent": "editor@1.0.0",
      "role": "Draft the guide and pass the result.",
      "tools": [],
      "secrets": [],
      "why": "Owns the first draft."
    },
    {
      "id": "review",
      "agent": "reviewer@1.0.0",
      "role": "Verify the draft against the requirements and return the result.",
      "tools": [],
      "secrets": [],
      "why": "Independently checks the result."
    }
  ],
  "shape": {
    "chain": ["draft", "review"],
    "why": "The reviewer needs the draft."
  },
  "threads": [
    {
      "id": "draft-review",
      "participants": ["draft", "review"],
      "writers": ["draft", "review"],
      "ask": [],
      "pass": [["draft", "review"]],
      "why": "Review starts after the draft."
    }
  ],
  "entry_points": ["draft"],
  "exit_points": ["review"],
  "why_entry_exit": "standard"
}
```
