# Agent instructions

All coding agents, orchestration runtimes, and shell operators must follow
[the multi-agent operating model](docs/MULTI_AGENT_OPERATING_MODEL.md).

Before editing:

1. Inspect the branch, worktree, dirty state, and registered worktrees.
2. Resolve the stable task ID and target `integration/*` branch.
3. Work in one task-owned branch and worktree.
4. Declare expected files and collision-sensitive resources.

Do not edit `main` or the shared integration worktree as a task agent. Commit
coherent checkpoints, attach verification to the exact commit, and leave a
handoff that another runtime can resume without the original chat.

Repository-specific architecture, commands, and product constraints remain in
[CLAUDE.md](CLAUDE.md). Human contribution rules remain in
[CONTRIBUTING.md](CONTRIBUTING.md).

## Model preferences

### Provider affinity

- Honour explicit task and model assignments first. If the user specifies one provider or requests models from only one provider, use that provider for all delegated work unless the user limits the instruction to a specific task.
- Otherwise inherit the primary agent's provider at every delegation level. Mix providers only when the user requests mixed providers or assigns models from multiple providers. Keep any exception within its requested scope.
- Select each worker's model explicitly from the live catalog. Prefer the latest available version of the relevant family and default reasoning effort unless the user specifies otherwise. For unavailable defaults, use a suitable same-provider equivalent and disclose the substitution. If an explicitly requested model or suitable equivalent is unavailable, report the gap. Never silently switch providers or substitute a named model.

### Roles and delegation

- For substantial work, identify independent tasks before broad exploration. Use subagents for bounded discovery and implementation when the benefit justifies coordination. Keep small or tightly coupled tasks local. Run independent tasks concurrently when practical, with distinct write ownership.
- Discovery (Codex Luna or Claude Haiku) handles read-only mapping, thread summaries, requirements inventories, mechanical checks and test evidence. Request concise findings with references and uncertainties. Escalate consequential decisions.
- Planning and orchestration (Codex Astra or Claude Fable) covers architecture, assignments, conflicting findings, integration and final acceptance. Reuse worker findings and verify consequential claims selectively.
- Execution (Codex Sol or Claude Opus) covers implementation, tests, debugging and refactoring. For independent correctness review, give a separate execution worker the changes and acceptance criteria. Route architectural review to the planning model.
- Respect runtime restrictions and project ownership, review and verification rules. For substantial delegated work, briefly report actual models, responsibilities, checks and remaining gaps.
