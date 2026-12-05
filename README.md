<div align="center">
  <img src="extension/icons/icon128.png" alt="Genshin-Helper Icon" width="92" height="92" />
  <h1>Genshin-Helper v5.8.0</h1>
  <p><strong>100% Passive Computer Vision Map Sync, 60 fps Live Radar &amp; 360° Navigation Overlay for HoYoLAB Interactive Map</strong></p>
  <p>
    <a href="https://github.com/Donnut00/Genshin-helper/releases"><img src="https://img.shields.io/github/v/release/Donnut00/Genshin-helper?style=flat-square" alt="Latest release"></a>
    <a href="https://github.com/Donnut00/Genshin-helper/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/Donnut00/Genshin-helper/ci.yml?branch=main&label=CI&style=flat-square" alt="CI"></a>
    <img src="https://img.shields.io/badge/platform-Windows%2010%2F11%20x64-0ea5e9?style=flat-square" alt="Windows 10/11 x64">
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-22c55e?style=flat-square" alt="MIT License"></a>
  </p>
  <p>
    <img src="docs/media/demo-v57-en.gif" alt="Genshin-Helper v5.8.0 demo: 60 Hz Web Map Sync, M-Map Route Overlay, Live Radar + Guide Card, Mobile LAN Companion, and 100% Passive CV proof" width="800" />
    <br/>
    <sub><em>60 Hz Web Map Sync · M-Map Route Overlay · Live Radar &amp; Guide Card · Mobile LAN Companion · ~2% CPU 100% Passive CV</em></sub>
  </p>
  <p>
    <a href="https://github.com/Donnut00/Genshin-helper/releases/latest"><strong>⬇ Download the latest Setup</strong></a>
    &nbsp;·&nbsp;
    <a href="#quick-start">Quick Start</a>
    &nbsp;·&nbsp;
    <a href="https://github.com/Donnut00/Genshin-helper/issues">Support</a>
  </p>
</div>

---

## Key Features (`v5.8.0`)

**Genshin-Helper** is a local-only, **100% passive Computer Vision** companion for **Genshin Impact (Windows 10/11 x64)** — pure Rust (`0` external DLLs, `~2%` CPU, `0%` in Standby) that syncs your real-time position & 360° camera onto the official **HoYoLAB Interactive Map** without reading memory, injecting DLLs, or sending fake inputs.

