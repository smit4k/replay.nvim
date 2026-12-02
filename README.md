<h1 align='center'>
    replay.nvim
</h1>
<p align='center'>
  <b>Record your Neovim sessions and export them as videos</b>
</p>

## Install with lazy.nvim

Use Neovim 0.10 or later. lazy.nvim runs `build.lua` to download the matching [GitHub release](https://github.com/smit4k/replay.nvim/releases) sidecar with `curl` on Linux x86-64, macOS (Apple Silicon and Intel), and Windows x86-64. Untagged checkouts, unsupported platforms, and failed downloads build from source with Cargo.

For video export, install FFmpeg with `libx264` for MP4 or `ffv1` for MKV, and make sure `nvim` and `ffmpeg` are on your `PATH`.

```lua
return {
  "smit4k/replay.nvim",
  version = "*",
  main = "replay",
  cmd = { "ReplayStart", "ReplayEnd", "ReplayStop", "ReplayRender" },
  opts = {},
}
```

For a local development checkout, replace `"smit4k/replay.nvim"` with `dir = "/path/to/replay.nvim"`, replace `version = "*"` with `name = "replay.nvim"`, and run `:Lazy build replay.nvim`. To force a source build, set `build = "cargo build --release --locked --manifest-path renderer/Cargo.toml --target-dir renderer/target"`.

## Record and export

```vim
:ReplayStart session.nvimreplay
:ReplayEnd
:ReplayRender session.nvimreplay session.mp4
```

`:ReplayStop` is an alias for `:ReplayEnd`. In the same Neovim session, `:ReplayRender session.mp4` exports the most recently completed recording.

To encode the video while you record from Neovim's terminal UI, pass the video path when you start:

```vim
:ReplayStart session.mp4
:ReplayEnd
```

`:ReplayEnd` saves the video and a sibling `session.nvimreplay` file. To choose both paths, use `:ReplayStart session.nvimreplay session.mp4`. Live encoding uses the same render settings and accepts `.mp4` or `.mkv`. It uses more CPU during recording and leaves less work at stop. If screen capture or encoding fails, the replay still saves. Use `:ReplayRender` to export it afterward.

Replay uses `nvim-notify` when available and falls back to `vim.notify`. The recording save notification shows the replay duration. The export save notification shows the output path, render time, and file size in bytes.

With `nvim-notify`, `:ReplayRender` opens a persistent notification and updates it with a frame progress bar. The same popup shows the save details or an error when the export ends. Older sidecar builds show the rendering status until the export ends.

Video export defaults to 1920 × 1080 at 60 fps. Set `opts = { render = { height = 1440 } }` for 2560 × 1440 output. `render.height` accepts 1080, 1440, or 2160 and takes precedence over `render.scale`. `render.scale = 2` also selects 3840 × 2160.

Use `.mp4` for H.264 or `.mkv` for lossless FFV1. Wait for the save notification before closing Neovim. Existing output files are protected.

The renderer prefers an installed monospace Nerd Font. Set `opts = { render = { font = "JetBrainsMono Nerd Font Mono" } }` to pick an installed family, or use an absolute path to a font file.

New recordings from Neovim's terminal UI capture the visible screen, including Blink completion menus and inline suggestions when they appear. Live screen capture needs Neovim's local RPC socket. Earlier recordings can still be exported using their saved editor state.

Keystrokes are disabled by default. Set `opts = { keystrokes = true }` to capture keystrokes in new recordings and show recorded keys in the bottom-right corner of exported videos. Rapid presses share one line, such as `d i w`. The box shows up to eight recent presses and clears after one second of inactivity. Keystroke capture pauses in embedded terminals and masked prompts.

Backspace and Enter use Nerd Font icons where available, with `⌫` and `⏎` as fallbacks. Space uses `␣`, Escape uses `⎋`, and Tab and Shift+Tab use `⇥` and `⇤`. Arrow keys use `← ↑ ↓ →`, and macOS modifiers use `⌃`, `⌥`, `⇧`, and `⌘`.

## Development

From the repository root, run `cargo test --locked --manifest-path renderer/Cargo.toml` for Rust and `make test` for Lua.
