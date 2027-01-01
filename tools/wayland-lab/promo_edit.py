"""Lay orange action marks and full-screen chapter titles over the desktop take."""

import argparse
import json
import math
import os
from pathlib import Path
import tempfile

from demo import FFV1, require, run
from edit import encode, ffmpeg, video_info
from promo import FPS, SIZE

MASTER = Path('screenshot-1080p-ffv1.mkv')
VIDEO = Path('screenshot-1080p-h265.mp4')
RAW = Path('clips/continuous.mkv')
SCRIPT = r'''[Script Info]
Title: screenshot / Wayland workflow
ScriptType: v4.00+
PlayResX: 1920
PlayResY: 1080
ScaledBorderAndShadow: yes
WrapStyle: 2

[V4+ Styles]
Format: Name,Fontname,Fontsize,PrimaryColour,SecondaryColour,OutlineColour,BackColour,Bold,Italic,Underline,StrikeOut,ScaleX,ScaleY,Spacing,Angle,BorderStyle,Outline,Shadow,Alignment,MarginL,MarginR,MarginV,Encoding
Style: Title,Adwaita Sans,88,&H003891FF,&H003891FF,&H00201B18,&H00201B18,-1,0,0,0,100,100,0,0,1,0,0,5,0,0,0,1
Style: Hint,Adwaita Sans,38,&H003891FF,&H003891FF,&H00201B18,&H00201B18,-1,0,0,0,100,100,0,0,1,1.3,0,4,0,0,0,1
Style: Small,Adwaita Sans,26,&H003891FF,&H003891FF,&H00201B18,&H00201B18,-1,0,0,0,100,100,0,0,1,0.7,0,4,0,0,0,1
Style: Number,DejaVu Sans Mono,27,&H003891FF,&H003891FF,&H00201B18,&H00201B18,0,0,0,0,100,100,0,0,1,0.7,0,6,0,0,0,1
Style: Shape,Adwaita Sans,10,&H003891FF,&H003891FF,&H00201B18,&H00201B18,0,0,0,0,100,100,0,0,1,0,0,7,0,0,0,1

[Events]
Format: Layer,Start,End,Style,Name,MarginL,MarginR,MarginV,Effect,Text
'''


def timestamp(frame):
    hundredths = round(frame * 100 / FPS)
    sec, hundredths = divmod(hundredths, 100)
    minute, sec = divmod(sec, 60)
    hour, minute = divmod(minute, 60)
    return f'{hour}:{minute:02}:{sec:02}.{hundredths:02}'


def escape(text):
    return text.replace('\\', '＼').replace('{', '｛').replace('}', '｝').replace('\n', r'\N')


def event(start, end, layer, style, tags, text):
    return f'Dialogue: {layer},{timestamp(start)},{timestamp(end)},{style},,0,0,0,,{{{tags}}}{text}\n'


def polygon(points):
    return 'm ' + ' l '.join(f'{x:.2f} {y:.2f}' for x, y in points)


def line_path(*lines, width=2.8):
    parts = []
    for line in lines:
        for (x1, y1), (x2, y2) in zip(line, line[1:]):
            factor = width / (2 * math.hypot(x2 - x1, y2 - y1))
            dx, dy = (y1 - y2) * factor, (x2 - x1) * factor
            parts.append(polygon([(x1 + dx, y1 + dy), (x1 - dx, y1 - dy),
                                  (x2 - dx, y2 - dy), (x2 + dx, y2 + dy)]))
    return ' '.join(parts)


MOUSE = ((17, 1), (10, 1), (6, 4), (4, 9), (4, 24), (6, 31), (11, 34),
         (23, 34), (28, 31), (30, 24), (30, 9), (28, 4), (24, 1), (17, 1))
