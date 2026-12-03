# Agent workflow profile: Genshin-Helper

Shared framework: `Docs/review-workflow.md` in the crew repo (commit `20eb3a9`). This file only records what is specific to
Genshin-Helper. **Only the user may edit** the "Trust level" and "One-way doors" sections.

## Goal

The user's original request (2026-11-26):

> The project has grown large and complicated, and I can no longer sit and really test every new feature myself. Luckily our main engine can run even without the game open, using video. I think it is time to build a huge test suite or simulator so agents can do the real testing for me and make sure the output is as accurate as, or close to, real play. I need you to reason and analyze deeply to propose an architecture/solution for this.

Restated as something measurable: agents stand in for the user's real testing by replaying recordings through the exact
production code (`run_tick_worker`) with `gh-sim`. "Correct" means the replay result matches a baseline the user has
approved. Any feature area without a covering recorded session does not count as "tested" (see "Out of gate scope").
End goal: the gate covers enough features that an agent can commit or merge by itself the changes that fall under two-way doors (framework §2).

## Current trust level

`1` (work in a worktree, the user reviews and then commits). Set on 2026-11-27. Reason: there are no numbers yet in
`crew_scorecard`, because work so far ran in the IDE, not through the crew.

## Gate

The single, tool-neutral check command for every agent or user: `pwsh -NoProfile -File scripts/check.ps1`. By default (`-Tier auto`) it picks checks from the files changed against `main`, runs them from cheap to expensive in a fixed order and stops at the first failure. Use `-Tier full` before merging a branch, `-Checks <list>` / `-QaOnly <session>` for fast iteration, `-DryRun` to see the plan, `-SelfTest` to self-check the script, and add `-WebBench` / `-ProviderLive` when you need the network/live-gate tests.

