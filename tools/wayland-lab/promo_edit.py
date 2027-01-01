"""Add product captions and chapters to the uninterrupted 1080p desktop take."""

import argparse
import json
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
Style: Hero,Noto Sans CJK SC,78,&H00FFFFFF,&H00FFFFFF,&H00000000,&H00000000,-1,0,0,0,100,100,1,0,1,0,0,7,0,0,0,1
Style: Heading,Noto Sans CJK SC,37,&H00FAF7F3,&H00FFFFFF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,0,0,7,0,0,0,1
Style: Detail,Noto Sans CJK SC,23,&H00D6C8BF,&H00FFFFFF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,0,0,7,0,0,0,1
Style: Index,Noto Sans CJK SC,20,&H00F7D0A5,&H00FFFFFF,&H00000000,&H00000000,-1,0,0,0,100,100,1,0,1,0,0,7,0,0,0,1
Style: Shape,DejaVu Sans,10,&H00231C18,&H00000000,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,0,0,7,0,0,0,1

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


def caption_events(cue, end):
    start = cue['frame']
    hero = cue['chapter'] in ('开场', '收尾')
    x, y, width, height = (74, 727, 1110, 254) if hero else (63, 899, 1138, 129)
    fade = r'\fad(300,230)' if end - start >= 30 else r'\fad(110,110)'

    def event(layer, style, tags, text):
        return f'Dialogue: {layer},{timestamp(start)},{timestamp(end)},{style},,0,0,0,,{{{fade}{tags}}}{text}\n'

    # A quiet lower-third leaves the native applications and all pointer actions in view.
    body = event(0, 'Shape', rf'\pos({x},{y})\1a&H11&\p1',
                 f'm 0 0 l {width} 0 {width} {height} 0 {height}')
    body += event(1, 'Shape', rf'\pos({x},{y})\1c&HF7D0A5&\p1', f'm 0 0 l 5 0 5 {height} 0 {height}')
    rows = [(cue['chapter'], 'Index', 20 if hero else 9),
            (cue['text'], 'Hero' if hero else 'Heading', 51 if hero else 32),
            (cue['detail'], 'Detail', 176 if hero else 87)]
    if cue['chapter'] == '收尾':
        rows.append(('自定义快捷键 · 可调帧率与线程 · 跟随 niri 窗口样式', 'Detail', 210))
    for text, style, offset in rows:
        px, py = x + (48 if hero else 28), y + offset
        body += event(2, style, rf'\move({px},{py+8},{px},{py},0,320)', escape(text))
    return body


def chapter_metadata(cues, frames):
    chapters = []
    seen = set()
    for cue in cues:
        key = cue['chapter'].split(' / ')[0]
        if key not in seen:
            seen.add(key)
            chapters.append(cue)
    metadata = ';FFMETADATA1\ntitle=screenshot · 不打断思路\n'
    for index, cue in enumerate(chapters):
        end = chapters[index + 1]['frame'] if index + 1 < len(chapters) else frames
        metadata += f"[CHAPTER]\nTIMEBASE=1/{FPS}\nSTART={cue['frame']}\nEND={end}\ntitle={cue['chapter']}\n"
    return metadata


def assemble():
    data = json.loads(Path('timeline.json').read_text())
    frames, cues = data['frames'], data['cues']
    _, duration = video_info(RAW, size=SIZE, fps=FPS)
    require(abs(duration - frames / FPS) < .04 and not MASTER.exists(), 'Unexpected raw take length or existing master')
    captions = SCRIPT
    for index, cue in enumerate(cues):
        end = cues[index + 1]['frame'] if index + 1 < len(cues) else frames
        captions += caption_events(cue, end)
    Path('captions.ass').write_text(captions, encoding='utf-8')
    Path('chapters.ffmeta').write_text(chapter_metadata(cues, frames), encoding='utf-8')
    filters = f'format=rgb24,ass=captions.ass,fade=t=in:d=0.35,fade=t=out:st={duration-.55:.3f}:d=0.55,format=bgr0'
    ffmpeg('continuous-master', '-i', RAW, '-i', 'chapters.ffmeta', '-map', '0:v:0', '-map_metadata', '1',
           '-map_chapters', '1', '-vf', filters, '-an', *FFV1, MASTER)

    # Select points within the actual shots: overview before closing, the C drag,
    # and terminal output after both lines have appeared.
    stills = {0: .55, 1: .17, 2: .87, 4: .48, 6: .36, 9: .56,
              10: .60, 12: .76, 14: .79, len(cues) - 1: .60}
    with tempfile.TemporaryDirectory(prefix='promo-stills-') as directory:
        images = []
        for index, cue in enumerate(cues):
            if index not in stills:
                continue
            end = cues[index + 1]['frame'] if index + 1 < len(cues) else frames
            time = (cue['frame'] + (end - cue['frame']) * stills[index]) / FPS
            still = Path(directory) / f'{index}.jpg'
            run('ffmpeg', '-v', 'error', '-threads', '4', '-ss', f'{time:.3f}', '-i', MASTER,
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
