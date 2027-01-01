# Wayland 测试与录制台

## 1080p 英文宣传片：真实桌面，一条连续原片

`promo.sh` 在 1920×1080 的独立 niri 上打开真实 Chromium、Zed 和 Kitty。
网页是 Python 官方教程的离线原版，Zed 打开的文件是实际运行的 [shell 适配器](workflow.sh)。
右上角橙色读数来自前台 `screenshot` 进程的 `/proc` 采样：CPU 的 100% 相当于占满一个逻辑核，
RAM 是常驻内存（RSS，含进程的共享常驻页）。每 0.5 秒按录制现场的时间采样一次，未运行时显示 `—`。
它反映这次录制中的实际占用；录像的播放节奏与采样时的现场时间不同。

```sh
mkdir -p target/promo-input
curl -fL https://docs.python.org/3.14/archives/python-3.14-docs-html.zip \
    -o target/promo-input/python-docs.zip
unzip -q target/promo-input/python-docs.zip -d target/promo-input
sh tools/wayland-lab/promo.sh --docs target/promo-input/python-3.14-docs-html \
    target/release/screenshot dist/demo-english
```

依赖见下方测试台，此外需要 Chromium、Zed (`zeditor`)、Kitty、带 WebSocket 的 Node.js、
Adwaita Sans，以及支持 `ass` 滤镜的 FFmpeg。`--test-only` 跳过录制和剪辑；`--xvfb PATH` 可指定 Xvfb。
Chromium 加载只读挂载的官方离线文档；本地调试接口只读取滚动位置和粘贴进笔记的图片尺寸。
录制用的 niri 配置绑定了 `PrtSc`，按的是真实启动键。

| 章节 | 实录 |
|---|---|
| Area | `PrtSc` 启动，拖选松开，检查 PNG 与剪贴板一致。 |
| Long Screenshot | 拖选后按住鼠标 → 按 `L` → 松开 → 滚动 → `C` → 拉宽 → `C` → 接着滚 → `Enter`。核对浏览器实际位移、PNG 尺寸与透明边缘。 |
| Windows | 按 `W`，先选 Chromium，再按 `↓` 切到另一工作区选 Zed，`Enter` 导出拼图。 |
| Full Screen / Paste | `S` 打开选屏，点选后 `Enter`；在 Chromium 的笔记页里按 `Ctrl+V` 粘贴实际 PNG。 |
| Use a Script | Kitty 运行 [README 中的组合命令](../../README.md#combine-capture-file-uri-clipboard-and-a-shell-command)，按 `P` 后核对 `tee` 记录的路径和 `wl-paste` 返回的 URI。录制以外还测试 `E/P` 会各向外部命令传一个完整的路径，`Esc` 不会运行它。 |

`clips/continuous.mkv` 是一路实录，`timeline.json` 记录章节、就地动作提示、输入反馈和资源读数的帧位置，
`verification.json` 保存实际输出。剪辑用整屏灰幕与短英文标题做章节，用橙色线条图标指示真实输入。
需要重剪时，从原片和时间线运行 `python3 -B tools/wayland-lab/promo_edit.py dist/demo-english`，已有母版须先移开。
发布版仍以 RGB FFV1 母版为输入，用 CPU libx265 编码为 H.265 Main 10、BT.709；整片 30 fps，不放大分辨率。

## 4K 像素回归台

在独立的 Xvfb + niri 桌面上运行真正的 `screenshot`。默认是原生 3840×2160、1×，从 niri IPC 核对尺寸。测试和录制不需要实体 4K 屏，也不会连接宿主显示、会话剪贴板、家目录或网络。合成页面、视觉设计及分镜随源码保存。

### 运行

```sh
cargo build --locked --release --bin screenshot
sh tools/wayland-lab/demo.sh --test-only target/release/screenshot target/demo-check
sh tools/wayland-lab/demo.sh target/release/screenshot dist/demo-4k
```

输出目录必须是新目录。`Xvfb` 不在 PATH 时加 `--xvfb /path/to/Xvfb`。
依赖：Linux、`bwrap`、支持窗口坐标的 niri 26.12+、Xvfb、`xdotool`、`wl-paste`、Python 3.9+、C 编译器、`pkg-config`、`wayland-scanner`、Wayland client 开发文件、`wayland-protocols`、`rsvg-convert`、ImageMagick 7。录制还需要 X11/Xext 开发文件、FFmpeg（FFV1、libx265）和 FFprobe。字幕用 Noto Sans CJK SC，等宽字用 DejaVu Sans Mono。

`--test-only` 跳过录制与编码，验证框选和长图相对确定像素源逐字节一致、双窗在同一图内且左右内容正确、每次 PNG 和剪贴板一致，以及 S 选屏、Esc 取消。还验证关闭已选窗口后的三种结果：保留仍打开的选窗、回退到活动窗口、工作区为空时不输出。合成页面按确定的距离滚动，每步等到 screencopy 收到新帧，再推进下一步。方向回归工具保持独立，仍可做宿主画面与 Wayland 输出的交叉验证。该录制台只有一个输出；多显示器、混合缩放和实体滚轮手感仍应在目标桌面验证。

### 早期合成场景

| 段落 | 画面与操作 | 验收 |
|---|---|---|
| 开场 | “所见，即所截”，深蓝背景和等高线 | 2.55 秒，首次观看能读清标题 |
| 框选 | 在 Fieldnotes 的主图上拖动，停留，再释放 | 白边清楚、区域内外层次分明；紧接着展示实际 PNG |
| 多窗 | 进入 W 模式，依次点两窗圆形徽标，按 P 确认 | 两个徽标都变勾；展示拼图。P 是向调用脚本请求贴图，不在视频中模拟外部贴图程序 |
| 长图 | 从一屏内框出区域，逐段滚动地图内容，Enter 完成 | 右侧窗口不动，实时预览增长；展示生成的纵向 PNG |
| 收尾 | “让截图跟上思路”与项目仓库地址 | 2.8 秒，可直接读出地址 |

### 4K 母版与发布版

- `clips/`：三段桌面素材，直接读取嵌套 niri 窗口的 RGB 像素，写为 FFV1 v3（4K/30、切片 CRC）。拖动与页面更新按步骤采样；停留处有意复用同一画面，播放节奏不随实时编码速度变化。这不是帧率性能测试。
- `captures/`：真实 UI 写出的 PNG；`verification.json` 保存尺寸、被测二进制和 niri 版本。
- `screenshot-4k-ffv1.mkv`：含标题、字幕与成果图的无损母版，无音轨。
- `screenshot-4k-h265.mp4`：从该母版用 CPU `libx265 -preset slow -crf 15` 编码，Main 10、BT.709、`hvc1`，无音轨。转码不会放大画面。想换发布参数，先把旧 MP4 移开，再运行 `python3 -B tools/wayland-lab/edit.py dist/demo-4k --crf 17`，无需重录或重剪。
- `storyboard.jpg`：8 段接触表；`logs/` 有 Wayland 与编码日志。素材帧数、尺寸或 PNG 验证失败时会终止剪辑。

需要手拍时，优先只补自动化不擅长的镜头，例如真实双屏、交互移动窗户或多方向滚动。单独准备 3840×2160 的干净测试桌面，以 FFV1 RGB/BGRA 录下原始动作，留出镜头首尾停顿，和自动采集的素材一起剪。先查看 `storyboard.jpg` 和需要替换的原片，避免为修一个镜头重录全片。
