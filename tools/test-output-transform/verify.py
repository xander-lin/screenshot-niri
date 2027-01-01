import hashlib
import json
import os
from pathlib import Path
import re
import selectors
import shlex
import signal
import subprocess as sp
import sys
import time

root = Path('/test-tools/test-output-transform')
binary = Path('/test-bin/screenshot')
if Path.cwd() != Path('/test-results') or not binary.is_file() or any(
    name in os.environ for name in ('DISPLAY', 'WAYLAND_DISPLAY', 'WAYLAND_SOCKET', 'NIRI_SOCKET', 'XAUTHORITY')
):
    sys.exit('Run verify.sh to create the isolated test environment.')
env = dict(os.environ)
runtime = Path(env['XDG_RUNTIME_DIR'])
processes = []
screen_size = (1280, 800)
scroll_offsets = (47, 94, 141, 188)


def run(*args):
    result = sp.run(args, env=env, capture_output=True, timeout=12)
    if result.returncode:
        raise RuntimeError((args, result.returncode, result.stderr.decode(errors='replace')))
    return result.stdout


def spawn(*args, label, trace=False, **kwargs):
    child_env = dict(env)
    if trace:
        child_env['WAYLAND_DEBUG'] = '1'
    with open(label + '.log', 'wb') as log:
        child = sp.Popen(args, env=child_env, start_new_session=True,
                         stderr=log, stdout=kwargs.pop('stdout', log), **kwargs)
    processes.append(child)
    return child


def read_line(stream):
    with selectors.DefaultSelector() as selector:
        selector.register(stream, selectors.EVENT_READ)
        if not selector.select(12):
            raise RuntimeError(f'Timed out reading {stream}')
    return stream.readline().strip()


def wait_for(check, label):
    until = time.monotonic() + 12
    while time.monotonic() < until:
        result = check()
        if result:
            return result
        time.sleep(.08)
    raise RuntimeError(f'Timed out waiting for {label}')


def xdo(*args):
    assert Path('/tmp/.X11-unix/X' + env['DISPLAY'][1:]).is_socket()
    return run('xdotool', *map(str, args))


def niri_msg(*args):
    assert Path(env['NIRI_SOCKET']).is_relative_to(runtime)
    return json.loads(run('niri','msg','--json',*args))


def picture(filename):
    w,h = map(int, run('magick','identify','-format','%w %h',filename).split())
    rgba = run('magick',filename,'-alpha','on','-depth','8','rgba:-')
    assert len(rgba) == w*h*4
    return (w,h),rgba


def x11_picture(filename):
    run('import','-window',str(window),filename)
    return picture(filename)


def crop(pixels, width, rect):
    x,y,w,h = rect
    return b''.join(pixels[(row*width+x)*4:(row*width+x+w)*4] for row in range(y,y+h))


def flip(pixels, width):
    stride = width*4
    return b''.join(pixels[i:i+stride] for i in range(len(pixels)-stride,-1,-stride))


