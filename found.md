# found.md — Project Memory & Lessons Learned

Durable, verified project memory plus actionable lessons. Code is authoritative over docs.

Lesson entry format: **Context**, **Root cause**, **Correction**, **Prevention**. Record only verified incidents; never fabricate.

---

## Project Context

`screenshot-rs-rebuild` is a Wayland screenshot tool (binary `screenshot`), originally developed against niri's wlroots protocols. It supports region and screen capture, long/scroll capture, and window capture on niri 26.12+ (`W` or `--window`, IPC layout, Wayland toplevel images).

- **No compositor gate**: the launcher no longer checks `NIRI_SOCKET` or `XDG_CURRENT_DESKTOP`. It attempts the Wayland protocols and leaves compositor compatibility to user testing. Out of scope: X11, focus-grab extensions, diagnostics bins, sticky-header/footer compensation (a selection containing them is a user error; `C` mode is the sanctioned way to exclude them).
- **Modules**: `cli` parses args and resolves output paths. `app` orchestrates capture → selection → composite → write → clipboard (no preflight; the overlays close at confirmation, before any save work — the PNG encode runs on a joined background thread while the clipboard is armed in parallel, `Compression::Fast` + `Filter::Sub`). `wayland::screencopy` freezes outputs and drives the persistent long-capture session. `wayland::selection` renders the layer-shell overlay and collects geometry. `geometry` maps logical selections to per-output regions. `image` composites and writes PNG. `stitch` places frames with the edge matcher and exact translation checks; the UI thread runs it in order after receiving frames from the capture worker. `clipboard` serves `image/png` or file URI via `wlr-data-control`.
- **Config** (`$XDG_CONFIG_HOME/screenshot/config`, default `~/.config/screenshot/config`): `max_fps` (long-capture cap, default 30, range 1–240), `max_threads` (per image pass, 1–4 including the caller), `border_width` (1–16), physical `shortcut.ACTION` bindings and `niri_config`. CLI overrides apply first. The frame-rate cap is a ceiling over damage-driven pull capture.
- **Long capture**: `--long` selects one output, captures continuously, and stitches on Enter/Space. `C` toggles edit mode (per-edge resize, interior move) which blocks wheel scroll; region-changed frames are placed at the deterministic offset-implied position, growing ragged T/L/arch canvases whose uncovered extents stay transparent. Capture pauses during edge drags. In all modes `E` and `P` confirm with an edit or pin request. The caller receives one stdout result after success: `saved PATH`, `e PATH` or `p PATH`.
- **Memory model**: per output, two full-resolution overlay buffers. One-shot capture reads the shared file directly; the long capture session reuses a mapped buffer. A sparse cursor patch is capped at half a frame or 1 MiB; larger changes retain the original cursor frame. Confirmation transfers only selected outputs and the PNG writer converts their final pixels in place.
- **Clipboard provider**: the lingering post-screenshot `screenshot` process is the detached `--clipboard-provider`; Wayland requires the data source to stay alive to serve pastes. Expected, not a leak.

---

## Lessons Learned

### 2027-01-01：选窗后关闭窗口，旧 ID 让整个截图失败

- **复现**：在隔离 niri 中勾选两窗，关闭其中一窗再按 Enter，旧版报告该 ID 无有效位置，既没有 PNG，也没有成功结果。
- **修正与预防**：确认时以 niri 的完整窗口列表移除关闭的 ID，再按仍打开的选窗生成拼图。没有剩余选窗时沿用活动窗口回退；仍打开但无有效位置的窗口继续拒绝。4K 回归台覆盖保留另一选窗、回退活动窗口和工作区已空三种情况。

### 2027-01-01：外部编辑器的输出混入截图脚本结果

- **复现**：旧 `workflow.sh` 把动作和路径写到 stdout 后直接 `exec` 外部命令；只要编辑器也写一行，`tee` 就记录两行，无法作为单条截图结果读取。
- **修正与预防**：让子命令的 stdout 转到 stderr，继续用一个带引号的参数传入 PNG 路径。录制台用真实截图和会主动输出的外部命令检查 `E`、`P` 仍只写一行，且取消时不会运行命令。

### 2027-01-01：带章节的 MP4 会有独立的章节数据轨

- **复现与修正**：1080p 成片带章节时，FFprobe 报出 HEVC 视频和 `bin_data`，按流总数验收会误拒。验证改为仅忽略数据轨，仍要求唯一视频、无音频和正确的图像规格。用带章节的短片和正式成片分别验证。

### 2027-01-01：浏览器的滚轮位移不能从输入参数推算

- **复现**：自动演示中，虚拟指针发出的 `wheel 42` 首步在 Chromium 页面实际移动了 504 像素。固定乘上滚轮参数算长图高度，既会误报，也无法发现浏览器丢掉末帧。
- **修正与预防**：保留真实滚轮事件；用隔离浏览器的 `scrollY` 独立核对首步及总位移，避免步长超过重叠区。按 screencopy 请求与反馈推进，验证改框后的 PNG 高度和透明边缘。

### 2027-01-01：嵌套 niri 的 4K 尺寸更新后，X11 指针仍可能按旧尺寸裁断

- **复现**：将 niri 的 X11 窗口由默认 1280×800 改为 3840×2160，输出和选区图层都确认是 4K，但 XTEST 和 `XWarpPointer` 把应到达 x=2256 的拖拽压在 x=1279。若只验证 PNG 存在，仍会误判录制成功。
- **修正**：隔离录制台等待 niri IPC 确认 4K，再用 compositor 的虚拟指针按 4K 逻辑范围定位，按键仍走嵌套 X11。框选与长图同时核对 Wayland 记录的拖拽端点和最终 PNG 像素。具体裁断发生在哪一层尚未确认。

### 2027-01-01：固定 30 fps 的文件不代表实时录制采到了 30 fps

- **复现**：4K 框选用实时 X11 采集加 RGB FFV1，文件显示 30 fps，255 帧中却有 186 帧是编码器补帧。对录制施加负载后，按固定间隔推进的长图也曾漏掉最后 60 行；输出其余像素完全正确。
- **修正与预防**：演示逐步读取真实 X11 窗口，每个拖动位置有对应采样，静止停顿才重复。长图脚本等待 screencopy 请求与反馈才推进，最终核对整张 PNG。核对真实素材包数与计划帧数，不把演示播放速度当作应用性能数据。

### 2027-01-01：H.265 只带 BT.709 矩阵，未带传递函数和原色

- **复现与修正**：FFmpeg 9.1 的这条 RGB → libx265 路径即使传了 `-color_trc` 和 `-color_primaries`，成片的两个字段仍是 `unknown`。在写 MP4 前由 `hevc_metadata` 明确写入 BT.709 四项信息，并让 FFprobe 验证；已编码的文件可直接改码流元数据，不重压像素。

### 2027-01-01：忽略 `wl_output.transform` 导致全屏和长图倒置、普通框选截错位置

- **复现**：隔离的 Xvfb + niri 26.12 嵌套输出报告 `Flipped180`，所有 screencopy 帧的 `flags=0`。旧版全屏和长图上下翻转；在高 800 的屏幕上，从 y=93 开始框选 261 像素，截到的却是从 y=446 开始的内容，且倒置。niri 的 winit 后端强制使用此变换，不能靠用户配置推测实际方向。
- **原因与修正**：原来只处理 `YInvert`，丢弃了 `wl_output.geometry`。原生缓冲行序和输出方向是两个独立变换。按输出 ID 在冻结和持续读取时统一纠正，先处理原始行序，再映射到桌面像素。请求区域仍是输出局部逻辑坐标，SHM 缓冲复用仍看原生尺寸。会话中方向改变时停止采集，避免把两套坐标拼在一起。
- **回归要求**：`tools/test-output-transform/verify.sh` 用非对称已知图案、宿主实际画面和独立截图交叉验证。旧版三项都失败；修复后全屏 1280×800、选区 339×261、滚动 188 px 后的 337×447 长图逐像素相同。单测覆盖八种方向、正反行序、带填充的两种格式以及输出隔离。实体旋转输出仍需单独确认。

### 2027-01-01：离线基准漏算预览工作，也会统计自己的分配

- **核对**：`stitch-bench` 用 `x=0` 和帧尺寸裁预览，随即拿回这张图；程序则从两个轴的当前位置按输出边距裁剪，显示一张时只能复用上一张。横向滚动和有大块屏外延伸的选区测的是不同的像素范围。基准还在读取分配计数前向报告向量追加数据，并在预览前清零，所以报告的单帧峰值可能包含报告扩容，也可能只取两个阶段中较大者。
- **回归要求**：共用程序的快照构造，模拟显示中的快照和可复用的缓冲；分配计数覆盖一整帧，汇总和报告都在计数区间外。注明输出几何和计时边界。

### 2027-01-01：选窗时配置热重载使预览和导出采用两份外观

- **复现**：在 niri 26.12 嵌套会话里，原配置红框直角，选窗时成功重载为青框、22 px 圆角。旧版仍显示红框，导出的左上角却已透明。另一次让 niri 拒绝一份语法可解析、选项无效的配置，新开选窗时截图工具画出了默认浅蓝框。
- **原因**：进入 `W` 时读取一次，保存时又读取磁盘；中间忽略了 `ConfigLoaded`。仅能解析 KDL 语法无法证明 niri 接受了配置。
- **修正与回归**：显示和导出共享会话内最后一次成功载入的外观。嵌套 niri 实测成功后变青，失败后仍为青色且 PNG 角落透明。初始失败时保留圆圈，禁用代画和额外裁角。覆盖符号链接原子替换、缺失 include、`--niri-config` 指定路径。IPC 不报告动态切换后的路径，需要调用脚本传入。

### 2027-01-01：运行中从缩放输出切回 1× 触发协议错误

- **复现与原因**：在嵌套 niri 上依次切换 1.5×、2×、1×，原有全屏选窗路径最后报 `wp_viewport` 的 `bad_value`。`set_destination(0, 0)` 不能撤销缩放。按 viewporter 协议，清除目标尺寸必须使用 `(-1, -1)`。
- **修正与回归**：全屏后端使用 `(-1, -1)`，小型子表面的父面始终设置实际逻辑尺寸。两种后端都在运行中切换 1.5× → 2× → 1× → 1.25× → 1×，逐次核对背景、圆圈和点击/取消结果。

### 2027-01-01：子表面换帧后把 Wayland 的临时无事件误判成断连

- **复现**：紧凑绘制初版的单测通过，但在官方 niri 26.12 中，点选后经常以 `Resource temporarily unavailable` 退出。协议日志中最后只有 `wl_buffer.release` 和 `wl_display.delete_id`。
- **原因**：`poll` 可读表示有协议消息，后端可能在内部消耗全部消息，未派发到 UI 时 `read()` 仍可能返回 `WouldBlock`。
- **修正与预防**：`dispatch_poll` 对该临时状态继续处理事件，写端拥塞时监听可写；真正的断连仍要返回错误。用仅发送 `delete_id` 再关闭的测试连接及嵌套 niri 连续点选验证。

### 2027-01-01：分数缩放时独立圆圈与全屏绘制差一个像素

- **复现与原因**：嵌套 niri 26.12 的 1.25× 测试中，独立圆圈的边缘和字形与原图有差异。原绘制器向下取整逻辑边，子表面位置在合成时四舍五入。
- **修正与预防**：保持鼠标区域，必要时给小缓冲的起点补透明边，将圆圈画在原先的像素位置。1×、1.25×、1.5×、2× 的未选和选中图像均与全屏对照逐像素一致。

### 2027-01-01：窗口点选可能截到另一扇窗口

- **复现**：官方 niri 26.12，红、绿两窗放在同一标签列，当前显示绿色。两个圆圈都画在绿色窗口上，点最上方的圆圈得到红色 PNG。另一次在两个独立列中从右窗按 `Left`、`Enter`，分两次分发得到左窗，同批分发得到右窗。
- **原因**：niri 给隐藏标签也报告位置；`badges` 按 ID 排序后将重叠圆圈向下挪，用户看不到圆圈对应的窗口。键盘路径只存一个 `window_navigation`，`run_window_picker` 先处理确认，直接跳过了待执行的导航。
- **修正与回归**：同一平铺列内报告相同纵坐标的标签，只显示已知的活动标签。按顺序处理导航和确认。嵌套 niri 验证绿色标签页只显示一个圆圈、点选得到绿色；同批 `Left`、`P` 得到左窗。确认时先核对仍打开的选窗能否排版；窗口关闭的回退规则见上方对应教训。

### 2027-01-01：缩放输出上直接启动窗口模式会被暗色遮罩覆盖

- **复现**：官方 niri 26.12 嵌套输出 1280×800，1.5× 和 2× 的 `--window` 首屏均变暗、圆圈不可见，点击圆圈位置又能正常选中并恢复显示。普通模式按 `W` 和 1× 直启均正常。
- **原因**：`preferred_scale` 调用 `queue_render(state, true)`，`render_scoped` 的全量分支绕过窗口绘制，提交长截图的暗色底图。鼠标输入区仍按窗口圆圈设置。
- **修正与回归**：先按交互模式选择绘制路径，再处理重绘范围。重测 1.5× 和 2× 直启，第一次输入前圆圈可见且背景 RGB 仍为 `(64,64,64)`。

### 2027-01-01：初次长截图在静止桌面上可能没有帧

- **复现与原因**：嵌套 niri 26.12 的静止 3840×2160 桌面上，框选后不再触发画面变化就确认，旧版返回 `long capture produced no frames`。工作线程第一次请求也使用了 `copy_with_damage`，没有新损坏区域时一直等到取消。
- **修正与回归**：UI 仅在已有同一抓取区域的有效帧时请求等待损坏，初次及区域改变时直接 `copy`。保留原先的干净区域握手、失效检查和限帧。静止测试输出 3719×2079 PNG。

### 2027-01-01：原生逐窗截图会把每个窗口写入剪贴板历史

- **复现与原因**：在隔离会话监听 `image/png`，两窗 `--url` 在文件地址之前发布了两张 PNG。`ScreenshotWindow` 的写盘和通知参数均不控制 niri 的剪贴板写入。
- **修正与回归**：默认按十进制窗口 ID 通过 Wayland 直接取帧，仅发布最终结果。复测 `--url` 期间中间 PNG 为零，再用普通图像截图验证监听器有效。跨工作区红绿窗口按预期上下排列。IPC 对照构建保留原生副作用，运行时不可自动回退。

### The transparent window picker made the native focus ring look inactive

- **Context and cause**: The layer-shell surface needs keyboard focus for confirmation. Niri's `refresh_layout` uses a separate inactive appearance for this focus state; a smaller transparent surface would still take keyboard focus.
- **Correction**: Read niri's existing appearance config and redraw the visible active outline for the IPC workspace's active window. The same config provides the radius for PNGs when native window capture omits `clip-to-geometry`.
- **Prevention**: Compare pixels with the native outline on the official compositor, and check that empty confirmation resolves the workspace's active window even while the layer has keyboard focus.

### Window screenshots: cross-monitor seams and jagged badges

- **Context**: On live use the window collage did not align across monitors, and the round selection controls appeared too coarse.
- **Root cause**: Cross-monitor composition grouped outputs by exact `x`, then joined groups at native size and aligned only their origins. Different dimensions left part of the join uncovered; staggered vertical displays could be placed side by side. The badge was capped at 36 logical pixels and drew hard-edged paths.
- **Correction**: Choose seams from the actual output rectangles. Size badges to the display and rasterize antialiased paths directly in buffer pixels.
- **Follow-up**: Fitting each group to the tallest raw PNG fixed alignment of the PNG bounds but changed the content scale. In the reported 2973×1112 collage one PNG had a 954×1072 body plus 20px of shadow on all sides (outer max alpha 38, inner max 255), so the other screen's windows were enlarged to 1112px high. On cross-output joins trim low-opacity padding using the IPC window body size, and scale by the output density alone. Real size differences can leave transparent space beyond the shared edge; do not fill it by scaling a neighbour.
- **Prevention**: Assert seam pixels on both axes, include staggered outputs, mixed densities and an equal-size window with a shadow. Check intermediate badge edge coverage at low and high pixel sizes.

### 1. Documentation drift: project docs claimed long mode was unsupported while code implemented it

- **Context**: Project docs still described long screenshots as "out of scope"/"test-only" while `src/app.rs`, `src/cli.rs`, and `src/stitch/` implemented them (commits `b289606`..`a8eb251`). A separate module-contract file (`src/CONTRACT.md`) also drifted.
- **Root cause**: Docs were not updated in the same changes that landed the work.
- **Correction**: Updated the stale scope/relationship claims. Module boundaries now live as a concise "Module Contracts" section in `AGENTS.md` (the standalone file was later removed).
- **Prevention**: Treat code as source of truth; verify with `grep`/`read` before citing docs. Update `AGENTS.md` and this file in the same commit as behavior changes.

### 2. Profiling artifacts were committed to the repository

- **Context**: `perf.data`/`perf.data.old` were committed during performance work before a `.gitignore` rule existed.
- **Prevention**: Write profiling/temp artifacts outside the repo (e.g. `/tmp/opencode`) or add ignore rules first; review `git status` before committing.

### 3. Removed an "unused" pub method that lib tests still used

- **Context**: `RawStitcher::push_frame_views` looked dead from bin-target warnings but was called by two lib tests.
- **Root cause**: Judging API liveness from bin-target warnings without checking `#[cfg(test)]` users.
- **Correction**: Restored it behind `#[cfg_attr(not(test), allow(dead_code))]`.
- **Prevention**: Before removing anything flagged dead, grep the whole crate including test modules; prefer the cfg-attr allow for test-only public API.

### 4. Path-wide `git checkout -- src/` destroyed uncommitted work

- **Context**: Mutation testing reverted with `git checkout -- src/...` while new tests/features were uncommitted; the revert wiped them twice.
- **Root cause**: Mutation experiments shared the tree with uncommitted work; the revert path was wider than the mutation and no `git status` preceded it.
- **Prevention**: Commit **before** every mutation experiment. Revert only after `git status --short` confirms the tree is clean apart from the mutation; never chain the revert with `;`.

### 5. Capture region and overlay geometry raced across threads (white borders)

- **Context**: Stitched captures could contain a spurious white box at a stitch seam. The worker read its region before `PrepareCapture` while the UI thread rendered from whatever rectangle it had at dispatch; edit drags changed it in between.
- **Root cause**: One fact ("what region is captured now") was owned by two threads with no same-source handshake; `prepare_capture_clean` ignored whether its render committed.
- **Correction**: The ack carries the region derived from the same rectangle as the clean render; the worker never trusts a local snapshot.
- **Prevention**: Derive both sides from one decision point via the handshake. Verify asynchronous clean-up actually happened. Pixel-scan visual artifacts before hypothesizing.

### 6. Capture exclusion ended before the asynchronous frame completed

- **Context**: The earlier fix cleared its exclusion on mouse release and accepted any output's redraw as capture-ready; it also reread mutable selection for the ack.
- **Root cause**: A commit/flush was treated as capture completion; damage waits have no fixed deadline, and monitor identity was missing.
- **Correction**: Retain the exact prepared rectangle until the worker delivers its frame; commit on the selected output, roundtrip before acking, and return the saved rectangle. Damage waits poll cancellation so shutdown never hangs.
- **Prevention**: Treat flush, commit, and frame completion as separate events. Validate readiness for the actual target output; never infer timing guarantees from expected frame rates.

### 7. Output scale was used for both protocol geometry and overlay buffers

- **Context**: Long capture reused pixel-space crop rectangles as `capture_output_region` args, and overlay holes multiplied logical positions by `wl_output.scale` despite logical-sized buffers at surface scale 1.
- **Root cause**: A shared rectangle type obscured coordinate units.
- **Correction**: Long requests use output-local logical units; stitch offsets use returned-frame pixels; overlay holes map through actual buffer dimensions.
- **Prevention**: Trace units through allocation, surface scale, protocol request, returned buffer, preview, and stitching. Test logical-sized and scaled buffers on offset outputs and degenerate sizes; do not weaken existing assertions.

### 8. Packaging from the project root removed the source directory

- **Context**: `makepkg --cleanbuild` ran from the project root with an upstream-fetching PKGBUILD and treated `src/` as disposable build output.
- **Root cause**: Shell working directories were not matched to each operation.
- **Correction**: Restored `src/` from a pre-build archive and verified against staged content; built the intended archive in an isolated directory.
- **Prevention**: Package only in an isolated directory with an explicit working directory; inspect PKGBUILD and check the reported version before installing. Never `makepkg clean/cleanbuild` from a Rust project root containing `src/`.

### 9. Cached selection borders were overpainted by the stitched preview

- **Context**: The live base cache included the border and the preview was drawn over it; a separate input redraw path omitted the preview.
- **Root cause**: Final visual layers were mixed into a background cache, and multiple live render paths behaved differently.
- **Correction**: Cache only dim mask and hole; composite preview then border on every live redraw; reuse one live renderer.
- **Prevention**: Test final composed pixels, including all four border edges and cache reuse with changing color/thickness/visibility. Keep capture-exclusion tests on the same foreground compositor.

### 10. Border strips omitted corners and frozen/live borders disagreed

- **Context**: Live border strips stopped at side extents (blank corners), frozen selection used an unrelated inside-border rule, and edit visibility was suppressed to keep captures clean.
- **Root cause**: Multiple border definitions and hiding the UI instead of rejecting invalid asynchronous frames.
- **Correction**: One outside-ring predicate defines frozen and live borders (corners included); dirty damage includes the ring; edit borders follow the current rectangle continuously with sticky pending-frame invalidation on geometry change.
- **Prevention**: Compare frozen/live border masks pixel-for-pixel for widths 1–16; verify partial redraw equals full redraw after movement; test move-away-and-back invalidation.

### 11. Widening did not fill previously uncaptured canvas strips

- **Context**: Canvas writes excluded the whole old bounding rectangle (including transparent side strips), and new offset rows unioned coverage with the empty `(0,0)` sentinel, making missing strips opaque.
- **Root cause**: Canvas bounds were treated as captured coverage; empty coverage was treated as a real interval at x=0.
- **Correction**: Preserve actual covered row intervals and copy newly captured strips inside the old bounds; initialize empty rows from the frame extent; export empty rows transparent.
- **Prevention**: Run a textured wide → narrow → scroll → wide sequence asserting every pixel and alpha, then repeat resizing. Recaptured strips must contain pixels; uncaptured strips must stay transparent.

### 12. Cited upstream default values from memory, which inverted a problem's root cause

- **Context**: While diagnosing Hyprland screenshot/cursor behavior, an assertion was made that `cursor:hide_on_key_press` defaults to enabled and therefore the launch hotkey hides the cursor, attributing the "requested cursor frame has no cursor" problem to default behavior. Checking the release source (`src/config/values/ConfigValues.cpp`, v0.56.2) showed `hide_on_key_press` defaults to `false`, `inactive_timeout` to `0` (never), and `invisible` to `false` — with defaults, the cursor is not hidden at all.
- **Root cause**: Upstream default values and behaviors were quoted from memory/wiki impressions instead of being verified against the actual source of the pinned version.
- **Correction**: Re-read the release source option table line by line; re-scoped that problem to "requires the user to have enabled a hide-related option", and documented the corrected attribution.
- **Prevention**: Any assertion about an external dependency's behavior (default values, version, exact semantics) MUST cite a source file + line, or an official record. Mark unverified claims explicitly as unverified and never use them as a premise for reasoning or fixes.

### 13. 长截图死锁：全输出捆绑的渲染欠账在多输出下结构性无法清账（客户端缺陷，已修复）

- **Context**: 双输出机器上 `--long` 每次报 "long capture produced no frames"，且滚完干等几分钟也永不恢复；同源码单输出机器正常、v0.1.0 双输出正常。排查手段：多轮 trace 日志（prepare 门槛、commit/release 两端对账、pending_render 状态）+ 独立压力客户端（`/tmp/opencode/wl-stress`）建立健康基线做差分。
- **已证事实**: ① Smithay 在 commit 处理时即时发送 `wl_buffer.release`（`InnerBuffer::drop`），niri 无辜；② 压力客户端：2 画布 + 60fps 无条件提交 + 相同内容 + 双输出各一 surface（728 提交/727 归还）完全不饿——提交节奏、缓冲数量、内容去重、输出数量均非独立诱因；③ 被选中输出的拖拽结束瞬间存在"全部画布已提交、release 在途"的正常瞬态（每次运行 long-start 均为选中输出 available=0）；④ 卡死期间 release 仍在持续到达（单次会话 15046 次），但可用画布恒为 0——深度日志抓到乒乓闭环：`pending_render=Some(false)` 永久滞留，每次 release 触发 `flush_pending_render` 立即重提交刚释放的画布（内容与屏幕相同的无效提交），`committed=1/2 -> pending=Some` 无限重复。
- **Root cause**: 渲染欠账的清账条件写死为"单次 flush 内提交全部 overlay"（`committed >= overlays.len()`），而欠账的触发只需一次部分提交（拖拽期间另一输出的画布恰在 niri 手里，双输出下常态）。两者复合：`Some` 一旦记上，清账在乒乓下结构性不可满足 → prepare 永远抢不到画布 → 永久死锁（干等也不恢复，用户观察正确）。单输出机器 `len=1`，任何成功渲染都满足清账 → 缺陷结构性不可见。8176f0e 砍缓冲 3→2 只是加重了瞬态频率，不是根因；此前"提交节奏/缓冲余量/niri 不归还"三个归因均被实验逐一推翻。
- **Correction**: ① commit-on-change：buffer 已显示当前 rect+preview seq 则跳过提交、计入"已满足"，prepare 直接 ack——采集与提交/release 彻底解耦；② 渲染范围限定（`UiState::render_scope`）：长截图转换起渲染与欠账只统计选中输出的 overlay，"长截图=单屏"成为结构事实而非补丁，乒乓断粮；③ 缓冲恢复 3 块（吸收提交突发）；移除误加的"饥饿重建画布"兜底（实测不必要）；`flush()` EAGAIN 不再致命。
- **Prevention**: 记账单位必须与资源所有权一致——画布按输出独立周转，欠账就不得捆绑全部输出做 all-or-nothing 清账；"部分提交"产生的债务必须有可达成的清账条件；用最小压力客户端建立健康基线，再逐项逼近应用模式做差分定位；release 接收与 commit 发送两端同时打点对账，不要单边推断。