- **Floating Live Radar (60 fps, ``Alt + ` ``) & Mode A Route Sync:** Default OFF (`0%` CPU/RAM). Official HoYoLAB pin icons, 360° camera cone, live filter sync, colored route polylines, and next-teleport highlight.
- **In-Game Map (`M`) Route Overlay & Capture-Ready HUDs:** Projects active HoYoLAB farming routes directly onto fullscreen Map (`M`), alongside the 360° click-through Mini-HUD and proximity Guide Card (`Alt + H`) with OBS / Screenshot / NVIDIA `Alt + F9` visibility toggle.
- **Automatic Windows HDR Capture (`DXGI` + `WGC`):** Auto-detects HDR displays (`IDXGIOutput6`), tonemaps 16-bit floating-point WGC frames cleanly, and falls back to zero-flicker GDI `SRCCOPY` on SDR monitors.
- **60 Hz Minimap Tracking & Underground Switching:** Hybrid SIFT + Wiener phase correlation + zero-mean Sobel with 0.5× structural Surface ↔ Underground floor detection and offline RootSIFT full-Teyvat relocation.
- **Mobile LAN Companion (`:8766`) & Smart Hotkeys:** Scan local Wi-Fi QR for 1:1 mobile map, route overlay, pin guide cards & quick mark; Shift/Ctrl-free left-hand `Alt` defaults + opt-in NVIDIA Overlay remapper (1-click backup restore).
- **SHA-256 Verified Auto-Updater & Zero-UAC Wake:** Automatic GitHub Release checks with FIPS 180-4 SHA-256 checksum verification (`SHA256SUMS.txt`) and elevated Scheduled Task (`GenshinHelper_Elevated`).

| In-Game Mini-HUD, Guide Card & Live Radar Route | 100% Passive CV Proof (~2% CPU · 181 MB RAM) |
| :---: | :---: |
| <img src="docs/media/v57-radar-guide-en.jpg" alt="In-game Mini-HUD, Guide Card, and Floating Live Radar with Route Overlay" width="100%" /><br/><sub>360° Mini-HUD, Guide Card (<code>Alt + H</code>) &amp; colored Route Path on Live Radar</sub> | <img src="docs/media/v57-cv-proof-en.jpg" alt="Task Manager proving ~2% CPU, 181 MB RAM, and passive CV working even on video playback" width="100%" /><br/><sub>Tracks even on recorded video playback with zero game process / memory access</sub> |

<details>
<summary><strong>📸 More screenshots: M-Map Route Overlay, Mobile LAN Companion &amp; Extension Control Center</strong></summary>
<br/>

| Route Overlay Drawn Directly on Map (`M`) | Mobile LAN Companion (Route + Pin Guides) |
| :---: | :---: |
| <img src="docs/media/v57-mmap-route-en.jpg" alt="HoYoLAB farming route overlaid directly onto fullscreen in-game Map M" width="100%" /><br/><sub>Active HoYoLAB farming route &amp; nearest teleport highlighted right on Map (<code>M</code>)</sub> | <img src="docs/media/v57-lan-mobile-en.jpg" alt="Mobile LAN Companion showing synced route map and interactive pin guide sheet" width="100%" /><br/><sub>Scan local Wi-Fi QR on phone/tablet for 1:1 live map, pin guides &amp; quick mark</sub> |

<p align="center">
  <img src="docs/media/extension-popup.jpg" alt="Clean HoYoLAB Interactive Map with Extension Control Center Popup" width="88%" />
  <br/>
  <sub><em>MV3 Extension Control Center Popup over a clutter-free HoYoLAB Interactive Map</em></sub>
</p>
</details>

---

## What's new in 5.8.12

- Comment scrolling now works when you follow a HoYoLAB pin with the AppSample guide picked via Alt+K or an R5 double tap. It used to stop at one comment.
- Many more AppSample comment pictures are shown. On 300 AppSample pins, lost pictures went from about 18% to about 1%. Only tiny or oddly shaped images are skipped.
- Comments open on the first one that has a picture, and a picture that fails to download is retried.
- Guide source switching and open-maps-on-start now use only HoYoLAB and AppSample. Kongying is removed there, but Kongying navigation and its own guides still work.

## What's new in 5.8.11

- Alt+Shift+N goes back to the previous AppSample comment. From the first comment it jumps to the last one. You can change the key in the extension popup, which shows "Unassigned" if the key is already used by something else.
- It only moves through AppSample comments: while a HoYoLAB or Kongying source is showing it just flashes, like Alt+N. Alt+Shift is also the Windows input-language switch on some keyboard setups; rebind it in the extension if that bothers you. If Alt+Shift+N was already bound to something else it stays unbound. On the Steam Controller, bind `nav_guide_prev` to any button gesture.
- New Steam Controller chord: press L5 and R5 together. It has its own tap, hold and double tap, which you can bind in the config (`steam_controller.l5r5_tap`, `l5r5_hold`, `l5r5_double_tap`), e.g. `l5r5_tap = "nav_guide_prev"`.
- The two buttons count as pressed together if the second one comes within `chord_ms` (default 80 ms).
- The chord never triggers the single L5/R5 actions. Single taps and holds are not slowed down; a single L5/R5 double tap can wait up to `chord_ms` when a chord is bound.

## What's new in 5.8.10

- Alt+N now goes through every AppSample comment on a pin, one at a time, sorted by votes (up to 100, text-only comments included). The HUD shows which one you are on, like "Comment 3/12", and after the last comment it starts again from the first.
- On the Steam Controller you can bind it to a double tap on a back button, e.g. `steam_controller.l5_double_tap = "nav_guide_next"`. A double-tap binding delays the single tap on that button by `double_tap_ms`.
- If a comment's picture fails to load, its text is still shown.

## What's new in 5.8.9

- Alt+K (or double-tap R5) now finds guides on other maps instead of saying "No guide on ... for this pin" every time. AppSample guides are found even when the map hides the pin with a filter or the guide is only in the community comments.
- If a map tab takes too long to answer, you can still switch to HoYoLAB.
- Kongying chests are matched by their reward. Guides with just a picture or with Chinese text are shown as they are.

## What's new in 5.8.8

- New optional setting `"open_maps_on_start": true` in `%APPDATA%\GenshinHelper\config.json`: when Genshin Helper starts, the browser extension opens the HoYoLAB, AppSample and Kongying maps in background tabs.
- Only maps that are not already open are opened, and only once per app start.
- Off by default.

## What's new in 5.8.7

- **Alt+K switches the guide source.** While you follow a pin, Alt+K flips the Alt+H guide description between the interactive maps: HoYoLAB, AppSample and Kongying.
- **From an AppSample or Kongying pin**, Alt+K shows the matching HoYoLAB description, even if HoYoLAB is not open.
- **From a HoYoLAB pin**, AppSample and Kongying descriptions appear when that map is open in your browser with the extension.
- **The HUD shows which source you are reading.** Alt+N still cycles community tips.
- **Alt+N** cycles readable comments on a native AppSample pin (first page only); bind L5 double-tap to `nav_guide_next` for the same action.
- **Steam Controller:** a double tap on R5 can do the same. Add this to your config: `"steam_controller": {"r5_double_tap": "nav_guide_source", "double_tap_ms": 250}`. A double-tap binding delays that button's single tap by `double_tap_ms`.
- **English only:** the app, the extension and the installer are now English-only.
- **Map data refresh:** if you downloaded map data in another language, it is replaced in the background with the English data and used from the next launch. The old data stays until the new set is complete and verified.
- **Fixes:** a rare crash in screen capture when a capture thread exits, and faster Alt+K lookup.

## Quick Start

1. Download **`GenshinHelper-Setup-v5.8.0.exe`** (`~8.5 MB`, `0` external DLLs) from [**GitHub Releases**](https://github.com/Donnut00/Genshin-helper/releases/latest) and run as **Administrator** (required by Windows UIPI so hotkeys/HUD work over Genshin).
2. When Setup finishes, follow the auto-opened **Extension Setup Guide** (`install_extension.html`): open `chrome://extensions` (or Edge / Brave) → enable **Developer mode** → **Load unpacked** → paste the shown `extension` folder path & pin the icon.
3. On first launch, `GenshinHelper.exe` auto-downloads public HoYoLAB map metadata (~15 MB) into `%LOCALAPPDATA%\GenshinHelper\data` (~10–20s once).
4. Open [**HoYoLAB Interactive Map**](https://act.hoyolab.com/ys/app/interactive-map/index.html#/map/2), set Genshin Impact to **Borderless Windowed**, press **`M`** once to lock position, and explore!

<details>
<summary><strong>🛠️ Build from Source (Rust 1.92+ / Edition 2024), CLI Flags &amp; Config</strong></summary>
<br/>

Prerequisites: [Rustup (`msvc` stable)](https://rustup.rs/) and Visual Studio Build Tools (C++ workload).

```powershell
git clone https://github.com/Donnut00/Genshin-helper.git
cd Genshin-helper

Copy-Item config.example.json config.json
cargo build --manifest-path rust/Cargo.toml --release -p gh-app -p gh-host
# Optional pre-hydration (also runs automatically on first launch):
cargo run --manifest-path rust/Cargo.toml --release -p gh-app -- --sync-data
# Register dev Native Messaging host for unpacked extension/:
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/register_dev_native_host.ps1
```

Launch `GenshinHelper.exe` directly (auto-prompts UAC; pass `--no-elevate` or `GH_NO_ELEVATE=1` to skip; run `installer/build_release.ps1` with Inno Setup 6 to build `dist/installer/GenshinHelper-Setup-v5.8.0.exe`).

- **CLI Flags:** `--sync-data`, `--no-tray`, `--standby`, `--minimized`, `--record-minimap <SECONDS>`, `--port <PORT>`, `--lan-port <LAN_PORT>`, `--config <PATH>`, `--no-mutex`, `--no-elevate`.
- **`hoyolab_sync` (`config.json`):** Auto-checks HoYoLAB `map_version` on startup (`"auto_check_on_startup": true`, `"auto_update_mode": "auto_download"` | `"notify_only"` | `"off"`).
- **`open_maps_on_start` (`config.json`, default `false`):** when `true`, the browser extension opens any missing HoYoLAB or AppSample map tab in the background once per app run.

</details>

---

## Default Hotkeys (`v5.8.0`)

Shift/Ctrl-free left-hand `Alt` combos — fully customizable in **Extension Popup → Hotkeys** (with automatic conflict detection):

| Action | Default | Purpose |
| --- | --- | --- |
| **Mark / Undo HUD Target** | `Alt + F` / `Alt + T` | Marks active target on Desktop App & HoYoLAB Web Map (>25 m asks double-tap) / reverts last mark. |
| **Guide Card / Next Target** | `Alt + H` / `Alt + E` | Toggles HoYoLAB community tips & screenshot card / cycles to next nearby pin. |
| **Guide Source / Next Suggestion** | `Alt + K` / `Alt + N` | Cycles guide providers without changing the target / advances comments whenever the AppSample guide is selected. |
| **Previous Target / Reset Selection** | `Alt + R` / `Alt + F8` | Goes back to the previous nearby pin / drops any manual choice and re-picks the nearest pins from your current position. |
| **Live Radar / Mini-HUD** | ``Alt + ` `` / `Alt + X` | Toggles 60 fps Floating Live Radar (default OFF) / shows or hides Mini-HUD. |
| **Edit Layout / Cancel Lock** | `Alt + F7` / `Alt + F6` | Drag/resize Mini-HUD & Radar layout / clears manually locked target. |
| **Sync Map (`M`) / Switch / Debug** | `Alt + F11` / `Alt + Q` / `Alt + F12` | Sync Map (`M`) & mark nearest (<60 m) / switch Game ↔ Map / privacy-blurred diagnostics. |

For an opt-in Steam Controller R5 double tap, add these settings under `steam_controller` in `%APPDATA%/GenshinHelper/config.json`:

```json
{"steam_controller":{"r5_double_tap":"nav_guide_source","double_tap_ms":250}}
```

This delays an R5 single tap by 250 ms so a second press can switch sources instead. The shipped R5 single tap stays immediate.

> **Recording Tip:** Enable **Show HUD in screenshots & video** in Popup Control tab for OBS / `Win+Shift+S` / Share Screen. For NVIDIA `Alt + F9`, also enable **Desktop Capture** in NVIDIA Overlay (`Alt + Z`) → Settings → Privacy Control.

---

## Anti-Cheat Safety, Privacy & Transparency

- **100% Passive Design — Honest Risk Notice:** Built and used daily by the author with **zero game memory reads/writes**, **zero DLL injection**, **zero DirectX hooks**, and **zero `SendInput`** sent to the game. Still, this is an **unofficial third-party tool** not affiliated with HoYoverse — nobody can guarantee 0% ban risk; **use at your own discretion and responsibility.**
- **Zero Login / Zero Telemetry:** Never reads HoYoLAB cookies or passwords; binds locally to `127.0.0.1:8765`; diagnostic bundles (`Alt + F12`) auto-blur the UID corner.
- **Open Build & SmartScreen:** Unsigned open-source binaries with global hotkeys (`WH_KEYBOARD_LL`) may trigger Windows SmartScreen. Official releases include `SHA256SUMS.txt` and can be audited or built cleanly from source.

<details>
<summary><strong>📋 Full Compatibility Matrix, Disclaimer Details &amp; System Architecture</strong></summary>
<br/>

| Setting / Environment | Status | Behavior & Recommended Setup |
| --- | --- | --- |
| **Borderless Windowed / Windowed** | Full support | Recommended for Mini-HUD, Live Radar, M-Map Route Overlay & single-monitor play. |
| **Exclusive Fullscreen** *(OS Limit)* | No overlay | Windows DWM blocks layered HUDs. Use the built-in **Launch Borderless** button (`-popupwindow -screen-fullscreen 0`). |
| **Admin / UIPI** *(Windows Limit)* | Matching Admin | Setup creates `GenshinHelper_Elevated` Scheduled Task for UAC-free wakes (cleanly removed on uninstall). |
| **Windows HDR / Auto-HDR** | Full support *(Auto WGC)* | Auto-detects HDR via DXGI (`IDXGIOutput6`), captures 16-bit float WGC with tonemapping, falls back to GDI `SRCCOPY` on SDR. |
| **Aspect Ratios / DPI / Input / Rotation** | Full support | Supports `16:9`, `16:10`, `21:9`, `4:3`, `100%–200%` DPI, KB+M & Gamepad, Lock & Follow-View minimap. |

- **NVIDIA Overlay Remap:** Opt-in only after explicit confirmation in Popup, with automatic backup and 1-click restore.
- **Scope & License:** Windows 10/11 64-bit PC client only; released under the [MIT License](LICENSE) **AS IS**.

```text
+----------------------------------+          localhost:8765 (HTTP)         +---------------------------------+
| Genshin-Helper Pure-Rust (Win64) | <====================================> | Chrome / Edge / Brave Extension |
|  GenshinHelper.exe (0 ext DLLs)  |   Lossless /poll?since=<seq> ring buf  |  (MV3 Service Worker + Popup)   |
|  - Passive WGC HDR / GDI SRCCOPY |                                        |  - HoYoLAB Map & Route Bridge   |
|  - Pure-Rust Map M + Minimap CV  |        Native Messaging (stdio)        |  - Zero-Throttle Background Sync|
|  - Mini-HUD, Live Radar & M-Map  | <------------------------------------> |  - TSP Overlay & Pin Exporter   |
|  - Local Cache (%LOCALAPPDATA%)  |    GenshinHelperHost.exe (pinned ID)   +---------------------------------+
+----------------------------------+
```

- **Support:** [GitHub Issues](https://github.com/Donnut00/Genshin-helper/issues)
- **Docs:** [extension/README.md](extension/README.md) · [CONTRIBUTING.md](CONTRIBUTING.md) · [SECURITY.md](SECURITY.md) · [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)

</details>