| Name | Command | Scope | In `check.ps1` |
|---|---|---|---|
| guards | blocks `rust/target`, a growing `#[ignore]` count, edits to `qa_baseline.json`/`verified_gt.json` (unless `-AllowBaselineChange`) | whole repo | always runs |
| audit | `.\.venv\Scripts\python.exe scripts/audit_release.py --strict-ip` | whole repo | always runs |
| ext-i18n | `.\.venv\Scripts\python.exe tests/verify_i18n_and_ext_v5.py` | `extension/**` | auto by path |
| multimap-unit | `node tests/multimap_unit.mjs` (checks the 44 vectors in `tests/fixtures/multimap/transform_vectors.json` from Rust, `node:vm` sandbox on `coord_transform.js` + `providers_registry.js`; only `fail` blocks, `known-fail` only reports) | `extension/**`, `tests/multimap_unit.mjs`, `tests/fixtures/multimap/**`, `rust/crates/gh-core/src/map_bridge.rs` | auto by path |
| clippy | `cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings` | `rust/**` | auto by path |
| nextest | `cargo nextest run --manifest-path rust/Cargo.toml --workspace` | `rust/**` | auto by path |
| frames | `gh-sim frames` (static-image fixtures in `tests/frame_fixtures/*.json`: HUD layout at 16:9/21:9 and M-Map localization; only `fail` blocks, `known-fail`/`xpass` only report) | `rust/crates/gh-sim/**`, `rust/crates/gh-core/src/ui_layout.rs`, `rust/crates/gh-cv/**`, `tests/frame_fixtures/**` | auto by path |
| provider-fixtures | `node tests/provider_dom_fixtures.mjs` (runs `provider_runtime.js` + `coord_transform.js` offline in headless Chromium against sanitized real DOM/store from AppSample & Kongying v3 in `tests/fixtures/providers/**`, covering HoYoLAB isolation, target locking and mark/unmark; only `fail` blocks, `known-fail` only reports) | `extension/**`, `tests/provider_dom_fixtures.mjs`, `tests/fixtures/providers/**`, `tests/fixtures/multimap/**` | auto by path |
| replay-qa | `gh-sim qa --sessions scratch\qa_sessions --data-dir data --ffmpeg <ABS>` (per-frame gate + arrow/cone jitter; the `Prov` column checks the diff over `ENGINE_PROVENANCE_PATHS`, the `Truth` column checks reference accuracy against `tests/verified_gt.json`/anchors/physics; runs the scenarios in `tests/scenarios`, only `fail` fails qa, `known-fail` and `xpass` only report) | `rust/crates/gh-cv/**`, `rust/crates/gh-app/**`, `rust/crates/gh-sim/**`, `rust/crates/gh-core/src/ui_layout.rs`, `tests/scenarios/**` | auto by path (`qa`) |
| e6 (currently `#[ignore]`) | the e6 run command with `--run-ignored`, needs re-confirmation | `rust/crates/gh-cv/**` | manual (`--run-ignored`) |
| web-bench | `pwsh -File scripts\web_bench.ps1 -Scenario scratch\web_scenario_all.json` (add `-Minimize` to simulate a tab hidden behind the game); GenshinHelper must be closed because it uses port 8765 | `extension/**`, `rust/crates/gh-net/**`, `rust/crates/gh-app/src/{tracking_loop,callbacks}.rs` | optional (`-WebBench`) |
| provider-live | `node tests/provider_live_smoke.mjs` (headless Chromium loads the real `extension/` with AppSample, Kongying v3 and HoYoLAB; checks calibration, `SYNC_POSITION_ONLY`, guest marking, an 8-direction walk measuring arrow/camera cone via `latLngToContainerPoint`, and a reference replay of ~200 frames of `sess_20261127_211043`; needs network) | `extension/**`, `tests/provider_live_smoke.mjs` | optional (`-ProviderLive`) |
| ext-smoke | `node tests/extension_dom_fixtures.mjs` + `node tests/extension_browser_smoke.mjs` (HoYoLAB popup DOM in `tests/fixtures/hoyolab_popup/**` and headless Chromium simulating the app; for DOM only `fail` blocks, `known-fail`/`xpass` only report) | `extension/**`, `tests/extension_browser_smoke.mjs`, `tests/extension_dom_fixtures.mjs`, `tests/fixtures/hoyolab_popup/**` | auto by path |
| blackbox | `.\.venv\Scripts\python.exe tests/test_blackbox_contracts.py --server-exe <exe> --host-exe <exe>` (81 tests, 4 layers: route, boundary, multi-feature coordination, scenario) | `rust/crates/gh-net/**`, `rust/crates/gh-app/**` | auto by path |

`replay-qa` takes about 5.5 minutes for 12 sessions (318 s measured on 2026-11-27). Keep it as the gate for the CV globs
and do not run it for every change. Run order follows the "Test ladder" section in `AGENTS.md` and `CLAUDE.md`.

## Concrete one-way doors

| Object | Group | Current constraint | Hardest layer? |
|---|---|---|---|
| `scratch\qa_sessions\` (7 sessions, **the only copy**: the original `session_rec\` was deleted, this folder is `.gitignore`d, 4 `libx265` sessions lost color compared with the originals) | data deletion | only the advice "avoid `git clean -fdx`" | **not yet**. Proposal: back up to another drive and set a read-only ACL |
| `gh-sim qa --bless`, `blessed_poses.jsonl` | changing the correct answer | the `policy` section in `qa_baseline.json` | not yet. Proposal: a gate comparing the baseline's sha256 against a reference only the user can update |
| thresholds in `tests/qa_baseline.json`, `tests/verified_gt.json` | loosening thresholds, changing the correct answer | the `policy` section | not yet. Same proposal as above |
| adding `#[ignore]` or skipping a test | loosening thresholds | none | not yet. Proposal: a lint or a gate counting `#[ignore]` |
| GitHub Release, `SHA256SUMS.txt`, auto-updater | release | manual action | nearly enough (the user does it) |

## Test coverage map (the yardstick for "done")

