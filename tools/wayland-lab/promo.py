"""Continuous 1080p product walkthrough in the private niri session."""

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import time

from demo import (TEST_TOOLS, Desktop, build_clients, capture_events, pending_damage_capture,
                  png_pixels, png_size, require, run, wait_for, window_rect)

SIZE = (1920, 1080)
FPS = 30
DOC = '/test-assets/tutorial/controlflow.html'
PARK = (1903, 1036)


class Walkthrough(Desktop):
    def __init__(self, filming):
        super().__init__(filming, size=SIZE, fps=FPS, config=TEST_TOOLS / 'wayland-lab/promo.kdl')
        self.timeline = []
        self.pointer_position = PARK
        self.env['PATH'] = '/test-bin:' + self.env['PATH']

    def open_apps(self):
        self.env['XDG_SESSION_TYPE'] = 'wayland'
        self.env['XDG_CURRENT_DESKTOP'] = 'niri'
        if shutil.which('dbus-daemon'):
            self.spawn(['dbus-daemon', '--session', '--nofork', '--address=' + self.env['DBUS_SESSION_BUS_ADDRESS']], 'dbus')
            wait_for(lambda: (self.runtime / 'no-dbus').is_socket(), 'private D-Bus')
        home = Path(self.env['HOME'])
        project = home / 'capture-workflow'
        project.mkdir()
        shutil.copyfile(TEST_TOOLS / 'wayland-lab/workflow.sh', project / 'workflow.sh')
        (project / 'screenshot.conf').write_text('max_fps = 30\nmax_threads = 4\nborder_width = 3\n')
        (project / 'README.md').write_text('# Screenshot workflow\n\n'
                                          'Run `sh workflow.sh --window --url -o "reading notes.png"`.\n\n'
                                          'Stdout: `saved PATH`, `e PATH`, or `p PATH`.\n'
                                          '`SHOT_EDITOR` and `SHOT_PINNER` select external commands.\n')
        zed = Path(self.env['XDG_CONFIG_HOME'], 'zed')
        zed.mkdir()
        (zed / 'settings.json').write_text(json.dumps({
            'theme': 'One Dark', 'ui_font_size': 16, 'buffer_font_size': 20,
            'buffer_font_family': 'JetBrainsMono Nerd Font', 'show_whitespaces': 'none',
            'telemetry': {'diagnostics': False, 'metrics': False},
            'features': {'edit_prediction_provider': 'none'},
            'minimap': {'show': 'never'},
        }))
        chromium = ['chromium', '--ozone-platform=wayland', '--no-sandbox', '--disable-dev-shm-usage',
                    '--disable-gpu', '--test-type', '--no-first-run', '--no-default-browser-check',
                    '--disable-background-networking', '--disable-smooth-scrolling',
                    '--force-color-profile=srgb', '--user-data-dir=/tmp/chromium', '--remote-debugging-port=0']
        self.spawn([*chromium, 'file://' + DOC], 'chromium')
        self.browser = self.find_window('chromium', 'real Chromium browser')['id']
        port = Path('/tmp/chromium/DevToolsActivePort')
        self.browser_port = wait_for(lambda: port.read_text().splitlines() if port.is_file() else [],
                                     'Chromium private inspector')[0]
        config = Path('/tmp/btop.conf')
        config.write_text('shown_boxes = "cpu mem proc"\nshow_disks = false\nupdate_ms = 1250\n'
                          'proc_sorting = "cpu lazy"\nmem_graphs = true\n'
                          'color_theme = "adwaita-dark"\ntheme_background = false\ncpu_single_graph = true\n')
        self.terminal('demo-btop', 'btop · CPU & memory', 'btop', '-c', config, '-f', 'screenshot', font='9.0')
        self.find_window('demo-btop', 'btop terminal')
        self.niri('action', 'focus-workspace', 'editing')
        self.spawn(['env', 'ZED_ALLOW_EMULATED_GPU=1', 'zeditor', '--foreground', project, project / 'workflow.sh'], 'zed')
        self.editor = self.find_window('zed', 'real Zed editor', timeout=35)['id']
        self.focus(self.editor)
        time.sleep(1.0)
        # This lab created the project from its own tracked adapter and plain text files.
        self.key('Return')
        time.sleep(.4)
        self.still('zed-ready')
        self.niri('action', 'focus-workspace', 'reading')
        self.focus(self.browser)

    def terminal(self, app_id, title, *program, font='13'):
        return self.spawn(['kitty', '--config', 'NONE', '--class', app_id, '--title', title,
                           '-o', 'linux_display_server=wayland', '-o', 'background=#1c2029',
                           '-o', 'foreground=#e2e7f0', '-o', 'font_family=JetBrainsMono Nerd Font',
                           '-o', f'font_size={font}', '-o', 'enable_audio_bell=no',
                           '-o', 'window_padding_width=10', *program], app_id)

    def find_window(self, prefix, label, timeout=20):
        return wait_for(lambda: next((w for w in self.windows() if
                        (w.get('app_id') or '').lower().startswith(prefix) or
                        prefix == 'zed' and (w.get('app_id') or '').lower().endswith('.zed')), None),
                        label, timeout)

    def window_info(self, window_id):
        return next(window for window in self.windows() if window['id'] == window_id)

    def focus(self, window_id):
        self.niri('action', 'focus-window', '--id', str(window_id))

    def caption(self, chapter, text, detail=''):
        if self.filming:
            self.timeline.append({'frame': self.recorded_frames, 'chapter': chapter, 'text': text, 'detail': detail})

    def live(self, seconds):
        """Sample niri's own animation, app redraws, or input feedback."""
        if not self.filming:
            time.sleep(seconds)
            return
        frames = max(1, round(seconds * FPS))
        self.frame_request(f'live {frames} {FPS}', frames)

    def move_to(self, point, seconds=.37):
        self.glide(self.pointer_position, point, seconds)
        self.pointer_position = point

    def key(self, keys):
        self.xdo('key', keys)

    def type_text(self, text, *, visible=False):
        if not visible or not self.filming:
            self.xdo('type', '--clearmodifiers', '--', text)
            return
        # Keep the command readable as it is typed, without synthesizing screen content.
        for part in re.findall(r'\S+\s*', text):
            self.xdo('type', '--clearmodifiers', '--', part)
            self.sample(3)

    def navigate(self, path, tab=False):
        self.focus(self.browser)
        self.live(.42)
        if tab:
            self.key('ctrl+t')
        self.key('ctrl+l')
        self.type_text(Path(path).as_uri())
        self.key('Return')
        self.live(.68)

    def drag_box(self, start, end, *, release=True):
        self.move_to(start)
        self.button(True)
        self.move_to(end, .65)
        if release:
            self.button(False)

    def scroll_browser(self, pixels):
        self.pointer_command(f'wheel {pixels}')

    def browser_y(self):
        return int(run('node', TEST_TOOLS / 'wayland-lab/browser-scroll.mjs', self.browser_port, 'file://' + DOC))

    def scroll_long(self, trace, count, amount, frames=4):
        for _ in range(count):
            before = wait_for(lambda: pending_damage_capture(trace), 'next long-screenshot damage request')
            self.scroll_browser(amount)
            wait_for(lambda: 'ready' in capture_events(trace)[len(before):], 'browser scroll appeared in screencopy')
            if self.filming:
                self.sample(frames)
        wait_for(lambda: pending_damage_capture(trace), 'long capture processed the latest scroll frame')

    def still(self, name):
        run('import', '-window', str(self.window), Path.cwd() / f'{name}.png', env=self.env)


