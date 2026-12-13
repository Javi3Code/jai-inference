# trusted-workspace boundary

This workspace operates under a specific trusted boundary between the repository root and the project subtree.

## Boundaries
- **Git Root:** the `jai-inference` monorepo repository root (`jai_org_tools/jai-inference`)
- **Project Subtree:** `providers/omlx/`
- **Discovery:** Pi discovers skills from `.agents/skills/` by walking up to the Git root (`docs/skills.md:61`).

## Noisy Output
- `target/` and `.gitignore` are treated as build/source-control artifacts and should not be edited.

## Secret Hygiene
- **Prohibited:** Never read, print, copy, or commit `.env`, `*.pem`, `*.key`, `auth.json`, or `secrets/` (`docs/security.md#understand-project-trust`).
- **Allowed:** Running project commands (like `omlx-client doctor`) that load these files is permitted, but the files themselves must not be opened or manipulated directly by the agent.

## Lifecycle
- **Build/Install:** Creation of build artifacts or installation into local paths is a separate human decision. Commits should only occur when explicitly requested.
- **Pi Project Trust:** `.pi/*` project configurations define Pi's trust gates but do not prevent `.agents/skills/` discovery from the root.

## References
