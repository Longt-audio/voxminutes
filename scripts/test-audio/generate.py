#!/usr/bin/env python3
"""测试音频生成（2026-10-16，测试语言化）。

在能访问自建 Supertonic 3 TTS 服务的机器上运行（默认 VPS 上的 127.0.0.1:7799；
也可以先 ssh 到 VPS 再跑，或把 ST3_URL 指向别处）。

流程（per language）：
  1. 第 1 句用女声 sid=0、第 2 句用男声 sid=5 分别合成（/speak，mp3）；
  2. ffmpeg 转 16kHz 单声道 s16 wav；
  3. 两句之间插 0.5s 静音拼接；
  4. loudnorm 响度归一（I=-18）；
  5. 输出 example_audio_<lang>.wav（16kHz/单声道/~200KB）。

用法：
  python3 generate.py --out ../../frontend/src-tauri
  环境变量 ST3_URL 可覆盖服务地址（默认 http://127.0.0.1:7799）。
"""
import argparse, json, os, subprocess, sys, tempfile, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ST3_URL = os.environ.get('ST3_URL', 'http://127.0.0.1:7799')
GAP_SECONDS = 0.5


def synth(text: str, lang: str, sid: int, out_mp3: str) -> None:
    body = json.dumps({'text': text, 'lang': lang, 'sid': sid}).encode('utf-8')
    req = urllib.request.Request(
        f'{ST3_URL}/speak', data=body, headers={'Content-Type': 'application/json'}, method='POST'
    )
    with urllib.request.urlopen(req, timeout=120) as resp:
        data = resp.read()
    if not data:
        raise RuntimeError(f'empty audio for {lang} sid={sid}')
    with open(out_mp3, 'wb') as f:
        f.write(data)


def ffmpeg(args: list, desc: str) -> None:
    r = subprocess.run(['ffmpeg', '-hide_banner', '-loglevel', 'error', '-y', *args])
    if r.returncode != 0:
        raise RuntimeError(f'ffmpeg failed: {desc}')


def build_one(lang: str, s1: str, s2: str, out_dir: str, work: str) -> str:
    m1, m2 = f'{work}/{lang}_s1.mp3', f'{work}/{lang}_s2.mp3'
    w1, w2 = f'{work}/{lang}_s1.wav', f'{work}/{lang}_s2.wav'
    sil = f'{work}/sil.wav'
    out = os.path.join(out_dir, f'example_audio_{lang}.wav')

    synth(s1, lang, 0, m1)
    synth(s2, lang, 5, m2)
    ffmpeg(['-i', m1, '-ar', '16000', '-ac', '1', '-c:a', 'pcm_s16le', w1], f'{lang} s1→wav')
    ffmpeg(['-i', m2, '-ar', '16000', '-ac', '1', '-c:a', 'pcm_s16le', w2], f'{lang} s2→wav')
    ffmpeg(['-f', 'lavfi', '-i', f'anullsrc=r=16000:cl=mono', '-t', str(GAP_SECONDS), '-c:a', 'pcm_s16le', sil], 'silence')
    # 拼接 + 响度归一（一次拼接，链式 filter）
    ffmpeg(
        [
            '-i', w1, '-i', sil, '-i', w2,
            '-filter_complex', '[0:a][1:a][2:a]concat=n=3:v=0:a=1[cat];[cat]loudnorm=I=-18:TP=-1.5:LRA=11[out]',
            '-map', '[out]', '-ar', '16000', '-ac', '1', '-c:a', 'pcm_s16le', out,
        ],
        f'{lang} concat+loudnorm',
    )
    dur = subprocess.run(
        ['ffprobe', '-v', 'error', '-show_entries', 'format=duration', '-of', 'csv=p=0', out],
        capture_output=True, text=True,
    ).stdout.strip()
    size = os.path.getsize(out)
    print(f'  [OK] {lang}: {out} ({size} bytes, {dur}s)')
    return out


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument('--out', required=True, help='输出目录（frontend/src-tauri）')
    ap.add_argument('--only', default='', help='只生成指定语言（逗号分隔）')
    args = ap.parse_args()

    with open(os.path.join(HERE, 'sentences.json'), encoding='utf-8') as f:
        spec = json.load(f)
    langs = spec['languages']
    if args.only:
        wanted = [x.strip() for x in args.only.split(',') if x.strip()]
        langs = {k: v for k, v in langs.items() if k in wanted}

    os.makedirs(args.out, exist_ok=True)
    with tempfile.TemporaryDirectory() as work:
        for lang, lines in langs.items():
            if 's1' not in lines or 's2' not in lines or lines.get('source') == 'mimo-tts':
                # FLEURS 回退样本 / MiMo 合成条目：只提示，不覆盖已有文件
                print(f'  [SKIP] {lang}: 非 Supertonic 条目（{lines.get("source", "-")}），保留现有文件')
                continue
            build_one(lang, lines['s1'], lines['s2'], args.out, work)
    print('done')
    return 0


if __name__ == '__main__':
    sys.exit(main())
