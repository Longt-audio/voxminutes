<div align="center">

<img src="docs/assets/readme/icon-024.png" alt="" width="72" />

# VoxMinutes

[简体中文](README.md) · [English](README.en.md) · [日本語](README.ja.md) · [한국어](README.ko.md)

**Record system audio and your mic on Windows. Transcribe, translate and create AI meeting notes locally.**

Free locally · No sign-up · Windows 10 / 11 x64 · AGPL-3.0

### [Download for Windows ↗](https://voxmin.top/en/#download)

[GitHub Releases](https://github.com/Longt-audio/voxminutes-releases/releases/latest) · [30s video](https://www.bilibili.com/video/BV1jC2EzUEAa/) · [Release notes](https://voxmin.top/changelog.html) · [Models & credits](https://voxmin.top/en/#models)

<a href="https://www.bilibili.com/video/BV1jC2EzUEAa/"><img src="docs/assets/readme/live-024.gif" alt="VoxMinutes 0.2.4 · Live transcription · EN → 中文" width="840" /></a>

<sub>Chinese UI · Synthetic speech in a test environment. Notes edited for clarity.</sub>

</div>

> **[v0.2.4](https://voxmin.top/changelog.html#v0.2.4) · 2026-12-27**
>
> Other recordings stay usable while background recovery runs, with clearer status, retry and skip reasons.

## Quick links

[What it is](#what-it-is) · [Why VoxMinutes](#why-voxminutes) · [Download & install](#download--install) · [Local or cloud](#local-or-cloud) · [Features](#features) · [Models](#models) · [Credits](#credits-optional) · [Build from source](#build-from-source) · [Roadmap](#roadmap) · [Privacy](#privacy) · [FAQ](#faq) · [Contributing](#contributing)

---

## What it is

VoxMinutes is a **local-first** desktop meeting assistant (Windows, Tauri 2). It records your **system audio and microphone together** while transcribing live — many similar tools only capture the microphone.

Transcripts can be translated live into 13 languages, shown as floating desktop subtitles, and turned into AI meeting notes in one click. **Everything runs on your own computer — free and open source, forever. Switch to cloud models whenever you want more power.**

On first launch the built-in wizard helps you download or import the models you need (multi-source: GitHub, HuggingFace mirrors, ModelScope — or import local archives / GGUF files), or you can pick a cloud model and skip the download entirely.

## Why VoxMinutes

> Because it captures audio at the system level rather than hooking into one specific app, Zoom, Teams, Google Meet, Feishu, webinars, lectures, streams and podcasts all work — and so does walking into a room and recording a face-to-face discussion.

## Download & install

| Platform | Status | Download |
|---|---|---|
| 🪟 **Windows 10 / 11** | ✅ **Available** | **① Official site (recommended)**: [voxmin.top/en/#download](https://voxmin.top/en/#download)<br>**② GitHub Releases (backup source)**: [releases/latest](https://github.com/Longt-audio/voxminutes-releases/releases/latest) |
| 🍎 **macOS (Apple silicon)** | 🔜 **In development** | Still in development — **no installer available yet**. [Star / watch the repo](https://github.com/Longt-audio/voxminutes) or [vote on Issues](https://github.com/Longt-audio/voxminutes/issues); we'll announce it here, on the site and in Releases |
| 🐧 **Linux** | 📋 Planned | [Vote on Issues](https://github.com/Longt-audio/voxminutes/issues) to help us prioritise |

<a id="macos-version-coming-soon"></a>

> **About macOS:** only the **Windows build is downloadable today**. The macOS version is still in development and **no installer exists yet** — anything labelled macOS on the site or in Releases should not be treated as an available download until it ships. When it does, this README, [the site](https://voxmin.top/en/) and [Releases](https://github.com/Longt-audio/voxminutes-releases/releases/latest) will all be updated together.

**Setup and first run:**

1. Download the Windows installer (~66 MB) from the **official site**, or from [Releases](https://github.com/Longt-audio/voxminutes-releases/releases/latest)
2. On launch the **first-run wizard** downloads or imports the ASR model (required) plus translation / summary models (optional) — or pick a cloud model and skip downloading
3. Choose your microphone and system audio, then hit record. Text appears live; turn on translation and desktop subtitles whenever you like
4. Generate AI notes in one click. From history you can search, edit and re-recognise, then export TXT / SRT / Markdown / PDF

> The Windows installer has no Authenticode signature and may trigger SmartScreen. Check the download source and SHA-256 on the release page. [GitHub Releases](https://github.com/Longt-audio/voxminutes-releases/releases/latest)

## Local or cloud

One app, two engines. Use local for everyday meetings, switch to cloud for accuracy or more languages — you can change your mind at any time.

| | Local models | Cloud models |
|---|---|---|
| **Cost** | **Free forever**, unlimited time and runs | Credits deducted by actual usage |
| **Network** | **Fully offline** once models are downloaded | Needs a connection — direct from most regions |
| **Privacy** | Audio and text **never leave your computer** | Only the content you choose is sent to the server |
| **Setup** | One-time 113 MB – 2.5 GB model download | Nothing to download — pick one and go |
| **Best for** | Everyday meetings, privacy-sensitive work, offline use | Multilingual meetings, long sessions, maximum accuracy |

## Features

- **Dual-channel recording** — captures system audio and your microphone at the same time and mixes them automatically. Online calls, lectures, interviews and in-person discussions — you never miss either side.
- **Live streaming transcription** — two on-device engines, text streams out as people speak
  - `X-ASR` (Chinese/English, true streaming, 480 ms chunks, low latency)
  - `SenseVoice` (zh / en / ja / ko / Cantonese, VAD pseudo-streaming)
- **Live translation** — a sentence-by-sentence pipeline with streaming output, into 13 target languages
  - `OPUS-MT`: lightweight and fast, Chinese↔English
  - `Hy-MT2` (Tencent Hunyuan): higher quality, 13 target languages
- **Floating desktop subtitles** — an always-on-top subtitle window you can drag, with adjustable line count and font size (and up to 50 segments of history)
- **Read aloud (auxiliary)** — reads back **existing** transcripts and translations in **31 languages** with selectable voices (dedicated page, with preview and audio export); **not part of live transcription**
- **AI meeting notes** — a local GGUF LLM (Qwen / Gemma) writes topics, decisions and action items offline; or point it at your own API or web AI
- **History & search** — local SQLite, full-text search, inline editing of titles and segments, re-recognise with a different model
- **File transcription** — import audio files for offline transcription or re-recognition, and merge multiple recordings
- **Speaker diarisation & renaming** — when offline recognition (file transcription / re-recognition) runs on the cloud Doubao or Qwen models, different speakers are detected automatically and each segment is labelled by who is speaking; in the history detail view, click a speaker's name to rename it (e.g. "Manager Zhang", "Client"), so meeting notes make it clear who said what
- **Multi-format export** — TXT / SRT / Markdown / meeting notes, plus direct print-to-PDF
- **Model manager** — in-app downloads (multi-source, resumable, parallel) or local import, no command line needed
- **Multilingual UI** — English / 中文 / 한국어 / 日本語, switchable right from the welcome screen

## Models

### Local models (free · offline)

Every local model is **downloaded in-app or imported by you** — no models are bundled in the installer. Sources fall back automatically (official → regional mirrors), so mainland China works without a proxy.

| Model | Purpose | Size | Sources |
|------|------|------|--------|
| SenseVoice (sherpa-onnx) | ASR: zh / en / ja / ko / yue | ~854 MB | GitHub Releases / gh-proxy |
| X-ASR 480 ms (sherpa-onnx) | ASR: Chinese/English streaming | ~557 MB | GitHub Releases / gh-proxy |
| OPUS-MT zh→en / en→zh | Translation (fast) | ~113 MB each | HuggingFace / hf-mirror / ModelScope |
| Hy-MT2-1.8B (Tencent Hunyuan) | Translation (high quality, 13 target languages) | ~1.1 GB | HuggingFace / hf-mirror |
| Qwen2.5-3B-Instruct | Meeting notes (smaller, faster) | ~2.1 GB | HuggingFace / hf-mirror / ModelScope |
| Qwen3-4B-Instruct-2507 | Meeting notes (better quality) | ~2.5 GB | HuggingFace / hf-mirror |
| Gemma-3-4B-it | Meeting notes (strong in English) | ~2.5 GB | HuggingFace / hf-mirror |

Notes:

- Local models can run on CPU alone. Speed depends on the model and hardware.
- Model files live in the app's model directory; view, delete or import them from Settings (`.tar.bz2` / `.tar.gz` / `.zip` archives or `.gguf` files)
- Only the models listed above are supported; custom models are not yet supported

### Cloud models (optional · pay with credits)

For transcription alone, 100 credits cover about 150 live minutes with Doubao or 500 file minutes with Qwen 3.1.

| Model | Credits / min | ≈ 100 credits |
|---|---:|---:|
| Live transcription · Doubao-ASR-Streaming | 0.66672 | 150 min |
| Live transcription · Qwen-ASR-Streaming 3.1 | 0.396 | 253 min |
| Live transcription · Deepgram-ASR-Streaming | 1.3824 | 72 min |
| File transcription · Qwen-ASR 3.1 | 0.2 | 500 min |
| File transcription · MiMo-ASR | 0.33336 | 300 min |
| File transcription · Doubao-ASR | 0.53328 | 188 min |
| File transcription · Deepgram-ASR | 1.2384 | 81 min |

For live translation, choose Qwen-flash or Qwen 3.8 Flash. Notes options include DeepSeek Flash and Qwen 4 Max. Speech uses MiMo or Supertonic 3. Use MiMo for Chinese.

Transcription is billed by the second. Silence can affect live usage. Translation and notes add input and output token costs. Speech is billed per character. Estimates as of 2026-12-27. Check current rates and charges in the app.

[Models & credits](https://voxmin.top/en/#models)

### Manual download

If in-app downloads are slow, copy the links into a download manager (IDM / aria2 / Thunder), then use **Settings → Models → Import** (supports `.tar.bz2` / `.tar.gz` / `.zip` archives, `.gguf` files, and model folders with all files present):

- **SenseVoice** (.tar.bz2): [GitHub](https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17.tar.bz2) / [gh-proxy mirror](https://gh-proxy.com/https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17.tar.bz2)
- **X-ASR 480 ms** (.tar.bz2): [GitHub](https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-x-asr-480ms-streaming-zipformer-transducer-zh-en-punct-2026-06-05.tar.bz2) / [gh-proxy mirror](https://gh-proxy.com/https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-x-asr-480ms-streaming-zipformer-transducer-zh-en-punct-2026-06-05.tar.bz2)
- **OPUS-MT zh→en** (needs `encoder_model_int8.onnx`, `decoder_model_merged_int8.onnx`, `tokenizer.json`): [HuggingFace](https://huggingface.co/Xenova/opus-mt-zh-en) / [ModelScope](https://modelscope.cn/models/Xenova/opus-mt-zh-en); **en→zh**: [HuggingFace](https://huggingface.co/Xenova/opus-mt-en-zh) / [ModelScope](https://modelscope.cn/models/Xenova/opus-mt-en-zh)
- **Hy-MT2-1.8B** (.gguf): [HuggingFace](https://huggingface.co/tencent/Hy-MT2-1.8B-GGUF/resolve/main/Hy-MT2-1.8B-Q4_K_M.gguf) / [hf-mirror](https://hf-mirror.com/tencent/Hy-MT2-1.8B-GGUF/resolve/main/Hy-MT2-1.8B-Q4_K_M.gguf)
- **Qwen2.5-3B-Instruct** (.gguf): [HuggingFace](https://huggingface.co/Qwen/Qwen2.5-3B-Instruct-GGUF/resolve/main/qwen2.5-3b-instruct-q4_k_m.gguf) / [hf-mirror](https://hf-mirror.com/Qwen/Qwen2.5-3B-Instruct-GGUF/resolve/main/qwen2.5-3b-instruct-q4_k_m.gguf) / [ModelScope](https://modelscope.cn/models/Qwen/Qwen2.5-3B-Instruct-GGUF/resolve/master/qwen2.5-3b-instruct-q4_k_m.gguf)
- **Qwen3-4B-Instruct-2507** (.gguf): [HuggingFace](https://huggingface.co/bartowski/Qwen_Qwen3-4B-Instruct-2507-GGUF/resolve/main/Qwen_Qwen3-4B-Instruct-2507-Q4_K_M.gguf) / [hf-mirror](https://hf-mirror.com/bartowski/Qwen_Qwen3-4B-Instruct-2507-GGUF/resolve/main/Qwen_Qwen3-4B-Instruct-2507-Q4_K_M.gguf)
- **Gemma-3-4B-it** (.gguf): [HuggingFace](https://huggingface.co/bartowski/google_gemma-3-4b-it-GGUF/resolve/main/google_gemma-3-4b-it-Q4_K_M.gguf) / [hf-mirror](https://hf-mirror.com/bartowski/google_gemma-3-4b-it-GGUF/resolve/main/google_gemma-3-4b-it-Q4_K_M.gguf)

## Credits (optional)

**Free locally, pay-as-you-go in the cloud.** Credits are only spent on cloud models — speech recognition, live translation, meeting summaries and read-aloud all share one balance.

- [200 / 620 / 1100 credits](https://voxmin.top/en/#pricing) · See checkout for local prices and payment options.
- **No subscription, no monthly plan, no auto-renewal.** **Purchased credits are valid for 1 year from the date of purchase**, and each top-up extends it
- Eligible new users can claim 100 credits · Gift credits expire 90 days after you claim them.
- Buy a credit pack on the website and the redemption code appears automatically once payment completes. Open VoxMinutes → Account → Top up / Redeem, paste the code, and the credits land instantly.

## Screens

- **Live transcription** — recording controls, live text, inline translations and floating desktop subtitles (see the demo above)
- **History** — list / full-text search / detail editing / export / AI notes
- **Translate** — type and translate instantly, 13 target languages
- **Read aloud** — pick a language and voice, preview and export audio
- **Settings** — models (download / import / delete), audio & export, API, advanced

## Build from source

Requirements: Windows 10/11 x64, Git, Node.js LTS, pnpm, Rust 1.77+, CMake, VS2022 Build Tools (macOS / Linux support is planned).

```bash
git clone https://github.com/Longt-audio/voxminutes.git
cd voxminutes/frontend
pnpm install --ignore-workspace
pnpm build
pnpm tauri:dev
```

**Two sidecars must be provided locally** (large and platform-specific, so they are not committed):

- **ffmpeg**: `cargo check` / `pnpm tauri:dev` expect `frontend/src-tauri/binaries/ffmpeg-<target-triple>[.exe]`
  - Windows: `powershell -File frontend/scripts/prepare-windows-sidecars.ps1` (downloads ffmpeg.exe and builds llama-helper.exe)
  - macOS: symlink your local ffmpeg, e.g.
    `ln -sf "$(which ffmpeg)" frontend/src-tauri/binaries/ffmpeg-aarch64-apple-darwin`
- **llama-helper** (local LLM: Hy-MT2 translation / local meeting notes; needs libclang to build):

```powershell
$env:LIBCLANG_PATH = "<repo root>\.tooling\llvm\bin"
cargo build -p llama-helper --release
copy target\release\llama-helper.exe frontend\src-tauri\binaries\llama-helper-x86_64-pc-windows-msvc.exe
```

More commands in [docs/DEV_COMMANDS.md](docs/DEV_COMMANDS.md).

## Tech stack

| Layer | Tech |
|----|------|
| Desktop | Tauri 2 + Next.js (static export) + React + Tailwind CSS |
| System | Rust |
| ASR | sherpa-onnx (SenseVoice / X-ASR, ONNX Runtime); optional cloud ASR |
| Translation | OPUS-MT (ONNX Runtime) / Hy-MT2 (llama.cpp sidecar); optional cloud translation |
| Summaries | llama.cpp sidecar (GGUF, Qwen / Gemma) + any OpenAI-compatible API |
| Storage | SQLite |

## Roadmap

| Version | Goals |
|------|------|
| v0.1.0 | Live/offline transcription, two translation engines, local meeting notes, history & export, model download/import, first-run wizard |
| **v0.2.4 (current)** | Other recordings stay usable while background recovery runs, with clearer status, retry and skip reasons. |
| v0.3.0 | Select-to-translate, push-to-talk interpretation, live summaries, on-device speaker diarisation |
| Later | macOS / Linux builds, team collaboration |

## Privacy

With local models, audio, transcripts, translations and summaries are processed on your computer.

Only when you **deliberately choose a cloud model** (remote speech recognition / translation / summary / read-aloud) is the relevant audio or text forwarded through our servers to the upstream AI provider, together with usage and billing records. You can switch back to local models at any time.

Full details in the **[Privacy Policy](https://voxmin.top/en/privacy.html)** and **[Terms of Service](https://voxmin.top/en/terms.html)**.

## FAQ

<details>
<summary><b>Is VoxMinutes free?</b></summary>

The core app is completely free and open source (AGPL-3.0). Local transcription, translation, meeting summaries and desktop subtitles have no time or usage limits, and no account is required.
</details>

<details>
<summary><b>Does it need the internet? Is my data uploaded?</b></summary>

With local models, once the models are downloaded the app works **fully offline** — audio, transcripts, translations and summaries are produced on your own computer and never leave it. Only when you deliberately pick a cloud model is the relevant audio or text sent to a server; local features are unaffected either way.
</details>

<details>
<summary><b>Do I need a dedicated GPU?</b></summary>

Local models can run on CPU alone. Speed depends on the model and hardware.
</details>

<details>
<summary><b>Which operating systems are supported?</b></summary>

Available for Windows 10/11 x64. macOS is in development and Linux is planned.
</details>

<details>
<summary><b>Which meeting apps does it work with?</b></summary>

It captures audio at the **system level** rather than hooking into one specific app, so Zoom, Teams, Google Meet, Feishu, webinars, lectures, streams and podcasts all work — and so does walking into a room and recording a face-to-face discussion.
</details>

<details>
<summary><b>My system warns me about the installer. What should I do?</b></summary>

The Windows installer has no Authenticode signature and may trigger SmartScreen. Check the download source and SHA-256 on the release page. [GitHub Releases](https://github.com/Longt-audio/voxminutes-releases/releases/latest)

</details>

<details>
<summary><b>How long do 100 credits last? Where do I enter the code?</b></summary>

For transcription alone, 100 credits cover about 150 live minutes with Doubao or 500 file minutes with Qwen 3.1. [Models & credits](https://voxmin.top/en/#models)

Buy a credit pack on the [official site](https://voxmin.top/en/#pricing) and the code appears automatically once payment completes — paste it in the app under **Account → Top up / Redeem**. Your balance is tied to your account, so switching computers or reinstalling will not lose it.
</details>

## License

**AGPL-3.0** — see [LICENSE](LICENSE).

## Contributing

Issues and pull requests are welcome. Before submitting, please make sure `cargo check --workspace`, `cargo test` and `cd frontend && pnpm build` all pass.

- 🐛 Bugs / feature requests: [Issues](https://github.com/Longt-audio/voxminutes/issues)
- 💬 Questions / ideas: [Discussions](https://github.com/Longt-audio/voxminutes/discussions)
- ⭐ If VoxMinutes helps you, **star the repo** — it helps others find it!

---

<div align="center">

**Official site [voxmin.top](https://voxmin.top/en/)** · [Download](https://voxmin.top/en/#download) · [Pricing](https://voxmin.top/en/#pricing) · [FAQ](https://voxmin.top/en/#faq) · [Privacy](https://voxmin.top/en/privacy.html) · [Terms](https://voxmin.top/en/terms.html)

**VoxMinutes** — Your voice, your data.

</div>
