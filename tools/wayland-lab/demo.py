"""Drive real screenshot sessions on the isolated 4K niri desktop."""

import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import selectors
import shlex
import signal
import subprocess as sp
import time

from art import HEIGHT, NOTES_WIDTH, PAGE_HEIGHT, PAGE_WIDTH, WIDTH, main_page, notes_page, write_svg

BINARY = '/test-bin/screenshot'
TEST_TOOLS = Path('/test-tools')
FPS = 30
FFV1 = ['-c:v', 'ffv1', '-level', '3', '-coder', '1', '-slices', '16', '-slicecrc', '1',
        '-g', '30', '-pix_fmt', 'bgr0', '-threads', '6']
PARKING = (3810, 1730)
SCROLL_STEP, SCROLL_STEPS = 60, 36


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def wait_for(get_value, label, timeout=15):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        value = get_value()
        if value:
            return value
        time.sleep(.04)
    raise RuntimeError(f'Timed out waiting for {label}')


def line(stream, label):
    with selectors.DefaultSelector() as selector:
        selector.register(stream, selectors.EVENT_READ)
        if selector.select(15):
            result = stream.readline()
            if result:
                return result.strip()
    raise RuntimeError(f'No response from {label}')


def run(*args, env=None, timeout=20):
    result = sp.run(args, env=env, capture_output=True, timeout=timeout)
    if result.returncode:
        raise RuntimeError(f'{shlex.join(map(str, args))}: {result.stderr.decode(errors="replace")}')
    return result.stdout


def build_clients(filming):
    generated = Path('/tmp/test-build')
    generated.mkdir()
    protocols = Path(run('pkg-config', '--variable=pkgdatadir', 'wayland-protocols').decode().strip())
    xml = protocols / 'stable/xdg-shell/xdg-shell.xml'
    header = generated / 'xdg-shell-client.h'
    code = generated / 'xdg-shell-code.c'
    run('wayland-scanner', 'client-header', xml, header)
    run('wayland-scanner', 'private-code', xml, code)
    flags = shlex.split(run('pkg-config', '--cflags', '--libs', 'wayland-client').decode())
    page, pointer = generated / 'page', generated / 'pointer'
    run('cc', '-O2', '-I', generated, TEST_TOOLS / 'test-output-transform/page.c', code, '-o', page, *flags)
    run('cc', '-O2', TEST_TOOLS / 'wayland-lab/pointer.c', '-o', pointer, *flags)
    frame = generated / 'frame'
    if filming:
        flags = shlex.split(run('pkg-config', '--cflags', '--libs', 'x11', 'xext').decode())
        run('cc', '-O2', TEST_TOOLS / 'wayland-lab/frame.c', '-o', frame, *flags)
    return page, pointer, frame


def artwork(name, contents):
    png = Path('/tmp', name + '.png')
    pixels = Path('/tmp', name + '.bgra')
    run('rsvg-convert', '-o', png, write_svg(name, contents))
    run('magick', png, '-alpha', 'on', '-depth', '8', f'bgra:{pixels}')
    return pixels


def png_size(path):
    return tuple(map(int, run('magick', 'identify', '-format', '%w %h', path).split()))


def png_pixels(path):
    return run('magick', path, '-alpha', 'on', '-depth', '8', 'bgra:-')


def crop(pixels, stride, rect):
    x, y, width, height = rect
    return b''.join(pixels[(row * stride + x) * 4:(row * stride + x + width) * 4]
                    for row in range(y, y + height))


def check_crop(path, pixels, stride, rect):
    require(png_size(path) == rect[2:], f'{path}: dimensions differ from expected {rect[2:]}')
    require(png_pixels(path) == crop(pixels, stride, rect), f'{path}: pixels differ from reference {rect}')


def window_rect(window, size='window_size'):
    layout = window['layout']
    x, y = layout['tile_pos_in_workspace_view']
    if size == 'window_size':
        dx, dy = layout['window_offset_in_tile']
        x, y = x + dx, y + dy
    return tuple(map(round, (x, y, *layout[size])))


def selected_box(trace):
    point = start = None
    for event in trace.read_text().splitlines():
        motion = re.search(r'wl_pointer@\d+\.(?:motion|enter), \([^\n]*, (-?[\d.]+), (-?[\d.]+)\)', event)
        if motion:
            point = tuple(int(float(value)) for value in motion.groups())
        button = re.search(r'wl_pointer@\d+\.button, \([^\n]*, 272, ([01])\)', event)
        if button and button[1] == '1':
            start = point
        if button and button[1] == '0' and start and point:
            return (*start, point[0] - start[0] + 1, point[1] - start[1] + 1)
    raise RuntimeError(f'No completed drag in {trace}')


