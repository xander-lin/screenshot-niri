"""Native-resolution artwork for the private demo desktop and edit cards."""

from html import escape
from math import cos, pi, sin
from pathlib import Path

WIDTH, HEIGHT = 3840, 2160
PAGE_WIDTH, PAGE_HEIGHT = 2304, 5760
NOTES_WIDTH = 1248
INK = '#112638'
PAPER = '#f3f5ec'
MINT = '#79e8cb'
DARK = '#0c1728'


def svg(w, h, body):
    return f'<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}">{body}</svg>'


def rect(x, y, w, h, color, radius=0):
    return f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{radius}" fill="{color}"/>'


def label(x, y, text, size, color=INK, weight=400, family='Noto Sans CJK SC, sans-serif'):
    return (f'<text x="{x}" y="{y}" fill="{color}" font-family="{family}" '
            f'font-size="{size}" font-weight="{weight}">{escape(text)}</text>')


def tracking(x, y, text, size, color):
    return label(x, y, text, size, color, 700, 'DejaVu Sans Mono, monospace')


def contours(x, y, w, h, color, seed):
    body = []
    for band in range(19):
        pts = []
        for col in range(65):
            t = col / 64
            wave = (sin(t * 7.8 + seed * .59 + band * .045) * .52
                    + cos(t * 15 + seed * .31 - band * .079) * .26
                    + sin(t * 29 + seed * .34 + band * .12) * .13)
            px = x + w * t
            py = y + h * (.28 + band * .026 + wave * .24 * sin(pi * t))
            pts.append(f'{px:.1f},{py:.1f}')
        body.append(f'<polyline fill="none" stroke="{color}" stroke-width="2.6" '
                    f'opacity="{.3 + .025 * band:.3f}" points="{" ".join(pts)}"/>')
    return ''.join(body)


def main_page():
    body = rect(0, 0, PAGE_WIDTH, PAGE_HEIGHT, PAPER)
    body += rect(0, 0, PAGE_WIDTH, 123, INK)
    body += tracking(74, 78, 'FIELDNOTES / ROUTE ATLAS', 35, 'white')
    body += tracking(1715, 78, 'VOL. 01   /   NORTH', 30, MINT)
    body += tracking(106, 265, 'FIELD GUIDE   /   THE ALPINE CIRCUIT', 33, '#26756b')
    body += label(100, 424, 'Above the', 151, weight=800)
    body += label(100, 595, 'tree line.', 151, weight=800)
    body += label(106, 720, 'A route atlas for the northern ridge.', 52)
    body += rect(107, 807, 526, 90, '#d7ede3', 45)
    body += tracking(154, 866, '48° 14′ N   /   FIELD STUDY', 27, INK)
    body += rect(1030, 207, 1150, 717, '#142f41', 25)
    body += contours(1082, 222, 1046, 674, '#86eccf', 4)
    body += tracking(1100, 860, 'PLATE 01 / ELEVATION LINES', 29, '#d8f7e9')
    stations = [
        ('Trailhead', 'An early start along the glacier stream.', '#d8eae3', '#499a8b', '1,320'),
        ('Stone basin', 'Granite shelves hold the first snow.', '#e9e3d4', '#ab8164', '1,680'),
        ('North traverse', 'A narrow path runs above the clouds.', '#d7e6ed', '#427eaa', '1,920'),
        ('The saddle', 'Follow the cairns into the open pass.', '#ece6cf', '#a68e42', '2,160'),
        ('Summit ridge', 'Wind, open sky and a view to the east.', '#dfdef0', '#7771a9', '2,480'),
        ('Blue descent', 'Long shadows lead back into the valley.', '#dbece7', '#2d988f', '1,760'),
    ]
    for idx, (title, desc, fill, accent, elev) in enumerate(stations, 1):
        y = 970 + (idx - 1) * 740
        body += rect(105, y, 2075, 680, fill, 28)
        body += tracking(154, y+100, f'CHECKPOINT  /  {idx:02d}', 38, accent)
        body += label(151, y+266, title, 104, weight=800)
        body += label(157, y+360, desc, 38)
        body += tracking(157, y+568, f'{elev} M   /   ELEVATION', 34, INK)
        body += contours(1140, y+50, 951, 588, accent, idx * 4)
    return svg(PAGE_WIDTH, PAGE_HEIGHT, body)


def notes_page():
    body = rect(0, 0, NOTES_WIDTH, HEIGHT, '#132a3b')
    body += rect(0, 0, NOTES_WIDTH, 123, '#183447')
    body += tracking(62, 78, 'FIELDNOTES / FIELD LOG', 34, MINT)
    body += tracking(74, 325, 'EXPEDITION   /   07', 34, MINT)
    body += label(67, 509, 'Ridge log.', 143, '#f4f8e9', 800)
    body += label(73, 651, 'Notes from the northern circuit', 49, '#b5cbd0')
    stations = [('06:30', 'Trailhead'), ('08:05', 'Stone basin'), ('10:20', 'North traverse'),
                ('11:50', 'The saddle'), ('13:10', 'Summit ridge')]
    for idx, (time, name) in enumerate(stations):
        y = 770 + idx * 226
        body += rect(72, y, 1104, 194, '#1a3949', 24)
        body += tracking(117, y+111, time, 38, MINT)
        body += label(338, y+113, name, 61, '#f4f8e9', 700)
    return svg(NOTES_WIDTH, HEIGHT, body)


def brand(x, y, color=MINT):
    return tracking(x, y, 'S C R E E N S H O T   /   F O R   W A Y L A N D', 37, color)


def frame_card(title, subtitle, kicker, end=False):
    body = rect(0, 0, WIDTH, HEIGHT, DARK)
    body += contours(1820, 270, 1640, 1630, '#296062', 9 if end else 4)
    body += rect(225, 250, 110, 10, MINT)
    body += brand(225, 382)
    body += label(217, 895, title, 228, '#f4f8e9', 800)
    body += label(229, 1130, subtitle, 84, '#a2b6c2', 400)
    body += rect(229, 1440, 3260, 3, '#365365')
    body += tracking(229, 1565, kicker, 50, MINT)
    body += tracking(229, 1880, '3840 × 2160   /   NATIVE WAYLAND CAPTURE', 31, '#91a6b3')
    return svg(WIDTH, HEIGHT, body)


def strap(index, title, keys):
    body = rect(96, 1829, 2220, 222, '#0b1523', 28)
    body += rect(96, 1857, 7, 164, MINT, 3)
    body += tracking(151, 1929, f'0{index} / 03', 44, MINT)
    body += label(441, 1934, title, 66, '#f4f8e9', 800)
    body += label(444, 2011, keys, 37, '#a9b9c4')
    return svg(WIDTH, HEIGHT, body)


def result_card(index, title, metadata):
    body = rect(0, 0, WIDTH, HEIGHT, DARK)
    body += brand(203, 265)
    body += tracking(205, 529, f'0{index} / 03    EXPORTED PNG', 42, MINT)
    body += label(198, 740, title, 133, '#f4f8e9', 800)
    body += label(202, 904, metadata, 55, '#acbfc7')
    body += rect(202, 1050, 1130, 4, '#365365')
    body += label(203, 1196, '由片中操作实际生成', 47, '#7f99a6')
    return svg(WIDTH, HEIGHT, body)


def write_svg(name, contents):
    path = Path('/tmp', name + '.svg')
    path.write_text(contents, encoding='utf-8')
    return path