### 14. 拼接器与 DMS 对比：NoMatch 推进参考帧造成静默错位

- **Context**：按用户要求对比 DMS（DankMaterialShell v1.6.3）`dms screenshot scroll` 的拼接器。用同一份 1920×1080 像素语料分别驱动 DMS 原始 `stitch.go`（Go 复现，`/tmp/opencode/dms-sim`）与本实现，得到性能与鲁棒性数据；完整报告见 `docs/dms-stitch-comparison.md`。
- **已证事实**：① 1080p 同语料顺序采集（画布长到 12360 行）：DMS 平均 1.10 ms/帧，本实现 87.0 ms/帧；回访批 DMS 1.36 ms，本实现 1777 ms（最差 4215 ms）；本实现单帧 NoMatch 在 12k 行画布上 1.0–1.5 s。perf 归因为逐行 RGB 比较（`rgb_row_average_difference` + `CanvasScoreCache::score`）。② 200 行帧序列 `0,40,80,400,440,480`：400 帧 NoMatch 后，440 帧的 `delta_y=40` 被叠加到**未推进的** `viewport_rect`（仍对应页面 80）上，画布只增 80 行，行映射从页面 280 直接跳到 600——静默丢 320 行。③ 顶部粘性 chrome 扫描：≤10% 正常，12% 起退化，13.9% 起本实现 0/9 卡死，DMS 到 18.5% 仍 9/9；底部 chrome 结论相反（本实现 ≤8% 正确，DMS 4% 起就开始失败）。④ `FixedBandDetector` 只产出 trace，检测到的 `stable` 从未写回 `active_crop`（`src/stitch.rs:645-654`），运行时的"固定页眉页脚检测"名存实亡。⑤ 本实现画布无字节/行上限（DMS 为 256 MiB / 30000 行），1920×12360 画布 RGB 71.2 MiB；预览转换实测 1024×12000 为 36.9→49.2 MiB、13.8 ms/帧，按同公式 1920×12360 约 71→95 MiB、26–28 ms/帧（**[推断]**，未在 1080p 上直接计时）。
- **Root cause**：`push_frame_sources` 在返回 `NoMatch` 前更新 `previous_compose_frame` / `previous_perceptual_frame`（`src/stitch.rs:744-747`），但 `viewport_rect` 保持旧值；随后 `try_apply_match` 用 `translate_viewport_rect(previous_rect, match_info)`（`:844`）把"相对失败帧"的位移当作"相对上一有效视口"使用。参考帧与锚点在语义上分离，却没有对应标记。
- **产品决定（2026-10-17）**：粘性页眉/页脚的补偿是**用户选区错误**，不是拼接器职责。已写入 `AGENTS.md` 的 Out of scope 与 `stitch` 模块契约：拼接器不检测、不裁剪、不兜底；E 模式是排他手段。因此事实③**不是缺陷、不排期**，DMS 的 `matchIgnores` 忽略带**不借鉴**（它的活动行概念可以借鉴）。
- **Correction**：仅记录结论与优先级，本次未改代码。建议顺序：①把 `NoMatch` 后的相对位移判定改为需要重新与画布对齐（或同时推进 `viewport_rect` 并标记未验证锚点）；②加画布上限并在满额时停采但保留预览；③引入显式 seam/Unanchored 语义；④匹配前置走行签名缓存、预览增量转换；⑤清理 `FixedBands` 的名实不符（标注为未接线的诊断代码，或删除生产侧调用）。
- **Prevention**："参考帧基线"和"画布锚点"是两个独立事实，任何一方推进都必须让另一方保持一致，或显式标记为"未验证"。外部实现对比不得只读源码下结论：DMS 的"均值 + 活动行 + 上下忽略带"与我们的"逐行阈值"在页眉/页脚上会得出**相反**的鲁棒性排序，必须用同一份像素输入实测才能下判断。同时："对照实现做了某件事"不等于"我们也该做"——先判定它属于缺陷还是产品边界，再决定是否排期。

### 15. 拼接匹配：盆地只有一行宽、粗筛短名单不可靠、门限不能惩罚「边界少」

- **Context**：为修复教训 14 的 NoMatch 错位接受，按用户提出的「比较亮度变化的边界位置 + 方向冲量 + 拼不上就红框冻结锚点」设计做实验。语料是 6 类 1920×20000 无头 Chrome 渲染页面（正文 / 重复卡片 / 恒定行高表格 / 极稀疏 / 满宽 / 代码），每帧都是已知行偏移的裁切，所以「应落在画布第几行」精确已知，错位可计数而非目测。完整报告见 `docs/edge-stitch-design.md`。
- **已证事实**：① 候选位置从真值挪开 1 行，边界阶梯代价涨 47 倍（亮度值 18 倍）——正确位置是尖峰不是山，步长 ≥2 的粗扫都可能采不到；② 粗筛短名单在恒定行高表格上召回率 **0–33%**，短名单里全是周期诱饵；③ 半行滚动下亮度描述子正确率从 83% 掉到 11%，边界阶梯从 65% 升到 91%；④ 端到端 600 帧：现有实现 254 静默错位（480 帧口径，其中 154 帧本就无重叠），原型 **0 静默**、216 红框（全部无重叠），跟踪态单帧 32.6–76.4 ms → **1.8–2.3 ms**；⑤ 门限消融：`separation = (second-best)/second ≥ 0.80` 是 0 静默的拐点（0.30 时 13 帧静默，全部是周期内容的整数倍错位）；⑥ 8 列边界阶梯在周期内容上仍留 42 帧静默，48 列才为 0。
- **Root cause（现有实现）**：把「匹配」实现成「在整幅画布上找最像的位置」——搜索空间随画布线性增长、唯一行宽的盆地要求逐行穷举、且没有「拼得上但不敢确认」这个状态。加上教训 14 的参考帧/锚点不同步，错位就成了静默数据损坏。
- **我自己犯的错误（同轮修正）**：初版设计有 `boundary_mass` 质量门限（整屏边界太少就红框），把稀疏页面判成「无法长截图」并写成产品取舍。这是错的：删除该门限后 480 帧结果完全不变（唯一差别是 `no_signal` 计数），稀疏页 `sparse2` 稳态 24/24 全对。同一错误的另一种表现是绝对代价门限 `best ≤ 0.030`——它惩罚的正是「边界少」，导致稀疏页 `fine@truth=0.0324` 被判红。**用户指出「只要不是所有像素都一致就该能找到边界」，实测确认。**
- **我自己犯的第二个错误（2026-10-18 修正）**：§7 把 P0-1 的验收值写成「修复后画布 520 行」，但**从未实测过这个数字**——它是按「440/480 会被正确接受」推演的期望值，而修复 A 的语义恰恰是不接受它们。实际打补丁实测为 **280 行、三帧全 NoMatch**。教训：**验收标准里的每个数字都必须是跑出来的，不是推出来的**；尤其是「修复后应该变成什么」这类断言，推演很容易把「期望行为」和「实际语义」混在一起。
- **Correction**：本轮只产出设计与证据，未改生产代码。建议顺序：①先单独修教训 14 的参考帧推进问题（可独立验证：`0,40,80,400,440,480` 序列修复后画布应为 **280** 行、且 400/440/480 三帧全部 `NoMatch`；早先写的 520 是错的，见 `docs/edge-stitch-design.md` §7 勘误）；②按 `docs/edge-stitch-design.md` §5 替换匹配器；③`PushResult` 增加显式拒绝态并在 overlay 置红，红框期间采集降到 5 fps。
- **Prevention**：门限只能惩罚「证据不足以区分」，不能惩罚「页面属性」。具体地：不用绝对代价门限（随页面对比度漂移，且惩罚稀疏），不用边界数量门限（把「边界少」误判成「不可信」），只用 runner-up separation（歧义）+ `best/median`（自归一化）+ 最小可比较行数（统计前提）。性能优化的对象是**窗口**不是**候选数量**——周期内容上减少候选等于减少正确性；任何「粗扫 + 短名单」都必须先测召回率。描述子的横向分辨力由 separation 是否失效反推（1 值/行 与 8 列都不够，48 列才 0 静默）。另：测量前先确认语料的「尾部空白」不是页面属性（`sparse.png` 内容只到第 10557 行）。


### 16. 方向选择与 DMS 正面对比：多一个方向不是免费的鲁棒性

- **Context**：用户追问「只用了横向边界还是纵向边界？有必要测两种吗？」以及「现在到底什么状态？和 DMS 比如何？」。为此写了方向消融实验（`study_dir*.py`）并把 DMS v1.6.3 的 `stitch.go` + `scroll.go` 状态机原样接入同一 harness 做正面对比（`/tmp/opencode/dms-cmp`）。完整报告见 `docs/stitch-direction-and-dms.md`。
- **已证事实**：① 本设计只用横向边界（`|dL/dy|`）；在正常网页上 H、V、H+V 三种描述子完全等价（各 60/60 正确、0 错误、separation p5≈0.97）。② 退化内容上各有盲区：纯竖条纹 H 无候选、纯横条纹 V 无候选、纯渐变两者都无候选。③ **双方向会稀释 separation**：`tallgrid` 在 σ=10 时 H 单独 9/9、V 单独 0/9、H+V 0/9；原因是 V 的代价曲线 spread 只有 0.055（H 是 1.000），等于给所有候选打「差不多」的分，平均后把 H 的尖锐度冲淡（sep 0.990 → 0.769）。④ 端到端 720 帧只换方向：H/V/HV 的接受、拒绝、覆盖率都在噪声内（490/489/490，58.6%），V 的跳变少 1 次（单帧事件）。⑤ 与 DMS 正面对比（720 帧、同真值）：DMS 630 接受 / **90 次静默跳变** / 2.55 ms；本设计 490 接受 / **2 次跳变** / 13.4 ms / 覆盖率 58.6% vs 55.9%。⑥ DMS 的 90 次跳变全部来自 `seamAppend`（`scroll.go:560-570`：连续 4 次 unmatched 后不验证重叠直接追加），本设计的 230 次拒绝中 **0 次是本可匹配却拒绝**。⑦ 本设计的 13.4 ms 里 85% 花在宽窗+锚点窗（只在长跳时触发），是「愿不愿花时间确认」的选择，不是实现效率问题。
- **Root cause（方向问题）**：多方向描述子只有在「该方向携带独立位置信息」时才有增益。滚动场景下纵向结构不随滚动变化，纵向边界给的是与位置无关的常数信号；把它与横向边界平均，等于引入低区分度的稀释项。这与教训 15 的「门限不能惩罚页面属性」是同一类错误：**信息量不能用「值更多」来衡量，要用「能否区分位置」来衡量**。
- **Correction**：决定保留单方向（横向），不实现双方向；把理由写成可证伪约束（若遇到「纵向结构极弱、横向极强」的真实页面需重评）。生产代码仍未改动。
- **Prevention**：新增一个维度前必须测「它在该维度上是否携带独立位置信息」，而不是测「加了它准不准」——正常内容上几乎所有描述子都准，测不出稀释效应。检验方法是看代价曲线的 spread（区分度）与 separation，而不是 top-1。与外部实现对比时必须用**能区分「丢帧」与「错位」的指标**：DMS 的接受数更高，但把 90 次无法确定的情况写成静默接缝；只看「接受率」会得出完全相反的结论。


### 17. 换掉一个模块时，所有「为旧模块的失败模式写的补丁」都要重新审

- **Context**：把匹配器从「整幅画布找最像的位置」换成「预测窗口内验证边界位置」后，生产代码里还留着两条为旧失败模式写的补救路径：`recover_stale_bottom_edge`（在「找不到候选」后逐行 RGB 前缀搜索画布）和 `find_dirty_overlap_recovery`（每帧扫描画布边缘找脏条）。两者都编译通过、单测全绿，但语义已经变了。
- **已证事实**：① `recover_stale_bottom_edge` 在新引擎下变成**后门**——新引擎的拒绝是判断而不是失败，这条更宽松的第二匹配器会在拒绝之后把帧放进去。实测启用它：静默错位从 2 帧涨到 **29 帧**（480 帧口径），全部在重复内容上，因为行前缀相似度在卡片/表格/代码页会在偏几百行的位置报告 70–250 行「稳定」。② `find_dirty_overlap_recovery` 每帧运行、约 **4.3 ms**（占单帧预算 43%），在干净的连续滚动上**从未命中**。加两条必要条件（帧到达画布边缘 + 引擎匹配不完美）后单帧 9.9 → 6.3 ms，质量指标不变。③ `NOMATCH_RECOVERY_MIN_STABLE_ROWS = 8` 在 700 行视口上，10 行前缀就能让它接受偏移 212 行的位置；改成按帧高比例（`max(8, h/20)`）并把判据从「平均差」换成「已证明的重叠行数」（刷新过的脏条本身平均差就高，用平均差会把这条路径存在的理由一并拒掉）。
- **Root cause**：补救路径的存在理由是「旧实现会失败」，而新实现的「拒绝」是**有意的判断**。两者的语义方向相反：补救路径在失败后加一次宽松尝试，而判断被绕过之后，宽松尝试就变成了唯一的裁决者。这类代码不会编译失败，也不会在旧测试里暴露——旧测试断言的正是旧语义（「找不到候选时应该能恢复」）。
- **Correction**：从拒绝路径移除 stale-edge recovery，只保留在接受路径（引擎确实给出了候选、画布边缘需要重写）；给 recovery 加成本前置条件；把它的证据门槛改成与帧高成比例。三处都有新测试，且都验证过「改回旧行为测试会红」。
- **Prevention**：替换一个模块时，除了迁移它的调用点，还要**列出所有「因为旧模块做不到而存在的代码」**，逐条问「新模块做到了之后，这条路径是补救还是后门」。判据：如果这条路径能在新模块**已经做出判断之后**仍然改变结果，它就是后门。另：性能回归要按调用点归因，不要只看总耗时——这次 43% 的预算是「每帧都跑、从未命中」的一条路径，删掉前置条件不满足时的调用比优化算法有效得多。

### 18. 落地时的验收数字必须来自实测，不能来自推演

- **Context**：P0-1（NoMatch 不推进参考帧）的验收值在文档里写成「修复后画布应为 520 行」。这个数字是按「440/480 两帧会被正确接受」推演出来的，从未跑过。
- **已证事实**：实际打补丁后是 **280 行**，且 400/440/480 三帧全部 `NoMatch`。修复 A 的语义恰恰是**不**接受它们（参考帧不推进，这两帧与画布无重叠）。推演把「期望行为」和「实际语义」混在了一起。
- **Root cause**：写验收标准时，从「我希望系统变成什么样」出发，而不是从「这个改动的语义必然导致什么」出发。前者是愿望，后者是推论。
- **Correction**：`docs/edge-stitch-design.md` §7 加勘误，`found.md` 教训 15 的 Correction 同步改为 280，并写明「早先写的 520 是错的」。
- **Prevention**：验收标准里的每个数字都必须跑出来。尤其是「修复后应该变成什么」这类断言——先把补丁打上跑一遍，再写进文档。如果暂时不能跑，标注 **[未验证]** 而不是给一个看起来合理的数。



### 19. 合成语料只能验证结构，不能作为验收标准

- **Context**：用户报告「分明应该能拼接上的，非得报红框」。我怀疑是**亚像素滚动**（浏览器按设备像素滚动，相邻帧位移不是整数行，而引擎只在整数行上搜索），于是投入大量工作做画布多相位重采样、帧侧相位搜索、相位窗口测量。
- **已证事实**：① 用真实 Chrome 验证，`scrollTo(0, 1000.25)` 实际是 1000、`1000.5` 是 1001、`1000.75` 是 1001——**DPR=1 时浏览器把滚动位置量化到整数像素**，所谓亚像素相位根本不存在。② 我的合成语料里「存在」亚像素，因为那是我用线性插值**伪造**的。③ 用真实浏览器帧（headless Chrome + `Emulation.setDeviceMetricsOverride`，98 帧）实测旧门限：**8 接受 / 89 拒绝 / 0 错位**——位置全对，92% 被拒，正是用户看到的红框。④ 正确帧的 `sep` 实际分布是 0.637–0.915、`bm` 是 0.043–0.152；合成语料因为「同一张图裁切」一致性偏高，`sep` 普遍 > 0.85，所以 `SEP = 0.80` 在合成语料上看起来安全，在真实渲染上把 92% 的正确帧拒掉。重标定为 `0.45 / 0.28` 后：**97 接受 / 0 拒绝 / 0 错位**，跳变误接受仍为 0/12。
- **Root cause**：合成语料由同一张渲染图裁切而来，帧间差异只有「位置」，没有真实渲染的字体 hinting、抗锯齿、图片解码时序、滚动条重绘。它足以验证算法的**结构**（盆地宽度、扫描顺序、门限方向），但**分布**是错的，而门限是分布的函数。用合成语料定门限，等于用错误分布定阈值。
- **Correction**：门限按真实浏览器帧重标定；`docs/edge-stitch-design.md` §12 记录完整实测与三个缺陷（门限过严、长位移上限缺失、竞争峰被当成肩部）；相位搜索的全部代码已撤回。
- **Prevention**：**验收必须用真实数据**。判断「这个假设是否成立」时，先用真实环境做一个最小验证（这次是 6 行 CDP 脚本），再决定要不要投入实现。合成语料可以用来做回归（保证结构不被破坏），但不能用来决定阈值。另：当用户说「明明应该可以」时，先量**正确帧被拒的比例**，而不是先猜机制——这次量出来是 92%，一眼就能定位到门限而不是算法。

---

- **Mistake**：在 headless Chrome 的 CDP 截图语料上把门限从 `sep 0.80 / bm 0.10` 标定到 `0.45 / 0.28`，并宣称「97 接受 / 0 拒绝」。用户真机实测是「一点都不能工作」。
- **Root cause**：CDP `Page.captureScreenshot` 拿的是浏览器自渲染结果，**不经过 niri 合成器**，也没有 overlay 干净渲染握手和 `zwlr_screencopy_manager_v1`。它和工具实际消费的帧不是同一种东西，所以在那上面标定出来的门限没有意义——教训 19 说的是「合成语料不能定阈值」，而 CDP 截图**仍然是一种合成语料**，只是更逼真。
- **Correction**：做了 `capture-frames`（只抓真实帧）和 `replay-frames`（离线回放 + 逐像素真值 + 回投影验证）。真实语料 462 帧暴露两个致命 bug：前插时引擎坐标系被破坏（`pos`/`write`/`delta` 用了像素行而非逻辑行，且 `shift_down` 把逻辑区间也平移了，导致新帧内容根本没写进画布）、拒绝后位移守卫不放宽导致永久停摆。修复后 2 接受/405 no-match → **204 接受/0 no-match/0 像素级错位**。见 `docs/edge-stitch-design.md` §13。
- **Prevention**：
  1. **「合成」的判据是「是否经过被测路径」，不是「是否像真的」。** 任何用来定阈值的语料，必须先确认它和产品实际输入同源（同一 API、同一合成器、同一握手）。做不到就用产品自己的抓取路径去取。
  2. **给非平凡子系统写「能失败」的回归测试，覆盖每一条几何分支。** 前插 bug 活了很久，因为 `engine.rs` 的测试全部只覆盖「向下增长」的画布，`prepend` 路径一行测试都没有。新增测试必须在修复前失败。
  3. **验证判据要独立于被测逻辑。** 用「帧像素是否与画布吻合」和「帧在画布中的位置是否与邻居连续」判断错位，而不是用拼接器自己给出的 `delta` 去比对——后者会把「拒绝期间漏掉位移、恢复时一次补齐」误报成错位（这次两帧就是这样被误报的）。

---

### 21. 「跳变 + 大量重复帧」是正常输入；无置信防护的快速分析会把好引擎误诊成坏引擎

- **Context**：real-1 修复后仍剩三项未闭环异常：19 个高成本帧被写入画布、链漂移 -257px、2 帧 delta 与真值差 -160/-180。我用 python 对 21 个高成本帧做条带位移分析，得出「10 帧撕裂（条带位移差 54–250px）、写入即损伤」的结论，并开始设计「撕裂帧检测→拒绝」机制。用户指出：某些窗口的移动特性就是**跳变性**的（real-1 里 461 对相邻帧 348 对 delta=0，其余为 60–120px 档位跳动），重复帧多正是这个原因，且**全部可连接、不存在连不起来的帧**。
- **已证事实**：给 replay-frames 加严格条带判据（每个被接受帧分 4 条带、独立在画布上定位、要求置信边际 + 完整落在画布内）后：**real-1 全部 204 帧的全部条带 0 位移**，六个语料全部 0。我此前的「10 帧撕裂」全部是测量噪声：低纹理条带的最佳位移是随机数。判据工具自身在此过程中暴露两个 bug：① 候选位置把条带推出画布时 `count==0` 返回 cost 0.0（「完美吻合」），末帧底部条带因此必然被标；② 骑在画布边缘的条带拿全条带和残条比较不对等。-257px 漂移定性为：跳变过渡帧（一帧内含两个滚动位置的混合）上，oracle 与引擎对「这帧位移是多少」这个**无定义问题**给出不同答案，任何帧都没有写错位置。
- **Root cause**：两次都错在**判据先于结论**：第一次用无防护的裸匹配下结论（低纹理 → argmin 是噪声），第一次写判据时又踩了「空比较 = 完美」的地雷。内容本身没有错——错的是我把「高残差」直接当成了「撕裂」。
- **Correction**：撤销「撕裂帧检测→拒绝」的设计方向；引擎不为跳变输入做任何改动（数据证明它已正确处理）。判据保留在 replay-frames（coverage / band / drift 三项 + 按语料中位数自适应的成对异常阈值）。
- **Prevention**：
  1. **对「看起来不对」的数据下结论前，判据本身要过三道关**：置信边际（最佳必须明显优于次优/原位）、完整重叠（比较双方必须可见同样多的像素）、否定对照（在已知干净的语料上必须报 0）。这次否定对照（CDP 语料）反而暴露了判据自己的两个 bug。
  2. **cost/误差函数永远不应对空比较返回最优值**。`count==0 → return 0.0` 让「什么都看不见」击败「看见且吻合」，任何搜索都会被它劫持。
  3. **重复帧多、位移跳变是正常输入形态**（滚轮档位、PDF 翻页、终端输出），不是缺陷信号；不要为它设计拒绝机制，除非带防护的判据显示真实损伤（这次是 0）。

### 22. 连续强度描述符换不掉分档描述符：真匹配代价非零使门限分布与伪匹配重叠