CAPTURE_EVENT = re.compile(r'zwlr_screencopy_frame_v1@\d+\.(copy_with_damage|ready)[,(]')


def capture_events(trace):
    return CAPTURE_EVENT.findall(trace.read_text())


def pending_damage_capture(trace):
    events = capture_events(trace)
    return events if events and events[-1] == 'copy_with_damage' else None


class Desktop:
    def __init__(self, filming, *, size=(WIDTH, HEIGHT), fps=FPS, config=None):
        self.filming = filming
        self.width, self.height = size
        self.fps = fps
        self.config = config or TEST_TOOLS / 'wayland-lab/niri.kdl'
        self.children = []
        self.env = dict(os.environ)
        self.runtime = Path(self.env['XDG_RUNTIME_DIR'])
        for key in ('HOME', 'XDG_RUNTIME_DIR', 'XDG_CONFIG_HOME', 'XDG_CACHE_HOME', 'XDG_DATA_HOME'):
            Path(self.env[key]).mkdir(mode=0o700, exist_ok=True)
        self.log_dir = Path('logs')
        self.log_dir.mkdir()
        self.captures = Path('captures').resolve()
        self.captures.mkdir()
        self.clips = Path('clips')
        self.recorder = None
        if filming:
            self.clips.mkdir()

    def spawn(self, args, label, *, trace=False, **kwargs):
        env = dict(self.env)
        if trace:
            env['WAYLAND_DEBUG'] = 'client'
        with (self.log_dir / f'{label}.log').open('wb') as log:
            child = sp.Popen(args, env=env, start_new_session=True, stderr=log,
                             stdout=kwargs.pop('stdout', log), **kwargs)
        self.children.append(child)
        return child

    def close(self):
        for child in reversed(self.children):
            if child.poll() is not None:
                continue
            os.killpg(child.pid, signal.SIGTERM)
            try:
                child.wait(timeout=3)
            except sp.TimeoutExpired:
                os.killpg(child.pid, signal.SIGKILL)
                child.wait(timeout=3)

    def xdo(self, *args):
        return run('xdotool', *map(str, args), env=self.env)

    def niri(self, *args):
        return run('niri', 'msg', *args, env=self.env)

    def windows(self):
        return json.loads(self.niri('--json', 'windows'))

    def start(self, pointer):
        rd, wr = os.pipe()
        try:
            with os.fdopen(rd, 'rb') as display:
                self.spawn(['/test-bin/Xvfb', '-displayfd', str(wr), '-screen', '0', f'{self.width}x{self.height}x24',
                            '-nolisten', 'tcp', '-noreset'], 'xvfb', pass_fds=(wr,))
                self.env['DISPLAY'] = f':{int(line(display, "Xvfb"))}'
        finally:
            os.close(wr)
        self.spawn(['niri', '--config', self.config], 'niri')
        socket = wait_for(lambda: next(self.runtime.glob('niri.*.sock'), None), 'niri IPC')
        self.env['NIRI_SOCKET'] = str(socket)
        self.env['WAYLAND_DISPLAY'] = socket.name.split('.')[1]
        self.window = int(self.xdo('search', '--sync', '--onlyvisible', '--name', '^niri$').split()[0])
        self.xdo('windowmove', self.window, 0, 0, 'windowsize', '--sync', self.window, self.width, self.height)
        self.xdo('windowfocus', '--sync', self.window)
        def native_output():
            output = json.loads(self.niri('--json', 'outputs'))['winit']['logical']
            return output if (output['width'], output['height'], output['scale']) == (self.width, self.height, 1) else None

        output = wait_for(native_output, f'{self.width}×{self.height} niri output at 1×')
        self.pointer = self.spawn([pointer], 'pointer', stdin=sp.PIPE, stdout=sp.PIPE)
        require(line(self.pointer.stdout, 'virtual pointer') == b'ready', 'Virtual pointer did not initialize')
        return output

    def page(self, executable, pixels, width, height, app_id):
        child = self.spawn([executable, pixels, str(width), str(height), app_id], app_id,
                           stdin=sp.PIPE, stdout=sp.PIPE)
        require(line(child.stdout, app_id) == b'ready', f'{app_id} did not initialize')
        wait_for(lambda: any(w['app_id'] == app_id for w in self.windows()), app_id)
        return child

    def scroll(self, page, offset):
        page.stdin.write(f'{offset}\n'.encode())
        page.stdin.flush()
        require(line(page.stdout, 'scroll fixture') == str(offset).encode(), 'Fixture did not apply scroll')

    def move(self, point):
        self.pointer_command(f'move {point[0]} {point[1]} {self.width} {self.height}')

    def button(self, pressed):
        self.pointer_command(f'button {int(pressed)}')

    def click(self):
        self.button(True)
        self.button(False)

    def pointer_command(self, command):
        self.pointer.stdin.write((command + '\n').encode())
        self.pointer.stdin.flush()
        require(line(self.pointer.stdout, 'virtual pointer') == b'ok', f'Virtual pointer rejected {command}')

    def glide(self, start, end, seconds):
        if self.recorder is None:
            self.move(end)
            time.sleep(.15)
            return
        steps = max(1, round(seconds * self.fps))
        for step in range(1, steps + 1):
            t = step / steps
            ease = t * t * (3 - 2 * t)
            point = [round(a + (b - a) * ease) for a, b in zip(start, end)]
            self.move(point)
            self.sample(1)

    def beat(self, seconds):
        if self.recorder is None:
            time.sleep(min(seconds, .22))
        else:
            self.sample(max(1, round(seconds * self.fps)))

    def sample(self, frames):
        # Let the private compositor present the results of the input event.
        # The output clock is in frames, independent of encoder wall time.
        time.sleep(.055)
        self.frame_request(str(frames), frames)

    def frame_request(self, request, frames):
        self.recorder.stdin.write(f'{request}\n'.encode())
        self.recorder.stdin.flush()
        require(line(self.recorder.stdout, 'Xvfb frame sampler') == b'ok', 'Could not record the native desktop frame')
        self.recorded_frames += frames

    def shot(self, name, *args):
        path = self.captures / (name + '.png')
        trace = self.log_dir / (name + '.log')
        child = self.spawn([BINARY, '-o', path, *args], name, trace=True, stdout=sp.PIPE)
        wait_for(lambda: re.search(r'wl_keyboard@\d+\.enter,', trace.read_text()), name + ' keyboard focus')
        self.beat(.42)
        return child, path, trace

    def finish(self, shot, action='saved'):
        child, png, _ = shot
        response = line(child.stdout, png.name)
        require(response == f'{action} {png}'.encode() and child.wait(timeout=15) == 0, f'Unexpected result: {response!r}')
        clipboard = run('wl-paste', '--no-newline', '--type', 'image/png', env=self.env)
        require(clipboard == png.read_bytes(), f'{png.name}: clipboard differs from saved PNG')
        return png

    @contextmanager
    def record(self, name):
        if not self.filming:
            yield
            return
        clip = self.clips / f'{name}.mkv'
        pixels, write_pixels = os.pipe()
        self.recorded_frames = 0
        try:
            encoder = self.spawn(['ffmpeg', '-hide_banner', '-loglevel', 'warning', '-nostdin',
                                  '-f', 'rawvideo', '-pixel_format', 'bgr0', '-framerate', str(self.fps),
                                  '-video_size', f'{self.width}x{self.height}', '-i', 'pipe:0', '-an', *FFV1, clip],
                                 f'{name}-record', stdin=pixels)
            self.recorder = self.spawn([self.frame_sampler, str(self.window), str(write_pixels),
                                        str(self.width), str(self.height)],
                                       f'{name}-sampler', pass_fds=(write_pixels,), stdin=sp.PIPE, stdout=sp.PIPE)
        finally:
            os.close(pixels)
            os.close(write_pixels)
        try:
            yield
        finally:
            recorder, self.recorder = self.recorder, None
            recorder.stdin.close()
            require(recorder.wait(timeout=30) == 0 and encoder.wait(timeout=30) == 0,
                    f'{name}: native recording failed; see logs/')
        actual = int(run('ffprobe', '-v', 'error', '-count_packets', '-select_streams', 'v:0',
                         '-show_entries', 'stream=nb_read_packets', '-of', 'csv=p=0', clip))
        require(actual == self.recorded_frames, f'{name}: expected {self.recorded_frames} frames, got {actual}')
        print(f'{name}: {actual} verified {self.width}×{self.height} frames ({actual / self.fps:.2f} s)')


