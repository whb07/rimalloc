# AGENTS.md

Non-enforceable judgment calls for audit, hardening, and refactoring work in this repo:

- **Prefer fewer unsafe sites over more evidence rows.** Adding allowlist entries, ledgers, or test files is not progress if the production trust surface is flat.
- **Do not manufacture safety churn.** Splitting `unsafe` blocks, expanding `SAFETY` comments, or making micro-churn commits is not hardening unless it fixes behavior, removes a compiler-visible caller obligation, or adds regression coverage for a real defect.
- **Caps and limits are guardrails, not goals.** Only split a module if the split isolates an invariant or removes a hotspot, not to stay under an arbitrary line limit.
- **Keep the working tree honest.** Do not leave stale backlog or metadata edits behind.