- **Context**：用户要求「贯彻连续的理念」消灭分档（0/1/2 级），动机是消除 per-frame `gain` 缺陷（教训见 `#[ignore]` 测试 `a_high_contrast_block_does_not_erase_the_low_contrast_rows`，b55235e）。我实现了四种连续方案并全部实测：sqrt 映射 × 三种归一化（`Σ(a+f)` / 固定 255 / `Σmax`）+ 线性映射 × 固定基准，配套修了三处门限逻辑（`second=None` 的 sep 语义、rival 阈值与 sep 阈值的一致性、`EDGE_TIE_RATIO=1.1` 区分真并列与弱分离）。
- **已证事实**：最优连续配置（sqrt×16 + 固定基准 255 + sep 0.30 + bm 0.45 + tie 1.1）下，**七个真实语料全部回到基线**（real-1 203/0/0/0/0、real-long 97、lowcontrast-2b 78，零错位零条带，漂移与 HEAD 相同），**gain 缺陷测试通过**。但 5 个单元测试失败，全部是 `frame_from_world_rows` + `row_texture` 的「跳转必须拒绝」族。两个测量否决了所有门限调参：① 伪匹配 bm 0.36–0.55 vs real-long 真模糊帧 bm 0.40–0.48，**分布重叠**，任何 bm 阈值无法分离（bm 0.35 全测试过但 real-long 崩到 19）；② `row_texture` 是**恒定梯度纹理**——world 0/80/400 的强度分布几乎相同（非零 9574–9578/9600，聚集 75–86），任何幅值描述符在任何对齐下都「匹配」；旧分档能拒绝纯靠 26 阈值恰好切进聚集区的抖动运气。sqrt 在高强度段把 40–200 的梯度压进 101–226 窄带（差异压缩 ~5×）是不相关强纹理伪匹配 0.02–0.05 的直接原因；线性映射消除伪匹配但真周期内容并列检测失效，real-1 出 4 个位移条带。
- **Root cause（初版结论，后被推翻，见下）**：分档描述符的真匹配代价**恰好为 0**（档位全同），伪匹配代价高，门限可以卡在中间；连续描述符的真匹配代价**非零**（运动模糊/噪声真实改变梯度幅值，real-long 真帧 0.02–0.22），伪匹配（0.02–0.05）落进同一区间。这不是实现缺陷，是「保留幅值连续性」与「真匹配零代价」的内在冲突。
- **Root cause（2026-10-22 修正）**：「范围重叠」这个结论**是归一化造成的假象**。上面 0.02–0.05 的伪匹配数字来自 `mean/255`（把差值除以 255），它把全部数值压进 0.001–0.13，于是真模糊帧 0.022 与伪匹配 0.12 看起来接近。改用 `Σ|a-f| / Σ(a+f)` 后实测：real-1 清晰真匹配 **0.0105**、real-long 模糊真匹配 **0.0440**、合成伪匹配 **0.41–0.43**，相差 10–40 倍，**根本不重叠**。真正的阻碍有两项，都与「连续 vs 分档」无关：① 门限（`bm 0.28`）是按分档描述符的代价尺度标定的，换成连续尺度必须重新标定（`bm 0.35` 后 real-long 从 19 恢复 97）；② 5 个失败测试的 fixture 是 `row_texture` 恒定梯度纹理，任何幅值描述符在任何对齐下都得到相似分数——是 fixture 无法表达「内容不同」，不是描述符无能。修正后连续版（sqrt×16 + 固定基准 255 + 重新标定的门限）**七语料全部回到基线**，仅剩那 5 个退化 fixture 测试。
- **Correction**：全部改动回退（补丁存 `/tmp/opencode/continuous-descriptor.patch`，407 行）；仓库恢复 157 lib + 178 bin 全绿、七语料基线。gain 缺陷随后以**session 级 gain**修复（见 Verification Memory 2026-10-21）：gain 保留（分档需要它救低对比），但由首帧定一次、整个会话复用——标尺统一后跨帧不一致消失，且分档的「真匹配零代价」根基未动。
- **Prevention**：
  1. 换描述符时，「真匹配代价是否为 0」是首要问题，先于任何门限标定——它决定门限能否存在分离带。
  2. 用 `row_texture` 这类恒定梯度纹理做「内容不同必须拒绝」的 fixture 是无效测试：它测的是档位抖动，不是描述符判别力。
  3. 「门限调参救不救得回来」用分布重叠判断（伪匹配 bm 范围 vs 真帧 bm 范围），不要逐点试阈值——重叠即无解，省掉整轮扫描。

### 23. 用「输出里有没有 test result 行」当验证判据，会在编译失败时误报通过

- **Context**：本轮改完门限后跑「三种 feature 组合」验证，命令是 `cargo test --locked --features X 2>&1 | grep -E "^test result" | head -1`。`trace-logs` 组合实际编译失败（`E0425`，trace 里引用了尚未绑定的 `second_over_best`），但输出里仍出现了一行 `test result: ok. 159 passed`——那行来自同一命令序列里的其他 target 或上一次的产物，grep 只看「有没有匹配」，没看「是谁的匹配」。于是交付里写下了「三种 feature 组合全过」，实际 HEAD 根本编不过 `--features trace-logs`。事后 review 时手工 `cargo build --features trace-logs` 才发现。
- **Root cause**：判据是**文本存在性**，不是**进程成败**。`grep` 与 `cargo` 是两个进程，管道的退出码属于 `grep`；`head -1` 还会在 `cargo` 写完前关闭管道。三件事叠加：失败信息不在 grep 的模式里、成功行可能来自别的 target、退出码被管道吃掉。
- **Correction**：把判据落在**退出码**上——`cargo test ... || exit 1`，或 `set -o pipefail`；人工确认时看输出里有没有 `error[`，而不是有没有 `test result`。
- **Prevention**：
  1. 验证命令的成败只看退出码（`&&` / `|| echo FAIL` / `set -o pipefail`），不要用「输出里出现某行」代替。
  2. 多 feature 组合要**逐条**跑并各自检查，不要在 for 循环里只 grep 一个模式——循环会把「哪一条失败」抹掉。
  3. `#[cfg(feature = ...)]` 与「宏丢弃 token」会让默认构建**完全不检查**该路径；改动了 feature 门控代码必须显式构建该 feature。

### 24. 给「受支持的状态」发明警告：普通模式跨屏选区被判成错误

- **Context**：普通模式（非 `--long`）的选区可以跨多个输出，抓取路径按输出切块再合成（`SelectedViewport::from_outputs` 每个输出一块，`composite_captured_region` 拼回），这是**受支持**的截图方式。但白红警示边框曾对「拖拽中的跨屏选区」以及「编辑模式下的跨屏选区」点亮，只有松开鼠标后才恢复白色。用户实测反馈：普通模式跨屏是正常用法，不该出现红框。
- **Root cause**：把「长模式无法跨屏」这一真实约束**扩大**成了「跨屏本身值得警告」。实现时把「拖拽中」当作「用户还能修正」的窗口，于是给了实时警告——但普通模式的跨屏选区根本不需要修正。这是**发明需求**，不是需求变更：产品从未要求普通模式跨屏警告。
- **Correction**：`border_color_for` 去掉 `drag`/`edit_drag` 两个参数，警示条件收敛为 `spans && long_mode`（外加独立的 `stitch_warning`）。普通模式下跨屏选区在拖拽中、松开后、编辑中都保持白色。
- **Prevention**：
  1. 警示色只对应**产品拒绝的状态**。写「这里要不要警告」之前，先问「这个状态最终会不会被拒绝/裁剪」；会被正常处理的状态不配警告。
  2. 「用户还能修正」不是警告的理由；只有当**不修正就会失败**时才成立（长模式跨屏：不修就抓不了）。
  3. 判据收敛到状态本身（`long_mode && spans`），不要靠交互阶段（`dragging` / `editing`）去近似状态——阶段判断会把合法状态误判成警告。

### 25. 「一致性不变量」被一个不可能出现的测试状态证伪，于是把正确实现改错了

- **Context**：清理引擎测试时，我认为 `colour_cost_at` 的行映射 `previous_rect.y + (top - engine_pos)` 有 bug，依据是一个把 `previous_rect.y` 设成 `999` 的测试：结构代价 0.0000、颜色差 84.9，看起来是"读错行"。于是改成 `top - stitched.anchor_origin_y` 并提交（`4863a07`）。当天修拱形截图时发现：新公式在 prepend 过的画布上算出负行，颜色校验被静默跳过；而拱形的右腿因此永远拼不上。
- **Root cause**：`previous_rect.y` 与 `engine.pos` 不是两个独立变量——它们是**同一次 `commit` 的两个坐标**（像素行、逻辑行），生产代码保证成对一致。旧公式只用二者之差，所以在任何坐标系锚点下都成立。我用一个人为破坏该不变量的输入"证明"它错，等于证明了"如果输入不满足前提，公式就不成立"——这是重言式，不是缺陷。而 `anchor_origin_y` 的语义（已 prepend 的行数）与"像素行 0 对应的逻辑行"并不相同，替换后只在从未 prepend 的画布上等价。
- **Correction**：恢复旧公式，并把测试改成构造**一致的** `(previous_rect.y, pos)`：让引擎按 `commit(rect.y=0, requested_top=-60)` 的方式提交（正是拼接器 prepend 后做的事），再断言真值行颜色差 ~0、错行差异大。`stitch-legacy` 之外全绿。
- **Prevention**：
  1. 修改一个"不变量"之前，先写下它由谁维护、在哪些路径上成立。若只有测试能破坏它，那测试就是错的。
  2. 一个把输入设成**生产不可能产生**的值的测试，只能证明"实现依赖该输入"，不能证明"依赖是错的"。
  3. 换公式后必须跑**最不规则的**语料（这里是刚做完的拱形/粗糙画布路径），而不只是规则语料；规则语料上两种公式等价，测不出差异。
  4. 结论写进 `found.md` 时标明证据来源；本次已把 `4863a07` 的错误结论就地标注更正，而不是悄悄删掉。

### 26. 「证据不足」的判据写成了绝对行数，于是单分界线页面永远拼不上

- **Context**：用户要求支持「界面只有一条灰阶分界线」的长截图。实测：第二帧起全部 `Pending`。原因是 `cost_at` 的 `used >= EDGE_MIN_COMPARABLE_ROWS`（=3）：`used` 是「帧里带边界的行中，落在已填充画布行上的行数」。只有一条分界线的页面每帧恰好只有 1 行带边界，`used` 永远 ≤1，于是每个候选位置都返回 `None`，引擎连一个候选都没有。
- **Root cause**：把「证据够不够」写成了绝对计数，而帧能提供的证据量是由**内容**决定的。绝对计数在稀疏内容上变成不可能满足的条件，和判据想表达的意思（「这一行足够可信吗」）无关。
- **Correction**：改成 `used >= min(3, ladder.scoring_rows.len())` —— 不能要求一帧拿出比它自身更多的边界行。单分界线页面按 1 行判定；密集帧只与画布重叠一条缝时仍须拿出 3 行。
- **Prevention**：
  1. 任何「至少 N 个证据」的判据，先问「N 从哪来、内容能不能提供 N」。不能提供的输入不是坏输入。
  2. 不要把常数直接调小当作修复。先实测过：`EDGE_MIN_COMPARABLE_ROWS = 1` 让 real-1 从 204 接受/0 错位变成 201/6、20 条位移条带——被放进来的是「跳跃帧只有 1 行可比且恰好对上」的情况。把需求改成相对的，两个问题一起解决。
  3. 新用例的测试必须同时钉住**该拒绝的那一侧**（这里是「整帧纯灰」必须 `NoMatch`），否则放宽判据时没有东西拦住它。

### 27. 一维描述符 + 二维画布：跨轴之后，旧证据属于另一列

- **Context**：用户要求蛇形走位（右 → 下 → 左 → 下 → 右）在宽底图上拼出整张底图。实测第一版（可分离底图）通过；换成不可分离底图后，第一个「横向之后的纵向」步被拒，随后整条链 `Pending`。同一轮还发现第一个「向左」步被拒。
- **Root cause**：两处，都在「二维画布、一维证据」的接缝上。
  1. `EdgeCanvas` 是**一列**（`bins × rows`），`commit` 完全忽略 `rect.x`。第一帧那一列写下的行描述符会一直占据这些行，因为 `write` 跳过已填充行。横向滚动换了列，纵向步仍拿新列去比旧列 → 拒。
  2. 横向画布扫描（`score_canvas_overlap_with_rect`）在外接框内取样时不看 `row_coverage`。蛇形画布是参差的：向左步的重叠区包含尚未拍到的区域，那里是 0 字节；正确的落点因此被拿去和黑色比较，代价被抬高 → 拒。
- **Correction**：横向放置成功后 `engine.reset()` 再 `commit(rect, rect.y, frame)` —— 引擎的证据只描述当前列，列变了就必须从刚被横向匹配验证过的那一帧重建；横向打分跳过 `!stitched.captured(x, y)` 的取样点，与纵向颜色校验同一条规则。
- **Prevention**：
  1. 「不可分离」是合成底图的硬要求：如果页面是 `row(y) + col(x)`，`|dL/dy|` 在每一列都相同，纵向步会碰巧匹配上别的列 —— 测试会在缺少修复时**假绿**。本次前两版底图（可分离 / 只改相位）就是这样，分别掩盖了缺陷 1 的一半与全部。
  2. 每个修复都要单独回退验证。本次：回退 re-seed → 两个蛇形测试都在第 4 步失败；回退覆盖过滤 → 两个都在第 5 步失败。
  3. 画布一旦可能参差，任何「在重叠区取样」的代码都要先问「这个像素真的拍到过吗」。

### 28. 换轴兜底：判定者必须和主力同源，方向必须来自用户，可比区域必须只有已拍像素

- **Context**：用户定的规则：冲量方向决定先问哪一轴；那一轴判不出结果才问另一轴，另一轴**只跑预测级、没有锚窗**；两轴不比分；都不行就红框；没有重叠就不问。第一版把兜底接到旧的横向像素扫描上，`real-1` 直接崩掉（MISPLACED 238、链漂移 3623 px），蛇形与全部单测却全绿。
- **Root cause**：三件事，各自独立。
  1. **判定者不同源**。像素扫描唯一的终审是采样平均差 ≤ 12（移植来的粗筛阈值），没有边界描述符、没有 `used`、没有颜色校验。它当主力时有旁边的门替它挡；升格成「另一轴的判定者」后没有任何门兜底，大片平坦内容上任何 x 偏移都能得 0 分。
  2. **「某轴失败」没定义清楚**。纵向引擎会把横向移动答成 `delta 0`：结构代价 0.1172、`second/best = 2.72`（confident 逃逸）、颜色均值差 25.53 < 30。所以「冲量轴完全不行」不会自动发生。但那次的 25.53 是**测试底图**造成的（`col_band` 取值 50..200，相隔 320 px 的两列只差 25.5，颜色门在数学上无法区分）——改成 0..255 后，纯规则（不加任何「零位移不算答案」）直接通过两个蛇形测试。
  3. **可比区域取错**。横向描述符若按「搜索能到达的整条带」构建，参差画布上会包含从未拍到的列；那些零字节进入描述符，正确落点的代价被抬高，蛇形的第一个左步被拒（实测失败于第 5 步）。
- **Correction**：横向轴改成**同一套判据、按需构建**——`place_horizontally` 只为「上一帧自己的矩形」建描述符（那块像素必然已拍，因为上一帧写过），跑同一个 `decide`/`decide_from_costs`；只搜用户指明的那个方向；没有锚窗；不保留任何横向状态。纵向引擎在横向放置后仍然 re-seed（一维描述符 + 二维画布，见教训 27）。
  另两条由实测逼出来的规则：
  1. **主轴答「零位移」不算答案。** 转向时冲量必然过期：蛇形第 4 步（横移之后第一次纵移 240 px），横向主轴给出 `cost 0.1217@960 / second 0.3504 / 2.88x`（confident 逃逸），颜色校验 26.78 < 30 —— 即「就该放在原地」。重复检查已经证明像素变了，所以「没动」不解释任何东西：主轴答 `delta == 0` 时同样去问另一轴，只有另一轴也只能答「没动」时才保留零位移（内容原地变化的诚实读法）。这不是比分，是「什么算失败」的定义。
  2. **编辑框移动要记录方向。** 编辑框移动是已知步（`delta = 新偏移 - 旧偏移`，直接放置），但 `push_geometry_frame` 原先会清空方向记忆，于是编辑之后的第一帧只能靠提示键定轴，而提示键这时通常过期。实测：右移 8 → 回退 1 → 再右移 1，随后横向滚 30、提示键仍按下 —— 清空记忆时 `Pending`；记录几何步方向后 `delta_x = 30`，画布 158×80 与底图逐像素一致（`an_edit_box_oscillating_by_one_pixel_keeps_the_horizontal_direction`）。`delta == 0` 的缩放仍然清空（它对方向无话可说）。
- **实测**：`real-1/real-long/real-scroll/mini/pipeline-test/pipeline-bad/lowcontrast-2b` = 204/97/7/3/7/7/78，0 pending、0 no-match、0 错位、0 位移条带；`real-1` push 均值 1.33–1.41 ms（§16 与零位移规则各测一次，后者在竖向语料上不触发）。纯灰帧从「被接受成 delta 0」恢复为 `NoBoundaries` 拒绝，不需要任何特判。
- **Prevention**：
  1. 把一个匹配器升格去回答新问题之前，先列出它的全部门；缺的那个门就是它会答错的地方。更好的做法是让它和主力共用同一套判据，而不是给旧匹配器加门。
  2. 合成底图要同时满足：结构不可分离（`|dL/dy|` 逐列不同）**和**颜色可分离（跨列平均差显著大于颜色门 30）。只满足第一条时，测试会把一个真实的零位移接受读成「引擎正常」。
  3. 「可比区域」= 双方都确有内容的那块。参差画布上按外接框或按搜索范围取样，都会把未拍字节带进来；正确做法是取**上一帧自己的矩形**（必然已拍），重叠部分自然由 `cost_at` 的 `row_filled` 裁出。
  4. 每个修复单独回退验证：回退 re-seed → 两个蛇形都在第 4 步失败；关掉换轴兜底 → 都在第 4 步失败；把横向可比带换成整条搜索带 → 都在第 5 步失败；关掉「零位移不算答案」→ 都在第 4 步以 `delta (0,0)` 静默错位；去掉编辑框方向记录 → 编辑框测试最后一帧 `Pending`。
  5. 颜色校验的 8×12 网格对**沿另一轴**的位移几乎无感（240 px 只读到 26.78）。别把「颜色差会兜住」当成结构性错误的保险。

### 29. 恒真的「前置条件」不是条件；A/B 实现必须收到与主力相同的输入

- **Context**：对 §16（轴路由 + 横向按需判定）、零位移规则、编辑框方向记录做代码 review。
- **Root cause**：三处，都是「看起来有守卫、实际没有」。
  1. **`second_axis_can_help` 恒为真。** 它用 `canvas_overlap_rect(画布, 帧, 上一帧位置)` 判断「帧与画布是否几何相交」，不相交就不问另一轴。但上一帧就写在那里，`viewport_rect` 必然在画布内，`stitched` 在该路径上也必然是 `Some`（`push_frame_sources` 早退），所以它等价于 `stitched.is_some()` ≡ `true`。它声称实现的规则（§16.1 旧第 5 条「没有重叠就不问」）根本不是矩形问题——真正的「毫无重叠」是像素问题，只能由代价发现。
  2. **`legacy_horizontal_placement` 收到的是提示键，不是解析后的方向。** 生产路径在主轴上是**对称**搜索（往回滚是普通步），而 legacy 分支把 `hint` 传下去、由 `canvas_search_axis(hint)` 自己推轴：提示键按着 ←/→ 时主轴只搜一侧，按着 ↑/↓ 时又会被当成纵向。`stitch-legacy` 的 A/B 因此在比较两个不同的问题。
  3. **被删掉的 `vertical_mode_rejects_horizontal_motion` 没有接替者。** 「横向移动必须由横向提示键指明方向」这条规则当时没有任何测试；行为确实还在（实测仍拒），但只因为没人测。
- **Correction**：删掉恒真条件与它的 `if`（另一轴现在总是被问到，文档同步去掉那条假规则）；`legacy_horizontal_placement` 改为接收 `stitched` + **调用方解析好的轴与方向**（`&self`，不再自己推轴）；`legacy_placement` 因此彻底失去调用者，一并删除；`colour_cost_at` 里被轴感知版本覆盖后残留的旧注释合并；一次性横向 matcher 上无效的 `anchor` 赋值删除。重新补上 `a_sideways_move_under_a_vertical_hint_is_refused`。
- **实测**：七份语料逐位不变 204/97/7/3/7/7/78（0 pending / 0 no-match / 0 错位 / 0 位移条带）；`real-1` push 均值 1.42 ms；176 lib + 197 bin，默认 / `trace-logs` / `stitch-legacy` 全绿。判别力：去掉横向兜底的方向门 → 新测试拿到 `Duplicate`（帧被接受）而不是 `NoMatch`。
- **Prevention**：
  1. 写「前置条件」之前先问它能不能为假；一个按构造恒真的判断会把「没有守卫」伪装成「有守卫」，比没有更糟。
  2. 同一逻辑的第二实现（A/B、legacy、mock）必须收到**同一个已解析的输入**，而不是让它自己从原始输入再推一遍——两处推导迟早分叉，而分叉只会在 A/B 结论上暴露成「看不出差别」。
  3. 删除测试时，在提交信息或测试注释里写明它保护的行为现在由谁保护；如果答案是「没有」，就先补上再删。

### 30. `wl_output.scale` 是整数提示，不是「逻辑 → 像素」的换算比例

- **Context**：用户报告两件事。其一，1.5 缩放的屏幕在普通模式下按 `1` 得不到任何图片，跨屏选区也得不到；未缩放的屏幕正常。其二，冻结选区时下层画面比保存出来的 PNG 糊。两件事出现在同一块屏幕上。
- **Root cause**：两处代码都把 `output.scale`（即 `wl_output.scale`，整数）当成逻辑尺寸到输出像素的比例。
  1. `SelectedViewport::capture_regions` 用「本地逻辑矩形 × `output.scale`」去抓帧里裁切。合成器对 1.5 屏报 2 时，全屏选区请求 2560×1440，而抓帧只有 1920×1080；`blit_image_region` 的边界检查失败，整张合成（连同写盘和剪贴板）被放弃。合成是一个整体，所以跨屏时只要有一块是这块屏幕，整张图同样消失——不是「跨屏不支持」。
  2. overlay 缓冲按逻辑尺寸分配（`buffer_scale` 1）。1920×1080 模式在 1.5 下逻辑是 1280×720，冻结图被最近邻降采样到 1280×720，合成器再放大 1.5 倍铺满屏幕——细节在中间那块画布上就丢了。
  协议没有分数值，也没有规定 1.5 时报什么，所以这个字段在分数缩放下没有可靠语义；真实的像素网格只出现在 screencopy 返回的 buffer 尺寸里。
- **Correction**：像素比例改为从抓帧取（`image.width / output logical width`），并且映射「边」而不是「宽」，相邻块共享同一条边界；overlay 缓冲 = `max(抓帧像素, ceil(逻辑 × preferred_scale / 120))`，`buffer_scale` 保持 1，用 `wp_viewport` destination 映射回逻辑尺寸；冻结/实时渲染器统一在缓冲像素里工作，预览按缓冲像素逐个写（按拼接图迭代会在更密的缓冲上留缝，露出实时画面）。
- **Prevention**：
  1. 任何 logical ↔ pixel 的换算都必须在注释里写清事实来源。`wl_output.scale` 只是提示，永远不能当比例用。
  2. 判别测试要构造「抓帧尺寸 ≠ 逻辑 × scale」的输入（本次：逻辑 100×80、合成器报 2、抓帧 150×120）。回退到旧算法时它必须失败在 200×160 越界上——这正是用户看到的失败。
  3. 多块合成为一个输出时，先问「一块失败会怎样」。这里一块越界就整张消失，所以错误的换算比例没有中间形态可观察，只能靠构造测试钉住。

### 31. 同一个 UiState 有两个驱动循环：选择循环每轮做的事，长截图循环不一定做

- **Context**：用户报告按 `E` 进入编辑模式后，拖拽选区框在屏幕上不动；但状态确实变了——再按一次 `E` 回到滚动模式，框立刻出现在正确位置。
- **Root cause**：`request_render` 只是置位 `render_requested`（带 16 ms 节流），真正把它变成一次提交的是 `flush_render_request`。这个函数**只在 `run_selection` 的循环里**被调用。长截图阶段 `app::run_long_capture` 用 `dispatch_poll(0)` 驱动同一个 `UiState`，从不调用它，于是编辑拖拽每帧都"请求了重画"却永远不会重画；直到退出编辑模式后第一帧捕获走到 `update_long_capture_preview` → `queue_render`（直接渲染）才顺带把框画到正确位置。正常模式的拖拽没问题，因为那段走的是 `run_selection`。
- **Correction**：`dispatch_poll` 在两条返回路径（有事件提前返回、读完 socket 之后）都调用 `flush_render_request`。它只做渲染提交、不做 flush/read，所以不违反"提前返回不得成为恢复路径的唯一依赖"那条规则；`run_selection` 里原有的显式调用保留（它覆盖 `blocking_dispatch` 分支）。
- **Prevention**：
  1. 给同一个状态机加第二个驱动循环时，先列出第一个循环"每轮固定要做的事"（这里：flush 渲染请求、flush 连接、处理欠账），逐项确认第二个循环是否需要。只共享状态、不共享这些步骤，就会出现"状态对了、屏幕没动"。
  2. `request_*`（延迟/节流）与 `queue_*`（立即）两种渲染入口并存时，延迟入口的消费点必须在两个循环里都存在。本次 bug 的判别特征就是"另一个原因触发的渲染会让它突然跳到正确位置"——这说明渲染本身没坏，是请求没人消费。
  3. 这类缺陷单测抓不到（需要真实连接），所以真机验证清单里要专门有一条：长截图编辑模式下拖动，框必须跟手。

### 32. 「几何变了就重置」把拼接器的全部历史扔了；而恢复路径的门槛假设失败是暂时的

- **Context**：用户报告——用大窗口做长截图，向上滚动一段后把框改小，之后往回滚完全不动：不拼接、预览画布位置不变（红框都没出现，因为 `Pending` 不翻红）。
- **Root cause**：两个独立缺陷，第二个只在第一个存在时才致命。
  1. `push_geometry_frame` 对**每次**几何变化都调 `engine.reset()`，注释理由是"画布几何变了，别让它搜索过期阶梯"。但引擎画布的一行是**跨宽度**的 48 个 bin（`|dL/dy|`），只与宽度和横向范围有关：改高度、竖向移动一行都不用重算。`reset()` 把 3600 行历史全部丢掉，只剩新框那一帧。
  2. 锚点阶段只在 `refusals >= REFUSAL_PATIENCE` 之后运行。而 guard 在 `cost_at` 里对重叠不足的位置直接返回 `None`——**比框还高的滚动步长没有任何局部答案**，每一帧都是跳变。于是：guard 答不了，锚点要等 8 帧，8 帧后锚点又没有历史可比（缺陷 1），永远 `NoMatch`。复现：12 帧 `Pending` → 之后全 `NoMatch`，预览冻结。