def region_scene(desktop, bounds, pixels):
    x, y, *_ = bounds
    start, end = (x + 83, y + 173), (x + 2200, y + 941)
    desktop.move(PARKING)
    with desktop.record('region'):
        desktop.beat(.42)
        shot = desktop.shot('region')
        desktop.glide(PARKING, start, .78)
        desktop.button(True)
        desktop.glide(start, end, .86)
        desktop.beat(.86)
        desktop.button(False)
        png = desktop.finish(shot)
        desktop.beat(.34)
    bx, by, w, h = selected_box(shot[2])
    require((bx, by, w, h) == (*start, end[0]-start[0]+1, end[1]-start[1]+1),
            f'Region drag {start} → {end} landed at {(bx, by, w, h)}')
    check_crop(png, pixels, PAGE_WIDTH, (bx - x, by - y, w, h))
    print(f'PASS region: {w}×{h}, pixel-exact and clipboard verified')


def window_scene(desktop, windows):
    boxes = sorted(window_rect(window, 'tile_size') for window in windows)
    require(len(boxes) == 2 and all(0 <= x < x + w <= WIDTH for x, _, w, _ in boxes), f'Bad demo layout: {boxes}')
    targets = [(x + w // 2, y + 55) for x, y, w, _ in boxes]
    desktop.move(PARKING)
    with desktop.record('windows'):
        desktop.beat(.38)
        shot = desktop.shot('windows', '--window')
        desktop.glide(PARKING, targets[0], .75)
        desktop.click()
        desktop.beat(.48)
        desktop.glide(targets[0], targets[1], .75)
        desktop.click()
        desktop.beat(.82)
        desktop.xdo('key', 'p')
        png = desktop.finish(shot, 'p')
        desktop.beat(.22)
    sizes = [window_rect(window)[2:] for window in windows]
    w, h = png_size(png)
    require((w, h) == (sum(w for w, _ in sizes), max(h for _, h in sizes)), f'Unexpected window collage: {w}×{h}, {sizes}')
    # Only the left window has a light background at this height.
    body = png_pixels(png)
    left = crop(body, w, (300, 166, 1, 1))
    right = crop(body, w, (w-300, 166, 1, 1))
    require(left == bytes.fromhex('ecf5f3ff') and right == bytes.fromhex('3b2a13ff'),
            f'Window collage does not show both bodies in monitor order: {left.hex()}, {right.hex()}')
    print(f'PASS windows: {w}×{h}, two expected bodies and clipboard verified')


def long_scene(desktop, bounds, page, pixels):
    x, y, *_ = bounds
    start, end = (x + 83, y + 192), (x + 2200, y + 1460)
    desktop.move(PARKING)
    with desktop.record('long'):
        desktop.beat(.36)
        shot = desktop.shot('long', '--long')
        desktop.glide(PARKING, start, .64)
        desktop.button(True)
        desktop.glide(start, end, .86)
        desktop.button(False)
        wait_for(lambda: re.search(r'zwlr_screencopy_frame_v1@\d+\.ready,', shot[2].read_text()), 'first long frame')
        desktop.glide(end, PARKING, .4)
        desktop.beat(.39)
        for index in range(1, SCROLL_STEPS + 1):
            before = wait_for(lambda: pending_damage_capture(shot[2]), 'pending long copy_with_damage')
            desktop.scroll(page, index * SCROLL_STEP)
            wait_for(lambda: 'ready' in capture_events(shot[2])[len(before):], f'captured scroll step {index}')
            desktop.beat(.10)
        wait_for(lambda: pending_damage_capture(shot[2]), 'next long request after the final frame')
        desktop.beat(.70)
        desktop.xdo('key', 'Return')
        png = desktop.finish(shot)
        desktop.beat(.25)
    bx, by, w, h = selected_box(shot[2])
    require((bx, by, w, h) == (*start, end[0]-start[0]+1, end[1]-start[1]+1), 'Long drag landed elsewhere')
    expected = (bx - x + 1, by - y + 1, w - 2, h - 2 + SCROLL_STEPS * SCROLL_STEP)
    check_crop(png, pixels, PAGE_WIDTH, expected)
    print(f'PASS long: {expected[2]}×{expected[3]}, pixel-exact and clipboard verified')


def screen_picker(desktop):
    desktop.move(PARKING)
    shot = desktop.shot('screen')
    desktop.xdo('key', 's')
    time.sleep(.25)
    desktop.move((WIDTH // 2, HEIGHT // 2))
    desktop.click()
    desktop.xdo('key', 'Return')
    require(png_size(desktop.finish(shot)) == (WIDTH, HEIGHT), 'Screen picker did not capture the 4K output')
    shot = desktop.shot('cancel')
    desktop.xdo('key', 'Escape')
    child, png, _ = shot
    require(child.wait(timeout=15) == 1 and not child.stdout.read() and not png.exists()
            and shot[2].read_text().endswith('screenshot: selection cancelled\n'), 'Unexpected response to Escape')
    print('PASS screen picker and cancellation')


def closed_window_selection(desktop, executable, notes):
    def window(app_id):
        return next((w for w in desktop.windows() if w['app_id'] == app_id), None)

    def pick(window):
        x, y, width, _ = window_rect(window, 'tile_size')
        desktop.move((x + width // 2, y + 55))
        desktop.click()

    def close(window):
        desktop.niri('action', 'close-window', '--id', str(window['id']))
        wait_for(lambda: not any(w['id'] == window['id'] for w in desktop.windows()), 'fixture window to close')

    captures = []
    for select_both in (True, False):
        atlas = window('demo-atlas')
        closing = window('demo-notes')
        if closing is None:
            desktop.page(executable, notes, NOTES_WIDTH, HEIGHT, 'demo-notes')
            closing = window('demo-notes')
        shot = desktop.shot('closed-with-survivor' if select_both else 'closed-with-fallback', '--window')
        if select_both:
            pick(atlas)
        pick(closing)
        close(closing)
        desktop.xdo('key', 'Return')
        png = desktop.finish(shot)
        require(png_size(png) == window_rect(atlas)[2:], 'The surviving window was not captured')
        captures.append(png.read_bytes())
    require(captures[0] == captures[1], 'The empty selection did not fall back to the surviving active window')

    atlas = window('demo-atlas')
    shot = desktop.shot('closed-without-fallback', '--window')
    pick(atlas)
    close(atlas)
    desktop.xdo('key', 'Return')
    child, png, trace = shot
    require(child.wait(timeout=15) == 1 and not child.stdout.read() and not png.exists()
            and trace.read_text().endswith('screenshot: no active niri window on the current workspace\n'),
            'The picker did not report an empty workspace after the last window closed')
    print('PASS closed selections: surviving selection, active fallback and empty workspace')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--test-only', action='store_true')
    args = parser.parse_args()
    require(Path.cwd() == Path('/test-results') and Path(BINARY).is_file(), 'Use demo.sh to start the isolation boundary')
    require(not {'DISPLAY', 'WAYLAND_DISPLAY', 'WAYLAND_SOCKET', 'NIRI_SOCKET', 'XAUTHORITY'} & os.environ.keys(),
            'Refusing to operate on an inherited display')
    desktop = Desktop(not args.test_only)
    try:
        executable, pointer, desktop.frame_sampler = build_clients(desktop.filming)
        primary = artwork('atlas', main_page())
        notes = artwork('notes', notes_page())
        reference = primary.read_bytes()
        output = desktop.start(pointer)
        page = desktop.page(executable, primary, PAGE_WIDTH, PAGE_HEIGHT, 'demo-atlas')
        desktop.page(executable, notes, NOTES_WIDTH, HEIGHT, 'demo-notes')
        windows = desktop.windows()
        primary_window = next(w for w in windows if w['app_id'] == 'demo-atlas')
        bounds = window_rect(primary_window)
        print(f'Native desktop: {WIDTH}×{HEIGHT}, {output["transform"]}; fixtures: {[window_rect(w) for w in windows]}')
        region_scene(desktop, bounds, reference)
        window_scene(desktop, windows)
        long_scene(desktop, bounds, page, reference)
        screen_picker(desktop)
        if args.test_only:
            closed_window_selection(desktop, executable, notes)
        report = {'display': output, 'screenshot_version': run(BINARY, '--version').decode().strip(),
                  'screenshot_sha256': hashlib.sha256(Path(BINARY).read_bytes()).hexdigest(),
                  'niri_version': run('niri', '--version').decode().strip(),
                  'captures': {name: png_size(desktop.captures / f'{name}.png')
                               for name in ('region', 'windows', 'long', 'screen')}}
        Path('verification.json').write_text(json.dumps(report, indent=2) + '\n')
    finally:
        desktop.close()
    if not args.test_only:
        from edit import assemble
        assemble()


if __name__ == '__main__':
    main()