LEFT_BUTTON = polygon([(5, 14), (5, 9), (8, 4), (11, 2), (16, 2), (16, 14)][::-1])
ICON = {
    'key': line_path(((3, 5), (31, 5), (31, 29), (3, 29), (3, 5)), ((10, 23), (24, 23))),
    'drag': line_path(MOUSE, ((4, 14), (30, 14)), ((17, 1), (17, 14)),
                      ((23, 20), (35, 32)), ((26, 32), (35, 32), (35, 23))) + ' ' + LEFT_BUTTON,
    'hold': line_path(MOUSE, ((4, 14), (30, 14)), ((17, 1), (17, 14))) + ' ' + LEFT_BUTTON,
    'release': line_path(MOUSE, ((4, 14), (30, 14)), ((17, 1), (17, 14))),
    'click': line_path(MOUSE, ((4, 14), (30, 14)), ((17, 1), (17, 14))) + ' ' + LEFT_BUTTON,
    'scroll': line_path(MOUSE, ((34, 18), (34, 30)), ((30, 25), (34, 30), (38, 25))),
    'resize': line_path(((3, 17), (31, 17)), ((10, 10), (3, 17), (10, 24)), ((24, 10), (31, 17), (24, 24))),
    'enter': line_path(((30, 6), (30, 21), (5, 21)), ((12, 14), (5, 21), (12, 28))),
    'check': line_path(((5, 16), (13, 24), (29, 8)), width=3.5),
    'down': line_path(((17, 3), (17, 30)), ((7, 20), (17, 30), (27, 20)), width=3.5),
    'copy': line_path(((10, 7), (29, 7), (29, 32), (10, 32), (10, 7)), ((6, 26), (4, 26), (4, 2), (24, 2))),
    'clipboard': line_path(((11, 5), (5, 5), (5, 32), (29, 32), (29, 5), (23, 5)),
                           ((11, 2), (23, 2), (23, 10), (11, 10), (11, 2)), ((11, 18), (23, 18))),
    'windows': line_path(((13, 9), (33, 9), (33, 31), (13, 31), (13, 9)),
                         ((9, 24), (2, 24), (2, 2), (27, 2), (27, 5))),
    'image': line_path(((7, 2), (26, 2), (26, 33), (7, 33), (7, 2)), ((11, 13), (22, 13)),
                       ((11, 19), (22, 19)), ((11, 25), (19, 25))),
    'pin': line_path(((9, 5), (25, 5), (22, 10), (22, 17), (27, 22), (7, 22),
                      (12, 17), (12, 10), (9, 5)), ((17, 22), (17, 34))),
    'link': line_path(((14, 25), (10, 29), (4, 29), (2, 23), (9, 16), (14, 16)),
                      ((20, 9), (24, 5), (30, 5), (32, 11), (25, 18), (20, 18)), ((12, 22), (22, 12))),
    'cpu': line_path(((6, 6), (28, 6), (28, 28), (6, 28), (6, 6)),
                     ((12, 12), (22, 12), (22, 22), (12, 22), (12, 12)),
                     *(((x, top), (x, bottom)) for x in (11, 17, 23) for top, bottom in ((1, 6), (28, 33)))),
    'ram': line_path(((2, 8), (32, 8), (32, 23), (2, 23), (2, 8)),
                     ((8, 12), (8, 18)), ((17, 12), (17, 18)), ((26, 12), (26, 18)),
                     ((7, 23), (7, 28)), ((15, 23), (15, 28)), ((23, 23), (23, 28)), ((29, 23), (29, 28))),
}
RING = line_path(tuple((24 + 20 * math.cos(angle * math.tau / 32),
                        24 + 20 * math.sin(angle * math.tau / 32)) for angle in range(33)))


def title_events(chapter, closing):
    start, end = chapter['frame'], chapter['end']
    fade = r'\fad(300,500)'
    shade = r'\pos(0,0)\1c&H191919&\1a&H39&\p1'
    background = f'm 0 0 l {SIZE[0]} 0 {SIZE[0]} {SIZE[1]} 0 {SIZE[1]}'
    body = event(start, end, 3, 'Shape', fade + shade, background)
    y = 510 if closing else 540
    body += event(start, end, 4, 'Title', fade + rf'\pos(960,{y})', escape(chapter['title']))
    if closing:
        body += event(start + 16, end, 4, 'Small', fade + r'\an5\pos(960,590)',
                      'github.com/xander-lin/screenshot-niri')
    return body


def hint_events(hint, wheel_steps):
    start, end = hint['frame'], hint['end']
    x, y = hint['point']
    fade = r'\fad(100,130)'
    icon = hint['icon']
    body = event(start, end, 2, 'Shape', fade + rf'\pos({x},{y})\bord0.7\p1', ICON[icon])
    body += event(start, end, 2, 'Hint', fade + rf'\pos({x+48},{y+17})', escape(hint['label']))
    if icon == 'scroll':
        wheel = line_path(((2, 0), (2, 5)), width=3)
        elapsed = [frame for frame in wheel_steps if start <= frame < end]
        for frame in elapsed:
            body += event(frame, min(frame + 8, end), 2, 'Shape',
                          rf'\move({x+15},{y+5},{x+15},{y+18})\fad(20,90)\p1', wheel)
    return body


