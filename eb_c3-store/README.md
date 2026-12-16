# c3-store

The VM and desktop counterpart of Cloud Store (ticket #2150): the "Fetch" stage of the fleet factory
(Build, Registry, Fetch, Download, Install, Verify) made real on hosts.

| Path | What |
|---|---|
| `src/crates/core` | fetch/compare/report logic: image refs, registry digests with ETag cache, GitHub Releases, docker socket client, download gates, state model, tray mapping, notification policy |
| `src/crates/daemon` | `c3-stored`: the headless per-host agent deployed by home-manager (cloudy-t-infra `b_infra/_shared/vm-pilot/src/modules/agents/c3-store.nix`) |
| `app/` | the Tauri 2 desktop app (window following the NixForge mockup, system tray, native notifications); detached Cargo workspace |
| `design/c3-store-mockup.html` | the owner's NixForge mockup, kept as the design reference only (not deployed) |

## Rules the code enforces
- The daemon never installs. INSTALL stays on the CI-gated deploy path (disk headroom, consent, provenance, newest-wins lanes); `store.install.request` only dispatches the existing workflows.
- Pre-download pulls by digest (the `:latest` tag is not moved, nothing is recreated) and is gated by a per-item size cap and the disk headroom, even when forced.
- Registry and GitHub reads are anonymous or use the declared token path (`~/.docker/config.json` for GHCR, `github_token_file` for GitHub); conditional requests (ETag) and an on-disk cache keep polls cheap; the GitHub anonymous budget is respected.
- Requests go through curl with the config on stdin: no URL, token or body ever appears in a process list.
- Budget: the user unit carries `MemoryMax=24M`, `CPUQuota=10%`, `Nice=15`, `OOMScoreAdjust=900`; poll interval is declared (default 600 s).

## MCP tools (agents reach them through the router `cloudy-all-mcp`: `search_tools {query:"store host status"}`)
Served by the c3 API at `/mcp/stores` (mesh `http://cloudy-c3-api.mesh.diegonmarcos.com:8081`, public with the fleet bearer). Every write takes `dry_run` and, unless dry, an `idempotency_key`; writes are rate limited (10 per minute per caller), audited (`GET /stores/audit`) and mesh-trusted or bearer only.

| Tool | Access | Purpose |
|---|---|---|
| `store.hosts.list` | read | every declared host, reporting or not, counts per state |
| `store.host.status` | read | catalog vs installed vs latest per item with the six factory stages and timestamps |
| `store.item.get` | read | one item: digests, stages, history of running digests, events |
| `store.fetch.now` | write | force a registry check (queued for the daemon, ~15 s) |
| `store.download.prefetch` | write | pre-pull newest builds by digest (size cap and disk gate apply) |
| `store.install.request` | write | dispatch ship.yml / ship-home-manager.yml for a behind or ready item (home-manager needs `consent: true`) |
| `store.rollback.request` | write | returns the previous digest and the declared path; the Ship workflows cannot pin an earlier digest |
| `store.generations.list` / `store.generation.diff` | read | home-manager generations (closure diff needs nix, never run on VMs) |
| `store.logs.tail` | read | bounded daemon log |
| `store.events.since` | read | cursor change feed for cheap polling |
| `store.config.get` | read | effective and declared settings |
| `store.config.set_declared` | write | commit `c3_store_*` keys to the VM's build.json protection block on main (source path only, never live) |
| `store.health` | read | daemon self-health per host (rss, uptime, cycle time, staleness) |

Example for an agent:
1. `search_tools {query:"store host status"}` then `call_tool {name:"store.hosts.list", args:{}}`
2. `call_tool {name:"store.host.status", args:{host:"oci-apps", state:"behind"}}`
3. `call_tool {name:"store.fetch.now", args:{host:"oci-apps", items:["cloudy-c3-api"], idempotency_key:"agent-20261216-1"}}`
4. `call_tool {name:"store.install.request", args:{host:"oci-apps", item:"cloudy-c3-api", dry_run:true}}` shows the plan and gates; repeat without `dry_run` and with an `idempotency_key` to dispatch.

## Tests
`cargo test --workspace` and `cargo mutants` (CI job `mutants`) for the core; the API side is `infra-api_cloudy-c3-api/src/test-stores.ts` with 15 mutations proving a write cannot skip auth, idempotency, rate limit, consent or the state check.
CI: `.github/workflows/c3-store.yml`.
