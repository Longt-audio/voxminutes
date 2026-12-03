#!/usr/bin/env python3
"""真人测试音频取件（2026-10-17，语言扩展）。

为「自建 TTS 不覆盖」的语言取一条真人语音：
  · Mozilla Common Voice 17（CC0）—— 逐语言 test 分片的 tar（几 MB/语言）+ transcript TSV；
  · Google FLEURS（CC BY 4.0）—— CV 缺的 6 个语言（bs/gu/kn/ms/tl/no）。

在能访问 HuggingFace 的机器上运行（本项目在 VPS 上跑，再把产物拷回本地）：
  python3 fetch_human.py --out /tmp/gen3/out

产物：example_audio_<lang>.wav（16kHz 单声道、loudnorm），以及 manifest.json
（记录 source / clip id / 参考文本 / 许可），供 sentences.json 与 THIRD_PARTY 使用。
"""
import argparse, io, json, os, re, subprocess, sys, tarfile, tempfile, urllib.request

HF = 'https://huggingface.co'
CV_DS = 'fsicoli/common_voice_17_0'
FL_DS = 'google/fleurs'

CV_LANGS = ['af', 'as', 'be', 'bn', 'ca', 'fa', 'he', 'hy', 'ka', 'kk', 'mk', 'mn',
            'mr', 'ne', 'pa', 'ps', 'sr', 'ta', 'te', 'th', 'ur']
# Common Voice 的目录名并不总是 ISO-639-1（地区后缀/大小写）：
CV_DIR = {'hy': 'hy-AM', 'ne': 'ne-NP', 'pa': 'pa-IN'}
FLEURS = {
    'bs': 'bs_ba', 'gu': 'gu_in', 'kn': 'kn_in', 'ms': 'ms_my', 'tl': 'fil_ph', 'no': 'nb_no',
    # 冰岛语：CV17 的 test 分片为空，改用 FLEURS
    'is': 'is_is',
}


def get(url: str, out: str | None = None, timeout=600):
    req = urllib.request.Request(url, headers={'User-Agent': 'voxminutes-test-audio'})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        data = r.read()
    if out:
        with open(out, 'wb') as f:
            f.write(data)
        return None
    return data


def api_tree(path: str):
    return json.loads(get(f'{HF}/api/datasets/{path}'))


def fetch_cv(lang: str, work: str):
    cvlang = CV_DIR.get(lang, lang)
    tsv = os.path.join(work, f'{lang}.tsv')
    get(f'{HF}/datasets/{CV_DS}/resolve/main/transcript/{cvlang}/test.tsv', tsv)
    entries = []
    with io.open(tsv, encoding='utf-8') as f:
        header = f.readline().rstrip('\n').split('\t')
        pi, si = header.index('path'), header.index('sentence')
        for line in f:
            cols = line.rstrip('\n').split('\t')
            if len(cols) <= max(pi, si):
                continue
            sent = cols[si].strip()
            if 25 <= len(sent) <= 90 and '"' not in sent and '|' not in sent:
                entries.append((cols[pi], sent))
    files = [x for x in api_tree(f'{CV_DS}/tree/main/audio/{cvlang}/test') if x['type'] == 'file']
    tar_path = files[0]['path']
    local_tar = os.path.join(work, os.path.basename(tar_path))
    if not os.path.exists(local_tar):
        get(f'{HF}/datasets/{CV_DS}/resolve/main/{tar_path}', local_tar)
    with tarfile.open(local_tar) as tf:
        members = {os.path.basename(m.name): m.name for m in tf.getmembers() if m.name.endswith('.mp3')}
        for clip, sent in entries:
            if clip not in members:
                continue
            member = tf.extractfile(members[clip])
            if member is None:
                continue
            src = os.path.join(work, f'{lang}.mp3')
            with open(src, 'wb') as f:
                f.write(member.read())
            return {
                'source': 'common_voice_17',
                'license': 'CC0',
                'clip': clip,
                'tar': tar_path,
                'text': sent,
            }, src
    raise RuntimeError(f'no usable CV clip for {lang}')