def usage_events(samples, chapters, frames):
    # Split the runs around chapter cards so the title is the only visible text.
    body = ''
    for index, sample in enumerate(samples):
        start = sample['frame']
        end = samples[index + 1]['frame'] if index + 1 < len(samples) else frames
        spans = [(start, end)]
        for chapter in chapters:
            lo, hi = chapter['frame'], chapter['end']
            spans = [(a, b) for begin, stop in spans
                     for a, b in ((begin, min(stop, lo)), (max(begin, hi), stop)) if a < b]
        for begin, stop in spans:
            body += event(begin, stop, 1, 'Small', r'\pos(1560,78)', 'screenshot')
            for label, field, unit, y in [('CPU', 'cpu', '%', 112), ('RAM', 'ram', ' MiB', 154)]:
                value = sample[field]
                text = '—' if value is None else f'{value:.1f}{unit}'
                body += event(begin, stop, 1, 'Shape', rf'\pos(1560,{y})\p1', ICON[field])
                body += event(begin, stop, 1, 'Small', rf'\pos(1604,{y+17})', label)
                body += event(begin, stop, 1, 'Number', rf'\pos(1870,{y+17})', text)
    return body


def chapter_metadata(chapters, frames):
    metadata = ';FFMETADATA1\ntitle=screenshot — Wayland Walkthrough\n'
    starts = [0, *(chapter['frame'] for chapter in chapters[1:]), frames]
    for index, chapter in enumerate(chapters):
        title = 'End' if index == len(chapters) - 1 else chapter['title']
        metadata += f'[CHAPTER]\nTIMEBASE=1/{FPS}\nSTART={starts[index]}\nEND={starts[index+1]}\ntitle={title}\n'
    return metadata


def assemble():
    data = json.loads(Path('timeline.json').read_text())
    frames, chapters = data['frames'], data['chapters']
    _, duration = video_info(RAW, size=SIZE, fps=FPS)
    require(abs(duration - frames / FPS) < .04 and not MASTER.exists(), 'Unexpected raw take length or existing master')
    captions = SCRIPT
    for index, chapter in enumerate(chapters):
        captions += title_events(chapter, index == len(chapters) - 1)
    for hint in data['hints']:
        captions += hint_events(hint, data['wheel_steps'])
    for click in data['clicks']:
        x, y = click['point']
        start = click['frame']
        captions += event(start, start + 11, 2, 'Shape',
                          rf'\an5\pos({x},{y})\fscx65\fscy65\t(0,350,\fscx135\fscy135)\fad(0,245)\p1', RING)
    require(any(sample['cpu'] is not None and sample['ram'] is not None for sample in data['usage']),
            'No active screenshot process was measured')
    captions += usage_events(data['usage'], chapters, frames)
    Path('captions.ass').write_text(captions, encoding='utf-8')
    Path('chapters.ffmeta').write_text(chapter_metadata(chapters, frames), encoding='utf-8')
    filters = 'format=rgb24,ass=captions.ass,format=bgr0'
    ffmpeg('continuous-master', '-i', RAW, '-i', 'chapters.ffmeta', '-map', '0:v:0', '-map_metadata', '1',
           '-map_chapters', '1', '-vf', filters, '-an', *FFV1, MASTER)

    stills = [next(chapter['frame'] + FPS for chapter in chapters if chapter['title'] == 'Long Screenshot')]
    stills += [(hint['frame'] + hint['end']) // 2 for hint in data['hints']
               if hint['label'] in {'Hold', 'Scroll', 'Resize', 'One PNG', 'Two Windows', 'File Link'}]
    with tempfile.TemporaryDirectory(prefix='promo-stills-') as directory:
        images = []
        for index, frame in enumerate(stills):
            still = Path(directory) / f'{index}.jpg'
            run('ffmpeg', '-v', 'error', '-threads', '4', '-ss', f'{frame / FPS:.3f}', '-i', MASTER,
                '-frames:v', '1', '-vf', 'scale=720:405', '-q:v', '2', still)
            images.append(still)
        run('magick', 'montage', *images, '-tile', '2x', '-geometry', '+7+7',
            '-background', '#171e27', '-quality', '92', 'storyboard.jpg')
    encode(master=MASTER, output=VIDEO, size=SIZE, fps=FPS)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('directory', type=Path)
    parser.add_argument('--encode-only', action='store_true')
    args = parser.parse_args()
    os.chdir(args.directory)
    if args.encode_only:
        encode(master=MASTER, output=VIDEO, size=SIZE, fps=FPS)
    else:
        assemble()
