# nuntio

A terminal emulator: windows with tabs and split panes that run shells, multiplexers and nuntio's own apps.

## Language

**Window**:
One running nuntio with its tabs and panes. Windows are independent of each other.
_Avoid_: Instance

**Startup session**:
The multiplexer session a new **Window** opens instead of the shell when `on_startup` is set: herdr's default session or tmux's `main`.
_Avoid_: Default session (that is herdr's own term), main session

**Mirror**:
A second view of a multiplexer session that is already shown elsewhere; both show and control the same content.
_Avoid_: Copy, duplicate
