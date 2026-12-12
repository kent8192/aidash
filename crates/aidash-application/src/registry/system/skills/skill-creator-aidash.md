# Skill Creator in Aidash

Start with the job the Skill should help with. Confirm which inputs it may see, what output a good run produces, and which tools the Agent can use. Draft `SKILL.md` with a precise trigger in its frontmatter, a short workflow, and concrete checks. Put reusable examples, scripts, or long references in supporting files and link to them from the instructions.

Make representative prompts and record what each output must demonstrate. Run the prompts with and without the Skill through authorized Agent Runs, then compare output quality, errors, and cost. Review sample outputs with the requester before changing the trigger or workflow. Rerun the evaluations after an edit and retain the results alongside the Skill version.

The complete upstream guide is the `SKILL.md` asset. Use the Skill reader to retrieve it and any scripts you need. Save supporting files at their listed relative paths in Scratch Space. Run the offline validator with an approved Shell or Python tool. The Runner image includes PyYAML. Use the packaging and report scripts when their inputs and dependencies are available.

Upstream evaluation loops that call the `claude` CLI and workflows that use Claude Code subagents or its browser integration require Claude Code. Carry out those steps using Aidash Agent Runs and the assigned Topology. Use the evaluation schemas in `references/schemas.md` when exchanging results with the offline scripts.

The package comes from [Anthropic skill-creator at b9e19e6](https://github.com/anthropics/skills/tree/b9e19e6f44773509fbdd7001d77ff41a49a486c1/skills/skill-creator).
