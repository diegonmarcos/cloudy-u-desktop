# c3-store

The VM and desktop counterpart of Cloud Store (ticket #2150): the "Fetch" stage of the fleet factory
(Build, Registry, Fetch, Download, Install, Verify) made real on hosts.

- `src/crates/core`: fetch/compare/report logic (image refs, registry digests with ETag cache, GitHub Releases, docker socket client, gates, state model).
- `src/crates/daemon`: `c3-stored`, the headless per-host agent deployed by home-manager (cloudy-t-infra `modules/agents/c3-store.nix`).
- `design/c3-store-mockup.html`: the owner's NixForge UI mockup (design reference only, not deployed).

The daemon never installs. INSTALL stays on the CI-gated deploy path (disk headroom, consent, provenance, newest-wins lanes).
CI: `.github/workflows/c3-store.yml` (tests, cargo-mutants, static musl binaries, release asset).
