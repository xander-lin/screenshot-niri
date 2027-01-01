# `Flipped180` 独立集成测试

传入已构建的 `screenshot`：

```sh
sh tools/test-output-transform/verify.sh target/release/screenshot
sh tools/test-output-transform/verify.sh --xvfb-dir /path/to/extracted-xvfb target/release/screenshot
```

`--xvfb-dir` 查找 `DIR/Xvfb` 或 `DIR/usr/bin/Xvfb`。需要 Linux、支持命名空间隔离的 `bwrap`、niri 26.12、Xvfb（及其运行库）、`xdotool`、`grim`、ImageMagick 7（`magick`、`import`）、Python 3.9+、C 编译器、`pkg-config`、`wayland-scanner`、`wayland-client` 开发文件和 `wayland-protocols`。只使用已有依赖；缺少依赖直接报错。仅在隔离环境内生成协议绑定和编译自带的 `page.c`。隔离启动脚本与 [4K 测试与录制台](../wayland-lab/README.md) 共用。

测试用自绘非对称像素、Xvfb 实际画面和 `grim` 确立方向，逐像素检查全屏、拖选和滚动长图，同时记录 `wl_output` 变换与 screencopy flags。每次在 `/tmp/opencode`（若可用）或 `/tmp` 创建独立目录，保留 PNG 和日志。无隔离环境就停止；输入和剪贴板仅作用于测试会话，退出时回收临时进程。