def opening(desk):
    desk.caption('开场', 'screenshot', '给 Wayland 工作流的截图工具 · 为 niri 打磨')
    desk.move_to(PARK)
    desk.beat(1.3)
    desk.niri('action', 'open-overview')
    desk.live(.8)
    desk.caption('01 / 桌面', '在真正的 niri 上', 'Chromium · Zed · btop')
    desk.beat(1.2)
    desk.niri('action', 'close-overview')
    desk.live(.75)
    desk.move_to((710, 532))
    for _ in range(8):
        desk.scroll_browser(32)
        desk.live(.10)
    desk.beat(.6)
    desk.key('ctrl+Home')
    desk.live(.55)


def region(desk, browser):
    x, y, w, _ = browser
    desk.caption('02 / 快速截图', '冻结桌面，拖出你要的区域', 'H 切换是否保留光标 · C 微调边缘')
    desk.move_to((x + w // 2, y + 300))
    shot = desk.shot('reading-region')
    desk.key('h')
    desk.beat(.55)
    desk.key('h')
    left, top, right, bottom = x + 276, y + 180, x + w - 60, y + 558
    desk.drag_box((left, top), (right, bottom), release=False)
    desk.key('c')
    desk.button(False)
    desk.beat(.55)
    desk.drag_box((right, (top + bottom) // 2), (right - 100, (top + bottom) // 2))
    desk.caption('02 / 快速截图', 'E 保存并发出编辑请求', 'PNG 同时进入剪贴板 · 编辑器由你的脚本决定')
    desk.beat(.9)
    desk.key('e')
    path = desk.finish(shot, 'e')
    require(png_size(path) == (right - left - 100, bottom - top + 1), 'C did not change the exported region')
    desk.live(.35)
    desk.navigate(path, tab=True)
    desk.beat(1.45)
    desk.key('ctrl+w')
    desk.live(.45)


def screens(desk):
    desk.caption('03 / 选屏', '选一块屏，或用数字键直截', 'S 点选 · 1–9 单屏 · 0 全屏 · Esc 取消')
    shot = desk.shot('display')
    desk.key('s')
    desk.beat(.6)
    desk.move_to((SIZE[0] // 2, SIZE[1] // 2))
    desk.click()
    desk.beat(.8)
    desk.key('Return')
    require(png_size(desk.finish(shot)) == SIZE, 'Screen picker did not capture the native display')
    desk.live(.4)
    shot = desk.shot('cancel')
    desk.key('Escape')
    child, path, _ = shot
    require(child.wait(timeout=15) == 1 and not child.stdout.read() and not path.exists(), 'Escape produced output')
    desk.live(.35)


def badge_point(window):
    x, y, w, _ = window_rect(window, 'tile_size')
    return (round((max(x, 0) + min(x + w, SIZE[0])) / 2), max(y, 0) + 32)


def window_collage(desk):
    desk.caption('04 / 跨工作区选窗', 'W 从冻结画面切回实时桌面', '点击 Chromium 的圆圈，再用 ↓ 到 Zed 所在的工作区')
    shot = desk.shot('browser-and-zed')
    desk.key('w')
    desk.live(.5)
    desk.move_to(badge_point(desk.window_info(desk.browser)))
    desk.click()
    desk.beat(.8)
    desk.key('Down')
    desk.live(.85)
    desk.move_to(badge_point(desk.window_info(desk.editor)))
    desk.click()
    desk.beat(.7)
    desk.move_to(PARK)
    desk.caption('04 / 跨工作区选窗', '勾选随窗口走', '↑ / ↓ 查看工作区 · Enter 合成 PNG · P 发出贴图请求')
    desk.beat(.85)
    desk.key('Return')
    path = desk.finish(shot)
    _, height = png_size(path)
    require(height > SIZE[1] * 1.6, f'Cross-workspace collage lacks one window: {png_size(path)}')
    desk.navigate(path, tab=True)
    desk.beat(1.65)
    desk.key('ctrl+w')
    desk.live(.55)


def long_take(desk):
    x, y, w, _ = window_rect(desk.window_info(desk.browser))
    desk.key('ctrl+Home')
    desk.live(.55)
    first_y = desk.browser_y()
    desk.caption('05 / 一镜到底', '从普通框选接着做长图', '拖出网页正文 · 按 L 进入滚动截图')
    shot = desk.shot('python-long')
    trace = shot[2]
    start, end = (x + 286, y + 208), (x + w - 82, y + 798)
    desk.drag_box(start, end, release=False)
    desk.key('l')
    desk.button(False)
    wait_for(lambda: pending_damage_capture(trace), 'first accepted long capture')
    wheel = (start[0] + 160, start[1] + 215)
    desk.move_to(wheel)
    desk.key('Down')
    desk.caption('05 / 一镜到底', '滚动时，画布持续拼接', '方向键提供方向提示 · btop 显示这次录制环境的 CPU 与内存')
    wheel_units = 12
    desk.scroll_long(trace, 1, wheel_units)
    step_pixels = desk.browser_y() - first_y
    require(0 < step_pixels <= 300, f'Unexpected browser scroll step: {step_pixels}')
    pace = max(3, min(8, round(step_pixels / 22)))
    desk.scroll_long(trace, max(4, round(940 / step_pixels) - 1), wheel_units, frames=pace)
    desk.beat(.6)
    desk.key('c')
    desk.caption('05 / 一镜到底', '按 C 暂停滚动，改框再继续', '拉宽右边缘，前面已经拍到的部分会保留')
    desk.beat(.7)
    middle = (start[1] + end[1]) // 2
    desk.drag_box((end[0], middle), (end[0] + 57, middle))
    desk.beat(.65)
    desk.key('c')
    desk.move_to(wheel)
    desk.caption('05 / 一镜到底', '再按 C，沿新边界接着滚', '同一次长截图 · 宽度可以随内容变化')
    desk.scroll_long(trace, max(6, round(1320 / step_pixels)), wheel_units, frames=pace)
    displacement = desk.browser_y() - first_y
    desk.beat(.7)
    desk.key('r')
    desk.caption('05 / 一镜到底', 'R 检查已经拼好的画布', '琥珀色边框表示正在查看画布 · Enter 完成')
    desk.beat(1.05)
    desk.key('r')
    desk.beat(.4)
    desk.key('Return')
    path = desk.finish(shot)
    width, height = png_size(path)
    expected = (end[0] - start[0] - 2 + 57, end[1] - start[1] - 1 + displacement)
    require((width, height) == expected and displacement > 1200,
            f'Edited long capture geometry {(width, height)} differs from browser-derived {expected}')
    pixels = png_pixels(path)
    require(pixels[(width - 8) * 4 + 3] == 0 and pixels[(-8) * 4 + 3] == 255,
            'Long PNG does not retain the narrower transparent margin above the resized capture')
    desk.long_geometry = {'initial_column_width': width - 56, 'final_width': width,
                          'scroll_pixels': displacement, 'png_height': height}
    desk.navigate(path, tab=True)
    desk.caption('05 / 成品', '一张 PNG，保留改框前后的画面', f'{width} × {height} 像素 · 未经过的区域保持透明')
    desk.beat(2.4)
    desk.key('ctrl+w')
    desk.live(.55)


def workflow(desk):
    desk.caption('06 / 可组合', '截图只负责捕捉，下一步你决定', 'shell 获取动作和完整路径 · 支持路径中的空格')
    desk.focus(desk.editor)
    desk.live(.8)
    desk.beat(1.45)
    desk.terminal('demo-shell', 'Screenshot · shell', 'bash', '--noprofile', '--norc')
    shell = desk.find_window('demo-shell', 'workflow terminal')['id']
    desk.live(.7)
    pictures = Path(desk.env['HOME'], 'Pictures')
    pictures.mkdir(exist_ok=True)
    path = pictures / 'Zed capture.png'
    result = Path(desk.env['HOME'], 'workflow-result.txt')
    desk.type_text('sh ~/capture-workflow/workflow.sh --url -o "$HOME/Pictures/Zed capture.png" '
                   '| tee ~/workflow-result.txt', visible=True)
    desk.beat(.85)
    desk.key('Return')
    desk.live(1.05)
    desk.key('w')
    desk.live(.65)
    desk.move_to(badge_point(desk.window_info(desk.editor)))
    desk.click()
    desk.beat(.75)
    desk.key('p')
    wait_for(lambda: result.exists() and result.read_text().endswith('\n'), 'shell action and PNG path')
    require(result.read_text().strip() == f'p {path}' and path.is_file(), 'The wrapper did not preserve the P action and spaced path')
    uri = run('wl-paste', '--no-newline', '--type', 'text/uri-list', env=desk.env).decode().strip()
    require(uri == path.as_uri(), f'Unexpected clipboard file URI: {uri}')
    shutil.copyfile(path, desk.captures / path.name)
    shutil.copyfile(result, Path.cwd() / result.name)
    desk.caption('06 / 可组合', '脚本拿到 p PATH，剪贴板拿到文件 URI', '--window / --long 直接进入 · --fps 限帧 · --file / -o / --name 决定去向')
    desk.focus(shell)
    desk.live(.6)
    desk.type_text('wl-paste --type text/uri-list', visible=True)
    desk.key('Return')
    desk.live(.55)
    desk.beat(2.15)
    desk.caption('收尾', '截图，不打断思路', 'github.com/xander-lin/screenshot-niri')
    desk.niri('action', 'open-overview')
    desk.live(.8)
    desk.beat(2.6)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--test-only', action='store_true')
    args = parser.parse_args()
    require(Path.cwd() == Path('/test-results') and Path(DOC).is_file(), 'Use promo.sh with the official docs')
    require(not {'DISPLAY', 'WAYLAND_DISPLAY', 'NIRI_SOCKET'} & os.environ.keys(), 'Expected an isolated session')
    desk = Walkthrough(not args.test_only)
    try:
        _, pointer, desk.frame_sampler = build_clients(desk.filming)
        output = desk.start(pointer)
        desk.open_apps()
        desk.move_to(PARK)
        desk.still('desktop')
        browser = window_rect(desk.window_info(desk.browser))
        print(f'Real apps ready: {output}; Chromium {browser}; Zed {desk.editor}', flush=True)
        with desk.record('continuous'):
            opening(desk)
            region(desk, browser)
            print('PASS region C → E and PNG clipboard', flush=True)
            screens(desk)
            print('PASS screen picker and Escape', flush=True)
            window_collage(desk)
            print('PASS real Chromium + real Zed collage across workspaces', flush=True)
            long_take(desk)
            print('PASS browser long capture L → scroll → C → scroll → R → PNG', flush=True)
            workflow(desk)
            print('PASS shell P action and file URI', flush=True)
        results = {'output': output, 'browser': 'https://docs.python.org/3.14/tutorial/controlflow.html',
                   'long_capture': desk.long_geometry,
                   'files': {file.name: png_size(file) for file in desk.captures.glob('*.png')}}
        Path('verification.json').write_text(json.dumps(results, indent=2) + '\n')
        if desk.filming:
            Path('timeline.json').write_text(json.dumps({'frames': desk.recorded_frames, 'cues': desk.timeline},
                                                        ensure_ascii=False, indent=2) + '\n')
    finally:
        desk.close()
    if desk.filming:
        from promo_edit import assemble
        assemble()


if __name__ == '__main__':
    main()
