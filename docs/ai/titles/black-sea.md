# Combat Mission: Black Sea

This page records CM:BS-specific engine evidence. The general engine model is
in [FINDINGS.md](../FINDINGS.md), the adapter matching process is in
[RANGE-PORTING.md](../RANGE-PORTING.md), and the current profile is
`profiles/CM Black Sea.exe/steam-32.ini`.

## Build identity

| Property | Value |
|---|---|
| Executable | `CM Black Sea.exe` |
| Build | Steam 32-bit |
| `SizeOfImage` | `0x00a5f000` |
| PE timestamp | `0x63d82c90` |
| Preferred base | `0x00400000` |
| `.text` FNV-1a | `0xf7b80d9a` |

All code locations below are RVAs relative to the preferred base. The overlay
prototype installs only when the matched profile has the `terrain_*` keys in
`[range]` and every call site still holds its original bytes.

## Deployment tint and terrain overlay prototype

In the verified build, the native deployment-zone tint path includes the
terrain color-grid writer at RVA `0x003d03a0`. The renderer consumes an RGB
float color grid from the `TerrainMap` object (`+0x116f44` pointer, dimensions
at `+0x0c` and `+0x10`). The stock zones alter this grid with multiplicative
palette factors; live red deployment cells were observed at `(2.0, 0.5, 0.5)`.

The CokeRange painter hooks the two terrain draw calls at RVAs `0x0039a84f`
and `0x0039a961`. It supplies a separate RGB grid during the draw, leaving the
deployment colors intact. Near terrain uses that grid and refreshes its
per-chunk color cache when paint changes. The distant renderer draws 16 m
terrain chunks with a display list call at RVA `0x0032783c`. The hook sets the
color from the center of the chunk before calling the cached list. It restores
the OpenGL color and lighting state after the distant pass.

The line-of-sight tool (`src/range/sight.rs`) replaced a scan that called the
native trace once per cell on the render thread and painted the result here.
Frames fell from about 60 to 6 per second while that paint was visible. The
tool now reads the occluders once, computes the viewshed in
`crates/coke-sight` on worker threads and tints the finished frame from the
scene depth. `RANGE_PAINT_TERRAIN` and the test patch still use this painter.