- **Correction**：
  - 只有描述子几何真的变了才重播种：`new_crop.width != crop.width || delta_x != 0`（改宽或横向移动会重切 bin / 比到别的列）；改高、竖向移动保留整块画布。
  - 新增 `PlacementEngine::commit_known_step`：已知位置的帧照常写入，但**不动** `last_delta`/`trend`——改框不是滚动，把框的位移折进去会让预测指向框而不是内容（改高时 delta 0 还会把 trend 抹平）。
  - 顺带修掉同一函数里的坐标混用：引擎要的是**逻辑**行 `frame_y + new_crop.y`，旧代码传的是像素画布重基后的 `new_rect.y`（向上生长时两者差 `min_y`）。
  - 锚点改成 guard 一失败就跑；`REFUSAL_PATIENCE` 只保留它本来的职责（红框 + 降帧），不再兼任搜索门槛。
  - **改宽/横向移动**确实会让所有已存行失效（bin 是按宽度切的、按列算的），但像素还在画布里：新增 `reseed_from_canvas`，按新宽度把整块画布的描述子从像素重建（`CanvasRegion` + `EdgeLadder::from_source`，512 行一带、上带 1 行余量保证梯度与整帧一致），只重建**完整覆盖新横向范围**的行——用别的列算出来的描述子是零，而"零行被标记为已填充"比缺行更糟：之后每一帧落到它上面的行都会拿黑去比，正确位置反而代价过高被拒（这一条是先写错、被 `an_arch_keeps_the_gap_between_its_legs_transparent` 抓住的）。顺带给 `CanvasRegion` 补了 `row_rgb_into`（原先逐像素走 `pixel_rgb`，每像素一次 tile 查找）。
  - 回归测试 `a_shrunk_box_still_follows_a_scroll_back_longer_than_itself`（900×900 → 900×260，上滚 12 步、回滚 11 步）与 `a_narrowed_box_rebuilds_the_matcher_from_the_canvas`（900×900 → 700×260，含宽度变化），逐帧断言 delta 并逐像素比对画布。
- **Prevention**：
  1. 给"已知位置"的帧重播种一个有状态匹配器时，先问**这次变化到底让哪部分状态失效**，而不是"变了就重置"。这里状态按行存、按宽度算，高度变化对它不是几何变化。
  2. 恢复路径用"耐心计数"做门槛时，要检查失败是**暂时**还是**结构性**的。"等 8 帧"隐含假设下一帧会不一样；如果每一帧都处于同一状态，这个等待永远不结束。门槛该留给 UI 信号（红框/降帧），不要拿它当正确性门。
  3. 用户的失败形状必须能在拼接器自己的 harness 里复现。`random_sessions` 的竖向步长上限 80 px、框高下限 110 px，所以"步长比框还高"这个区间**结构上不可达**——正是它该覆盖的编辑场景。把用户的形状固化成一条固定用例。
  4. "状态失效"要落到**失效的那一部分**：描述子按宽度切 bin、按列取值，所以改宽/横移失效的是行内容，不是"这个会话的画布"。像素还在，就从像素重建（`reseed_from_canvas`）；重建时只认**完整覆盖新范围**的行，否则零行会被当成有效证据。重建是有代价的：25 800 行 × 2 000 px 的 4K 画布约 148 ms（一次性、在编辑松手后），千行级画布约 20–40 ms。

### 33. 搜索窗口的"中心"和窗口的"锚"不是一回事；远放置没有连续性可依，必须自带证据

- **Context**：用户报告实际使用中拼接仍会拼错位置，而全部测试测不出。用 `capture-frames` 抓了 `real-2`（1291 帧、4 个几何阶段 674×300→1242×300→486×300→486×383、终端内容、后半段选区大片空白），回放：170 接受 / 133 MISPLACED，其中 6 帧被写到 400–1000 px 外（|delta| ≥ 帧高），且集中在快滑之后。
- **Root cause**：两个独立缺陷，都在"上一次是快滑"之后才显形。
  1. guard 的实际窗口是 `prediction ± radius` 与 `pos ± radius` 的**交集**——`decide_ring` 把传入的 centre 同时当窗口中心和 tie 偏好，而 guard 传的是预测。上一帧 delta 740、trend 537 时预测跑到 pos+1291，交集为空：**guard 一行都没搜**。anchor 又按设计跳过 guard 带，只能在带外找，于是把一段重复的空白/文本写成几百行外的"匹配"（real-2 帧 1043–1067 的完整链条，trace 里 guard 阶段直接没有 gate 行）。
  2. 远放置（|top−pos| ≥ 帧高，与上一帧已无重叠）没有自己的证据门槛。`used ≥ min(3, 边界行数)` 允许 3/16 行的切片过关；`second/best ≥ 2.5` 的"高置信"旁路把代价 0.25 的远匹配也放过——它是给运动模糊（实测 ≤0.168）校准的，不是给 0.25。近空白帧（边界行 2–4）在重复内容上代价恒为 0.0–0.1，全部变成 alias。
- **Correction**：
  - guard 搜**整条** `pos ± rows`，预测只做平局偏好：`decide_ring` 增加 `tie_centre` 参数，窗口中心回到 `pos`。注释同步改写（原注释就说"band centred on the previous frame"，实现却是交集——文字对、代码错）。
  - 新增 `far_placement_supported`：远放置保持**相对**门槛，不设绝对行数——(a) 相对完备：胜者用到的边界行数不得少于同一窗口里任何可信候选（`used ≥ window_used`；梳齿画布、探出画布边缘的跳变会让所有候选都只读到同一子集，这不叫缺证据）；(b) 胜者必须通过像素校验；(c) 次优候选必须被像素**证伪**（`rival colour ≥ (winner + 30)/2`）——空白贴空白在任何偏移都同样好，次优只差噪声，于是拒绝而不是写到重复片段上。单边界页仍按它那一行判定。impulse 与 anchor 的接受都要过这关；局部放置不动（lowcontrast-2b 的 7–9 行、60–120 px 步长照常）。
  - 这条规则最初写成了绝对下限（`≥5` 行 + 25%），用户指出违反本项目"帧里有多少用多少"的契约（单边界页也必须能拼），且用严格小于做像素判别会被空白区的采样噪声骗过（real-2 帧 1047）。改相对规则后在 real-2 上远放置同样为 0，同时 `a_shrunk_box…` 这类"跳变落在画布边缘/梳齿画布"的合法远放置不再被误拒。
  - 回归测试 `a_far_prediction_does_not_shrink_the_guard_band`（last_delta 740 + trend 537 时 +17 的普通步仍要被找到）与 `a_far_placement_needs_more_than_a_sliver_of_evidence`。
  - 实测：real-2 上 |delta| ≥ 帧高的错位 6 → **0**；七份旧语料逐项与基线相同；默认 221+243、legacy 220、trace 组合全过。
- **Prevention**：
  1. 窗口语义（在哪搜）和平局偏好（并列时选谁）必须分开传。共用一个参数时，"预测离 pos 很远"这种状态会静默把一个阶段清空——而且 trace 里该阶段连一行都不会打出来，看起来像"内容不可匹配"而不是"没搜"。
  2. 给一类放置加置信度旁路（ratio escape）时，要同时问它允许的**绝对**代价上限和它在什么内容上校准。0.25 的远匹配不是运动模糊；旁路的适用范围（局部/远）和上限要一起写进契约。
  3. `MISPLACED` 汇总把运动模糊帧也算进去（修复后接受更多、该项反而变大），不能当唯一指标；判断"错位修没修好"要看 |delta| ≥ 帧高的远放置数和逐帧 err。
  4. 抓语料时选区里有大片空白是**真实**形态（长页面就是有空档），它暴露的正是"低信息帧 + 重复内容"这条路径；回放工具的 `no-boundaries`/`no-candidate` 长串不是噪声，是引擎在诚实地拒绝，错的是偶尔放行的那几帧。

### 34. "记录的行号"必须写明属于哪个坐标系：引擎的页坐标会被恢复路径重新定基，拿它去和画布像素对位就是自欺

- **Context**：用户追问"我们怎么知道哪一帧应该接受、哪一帧应该拒绝？有没有标准答案？"为回答它去核对 `replay-frames` 的逐像素回投影判据，发现 `real-2` 的基线 `230 接受 / 200 MISPLACED / 9 位移条带` 不是可信测量。直接证据：帧 44 的回投影按记录行 `683` 计算，与画布均差 **19.56**；同一帧按内容全画布搜索落在 **3203**，均差 **0.00**。230 个接受帧里 154 个的记录行都不是内容所在行（最大偏差数千行），有的甚至为负（`-937`，落在画布外，`reprojection_band_cost` 直接跳过 → 代价记 0）。
- **Root cause**：判据把 `last_engine_top() - canvas_origin()` 当作"该帧在最终画布中的行"。这只在同一坐标系里成立。引擎的页坐标在两类路径上会被**重新定基**：`push_geometry_frame` 用 `frame_y`（像素画布行，随向上生长被 relabel）推导引擎的 top；两条恢复路径（`find_dirty_overlap_recovery` / `find_nomatch_recovery`）把帧写在恢复算出的位置，却告诉引擎它还在 `candidate_rect.y`，再靠 `canvas_origin = candidate_rect.y - new_rect.y` 把两套坐标"接上"。每次接续都是一次整体平移，于是早先记录的 `logical` 与最终 `canvas_origin` 不再对应——记录行可以在会话中漂移几千行再漂回来。
- **Two production bugs found on the way**（都不是工具问题，已修）：
  1. `push_geometry_frame` 的 `engine_top = frame_y + new_crop.y`：像素行被向上生长改写，而引擎的已存行不会被改写，所以一次选区编辑会把引擎的页坐标整体平移 `-canvas_origin` 行。宽度编辑会 reset（凑巧无害），**高度编辑不 reset**，正是契约要求"高度 resize 不动已存行"的那条路径，实际上被平移作废了。改为 `last_engine_top + delta_y`：上一帧的页坐标加上选区自身的位移，与像素画布无关。横向放置分支里的 `last_engine_top = applied.y; canvas_origin = 0` 同理，改为 `applied.y + canvas_origin`。
  2. `EdgeCanvas::write` 在**空画布**上收到负的首次 top 时静默不写：`shift_forward` 对空画布提前返回，`start = top - origin_row < 0`，每一行都落在负索引被 `continue` 掉。之前没人踩到，是因为引擎的 top 一直是 ~0；修好 (1) 之后 `real-2` 的高度编辑后 800 帧连续 no-match（引擎画布 `filled_lo=MAX`）。空画布时直接 `origin_row = top`。
- **Correction**：
  - 判据改为**按内容定位**：`locate_in_canvas` 的最佳行直接作为该帧的行（`Located.row`），不再"除非明显更好才用"；远放置判据改比内容行与邻居内容行（不再用记录行），条带判据也相对内容行。
  - 记录行与内容行的偏差单独报一行（`placements whose recorded row is not the content row`），它是"引擎坐标被重新定基"的诊断，不是错位。
  - 修正后的基线：real-1 204 接受 / 远放置 0 / 条带 0 / 未覆盖 0；real-2 230 / **0** / **1** / 0（记录行偏差 154 是诊断项）；real-3 65 / 0 / 0 / 0；其余六份语料不变（real-long 97、real-scroll 7、mini 3、pipeline-test 7、pipeline-bad 7、lowcontrast-2b 78）。
  - 回归测试 `a_selection_edit_keeps_the_page_row_of_a_canvas_that_grew_upward`：先向上长 600 行，再做宽度编辑（reset 后首次提交为负 top），再做高度编辑（不 reset），每一步断言 `last_engine_top() == 页面行`，最后继续滚动仍能接受。分别撤掉两个修复，测试都会在对应断言失败。
- **Prevention**：
  1. 任何"绝对行号"在跨帧使用时，先问它属于**哪个坐标系**、这个坐标系会不会被 reset/恢复/编辑重新定基。会，就只能在同一段内比较，或者改用内容定位（像素说话）。
  2. 用"记录位置"验证"实际位置"时，先做一次**同帧自证**：该帧在自己的记录行上是否真的零代价？`real-2` 的帧 44 一查就破（19.56 vs 0.00），200 这个数字根本不该进基线。语料的验证工具也要有这种自证用例。
  3. 一个"静默不写"的分支比 panic 危险得多：`write` 的负索引 `continue` 让引擎空转 800 帧而无任何报错。凡是"跳过一行"的循环，都要有"一行都没写"的断言或测试。
  4. 动态内容（流式输出的聊天界面）不能作为静态马赛克来验证：同一页面行两次经过时像素本来就不同。`real-2` 的 201/230 帧在最终画布上找不到 ≤2 的拟合，这是内容变了，不是拼错了；这类语料只能用**时间维度**的判据（相邻帧穷举 delta、连续性、覆盖）。

### 35. 平局集合不能"就近选一个"然后继续往下串：它切断的是全局坐标，不是这一步

- **Context**：为回答"哪一帧该接受、哪一帧该拒绝"，写了 `truth-frames`（`corpus.rs` 是它和 `replay-frames` 共用的语料读取）。第一版把每一对相邻帧的**平局集合**里"最接近上一步"的成员选出来串成整页。
- **Root cause**：平局意味着这一步**没有答案**，而不是"答案里挑一个"。在 `real-2`（大片空白、重复行）上，`real-2` 的 1290 对里有 249 对多解；每挑一次就累加一次猜测误差，页面被拼成 **9 276 行**（真实约 3 500 行），之后每个 run 的共识画布都建在错误的绝对位置上，287 帧被判成 no-consensus——**是工具的漂移，不是语料**。
- **Correction**：
  - 只有平局集合大小为 1 的相邻对才推进页面；多解的那一帧标记 `ambiguous` 并**开始一个新的 grounded run**。run 内所有相对位置是精确的，共识画布也只由该 run 的帧构成。`real-2` 变成 250 个 run（最大 374 帧），974 determinate / 249 ambiguous / 68 no-consensus，0 inconsistent。
  - 共识残差用**中位数**而不是均值，并且先逐帧拟合 gain/offset：均值 + 固定亮度会把 `real-long` 的 sticky header（每帧都在同一屏幕行，因此落在不同页面行）判成 2.4–3.4 的残差、把 `real-3` 亮度跳变前后的两套渲染互相指控（27 帧 unplaceable）；中位数忽略少数派，gain/offset 消掉整帧亮度/伽马变化，剩下的才是结构差异。
  - 逐帧归一化（每帧拉到同一标准差）**试过，是错的**：它放大低对比页面的噪声，`real-long` 反而 35 帧 no-consensus、`pipeline-test` 出现假 ambiguous。归一化必须来自拟合，不能来自逐帧缩放。
- **Prevention**：
  1. 平局 = 未知量。要么把未知量作为区间/集合向上传播，要么切断坐标系；绝不"取最近的那个"继续累加。
  2. 全局一致性判据必须 leave-one-out（共识不能包含被检验帧自己），否则放错的一帧会给自己投票。
  3. 残差统计量要按真实语料的失败模式选：sticky 头尾、整帧亮度跳变、流式内容变化都会让"均值绝对差"失去意义；中位数 + 仿射拟合是能同时容忍三者的最小组合。
  4. 工具的结论要能自证：`pipeline-test`（合成、内容逐行唯一）必须 8/8 determinate；它一旦不是，先怀疑工具而不是语料。

- **Global truth tool + documentation maintenance (2026-10-24)**: added `truth-frames` (see lesson 35) and moved corpus reading to `src/corpus.rs` so `replay-frames`, `truth-frames` and the docs share one manifest parser. Maintenance pass in the same change: deleted the seven per-corpus `truth.tsv` files (nothing read them; they were generated by a script that no longer exists and were stale), rewrote `testdata/frames/README.md` around on-the-fly truth (`replay-frames --exact` + `truth-frames`), corrected the user-facing README's refusal patience (eight → five, ~170 ms), annotated the pooling write-up in `docs/performance.md` (its 200→127 "misplaced" evidence was the coordinate artefact of lesson 34, not a pooling result), and updated `REFUSAL_PATIENCE` in `docs/edge-stitch-design.md`. Local package `0.1.0-37` built from `51a614a` (tarball sha256 `3356ea97…`) with `makepkg` (check() passing), installed over `0.1.0-36`; `pacman -Qkk` reports 0 altered files, and the packaged README matches the repository copy byte for byte.
- **Local install 0.1.0-36 (2026-10-24)**: HEAD `866a61f` (the engine page-row fix + negative first commit + content-located replay verification) packaged with the local recipe, pkgrel 36, installed with `pacman -U` over 0.1.0-35. `makepkg` with `check()` passed, `pacman -Qkk` reports 0 altered files, installed `/usr/bin/screenshot` sha256 `2c0af383…` and `screenshot-capture-frames` `ef2e36f1…` match the package exactly. This is the build that fixes the user-visible failure where a height-only selection edit late in a long capture left the matcher blind (red border, no progress): the engine's page row is no longer re-based by the pixel canvas, and a first commit at a negative row is written instead of silently skipped. Awaiting real-machine confirmation: scroll a long page, edit the box height (and width), and keep scrolling — placement and preview must continue frame by frame.

### 36. 同一块像素，两条渲染路径用了两种取整：损坏区域按 buffer 边界算，着色按 logical 像素算

- **Context**：用户报告普通截图模式下移动选区框会留下部分残留，长截图模式没有，并问"这部分代码逻辑不是共用的吗？"
- **Root cause**：**不是共用的**。普通模式是冻结帧路径：每个 buffer 只重画"变化了的 band"（`changed_selection_rects`），带宽由 `selected_buffer_rect` 用 **floor** 把逻辑框映射到 buffer 边得到；而 `draw_overlay_region` 判色时用 **floor(buffer→logical)** 的逆映射（`identity_scale` 之外的路径）。在 1.5× 之类的分数缩放下，这两个取整在框边缘可以差 1 个 buffer 像素：新的边框环有一像素落在 band 之外，于是旧的一像素线留在屏幕上。长截图走的是 live 渲染：有 preview 时整块 buffer 重画（`foreground_damage` 直接返回 full），所以永远看不到。身份缩放（buffer==logical）时两种取整相同，测试也一直是身份缩放，所以这个 bug 没被覆盖。
- **Correction**：当 overlay buffer 比逻辑网格更密时，`changed_selection_rects` 的每个 band 向外扩 1 个 buffer 像素（`outset_rect`，仍 clamp 到 buffer）；身份缩放不扩，保持"一步只画周长"的性能断言。新增回归测试 `dirty_redraw_erases_old_border_on_a_fractionally_scaled_output`：150×120 buffer / 100×80 逻辑、1.5×，先全量画旧框，再用新框的 band 增量重画，逐像素与全量重画比对——修复前在 (40,34) 一像素处失败（旧 dim 残留，应为新边框白）。原身份缩放测试 `dirty_redraw_erases_old_border_including_corners` 与面积断言 `a_one_pixel_step_damages_a_strip_not_the_whole_box` 保持通过。
- **Prevention**：
  1. 同一条几何既被"算脏区"又被"判像素"使用时，两边的取整方式必须写成同一个函数或同一个方向；只要一边 floor、一边 ceil/floor 不同相，边缘就必然差一像素，而且只在分数缩放下显形。
  2. 渲染回归测试必须在**非整数缩放**下也跑一遍：身份缩放下 buffer 和 logical 同格，所有取整差异消失，测试会给出虚假的安全感。
  3. 冷路径（冻结帧的增量重画）和热路径（live 的整块重画）不会互相暴露 bug；用户报告"只有某种模式才有"时，先确认两条路径的差异，而不是怀疑共享的像素规则。

- **Local install 0.1.0-38 (2026-10-24)**: HEAD `bd5b555` (normal-mode drag residue on fractionally scaled outputs + the `R` debug canvas view + four 4K shrink regression tests) packaged with the local recipe, pkgrel 38, installed over 0.1.0-37. `makepkg` with `check()` passed (231 tests), `pacman -Qkk` reports 0 altered files, installed `/usr/bin/screenshot` sha256 `ebb795bc…`. Awaiting real-machine confirmation of two things: moving the selection box in **normal** mode on a fractionally scaled output must leave no thin line behind (the regression test reproduces the old failure at 1.5x), and pressing `R` in long mode must show the stitched canvas inside the box with an amber border while capture is paused. **Correction (same day, user-confirmed)**: the "striping" in that report was *not* a stitching artifact and had nothing to do with long capture. It happens in **normal mode during the initial drag, before the mouse button is ever released**, only while the box is **shrinking**, and only under rapid pointer motion — i.e. exactly the frozen-overlay dirty-region path fixed in this build (`changed_selection_rects` outset on fractional scale, lesson 36). The user confirmed on 0.1.0-40 that it no longer reproduces. The 4K corpora were therefore relevant only to the long-capture work, not to this symptom.

### 37. 只存「变化幅度」的描述子 + 绝对颜色门限，在低对比度长条带上会把暗带贴到亮带上，并且一次错写就永久停摆

- **Context**：用户截图给出一种真实页面——近黑的大块横条，两条带的亮度只差 4-12 级，边缘很少（整屏可能只有一两条），并说「实际测试拼不上」。构造同样的页面（768 宽、条带 180-450 px、抖动使页面不是严格周期）回放：单边界视口（700 高、条带 450/140、步长 40）会先写出 4 次错误位置，随后 45/80 帧全部拒绝，画布停在真实高度的一半。
- **Root cause**：三件事叠加。
  1. **描述子只有幅度**：`EdgeLadder` 存的是 `|dL/dy|` 量化到 0/1/2，暗→亮和亮→暗完全一样。把一帧向下挪一个「周期」后，暗带落在画布的亮带上，结构代价仍然是 0。
  2. **颜色门限是绝对的**：`EDGE_MAX_COLOUR_DIFFERENCE = 30` 是按普通内容（亮度范围 ~200）标定的；这种页面的整个范围只有 4-12，颜色校验在数学上无法区分明暗互换。
  3. **margin escape 放大了薄证据的错**：guard 的胜者只有 2 行可比（`used=2`）、代价 0.1667，但次优差 3 倍，`second/best ≥ 2.5` 把它当成「运动模糊」放行；真正的正确位置只有 1 行可比（低于 floor）所以根本没进候选。写进去的是重复内容，而画布一旦被写错，后续帧拿到的「画布证据」本身就是错的——引擎再也找不到 0 代价的位置，永久 `NoMatch`。
- **Correction**：
  - 新增 `boundary_directions_agree`：当一次接受所依据的可比行数 ≤ `EDGE_SIGN_CHECK_MAX_USED = 8` 时，逐条边界比较**帧与像素画布的行亮度变化方向**（同一条边在正确偏移和分数缩放重采样下方向不变，明暗互换则方向相反）。方向不符 → 拒绝，帧落到 thin 阶段；thin 要求代价恰好 0、唯一、整块重叠像素 ≤1.0，正好能接住正确位置。只在竖直轴做（横向放置是稀有兜底，且捕获本来就是竖直的）。
  - `thin_continuation` 保持在最后。试过把它移到 guard 之前（「事实先于拟合」）：`real-4-4k` 从 447 接受 / 2 远放置变成 570 / **196**，因为它的终端重复行在 basin 内给出多个完美候选，而 thin 的唯一性判据只在 basin 外找次优。顺序是有语义的，不是风格。
  - 会话 gain 不再由「第一帧的峰值」一锤定音：第一帧完全没有边界（峰值为 0）时 gain 保持未决定，每个 ladder 先按自身峰值缩放，直到真正写入一帧有边界的帧；在此之前画布只有 0 行，任何标尺都不会与之冲突。注意这**不能**救「整屏无特征起步」——那段滚动在像素上不可观测，测试 `a_capture_that_starts_on_a_featureless_screen_is_not_guessed` 固定「宁可不拼也不猜」。
- **实测**：新测试 `a_continuous_low_contrast_band_pattern_stitches`（3 种条带 × 4 种视口/步长，逐像素等于页面）与 `a_band_page_with_one_readable_edge_still_stitches` 通过；把方向检查短路成 `true`，单边界测试在第 31 步失败（放在 1370，应为 1240）。语料：real-1 204/0、real-2 230/0、real-3 65/0、real-long 97/0、real-5-4k 542/0 全部逐字节不变；real-4-4k 447 → 438 接受，远放置仍 2、条带仍 45（少掉的 9 帧原本靠 2-3 行的 margin escape 写进去，现在被拒绝）。试过「把颜色门限按帧亮度范围缩放到 0.5×」：banded 页面能修好，但 `real-4-4k` 直接崩到 196 远放置——1.2× 重采样的正确位置本身就有几个单位的颜色差，和低对比度页面的明暗差同量级，相对门限无法区分。方向检查没有这个问题。
- **Prevention**：
  1. 一个判据如果按「普通内容」标定，就要问它在内容**自身信号幅度**下还剩多少判别力。这里 30 对 4-12 的页面等于「永远通过」。
  2. 描述子为了鲁棒性丢掉的信息（这里是方向），要在**最后一道像素判据**里补回来，而不是靠调门限。方向在分数缩放重采样下稳定，是这里唯一稳定的判别量。
  3. 薄证据的错误不是「一帧损失」而是**永久停摆**：画布被写错后，错误内容本身成为后续匹配的证据。任何放宽薄证据的旁路（margin escape）都要先问「它最多能读几行」；实测真实运动模糊的 escape 用 116-190 行，而这里只有 2 行。
  4. 阶段顺序也是语义：把「完美但唯一性只在 basin 外检查」的 thin 提前，会让周期内容的 basin 内重复行被当成唯一解。改顺序必须跑全部真实语料。

