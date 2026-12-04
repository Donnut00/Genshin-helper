# Genshin Helper — Browser Extension Control Center (MV3, v5.8.10)

Manifest V3 extension for **Google Chrome**, **Microsoft Edge**, and **Brave**. Acts as the Control Center and passive HoYoLAB Interactive Map bridge:

- **Zero-Clutter Map Surface:** All controls, toggles, smart hotkey conflict detection, and diagnostics live inside the **Extension Popup**. Only the dual-rotation player arrow, auto-fading mini-toasts, and diagnostic modal render over the map.
- **Zero-Throttle Background Sync:** `/poll?since=<seq>` runs inside the MV3 background Service Worker (`background.js`), keeping position sync and Mini-HUD updates responsive even when the browser tab is hidden behind the game.
- **Power Badge States:**
  - `ON` (Green): Desktop engine active.
  - `ZZZ` (Amber): Engine paused in Standby (0% CPU); click **ON** in Popup to resume immediately.
  - `OFF` (Red): Desktop App exited; click **ON** in Popup to wake automatically via Native Messaging (`com.genshinhelper.host` — requires Setup Installer or `scripts/register_dev_native_host.ps1`).
- **Off-Store Installation (`extension/`):**
  1. Open `chrome://extensions` (or `edge://extensions` / `brave://extensions`).
  2. Enable **Developer mode**, click **Load unpacked**, and select the `extension/` directory (pinned Extension ID: `nfkijdoblmphmdljfogooajhbldkeojh`).
  3. Pin the **Genshin Helper compass icon** to your toolbar and refresh any open HoYoLAB Interactive Map tabs (`F5`).
