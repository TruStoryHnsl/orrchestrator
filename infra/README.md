# infra/

`topology.toml` is orrchestrator's own note of which service it expects on which host. It is read
only by orrchestrator's `infra_placement` MCP tool, which answers a question when a session that
orrchestrator spawned asks it.

It is not an authority. Nothing here is installed on any machine, no hook enforces it, and no other
project or session is expected to consult it. The former placement guard hook and its generator were
removed on 2026-12-11.
