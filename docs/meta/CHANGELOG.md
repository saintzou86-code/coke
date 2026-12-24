<div align="center">

# Changelog

Release notes for the Coke proxy.

</div>

---

## Unreleased

- Added `coke-spot`: units look for enemies every 3.5 seconds instead of 7, and
  at moving targets every 1.1 seconds instead of 2.2. Both intervals are set in
  `coke\coke-spot.ini`.
- Added `coke-rts`: a right click sends the selected units to that spot. Shift
  adds a waypoint, Ctrl and Alt pick another order. The side mouse buttons step
  through waypoints, V clears them and Space pauses a real-time battle. Settings
  are in `coke\coke-rts.ini`. Update the DLL and the profile together.
- Coke Shot turns the camera with the middle mouse button instead of the right
  one. The middle-button pan and `mmb_sensitivity` are gone. `wheel_invert=1`
  reverses the wheel.
- Host API v10 adds `set_order_hook`, `order_move` and `bind_order_key`. They
  need a profile with an `[orders]` block (Final Blitzkrieg and Black Sea, Steam 32-bit).
- Replaced the Ctrl+Shift+T terrain LOS paint with a live line-of-sight tool
  that follows the cursor. It runs on background threads and shades the frame on
  the GPU, instead of tracing on the render thread. Hold C for a quick look
  and press Shift meanwhile to change the observer's stance.
  Keys, colours and precision are set in `coke\coke-range.ini`.
  Update the DLL and the profile together.
- Added a `partial` profile for Final Blitzkrieg Steam 32-bit, including
  CokeRange, terrain LOS paint and Coke Shot.
- Terrain LOS paint addresses moved from the DLL into the `[range]` block.
  Update the Black Sea profile together with the DLL to keep the painter.
- Fixed Coke Shot doing nothing in battles that draw no shadow pass. The proxy
  took them for menus and dropped every camera command.
- Coke Shot no longer orbits with Q/E by default, which clashed with command
  hotkeys. Set `orbit_keys=1` in `coke-camera.ini` to restore it.
- Host API v9 adds `set_text_hook`: a mod can replace the engine's text line by
  line. It needs a profile with a `[text]` block (Final Blitzkrieg Steam).
- Added the `coke-zhcn` prototype, Simplified Chinese for the main menu and the
  briefings of the three Final Blitzkrieg base game campaigns.

## 0.1.2

- CokeRange adds configurable observer stances and terrain visibility overlays.
- Release packaging and profile support are expanded for the bundled mods.

## 0.1.1

- Easier window resize: `resize_border` gives each client edge a wider grab
  area, and holding `resize_modifier` (default `ctrl_shift`) resizes the game
  view from the nearest third of the window. Resizing never moves the window
  and does not apply to borderless F11 fullscreen.
- `freeze_pan_while_dragging` keeps the engine from edge-scrolling the battle
  camera while the window is being dragged or resized.
- Automatic update reminder: with `[update] check_updates` the proxy asks once
  before contacting GitHub, checks the public release list once per launch and
  offers Download / Ignore this version / Never check again. It never downloads
  or installs anything; Download opens the releases page in the browser.

## 0.1.0

Initial public release.

- `[scene]` accepts `widget_class` (alias `widget_rtti`) when a build has no
  stable scene-owner global. The proxy resolves that RTTI class from the live
  widget tree instead of following `owner_ptr -> owner_widget_off -> widget`.
  The fallback needs `[canvas]`, and `scene_rect`, the battle layout override
  and `cokelos` all use the same resolver.
- Cold War GOG 32-bit profile is now `verified`: added `[canvas]`
  (`app_ptr = 0x00a73e24`, `app_hwnd_off = 0xbac`) and `[scene]`
  (`widget_class = GameView`, `top_inset = 155`), validated in a live campaign
  battle with repeated resizes and click-to-unit picking.
- Documented the no-owner-global case in `PORTING.md`, `profiles/README.md`
  and `FINDINGS.md`, including the Cold War worked example and the warning
  against unstable "current scene" globals.
- Profiles now ship as one drag-and-drop `PROFILES.zip`. The proxy checks for
  the zip next to the executable on startup, creates `profiles\`, and extracts
  every profile folder into it. The old per-title zips (`CMBS.zip`, `CW.zip`,
  `SF2.zip`) are gone.
- Renamed the project to Coke before the first tagged release.
- Renamed the config to `coke_config.ini` and the log to `coke.log`. The old
  config names are still read; the log is written under the new name only.
- Moved every user-visible name into `names.ini`. `build.rs` embeds the names in
  the DLL and the scripts read the same file.
- Rewrote [DECOMPILING.md](../ai/DECOMPILING.md): REA and Ghidra setup on Windows, the
  image dump, the RTTI recipe, and the profile-authoring loop.
- Added `dump_module=1`: writes the live (unpacked) main module to
  `analysis/<exe name>-image-pe.bin` with file-layout section headers.
- Added `scripts/package.ps1` and a tag-triggered release workflow.
- Fixed broken documentation links and the profile-install instructions.
- Added `LICENSE` (MIT), `CONTRIBUTING.md` and this changelog.
- Added the host-owned F1-F12 hotkey bus (`CokeHost` v4) and the `fps_hotkey`
  setting; the FPS counter and `coke-fps` toggle at runtime (F10 by default).
  `coke-prof` now uses the bus for F7/F8.
- Added per-mod draw layers (`CokeHost.set_layer`) for deterministic ordering in
  both `coke_frame` and `coke_hud`.
- Every title now needs a profile. The embedded CMBS profile was removed; CMBS
  ships as a profile like the other titles, and a missing profile means safe
  mode.
- Removed the unimplemented `scan_diag` setting.
- Initial private build: windowed mode, borderless F11, live UI re-layout,
  alt-tab handling, FPS counter and frame cap, process tuning, profile-driven
  engine anchors, and the consent-gated `coke/` native mod loader.
