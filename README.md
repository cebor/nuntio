<p align="center">
  <img src="assets/icons/png/256.png" width="128" height="128" alt="nuntio logo">
</p>

<h1 align="center">nuntio</h1>

<p align="center">
  A fast, GPU-rendered terminal emulator for Linux, macOS and Windows.
</p>

<p align="center">
  <a href="https://github.com/cebor/nuntio/actions/workflows/ci.yml"><img src="https://github.com/cebor/nuntio/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <img src="https://img.shields.io/badge/platforms-Linux%20%7C%20macOS%20%7C%20Windows-7aa2f7" alt="Platforms">
  <img src="https://img.shields.io/badge/rust-2024%20edition-c0caf5?logo=rust&logoColor=white" alt="Rust 2024">
  <a href="#license"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-2a2f45" alt="License"></a>
</p>

<p align="center">
  <a href="https://cebor.github.io/nuntio/">Website</a> ·
  <a href="#features">Features</a> ·
  <a href="#installation">Installation</a> ·
  <a href="#configuration">Configuration</a> ·
  <a href="#keyboard-shortcuts">Shortcuts</a> ·
  <a href="ARCHITECTURE.md">Architecture</a> ·
  <a href="CONTRIBUTING.md">Contributing</a>
</p>

---

nuntio is one window with tabs and split panes, rendered on the GPU and configured with a single TOML file that reloads while you type. Terminal emulation comes from [`alacritty_terminal`](https://crates.io/crates/alacritty_terminal); everything around it (window, tabs, panes, rendering, config) is nuntio's own.

![nuntio on Linux with two tabs, a split pane with git log and the nuntio-config editor, and the status bar](assets/screenshot.png)

## Features

- **GPU rendering** with [wgpu](https://wgpu.rs): a single instanced-quad pipeline draws backgrounds, glyphs and UI. Box-drawing characters are drawn procedurally, so TUI borders line up without gaps.
- **Text** shaped with [cosmic-text](https://github.com/pop-os/cosmic-text): font fallback, color emoji, CJK and wide characters.
- **Tabs**: drag to reorder, middle-click to close, hidden while only one tab is open. Titles follow the shell's title or, on Linux, macOS and in WSL panes, the foreground process.
- **Split panes**: split side by side or top and bottom, move focus and resize with the keyboard or by dragging dividers, zoom a pane to fill the tab. Inactive panes are dimmed.
- **New tabs and panes open in the current directory** of the focused pane (Linux and macOS).
- **Find bar** with incremental search, a match count and a regex mode (<kbd>Alt</kbd>+<kbd>R</kbd>). It starts with the selected text, if there is one.
- **Drag and drop**: drop files onto a pane to type their paths, escaped for the shell.
- **Images**: programs show images inline with iTerm2's protocol (OSC 1337 `File=`) or the Kitty graphics protocol: PNG, JPEG, GIF, WebP and BMP, stored in the grid so they scroll, clear and get overwritten like text. omp shows images inline on its own, also in WSL on Windows, where nuntio runs WSL panes through its helper `nuntio-wsl` in a Linux PTY instead of ConPTY; in cmd and PowerShell panes omp shows text instead. Pasting an image from the clipboard pastes the path of a temporary PNG file, which AI CLIs like Claude Code and omp attach to the prompt; programs that turn on paste events (mode 5522), like omp, get the image itself through the terminal instead, also over SSH and in WSL.
- **herdr and tmux** (optional): the shell menu lists their sessions and a session for the current project, also in WSL; nuntio's split, new tab, close, focus, resize and zoom shortcuts act inside them; herdr's agents show up in the status bar and the tab bar, with a banner when one needs input.
- **Clickable URLs and paths**: hold <kbd>Ctrl</kbd> (<kbd>Cmd</kbd> on macOS) and click. While hovering, the address the link leads to is shown, and links to programs are not opened. Absolute paths (`/x`, `~/x`, `C:\x`) open with the system's opener; in WSL panes on Windows through the distribution's share. Relative paths, such as the names `ls` lists or `src/main.rs:42`, open from the pane's working directory when the file exists; in herdr and tmux, from the directory of their focused pane. A link that a program broke across rows is joined again, also inside box-drawing panels and herdr or tmux panes.
- **Themes**: twenty built in, your own as TOML or iTerm2 `.itermcolors`, and a light/dark pair that follows the OS appearance.
- **WSL**: `shell = { wsl = "Ubuntu" }` opens every tab straight in a WSL distribution on Windows.
- **Config editor**: run `nuntio-config` in a nuntio tab to change settings in a terminal UI that only offers valid values and previews every change live.
- **Notes**: Markdown notes with a live preview and todo lists, in a tab (<kbd>Ctrl</kbd><kbd>Shift</kbd><kbd>N</kbd>) or next to your shell. Each note is a plain `.md` file in one folder.
- **Hot reload**: saving the config applies it right away. Mistakes show up as a banner in the window, and the previous settings stay active.
- **Mouse reporting** (X10, SGR 1006, UTF-8 1005), bracketed paste, IME input, copy on select. <kbd>Shift</kbd>+click extends a selection, and on Linux a middle click pastes the last selection.
- **Status bar** (optional): live graphs of CPU, memory and network, the battery level and the time.
- **Idle means idle**: nuntio only redraws when something changed, so an idle window uses close to 0% CPU.

![omp showing nuntio's icon inline next to Claude Code with a pasted screenshot attached as [Image #1]](assets/screenshots/images.png)

![The find bar searching for "tab" in git log, with four matches highlighted and a match count of 4/4](assets/screenshots/find-bar.png)

## Installation

Download the package for your platform from the [latest release](https://github.com/cebor/nuntio/releases/latest):

| Platform | Package | Install |
|---|---|---|
| macOS 11 (Big Sur) or later, Intel and Apple Silicon | `nuntio-<version>-macos-universal.dmg` | Open the image and drag nuntio to Applications |
| Linux (Debian / Ubuntu) | `nuntio_<version>-1_amd64.deb` | `sudo apt install ./nuntio_<version>-1_amd64.deb` |
| Linux (any distribution) | `nuntio-<version>-x86_64-linux.AppImage` | `chmod +x` it and run it |
| Linux (any distribution) | `nuntio-<version>-x86_64-linux.tar.gz` | Unpack it; it contains `bin/`, a desktop file and icons |
| Windows | `nuntio-<version>-x86_64-windows-setup.exe` | Run the installer; it needs no admin rights and adds nuntio to the Start menu |
| Windows | `nuntio-<version>-x86_64-windows.zip` | Unpack it and run `nuntio.exe` |

The packages are not signed yet. On macOS, the first start is blocked: allow it in **System Settings** → **Privacy & Security** → **Open Anyway**, or run `xattr -dr com.apple.quarantine /Applications/nuntio.app` (right-click → **Open** no longer works since macOS 15). On Windows, SmartScreen may ask you to confirm with **More info** → **Run anyway**.

### Build from source

You need current stable Rust; `rust-toolchain.toml` selects the stable channel with rustfmt and clippy, and `rustup` installs it automatically. On Linux you also need the windowing development packages:

```sh
# Debian / Ubuntu
sudo apt-get install libxkbcommon-dev libwayland-dev libx11-dev libxcursor-dev libxrandr-dev libxi-dev
```

Then:

```sh
git clone https://github.com/cebor/nuntio.git
cd nuntio
cargo run -r
```

### Building packages

`cargo xtask package` builds a release and writes packages for the host OS to `dist/`. The release workflow runs the same command for every `v*` tag. It also needs [`cargo-about`](https://github.com/EmbarkStudios/cargo-about) (`cargo install cargo-about --locked --features cli`); it writes `THIRD-PARTY-LICENSES.html` into every package.

| Platform | Output |
|---|---|
| Linux | `.tar.gz`, plus `.deb` if [`cargo-deb`](https://crates.io/crates/cargo-deb) is installed and `.AppImage` if `appimagetool` is available |
| macOS | universal (Intel + Apple Silicon) `.app` in a `.dmg` |
| Windows | `.zip` with the WSL helper `nuntio-wsl` (needs `rustup target add x86_64-unknown-linux-musl`), plus a setup `.exe` if [Inno Setup](https://jrsoftware.org/isinfo.php) is installed |

### Command line

```text
nuntio [options] [[-e] <command> [<args>...]]
```

| Flag | Description |
|---|---|
| `-e`, `--command <command> [<args>...]` | Run a command instead of the shell in the first tab, e.g. `nuntio -e htop`. Everything after it goes to the command. The window closes when it exits |
| `--working-directory <dir>` | Start the first tab in this directory |
| `-T`, `--title <title>` | Accepted and ignored, so callers of `x-terminal-emulator` that pass a window title keep working |
| `--config <path>` | Use this config file instead of the default location |
| `--log-level <level>` | Log filter such as `debug` or `nuntio=trace` (`RUST_LOG` also works) |
| `-V`, `--version` | Print the version |
| `-h`, `--help` | Print the options |

When nuntio is started without a terminal (from a desktop launcher, for example), it logs to `nuntio/nuntio.log` in the platform's cache directory, such as `~/.cache/nuntio/nuntio.log` on Linux or `~/Library/Caches/nuntio/nuntio.log` on macOS. The previous run's log is kept as `nuntio.old.log`.

On a system with several GPUs, nuntio skips an adapter that can't draw to the window and, on Linux, prefers the GPU the monitors are connected to. To choose one yourself, set `WGPU_ADAPTER_NAME` to part of its name (for example `WGPU_ADAPTER_NAME=nvidia`) or `WGPU_POWER_PREF=high`; with `--log-level debug` the log lists the adapters found.

## Configuration

nuntio reads `~/.config/nuntio/config.toml` (or `$XDG_CONFIG_HOME/nuntio/config.toml`) or, if that doesn't exist, `~/.nuntio.toml`. The paths are the same on Linux, macOS and Windows, so one dotfiles repo works everywhere. Without a config file, nuntio runs with the defaults.

```toml
[font]
family = "JetBrains Mono"
size = 14.0

# Follow the OS appearance
[theme]
light = "Tokyo Night Day"
dark = "Tokyo Night"

[panes]
dim_inactive = 0.2

[[keybindings]]
key = "Ctrl+Shift+O"
action = "new_tab"
```

![The same window in Tokyo Night Day and Tokyo Night, split diagonally](assets/screenshots/themes.png)

Changes apply as soon as you save the file. Or run `nuntio-config` in a nuntio tab and change settings in a terminal UI instead of editing TOML. The **[configuration reference](docs/config.md)** covers every option with its default, custom themes, and all keybinding actions.

## Keyboard shortcuts

On macOS, nuntio uses iTerm2's shortcuts. On Linux and Windows, most shortcuts add <kbd>Shift</kbd> so that plain <kbd>Ctrl</kbd> combinations still reach the shell. Exceptions are the font size (<kbd>Ctrl</kbd><kbd>+</kbd>/<kbd>-</kbd>/<kbd>0</kbd>), <kbd>Ctrl</kbd><kbd>,</kbd>, <kbd>Ctrl</kbd><kbd>Tab</kbd>, <kbd>Ctrl</kbd><kbd>PgUp</kbd>/<kbd>PgDn</kbd> and <kbd>Alt</kbd><kbd>1</kbd>–<kbd>9</kbd>; bind them to `none` to send them to the program. All shortcuts can be changed or disabled in the [config](docs/config.md#keybindings).

| Action | Linux / Windows | macOS |
|---|---|---|
| Copy / paste | <kbd>Ctrl</kbd><kbd>Shift</kbd><kbd>C</kbd> / <kbd>Ctrl</kbd><kbd>Shift</kbd><kbd>V</kbd> | <kbd>Cmd</kbd><kbd>C</kbd> / <kbd>Cmd</kbd><kbd>V</kbd> |
| Paste | <kbd>Shift</kbd><kbd>Insert</kbd> | <kbd>Shift</kbd><kbd>Insert</kbd> |
| New tab | <kbd>Ctrl</kbd><kbd>Shift</kbd><kbd>T</kbd> | <kbd>Cmd</kbd><kbd>T</kbd> |
| New tab with another shell | <kbd>Ctrl</kbd><kbd>Shift</kbd><kbd>Alt</kbd><kbd>T</kbd> | <kbd>Cmd</kbd><kbd>Opt</kbd><kbd>T</kbd> |
| Close pane (or tab) | <kbd>Ctrl</kbd><kbd>Shift</kbd><kbd>W</kbd> | <kbd>Cmd</kbd><kbd>W</kbd> |
| Next / previous tab | <kbd>Ctrl</kbd><kbd>Tab</kbd> / <kbd>Ctrl</kbd><kbd>Shift</kbd><kbd>Tab</kbd> (also <kbd>Ctrl</kbd><kbd>PgDn</kbd> / <kbd>Ctrl</kbd><kbd>PgUp</kbd>) | <kbd>Cmd</kbd><kbd>Shift</kbd><kbd>]</kbd> / <kbd>Cmd</kbd><kbd>Shift</kbd><kbd>[</kbd> (also <kbd>Cmd</kbd><kbd>→</kbd> / <kbd>Cmd</kbd><kbd>←</kbd>) |
| Go to tab 1–9 | <kbd>Alt</kbd><kbd>1</kbd> … <kbd>Alt</kbd><kbd>9</kbd> | <kbd>Cmd</kbd><kbd>1</kbd> … <kbd>Cmd</kbd><kbd>9</kbd> |
| Split side by side | <kbd>Ctrl</kbd><kbd>Shift</kbd><kbd>D</kbd> | <kbd>Cmd</kbd><kbd>D</kbd> |
| Split top / bottom | <kbd>Ctrl</kbd><kbd>Shift</kbd><kbd>E</kbd> | <kbd>Cmd</kbd><kbd>Shift</kbd><kbd>D</kbd> |
| Focus pane | <kbd>Ctrl</kbd><kbd>Alt</kbd><kbd>←↑→↓</kbd> | <kbd>Cmd</kbd><kbd>Opt</kbd><kbd>←↑→↓</kbd> |
| Resize pane | <kbd>Ctrl</kbd><kbd>Alt</kbd><kbd>Shift</kbd><kbd>←↑→↓</kbd> | <kbd>Cmd</kbd><kbd>Ctrl</kbd><kbd>←↑→↓</kbd> |
| Zoom pane | <kbd>Ctrl</kbd><kbd>Shift</kbd><kbd>Enter</kbd> | <kbd>Cmd</kbd><kbd>Shift</kbd><kbd>Enter</kbd> |
| Find | <kbd>Ctrl</kbd><kbd>Shift</kbd><kbd>F</kbd> | <kbd>Cmd</kbd><kbd>F</kbd> |
| Font size bigger / smaller / reset | <kbd>Ctrl</kbd><kbd>+</kbd> / <kbd>Ctrl</kbd><kbd>-</kbd> / <kbd>Ctrl</kbd><kbd>0</kbd> | <kbd>Cmd</kbd><kbd>+</kbd> / <kbd>Cmd</kbd><kbd>-</kbd> / <kbd>Cmd</kbd><kbd>0</kbd> |
| Full screen | <kbd>F11</kbd> | <kbd>Cmd</kbd><kbd>Enter</kbd> or <kbd>Ctrl</kbd><kbd>Cmd</kbd><kbd>F</kbd> |
| Clear scrollback | <kbd>Ctrl</kbd><kbd>Shift</kbd><kbd>K</kbd> | <kbd>Cmd</kbd><kbd>K</kbd> |
| Scroll a page | <kbd>Shift</kbd><kbd>PgUp</kbd> / <kbd>Shift</kbd><kbd>PgDn</kbd> | <kbd>Shift</kbd><kbd>PgUp</kbd> / <kbd>Shift</kbd><kbd>PgDn</kbd> |
| Scroll a line | <kbd>Ctrl</kbd><kbd>Shift</kbd><kbd>↑</kbd> / <kbd>↓</kbd> | <kbd>Cmd</kbd><kbd>↑</kbd> / <kbd>↓</kbd> |
| Reload config | <kbd>Ctrl</kbd><kbd>Shift</kbd><kbd>,</kbd> | <kbd>Cmd</kbd><kbd>Shift</kbd><kbd>,</kbd> |
| Open `nuntio-config` | <kbd>Ctrl</kbd><kbd>,</kbd> | <kbd>Cmd</kbd><kbd>,</kbd> |
| Open the notes in a new tab / a split | <kbd>Ctrl</kbd><kbd>Shift</kbd><kbd>N</kbd> / <kbd>Ctrl</kbd><kbd>Alt</kbd><kbd>Shift</kbd><kbd>N</kbd> | <kbd>Cmd</kbd><kbd>Shift</kbd><kbd>N</kbd> / <kbd>Cmd</kbd><kbd>Opt</kbd><kbd>Shift</kbd><kbd>N</kbd> |

In the find bar, <kbd>Enter</kbd> jumps to the next match, <kbd>Shift</kbd><kbd>Enter</kbd> to the previous one, <kbd>Alt</kbd><kbd>R</kbd> toggles regex mode and <kbd>Esc</kbd> closes the bar.

## Architecture

nuntio is a Cargo workspace: the `nuntio` binary (window, tabs, panes, input), `nuntio-term` (PTY and terminal state on top of `alacritty_terminal`), `nuntio-render` (wgpu), `nuntio-config` and its editor `nuntio-config-tui`, the notes app `nuntio-apps`, `nuntio-tui` (the terminal setup both TUIs share), and the WSL helper `nuntio-wsl`. [ARCHITECTURE.md](ARCHITECTURE.md) describes the threads, data flows and platform specifics.

## Contributing

Contributions are welcome. [CONTRIBUTING.md](CONTRIBUTING.md) explains how to build, test and write commits. The changelog is generated from `Changelog:` commit trailers.

## Security and privacy

Please report security problems privately as described in [SECURITY.md](SECURITY.md). nuntio collects no data; see the [privacy policy](PRIVACY.md).

## License

nuntio is licensed under either of

- [Apache License, Version 2.0](LICENSE-APACHE)
- [MIT License](LICENSE-MIT)

at your option.
