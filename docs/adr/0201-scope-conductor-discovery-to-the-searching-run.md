---
status: deprecated
---

# Scope Conductor discovery to the searching Run

The Conductor searches its own Node and every routed Node by default. An explicit Node limits the search. The Tenant's Registry and Catalog Approvals answer for Nodes in that Tenant, subject to both Nodes' policy checks. Other Tenants answer live.

Record the cards the Conductor read for the searching Run's Read Recheck. Readers of its outputs inherit the existing Message, document, and other read provenance. Discovery alone does not add a dependency to those readers. If the Run also read the same Registry definition separately, that read still contributes provenance.

A recipient may therefore learn an Agent's name or description from the Conductor's text without permission to find that Agent by searching. Text grants no authority to use the Agent. Topology admission and sending recheck the addressed Node, the receiving Node's visibility for a named Agent, and the Remote Grant and Journal admission.

Decisions 12 and 13 in [#1468](https://github.com/kent8192/aidash/issues/1468) and the owner's answer to Q87.

🤖 Generated with [Codex](https://openai.com/codex/)
