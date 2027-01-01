# screenshot

Capture a region, pick windows across niri workspaces, or scroll a page into one PNG. `screenshot` saves the file and puts it on the clipboard, ready to paste or hand to a script.

[Install](#install) · [Shortcuts](#usage) · [Script examples](#passing-a-screenshot-to-a-script)

## Watch the demo

https://github.com/user-attachments/assets/3bedde7c-ea8b-4b16-bc54-4be2b99b7aef

[Download the MP4](https://github.com/xander-lin/screenshot-niri/releases/download/v0.2.4-niri/screenshot-demo.mp4) · 1:19 · English on-screen cues

Long screenshot **0:13** · Windows **0:36** · Paste **0:56** · Shell workflow **1:04**

## Quick start

Run `screenshot` from a terminal or bind it to a key in your compositor. The demo binds it to **PrtSc**.

| To capture | What to do |
|---|---|
| A region | Drag over the frozen desktop, then release to save and copy. |
| A screen | Press **S**, click a screen, then press **Enter**. Keys **1**–**9** capture a numbered screen immediately; **0** captures all screens. |
| Windows on niri | Press **W**, click the circle on each window, then press **Enter**. Use **↑** and **↓** to change workspaces while picking. |
| A scrolling page | Hold the mouse button after drawing the box, press **L**, release, then scroll. Press **Enter** to finish. You can also start with `screenshot --long`. |

Press **Esc** to cancel. Press **E** or **P** to request an editor or pinner from [your script](#passing-a-screenshot-to-a-script).

## Install

### Arch Linux

```bash
paru -S screenshot-niri
```

The [AUR package](https://aur.archlinux.org/packages/screenshot-niri) installs
one prebuilt binary: x86-64-v3 on supported CPUs, generic x86-64 on older CPUs,
or aarch64 on 64-bit ARM.

### Prebuilt binaries

[Download a release archive](https://github.com/xander-lin/screenshot-niri/releases/latest)
and extract `screenshot` into a directory on your `PATH`.

| Archive suffix | Use it on |
|---|---|
| `x86_64` | x86-64-v3 CPUs, such as Intel Haswell or AMD Excavator and later |
| `x86_64-generic` | Older 64-bit x86 CPUs, or when unsure which x86 build to choose |
| `aarch64` | 64-bit ARM |

### From source

```bash
cargo install --locked --git https://github.com/xander-lin/screenshot-niri.git --tag v0.2.4-niri
```

## Compositor compatibility

Region, screen and long screenshots require `wlr-screencopy` v3, `wlr-layer-shell`
and `wlr-data-control`. The program checks for these Wayland protocols at runtime.

The window picker requires **niri 26.12 or newer** for tiled window positions.
The default build uses niri IPC over `$NIRI_SOCKET`, Wayland foreign toplevels,
and image-copy capture to get each selected window.

Region, screen and scrolling captures follow the output's rotation and
reflection. If you rotate an output during a long capture, restart the capture.
See the [isolated orientation test](tools/test-output-transform/README.md).

## Usage

```
screenshot [OPTIONS] [PATH]
```

### Modes

| Flag | Mode | Description |
|------|------|-------------|
| _(default)_ | Normal | Drag to select a region, save, copy to clipboard |
| `--window` or **W** in normal mode | Window (niri) | Click the window badges; press Enter to capture the selected windows |
| `--niri-config PATH` | Window (niri) | Use this KDL file for window appearance, overriding `niri_config` |
| `--long` | Long/Scroll | Select a region, scroll to capture more, press Enter to finish |
| `--fps N` | — | Long-capture frame-rate cap in fps (default: 30, range: 1–240) |

**`L` promotes an in-progress selection to long mode.** If you start with a normal
screenshot and change your mind while dragging the box, press `L` before releasing
the mouse (or after pressing `C` to adjust the box); the selection becomes the
long-capture region and scrolling starts the capture.

### Output Path

The output path is resolved in this priority:

**1. Temporary (default)**
```bash
screenshot
# → $XDG_RUNTIME_DIR/screenshot-20250622-143052-123456789.png
#   or /tmp/screenshot-rust-{uid}/screenshot-20250622-143052-123456789.png
```
Saves to a temp location. The file is served to clipboard automatically.

**2. `--file` — Save to Pictures/Screenshots (with optional path)**
```bash
screenshot --file                      # → ~/Pictures/Screenshots/{timestamp}.png
screenshot --file /home/me/shots/      # → /home/me/shots/{timestamp}.png
screenshot --file /home/me/out.png     # → /home/me/out.png
screenshot --file --name capture       # → ~/Pictures/Screenshots/capture.png
```

**3. `-o` / `--output` — Exact output path**
```bash
screenshot -o /tmp/my-shot.png         # → /tmp/my-shot.png
screenshot --output /tmp/              # → /tmp/{timestamp}.png (trailing slash = dir)
```

**4. `--name` — Custom filename**
```bash
screenshot --name foo                  # → temp dir, named foo.png
screenshot --file --name bar           # → Pictures/Screenshots/bar.png
screenshot -o /tmp/ --name baz         # → /tmp/baz.png
```

**5. Positional PATH — same as `--file PATH`**
```bash
screenshot /home/me/shots/out.png      # → /home/me/shots/out.png
```

### Clipboard

| Flag | Clipboard content |
|------|-------------------|
| _(default)_ | `image/png` — paste directly into image apps, chat, etc. |
| `--url` | `file://` URI — paste as a file path |

Window mode reads individual windows directly into memory. Only the final image
or URI goes to the clipboard. If the Wayland window protocols are unavailable,
capture fails with an error. An optional compatibility build
(`--features window-ipc-capture`) uses niri's `ScreenshotWindow` command, which
also copies each intermediate PNG to the clipboard, even with `--url`.

### Passing a screenshot to a script

Press **E** to finish and request editing, or **P** to finish and request
pinning. Both keys save and copy the PNG as usual. Your script chooses which
program to launch. `screenshot` does not run an editor or pin images itself.

- **Region:** press **E** or **P** while dragging, before releasing the button.
  To adjust the box first, press **C** (Change) during the drag, then release,
  adjust and press **E** or **P**.
- **Screens:** press **S**, select at least one screen, then use **E** or **P**
  in place of Enter. Number keys still capture immediately.
- **Windows:** use **E** or **P** in place of Enter, including with no windows
  selected to capture the active window.
- **Long capture:** use **E** or **P** once scrolling capture has started.

After the PNG is ready and the clipboard provider has started, stdout contains
one result: `saved PATH` for ordinary capture, `e PATH` for editing or `p PATH`
for pinning, followed by a newline. Split only at the first space. Cancellation
and capture errors exit with a nonzero status and no result on stdout.

#### Combine capture, file-URI clipboard and a shell command

The English walkthrough uses this combination. Run it from the checkout with
`screenshot` on `PATH`:

```sh
sh tools/wayland-lab/workflow.sh --window --url -o "Reading notes.png" | tee result.txt
```

On niri, pick windows (or leave the active window as the default) and press **P**.
`Reading notes.png` is saved in the current directory and `tee` records
`p Reading notes.png`. `--url` puts an absolute `file://` URI on the clipboard
for apps that accept `text/uri-list`. Omit `--url` to paste the PNG itself into
an image editor, note or chat. `wl-paste --type text/uri-list` can inspect the URI;
it is only needed for inspection. Use `--long` in place of `--window` to do the
same with a scrolling capture. If you need the pipeline to report capture
failure or cancellation, use `set -o pipefail` in Bash, or check the capture's
exit status before piping its result to another command.

#### Open the result in another app

Set `SHOT_EDITOR` and/or `SHOT_PINNER` for the supplied wrapper. Each must name
one executable or launcher script. The wrapper passes the saved PNG path as
one quoted argument, then keeps the external command's output off stdout. For
example, `SHOT_EDITOR=xdg-open sh tools/wayland-lab/workflow.sh` opens the PNG in
your default image app when you press **E**. With no handler configured, the
wrapper still saves, copies and reports the result.

For a program that needs options, use a small launcher or dispatch directly:

```sh
#!/bin/sh
result=$(screenshot "$@") || exit $?
image=${result#* }
case "${result%% *}" in
    e) exec satty --filename "$image" ;;
    p) exec xdg-open "$image" ;;
esac
```

The **E** example needs [Satty](https://satty-org.github.io/Satty/usage/cli).
The **P** example opens a preview using the desktop's default PNG handler.
For an actual pin, replace that branch with a pinner that accepts a local file,
or launch a dedicated image viewer with a niri rule that opens its window
floating above tiled windows on the current workspace. The viewer or window
rule determines whether the preview stays above other windows.

### Configuration File

The app reads optional settings from `$XDG_CONFIG_HOME/screenshot/config` (default `~/.config/screenshot/config`) at launch. Use `key = value` lines and start comments with `#`. Unknown settings and invalid values are ignored. See the [example configuration](examples/screenshot.config) for all defaults.

```ini
# Long-capture frame-rate cap (used when --fps is not given; 1-240)
max_fps = 30
# Long-capture threads per image-processing pass, including the caller (1-4)
max_threads = 4
# Visible selection-border thickness in logical pixels (1-16)
border_width = 3
# Optional: niri appearance settings for the window picker
# niri_config = "../niri/work config.kdl"
# Example remaps: F2 opens or closes the window picker, Q requests pinning
shortcut.window_mode = F2
shortcut.pin = Q
```

`max_threads` caps the threads used by each stitching and preview pass, including the calling thread. Set it to `1` to run those passes serially. A lower cap can reduce concurrent CPU use at the cost of higher processing latency.

Shortcuts use physical US-QWERTY key positions, with case-insensitive names: `A`–`Z`, `0`–`9` (top row), `F1`–`F12`, `Esc`, `Enter`, `Space`, `KPEnter` (keypad Enter), and `Up`/`Down`/`Left`/`Right`. Name one key per action; modifiers do not distinguish shortcuts. Bindings apply while the screenshot UI receives keyboard input. Your compositor's launch shortcuts are separate.

| `shortcut.` action | Default | Where it applies |
|---|---|---|
| `cancel` | Esc | All modes |
| `confirm`, `edit`, `pin` | Enter, E, P | Confirm the current region or picker selection when available; `edit` and `pin` keep the existing `e PATH` / `p PATH` script outputs |
| `confirm_region`, `confirm_picker` | Space, KPEnter | Alternate confirmation for an adjusted region or long capture, and for the screen/window pickers, respectively |
| `adjust_region` | C | Adjust a region in normal or long capture |
| `screen_picker`, `window_mode` | S, W | Open the respective picker from normal capture; `window_mode` also returns from the window picker |
| `long_mode`, `toggle_cursor` | L, H | Promote a normal selection to long capture; toggle the cursor in normal capture |
| `screen_0` through `screen_9` | 0 through 9 | Capture all screens or one numbered screen in normal capture, including the screen picker |
| `up`, `down`, `left`, `right` | Arrow keys | Navigate windows or hint the long-capture scroll direction |
| `debug_canvas` | R | Toggle the stitched canvas view during long capture |

An action's last valid setting replaces its default key. If two actions use the same key, the conflicting actions return to their defaults. This also covers any new conflict created by restoring a default. To swap two keys, set both actions in the same file. The walkthroughs below show the default keys.

### Normal Screenshot

1. Run `screenshot` — all screens freeze and dim.
2. **Drag** with the left mouse button to select a region.
3. **Release** — the screenshot saves and is copied to clipboard.
4. Press **Esc** at any time to cancel.
5. The frozen preview and the saved screenshot use the cursor-free frame by default. Press **H** to show the cursor (toggle between the captured with-cursor and without-cursor frames). The live selection cursor stays visible.
6. Press **1**–**9** to capture that screen immediately or **0** to capture all screens. Press **S** to show numbered white circles, click to select or deselect whole screens, and press **Enter** to capture the selected screens in one image. Clicking replaces the number with a check mark; clicking again restores the number. The numeric shortcuts still capture immediately after **S**. Screen selection uses Wayland and does not require niri IPC.
7. Press **C** (Change) during the drag to adjust the selection. Drag an edge to resize the box or its interior to move it. Press **C** again or **Enter/Space** to save, or use **E/P** to [request editing or pinning](#passing-a-screenshot-to-a-script).
8. **Press `L` before releasing the mouse (or while in edit mode) to turn this box into a long/scroll capture.** The frozen screen is replaced by the live screen through the box, and the box becomes the region long capture follows; continue with the long/scroll steps below (scroll the content, hint the direction, press Enter to finish). A box that spans outputs is clamped to the screen the drag started on, because long capture is single-screen.

### Window Screenshot on niri

1. Run `screenshot` and press **W** to replace the frozen view with the live desktop. To start here without first freezing the screen, run `screenshot --window`.
2. Click the translucent white circle on a window. A black **W** means unselected; a black check mark means selected. Click again to deselect. Only the circles intercept mouse input. The circles size to the display and draw with smooth edges at the output's pixel density.
3. Use **Left/Right** to move between niri columns or monitors and **Up/Down** to change workspaces. The moving window's circle and click target disappear during a drag. Niri handles the focus outline until the move settles. Selections follow window IDs, so a check mark returns with its window. Circles are hidden in the overview.
4. Press **Enter** to capture the selected windows that are still open. If nothing is selected or every selected window has closed, **Enter** captures the current workspace's active window, if there is one. If a still-open selected window has no current placement, the capture fails instead of saving a partial collage. Windows in a column are stacked vertically; columns are joined horizontally; selected workspaces on the same monitor are stacked in workspace order. Multi-window collages trim low-opacity shadows around the reported window bodies. Across monitors, images use a shared pixel density. Unused space past a shorter window stays transparent.
5. Press **W** again to freeze the current desktop for normal capture, or **Esc** to cancel.

Niri reports positions but does not report animation progress. After a move,
the picker waits 350 ms for positions to settle before showing the affected
controls again. In a tabbed column, focus the desired tab to make its identity
unambiguous. A selected tab stays selected when hidden.

The picker reads niri's KDL colors, gradients, widths and corner radii to redraw
the active outline while the overlay receives keys. Translucent outlines over
other surfaces, shadows or unclipped clients can differ from niri's. When `clip-to-geometry` is
enabled and the window body is identifiable, the saved PNG uses the configured
nonzero corner radii with antialiasing. Square corners keep their original pixels.
Niri's Wayland window capture uses its screencast rendering path. Window-rule
opacity and popup bounds can differ from the `ScreenshotWindow` command.

#### Custom configurations and reloads

If niri uses a custom configuration, you can point the picker at the same file:

```sh
screenshot --window --niri-config "$HOME/.config/niri/work.kdl"
```

This works with `--window` or when entering the picker from normal capture.
The picker uses `--niri-config PATH` first, then `niri_config = PATH` from the
[configuration file](#configuration-file). A relative CLI path is relative to
the working directory; a relative `niri_config` path is relative to the
screenshot config file. The config file also accepts `~/` for the home directory
and optional double quotes around a path with spaces. These settings only tell
the picker where to read visual settings. If neither is set, it looks for the
running compositor's startup settings, the user configuration and
`/etc/niri/config.kdl`.
Niri 26.12 reports whether a reload succeeded but does not report the current
file path. If a script switches files with `load-config-file --path`, pass the
same path to `screenshot` when launching the picker.

The picker refreshes its appearance after a successful niri reload. If a reload
fails, it keeps the last usable appearance for this session. If an explicitly
configured path is unavailable, the picker does not select another file. With
no usable configuration the circles still work; the picker omits its focus
outline and leaves the original window corners intact.

### Long/Scroll Screenshot (`--long`)

1. Run `screenshot --long` — enter region selection.
2. **Drag** to select the capture area on a single output. If the box spans two outputs its border turns **red** as a warning; releasing there **discards the box** — as if nothing had been selected — so you can drag again on one output. Back on a single output the border turns white again.
3. The overlay dims except for the selected region. Capture is inset one logical pixel where the box is large enough. The closed border remains visible while selecting, resizing, and moving. Capture pauses during dragging; any unfinished frame exposed to a moved/resized border is discarded before stitching.
4. **Scroll** the content within the selected region.
   The selection border is always drawn above the stitched preview, with the same appearance before and after selection.
5. Press **↑** / **↓** / **←** / **→** to hint the scroll direction for better stitching. The hint can change mid-session: a **serpentine** path — right, down, left, down — stitches into one image, as long as consecutive frames still overlap. Each turn is matched against what is already on the canvas, so a wide page can be walked column by column.

   The hint's job is to name the direction, not to pin the axis: the stitcher follows the step it last verified and falls back to the other axis only when that step cannot be placed. A horizontal step needs a horizontal hint (←/→) — nothing in the frame says which side it moved to, so a sideways move under a vertical hint is refused rather than guessed.
6. Press **C** during capture to enter selection-box **editing mode** and **C** again to resume scrolling. Drag the box edges to resize it or the interior to move it. Wheel events are blocked while editing. A drag that would take the box across two outputs turns the border **red**; releasing it **undoes that drag** — the box returns to where it was and nothing is captured from the invalid position. Resizing is stitched at the exact edited position, which enables:
   - capturing content that is narrower on top and wider on the bottom (T-shaped captures),
   - scrolling vertically first and horizontally afterwards (L-shaped captures, hint with **←** / **→**),
   - extending the bottom edge after scrolling so static content (headers/footers that repeat while scrolling and would break stitching) is captured once, perfectly attached below.
   You can change width repeatedly (wide → narrow → wide). Previously captured pixels are preserved. Rows captured only at the narrower width retain transparent side notches unless you revisit and capture those missing areas; widening fills newly captured strips in the current viewport.
7. **Sticky page chrome is not compensated.** A pinned nav bar, frozen table header, or fixed footer inside the box does not scroll with the page, so it cannot be matched consistently. The stitcher does not detect or crop it. Use **C** to shrink the box past these strips before scrolling.
8. Press **Enter** or **Space** to finish — the tool stitches all frames and saves.
9. Press **Esc** to cancel.
10. Long screenshots always use cursor-free capture frames; **H** applies only to normal screenshots. Long capture is capped at 30 fps by default (`--fps` or the config file's `max_fps` to change); frames are damage-driven, so slower machines and static content naturally capture less often.
11. Press **R** to see what the stitcher built: the box switches from the real screen to the **stitched canvas** at the current scroll position (the border turns amber), so a wrong placement is visible where it happens. Capture pauses while the view is up — nothing is photographed with our own drawing inside the box — and the box returns to the real screen on **R** again, on any other key, or on a click. The view shows the canvas as of the last captured frame; if the page moved on its own in the meantime, leave and re-enter.
12. **If the border turns red, the stitcher refused the current frame.** This happens when content jumped too far to be matched (a fast fling, Page Down, a tab switch): rather than guessing and producing a silently misaligned image, it keeps the last verified position and tells you. Scroll back until the red content overlaps what you already captured and the border returns to white by itself — nothing is lost. While the border is red, capture drops to 5 fps to save CPU; it returns to full rate immediately after a successful placement. A single frame that cannot be placed does not turn the border red: the stitcher only reports a failure after five refusals in a row (about 170 ms at 30 fps), so an isolated ambiguous frame never makes the border flicker.

> **Tip**: Keep at least half the previous view on screen when scrolling across a wide page or through a pattern distinguished only by colour. A unique, unchanged overlap can be matched exactly, even when the colours look identical in grayscale. Redraws and repeated patterns can still require the edge matcher. See [how placement works](docs/mechanism.md#6-stitching).

### Examples

```bash
# Quick screenshot, paste anywhere
screenshot

# Save to screenshots folder with timestamp
screenshot --file

# Long screenshot of a web page or terminal
screenshot --long --file --name scroll-capture

# Specific path, custom name
screenshot -o ~/shots/bug-report.png

# Paste as file path instead of image
screenshot --url --file --name receipt
```

## Build from Source

```bash
git clone https://github.com/xander-lin/screenshot-niri.git
cd screenshot-niri
cargo build --release
# binary: target/release/screenshot
```

Requires Rust 1.88+ (declared as `rust-version` in `Cargo.toml`).

### Live testing and demo recording

The [Wayland lab](tools/wayland-lab/README.md) checks the real UI in an isolated
niri session. It has a 4K pixel regression fixture and an English 1080p
walkthrough recorded on Chromium, Zed and Kitty. The walkthrough uses orange
input cues and shows the capture process's measured CPU and RAM. It keeps an
RGB FFV1 master and encodes an H.265 Main 10 MP4 with libx265.

### Measuring long capture

```sh
cargo build --release --locked --bin stitch-bench
target/release/stitch-bench --synthetic 1280x720x60 --overlay 1920x1080 --warmup 1 --runs 3
uv run --no-project python tools/bench-compare.py target/release/stitch-bench --threads 1 2 3 4 -- --synthetic 1280x720x60 --overlay 1920x1080
```

The second command measures stitching and preview rendering in memory. The
last command compares thread limits across repeated runs and checks each
frame's outcome and displacement. The benchmark reads CPU package energy when
Linux powercap permits it. `--perf-energy` requests a separate `perf` collector;
`--sudo-perf-energy` explicitly authorizes only that collector via `sudo -n`.
Run the benchmark itself as a regular user. See [performance testing](docs/performance.md)
for recording inputs, frame pacing and interpreting the results.