An agent may only say "tested as in real play" for a feature rated **Sufficient**. **Unit** means the logic was checked
piece by piece, but nobody has run it as in real play. Update this table whenever a test layer is added or lost.
Every bug found is recorded in a dev note, together with the test case that would catch it; do not fix it right away unless the bug is in the
test suite itself.

| Feature | Checked by | Level | What is missing |
|---|---|---|---|
| Minimap tracking: position, map | `qa` (per-frame gate, with the `Truth` column for viewing only), scenario `210432_global_relocate_post_teleport_known_bug` (`known_bug`), unit `gh-cv` | Sufficient, with exceptions | Replay differs from live play at `082307` and `082625` (see dev note). `011544` differs because the live run was recorded with a build older than the Frost Moon fix, not because of a replay bug. New recordings log the commit and data hash and copy the dataset the app is using; replay uses that exact dataset, the `Prov` column only checks the commit diff over `ENGINE_PROVENANCE_PATHS` (`code=`/`code!`) and the `Truth` column checks `tests/verified_gt.json`, the `MAP_M_SYNCED` anchor (`inliers >= 5`) / `layer_switch_sift` and the physical jump limit (`ok` / `susp ...`). The 12 current sessions have no provenance (`Prov` is `n/a`). Session `210432` exposed a limitation of `TeyvatGlobalRelocator` after teleporting when run with `terrain_n2_v4.npz` (0 votes on `f217..f235`), locked by a `known_bug` scenario. No session yet for the Moon's dark zone and the Surging Moon Sea |
| Arrow heading, camera cone | `qa` (jitter-count gate against baseline) | Sufficient to measure | Known bug: the arrow follows the cone. Cone smoothness not yet measured |
| Caves, multiple floors | `qa` (session with map 9) | Partial | No session yet that changes floor inside a cave |
| M-Map: detection, sync, view | `qa` (sync count, `mmap_view_acquired` frame count), `frames` (`210311_f070/f233/f237` `known-fail` + `f146` `pass` and the `±2 LSB` noise variant) | Sufficient for results | The static-image fixtures in `tests/frame_fixtures/` lock the false-lock bug on map 40 (2-3 inliers or `prev_bonus`). Latency in real play only exists once new sessions are recorded (the `HUD` column). Fixed in `c464c63` by keeping every `Settling` tick and counting dropped ticks (`Unrec`); the 12 old sessions still carry the pre-`c464c63` gap |
| Routing on the M-Map | `qa` (only counts `mmap_view`) | Partial | The drawn route is not checked |
| Position sync to the web | `web-bench` (100 events, tab visible and hidden) | Sufficient | Not measured with a tab hidden for more than 5 minutes (Chrome throttles timers harder) |
| In-game toast and beep | unit: the decision rule (caught the screen 2 bug when the bug was injected), and every `web_feedback` has a `hud_feedback` recording what the game showed. The `InGame` column of `qa` checks this on real recordings | Unit; measurable on new recordings | The 12 current sessions have no `hud_feedback` events, so `InGame` is `n/a`. A new session must be recorded with a build containing this change. `web-bench` uses a fake callback and has not run through the real `on_action_feedback`. `hud_feedback` records that the app sent the toast and queued the beep, not the pixels or sound actually produced |
| `Alt+F` pin marking | `ext-smoke` (`extension_dom_fixtures.mjs` directly runs functions extracted from `page_main.js` on real HoYoLAB DOM), `blackbox` (feedback, rollback), unit | DOM fixture + Unit | `en_unmarked.html` gets `known-fail` because `"Mark Pin"` does not match the main-button branch in `page_main.js`; waiting for approval to edit `extension/page_main.js`. No real marking bench on the web yet |
| Nav HUD and hotkeys (`Alt+E/F6/T/H/F7/X`) | unit `gh-core` (`nav_controller`), `blackbox` (`nav_command`); replay records/restores the initial state (`initial_state`, separating drift before the first web input as `(+<N>pre)`), uses a deterministic simulated clock (`AtomicU64` + tie-breaker by `id`) so `qa`/`replay` repeat identically between runs; 9 scenarios on `011805` fully cover `Alt+E`, `Alt+F6`, `Alt+F`, `Alt+T`, `Alt+H` (`nav_guide_toggle`), `Alt+F7` (`nav_layout_toggle`), `Alt+X` (`nav_toggle_hud`), `` Alt+` `` (`radar_toggle_and_edit`), `lock_target`, and `prev` via `UiFrameSnapshot` | Sufficient for HUD logic & state | The 12 baseline sessions have no real pins, so there is no frame-by-frame live comparison; on the 6 new sessions, post-teleport `nav` drift on `210432` depends on global localization (`nav 41/709`). Replay does not play `sync`, `switch`, `debug` |
| Radar (`` Alt+` ``) | scenario `011805_radar_toggle_and_edit` (`UiFrameSnapshot`: `radar_enabled`/`radar_active`/`radar_edit_mode`), headless compositor in `gh-sim`, unit `gh-hud` | Partial | The radar image pixels are not compared with a reference image |
| Window switch `Alt+Q`, key blocking | unit `gh-win32` | Unit | Needs the real game, outside replay's reach |
| Screen capture (GDI, WGC, HDR) | unit | Unit | Replay bypasses capture. Needs real play |
| HUD layout (`ui_layout`: 16:9 & 21:9) | `frames` (`16x9_1920x1080_control` `pass`, `21x9_2560x1080_hud_shift` `known-fail`), unit `gh-core` | Quantitatively checked | Ultrawide 21:9 mode (`2560×1080`) shifts the minimap HUD cluster inward by `+72 px` on the X axis; the fixture locks the offset explicitly while waiting for a `ui_layout.rs` fix |
| Session recorder | unit `gh-app` (including `initial_state`, `provenance` with runtime `CARGO_MANIFEST_DIR` + `.git/HEAD` fallback, dataset copy, keeping `Settling` ticks, dropped-tick counting), unit `gh-sim compact` | Unit + replay repeatability check | A new session must be recorded with a build that has `initial_state` to verify `nav_carried_over = 0` on real data beyond the synthetic session |
| Extension: i18n, popup, page startup | `ext-i18n`, `ext-smoke` | Sufficient | Nothing more needed |
| Sync server API, multiple tabs, LAN companion, importing progress from other maps | `blackbox` layers 1-4 (including ownership isolation & rollback across HoYoLAB/AppSample tabs), unit `gh-net` (22 s TTL & `broadcast_inner` routing) | Sufficient for API & server routing | `PinGuideFetcher::fetch_sync`/`GuideProvider::fetch_guide` (called directly) lack the `is_fetchable_id` guard for namespaced IDs |
| Live multi-source maps (AppSample, Kongying v3, Open Provider SDK, per-region calibration & arrow/cone) | `multimap-unit` (44 Rust↔JS vectors), `provider-fixtures` (offline real-captured AppSample/Kongying fixtures + `coord_transform.js` + `provider_runtime.js`), `provider-live` (opt-in `-ProviderLive`: calibration, guest marking, 8-direction walk & ~200-frame replay on AppSample/Kongying/HoYoLAB), unit `gh-core`/`gh-net`/`gh-app`/`gh-win32` | Sufficient in guest mode + offline fixtures; marking with an AppSample account is not automatically tested | 2 known bugs left unfixed under the test-only rule: (1) `providers_registry.js:17` uses `hostname.includes('hoyolab.com')`, which admits spoofed domains (`2 known-fail` in `multimap-unit`); (2) `provider_runtime.js:498-499` uses `m.level > 0` as the cave flag, so AppSample ground pins get tagged `is_underground: true` and skip `m.layer.{groupId,floorId}` (`1 known-fail` in `provider-fixtures`) |
| Data download, HD tiles, app update | unit, the HD tile branch is covered in replay | Partial | The parts needing a real network are not checked |
| Release build, installer | `build_release.ps1`, `audit_release.py` | Sufficient | Nothing more needed |
| GameEnv and Arena | not done | None | Only when a bug requires it |