### 38. 散文里的基线数字会漂移，因为验收是一个只有人眼在比的 shell 循环

`real-4-4k` 在 `testdata/frames/README.md` 与 AGENTS 里长期写着「447 接受 / 0 远放置」，而教训 37 落地时已经把它变成 438 / 2；`real-2` 写着 303 歧义对 / 241 次拒绝对，实测是 296 / 238。两处数字都在文档里，代码里的那一次改动没有任何机制去改它们。

- **根因**：基线有两个散文副本，没有一个可执行的真源；每次验收是 `for d in ...; do replay-frames; done` 然后肉眼比对，漏改不会被发现，而且没人愿意每次把 11 个数字重抄一遍。
- **纠正**：`src/bin/verify-corpora.rs` 把基线写进代码（一处表），并行跑完全部语料，任一不符打印该语料尾部并非零退出；`README` 与 `AGENTS` 只指向它。第一次运行就抓到了上面两处漂移。
- **Prevention**：
  1. 任何「当前基线 / 当前数字」只能存在一个可执行的真源里；文档里出现第二份就会漂，尤其是需要人工重抄的表格。
  2. 改动如果按设计改变接受数（例如方向检查让 9 帧被拒），必须同一次改动里更新那张表——表的 diff 是这类变化的唯一审计点。
  3. 验收脚本要打印「实际 (期望)」并给非零退出码，否则它在 CI 或习惯里都等于不存在。

### 39. 零位移的「接受」被当成了一次方向观测，导致停顿期每帧都跑一遍水平搜索

`real-5-4k` 的 push p95 是 12.1 ms，先按最像的原因（拒绝路径的 anchor 整幅扫描）去查，但该语料 **0 次拒绝**。新的 benchtop 归因（最慢 5 帧 + 逐阶段分解 + 逐轴 trace）显示：115 个**被接受**的帧，每个都在 `axis Horizontal primary` 上花了 8.7 ms，答案全是 `delta (0,0)`。

- **根因**：`commit_accepted` 无条件把 `match_info.direction` 写进方向记忆。`real-5` 在第 317 帧把选区横向挪了一下（合法地记为水平冲量），此后画面进入停顿（像素在原地变化：光标/重绘），每帧都被水平轴"接受于 0 位移"；而 0 位移的方向仍被记录为水平，于是下一帧又问水平轴。水平匹配器每次要从像素重建两份描述子（`session_gain_on` + `from_source_on` + 画布条带），8.7 ms 全部花在这里。
- **纠正**：零位移不是冲量——`commit_accepted` 收到 `moved`，为 false 时清空方向记忆（与「resize delta 0 清空记忆」同一条规则）。放置结果、接受数、全部 11 个语料基线不变；push mean 2.50 → 0.83 ms、p95 12.14 → 1.54 ms、UI 线程 2.86 → 1.17 ms。测试 `a_zero_delta_acceptance_clears_the_direction_memory` 在去掉修复后失败。
- **Prevention**：
  1. 一个观测若不含某维信息（0 位移不含方向、resize 不含方向），就不能把它写进那一维的状态。写之前先问「这次观测真的关于它吗」。
  2. 尾延迟必须先归因到具体分支/阶段再优化；"最像的原因"在这条语料上完全错了，按它去改 anchor 只会白花时间。
  3. 测量工具的字段必须真的被生产路径填上：`StitchProfileBreakdown` 的多数阶段只在 legacy 路径里计时，这让 shipped 路径的分解长期全是 0，"没有热点"其实是"没有测量"。现在 `frame_prepare`/`canvas_match` 由 shipped 路径填写。

### 40. 为了并行而先复制一遍，等于把要省掉的串行成本原样付回去

预览窗口转换（`image_from_stitched_window_reusing`）是最后一个逐帧单线程 pass。最直觉的并行方案是「先把窗口的行快照到连续缓冲，再多线程转换」——但这一步拷贝本身就是 25 MB 的串行内存流量，恰好是并行要省掉的那部分，净收益接近零。

- **做法**：让 `CanvasStore` 在**一次借用内**把整段 tile 解压好（`with_resident_rows`），再把 `&[Tile]`/`&[bool]` 切片交给调用者。这个视图是 `Sync` 的，scoped 线程可以直接读行切片——没有拷贝，也不需要给 `pixel` 热路径加锁（per-tile `Mutex` 会让重复判定的采样路径每像素一次加锁）。范围无法常驻时（窗口比工作集预算还大，touch 过程会驱逐自己）返回 `None`，调用者退回串行读，而不是悄悄输出透明行。
- **实测**：3840x2160 预览 2.9 → 1.9–2.1 ms（1.45×），`real-5-4k` 0.36 → 0.24 ms。收益停在 1.5× 是因为这 pass 已经是内存带宽瓶颈：三种 `expand_row` 写法（逐字节展开、u32 store、12→16 字节 word swizzle）单线程实测 4.2 / 5.6 / 4.3 ms，说明字节重排不是瓶颈，继续换写法没有意义。
- **Prevention**：
  1. 并行化的第一步是问「这块数据能不能**不复制**地被多个线程读」，而不是「怎么把复制并行化」。所有权/借用设计（把只读切片交出去）通常比拷贝便宜一个数量级。
  2. 加了线程之后先看带宽：如果单线程已经跑在十几 GB/s，线程数带来的收益会远低于核心数，别再为 1.2× 继续折腾。
  3. 并行路径必须有逐字节等价测试和「不可并行时的确定性回退」，否则一个偏移错误会以"行列错位"的形式悄悄进入预览。

### 41. Corpus-trained PGO lost to CPU-specific codegen on the pixel pipeline

- **Context**: Asked whether compiling with profiles from the real capture
  corpora makes the stitcher faster, `v0.2.0` was rebuilt three ways (PGO with
  LTO-instrumented training, PGO with no-LTO training, PGO trained without the
  widest corpus) and measured with `stitch-bench` on five corpora, three
  interleaved runs each.
- **Root cause**: The hot loops are pixel and memory-bandwidth loops with almost
  no unpredictable branches, and `lto = "thin"` + one codegen unit already
  inlines across modules. PGO can only improve layout/inlining; the available
  gain was SIMD width, which it does not change. Its block layout also cost a
  few percent of p95.
- **Correction**: PGO was **not adopted** (`push` mean +0-5%, p95 +1-10%;
  preview unchanged). `-C target-cpu=x86-64-v3` / `native` was measured as the
  separate lever that does help (`push` −20 to −37%, p95 −15 to −33%). From
  0.2.1 the x86_64 release/AUR binaries use v3, with a `-x86_64-generic`
  fallback asset and a README note, because it raises the supported CPU
  baseline.
- **Prevention**: Name the technique before testing it — PGO (FDO) changes code
  layout from execution counts; it cannot widen vectors. Measure both separately
  against the shipped profile, with interleaved runs, and record the negative
  result so the experiment is not repeated. Details:
  `docs/performance.md`, "build-flag pass".

### 42. x86-64-v3 is an ABI level, not a performance switch

- **Context**: After measuring `-C target-cpu=x86-64-v3` as the real performance
  lever (PGO was neutral), the release policy changed to v3 x86_64 binaries.
- **Root cause**: x86-64-v3 means the CPU unconditionally provides AVX, AVX2,
  BMI1/2, F16C, FMA, LZCNT, MOVBE and OSXSAVE — not "the compiler may use them
  when available". A binary built for it executes those instructions everywhere,
  including in `main`, so an unsupported CPU dies with `SIGILL` (illegal
  instruction) before any fallback could run. The compiler cannot emit a
  runtime check for the whole crate.
- **Correction**: Publish the v3 asset as the default x86_64 build, plus an
  `-x86_64-generic` asset and a README note stating the requirement (Haswell
  2013 / Excavator 2015 or later). aarch64 is unaffected. The AUR package
  (0.2.1-2) lists both x86_64 sources with their checksums, keeps `noextract`,
  and lets `prepare()` extract the one the local CPU can run; `.SRCINFO` stays
  honest because both sources are declared, and only one binary is installed.
  Detection must accept AMD's `abm` in place of Intel's `lzcnt`.
- **Prevention**: When changing `target-cpu`, treat it as a change to the
  supported CPU baseline, not as a compiler flag: ship a generic fallback, say
  the first supported generation in the README, and never claim `arch=('x86_64')`
  compatibility for a v3 binary without that note.

### 43. 与外部实现对比时的两个判据错误：并行采集的计时，和按列名猜语义的落位表

- **Context**：用户要求把当前引擎与 DMS 再对比一次。复测产出 `docs/dms-stitch-comparison.md` §16 与常驻判定脚本 `tools/dms-cmp/analyze.py`。过程中犯了两类错，都在结果里留下了可察觉的痕迹。
- **错误 1：计时与被测负载并行采集**。为了"省时间"，DMS 批跑与本实现的 `replay-frames` 计时链同时进行（8 核机）。DMS real-1 均值 0.320 ms；空载复测 **0.185 ms**，差 1.8×。若直接引用，会把"性能差距已消除"的结论写成"差距 1.8× 消除不彻底"。
- **错误 2：判读 `placements.tsv` 时按列名猜语义**。harness 把 seam 行记成 `placed=false`（`pushFrame` 失败转 `seamAppend` 时 `placed` 未置位），但 `seamAppend` **确实推进了 anchor**。第一版分析脚本在"未放置就沿用旧 anchor"与"seam 后按当前 anchor"之间各取一半，把 seam 之后正确重放的 8 帧误判成 CONTRA（ok 51/CONTRA 22 ↔ ok 43/CONTRA 30，同一份数据）。更深层：进入 seam 的前帧必是拒绝帧，**拒绝帧的 anchor 不再描述该帧内容**，其后任何"相邻对"的 anchor 差都跨了多帧位移，拿单对真值去判就是自欺。
- **Correction**：①计时全部作废，空载顺序重测两侧；②判定脚本引入显式锚链状态（`anchored`）：放置/seam 重新锚定，dup 在前帧锚定时保持，拒绝帧断链；断链后的重新锚定放置**单列计数，不判**；③把"seam 行 placed=false 但 anchor 前进"写进 `tools/dms-cmp/README.md`，判读以状态机为准。
- **实测（修正后）**：real-1 DMS ok 51 / CONTRA 22 / STALE 15 / DUP-DROP 296 / 断链放置 13，严格对像素丢失 48.7%；8 个真实语料中 DMS 在 6 个上静默丢失 37–100%。修正前误判的 8 帧全是 seam 后的正确重放。
- **Prevention**：
  1. **计时采集必须空载顺序**；并行跑出的数字即使"看起来合理"也整体作废，不挑着信。
  2. 判读外部工具的转储文件前，先从它的**生产者**（状态机/写出代码）推导每一列的真实语义——`placed=false` 且 anchor 前进是本例；列名是标签不是不变量。
  3. 用相邻对真值判定时，先问"参考点的锚还描述参考帧的内容吗"；拒绝/seam/编辑都会断链，断链后的第一次放置不可判，**计数而不是猜**。
  4. 对比脚本要进仓库（`tools/dms-cmp/analyze.py`）而不是留在 /tmp——本次第一版的两个错误若不可回放，就无法被 review 出来。

### 44. Release archives were not reproducible, and the AUR pinned a hash of a file nobody downloads

- **Context**: Publishing 0.2.2, the AUR `sha256sums` failed `makepkg`'s validity check even though the uploads had supposedly succeeded. Two separate mistakes hid behind one symptom.
- **Root cause 1 — non-deterministic packing**: archives were built with a bare `tar czf`. gzip stores the packing time in its header (and by default the member name), so two packs of identical content have different bytes and different hashes. The same content packed at 18:31 and 18:38 differed by 534 541 of 536 829 bytes while every unpacked file was identical (`d8bd48de…` both times) — the mtime sits at the head of the deflate stream, so changing it shifts the whole stream. I misread this as "GitHub repacked the upload"; it did not.
- **Root cause 2 — hashing the local file instead of the published one**: the x86_64 archives pinned in the AUR were still the 17:18 uploads. A re-pack attempt at 18:29 used a broken `${rest%:*}` split, so four `cp` calls failed and only x86 archives were produced; I believed a fresh set had been re-uploaded. The published assets' `created_at` proved otherwise (x86: 09:18Z, aarch64: 10:34Z). A local hash and a published hash can only agree by luck.
- **Correction**: added `tools/package-release.sh`, which pins every source of variance (`tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner`, `gzip -9n`), ships `--check-repro` (packs twice, asserts byte equality) and `--verify` (downloads the published assets and compares them against a fresh deterministic pack), and re-pinned every AUR `sha256sum` from the downloaded files, each verified by a real `makepkg -f` run.
- **Prevention**:
  1. **Never hash a locally built archive into a PKGBUILD.** Order is upload → download → hash → pin, and the pin is only trustworthy after `makepkg` actually validated it.
  2. **Any archive consumed by a hash must be packed deterministically**, and that must be enforced by a tool that self-checks (`--check-repro`), not by remembering the flags.
  3. `--clobber` re-uploading the same names is not evidence that the bytes changed; the release API's `created_at`/`updated_at` is. For 0.2.2 the assets were reported "uploaded" and had the old timestamps — checking the metadata first would have caught it.
  4. A feature that is not scripted is not a process: this branch had no packaging script at all, so each release re-derived the flags by hand. The script is the fix; keep it the only way assets are produced.

### 45. The 0.2.2 release shipped the `plain` binary inside the `niri` package, and nothing noticed

- **Context**: A user on X19 (`screenshot-niri 0.2.2-1` from the AUR) reported that long capture does not exist: `--long` is rejected and `--help` advertises "region and full-screen capture" — the plain variant — while `/usr/share/doc/screenshot-niri/README.md` from the same package documents long capture at length. `screenshot --version` printed `0.2.2`, so the version looked right.
- **Root cause**: the packer took its binaries from `target/<…>/release/screenshot` — whatever those directories held — and its `README.md`/`LICENSE` from the *current working tree*. The reflog for 2026-11-10 shows the working tree being switched to `plain` at `19:05:35`, the plain binary being built at `19:07:45/51/57`, the assets uploaded at 19:09 (asset `created_at` `11:09:40Z`), and the tree switching back to `niri` at `19:10:04`. Both branches carry `version = "0.2.2"`, and the packer checked neither branch nor feature set, so "plain binary + niri README + 0.2.2" was a valid-looking release. Verified after the fact: the `v0.2.2-niri` x86_64 binary is **byte-identical** to the `v0.2.2-plain` one (`d79807dc…`), and likewise aarch64 (`ea043cf6…`); the mirrored bug also shipped the **niri README inside both `plain` 0.2.2 assets** (`screenshot-plain-0.2.2` README = niri README `8f0fce11…`).
- **Correction**: rebuilt all three assets from the `niri` branch (x86_64 with `RUSTFLAGS="-C target-cpu=x86-64-v3"`, x86_64-generic and aarch64 at the architecture default) and re-uploaded them to `v0.2.2-niri`; the AUR `sha256sums` were re-pinned from the downloaded files and validated by a real `makepkg -f`. `tools/package-release.sh` now refuses the combination instead of trusting it: the checkout must be the branch the package names (or the exact `v<version>-<variant>` tag) with `README.md`/`LICENSE` unmodified; every binary must be an ELF of the machine its label claims; every natively runnable binary must print `screenshot <version>` and show its variant's own help markers while showing none of the other variant's; binaries must be newer than the newest tracked source file; two labels may not share one binary; and each finished archive is unpacked again, its binary re-probed and its README/LICENSE compared byte for byte with the tree. `--variant` is derived from `--pkg` (`screenshot-niri` → `niri`).
- **Prevention**:
  1. **A version string is not evidence of content.** Check a release artifact by what it *does* (`--help` markers, `--version`), not by the number in it — and check it after unpacking the archive a user downloads, not just the input file.
  2. **Never let one tool read inputs from two different trees.** The binary and the README came from different checkouts; the tool must pin which checkout it is packing and refuse to run from another.
  3. **Branch names are load-bearing when two variants share a version number.** The packer's first check is now `branch == variant`, which is exactly the state that was silently wrong for 28 minutes.
  4. When a mirrored pair of branches exists, the same mistake exists in both directions: after fixing `niri`, audit the `plain` assets too (both of its 0.2.2 assets carried the niri README).

### 46. Exact RGB matching is a useful special case, but copying every vertical overlap costs more than scoring edges

- **Context**: Two colours with the same weighted luminance (`[150,0,0]` and `[0,77,0]`) made a uniquely moving pattern look flat. The original stitcher returned `Pending` at the first step. A bidirectional prefix/suffix search on one RGB line followed by byte verification fixed it, but trying this on every frame raised 3840x2160 synthetic vertical push mean from 3.79 to 5.31 ms (median of three, v3).
- **Root cause**: Vertical conversion already builds the descriptor means. When clean frames overlap almost completely, verifying the candidate reads nearly two more images. Horizontal placement instead normally needs to build both descriptors from scratch.
- **Correction**: Try the proof before horizontal descriptor construction and only for an empty vertical ladder. Require a unique shift over both directions including short legal rivals, at least half a viewport in common, and every RGB byte of the canvas intersection present and equal. Stream the horizontal fallback in row order and use the converted means when seeding the next vertical column.
- **Prevention**: Measure both directions independently with `stitch-bench --synthetic` and `--horizontal`; also check real captures. Test exact shifts against exhaustive search including periodic ties, an off-line changed pixel, holes and a reversal on equal-luminance colours. Compare the packed fallback with independent scalar scores, including a thin re-read of the guard window.

## Verification Memory

- **Release 0.2.2 rebuilt (2026-11-18)**: the three `screenshot-niri` 0.2.2 assets were rebuilt from `niri` HEAD `69b373e` after the mixed-variant failure (lesson 45) and re-uploaded to the same release tag; the AUR `sha256sums` were re-pinned from the downloaded files. `tools/package-release.sh` gained the variant/source/freshness/distinctness probes and the post-pack archive audit described above.

- **Release 0.2.1 (2026-10-24)**: niri HEAD `3076758`, tag `v0.2.1-niri`;
  plain `001817f`, tag `v0.2.1-plain`. README now documents `L` promotion of a
  normal selection to long mode. x86_64 assets are built with
  `-C target-cpu=x86-64-v3` and a `-x86_64-generic` fallback is published;
  aarch64 is generic. AUR packages updated to 0.2.1-1 with the v3 checksum and
  a pkgdesc note. Installed locally: `screenshot-niri-local 0.2.1-1` built with
  the same v3 flag, `/usr/bin/screenshot` reports 0.2.1, binary sha256
  `05e690cb…`, `pacman -Qkk` 0 altered files.
- **Release 0.2.0 (2026-10-24)**: niri HEAD `220c506`, tag `v0.2.0-niri`;
  plain tag `v0.2.0-plain` at `463788b`. GitHub releases carry x86_64 and
  aarch64 tarballs (`screenshot-niri-0.2.0-*.tar.gz`,
  `screenshot-plain-0.2.0-*.tar.gz`), built from the release commits and
  stripped; the AUR packages `screenshot-niri` and `screenshot-plain` were
  updated to 0.2.0-1 (prebuilt sources, new sha256 sums). Branches and tags
  pushed to GitHub and Gitee; `plain` replaced the pre-rebuild branch
  (`7bc8175`) with a force-with-lease push.
- **Local install 0.2.0-1 (2026-10-24)**: HEAD `220c506` packaged with the local
  recipe (pkgrel 1), `makepkg` `check()` passed, installed over 0.1.0-48;
  `pacman -Qkk` reports 0 altered files (11 total), `/usr/bin/screenshot`
  reports `screenshot 0.2.0`, binary sha256 `f5e62be4…`.
- **Local install 0.1.0-48 (2026-10-24)**: HEAD `209b397` (LZ4 tile-store audit: `pack`'s doc no longer claims a never-larger result, an unpack failure now debug-asserts and logs instead of vanishing, `memory_report`'s `logical_bytes` documents the grid it measures; `stitch-bench` prints empty/resident/packed tile counts; axis-fallback truth table test) packaged with the local recipe, pkgrel 48, installed over 0.1.0-47. `makepkg` with `check()` passed (261 tests), `pacman -Qkk` reports 0 altered files (11 total), installed `/usr/bin/screenshot` sha256 `209b3972…`. Audit A/B: lz4 halves the resident canvas (real-1 7.5 vs 15.8 MB, real-long 14.6 vs 33.4 MB) at the same push mean and +0.3-0.6 ms p95 on the largest corpus; `real-5-4k` packs nothing.

- **Local install 0.1.0-47 (2026-10-24)**: HEAD `8841fa2` (`push_frame_sources` split into `begin_frame` / `initialize_frame` / `duplicate_gate` / `prepare_frame` / `choose_axis` / `apply_placement`, with `PreparedFrame` / `AppliedPlacement` carrying the ownership that used to force three locals into one scope) packaged with the local recipe, pkgrel 47, installed over 0.1.0-46. `makepkg` with `check()` passed (260 tests), `pacman -Qkk` reports 0 altered files (11 total), installed `/usr/bin/screenshot` sha256 `8b546269…`. Behaviour-neutral: all 11 corpora identical, clippy 45, `real-5-4k` push 0.82 ms / preview 0.24 ms.

- **Local install 0.1.0-46 (2026-10-24)**: HEAD `51cf351` (`docs/stitch-logic-tree.md`; four drifted comments fixed; the unreachable `find_nomatch_recovery` + `recover_stale_*` path deleted — behaviour-neutral, all 11 corpora identical) packaged with the local recipe, pkgrel 46, installed over 0.1.0-45. `makepkg` with `check()` passed (260 tests), `pacman -Qkk` reports 0 altered files (11 total), installed `/usr/bin/screenshot` sha256 `cffaaff1…`.

- **Local install 0.1.0-45 (2026-10-24)**: HEAD `5edd125` (geometry-edit overlap scored through views instead of two 5 MB copies; `stitch-bench` prints the breakdown of all five slowest frames; the ad-hoc geometry stage trace removed) packaged with the local recipe, pkgrel 45, installed over 0.1.0-44. `makepkg` with `check()` passed (260 tests), `pacman -Qkk` reports 0 altered files (11 total), installed `/usr/bin/screenshot` sha256 `90699b9f…`. Per edit the overlap score fell from ~6 ms to 0.06-0.52 ms and the worst frame allocation 34.6 → 31.3 MB; all 11 corpora unchanged. Remaining edit cost (reflow/commit/reseed) recorded in `docs/backlog.md` as measured-but-not-worth-chasing.

- **Local install 0.1.0-44 (2026-10-24)**: HEAD `206a1f1` (preview window conversion on up to four helpers via `CanvasStore::with_resident_rows`) packaged with the local recipe, pkgrel 44, installed over 0.1.0-43. `makepkg` with `check()` passed (260 tests), `pacman -Qkk` reports 0 altered files (11 total), installed `/usr/bin/screenshot` sha256 `2c5efe0c…`. Preview: 3840x2160 2.9 → 2.0 ms, `real-5-4k` 0.36 → 0.24 ms, all 11 corpora unchanged. Awaiting a real-machine 4K long capture (preview + axis fixes should both show as a steadier UI thread).


- **Local install 0.1.0-43 (2026-10-24)**: HEAD `ce758fa` (zero-delta acceptance no longer records an impulse; shipped-path profile stages filled; `stitch-bench` prints the slowest frames and their per-stage split; `verify-corpora`) packaged with the local recipe, pkgrel 43, installed over 0.1.0-42. `makepkg` with `check()` passed (259 tests), `pacman -Qkk` reports 0 altered files (11 total), installed `/usr/bin/screenshot` sha256 `9927ff4d…`. `real-5-4k`: push mean 2.50 → 0.84 ms, p95 12.14 → 1.57 ms, UI thread 2.86 → 1.19 ms; all 11 corpora still match their baselines. Awaiting a real-machine pass on a 4K long capture (the preview/axis changes should both show up as a steadier UI thread) and on a horizontal (snake) capture, which still pays ~8.7 ms per turn — recorded in `docs/backlog.md` P1.

- **Local install 0.1.0-42 (2026-10-24)**: HEAD `a35ea2c` (preview draw on four helpers + the tile budget raised when the selection widens + `stitch-bench` printing the finished canvas footprint) packaged with the local recipe, pkgrel 42, installed over 0.1.0-41. `makepkg` with `check()` passed (258 tests), `pacman -Qkk` reports 0 altered files (11 total), installed `/usr/bin/screenshot` sha256 `6b651d66…`. `real-5-4k` now keeps its 28.9 MB canvas resident (0 packed) and push mean is 2.50 ms; every corpus keeps its acceptance count. This is the build to test for a 4K long capture's preview smoothness and for the user's banded page.

- **Local install 0.1.0-41 (2026-10-24)**: HEAD `61dfe49` (preview draw on up to four helpers; the storage write path copies a span at a time instead of a pixel at a time) packaged with the local recipe, pkgrel 41, installed over 0.1.0-40. `makepkg` with `check()` passed (258 tests), `pacman -Qkk` reports 0 altered files (11 total), installed `/usr/bin/screenshot` sha256 `a3247a01…`. `split_preview_draw_matches_the_serial_pixels` proves the split draw is byte-identical to the serial one; at 4K it takes 6.29 → 2.40 ms (1:1 mapping) and 4.27 → 1.90 ms (scaled). Awaiting real-machine confirmation that a 4K long capture's preview now follows the scroll with less per-frame UI time (the draw was up to 6.3 ms per accepted frame on top of the push).

