# Coke RTS

Right click orders, as in an RTS. Select one or more of your own units, then:

| Input | Result |
|---|---|
| Right click on the map | Quick to that spot, replacing the current path |
| Ctrl + right click | Hunt |
| Alt + right click | Move |
| Shift + any of these | Add a waypoint instead of replacing the path |
| Side mouse buttons | Select the unit's previous or next waypoint |
| V | Delete all waypoints of the selected units |
| Space | Pause or resume a real-time battle |

A left click on empty ground still drops the selection. While a command from a
hotkey or button is waiting for its target, a right click cancels it as before.
In the setup phase a click inside the unit's zone places the unit there, like
the game's own movement commands. A spot the unit cannot reach leaves the old
path alone.

A press with Shift, Ctrl or Alt still goes to the game, so Shift+V gives the
Pause order that `hotkeys.txt` has on V, and Shift+Space opens the command menu
that the game has on Space. Space is left alone in the setup phase and in
turn-based and network battles.

Orders, modifiers and keys are set in `coke-rts.ini`; restart the game after editing.

## Install

Copy `coke_rts.dll` and `coke-rts.ini` into the game's `coke\` folder and create
an empty `user_consent_coke_rts.txt` there. The mod needs host API v10 and a
profile with an `[orders]` block: Final Blitzkrieg and Black Sea, Steam 32-bit.

Use it with [Coke Shot](../coke-camera/README.md), which turns the camera with
the middle button. Without it, the game's own right drag still turns the camera
and an order is given when the button is released without a drag.
