"""Continuous 1080p product walkthrough in the private niri session."""

import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess as sp
import time

from demo import (TEST_TOOLS, Desktop, build_clients, capture_events, pending_damage_capture,
                  png_pixels, png_size, require, run, wait_for, window_rect)

SIZE = (1920, 1080)
FPS = 30
DOC = '/test-assets/tutorial/controlflow.html'
PARK = (1903, 1036)
HOTKEY = Path('/tmp/home/capture-hotkey')
NOTES = Path('/tmp/home/notes.html')


class CaptureUsage:
    """Sample only the foreground capture, using elapsed wall time for CPU."""

    def __init__(self):
        self.samples = []
        self.previous = None
        self.next_sample = 0
        self.clock_ticks = os.sysconf('SC_CLK_TCK')

    def sample(self, frame):
        now = time.monotonic()
        if now < self.next_sample:
            return
        self.next_sample = now + .5
        cpu = ram = None
        current = None
        for proc in Path('/proc').glob('[0-9]*'):
            try:
                argv = (proc / 'cmdline').read_bytes().split(b'\0')
                if argv[0] not in (b'/test-bin/screenshot', b'screenshot') or b'--clipboard-provider' in argv:
                    continue
                stat = (proc / 'stat').read_text().rsplit(')', 1)[1].split()
                ticks = int(stat[11]) + int(stat[12])
                rss = re.search(r'^VmRSS:\s+(\d+) kB$', (proc / 'status').read_text(), re.M)
            except (FileNotFoundError, ProcessLookupError, PermissionError):
                continue
            if rss is None:
                continue
            ram = round(int(rss[1]) / 1024, 1)
            current = (proc.name, now, ticks)
            if self.previous and self.previous[0] == proc.name:
                _, earlier, before = self.previous
                cpu = round(100 * (ticks - before) / (self.clock_ticks * (now - earlier)), 1)
            break
        self.previous = current
        sample = {'frame': frame, 'cpu': cpu, 'ram': ram}
        if self.samples and self.samples[-1]['frame'] == frame:
            self.samples[-1] = sample
        else:
            self.samples.append(sample)