- **Local install 0.1.0-40 (2026-10-24)**: HEAD after the verification-speed work (one test target, `[profile.test] opt-level = 2`, content-keyed truth caches, and the tile working-set fix: `CanvasStore::default_budget` 8× a frame) packaged with the local recipe, pkgrel 40, installed over 0.1.0-39. `makepkg` with `check()` passed, `pacman -Qkk` reports 0 altered files (11 total), installed `/usr/bin/screenshot` sha256 `0508f965…` matches `$pkgdir`. This is the build in which a 4K-wide long capture no longer thrashes its own tile store — the user-visible effect is that `real-5-4k`'s per-frame cost drops from 181 ms to 2.4 ms and a capture that used to fall behind the 30 fps cap keeps up. Awaiting real-machine confirmation on a wide 4K selection: the preview must follow the scroll without multi-second stalls, and the finished PNG must be unchanged (the store's bytes are identical; only eviction changed).

- **Verification speed: three sources of repeated work (2026-10-24)**: the user asked which computations a verification pass repeats and how to make testing faster. Measured and fixed, in order of size:
  1. **The bin target re-ran the whole library test suite.** `src/main.rs` declared `mod app; mod cli; ... mod stitch;` itself, so every module's `#[cfg(test)]` block compiled and ran twice — 235 tests in the lib and 257 in the bin, ~12 s each (`cargo test` 26.7 s). `app`, `cli` and `clipboard` now live in the library and `main.rs` only calls `screenshot_rs_rebuild::app::run()`. One target, 257 tests, and the bin's tests are gone by construction.
  2. **The test profile was unoptimised.** These tests are pixel loops: 12.07 s at `opt-level = 0` vs 1.21 s at 2. `[profile.test] opt-level = 2` keeps overflow checks and debug assertions (`debug-assertions` is a separate switch), so the checked build is still what runs. Warm `cargo test`: **26.7 s → 1.36 s**.
  3. **The standard answer was recomputed on every run.** `replay-frames`'s exhaustive per-pair oracle and `truth-frames`'s pairwise/consensus verdicts depend only on the frames and parameters, never on the stitcher — the exact thing a before/after comparison changes. Both now cache in a content-keyed dot-file in the corpus directory (frame name/size/mtime in the key; `--refresh` forces recompute; `TRUTH_CACHE_VERSION` invalidates on a semantic change). Measured: `truth-frames real-1` **2.18 s → 0.002 s**, `real-3` 0.39 s → 0.001 s, byte-identical TSV; `replay-frames`'s oracle no longer costs CPU on reruns (small wall gain on `real-1`, where it ran on 22 cores, large on serial machines).
  Remaining repeat that is *not* cacheable: `replay-frames`'s reprojection check (4-26 s) locates each accepted frame's content in the canvas the stitcher just built. That answer changes whenever the stitcher changes — it is the independent measurement, not a repeated computation. The band check only scans `claimed ± BAND_WINDOW`, so it is not a second whole-canvas scan.
- **A 4K capture was thrashing its own tile store (2026-10-24)**: found while timing the replay above — `real-5-4k` took 180 s for 812 frames, push mean **181 ms** against the bench's 5.9 ms. `perf` put 66% in `Lz4Tiles::unpack` and 20% in compression. `CanvasStore::default_budget` was 4× a frame (21 MB for 2 131x835) and the canvas is 30 MB, so every frame's reads and writes crossed the budget and every eviction sweep packed tiles the next frame unpacked. Budget is now 8× a frame (8 MB floor) with the reasoning on the constant: push **181 → 2.4 ms**, preview 1.83 → 0.29 ms, replay 180 → 30 s, canvases byte-identical, corpora unchanged. Trade-off recorded: that canvas stays resident (~30 MB, not ~9 MB packed) until it outgrows the budget. **Prevention**: the store's budget must be sized against the *read pattern of one frame* (previous viewport + preview + write), not a round multiple chosen on 1080p; a 4K-wide tile is 8× bigger and the same multiplier silently crosses it. `stitch-bench` reports the same defect now (0.94 ms p50 after), which is the check to run before believing a capture is CPU-bound.

- **Local install 0.1.0-39 (2026-10-24)**: HEAD `6468f31` (continuous low-contrast band pages + boundary-direction check + deferred session gain; normal-mode `0` = all screens; the two parallel per-frame passes) packaged with the local recipe, pkgrel 39, installed over 0.1.0-38. `makepkg` with `check()` passed (235 tests), `pacman -Qkk` reports 0 altered files (11 total), installed `/usr/bin/screenshot` sha256 `54875f26…` matches `$pkgdir`. Awaiting real-machine confirmation on three things: the user's banded page must stitch through the thin-evidence stretches (the synthetic single-edge test is the reproduction), `0` in normal mode must save one image covering every screen, and a 4K long capture should finish each frame in ~9 ms of the 33 ms budget instead of ~13 ms (a session's average package power should drop even though the burst uses four cores).

- **Two cache-local passes on four helpers (2026-10-24)**: the user asked for threading only where the CPU's intra-core cache is barely affected, because a single-core boost forces every core up on their part. Exactly two passes qualify: the fused BGRA→RGB conversion + descriptor (`rgb::rgb_frame_from_source_fused`, contiguous row bands, each helper writes its own `data`/`means` slice) and the matcher's position scoring (`engine::score_tops`, each candidate is an independent row-window read of the same read-only descriptor canvas, results concatenated in input order). Everything else on the per-frame path is either memory-bound through the `RefCell`-based tile store (preview, duplicate check — not `Sync` without a larger refactor) or too small to pay a wake-up. Floors keep small inputs serial: 250 k px per conversion helper; 2 M bin comparisons and 32 positions per scoring helper. Measured three runs each: 3840x2160 push p50 **10.12 → 6.07 ms**, UI thread 12.93 → 8.99 ms (39% → 27% of the 33.3 ms budget); 1920x1080 push **3.25 → 1.88 ms**, UI 3.90 → 2.50 ms; `real-5-4k` p50 5.87 → 5.76 ms but **p95 16.1 → 7.3 ms** (its refusals are full-anchor scans, the best parallel case). `real-1` (644x254, serial path) unchanged at 0.29-0.32 ms. Correctness: `real-4-4k` and `real-5-4k` canvases replay **byte-identical** with helpers forced serial and parallel (PNG sha256 `c6ddb92c…` / `aad70178…`) and every corpus keeps its acceptance count. Power, package RAPL over a saturated 600-frame 4K run: serial 72 W / 11.7 s (840 J), 2 helpers 79.5 W / 10.3 s (814 J), 3 helpers 80 W / 9.6 s (771 J), 4 helpers 80 W / 9.4 s (749 J). Instantaneous power rises as soon as any helper runs and then plateaus — four helpers buy time and energy, not frequency — and the burst is 30% shorter, so energy per frame falls ~20% (0.93 → 0.74 J) and a 30 fps session's duty cycle drops from 39% to 27%. Two threads were measured explicitly: 7.5 ms push, i.e. 4 helpers are worth it.

- **Continuous low-contrast band pages (2026-10-24)**: see lesson 37 for the defect and the direction check. Test shape worth keeping: a 768-wide page of flat bands (tones 4-12 levels apart, lengths 180-450 px with deterministic jitter so the truth is unique) scrolled 60-80 steps through four viewports, asserting every accepted frame's engine top and the canvas pixel for pixel. The single-edge case (700-row viewport, 450/140 bands) is the one that fails without the direction check: it wrote 4 wrong placements and then refused 45 of 80 frames.

- **A test that could not have failed is worse than no test (2026-10-22, 4863a07)**: cleaning up the engine tests uncovered both a live bug and four ways a test can be worthless. (a) `canvas_of`/`request` fabricated a pixel canvas holding row-texture rows 0..n regardless of what the test committed, and **nine tests** used it — they were running the colour check against content they had never written, so their verdicts meant nothing. (b) `request_on_canvas` trusted the caller's `previous_rect.y`, which a test could set to a value inconsistent with the canvas it had just built. (c) `prepending_rows_keeps_the_engine_in_logical_coordinates` asserted a third placement that, on a truthful canvas, has true row −34 against a prediction of −51 with both scoring alike under the row texture — it could only ever have passed because the canvas was fake. (d) Four test names referred to functions that no longer exist.

  **Correction (2026-10-22, later the same day)**: this entry originally claimed the cleanup had exposed a live bug in `colour_cost_at`'s row mapping (`previous_rect.y + (top - engine_pos)`) and that it had been replaced with `top - stitched.anchor_origin_y`. **That claim was wrong and the replacement was a regression.** The "proof" was a test that set `previous_rect.y = 999` — a pair `(previous_rect.y, pos)` that production cannot produce, because both values come from the same `commit`. With a consistent pair the original formula is exact in every coordinate space (it uses a *difference*, so a prepend or a geometry re-seed cannot break it), whereas `anchor_origin_y` is the count of prepended rows, not the logical row of pixel row 0, so the replacement read the wrong rows and silently disabled the colour check in prepend-heavy sessions. It was reverted while fixing the arch (see the next entry); the test now pins the mapping with a consistent pair. Prevention: (1) a test helper that invents the input it is supposed to observe turns the test into a tautology — build inputs from what the production path would have; (2) before keeping an assertion, ask what implementation would fail it, and verify by reverting the fix that it actually does (the first version of this very test passed against both formulas); (3) a test that only passes because the fixture is degenerate is not coverage.

- **4K descriptor pooling (2026-10-24)**: at 4K a descriptor bin is 80 px wide, and the bin mean is the dominant per-row cost, so `BinLayout::pooled_means_into` samples one pixel in two per bin (scaled back so the mean keeps its weight). Only 4K pools: `EDGE_POOL_MIN_BIN_WIDTH = 64` means 1080p (40 px bins) and 1440p (53 px) stay on the exact sum and are bit-identical, while 4K goes 11.82 → **9.85–9.93 ms** push p50 (−16%) with all 59 synthetic frames still placed. Two shape rules were learned the hard way: the two bodies must stay monomorphic (a `step` chosen inside the per-bin loop cost 1080p 3.17 → 4.20 ms by defeating vectorisation), and only the *across* axis may be pooled — the along axis is the placement resolution (a one-row shift is the basin). Forced-pooling stress test (threshold temporarily 0) on the real corpora: real-1 204/0, real-3 65/0, real-long 97, lowcontrast 78 all unchanged; only `real-2` (blank/repeating regions) shifted (230 → 176 accepted), which is why the threshold is 4K-only rather than global.

- **Normal mode and long mode share more than they looked (2026-10-24, audit)**: the user asked which optimizations were applied to one mode but not the other. Three shared paths checked, each measured rather than assumed: (a) `image::to_rgba` — the save path for *both* modes — is a per-pixel indexed loop that *looked* like the unoptimized copies the long path had already replaced; a manual 4-pixel unroll made it **2.4× slower** at 4K (12.4 ms against 5.1 ms) because LLVM already vectorises the simple loop, and an `as_chunks::<4>` zip was no better than the original, so it was reverted unchanged; (b) `png` compression: `image::write_png` uses the default settings for both modes while the capture tool uses `Compression::Fast` + `Filter::Sub` — measured on real canvases, Fast is **2.3× (real-1) to 3.1× (real-2) larger** for a one-shot save, so the divergence is deliberate (the tool writes thousands of frames, the product one) and is now documented instead of "fixed"; (c) `CursorDelta::between` (the frozen with/without-cursor diff, both modes at freeze time) is per-pixel with a per-pixel `Vec` push, 3.35 ms at 4K — allocation-free in the common case (nothing differs) and memory-bound, so left alone. Conclusion: the long path's row-based rewrites were already the exception; the remaining per-pixel loops are either vectorised by the compiler or one-shot and measured.

- **A perf pass on the descriptor's inner loop (2026-10-24, second pass)**: profiling the current build (1080p synthetic, 600 frames, debug-info release) put 48% in the frame conversion, of which `BinLayout::means_into` was 30% — the descriptor is accumulated inside the conversion row hook, so "descriptor building" and "conversion" are one function in the profile. Two changes, each measured alone: (a) `means_into` walked each bin with `a in a0..a1` and recomputed `a * 3` with two bounds checks per pixel; a slice per bin with `as_chunks::<3>()` is bit-identical (integer, order-free sum) and took 1080p push p50 3.61 → 3.16 ms; (b) the near-duplicate difference and the threshold's luminance range read the *same* sampled rows of the same frame in two separate passes — one fused pass (`sampled_difference_and_luminance_range`) is worth 3.65 → 3.61 ms (the fused loop costs a little more than the difference alone). Net: 3.65 → 3.17 ms at 1080p, 13.50 → 11.82 at 4K, 2.11 → 1.84 at 1280x900 — a consistent −11–13% across four resolutions, and `real-1`'s stitched canvas stayed **byte-identical** (same PNG sha256), which is the strongest check that a descriptor rewrite did not move any threshold. All nine corpora replay to the same counts; tests 222 + 244 default / 221 legacy / trace / `canvas-raw-tiles` green; clippy 47 unchanged.

  **What the profile says now**: `row_rgb_into` (BGRA→RGB, 14.5 MB/frame at ~34 GB/s) and the preview's `expand_row` (~14 MB at ~42 GB/s) are at the memory-bandwidth floor; the descriptor arithmetic is ~26% and already vectorised (~1.3 cycles/px). The next real lever is not a constant factor but scope: fewer pixels or fewer passes (e.g. caching the duplicate check's samples, or a coarser descriptor), each of which changes semantics and needs new calibration.

- **Thin evidence: the floor was asking for rows the canvas could not read (2026-10-24, real-3 corpus)**: the user captured `real-3` (166 frames, 272×300, a terminal that is almost entirely empty — one text line and one black region, 60 px steps, a whole-frame brightness jump mid-capture) and asked whether it passed. It did not: 4 accepted / 96 no-match, the canvas stopped growing at −240 rows after frame 50. The geometry is the lesson: each frame's *new* content sits on its leading edge (the text line), while the overlap with the canvas holds only the black band's edge — one readable boundary row. `cost_at` requires `used >= min(3, the frame's own boundary rows)`, so a frame with 17 boundary rows, of which only **one** lands on the canvas, was refused; a *blank* frame with 2 rows would have passed. The floor is relative to what the frame carries, not to what the overlap lets it read.

  **Correction**: a `thin_continuation` stage after the anchor, scoring with `floor = 1` (`cost_at_with_floor`). A thin answer needs four corroborations: structural cost exactly 0; no second perfect answer outside the winner's basin (a page repeating at the step is refused); whole-overlap pixel difference ≤ `EDGE_THIN_MAX_COLOUR_DIFFERENCE = 1.0`; and **at least half the frame overlapping the previous one** (`|top − pos| ≤ rows/2`). Each was measured: without the pixel bound, four `real-2` blank-region placements were accepted whose pixels differed by 1.8–7.1 (repeated terminal lines; `MISPLACED` 200 → 237, displaced bands 9 → 22); with the whole guard band but no overlap condition, one of them placed a frame 340 px away on a 286 px periodic section (displaced bands back to 22). With all four, `real-2` is *byte-identical* to the HEAD baseline (230 accepted / 200 misplaced / 9 bands) while `real-3` goes 4 → **65 accepted, 0 no-match, 0 misplaced, 0 displaced bands, chain drift −3 px**, and the seven other corpora are unchanged (real-1 204/0, real-long 97, real-scroll 7, mini 3, pipeline-test 7, pipeline-bad 7, lowcontrast-2b 78). Tests 222 + 244 default (new: `a_thin_overlap_is_placed_only_when_the_pixels_confirm_it`), 221 legacy, trace combos green, clippy 47 unchanged.

  **Correction (same day, review)**: the first version searched only the *impulse* window, which the user judged too strict — a genuine thin step must not have to match the extrapolated prediction. The stage now searches the guard band (`pos ± rows`) and the prediction only breaks ties, with the **overlap** condition carrying the safety instead: measured, the guard band alone restores the 340 px periodic placement (`real-2` displaced bands 9 → 22), while adding "at least half the frame overlaps" restores the baseline and keeps `real-3` at 65/0/0/0. The lesson is that the safety came from *how much evidence is corroborated*, not from *where the prediction pointed*.

  **Prevention**: (1) when a threshold is written as `min(k, rows)`, check which `rows` it means — the frame's or the overlap's; a frame that extends the canvas brings its evidence to the *new* rows, and those cannot be read yet. (2) A relaxed evidence floor is only safe with an independent corroboration; measure whether each corroboration is load-bearing by removing it alone and re-running the corpora (both removals above produced a regression on `real-2`). (3) A corpus that is 95% flat is not a weak corpus — it is the only place thin-evidence rules get tested; keep it.
- **Single-boundary (two-gray) pages stitch (2026-10-22)**: user request — a UI whose only feature is one dividing line between two flat grays. `used >= EDGE_MIN_COMPARABLE_ROWS` (3) made it unstitchable: such a frame has exactly one boundary row, so every candidate scored `None` and the second frame onward was `Pending`. Lowering the constant to 1 was measured and wrong (real-1 204 accepted / 0 misplaced → 201 / 6, 20 displaced bands) because jump frames whose single comparable row lines up were then accepted. The gate is now `used >= min(3, ladder.scoring_rows.len())`: relative to what the frame contains. Test `a_single_gray_boundary_is_enough_to_stitch` walks 520→540→560→580→599 with deltas 20/20/20/19 (the last frame keeps the boundary one row below its top), asserts the frame that starts exactly at the boundary is one flat gray and is refused as `NoMatch` after the patience, then scrolls back and asserts placement resumes (−19/−20/−20); it also checks the canvas rows are the page rows. Corpora exact: 204/97/7/3/7/7/78, 0 misplaced. Gated off under `stitch-legacy` (the old canvas scan has no boundary-row gate). Note: a *vertical* dividing line is invisible to a descriptor built from `|dL/dy|` and genuinely carries no vertical-offset information, so refusing it is correct, not a gap.
- **The default overlay footprint was 2.4x what the work needed (2026-10-23)**: profiled a normal-mode session at 124.7 MB RSS on a two-output 1920x1080 desk. Nothing was leaking; four things were duplicated. (1) Each overlay kept **three** full-resolution SHM buffers as insurance against a compositor holding one for a whole frame — 3 × 8.1 MB × 2 outputs. Measured on niri 26.04: a complete `--long` session runs on **two** (`--fps` preview included), so the third was pure cost. (2) The frozen selection was stored **twice** (`frozen_outputs` + `frozen_outputs_without_cursor`, each `image.data.clone()`), though the two captures differ only where the compositor drew the cursor: **1 440–2 706 pixels of 2 073 600 (0.07–0.13%)**, and **zero** on the output the cursor is not on. (3) The overlay render cache held two whole pixel buffers (`base`, `dimmed`) per output — 8.1 MB each — both derived from that frame at draw time. (4) A `--long` session allocated buffers on **every** output at startup, then used only one. Fixes, in the same order: `OVERLAY_BUFFER_COUNT` 3 → 2; the with-cursor capture became a sparse `CursorDelta` patch on the without-cursor frame (`H` applies or skips it, no rebuild); the render cache became geometry-only; and the `L` handover releases the out-of-scope outputs' buffers. Measured: normal mode **124.7 → 51.8 MB**, and a `--long` session goes 4 buffers / 32.4 MB `RssShmem` during selection → 2 buffers / 16.2 MB while capturing (8.1 MB released per unselected screen). **Prevention**: a per-output, per-layer, per-frame buffer is worth counting before it is believed — the duplication was invisible on screen (pixels were correct throughout) and only a `/proc/<pid>/smaps` walk plus a pixel-diff probe against the real captures showed which copies were redundant. Also: "the extra buffer is for a compositor that lags" is a claim to *measure*, not to inherit — the third buffer here had a plausible comment and no evidence.
- **A declared MSRV that was already false (2026-10-24)**: `README.md` and `AGENTS.md` said "Rust 1.80+", but the code had been calling `Option::is_none_or` and `std::iter::repeat_n` (both 1.82) for some time — the claim was never re-checked as the code moved. Nothing enforced it, so nothing failed. Fixed by declaring `rust-version = "1.88"` in `Cargo.toml`, which makes cargo itself reject an older toolchain, and stating it once in the docs instead of maintaining a number by hand. **Prevention**: a minimum-version claim must live where a machine checks it (`rust-version`), never only in prose; when adopting an API, check its stabilisation version against the declared one.

- **A long capture's per-frame cost was five defects stacked (2026-10-24)**: 1080p stitching cost 15.3 ms of the UI thread's 33.3 ms budget and allocated 28 MB per frame. `perf` (release build with `CARGO_PROFILE_RELEASE_DEBUG=true`, else it profiles as one anonymous blob) peeled them one at a time, and each fix only revealed the next: (1) `PerceptualFrame` — an 8.3 MB f32 luminance image rebuilt every push — is read only by the legacy pipeline and the deep-profile trace, so a default build built and dropped it unread (18.7%); (2) `EdgeLadder` summed its 48 bins through `RgbSource::pixel_rgb`, a virtual call plus bounds check per pixel, now `row_rgb_into` with a per-row slice (measured 8.35 → 5.66 ms); (3) three pixel conversions were written with `data[i*4+2]`-style indexing — the cost was that indexing (1.97 ms), *not* the channel swap (0.24 ms), and the preview loop additionally asked `RowCoverage::contains` once per pixel instead of once per row (3.41 → 1.61 ms); (4) `rgb_frame_from_source` built the whole frame and `crop_rgb_frame` then copied a cropped duplicate of it, although the shipped crop is the whole frame, and the near-duplicate check materialised the previous viewport (6.2 MB) only to sample every fourth pixel of it; (5) nothing was recycled, so every push took fresh pages and page-faulted on first touch (4.7%). Result: push 11.75 → ~5 ms, preview 3.59 → ~1.5 ms, steady-state allocation 28.1 → 0.9 MB per frame at a 40 px step (it rises to 9.4 MB at 120 px/frame, which is canvas storage, not churn). **Prevention**: (a) profile before optimising, and re-profile after each fix — the top of the profile changes and the next defect is invisible until the previous one is gone; (b) when a per-pixel loop is hot, check whether the work is per-pixel at all (row/column constants, identity mappings, whole-row coverage); (c) *measure* which half of a two-part cost dominates instead of assuming — the channel swap was 12% of the per-pixel conversion; (d) a recycled buffer must not be the reference state: `take()`ing `previous_compose_frame` for reuse broke `rejected_frame_does_not_advance_the_reference_state`, and the fix is a separate `spare_compose_buffer` field; (e) a reused buffer is a high-water mark, not an exact fit — the overlay window changes size, so `resize` must only grow.

- **Recycling a buffer changed what "not written" means (2026-10-24)**: the preview path started reusing `image_from_stitched_window_reusing`'s allocation, and two defects fell out that no existing test could see. (1) The function `continue`d past rows it had not captured, commented "the row stays transparent" — true while every call allocated a zeroed `vec![0; size]`, false once the buffer was recycled: the previous frame's opaque pixels survived, and the overlay paints every pixel with a non-zero alpha, so a T/L/arch capture showed ghost content in its corners. (2) `app` took the buffer every frame and never put one back — `update_long_capture_preview` dropped the displaced snapshot — so the product allocated 8.3 MB per frame while the benchmark, which did `preview_buffer = image.data` itself, reported zero. **Root cause**: reuse was implemented at the helper and only *assumed* at the caller; nothing exercised the hand-off. **Correction**: the capture path writes the transparent row explicitly (`fill(0)`), the session returns the `Image` it displaces, and `app` recycles that. `a_recycled_preview_buffer_clears_pixels_the_new_window_never_captured` fails on the old code. **Prevention**: (a) when a buffer starts being reused, every "leave it as it is" branch becomes a write and has to be audited as one — transparency is a value, not an absence; (b) a benchmark that implements the reuse itself measures the benchmark: the reuse must flow through the real call chain, and the product's allocation count is the only number that counts.

- **A synthetic scroll's step size decided the allocation figure (2026-10-24)**: the new bench scrolled 40 px per frame. At that step the canvas grows ~0.7 MB per frame and cold-tile packing is spread thin, so "steady state 0.9 MB" read as pure churn. The same code reports 9.4 MB at 120 px/frame and 14.7 MB at 456 px (the `real-scroll` median). Measured against `canvas-raw-tiles` the difference is storage only (push 5.5 vs 5.4 ms at 120 px), i.e. retained canvas rather than churn — but the headline number was a property of the input, not of the code. **Prevention**: state the input a performance number depends on, take it as a parameter (`--step`) instead of baking it in, and before quoting a "steady state" say what it is steady *with respect to*.

- **A drag composited the whole box to move a border (2026-10-24)**: normal-mode dragging burned a full core. `perf` (needed `sudo perf record`, and a release build with `CARGO_PROFILE_RELEASE_DEBUG=true` to get symbols) put 93% of the CPU inside `draw_overlay_region`, and the investigation peeled three layers. (1) **The damaged region was the bounding box of the old and new border rings.** A 1-pixel step of an 800x500 box changes ~2 000 pixels; the union of the two rings is 408 000. Measured 26x: the fix decomposes the change into bands — each ring as four strips, then `rect_difference` against the other box — which is proportional to the border's perimeter plus the distance moved. (2) **Every pixel re-sampled the capture through `frozen_pixel`**, which does two 64-bit divisions, two `clamp`s and a bounds-checked slice, plus a binary search when the cursor patch applies. All of that is separable per row/column, and the mapping is the *identity* whenever the buffer matches the capture's grid (the normal case) — so the numbers are hoisted out and the identity path skips the division entirely. `overlay_pixel` also recomputed `border_bounds` per call; it is now precomputed once per frame in `SelectionClassifier`. (3) **A render per pointer event.** `blocking_dispatch` returns once per event and motion arrives at ~2 000/s on a 60 Hz display; requests are now coalesced per turn and rate-limited to one frame per refresh, with the loop waking at the frame interval so a deferred request is not lost when the pointer stops. Measured on a fast back-and-forth drag: **100% of a core → 20-31%**. **Prevention**: `perf` on the real interaction, not reasoning — I spent three wrong attempts (caching the composited frame keyed on the selection, caching a selection-independent base, narrowing damage by hand) before the profile named the function; and when a per-pixel function is hot, check whether its inputs are per-pixel at all.

