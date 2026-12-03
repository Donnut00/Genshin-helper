# Test-session recording checklist

Each recording session is real data that the test suite (`gh-sim`) replays through the app's own code. Some parts of the suite
only produce numbers when a fresh session exists, because the 12 current sessions were recorded before those parts existed:

| `qa` column | What it measures | Old sessions |
|---|---|---|
| `InGame` | Each time the web confirms an M-Map sync, whether the game showed the toast and beep | `n/a` |
| `Prov` | Which commit and dataset the recording used, compared with replay time | `n/a` |
| `Unrec` | Number of app ticks that ran without the recorder keeping them (`set` must be 0) | `n/a` |
| `Nav` | Hotkeys and web data are replayed; how many frames the replayed nav state drifts from live play | `n/a` (except 2 sessions with a few hotkeys) |

## Before recording

1. Close GenshinHelper if it is running, then build a fresh release: `.\installer\build_release.ps1`.
   The recording script uses `dist\GenshinHelper\GenshinHelper.exe`, so the build must include the latest changes.
2. Open the HoYoLAB map in a browser with the extension, sign in and enable the pin filters as you would when playing. If it is not
   open, the app receives no pins and the `Nav` column only has hotkeys.
3. Run `scripts\record_session.bat`. The app starts in standby. In game, press `Alt+F8` to start recording and press it again
   to stop. Each stop creates a `sess_<date>_<time>` folder in `%APPDATA%\GenshinHelper\session_rec`.
4. Recordings are lossless video, so they are heavy: 5 sessions on 2026-11-27, 1-3 minutes each, totalled
   13.7 GB. Check free disk space before recording several sessions.

## While recording

Each session should last 1-3 minutes and have one clear goal. Remember the order of what you did so you can note it afterwards.

| Goal | What to do | Column or bug measured |
|---|---|---|
| M-Map and toast | Press `M` on the normal map, then on a sub-map (for example Frost Moon, map 40). Do one pass with the HoYoLAB tab visible on screen 2, one pass with the tab minimized | `InGame`, `HUD`, `MMap`, `Unrec` |
| Navigation hotkeys | Keep the HoYoLAB tab open and walk toward a cluster of pins. Press `Alt+E` a few times, then `Alt+F6`, `Alt+H`, `Alt+X`, `Alt+F7`, `` Alt+` `` | `Nav`; the bug where `Alt+F6` does not clear the `Alt+E` lock |
| Arrow and camera cone | Stand still and rotate the camera 360°, slowly then quickly; then run in circles | Arrow/cone jitter count; the arrow-follows-cone bug; cone jitter at some angles |
| Missing areas | The Moon's dark zone, the Surging Moon Sea, caves with floor changes | Position, map and cave-floor tracking |

`Alt+F` marks a pin for real on your HoYoLAB account. Press it only if you accept that; `Alt+T` undoes it.

`Prov` and `Unrec` are present in every new recording automatically, with nothing extra to do.

## After recording

1. Write down for the agent: the session name, the goal, and anything unusual you noticed while playing (for example "pressing M on
   map 40 gave no beep", "the arrow jitters when rotating the camera").
2. Do not delete the original recording in `session_rec`. The compressed copy can lose color or detail, so the original is the only
   reliable source for later investigation.
3. The agent replays the new session with `gh-sim` to read the columns above and compare them with what you noted.
4. Only with your approval does the agent compress the session into `scratch\qa_sessions` (`gh-sim compact`) and bless it. From then on,
   the new session is part of the `qa` gate.