def fetch_fleurs(lang: str, cfg: str, work: str):
    tsv = os.path.join(work, f'{cfg}.tsv')
    get(f'{HF}/datasets/{FL_DS}/resolve/main/data/{cfg}/dev.tsv', tsv)
    entries = []
    with io.open(tsv, encoding='utf-8') as f:
        for line in f:
            cols = line.rstrip('\n').split('\t')
            # FLEURS 不同 config 的 TSV 有 3 列（id/filename/transcription）或
            # 4 列（id/filename/raw_transcription/normalized）两种；第 3 列都是原文。
            if len(cols) < 3:
                continue
            fname = os.path.basename(cols[1])
            text = cols[2].strip()
            if 25 <= len(text) <= 110 and '"' not in text and '|' not in text:
                entries.append((fname, text))
    files = [x for x in api_tree(f'{FL_DS}/tree/main/data/{cfg}/audio') if x['type'] == 'file']
    tar_path = next((x['path'] for x in files if x['path'].endswith('dev.tar.gz')), None)
    if not tar_path:
        raise RuntimeError(f'no dev tar for {cfg}')
    # ⚠️ 各语言的包都叫 dev.tar.gz —— 必须带上 config 前缀，否则会复用上一个语言的包
    local_tar = os.path.join(work, f'{cfg}_{os.path.basename(tar_path)}')
    if not os.path.exists(local_tar):
        get(f'{HF}/datasets/{FL_DS}/resolve/main/{tar_path}', local_tar)
    with tarfile.open(local_tar, 'r:gz') as tf:
        members = {os.path.basename(m.name): m.name for m in tf.getmembers() if m.name.endswith('.wav')}
        for clip, sent in entries:
            if clip not in members:
                continue
            member = tf.extractfile(members[clip])
            if member is None:
                continue
            src = os.path.join(work, f'{lang}.wav')
            with open(src, 'wb') as f:
                f.write(member.read())
            return {
                'source': 'fleurs',
                'license': 'CC-BY-4.0',
                'config': cfg,
                'clip': clip,
                'tar': tar_path,
                'text': sent,
            }, src
    raise RuntimeError(f'no usable FLEURS clip for {lang}')


def convert(src: str, out: str):
    r = subprocess.run([
        'ffmpeg', '-hide_banner', '-loglevel', 'error', '-y', '-i', src, '-t', '12',
        '-filter_complex', '[0:a]loudnorm=I=-18:TP=-1.5:LRA=11[out]',
        '-map', '[out]', '-ar', '16000', '-ac', '1', '-c:a', 'pcm_s16le', out,
    ])
    if r.returncode != 0:
        raise RuntimeError('ffmpeg failed')


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--out', required=True)
    ap.add_argument('--only', default='')
    args = ap.parse_args()
    os.makedirs(args.out, exist_ok=True)
    only = [x.strip() for x in args.only.split(',') if x.strip()]
    langs = (CV_LANGS + list(FLEURS.keys()))
    if only:
        langs = [l for l in langs if l in only]
    manifest = {}
    mpath = os.path.join(args.out, 'manifest.json')
    if os.path.exists(mpath):
        manifest = json.load(io.open(mpath, encoding='utf-8'))
    with tempfile.TemporaryDirectory() as work:
        for lang in langs:
            try:
                if lang in FLEURS:
                    meta, src = fetch_fleurs(lang, FLEURS[lang], work)
                else:
                    meta, src = fetch_cv(lang, work)
                out = os.path.join(args.out, f'example_audio_{lang}.wav')
                convert(src, out)
                meta['file'] = os.path.basename(out)
                manifest[lang] = meta
                print(f'  [OK] {lang}: {meta["source"]} {meta["clip"]} | {meta["text"][:60]}')
            except Exception as e:
                print(f'  [!!] {lang}: {e}')
    with io.open(mpath, 'w', encoding='utf-8') as f:
        json.dump(manifest, f, ensure_ascii=False, indent=2)
        f.write('\n')
    print('done')


if __name__ == '__main__':
    main()