- **The two-screen test rig hid three single/multi-screen assumptions, and one feature gate that did nothing (2026-10-24)**: asked whether anything only works on two screens, audited by feeding the geometry layer 1/2/3/4 outputs (side by side, stacked, negative origin, gaps, mirrored) instead of reading it. It holds up: offsets are accumulated across every covered output, `full_output_rect_by_index` sorts by `(x, y)` rather than indexing 0/1, and there is no `len() == 2` anywhere. Three real defects fell out. (1) **Mirrored outputs make long capture impossible**: `rect_spans_outputs` counts intersecting outputs, so on a clone pair (*every* rectangle intersects both) every selection reads as spanning, turns red, and is discarded on release. Recorded as a known limitation, not fixed: it costs the feature on that layout, but the alternative — silently capturing one half of a mirrored pair — is worse than refusing. (2) **No `zxdg_output_manager_v1` collapsed the whole desktop to the origin**: the fallback for a missing logical position was to keep the `(0, 0, 1, 1)` placeholder every output is seeded with, so two screens both claimed the origin, `rect_spans_outputs` said yes to everything, and `prepare_capture_region` refused. Fixed by resolving the position from two sources — `zxdg_output_v1.logical_position` (authority, what niri speaks) and `wl_output.geometry` (fallback, its `x`/`y` are the global position) — through `OutputPositionSource`, which records both and resolves from both so an event order cannot decide the answer. (3) **`placement.rs` had no feature gate**: `SearchAxis` lived there, so the file compiled unconditionally while its 600-line legacy canvas scan was only ever called from `DefaultPlacementPipeline` behind `stitch-legacy`. Every release binary carried the old matcher. Moving `SearchAxis` + `canvas_search_axis` to `types.rs` and gating the module dropped the default build's dead-code warnings from 77 to 0 and the total clippy warnings from 110 to 56. **Prevention**: "works on my machine" means "works on my hardware topology" — feed the geometry layer synthetic layouts (mirrored, missing-xdg-output, stacked, negative-origin) rather than reasoning about them, and treat a `cfg` on the *caller* as no gate at all: check that the *definition* is gated too, or the dead code compiles into every build and buries the warnings that matter.

- **Two memory defects hid behind identical output (2026-10-23)**: profiling a long capture for memory turned up two bugs that no test and no corpus could see, because both only waste memory. (1) `WindowedEdgeMatcher::commit` shifted its descriptor canvas by `rect.y - requested_top` — the *cumulative* distance between the pixel canvas (which re-bases itself on every prepend) and the engine's logical rows — so every commit re-shifted every stored row. On `real-1` an 8 534-row capture carried 589 080 rows of descriptor, 29.9 MB where the content needs 0.45 MB. Every delta stayed correct because the search reads logical rows; only a heap walk found it. Fix: the engine owns its coordinate space, `write` grows the front when a frame lands above what is stored, and `commit` never reads the pixel canvas. (2) The stitched canvas was one `Vec<u8>` reallocated and re-copied on every accepted frame, so growth cost O(canvas) per frame and peaked at 2× the canvas. Fix: tiled storage that grows in place. Measured after both, plus tiled packing and a preview window: `real-1` session resident 40.3 → 6.9 MB, peak 62.1 → 11.1 MB, accepted-frame time 3.01 → 1.25 ms; `real-long` 87.6 → 21.0 MB and 133.8 → 34.9 MB. **Prevention**: for anything O(session) in size, measure bytes, not just time and not just correctness — a memory defect leaves output byte-identical; and pin the coordinate-space invariant with a test whose commits actually differ in both spaces (the existing prepend test committed `rect.y == top` throughout, so the offset was always 0 or a genuine first prepend, and the bug was invisible to it).
- **Randomised capture sessions: the shapes the hand-written cases miss (2026-10-23)**: the serpentine and arch fixtures are one path each; a real capture wanders, doubles back, drags the box and reshapes it, and crosses its own path over content the canvas already holds. `tests::random_sessions` generates that from a seed (xorshift32 — no `rand` dependency, and a failing seed stays failing): a random initial selection (size, page position, reported screen offset), random scrolling on both axes, random box drags and resizes (each a known geometry step), and return steps that head back toward a rectangle captured earlier. Every step asserts the delta its true page position implies, every finished canvas is compared to the page pixel for pixel (never-visited rows/columns must stay transparent), and each session asserts it really contained crossings, both scroll axes and (for the edit case) at least 8 box edits — so a future change that quietly makes a walk degenerate fails instead of passing vacuously. Measured: 35–39 crossings and 16–19 edits per session, canvases 458×494 … 618×874. Two traps found while writing it: `seed | 1` collapsed even/odd seed pairs into the *same* walk (two seeds produced byte-identical sessions — mix the seed instead of masking it), and the canvas anchor is `first frame − anchor_origin`, not the minimum visited page coordinate (`anchor_origin` counts rows prepended above the first frame). Gated off under `stitch-legacy`, which refuses steps the shipped engine places (verified on these seeds). Cost: ~3 s per test target, and `main.rs` declares `mod stitch`, so the bin target runs it too (~6 s of `cargo test`).
- **Local install 0.1.0-21 (2026-10-23)**: HEAD `270504b` (serpentine capture: engine re-seed across a column change + coverage-aware horizontal score) packaged as pkgrel 21, `pacman -U`; makepkg `check()` passed (172 lib + 193 bin, 1 ignored each); installed binary sha256 `88ea5cc5…` matches the package. Awaiting real-machine confirmation of a snake walk over a page wider than the viewport.
- **Serpentine capture works (2026-10-23)**: user request — walk a snake (right, down, left, down, right) over a page wider than the viewport and see whether the finished canvas is the page. Two defects, both at the seam between a two-dimensional pixel canvas and the one-column edge descriptor. (1) A horizontal placement left the engine's `EdgeCanvas` describing the previous column, because `commit` ignores `rect.x` and `write` keeps already-filled rows; the next vertical step then read the new column against the old one and was refused. A horizontal placement now re-seeds the engine (`reset`, then `commit` at the frame's own rect). (2) The horizontal canvas scan scored never-captured pixels inside the canvas bounding box (zero bytes) as content, so the first left step — whose overlap contains the not-yet-captured part of the snake — matched the correct placement against black and was refused; it now skips `!stitched.captured(x, y)`, the same rule the vertical colour check follows. Tests `a_snake_path_reconstructs_a_page_wider_than_the_viewport` (1600×1200 page, 640×480 viewport, 50% overlap, 16 frames) and `a_snake_path_works_on_a_wider_page_with_quarter_overlap` (1920×1200, 25% horizontal overlap, 16 frames) assert every step's delta and compare the finished canvas to the page pixel for pixel; reverting either fix fails both. Corpora exact: 204/97/7/3/7/7/78, 0 misplaced. The first two synthetic pages (a sum of a row term and a column term, then a phase-shifted checker) passed *without* the engine fix, because `|dL/dy|` was identical in every column — the final page adds a hashed 8×8 block texture so a column's vertical descriptor is unlike any other's.
- **Local install 0.1.0-20 (2026-10-22)**: HEAD `94335b1` (relative evidence gate) packaged as pkgrel 20, `pacman -U`; makepkg `check()` passed (170 lib + 191 bin, 1 ignored each); installed binary sha256 `a77f5efd…` matches the package. Awaiting real-machine confirmation of a page whose only feature is one gray dividing line.
- **Local install 0.1.0-19 (2026-10-22)**: HEAD `aac1b6c` (arch support + the colour-mapping revert) packaged with the same recipe, pkgrel 19, installed with `pacman -U`; makepkg `check()` passed (169 lib + 190 bin, 1 ignored each), installed binary sha256 `b9fa7ed6…` matches the package. Awaiting real-machine confirmation of the arch flow: scroll up on the left, widen at the top, move the box right, scroll down.
- **Arch-shaped capture (∩) now works (2026-10-22)**: user-reported — scroll up on the left, widen at the top, move the box to the right and scroll down, and only an L came out. Three defects, all in the ragged-canvas path. (1) `try_apply_match` skipped the append whenever the candidate rect fitted inside the canvas *bounding box*, so a frame landing in a never-captured region (the right leg) was dropped while being reported as `Accepted`; it now asks `viewport_rect_covered_by_stitched`, which consults the coverage map. (2) `colour_cost_at` sampled the pixel canvas at every row of the candidate, including never-captured bytes (zero), so it measured the frame's own brightness against black and refused the placement (`118.5` on the true row); it now skips samples the canvas did not capture. (3) `row_coverage` was a per-row *hull*, so the space between the legs was painted opaque black; it is now `RowCoverage::{Empty, Full, Spans}` with disjoint spans, keeping the common full row allocation-free (`Vec<Vec<..>>` cost ~13% of an accepted frame at 8 500 rows). Regression test `an_arch_keeps_the_gap_between_its_legs_transparent` fails on each of the three when reverted individually. real-1 204 / real-long 97 / lowcontrast-2b 78, all 0 misplaced; push timing unchanged (mean 1.34–1.42 ms, accepted 2.95–3.13 ms). Known limitation: `LegacyPipeline` (feature `stitch-legacy`, A/B only) never learned to place frames across a selection move, so the test is gated off there.
- **No configured radius left in placement (2026-10-22, c136d87)**: after the guard became `pos ± rows`, the ring ladder under it was dead weight — measured, every guard search opened exactly one ring (real-1 53 searches/53 rings, real-long 22/22, lowcontrast 11/11), because the configured base of 320 always exceeded the extent. The constant *was* the window. The guard now calls the ring scorer once with `inner = 0, outer = rows`; only the anchor walks a ladder, starting at one viewport (`rows`) and growing ×4. `EDGE_RING_BASE_HALF_WIDTH` is deleted; `EDGE_RING_GROWTH` survives as a shape, not a scale. Lesson: a ladder whose first rung is always wider than the range it searches is not a ladder — count the rings opened before believing a multi-stage design is doing anything.

- **Guard window is the frame height, and both directions are ordinary (2026-10-22, 5e65b3b)**: the user pointed out that the capture may be scrolling *back up*, and asked whether the windows were one-sided. They were not: the guard band is centred on the previous frame and the impulse window extrapolates a signed step, so real-1 — which is a scroll-up corpus (−8020 px total, 112 negative steps, 25 of 47 guard calls with a negative prediction) — exercises it throughout. But the window *size* was wrong: `pos ± (rows − minimum_overlap)` folds the evidence gate into the geometry, making the window a constant of the gate (228 on a 254-row viewport) and hiding positions that genuinely overlap. The user's rule is the right one: two frames of height `rows` overlap iff `|d| < rows`, so the window is `pos ± rows`, and evidence is required of the candidate's *score*, where it belongs. A test now walks a capture upward so the geometry cannot become one-sided. Also recorded: a full-viewport backward step leaves the two frames touching with zero rows in common (`[top, top+rows)` on both sides), so a test that does that is refused correctly — check the coordinates before believing a failure.

- **Guard made local, anchor gated on the red border (2026-10-22, e23b183)**: the user caught two semantic errors in the rebuild. (a) The guard scanned the whole canvas, which answers the anchor's question ("does this frame appear anywhere we have seen?") instead of its own ("is this the next step?"). A frame can only continue the capture where it still shares `minimum_overlap` rows with the **previous frame**, so the band is `pos ± (rows − minimum_overlap)` — 228 rows on a 254-row viewport regardless of canvas height. Scanning the canvas there also let a far match be accepted as if it were the next step. (b) The anchor ran on every frame whose neighbourhood failed, so a frame that merely failed to continue could be matched against unrelated content up the page and appended there. It now requires `refusals >= REFUSAL_PATIENCE`, shared with the UI rather than counted twice — recovery is a weaker claim than continuation. Both changes keep all seven corpora at baseline. Third correction: the stages re-*judged* overlapping positions (correct — each stage gates its own candidate set) but also re-*computed* them; a per-call `ScoreCache` reuses the score, 9.9% of lookups on real-1 (8.9% real-long, 7.0% lowcontrast-2b). Lesson: "check again" and "compute again" are different; the first can be required by the semantics, the second never is when the inputs are fixed.

- **Placement rebuilt around three searches (2026-10-22, 16cf8a7)**: the user rejected the accumulated stage soup — four stages whose reach overlapped, a 0.6-viewport displacement cap, and a refusal counter that widened it — with the demand that semantics be explicit and that the software work for a stated reason. The audit supported the complaint: the far ring accepted **0** frames on all seven corpora and could be deleted with every corpus and test unchanged; its reach was a subset of the anchor ladder's, whose cap (`rows − minimum_overlap`) is by definition every placeable position; on a 254-row viewport the old near ring (300) alone covered that whole range. What remains is three searches with distinct meanings: **impulse** (extrapolate the last step; radius `max(24, 1.05×|Δ|)`), **guard** (every row where `minimum_overlap` rows of evidence exist — extent from the canvas, so no tunable cap — walked outward from the prediction in symmetric rings), **anchor** (same reach, ordered from the last confirmed row). The guard's first ring starts at the impulse radius, so the stages partition the space. The anchor is *not* redundant: deleting it loses one real-long frame (top 2180 vs anchor 2120 vs prediction 2164), because order decides which acceptable offset wins. Deleted: `EDGE_WIDE_*`, `EDGE_MAX_DISPLACEMENT_*`, `EDGE_REFUSAL_WIDEN_STEPS`, `EDGE_ANCHOR_*`, `refusals_since_accept`, the in-gate guard filter, and the refusal-widening test. Cost: real-1 1.30 → 1.33 ms (+2%) because the guard now reaches the full canvas extent instead of stopping at 1400. Verified: seven corpora exact baseline, 161 lib + 180 bin tests × 3 feature combos. Lesson: a stage that cannot be described by what it can place, only by a constant, is a patch — measure whether deleting it changes anything before keeping it.

- **Impulse window sized by the next step; wide reach graded (2026-10-22, 8ccf0c2)**: the impulse half-width was 0.6× the last delta, chosen when 1.1× was measured to fail, and it under-covered the case it exists for — the window is meant to hold the *next* step, and an accelerating page moves further than the last one. Swept with the current gates: 0.60/0.80/1.00/1.05× all keep the corpora exact (204 accepts, 0 bands, drift −257) while moving 74→60→56→55 frames per corpus out of the wide scan; 1.10× gives 205 accepts but **2 displaced-band frames and drift −677**, because a window that wide starts catching jump frames whose prediction error is 150+ rows and deciding them on a candidate set too narrow to contain the wide stage's competitors. 1.05× landed. Its cost is neutral, not negative: with the graded wide stage the extra impulse positions cost about what the avoided wide scans save (measured 0.60→1.05: wide scans 74→54, total boundary cells 204.2M→195.3M, −4.4%; mean time flat at 1.28–1.36 ms across three runs each). The earlier 1.50→1.43 reading was taken *before* grading, when one avoided wide scan was worth 2801 positions instead of 601 — the widening bought a real 5% then, and buys nothing now. Recorded so the width is justified by correctness (the window must contain the next step), not by a speed claim that no longer reproduces. The wide stage was scoring ~1586 of 2801 positions per frame (the rest lack overlap) at 6.8M boundary cells each, while the accepted offset sat 67 rows from the prediction at the median — so it is now graded: near ring `max(300, 2×|last delta|)` then the rest to ±1400. The near ring decided **every** frame that reached the stage on all seven corpora (far-ring accepts: 0), cutting real-1 to 195M cells and **1.32 ms/frame**. The ring split rejected earlier lost 58 acceptances and added 13 misplaced writes because its bands were *fixed width*; a band scaled by the displacement still contains the page's competitors — that distinction is the whole design, and a unit test now locks the scaling. Residual risk: grading means a near-ring winner can be accepted while a cheaper true position sits in the far ring; no corpus shows it (far-ring accepts 0), but that is absence of evidence, and jumpy content whose step changes by more than 2× is where it would surface.

- **Review pass on the gate rewrite (2026-10-22, 68abd5c)**: self-review found six defects, all fixed. (a) `--features trace-logs` did not compile — the trace printed `second_over_best` above its binding, hidden by the trace macro discarding its tokens (lesson 23). (b) Two definitions of "as good" coexisted: ambiguity by ratio (`second/best < 1.5`) but rivals by absolute margin (`best + 0.02`), so a position 20x worse than a near-perfect winner counted as an equal answer; rivals are now the ≤1.5x set and `EDGE_RIVAL_COST_MARGIN` is gone. Measured on real-1: 9 of 279 windows had rivals and in all 9 the ratio was already <1.5, so the two never disagreed there — latent, not active. (c) The absolute gate ran after the colour tie-break, so 26 lowcontrast-2b windows paid for colour sampling and were then refused on cost; the cheap gate now runs first. (d) `Accept` reported `best_cost` even when the tie-break had placed the frame at a rival. (e) Colour and cost rejections were labelled `Ambiguous`, which now means only "the tie could not be resolved on pixels". (f) `colour_cost_at == None` silently skipped verification; traced now, and it never fires on any corpus. Gate margins measured for the record: real-1 accepts max winner cost 0.0548 (0 escapes), real-long 18 of 97 accepts used the margin escape (max 0.168), lowcontrast-2b max 0.0714 (12% under the 0.08 ceiling — the binding corpus). The tie-break path accepted 37 real-1 frames, 3 at an offset other than the structural winner, all verified correct by the replay's MISPLACED/band/coverage checks.

- **Median gate replaced by absolute + ratio + colour (2026-10-22, e1db844)**: the user drove a full redesign of the decision gates. `best/median` is gone (it measures the search window, not the content: one real-long frame read 0.731 in a ±36 window and 0.488 in ±1400 with the winner unchanged). What decides now, all window-independent: winner cost ceiling (0.08), runner-up ratio ≥2.5x forgiving a high winner (motion blur on real-long reaches 0.168 — below the ratio it must be refused, and `second=None` reads 0 so an empty window cannot claim the escape), and a colour verification of every acceptance against the pixel canvas (ceiling 30, between real motion 40.6 and an unrelated structural fake 82.2; the ladder is colour-blind and that blindness let fabricated content pass structurally at 0.073/1.82x). Ties (<1.5x) resolve by colour first, then nearest to the window centre; a cost-exactly-0 winner reads as infinitely ahead, which wide-narrow selections need. Two engine bugs fixed en route: the displacement guard dropped forbidden candidates instead of letting the first one veto the window (periodic content sorted a far offset first), and the colour check now maps columns through `previous_rect.x`. Engine tests build truthful pixel canvases (`request_on_canvas`, rebase-faithful) — the old `canvas_of` fabricated row-texture rows that the colour check rightly rejected. Calibration data: real-1 winners ≤0.0548 with 2 misplaced at 0.0355/0.0536 (indistinguishable by cost), synthetic fake 0.0729/1.82x/colour 7.3 at a small offset (only the 0.08 ceiling catches it). All seven corpora exact baseline, 159+180 tests ×3 feature combos, 1.53 ms/frame.



- **Session-gain fix for the per-frame gain defect (2026-10-21)**: the gain that rescues low-contrast content for the banded descriptor is now a session-wide constant (`EdgeLadder::session_gain`, decided by the frame that initialises the canvas, before its own ladder is built; every later `from_source` call takes it as a parameter). This removes the cross-frame scale mismatch without touching the banded structure: a high-contrast block scrolling into a low-contrast page saturates at level 2 on the session's scale instead of collapsing the low-contrast rows to level 0. The reproduction test from `b55235e` is un-ignored and passes. All seven corpora at exact baseline (real-1 **204**/0/0/0/0, real-long 97, lowcontrast-2b 78, others unchanged); 158 lib + 179 bin tests green under default, `trace-logs`, and `stitch-legacy`; clippy errors are the pre-existing `selection.rs` pair. Residual limitation, accepted: a session that *starts* on high-contrast content and scrolls into purely low-contrast content sees it as boundary-less (gain 1 throughout) and refuses those frames — a visible red border, never a wrong write.

