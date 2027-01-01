# 4K 测试与录制台

在独立的 Xvfb + niri 桌面上运行真正的 `screenshot`。默认是原生 3840×2160、1×，从 niri IPC 核对尺寸。测试和录制不需要实体 4K 屏，也不会连接宿主显示、会话剪贴板、家目录或网络。合成页面、视觉设计及分镜随源码保存。

## 运行

```sh
cargo build --locked --release --bin screenshot
sh tools/wayland-lab/demo.sh --test-only target/release/screenshot target/demo-check
sh tools/wayland-lab/demo.sh target/release/screenshot dist/demo-4k
```

输出目录必须是新目录。`Xvfb` 不在 PATH 时加 `--xvfb /path/to/Xvfb`。
依赖：Linux、`bwrap`、支持窗口坐标的 niri 26.12+、Xvfb、`xdotool`、`wl-paste`、Python 3.9+、C 编译器、`pkg-config`、`wayland-scanner`、Wayland client 开发文件、`wayland-protocols`、`rsvg-convert`、ImageMagick 7。录制还需要 X11/Xext 开发文件、FFmpeg（FFV1、libx265）和 FFprobe。字幕用 Noto Sans CJK SC，等宽字用 DejaVu Sans Mono。

`--test-only` 跳过录制与编码，验证框选和长图相对确定像素源逐字节一致、双窗在同一图内且左右内容正确、每次 PNG 和剪贴板一致，以及 S 选屏、Esc 取消。合成页面按确定的距离滚动，每步等到 screencopy 收到新帧，再推进下一步。方向回归工具保持独立，仍可做宿主画面与 Wayland 输出的交叉验证。该录制台只有一个输出；多显示器、混合缩放和实体滚轮手感仍应在目标桌面验证。

## 分镜

| 段落 | 画面与操作 | 验收 |
|---|---|---|
| 开场 | “所见，即所截”，深蓝背景和等高线 | 2.55 秒，首次观看能读清标题 |
| 框选 | 在 Fieldnotes 的主图上拖动，停留，再释放 | 白边清楚、区域内外层次分明；紧接着展示实际 PNG |
| 多窗 | 进入 W 模式，依次点两窗圆形徽标，按 P 确认 | 两个徽标都变勾；展示拼图。P 是向调用脚本请求贴图，不在视频中模拟外部贴图程序 |
| 长图 | 从一屏内框出区域，逐段滚动地图内容，Enter 完成 | 右侧窗口不动，实时预览增长；展示生成的纵向 PNG |
| 收尾 | “让截图跟上思路”与项目仓库地址 | 2.8 秒，可直接读出地址 |

## 母版与发布版

- `clips/`：三段桌面素材，直接读取嵌套 niri 窗口的 RGB 像素，写为 FFV1 v3（4K/30、切片 CRC）。拖动与页面更新按步骤采样；停留处有意复用同一画面，播放节奏不随实时编码速度变化。这不是帧率性能测试。
- `captures/`：真实 UI 写出的 PNG；`verification.json` 保存尺寸、被测二进制和 niri 版本。
- `screenshot-4k-ffv1.mkv`：含标题、字幕与成果图的无损母版，无音轨。
- `screenshot-4k-h265.mp4`：从该母版用 CPU `libx265 -preset slow -crf 15` 编码，Main 10、BT.709、`hvc1`，无音轨。转码不会放大画面。想换发布参数，先把旧 MP4 移开，再运行 `python3 -B tools/wayland-lab/edit.py dist/demo-4k --crf 17`，无需重录或重剪。
- `storyboard.jpg`：8 段接触表；`logs/` 有 Wayland 与编码日志。素材帧数、尺寸或 PNG 验证失败时会终止剪辑。

需要手拍时，优先只补自动化不擅长的镜头，例如真实双屏、交互移动窗户或多方向滚动。单独准备 3840×2160 的干净测试桌面，以 FFV1 RGB/BGRA 录下原始动作，留出镜头首尾停顿，和自动采集的素材一起剪。先查看 `storyboard.jpg` 和需要替换的原片，避免为修一个镜头重录全片。