class Walkthrough(Desktop):
    def __init__(self, filming):
        super().__init__(filming, size=SIZE, fps=FPS, config=TEST_TOOLS / 'wayland-lab/promo.kdl')
        self.chapters = []
        self.hints = []
        self.clicks = []
        self.wheel_steps = []
        self.usage = CaptureUsage()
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
        NOTES.write_text('''<!doctype html>
<html lang="en"><meta charset="utf-8"><title>Reading Notes</title>
<style>
body { background:#f7f5f0; color:#272421; font:22px system-ui; margin:7vh auto; width: min(76%, 880px); }
h1 { font-size:42px; margin:0 0 12px; } p { margin:0 0 24px; color:#59534d; }
#note { min-height:420px; padding:24px 0; border-top:1px solid #c5bdb3; }
img { display:block; max-width:100%; max-height:610px; object-fit:contain; object-position:left top; }
</style>
<h1>Reading Notes</h1><p>Python · Control Flow</p>
<div id="note" contenteditable="true" aria-label="Notes"><br></div>
''')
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

    def terminal(self, app_id, title, *program):
        return self.spawn(['kitty', '--config', 'NONE', '--class', app_id, '--title', title,
                           '--directory', self.env['HOME'],
                           '-o', 'linux_display_server=wayland', '-o', 'background=#1c2029',
                           '-o', 'foreground=#e2e7f0', '-o', 'font_family=JetBrainsMono Nerd Font',
                           '-o', 'font_size=17', '-o', 'enable_audio_bell=no',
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

    def chapter(self, title, *, hold=2.2):
        if self.filming:
            self.chapters.append({'frame': self.recorded_frames, 'end': self.recorded_frames + round(hold * FPS),
                                  'title': title})
            self.beat(hold)

    @contextmanager
    def hint(self, label, icon, point):
        start = self.recorded_frames if self.filming else 0
        yield
        if self.filming:
            self.hints.append({'frame': start, 'end': self.recorded_frames,
                               'label': label, 'icon': icon, 'point': point})

    def frame_request(self, request, frames):
        # A long hold repeats the real desktop but still samples the running process.
        live = request.startswith('live ')
        while frames:
            count = min(frames, FPS // 2)
            self.usage.sample(self.recorded_frames)
            super().frame_request(f'live {count} {FPS}' if live else str(count), count)
            frames -= count

    def begin(self, name, point):
        path = self.captures / (name + '.png')
        trace = self.log_dir / (name + '.log')
        status = Path('/tmp', name + '.status')
        result = Path('/tmp', name + '.stdout')
        command = shlex.join(['/test-bin/screenshot', '-o', str(path)])
        HOTKEY.write_text(f'#!/bin/sh\nWAYLAND_DEBUG=client {command} >{result} 2>{trace}\n'
                          f'printf "%s\\n" "$?" >{status}\n')
        HOTKEY.chmod(0o700)
        with self.hint('PrtSc', 'key', point):
            self.beat(.18)
            self.key('Print')
            wait_for(lambda: trace.exists() and re.search(r'wl_keyboard@\d+\.enter,', trace.read_text()),
                     name + ' keyboard focus')
            self.live(.52)
        return path, trace, status, result

    def saved(self, shot):
        path, _, status, result = shot
        wait_for(lambda: status.exists() and status.read_bytes(), path.name + ' exit')
        require(status.read_text().strip() == '0' and result.read_bytes() == f'saved {path}\n'.encode(),
                f'{path.name}: screenshot did not report success')
        clipboard = run('wl-paste', '--no-newline', '--type', 'image/png', env=self.env)
        require(clipboard == path.read_bytes(), f'{path.name}: clipboard differs from saved PNG')
        return path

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

    def click(self):
        super().click()
        if self.filming:
            self.clicks.append({'frame': self.recorded_frames, 'point': self.pointer_position})

    def key(self, keys):
        self.xdo('key', keys)

    def type_text(self, text):
        self.xdo('type', '--clearmodifiers', '--', text)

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

    def browser_state(self, url, field):
        data = run('node', TEST_TOOLS / 'wayland-lab/browser-state.mjs', self.browser_port, url, field)
        return json.loads(data)

    def browser_y(self):
        return self.browser_state('file://' + DOC, 'scroll')

    def scroll_long(self, trace, count, amount, frames=4):
        for _ in range(count):
            before = wait_for(lambda: pending_damage_capture(trace), 'next long-screenshot damage request')
            self.scroll_browser(amount)
            wait_for(lambda: 'ready' in capture_events(trace)[len(before):], 'browser scroll appeared in screencopy')
            if self.filming:
                self.wheel_steps.append(self.recorded_frames)
                self.sample(frames)
        wait_for(lambda: pending_damage_capture(trace), 'long capture processed the latest scroll frame')

    def still(self, name):
        run('import', '-window', str(self.window), Path.cwd() / f'{name}.png', env=self.env)


def opening(desk):
    desk.move_to((710, 532))
    for _ in range(3):
        desk.scroll_browser(8)
        desk.live(.32)
    desk.beat(.45)
    desk.chapter('screenshot')
    desk.key('ctrl+Home')
    desk.live(.45)


def region(desk, browser):
    x, y, _, _ = browser
    start, end = (x + 374, y + 250), (x + 1202, y + 628)
    desk.chapter('Area')
    desk.move_to(start)
    shot = desk.begin('reading-region', (start[0] + 35, start[1] - 33))
    with desk.hint('Drag', 'drag', (start[0] + 35, start[1] + 50)):
        desk.button(True)
        desk.move_to(end, .88)
        desk.beat(.28)
    with desk.hint('Release', 'release', (end[0] + 37, end[1] + 30)):
        desk.beat(.17)
        desk.button(False)
        path = desk.saved(shot)
        desk.live(.6)
    require(png_size(path) == (end[0] - start[0] + 1, end[1] - start[1] + 1), 'Wrong region size')
    desk.navigate(path, tab=True)
    with desk.hint('Saved', 'check', (1565, 335)):
        desk.beat(.9)
    with desk.hint('Copied', 'copy', (1565, 335)):
        desk.beat(.95)
    desk.key('ctrl+w')
    desk.live(.28)


def screens(desk):
    center = (SIZE[0] // 2, SIZE[1] // 2)
    desk.chapter('Full Screen')
    shot = desk.begin('display', (1012, 478))
    with desk.hint('S', 'key', (1012, 478)):
        desk.key('s')
        desk.live(.8)
    desk.move_to(center, .5)
    with desk.hint('Click', 'click', (1010, 558)):
        desk.beat(.18)
        desk.click()
        desk.live(.65)
    with desk.hint('Enter', 'enter', (1010, 558)):
        desk.beat(.2)
        desk.key('Return')
        path = desk.saved(shot)
        desk.live(.48)
    require(png_size(path) == SIZE, 'Screen picker did not capture the native display')
    desk.navigate(path, tab=True)
    desk.beat(1.2)
    desk.key('ctrl+w')
    desk.live(.3)


def badge_point(window):
    x, y, w, _ = window_rect(window, 'tile_size')
    return (round((max(x, 0) + min(x + w, SIZE[0])) / 2), max(y, 0) + 32)


def window_collage(desk):
    desk.chapter('Windows')
    shot = desk.begin('browser-and-zed', (818, 128))
    with desk.hint('W', 'key', (818, 128)):
        desk.key('w')
        desk.live(.78)
    click_window(desk, desk.browser)
    with desk.hint('Down', 'down', (1570, 526)):
        desk.beat(.2)
        desk.key('Down')
        desk.live(1.05)
    near_badge = click_window(desk, desk.editor)
    with desk.hint('Enter', 'enter', near_badge):
        desk.beat(.22)
        desk.key('Return')
        path = desk.saved(shot)
        desk.live(.5)
    _, height = png_size(path)
    require(height > SIZE[1] * 1.6, f'Cross-workspace collage lacks one window: {png_size(path)}')
    desk.navigate(path, tab=True)
    with desk.hint('Two Windows', 'windows', (1565, 455)):
        desk.beat(2.1)
    desk.key('ctrl+w')
    desk.live(.36)


def click_window(desk, window):
    point = badge_point(desk.window_info(window))
    hint = (point[0] + 48, point[1] + 45)
    desk.move_to(point, .55)
    with desk.hint('Click', 'click', hint):
        desk.beat(.2)
        desk.click()
        desk.live(.68)
    return hint


def long_take(desk):
    x, y, _, _ = window_rect(desk.window_info(desk.browser))
    desk.key('ctrl+Home')
    desk.live(.55)
    first_y = desk.browser_y()
    desk.chapter('Long Screenshot')
    shot = desk.begin('python-long', (x + 330, y + 166))
    trace = shot[1]
    start, end = (x + 363, y + 208), (x + 1080, y + 798)
    wider_edge = x + 1222
    with desk.hint('Drag', 'drag', (start[0] + 38, start[1] + 50)):
        desk.drag_box(start, end, release=False)
        desk.beat(.25)
    with desk.hint('Hold', 'hold', (end[0] + 44, end[1] + 40)):
        desk.live(.82)
    with desk.hint('L', 'hold', (end[0] + 44, end[1] + 40)):
        desk.beat(.22)
        desk.key('l')
        desk.live(.65)
    with desk.hint('Release', 'release', (end[0] + 44, end[1] + 40)):
        desk.button(False)
        wait_for(lambda: pending_damage_capture(trace), 'first accepted long capture')
        desk.live(.65)
    wheel = (start[0] + 160, start[1] + 215)
    desk.move_to(wheel, .56)
    scroll_hint = (wheel[0] + 48, wheel[1] + 43)
    wheel_units = 12
    with desk.hint('Scroll', 'scroll', scroll_hint):
        desk.beat(.25)
        desk.scroll_long(trace, 1, wheel_units, frames=8)
        step_pixels = desk.browser_y() - first_y
        require(0 < step_pixels <= 300, f'Unexpected browser scroll step: {step_pixels}')
        desk.scroll_long(trace, 3, wheel_units, frames=8)
    desk.scroll_long(trace, max(2, round(940 / step_pixels) - 4), wheel_units, frames=8)
    desk.beat(.85)
    middle = (start[1] + end[1]) // 2
    desk.move_to((end[0], middle), .6)
    with desk.hint('C', 'key', (end[0] + 60, middle - 35)):
        desk.beat(.18)
        desk.key('c')
        desk.live(.65)
    with desk.hint('Resize', 'resize', (wider_edge + 42, middle + 46)):
        desk.button(True)
        desk.move_to((wider_edge, middle), .75)
        desk.button(False)
        desk.live(.52)
    with desk.hint('C', 'key', (wider_edge + 43, middle - 35)):
        desk.beat(.22)
        desk.key('c')
        desk.live(.61)
    desk.move_to(wheel, .51)
    with desk.hint('Scroll', 'scroll', scroll_hint):
        desk.scroll_long(trace, 4, wheel_units, frames=8)
    desk.scroll_long(trace, max(2, round(1320 / step_pixels) - 4), wheel_units, frames=8)
    displacement = desk.browser_y() - first_y
    desk.beat(.82)
    with desk.hint('Enter', 'enter', scroll_hint):
        desk.beat(.25)
        desk.key('Return')
        path = desk.saved(shot)
        desk.live(.65)
    width, height = png_size(path)
    expected = (wider_edge - start[0] - 2, end[1] - start[1] - 1 + displacement)
    require((width, height) == expected and displacement > 1200,
            f'Edited long capture geometry {(width, height)} differs from browser-derived {expected}')
    pixels = png_pixels(path)
    require(pixels[(width - 8) * 4 + 3] == 0 and pixels[(-8) * 4 + 3] == 255,
            'Long PNG does not retain the narrower transparent margin above the resized capture')
    desk.long_geometry = {'initial_column_width': sum(alpha != 0 for alpha in pixels[3:width * 4:4]),
                          'final_width': width,
                          'scroll_pixels': displacement, 'png_height': height}
    desk.navigate(path, tab=True)
    with desk.hint('One PNG', 'image', (1565, 455)):
        desk.beat(2.95)
    desk.key('ctrl+w')
    desk.live(.35)


def workflow(desk):
    desk.chapter('Use a Script')
    desk.niri('action', 'focus-workspace', 'shell')
    desk.terminal('demo-shell', 'Screenshot · shell', 'bash', '--noprofile', '--norc')
    shell = desk.find_window('demo-shell', 'workflow terminal')['id']
    desk.focus(shell)
    desk.live(.58)
    home = Path(desk.env['HOME'])
    path = home / 'Reading notes.png'
    result = home / 'result.txt'
    desk.type_text('sh ~/capture-workflow/workflow.sh --window --url -o "Reading notes.png" | tee result.txt')
    with desk.hint('Run', 'enter', (1565, 245)):
        desk.beat(2.85)
        desk.key('Return')
        desk.live(.7)
    desk.move_to(PARK)
    with desk.hint('P', 'pin', (1565, 245)):
        desk.beat(.25)
        desk.key('p')  # With nothing selected, the window picker captures the active terminal.
        wait_for(lambda: result.exists() and result.read_text().endswith('\n'), 'shell action and PNG path')
        desk.live(.68)
    require(result.read_text() == 'p Reading notes.png\n' and path.is_file(),
            'The wrapper did not preserve the P action and spaced path')
    uri = run('wl-paste', '--no-newline', '--type', 'text/uri-list', env=desk.env).decode().strip()
    require(uri == path.as_uri(), f'Unexpected clipboard file URI: {uri}')
    shutil.copyfile(path, desk.captures / path.name)
    shutil.copyfile(result, Path.cwd() / 'workflow-result.txt')
    with desk.hint('Pin Request', 'check', (1565, 245)):
        desk.beat(1.45)
    desk.type_text('wl-paste --type text/uri-list')
    desk.key('Return')
    with desk.hint('File Link', 'link', (1565, 245)):
        desk.live(.6)
        desk.beat(2.3)
    return {'stdout': result.read_text().rstrip('\n'), 'clipboard_uri': uri}


def paste(desk):
    desk.chapter('Paste')
    desk.navigate(NOTES, tab=True)
    desk.move_to((442, 365), .6)
    desk.click()
    with desk.hint('Ctrl + V', 'clipboard', (474, 395)):
        desk.beat(.24)
        desk.key('ctrl+v')
        expected = [list(SIZE)]
        wait_for(lambda: desk.browser_state(NOTES.as_uri(), 'paste') == expected, 'real PNG in Chromium notes')
        desk.live(.8)
    desk.move_to(PARK, .55)
    desk.beat(1.8)


def verify_workflow_hooks(desk):
    """Use a real capture and an external executable for each wrapper branch."""
    hook = Path('/tmp/check-shot-hook')
    hook.write_text('#!/bin/sh\n[ "$#" -eq 1 ] && [ -s "$1" ] || exit 1\n'
                    '[ "$(magick identify -format %m "$1")" = PNG ] || exit 1\n'
                    'printf "Hook opened a PNG\\n"\nprintf "%s\\n" "${0##*/}" "$1" > "$HOOK_RESULT"\n')
    hook.chmod(0o700)
    editor, pinner = Path('/tmp/editor'), Path('/tmp/pinner')
    editor.symlink_to(hook)
    pinner.symlink_to(hook)
    verified = []
    for action, key in [('e', 'e'), ('p', 'p'), ('cancel', 'Escape')]:
        receiving = Path('/tmp', action + '-received')
        path = Path('/tmp', f'{action} reading notes ü.png')
        trace = desk.log_dir / f'hook-{action}.log'
        child = desk.spawn(['env', f'SHOT_EDITOR={editor}', f'SHOT_PINNER={pinner}', f'HOOK_RESULT={receiving}',
                            'sh', TEST_TOOLS / 'wayland-lab/workflow.sh', '--window', '-o', path],
                           f'hook-{action}', trace=True, stdout=sp.PIPE)
        wait_for(lambda: re.search(r'wl_keyboard@\d+\.enter,', trace.read_text()), action + ' keyboard focus')
        desk.key(key)
        stdout, _ = child.communicate(timeout=15)
        if action == 'cancel':
            require(child.returncode != 0 and not stdout and not receiving.exists() and not path.exists(),
                    'Cancellation unexpectedly printed a result, saved a file, or ran a hook')
        else:
            called = editor if action == 'e' else pinner
            require(child.returncode == 0 and stdout == f'{action} {path}\n'.encode() and
                    receiving.read_text() == f'{called.name}\n{path}\n',
                    f'The {action} hook did not receive exactly one PNG path')
        verified.append(action)
    return verified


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
            print('PASS region release and PNG clipboard', flush=True)
            long_take(desk)
            print('PASS browser long capture L → scroll → C → scroll → PNG', flush=True)
            window_collage(desk)
            print('PASS real Chromium + real Zed collage across workspaces', flush=True)
            screens(desk)
            print('PASS screen picker', flush=True)
            paste(desk)
            print('PASS pasting the real PNG into Chromium', flush=True)
            workflow_result = workflow(desk)
            print('PASS shell P action, tee and file URI', flush=True)
            desk.chapter('screenshot', hold=3.4)
        hooks = verify_workflow_hooks(desk)
        print('PASS E and P external command arguments; Escape does not dispatch', flush=True)
        results = {'output': output, 'browser': 'https://docs.python.org/3.14/tutorial/controlflow.html',
                   'long_capture': desk.long_geometry, 'clipboard_paste': list(SIZE),
                   'workflow': {**workflow_result, 'verified_hooks': hooks},
                   'files': {file.name: png_size(file) for file in desk.captures.glob('*.png')}}
        Path('verification.json').write_text(json.dumps(results, indent=2) + '\n')
        if desk.filming:
            timeline = {'frames': desk.recorded_frames, 'chapters': desk.chapters,
                        'hints': desk.hints, 'clicks': desk.clicks, 'wheel_steps': desk.wheel_steps,
                        'usage': desk.usage.samples}
            Path('timeline.json').write_text(json.dumps(timeline, ensure_ascii=False, indent=2) + '\n')
    finally:
        desk.close()
    if desk.filming:
        from promo_edit import assemble
        assemble()


if __name__ == '__main__':
    main()