- **2026-10-13 local install**: HEAD `ca24865` packaged from an isolated directory (`git archive` tarball + local-source PKGBUILD, pkgrel 11) and installed via `pacman -U`; makepkg `check()` passed with 133 lib + 153 bin tests (2 profiling tests ignored, as before). GitHub `origin/niri` still at `a8eb251` — the repo PKGBUILD (git source) would build outdated code until pushed.
- **2026-10-13 scope fix**: `a279527`（render_scope 限定选中输出）+ `3b09486`（移除重建兜底）双输出机器用户实测 3 次（404/55/183 帧、两块屏、零死锁）；精确根因见教训 13 最终版。`0.1.0-14`（trace-logs）已本地安装供用户回归验证，结果待回报。压力客户端 `/tmp/opencode/wl-stress` 与注入脚本 `/tmp/opencode/inject.py` 为 tmpfs 临时资产（见 Optimization Backlog 第 4 条）。
- **2026-10-13 long-capture deadlock root-caused and fixed** (see lesson 13): dual-output `--long` starvation traced via staged trace logging (prepare gates → release/commit accounting); final run on the dual-output machine: 178 commits, 173 releases, 30 frames captured and stitched, zero starvation. Smithay source confirms release is sent at commit-processing time (`InnerBuffer::drop`), exonerating niri.
- **2026-10-12 final state**: 133 lib + 153 bin tests pass (two profiling tests ignored); `cargo check --locked` and `cargo build --release --locked` pass. Two pre-existing clippy errors (`absurd_extreme_comparisons`) and two unused-import warnings in `cli.rs` exist at the prior commit and were not introduced by recent work.
- Release-binary smoke checks with Niri hints unset and desktop set to `sway` reached the deliberately unavailable Wayland connection instead of a compositor-name rejection.
- Wayland dispatch/compositor behavior (input grabbing, wheel blocking, passthrough toggling, live capture) remains manually testable only under a live session; unit tests cover the pure logic and pixel rendering.
- **DMS stitch comparison (2026-10-17)**: `docs/dms-stitch-comparison.md`；DMS v1.6.3 `stitch.go` 与本实现用同一 1920×1080 语料实测（1.10 ms/帧 vs 87.0 ms/帧），并复现 NoMatch 后错位接受、`FixedBands` 未接线、画布无上限三项待修问题；顶部粘性页眉失败已按产品决定列为 out of scope（非缺陷）。算法结论与缺陷优先级以该文档为准。
- **Edge-stitch experiment (2026-10-18)**: `docs/edge-stitch-design.md`；6 类 1920×20000 渲染语料（每帧真值精确已知）+ Rust 探针（实验后已删除）对比 shipped 与原型。最终配置 48 列边界阶梯 + separation ≥ 0.80 + 无绝对门限 + 无质量门限：600 帧口径 **0 静默**（shipped 254/480 帧）、216 红框（全部无重叠）、跟踪态单帧 1.8–2.3 ms（shipped 32.6–76.4 ms）。半行滚动 120/120 全对。三条结构性结论：边界盆地只有 1 行宽、粗筛短名单在恒定行高表格上召回 0–33%、门限不能惩罚「边界少」（稀疏页不是问题，删除质量门限后结果不变）。生产代码未改动。
- **Stitcher replacement landed (2026-10-18)**: `PlacementEngine` + `WindowedEdgeMatcher` (`src/stitch/engine.rs`), `LegacyPipeline` behind `stitch-legacy`, `ScriptedEngine` as the test mock. Same 480-frame corpus: silently misplaced 278 → 11, position jumps 205 → 2, per-frame 6.3 ms (tracking) / 4.2 ms (wheel). Red border + 5 fps while refusing. Two defects only surfaced after wiring: stale-edge recovery became a gate bypass (2 → 29 misplaced) and the dirty-edge scan cost 4.3 ms/frame while never hitting — see lessons 17 and 18.
- **Direction + DMS head-to-head (2026-10-18)**: `docs/stitch-direction-and-dms.md`；方向消融（H/V/H+V 在正常网页等价，双方向在 tallgrid σ=10 时把 9/9 稀释到 0/9）+ DMS 原样接入同 harness 对比（720 帧：DMS 90 次静默跳变 / 2.55 ms；本设计 2 次 / 13.4 ms / 覆盖率 58.6% vs 55.9%）。结论：保留单方向（横向）；DMS 的 `seamAppend` 不借鉴。生产代码未改动。
- **Red border recalibration (2026-10-18)**: real-browser corpus (headless Chrome, `Emulation.setDeviceMetricsOverride` 960x700 DPR 1, 98 scroll positions, `docs` page) replaced the synthetic one for threshold calibration. Old gates (`sep 0.80` / `bm 0.10`): 8 accepted / 89 refused / 0 misplaced. New gates (`sep 0.45` / `bm 0.28`): **97 accepted / 0 refused / 0 misplaced**, jumps still 0/12 wrongly accepted. Three defects found: thresholds calibrated on synthetic frames (see lesson 19), no per-frame displacement cap (630-row jumps accepted on 70 rows of evidence), and the runner-up definition measuring the winner's own shoulder instead of a rival peak (a 235-row card grid scored `sep = 1.000` while a candidate one period away matched at cost 0.000). Added `PushResult::Pending` with `REFUSAL_PATIENCE = 8` so a single ambiguous frame no longer turns the border red. Sub-pixel scrolling was investigated and **disproved**: at DPR 1 browsers quantise scroll positions to integer pixels.
- **Hyprland findings (2026-10-12)**: `docs/hyprland-findings.md` records three Hyprland-side problems (wheel passthrough, missing cursor in cursor-requested frames, cursor not removable from region frames), each with triggers, upstream evidence, and what remains separately fixable on our side. Mechanisms are source-verified; none reproduced end-to-end on a live Hyprland session yet.
- **Acceptance criteria hardened (2026-10-20)**: `replay-frames` gained coverage (no canvas row uncovered), band (no accepted frame's content displaced from its own top), chain-drift, and corpus-adaptive pairwise-outlier criteria; oracle/locate parallelised (real-1: 30 min → ~5 s). All six corpora clean — real-1: **204 accepted / 0 no-match / 0 misplaced / 0 uncovered / 0 displaced bands**. Verdict: jumpy scroll with heavy duplicates is handled correctly by the engine; no stitcher change made or needed (see lesson 21). Commits `e125c33`, `a749424`, `b618723`.
- **DMS head-to-head on real frames (2026-10-20)**: `docs/dms-stitch-comparison.md` §15, harness in `tools/dms-cmp/` (DMS source fetched at build time, gitignored). Same real-1 frames, same machine: DMS 0.123 ms/frame vs ours 1.82 (mean), but DMS output = 55% of expected height, 11 invisible seams, 30 whole-frame misplaced writes (+40~+280 rows), 72 silent drops; ours 0/0/0 with full coverage. Both sides far under the 33 ms budget — correctness, not speed, is the differentiator on real wheel-scrolled content. Known gap of ours: full-canvas realloc+copy per accepted append (≈16.5 MB/frame at 8.5k rows) — Optimization Backlog candidate.
- **Local install of the fixed stitcher (2026-10-20)**: HEAD `2271704` packaged via the established recipe (git-archive tarball → isolated dir → local-source PKGBUILD `screenshot-niri-local 0.1.0-15`, `/tmp/opencode/pkg-local/`) and installed with `pacman -U`, upgrading `0.1.0-2` (which predated the coordinate-bug fixes). makepkg `check()` passed (cargo test --release in the isolated tree); installed `/usr/bin/screenshot` hash matches the packaged binary. This build carries: the two coordinate/guard fixes (`b4f8fd4`), the acceptance criteria + parallel replay, the DMS comparison tooling. GitHub `origin/niri` still trails local HEAD, so the repo PKGBUILD (git source) keeps building outdated code until pushed.
- **Overlay UX fixes (2026-10-20)**: four user-reported issues fixed. (1) The frozen render path hardcoded the white border in `overlay_pixel`, so a drag spanning outputs never turned the warning colour; the colour is now threaded through `draw_overlay{,_region}` from the same `border_color_for_state` decision the live path uses, and spans warn live during the drag (white again once released in normal mode — a settled spanning selection is valid because capture composites per-output pieces). (2) Warning colour is now white-red `[128,128,255]` (BGRA) everywhere instead of pure red (user choice: solid blend, not stripes). (3) `PromoteLong` calls `drop_frozen_bases` on the key press: frozen outputs cleared + live render, so the real screen shows immediately instead of after session handover. (4) Edit-drag hole is the current box ∪ in-flight region, not the drag-trajectory union: shrinking now moves the dim edge with the border (enlarging was already continuous because the union grew with the box). `edit_union` removed; a stale pending region is dropped during edits (`drop_invalid_pending`) since that frame is already discarded by sticky invalidation. 155 lib + 176 bin tests pass.
- **Local install 0.1.0-16 (2026-10-20)**: HEAD `d1ff6d2` (the four overlay UX fixes) packaged with the same recipe (git-archive → isolated dir → local PKGBUILD, pkgrel 16) and installed with `pacman -U`; makepkg `check()` passed and the installed binary hash matches the packaged one. Awaiting real-machine confirmation of the four behaviours: live white-red border when a drag crosses outputs, white-red warnings everywhere, frozen image withdrawn on the `L` press, and smooth shrink in edit mode.
- **Normal-mode spanning selections are valid (2026-10-22)**: user-reported bug — normal mode flagged a selection that crossed outputs with the white-red warning border. Normal mode composites per-output pieces (`SelectedViewport::from_outputs` → `composite_captured_region`), so spanning is a supported capture and never needed a warning; only long mode cannot span. `border_color_for` lost its `drag`/`edit_drag` parameters and now warns on `spans && long_mode` (plus the independent `stitch_warning`), so a normal-mode spanning selection stays white during the drag, after release, and in edit mode. The long-mode clamp paths (`PromoteLong`, long-mode release) are untouched. See lesson 24 for why the warning existed at all.
- **Local install 0.1.0-18 (2026-10-22)**: HEAD `e551fef` (normal-mode spanning selections no longer warn) packaged with the same recipe, pkgrel 18, installed with `pacman -U`; makepkg `check()` passed (168 lib + 189 bin), installed binary sha256 `7def6148…` matches the package. Awaiting real-machine confirmation that a normal-mode drag across outputs keeps the plain white border throughout.
- **Local install 0.1.0-17 (2026-10-22)**: HEAD `6f08b20`（颜色校验行映射修复 + 引擎测试去伪）packaged with the same recipe (git-archive tarball → isolated `/tmp/opencode/pkg-local/` → local PKGBUILD, pkgrel 17) and installed with `pacman -U`, upgrading `0.1.0-16`. makepkg `check()` passed (168 lib + 189 bin tests, 1 ignored each); installed `/usr/bin/screenshot` sha256 `921bbab3…` matches the packaged binary; `--version` reports 0.1.0. Awaiting real-machine confirmation of long capture with the corrected colour check — the failure mode it fixes is a *silent refusal* after a prepend, so the visible symptom would be a red border appearing mid-scroll where it previously did not.
- **Low-contrast corpus and fixes (2026-10-20)**: `testdata/frames/lowcontrast-2b` (generated by `testdata/frames/gen-lowcontrast.py`: alternating grays 128/130 — **2 levels apart** — random run lengths 12–48 px, so non-periodic and no long flat block). Initially 0 accepted / empty canvas. Two absolute thresholds were at fault: near-duplicate detection used a fixed 2.0 mean difference (a real 60 px scroll on 2-level content differs by ~1.0, so every moving frame was dropped), and boundary quantisation used absolute levels 8/26 (all boundaries fell to level 0, so every frame was refused). Fixed by making the duplicate threshold relative to the frame's luminance range (10%, clamped to the old absolute value) and, for frames whose peak boundary never reaches level 1, scaling deltas by their own peak. Two gates also needed correcting: `EDGE_MIN_COMPARABLE_ROWS` 8 → 3 (stripe content has boundaries only at run edges; **not 1** — motion-blurred real-1 frames produce a single lucky row and reintroduced 8 displaced-band frames), and runner-up/rival selection now requires comparable evidence (¾ of the winner's boundary rows) so a one-row coincidence is not treated as a rival while a true periodic decoy still refuses. Result: 78 accepted / 0 no-match / 0 misplaced / 0 uncovered (canvas 6620 rows vs truth 6285); delta 1 refuses instead of guessing (47/40/0). real-1 unchanged 204/0/0/0/0; other five corpora unchanged. Commit `137f174`.
- **Fractional scaling: overlay sharpness + normal-mode capture (2026-10-23, worktree `fractional-scale-overlay`)**: two user-reported symptoms, one cause — `wl_output.scale` used as the logical-to-pixel ratio. Normal mode now derives each piece's pixel ratio from the frozen capture (`image.width / logical width`, edges mapped so pieces stay contiguous), so a whole-output selection on a 1.5 output crops 1920×1080 instead of asking for 2560×1440 and aborting the composite. The overlay buffer is `max(content pixels, ceil(logical × preferred_scale / 120))` with `wp_viewport` mapping it onto the logical surface; frozen and live renderers, including the stitched preview, work in buffer pixels, so the live path keeps the dense buffer instead of resizing at `L`. `wp_fractional_scale_v1` supplies the density (fallback 120 when not advertised); without `wp_viewporter` the buffer stays logical. New tests: `overlay_buffer_size_never_shrinks_below_content_or_density`, `frozen_overlay_maps_buffer_pixels_through_the_logical_grid`, `preview_fills_a_denser_buffer_without_gaps`, `capture_regions_follow_the_capture_pixel_ratio_on_fractional_scale`, `mixed_scale_selection_places_pieces_contiguously` (a destination offset mapped in global coordinates instead of the output's local frame placed the next piece one column early, 142 vs 143); the four behavioural ones were verified to fail against the old implementation. Merged into `niri` as `c16711f` on top of `a40e23d`: 181 lib + 202 bin tests pass (default and `trace-logs`), 179 + 200 under `stitch-legacy`; the seven-frame corpora are unchanged (real-1 204 / lowcontrast-2b 78, 0 misplaced). Review follow-up: buffer creation now waits for the layer-surface configure (`OverlaySurface::configured`), because `preferred_scale` is sent on the surface's first commit and could otherwise attach a buffer before the configure is acked. Hardware verification on a 1.5 output is still pending (frozen image sharpness, `1` produces a full-resolution file, spanning selection produces one file).

- **Local install 0.1.0-22 (2026-10-23)**: HEAD `988c879` packaged with the established recipe (git-archive tarball → `/tmp/opencode/pkg-local/` → local-source PKGBUILD, pkgrel 22) and installed with `pacman -U`, upgrading `0.1.0-21`; makepkg `check()` passed, installed `/usr/bin/screenshot` sha256 `3380bbd0…` matches the packaged binary, `--version` reports 0.1.0. This is the first build carrying all of: impulse axis routing + the horizontal axis on the same judge (`bf15cce`), the zero-delta-at-a-turn rule and the edit-box direction memory (`18d9c92`), the review fixes (`a40e23d`), the fractional-scale overlay + capture-ratio composite (`c16711f`), and the layer-configure guard (`988c879`). Awaiting real-machine confirmation of: a serpentine walk over a wide page, a single-boundary page, an arch (∩) capture, a normal-mode selection spanning outputs, a horizontal step with ←/→, and on a 1.5-scaled output the frozen-overlay sharpness, `1` producing a full-resolution file, and a 1.5+1.0 spanning selection producing one contiguous file.

- **Local install 0.1.0-23 (2026-10-23)**: HEAD `f03c0ec` packaged (pkgrel 23) and installed with `pacman -U`, upgrading `0.1.0-22`; `makepkg check()` passed, installed `/usr/bin/screenshot` sha256 `6333e38d…` matches the package. Carries the long-capture overlay density fix (`wl_output.mode` as the density source when there is no frozen capture) and the spanning-box discard. Awaiting real-machine confirmation: `--long` preview sharpness on the 1.5 output, and a spanning drag in long mode releasing to an empty selection instead of a clamped box.
- **Local install 0.1.0-24 (2026-10-23)**: HEAD `295e38c` packaged (pkgrel 24) and installed with `pacman -U`, upgrading `0.1.0-23`; `makepkg check()` passed, installed `/usr/bin/screenshot` sha256 `a3e200d9…` matches the package. Carries the direct buffer→canvas preview mapping (the actual long-capture blur) and the undoable spanning edit drag. Awaiting real-machine confirmation: `--long` preview sharpness at 1.5x, and an edit drag across the seam returning to its starting box.
- **Local install 0.1.0-25 (2026-10-23)**: HEAD `9418914` packaged (pkgrel 25) and installed with `pacman -U`, upgrading `0.1.0-24`; `makepkg check()` passed, installed `/usr/bin/screenshot` sha256 `d8b51791…` matches the package. Review-only delta over 0.1.0-24 (no behaviour change in the tested paths): the preview mapping floors instead of truncating toward zero (≤1 px on the already-captured content left of / above the box), a guard that refuses to paint a preview on a disjoint output, and a stale doc comment. Awaiting the same real-machine checks as 0.1.0-24: `--long` preview sharpness at 1.5x, and an edit drag across the seam returning to its starting box.
- **Long-capture preview softness, and undoing a spanning edit drag (2026-10-23)**: follow-ups from real-machine testing of the fractional-scale merge. (1) **The preview stayed soft after the density fix, and the density was not the cause.** The first attempt gave `--long` a density source (the output's `wl_output.mode`, since niri does not advertise `wp_fractional_scale_v1`) and the buffer did become 1920x1080 — but the user still saw a soft preview. A probe of the compositor settled where the pixels come from: a 200x100 *logical* region on the 1.5 output comes back **300x150** (1.5x), so the capture and the stitched canvas were always full density. The bug was the **mapping**: `draw_preview_on_overlay` converted buffer → global logical → capture pixel. The first step floors to logical pixels and the second re-expands by 1.5, so the canvas was sampled at 1x and drawn at 1.5x — a nearest-neighbour upscale that drops one stitched column in three, which is exactly "the preview is blurry". Fix: map buffer → canvas **directly** (the selection's extent in buffer pixels plus the capture density), which is an identity whenever both grids agree. Pinned by `a_fractional_buffer_maps_the_preview_one_to_one_with_the_canvas` (4x4 logical output, 6x6 buffer, 3x3 capture): the old mapping leaves the selection's first buffer pixel empty and shifts the rest; the new one shows canvas (x,y) at buffer (1+x,1+y) exactly. The mode density fix stays — without it `--long` has a logical-sized buffer and the preview is downscaled — but it was not the reported defect, and the first write-up of this entry claimed it was. (2) **A long-mode edit drag could not cross outputs at all** (the box was clamped to the output it started on), so the red warning never appeared and the pointer looked stuck at the seam. The user asked for the drag to be undoable instead: drag bounds are now the whole desktop (`selection_drag_bounds`), the box crosses and the border turns red, and releasing it puts the box back where the drag started (`settled_edit_rect`) — as if nothing had been dragged — so nothing is captured or stitched from the invalid box. Normal mode keeps the dragged rect (spanning is a supported capture there). 186 lib + 207 bin tests pass (184 + 203 under `stitch-legacy`); corpora unchanged.

- **Local install 0.1.0-28 (2026-10-24)**: HEAD `cc5e779` (keep the matcher's canvas across a box edit + anchor on guard failure) packaged with the same recipe (`git archive` → `/tmp/opencode/pkg-local/` → local PKGBUILD, pkgrel 28) and installed with `pacman -U`, upgrading `0.1.0-27`; `makepkg` **with** `check()` passed (218 + 240 tests, 1 ignored each), `pacman -Qkk` reports 0 altered files and the installed `/usr/bin/screenshot` sha256 `57198897…` matches `$pkgdir` exactly. Awaiting real-machine confirmation: big box → scroll up → shrink the box (height and, separately, width) → scroll back must keep stitching frame by frame, with the preview following.
- **Local install 0.1.0-29 (2026-10-24)**: HEAD `b9e4c17` (width/layout edits rebuild the matcher's descriptor from the canvas) packaged with the same recipe (`git archive` → `/tmp/opencode/pkg-local/` → local PKGBUILD, pkgrel 29) and installed with `pacman -U`, upgrading `0.1.0-28`; `makepkg` **with** `check()` passed, `pacman -Qkk` reports 0 altered files and the installed `/usr/bin/screenshot` sha256 `9f824a73…` matches `$pkgdir` exactly. This build supersedes 0.1.0-28 and carries both halves of the fix: height-only resize keeps the canvas, width change or horizontal move rebuilds it from the pixels. Awaiting real-machine confirmation: big box → scroll up → shrink the box (bottom edge, then right edge too) → scroll back must stitch frame by frame with the preview following.
- **Local install 0.1.0-35 (2026-10-24)**: HEAD `6d0ebfe` (red border after 5 refusals; thin continuation searches the guard band with a half-frame overlap requirement; 4K column pooling) packaged with the local recipe, pkgrel 35, installed with `pacman -U` over 0.1.0-34. `makepkg` with `check()` passed, `pacman -Qkk` reports 0 altered files (11 total), installed `/usr/bin/screenshot` sha256 `53e7abaf…` matches `$pkgdir`. Awaiting real-machine confirmation on two things: the red border should appear after ~170 ms of no placement instead of ~270 ms, and a nearly blank page must keep stitching (0.1.0-33's thin stage now also accepts steps that do not match the extrapolated prediction, as long as half the frame still overlaps).
- **Local install 0.1.0-34 (2026-10-24)**: HEAD `ae1c7a4` (slice-based `BinLayout::means_into` + one fused sampled pass for the duplicate check; `real-1` canvas byte-identical) packaged with the local recipe, pkgrel 34, installed with `pacman -U` over 0.1.0-33. `makepkg` with `check()` passed, `pacman -Qkk` reports 0 altered files (11 total), installed `/usr/bin/screenshot` sha256 `e86bcd77…` matches `$pkgdir`. Behaviour is unchanged from 0.1.0-33 by construction (all nine corpora replay identically); this build is only faster: push p50 3.65 → 3.17 ms at 1080p, 13.50 → 11.82 ms at 4K, UI thread 4.32 → 3.77 ms at 1080p.
- **Local install 0.1.0-33 (2026-10-24)**: HEAD `5f681e4` (`thin_continuation` — thin evidence placed only with perfect structure, a strictly worse runner-up, whole-overlap pixel agreement and an impulse-window offset) packaged with the local recipe, pkgrel 33, installed with `pacman -U` over 0.1.0-32. `makepkg` with `check()` passed, `pacman -Qkk` reports 0 altered files (11 total), installed `/usr/bin/screenshot` sha256 `240d333e…` matches `$pkgdir`. Awaiting real-machine confirmation on a nearly blank page (terminal/document with one line of text): the long capture must keep stitching through the blank stretches instead of freezing after the first screenful.
- **Local install 0.1.0-32 (2026-10-24)**: HEAD `593b455` (far-placement gate made relative — `used ≥ window_used`, colour-verified winner, runner-up refuted by pixels) packaged with the local recipe, pkgrel 32, installed with `pacman -U` over 0.1.0-31. `makepkg` with `check()` passed, `pacman -Qkk` reports 0 altered files (11 total), installed `/usr/bin/screenshot` sha256 `bbe49c4e…` matches `$pkgdir`. Supersedes 0.1.0-31's flat `≥5` rows floor, which would have refused a far recovery on a one-boundary page and on the comb canvas after a box shrink. Awaiting real-machine confirmation as for 0.1.0-31.
- **Local install 0.1.0-31 (2026-10-24)**: HEAD `a21101f` (guard band searched whole + far-placement evidence floor, lesson 33) packaged with the local recipe, pkgrel 31, installed with `pacman -U` over 0.1.0-30. `makepkg` with `check()` passed, `pacman -Qkk` reports 0 altered files (11 total), and the installed `/usr/bin/screenshot` sha256 `dba103a7…` matches `$pkgdir`. `capture-frames` ships as `/usr/bin/screenshot-capture-frames` as before. Awaiting real-machine confirmation: a long capture with a fast flick (or scrolling through blank stretches) must keep the preview continuous and the final PNG free of far-jumped sections; a scroll back after a jump should recover without duplicated blocks.
- **Local install 0.1.0-30 (2026-10-24)**: HEAD `750fab8` (capture-frames matches the production flow and no longer lets PNG encoding set the capture cadence) packaged with the local recipe, pkgrel 30; this is the first local package that ships `capture-frames` as `/usr/bin/screenshot-capture-frames` alongside `screenshot`. `makepkg` with `check()` passed, `pacman -Qkk` reports 0 altered files (11 total). Use: `screenshot-capture-frames --out <dir>` — drag or `L`, scroll, `E` edits the box, arrows hint direction, `Enter`/`Space` finishes, `Esc` cancels; `--fps` defaults to the config's `max_fps`. Replay with `./target/release/replay-frames --dir <dir>`.
- **A shrunk box could not scroll back at all (2026-10-24)**: user-reported — big box, scroll up, shrink the box, then scrolling back stitched nothing and the preview froze (no red border: `Pending` does not paint one). Two defects, see lesson 32: `push_geometry_frame` reset the matcher on *every* geometry change (throwing away 3600 rows of descriptor history for a change that only altered the frame's height), and the anchor was gated on `REFUSAL_PATIENCE`, which never ends when every frame is taller than the box (the guard cannot even score a non-overlapping position). Fix: keep the canvas unless the width or the horizontal extent changed, `commit_known_step` writes the edited frame without folding the box's own move into `last_delta`/`trend`, the engine gets the logical top (`frame_y + new_crop.y`) instead of the pixel canvas's re-based row, and the anchor runs whenever the guard has nothing (`REFUSAL_PATIENCE` keeps the border and the frame-rate drop). Repro before the fix: 12 frames `Pending`, then `NoMatch` for the rest of the scroll, preview frozen; after: every one of 11 back-steps accepted on its true delta. Corpora identical to the HEAD binary (real-1 204 accepted / 0 no-match / 0 misplaced / 0 uncovered / 0 displaced bands, `delta differs` 1, `ambiguous` 2; real-long 97, real-scroll 7, mini 3, pipeline-test 7, pipeline-bad 7, lowcontrast-2b 78). The same report also covered a *narrower* box, which is a different failure: a width change really does invalidate every stored row (the 48 bins are cut across the width), so the matcher was rebuilt from the pixels the canvas already holds (`reseed_from_canvas`, 512-row bands, one row of margin, rows that do not cover the whole new x range skipped). Rebuild cost: 148 ms for a 25 800-row × 2 000 px 4K canvas (one-off, after the edit is released), 20–40 ms for the thousand-row canvases the corpora reach. Regression tests `a_shrunk_box_still_follows_a_scroll_back_longer_than_itself` and `a_narrowed_box_rebuilds_the_matcher_from_the_canvas`; `an_arch_keeps_the_gap_between_its_legs_transparent` caught the first, wrong version (zero rows marked filled). Tests 219 + 240 (default; `stitch-legacy` 218 + 240, the new tests are default-only), `trace-logs` and both feature combos green, clippy warning set unchanged. 4K `stitch-bench` ×3: push p50 13.36–13.49 ms, preview mean 2.65–2.98 ms — hot path untouched.
- **Guard window + far-placement evidence (2026-10-24, real-2 corpus)**: the user captured a fresh corpus with `screenshot-capture-frames` (`real-2`: 1291 frames, 4 geometry phases, terminal page with large blank stretches) after reporting real-use misplacement the tests never caught. Replay showed 6 frames written 400–1000 px away, all after a fast flick. Two fixes (lesson 33): the guard now searches its whole `pos ± rows` band (`tie_centre` added to `decide_ring`; the old code intersected the band with `prediction ± radius`, which a runaway prediction emptied), and a far placement (`|top − pos| ≥ rows`) must, relative to the frame's own evidence, compare as many boundary rows as any plausible candidate in its window, be colour-verified, and leave the runner-up refuted by the pixels (`rival ≥ (winner + 30)/2`) — the first version used an absolute `≥ 5` rows floor, which the user correctly rejected because the contract is "use what the frame has" (a one-row page must still stitch); the relative form also stops a sliver match while keeping the shrunk-box scroll-back (comb canvas, edge-extending jumps) legal. After: far misplacements 6 → **0** on real-2, all seven older corpora identical to the HEAD baseline (real-1 204/0/0, real-long 97, real-scroll 7, mini 3, pipeline-test 7, pipeline-bad 7, lowcontrast-2b 78), tests 221 + 243 default / 220 legacy / trace combos green, clippy warning set unchanged. What remains on real-2 is ±60 px single-line ambiguity on repetitive terminal rows and motion-blurred/torn frames — content the pixels themselves cannot resolve; the `MISPLACED` summary counts those too, so it is not a monotone quality signal.
- **Edit-mode drags repainted nothing in long mode (2026-10-24)**: user-reported — after pressing `E`, dragging the box changed nothing on screen, and the box appeared at the dragged position only after leaving edit mode. `request_render` records a throttled redraw request and `flush_render_request` consumes it, but the consumer was called only from `run_selection`; long capture drives the same `UiState` through `dispatch_poll` and never ran it, so every edit-motion request was stranded until an unrelated render (`update_long_capture_preview` → `queue_render`) repainted the overlay. Fix `c72389d` flushes the request on both `dispatch_poll` return paths (lesson 31). Local install `0.1.0-27`: `git archive` of `c72389d` → `/tmp/opencode/pkg-local/` → local PKGBUILD, `makepkg` **with** `check()` (217 + 239 tests, 1 ignored each) → `pacman -U`; `pacman -Qkk` reports 0 altered files and the installed `/usr/bin/screenshot` sha256 `415631ce…` matches `$pkgdir` exactly. Awaiting real-machine confirmation that the box follows an edit-mode drag in `--long`.

---

## Optimization Backlog

未排期的优化方向统一记在 **`docs/backlog.md`**（P0/P1/P2 + 每条的证据与下一步），不再在本文件维护第二份。原列表里的遮罩条带化、dmabuf/GPU、诊断资产去留已原样搬过去；overlay 缓冲 3→2 与「接受路径整画布重分配」两项已完成（前者是现在的 2 块，后者由 `CanvasStore` 原地增长取代），不再作为待办。
