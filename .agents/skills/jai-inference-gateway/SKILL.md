---
name: jai-inference-gateway
description: "jai-inference, monorepo routing, inference gateway, skill routing, skill maintenance, registry refresh. Lightweight gateway and maintenance contract for the jai-inference monorepo: route component work to its master skill and keep skills in sync with code."
license: Apache-2.0
metadata:
  author: gentleman-programming
  version: "1.0"
---

## Activation Contract

Invoke at the start of any work unit that touches this monorepo, before choosing a component skill. Also invoke when creating, moving or renaming a skill here.

**Do NOT activate for:**
- smart-retrieval (sibling repo `jai_org_tools/smart-retrieval`) or `local_llm` skills — out of scope.

## Routing table

| Component | Skill to load |
| --- | --- |
| `rate-limiter-adapter/` (core) | `.agents/skills/rate-limiter-master/SKILL.md` |
| `providers/nan/` (Go relay) | `.agents/skills/nan-master/SKILL.md` |
| `providers/omlx/` (omlx-client) | `.agents/skills/omlx-provider-master/SKILL.md` |

Read the routed skill's `SKILL.md` before working on that component.

## Hard Rules

- Maintenance contract: when jai-inference code changes in a work unit, update the matching skill in the SAME work unit. Behavior change → update Hard Rules / Execution Steps; path move → re-point citations.
- Keep skills LLM-first per the gentle-pi skill style guide: imperative runtime instructions, 180–450 tokens, no tutorials, long rationale in `references/`.
- After any skill create/move/rename, refresh `.atl/skill-registry.md`.
- Never restate component internals here — route instead.

## Decision Gates

| Situation | Action |
| --- | --- |
| Work targets a known component | Load the routed skill and follow it |
| New component without a skill | Create one per the style guide, then refresh the registry |
| Skill cites a moved path | Re-point the citation in the same work unit |
| Change outside the three components | Do not force a route; report the gap |

## Execution Steps

1. Identify the target component from the paths the work unit touches.
2. Load the routed `SKILL.md`; if none matches, report the gap instead of improvising.
3. Do the work under the routed skill's rules.
4. If code changed, update the matching skill; if a skill changed, refresh `.atl/skill-registry.md`.

## Output Contract

- Report which skill was routed to and loaded.
- Report skill/registry updates made in the same work unit, with paths.
- Flag any code change left without a matching skill update.

## References

- `.atl/skill-registry.md` — disk index of this repo's skills
- ai_suite ODD feature doc `/Users/javitxy/workspaces/ai_suite/odd/tasks/monorepo-jai-inference.md` — layout history
