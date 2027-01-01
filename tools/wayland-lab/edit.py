"""Cut the promo from verified 4K recordings, then encode the FFV1 master with x265."""

import argparse
import json
import os
from pathlib import Path
import subprocess as sp

from art import HEIGHT, WIDTH, frame_card, result_card, strap, write_svg
from demo import FFV1, FPS, png_size, require, run

MASTER = Path('screenshot-4k-ffv1.mkv')
VIDEO = Path('screenshot-4k-h265.mp4')
BT709_HEVC = 'hevc_metadata=colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1:video_full_range_flag=0'
SCENES = (
    ('region', '框选截图', '按住拖动 · 松开即保存', '所选区域'),
    ('windows', '多窗截图', 'W 进入 · 点击选窗 · P 保存并请求贴图', '窗口拼图'),
    ('long', '滚动长截图', '框出范围 · 滚动看实时拼接 · Enter 完成', '拼接长图'),
)


def ffmpeg(label, *args):
    print(f'Editing: {label}', flush=True)
    log_path = Path('logs', f'{label}.ffmpeg.log')
    with log_path.open('wb') as log:
        result = sp.run(['ffmpeg', '-hide_banner', '-loglevel', 'warning', '-nostdin',
                         '-filter_threads', '3', '-filter_complex_threads', '3', *args],
                        stdout=log, stderr=log, timeout=900)
    require(result.returncode == 0, f'{label}: FFmpeg failed. See {log_path}')


def render(name, svg):
    png = Path('/tmp', name + '.png')
    run('rsvg-convert', '-o', png, write_svg(name, svg))
    return png


def chapter(name, image, duration):
    segment = Path('edit', name + '.mkv')
    ffmpeg(name, '-loop', '1', '-framerate', str(FPS), '-i', image, '-t', str(duration),
           '-vf', 'format=bgr0', '-an', *FFV1, segment)
    return segment


def live_segment(name, caption):
    segment = Path('edit', name + '.mkv')
    ffmpeg(name, '-i', Path('clips', name + '.mkv'), '-i', caption,
           '-filter_complex', '[0:v][1:v]overlay=format=rgb,format=bgr0', '-an', *FFV1, segment)
    return segment


def result_image(name, index, title):
    shot = Path('captures', name + '.png')
    w, h = png_size(shot)
    background = render(name + '-result-background', result_card(index, title, f'{w} × {h} 像素'))
    panel = Path('/tmp', name + '-panel.png')
    output = Path('/tmp', name + '-result.png')
    run('magick', shot, '-resize', '1970x1830', panel)
    panel_w, panel_h = png_size(panel)
    x, y = 2700 - panel_w // 2, HEIGHT // 2 - panel_h // 2
    run('magick', background, '-fill', '#182838', '-stroke', '#38596b', '-strokewidth', '3',
        '-draw', f'roundrectangle {x-24},{y-24} {x+panel_w+24},{y+panel_h+24} 29,29',
        panel, '-geometry', f'+{x}+{y}', '-compose', 'over', '-composite', output)
    return output


def video_info(path, *, size=(WIDTH, HEIGHT), fps=FPS):
    data = json.loads(run('ffprobe', '-v', 'error', '-show_streams', '-show_format', '-of', 'json', path))
    streams = [stream for stream in data['streams'] if stream['codec_type'] != 'data']
    require(len(streams) == 1 and streams[0]['codec_type'] == 'video', f'{path}: expected a single video stream')
    video = streams[0]
    require((video['width'], video['height'], video['avg_frame_rate']) == (*size, f'{fps}/1'),
            f'{path}: expected {size[0]}×{size[1]} at {fps} fps')
    return video, float(data['format']['duration'])


def encode(crf=15, preset='slow', *, master=MASTER, output=VIDEO, size=(WIDTH, HEIGHT), fps=FPS):
    video, duration = video_info(master, size=size, fps=fps)
    require(video['codec_name'] == 'ffv1' and video['pix_fmt'] == 'bgr0', 'Input must be the lossless RGB master')
    candidate = output.with_name(output.stem + '.partial.mp4')
    require(not output.exists() and not candidate.exists(), 'Choose a new MP4 path or move the previous MP4 aside')
    ffmpeg('libx265', '-i', master, '-map', '0:v:0', '-an',
           '-vf', 'scale=out_color_matrix=bt709:out_range=tv,format=yuv420p10le',
           '-c:v', 'libx265', '-preset', preset, '-crf', str(crf),
           '-x265-params', 'pools=6:frame-threads=3:aq-mode=3:keyint=60',
           '-colorspace', 'bt709', '-color_primaries', 'bt709', '-color_trc', 'bt709', '-color_range', 'tv',
           '-bsf:v', BT709_HEVC, '-tag:v', 'hvc1', '-movflags', '+faststart', candidate)
    result, result_duration = video_info(candidate, size=size, fps=fps)
    require(result['codec_name'] == 'hevc' and result['pix_fmt'] == 'yuv420p10le'
            and abs(duration - result_duration) < .06, 'H.265 deliverable does not match the master')
    require(all(result.get(field) == 'bt709' for field in ('color_space', 'color_primaries', 'color_transfer'))
            and result.get('color_range') == 'tv', 'H.265 deliverable is missing its BT.709 color metadata')
    candidate.rename(output)
    print(f'{output}: {size[0]}×{size[1]} / {fps} fps / {result_duration:.2f} s / H.265 Main 10')


def contact_sheet(segments):
    previews = []
    for index, segment in enumerate(segments):
        _, duration = video_info(segment)
        preview = Path('/tmp', f'chapter-preview-{index}.jpg')
        fraction = .78 if segment.stem in ('region', 'windows') else .62
        run('ffmpeg', '-v', 'error', '-threads', '4', '-ss', str(duration * fraction), '-i', segment,
            '-frames:v', '1', '-vf', 'scale=720:405', '-q:v', '3', preview)
        previews.append(preview)
    run('magick', 'montage', *previews, '-tile', '2x4', '-geometry', '+8+8',
        '-background', '#0c1728', '-quality', '91', 'storyboard.jpg')


def assemble():
    Path('edit').mkdir()
    title = render('opening', frame_card('所见，即所截', 'Wayland 截图 · 框选、选窗、滚动长图',
                                        'REGION    /    WINDOWS    /    SCROLL'))
    segments = [chapter('01-open', title, 2.55)]
    for index, (name, title, keys, result) in enumerate(SCENES, 1):
        segments.append(live_segment(name, render(name + '-caption', strap(index, title, keys))))
        segments.append(chapter(name + '-result', result_image(name, index, result), 2.5 if index == 3 else 1.8))
    end = render('closing', frame_card('让截图跟上思路', '截图工具 screenshot · 原生 Wayland',
                                      'github.com/xander-lin/screenshot-niri', end=True))
    segments.append(chapter('08-end', end, 2.8))
    cutlist = Path('cut.ffconcat')
    cutlist.write_text('ffconcat version 1.0\n' + ''.join(f"file '{file}'\n" for file in segments))
    ffmpeg('master', '-f', 'concat', '-i', cutlist, '-map', '0:v:0', '-c', 'copy', MASTER)
    contact_sheet(segments)
    encode()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('directory', type=Path, help='Completed recording directory')
    parser.add_argument('--crf', type=int, default=15, choices=range(0, 52), metavar='0–51')
    parser.add_argument('--preset', default='slow')
    args = parser.parse_args()
    os.chdir(args.directory)
    encode(args.crf, args.preset)