To reach level 2, the **None** and **Unit** rows of frequently used features (toast and beep, `Alt+F`, Nav HUD) must reach
**Sufficient**.

The replay has passed through the HD tile branch: session `011805` on 2026-11-27 had 10 disk reads, 235 `hd_sobel_fast`,
102 `hd_sift` and 0 network downloads.

## Workflow change log

| Date | Change | Data that led to it |
|---|---|---|
| 2026-11-27 | Created the profile, set level 1 | A loss of original recordings after a generic "agreed to clean up" |
| 2026-11-27 | Added the test coverage map and the `web-bench`, `ext-smoke`, `ext-i18n`, `blackbox` gates. Bugs found are only recorded in a dev note with a test case, not fixed immediately | The user saw the agent fixing one feature after another instead of finishing the test suite |
| 2026-11-27 | Recordings log `provenance` (commit, data source, data hash) and copy the dataset the app is using; replay uses it, `qa` adds the `Prov` column (view only) | Step 3 investigation: `011544` differs because the live baseline came from an older build; replay read the repo's `data/` while the installed app reads `%LOCALAPPDATA%`, and using the installed data cut the state drift by 20-30 % |
| 2026-11-27 | The recorder keeps every M-Map `Settling` tick and counts dropped ticks (`Unrec` column); replay replays hotkeys and web data through the app's own functions (`Nav` column); added `tests/scenarios` with `known-fail`/`xpass` that do not block qa | 32/42 syncs in real play sat on ticks that were not recorded; replay did not play hotkeys so Nav HUD only had unit tests; the user chose to have known bugs report `known-fail` instead of turning qa red |
| 2026-11-27 | Added the single tool-neutral check command `scripts/check.ps1` and the recording checklist `docs/recording-checklist.md`; hardened load-sensitive tests (`507/507` × 2 runs at 48 threads); merged duplicate SHA-256 (`gh-net` reuses `gh-core`); fixed the `Alt+F6` bug (`clear_user_locks()`) | A single shared check command was needed for every agent; 3 test groups were flaky when running the whole workspace in parallel; the `Alt+F6` bug did not clear the `Alt+E` lock in scenario `011805` |
| 2026-11-27 | Added the `frames` gate (`gh-sim frames`, static images of HUD 21:9/16:9 & M-Map map 40); extended `ext-smoke` with `tests/extension_dom_fixtures.mjs` on the real popup DOM; added `UiFrameSnapshot` + 4 scenarios (`Alt+H`, `Alt+F7`, `Alt+X`, `` Alt+` ``) on `011805`; limited the `Prov` check to `ENGINE_PROVENANCE_PATHS` and fixed `build.rs` to read runtime `CARGO_MANIFEST_DIR`; fixed `initial_state` + a deterministic simulated clock for nav replay and added the `210432` `known_bug` scenario; added the informational `Truth` column in `gh-sim qa` | Closed the offline testing gaps (21:9 layout, the English `"Mark Pin"` button, UI/Radar state changes, provenance evidence, non-deterministic `nav` drift and `carried_over`, the M-Map false-lock/leapfrog trap on map 40) without touching the locked CV/extension logic |
| 2026-11-28 | Added the multi-source map test suite (`multimap-unit` checking 44 Rust↔JS vectors, offline `provider-fixtures` on real-captured AppSample/Kongying v3 fixtures, opt-in `provider-live` including an 8-direction walk measuring arrow/camera cone heading & a ~200-frame replay on 3 maps, expanded Rust unit + multi-tab isolation `blackbox`); integrated into `scripts/check.ps1` (`-ProviderLive`, `-SelfTest`) | Complete coverage of the multi-provider feature (`8a94645`, `7ba18f0`) purely from tests, and locked 3 real bugs (`providers_registry.js` `includes('hoyolab.com')`, `provider_runtime.js` cave classification by `m.level`, `pin_guide.rs` `fetch_sync` missing `is_fetchable_id`) with `known-fail`/documentation instead of changing production code |
