#!/usr/bin/env python3
"""测试音频回环质检（2026-10-17）。

对 `example_audio_<lang>.wav` 跑一遍网关批量 ASR，与参考文本比对（归一化后编辑距离）。
用于生成/替换音频后的自检；许可证与出处见 THIRD_PARTY_NOTICES.md。

用法（在能访问网关的机器上，如 VPS）：
  VOX_LICENSE=vx-... python3 verify_audio.py --dir /tmp/gen3/out [--gateway http://127.0.0.1:8788]
需要 scripts/test-audio/sentences.json（TTS 语言台词）与 manifest.json（真人样本转写）。
"""
import argparse, json, os, re, subprocess, sys

ORDER = ['zh','en','yue','ja','ko','vi','th','id','ms','tl','hi','ar','he','fa','fr','de','es','pt','it','nl','ca',
         'ru','uk','be','pl','cs','sk','hu','ro','bg','hr','sr','sl','mk','bs','sv','da','fi','no','is','el','tr',
         'lt','lv','et','hy','ka','kk','mn','ne','as','bn','gu','kn','mr','pa','ta','te','ur','af','ps']
# Deepgram 不支持的语种（用别的方式核对；is 目前无可用批量模型 → 只记录）
NO_DEEPGRAM = {'is'}


def norm(t: str) -> str:
    t = t.lower()
    t = re.sub(r'[^\w\s\u4e00-\u9fff]', '', t, flags=re.UNICODE)
    # 泰语等无空格文字与 ASR 的分词空格差异会显著放大编辑距离 → 统一去掉空白
    return re.sub(r'\s+', '', t).strip()


def lev(a: str, b: str) -> int:
    if not a:
        return len(b)
    prev = list(range(len(b) + 1))
    for i, ca in enumerate(a, 1):
        cur = [i]
        for j, cb in enumerate(b, 1):
            cur.append(min(prev[j] + 1, cur[j - 1] + 1, prev[j - 1] + (ca != cb)))
        prev = cur
    return prev[-1]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--dir', required=True)
    ap.add_argument('--gateway', default='http://127.0.0.1:8788')
    ap.add_argument('--only', default='')
    args = ap.parse_args()
    license = os.environ.get('VOX_LICENSE', '')
    if not license:
        print('VOX_LICENSE 未设置'); return 1
    here = os.path.dirname(os.path.abspath(__file__))
    sent = json.load(open(os.path.join(here, 'sentences.json'), encoding='utf-8'))['languages']
    manifest = {}
    for mp in (os.path.join(here, 'manifest.json'), os.path.join(args.dir, 'manifest.json')):
        if os.path.exists(mp):
            manifest = json.load(open(mp, encoding='utf-8'))
            break
    texts = {k: (v.get('s1', '') + ' ' + v.get('s2', '')).strip() if 's1' in v else v.get('ref', '') for k, v in sent.items()}
    for k, v in manifest.items():
        texts[k] = v['text']
    official = {
        'zh': '开放时间早上九点至下午五点。',
        'en': 'The tribal chieftain called for the boy and presented him with 50 pieces of gold.',
        'ja': 'うちの中学は弁当制で、持って行けない場合は50円の学校販売のパンを買う。',
        'ko': '조금만 생각을 하면서 살면 훨씬 편할 거야.',
        'yue': '呢幾個字都表達唔到我想講嘅意思。',
    }
    texts.update(official)
    only = [x.strip() for x in args.only.split(',') if x.strip()]
    langs = [l for l in ORDER if (not only or l in only) and os.path.exists(os.path.join(args.dir, f'example_audio_{l}.wav'))]
    bad = []
    for lang in langs:
        if lang in NO_DEEPGRAM:
            print(f'SKIP {lang}: 无可用批量模型（人工抽听/后续补）')
            continue
        path = os.path.join(args.dir, f'example_audio_{lang}.wav')
        r = subprocess.run([
            'curl', '-s', '-m', '120', '-X', 'POST', f'{args.gateway}/v1/audio/transcriptions',
            '-H', f'Authorization: Bearer {license}', '-F', f'file=@{path}',
            '-F', 'model=deepgram-nova-3', '-F', f'language={lang}',
        ], capture_output=True, text=True).stdout
        try:
            got = json.loads(r).get('text', '')
        except Exception:
            got = f'<ERR {r[:60]}>'
        exp = norm(texts.get(lang, ''))
        dist = lev(exp, norm(got)) / max(1, len(exp)) if exp else 1.0
        flag = 'OK  ' if dist < 0.3 else '!!  '
        if dist >= 0.3:
            bad.append(lang)
        print(f'{flag}{lang}: dist={dist:.2f} | {got[:100]}')
    print(f'\n失败: {bad if bad else "无"}')
    return 0


if __name__ == '__main__':
    sys.exit(main())