def page_pixel(x,y):
    # Match the asymmetric pattern drawn by page.c.
    color = ((y//7)*97) ^ ((y//19)*27) ^ ((y//37)*117)
    return bytes((24 + ((color ^ (x//41*19)) % 185),
                  25 + (((color*3) ^ (x//53*13)) % 185),
                  26 + (((color*7) ^ (x//67*17)) % 185),255))


def pattern(x,y,w,h):
    return b''.join(page_pixel(col,row) for row in range(y,y+h) for col in range(x,x+w))


def screenshot(label,*args):
    png = Path.cwd() / (label + '.png')
    child = spawn(binary,'-o',png,*args,label=label,trace=True,stdout=sp.PIPE)
    wait_for(lambda: re.search(r'wl_keyboard@\d+\.enter,', Path(label+'.log').read_text()), label+' keyboard focus')
    time.sleep(.35)
    return child,png


def finish(child,png):
    line = read_line(child.stdout).decode()
    assert child.wait(timeout=10) == 0 and line == 'saved ' + str(png), line
    return picture(png)


def move(point):
    xdo('mousemove','--window',window,*point)
    time.sleep(.23)


def drag(start,end):
    move(start)
    xdo('mousedown',1)
    time.sleep(.23)
    move(end)
    xdo('mouseup',1)


def set_scroll(offset):
    page.stdin.write(f'{offset}\n'.encode())
    page.stdin.flush()
    assert read_line(page.stdout) == str(offset).encode()


def screenshot_evidence(label):
    log = Path(label+'.log').read_text()
    transforms = sorted({int(x) for x in re.findall(r'wl_output@\d+\.geometry, \([^\n]*, (\d+)\)$',log,re.M)})
    flags = [int(x) for x in re.findall(r'zwlr_screencopy_frame_v1@\d+\.flags, \((\d+)\)',log)]
    rects = sorted({tuple(map(int,r)) for r in re.findall(r'\.capture_output_region\([^\n]*wl_output@\d+, (-?\d+), (-?\d+), (\d+), (\d+)\)',log)})
    print(f'{label}: wl_output.geometry transform={transforms}; screencopy flags={flags}; capture_output_region={rects}')
    assert transforms == [6] and flags and set(flags) == {0}, 'Expected Flipped180 without Y_INVERT'
    return log,rects


def selected_rect(log):
    pos = begin = end = None
    for line in log.splitlines():
        motion = re.search(r'wl_pointer@\d+\.(?:motion|enter), \([^\n]*, (-?\d+(?:\.\d+)?), (-?\d+(?:\.\d+)?)\)',line)
        if motion:
            pos = tuple(int(float(c)) for c in motion.groups())
        button = re.search(r'wl_pointer@\d+\.button, \([^\n]*, 272, ([01])\)',line)
        if button and button[1] == '1':
            begin = pos
        if button and button[1] == '0':
            end = pos
            break
    assert begin and end and end[0] > begin[0] and end[1] > begin[1], (begin,end)
    return (*begin,end[0]-begin[0]+1,end[1]-begin[1]+1)


def classify(label, actual, references):
    matched = [name for name,pixels in references.items() if pixels == actual]
    if not matched:
        differences = {name: sum(pixels[i:i+4] != actual[i:i+4] for i in range(0,len(actual),4))
                       for name,pixels in references.items()}
        print(f'{label}: no exact match; differing pixel counts: {differences}')
        return 'unmatched'
    assert len(matched) == 1, (label,matched)
    print(f'{label}: {matched[0]}, {len(actual)//4} pixels identical')
    return matched[0]


try:
    for name in ('HOME','XDG_RUNTIME_DIR','XDG_CONFIG_HOME','XDG_CACHE_HOME','XDG_DATA_HOME'):
        Path(env[name]).mkdir(mode=0o700,exist_ok=True)
    version = run('niri', '--version').decode().strip()
    if not re.match(r'niri 26\.12(?:\s|$)', version):
        sys.exit(f'This test requires niri 26.12; found {version}.')
    data = run('pkg-config', '--variable=pkgdatadir', 'wayland-protocols').decode().strip()
    protocol = Path(data) / 'stable/xdg-shell/xdg-shell.xml'
    if not protocol.is_file():
        sys.exit('Missing xdg-shell.xml from wayland-protocols.')
    wayland_flags = shlex.split(run('pkg-config', '--cflags', '--libs', 'wayland-client').decode())
    generated = Path('/tmp/test-build')
    generated.mkdir()
    run('wayland-scanner', 'client-header', protocol, generated / 'xdg-shell-client.h')
    run('wayland-scanner', 'private-code', protocol, generated / 'xdg-shell-code.c')
    page_binary = generated / 'page'
    run('cc', '-O2', '-I', generated, root / 'page.c', generated / 'xdg-shell-code.c', '-o', page_binary,
        *wayland_flags)
    rd,wr = os.pipe()
    spawn('/test-bin/Xvfb','-displayfd',str(wr),'-screen','0','1440x1000x24',
          '-nolisten','tcp','-noreset',label='xvfb',pass_fds=(wr,))
    os.close(wr)
    with os.fdopen(rd,'rb') as pipe:
        display = int(read_line(pipe))
    env['DISPLAY'] = f':{display}'
    assert Path(f'/tmp/.X11-unix/X{display}').is_socket()
    spawn('niri','--config',root/'niri.kdl',label='niri')
    niri_socket = wait_for(lambda: next((p for p in runtime.glob('niri.*.sock') if p.is_socket()),None),'niri IPC')
    env['NIRI_SOCKET'] = str(niri_socket)
    env['WAYLAND_DISPLAY'] = niri_socket.name.split('.')[1]
    assert (runtime/env['WAYLAND_DISPLAY']).is_socket()
    output = niri_msg('outputs')['winit']['logical']
    assert (output['width'],output['height'],output['scale'],output['transform']) == (*screen_size,1,'Flipped180'), output
    print('isolated niri 26.12 output:',output,'binary sha256:',hashlib.sha256(binary.read_bytes()).hexdigest())
    window = int(xdo('search','--sync','--onlyvisible','--name','niri').split()[0])
    xdo('windowfocus','--sync',window)
    page = spawn(page_binary,label='page',stdin=sp.PIPE,stdout=sp.PIPE)
    assert read_line(page.stdout) == b'ready'
    windows = wait_for(lambda: niri_msg('windows'),'test page')
    assert len(windows) == 1 and windows[0]['app_id'] == 'transform-test-page'
    layout = windows[0]['layout']
    origin_x,origin_y = map(round,layout['tile_pos_in_workspace_view'])
    page_w,page_h = map(round,layout['window_size'])
    start = (origin_x+73,origin_y+41)
    end = (start[0]+338,start[1]+260)
    parking = (1100,35)
    move(parking)
    host_size,host = x11_picture('truth-x11.png')
    assert host_size == screen_size
    w,h = screen_size
    assert crop(host,w,(origin_x,origin_y,page_w,page_h)) == pattern(0,0,page_w,page_h)
    run('grim','truth-grim.png')
    # Xvfb sees the cursor that niri draws into its X11 window. Replace its
    # small footprint on the flat background with the adjacent Xvfb color.
    px,py = parking
    background = crop(host,w,(px+40,py,1,1))
    normalized = bytearray(host)
    for row in range(py-20,py+35):
        left,right = (row*w+px-20)*4,(row*w+px+35)*4
        normalized[left:right] = background*55
    baseline = bytes(normalized)
    assert picture('truth-grim.png') == (screen_size,baseline)
    print(f'truth: host Xvfb pixels equal programmed asymmetric XDG client crop {(origin_x,origin_y,page_w,page_h)}; '
          'grim equals the full host image after removing the cursor on the flat background')

    child,png = screenshot('full')
    xdo('key','1')
    size,full = finish(child,png)
    assert size == screen_size
    screenshot_evidence('full')
    full_result = classify('full PNG',full,{'upright':baseline,'flipped':flip(baseline,w)})

    child,png = screenshot('region')
    drag(start,end)
    size,region = finish(child,png)
    region_log,_ = screenshot_evidence('region')
    x,y,rw,rh = selected_rect(region_log)
    assert size == (rw,rh)
    upright = crop(baseline,w,(x,y,rw,rh))
    mirrored_y = h-y-rh
    mirrored = crop(baseline,w,(x,mirrored_y,rw,rh))
    print(f'normal drag: visible rectangle {(x,y,rw,rh)}; opposite rectangle {(x,mirrored_y,rw,rh)}')
    region_result = classify('normal region PNG',region,{'selected upright':upright,'selected flipped':flip(upright,rw),
                                                        'opposite upright':mirrored,'opposite flipped':flip(mirrored,rw)})

    child,png = screenshot('long','--long')
    drag(start,end)
    wait_for(lambda: '.ready, (' in Path('long.log').read_text(),'initial long screencopy frame')
    move(parking)
    time.sleep(.55)
    long_log = Path('long.log').read_text()
    x,y,rw,rh = selected_rect(long_log)
    region_x,region_y,region_w,region_h = x+1,y+1,rw-2,rh-2
    live_size,live = x11_picture('truth-long-first-hole.png')
    clean_inner = (region_x+3,region_y+3,region_w-6,region_h-6)
    assert live_size == screen_size and crop(live,w,clean_inner) == crop(baseline,w,clean_inner)
    for offset in scroll_offsets:
        set_scroll(offset)
        # Have the genuine visible content independently confirm every displacement.
        allowed = pattern(clean_inner[0]-origin_x,clean_inner[1]-origin_y+offset,*clean_inner[2:])
        wait_for(lambda: crop(x11_picture('truth-long-last-hole.png')[1],w,clean_inner) == allowed,
                 f'visible Wayland scrolling displacement {offset}')
        time.sleep(.5)
    xdo('key','Return')
    size,long = finish(child,png)
    _,rects = screenshot_evidence('long')
    assert rects == [(region_x,region_y,region_w,region_h)], (rects,(region_x,region_y,region_w,region_h))
    long_h = region_h+scroll_offsets[-1]
    assert size == (region_w,long_h),size
    long_truth = pattern(region_x-origin_x,region_y-origin_y,region_w,long_h)
    print(f'long drag: visible rectangle {(x,y,rw,rh)}, one-pixel inset {(region_x,region_y,region_w,region_h)}; '
          f'page x=[{region_x-origin_x},{region_x-origin_x+region_w}), y=[{region_y-origin_y},{region_y-origin_y+long_h})')
    long_result = classify('long PNG',long,{'upright':long_truth,'flipped':flip(long_truth,region_w)})

    results = (full_result,region_result,long_result)
    assert results == ('upright','selected upright','upright'), results
    print('PASS: full, selected region and long screenshot match the visible orientation')

finally:
    for child in reversed(processes):
        try:
            os.killpg(child.pid,signal.SIGTERM)
        except ProcessLookupError:
            pass
        try:
            child.wait(timeout=2)
        except sp.TimeoutExpired:
            os.killpg(child.pid,signal.SIGKILL)
            child.wait(timeout=2)
    print('nested niri, Xvfb, clipboard providers and test client stopped')
