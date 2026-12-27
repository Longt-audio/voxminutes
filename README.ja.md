<div align="center">

<img src="docs/assets/readme/icon-024.png" alt="" width="72" />

# VoxMinutes

[简体中文](README.md) · [English](README.en.md) · [日本語](README.ja.md) · [한국어](README.ko.md)

**Windowsでシステム音声とマイクを同時録音。文字起こし、翻訳、AI議事録をローカルで。**

ローカル無料・登録不要 · Windows 10 / 11 x64 · AGPL-3.0

### [Windows 版を入手 ↗](https://voxmin.top/ja/#download)

[GitHub Releases](https://github.com/Longt-audio/voxminutes-releases/releases/latest) · [30秒の動画](https://www.bilibili.com/video/BV1jC2EzUEAa/) · [更新履歴](https://voxmin.top/changelog.html) · [モデルと料金](https://voxmin.top/ja/#models)

<a href="https://www.bilibili.com/video/BV1jC2EzUEAa/"><img src="docs/assets/readme/live-024.gif" alt="VoxMinutes 0.2.4 · リアルタイム · EN → 中文" width="840" /></a>

<sub>中国語UI・合成音声によるテスト環境でのデモ。議事録は編集済みです。</sub>

</div>

> **[v0.2.4](https://voxmin.top/changelog.html#v0.2.4) · 2026-12-27**
>
> 起動時の確認後は他の録音をすぐに使え、復旧はバックグラウンドで個別に進みます。状態・再試行・スキップ理由の表示も分かりやすくなりました。

## クイックリンク

[VoxMinutes とは](#voxminutes-とは) · [VoxMinutes を選ぶ理由](#voxminutes-を選ぶ理由) · [ダウンロードとインストール](#ダウンロードとインストール) · [ローカルかクラウドか](#ローカルかクラウドか) · [主な機能](#主な機能) · [モデルサポート](#モデルサポート) · [クレジット購入](#クレジット購入任意) · [ソースからビルド](#ソースからビルド) · [ロードマップ](#ロードマップ) · [プライバシー](#プライバシー) · [よくある質問](#よくある質問) · [コントリビューション](#コントリビューション)

---

## VoxMinutes とは

VoxMinutes は**ローカルファースト**のデスクトップ会議アシスタントです（Windows、Tauri 2）。会議をしながらリアルタイムで文字起こしし、同時に**システム音声とマイク入力を2系統同時に録音**します —— 多くの類似ツールはマイク入力にしか対応していません。

文字起こし結果はリアルタイムで13言語に翻訳でき、デスクトップ字幕として表示し、ワンクリックで AI 議事録を生成できます。**主要機能はすべてあなたの PC 上で動作します —— ローカルは永久無料・オープンソース。もっと高い精度が必要なときは、クラウドの優良モデルを必要な分だけ選べます。**

初回起動時には内蔵のウィザードが、必要なモデルのダウンロードまたはインポートを案内します（GitHub / HuggingFace ミラー / ModelScope のマルチソースダウンロード、ローカルの圧縮ファイル / GGUF ファイルのインポートに対応）。クラウドモデルを選べば、ダウンロードを丸ごと省略できます。

## VoxMinutes を選ぶ理由

> システムレベルで音声をキャプチャし、特定のアプリに依存しないため、Zoom、Tencent Meeting（騰訊会議）、Feishu（飛書）、Teams、Google Meet、オンライン講義、配信、インタビューなど、どれでも録音できます。ノート PC を会議室に持ち込んで対面の打ち合わせを録音することも可能です。

## ダウンロードとインストール

| プラットフォーム | 状態 | ダウンロード |
|---|---|---|
| 🪟 **Windows 10 / 11** | ✅ **正式サポート** | **① 公式サイト（推奨）**：[voxmin.top/ja/#download](https://voxmin.top/ja/#download)<br>**② GitHub Releases（予備）**：[releases/latest](https://github.com/Longt-audio/voxminutes-releases/releases/latest) |
| 🍎 **macOS（Apple シリコン）** | 🔜 **開発中** | 開発中のため**インストーラーはまだありません**。[リポジトリに Star / Watch](https://github.com/Longt-audio/voxminutes) するか [Issues](https://github.com/Longt-audio/voxminutes/issues) で投票してください。公開時は Releases と公式サイトでお知らせします |
| 🐧 **Linux** | 📋 計画中 | [Issues](https://github.com/Longt-audio/voxminutes/issues) での投票が優先順位づけの参考になります |

<a id="macos-版開発中"></a>

> **macOS 版について**：現在ダウンロードできるのは **Windows 版のみ**です。macOS 版は開発中で、**インストーラーはまだ提供していません**。
> 公式サイトや Releases で macOS と表示されているものでも、正式リリース前は利用可能なダウンロードとして扱わないでください。リリース後は本 README、[公式サイト](https://voxmin.top/ja/)、[Releases](https://github.com/Longt-audio/voxminutes-releases/releases/latest) を同時に更新します。

**インストールと初回起動：**

1. **公式サイト**から Windows インストーラー（約 66 MB）をダウンロードしてダブルクリックでインストールします。[Releases](https://github.com/Longt-audio/voxminutes-releases/releases/latest) からもダウンロードできます
2. 起動すると**初回起動ウィザード**が自動的に表示され、ASR モデル（必須）と翻訳・要約モデル（任意）のダウンロードまたはインポートを案内します。クラウドモデルを選べばダウンロードを省略できます
3. マイクとシステム音声を選んで録音を開始 —— 文字がリアルタイムで表示され、翻訳・デスクトップ字幕はいつでも有効にできます
4. 終了後にワンクリックで AI 議事録を生成。履歴から全文検索・編集・再認識ができ、TXT / SRT / Markdown / PDF に書き出せます

> Windows版はコード署名がなく、SmartScreen が表示される場合があります。入手先とリリースページの SHA-256 をご確認ください。 [GitHub Releases](https://github.com/Longt-audio/voxminutes-releases/releases/latest)

## ローカルかクラウドか

1つのアプリに2つのエンジン。普段の会議はローカル、精度や多言語が必要なときはクラウド。いつでも切り替えられます。

| 項目 | ローカルモデル | クラウドモデル |
|---|---|---|
| **費用** | **永久無料**、時間も回数も無制限 | 実際の使用量に応じてクレジットを消費 |
| **ネットワーク** | モデルのダウンロードが終われば**完全にオフライン** | 接続が必要、多くの地域から直結可能 |
| **プライバシー** | 音声もテキストも**PC の外に出ません** | 選んだ内容だけがサーバーへ送信されます |
| **準備コスト** | 初回のみ 113 MB – 2.5 GB のモデルをダウンロード | ダウンロード不要、選んですぐ使えます |
| **向いている用途** | 日常の会議、機密性の高い用途、オフライン環境 | 多言語会議、長時間会議、認識精度を重視する場合 |

## 主な機能

- **2系統の同時録音**：システム音声とマイクを同時に取り込み、自動でミックス。オンライン会議、オンライン講義、インタビュー、対面の打ち合わせまで、どちらの声も漏らしません。
- **リアルタイム・ストリーミング文字起こし**：2つのローカル ASR エンジンから選択でき、話した瞬間に文字が出ます
  - `X-ASR`（中英バイリンガルの完全ストリーミング、480ms チャンク、低遅延）
  - `SenseVoice`（中/英/日/韓/広東語の多言語、VAD 疑似ストリーミング）
- **リアルタイム翻訳**：文単位のパイプライン、訳文をトークン単位でストリーミング表示、13 のターゲット言語
  - `OPUS-MT`：軽量・高速、中英翻訳
  - `Hy-MT2`（Tencent Hunyuan）：より高品質、13 のターゲット言語
- **デスクトップ字幕**：常に最前面に浮かぶ独立した字幕ウィンドウ。ドラッグで移動でき、行数と文字サイズを調整可能（直近 50 セグメントまで遡れます）。外国語の会議が字幕付きの動画のように見られます
- **読み上げ（補助機能）**：**既存の**文字起こし・訳文を読み上げます。**31 言語**に対応し、音色も選択可能（専用ページで試聴・音声の保存）——**リアルタイム文字起こしには介在しません**
- **AI 議事録**：ローカル GGUF LLM（Qwen / Gemma）がトピック・結論・アクションアイテムをオフラインで生成。自分の API や Web AI をつなぐこともできます
- **履歴と検索**：ローカルの SQLite に保存、全文検索、タイトル/段落のインライン編集、別モデルでの再認識
- **ファイル文字起こし**：音声ファイルをインポートしてオフラインで文字起こし・再認識、複数の録音を結合
- **話者の識別と名前変更**：オフライン認識（ファイル文字起こし / 再認識）でクラウドの Doubao / Qwen モデルを使うと、異なる話者を自動で識別し、「誰が話しているか」ごとに段落へラベル付けします。履歴の詳細ページで話者名をクリックすれば（例：「張部長」「取引先」など）名前を変更でき、議事録で誰が何を発言したか一目で分かります
- **各種形式で書き出し**：TXT / SRT / Markdown / 議事録、PDF への直接印刷も可能
- **モデルマネージャー**：アプリ内ダウンロード（マルチソース + レジューム + 複数モデル並列）またはローカルインポート、コマンドライン不要
- **多言語 UI**：English / 中文 / 한국어 / 日本語、ウェルカム画面で切り替え可能

## モデルサポート

### ローカルモデル（無料・オフライン）

ローカルモデルはすべて**アプリ内ダウンロードまたはユーザー自身によるインポート**で導入し、インストーラーには一切同梱していません。ダウンロードソースは順番に自動フォールバック（公式 → ミラー）するため、中国本土のネットワークでもそのまま利用できます。

| モデル | 用途 | サイズ | ダウンロードソース |
|------|------|------|--------|
| SenseVoice（sherpa-onnx） | ASR：中/英/日/韓/広東語 | ~854 MB | GitHub Releases / gh-proxy |
| X-ASR 480ms（sherpa-onnx） | ASR：中英ストリーミング | ~557 MB | GitHub Releases / gh-proxy |
| OPUS-MT 中→英 / 英→中 | 翻訳（高速） | 各 ~113 MB | HuggingFace / hf-mirror / ModelScope |
| Hy-MT2-1.8B（Tencent Hunyuan） | 翻訳（高品質、13 のターゲット言語） | ~1.1 GB | HuggingFace / hf-mirror |
| Qwen2.5-3B-Instruct | 議事録（小型・高速） | ~2.1 GB | HuggingFace / hf-mirror / ModelScope |
| Qwen3-4B-Instruct-2507 | 議事録（より高品質） | ~2.5 GB | HuggingFace / hf-mirror |
| Gemma-3-4B-it | 議事録（英語に強い） | ~2.5 GB | HuggingFace / hf-mirror |

説明：

- CPUだけでも動作します。速度はモデルと環境により異なります。
- モデルファイルはアプリのモデルディレクトリに保存され、設定画面で確認・削除・インポート（`.tar.bz2` / `.tar.gz` / `.zip` 圧縮ファイルまたは `.gguf` ファイル）ができます
- 上記の登録済みモデルのみサポートし、カスタムモデルには現時点で対応していません

### クラウドモデル（任意・クレジット従量課金）

100クレジットで文字起こしのみなら、Doubaoのリアルタイムで約150分、Qwen 3.1のファイルで約500分です。

| モデル | クレジット / 分 | ≈ 100 クレジット |
|---|---:|---:|
| リアルタイム · Doubao-ASR-Streaming | 0.66672 | 150 分 |
| リアルタイム · Qwen-ASR-Streaming 3.1 | 0.396 | 253 分 |
| リアルタイム · Deepgram-ASR-Streaming | 1.3824 | 72 分 |
| ファイル · Qwen-ASR 3.1 | 0.2 | 500 分 |
| ファイル · MiMo-ASR | 0.33336 | 300 分 |
| ファイル · Doubao-ASR | 0.53328 | 188 分 |
| ファイル · Deepgram-ASR | 1.2384 | 81 分 |

リアルタイム翻訳は Qwen-flash または Qwen 3.8 Flash、議事録は DeepSeek Flash や Qwen 4 Max などに対応。読み上げは MiMo または Supertonic 3 で、中国語には MiMo を使用します。

文字起こしは秒単位で課金。無音の長さで実際の利用時間は変わります。翻訳と議事録は入出力トークン、読み上げは文字数で別途計算します。 2026-12-27時点の目安です。最新の料金と利用明細はアプリでご確認ください。

[モデルと料金](https://voxmin.top/ja/#models)

### 手動ダウンロード

アプリ内ダウンロードが遅い場合は、リンクをダウンロードマネージャー（迅雷 / IDM / aria2）にコピーし、完了後に「設定 → モデル」で「インポート」をクリックしてインストールしてください（`.tar.bz2` / `.tar.gz` / `.zip` 圧縮ファイル、`.gguf` ファイル、必要なファイルが揃ったモデルフォルダに対応）：

- **SenseVoice**（.tar.bz2）：[GitHub](https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17.tar.bz2) / [gh-proxy ミラー](https://gh-proxy.com/https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17.tar.bz2)
- **X-ASR 480ms**（.tar.bz2）：[GitHub](https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-x-asr-480ms-streaming-zipformer-transducer-zh-en-punct-2026-06-05.tar.bz2) / [gh-proxy ミラー](https://gh-proxy.com/https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-x-asr-480ms-streaming-zipformer-transducer-zh-en-punct-2026-06-05.tar.bz2)
- **OPUS-MT 中→英**（`encoder_model_int8.onnx`、`decoder_model_merged_int8.onnx`、`tokenizer.json` の3ファイルが必要）：[HuggingFace](https://huggingface.co/Xenova/opus-mt-zh-en) / [ModelScope](https://modelscope.cn/models/Xenova/opus-mt-zh-en)；**英→中**：[HuggingFace](https://huggingface.co/Xenova/opus-mt-en-zh) / [ModelScope](https://modelscope.cn/models/Xenova/opus-mt-en-zh)
- **Hy-MT2-1.8B**（.gguf）：[HuggingFace](https://huggingface.co/tencent/Hy-MT2-1.8B-GGUF/resolve/main/Hy-MT2-1.8B-Q4_K_M.gguf) / [hf-mirror ミラー](https://hf-mirror.com/tencent/Hy-MT2-1.8B-GGUF/resolve/main/Hy-MT2-1.8B-Q4_K_M.gguf)
- **Qwen2.5-3B-Instruct**（.gguf）：[HuggingFace](https://huggingface.co/Qwen/Qwen2.5-3B-Instruct-GGUF/resolve/main/qwen2.5-3b-instruct-q4_k_m.gguf) / [hf-mirror ミラー](https://hf-mirror.com/Qwen/Qwen2.5-3B-Instruct-GGUF/resolve/main/qwen2.5-3b-instruct-q4_k_m.gguf) / [ModelScope](https://modelscope.cn/models/Qwen/Qwen2.5-3B-Instruct-GGUF/resolve/master/qwen2.5-3b-instruct-q4_k_m.gguf)
- **Qwen3-4B-Instruct-2507**（.gguf）：[HuggingFace](https://huggingface.co/bartowski/Qwen_Qwen3-4B-Instruct-2507-GGUF/resolve/main/Qwen_Qwen3-4B-Instruct-2507-Q4_K_M.gguf) / [hf-mirror ミラー](https://hf-mirror.com/bartowski/Qwen_Qwen3-4B-Instruct-2507-GGUF/resolve/main/Qwen_Qwen3-4B-Instruct-2507-Q4_K_M.gguf)
- **Gemma-3-4B-it**（.gguf）：[HuggingFace](https://huggingface.co/bartowski/google_gemma-3-4b-it-GGUF/resolve/main/google_gemma-3-4b-it-Q4_K_M.gguf) / [hf-mirror ミラー](https://hf-mirror.com/bartowski/google_gemma-3-4b-it-GGUF/resolve/main/google_gemma-3-4b-it-Q4_K_M.gguf)

## クレジット購入（任意）

**ローカルは永久無料、クラウドは従量課金。** クレジットを消費するのはクラウドモデルを呼び出したときだけ —— 音声認識・リアルタイム翻訳・議事録・読み上げが同じ残高を共有します。

- [200 / 620 / 1100 クレジット](https://voxmin.top/ja/#pricing) · 価格と支払い方法は決済画面でご確認ください。
- **サブスクなし・月額なし・自動更新なし**。**購入したクレジットは購入日から1年間有効**で、追加チャージすると期間が延長されます
- 対象の新規ユーザーに100クレジット · 付与日から90日間有効です。
- 公式サイトでクレジットを購入すると、支払い完了後に引き換えコードが自動で表示されます。VoxMinutes を開き「アカウント → チャージ／引き換え」にコードを貼り付けると、すぐに反映されます。

## 画面構成

- **リアルタイム文字起こし**：録音コントロール + リアルタイムテキスト + インライン訳文 + デスクトップ字幕（上のデモ参照）
- **履歴**：一覧 / 全文検索 / 詳細の編集 / 書き出し / AI 議事録
- **翻訳**：入力即翻訳、13 のターゲット言語
- **読み上げ**：言語と音色を選択、試聴、音声の保存
- **設定**：モデル（ダウンロード/インポート/削除）、オーディオと書き出し、API、詳細設定

## ソースからビルド

必要環境：Windows 10/11 x64、Git、Node.js LTS、pnpm、Rust 1.77+、CMake、VS2022 Build Tools（macOS / Linux は対応予定）。

```bash
git clone https://github.com/Longt-audio/voxminutes.git
cd voxminutes/frontend
pnpm install --ignore-workspace
pnpm build
pnpm tauri:dev
```

**2つのサイドカーはローカルで用意する必要があります**（サイズが大きくプラットフォーム依存のため、リポジトリには含めていません）：

- **ffmpeg**：`cargo check` / `pnpm tauri:dev` が `frontend/src-tauri/binaries/ffmpeg-<target-triple>[.exe]` を要求します
  - Windows：`powershell -File frontend/scripts/prepare-windows-sidecars.ps1`（ffmpeg.exe を自動ダウンロードし、llama-helper.exe をビルドします）
  - macOS：ローカルの `ffmpeg` をシンボリックリンクします。例：
    `ln -sf "$(which ffmpeg)" frontend/src-tauri/binaries/ffmpeg-aarch64-apple-darwin`
- **llama-helper**（ローカル LLM：Hy-MT2 翻訳 / ローカル議事録。ビルドには libclang が必要）：

```powershell
$env:LIBCLANG_PATH = "<リポジトリルート>\.tooling\llvm\bin"
cargo build -p llama-helper --release
copy target\release\llama-helper.exe frontend\src-tauri\binaries\llama-helper-x86_64-pc-windows-msvc.exe
```

その他の開発コマンドは [docs/DEV_COMMANDS.md](docs/DEV_COMMANDS.md) を参照してください。

## 技術スタック

| レイヤー | 技術 |
|----|------|
| デスクトップ | Tauri 2 + Next.js（静的エクスポート）+ React + Tailwind CSS |
| システム | Rust |
| ASR | sherpa-onnx（SenseVoice / X-ASR、ONNX Runtime）；任意のクラウド ASR |
| 翻訳 | OPUS-MT（ONNX Runtime）/ Hy-MT2（llama.cpp サイドカー）；任意のクラウド翻訳 |
| 議事録 | llama.cpp サイドカー（GGUF、Qwen / Gemma）+ OpenAI 互換リモート API |
| データベース | SQLite |

## ロードマップ

| バージョン | 目標 |
|------|------|
| v0.1.0 | リアルタイム/オフライン文字起こし、デュアルエンジン翻訳、ローカル議事録、履歴と書き出し、モデルのダウンロード/インポート、初回起動ガイド |
| **v0.2.4（最新）** | 起動時の確認後は他の録音をすぐに使え、復旧はバックグラウンドで個別に進みます。状態・再試行・スキップ理由の表示も分かりやすくなりました。 |
| v0.3.0 | 選択テキストの翻訳、プッシュトゥトーク同時通訳、リアルタイム要約、ローカル話者分離 |
| 将来 | macOS / Linux 版、チームコラボレーション |

## プライバシー

既定では、音声・文字起こし・翻訳・要約は**すべてお使いのデバイス上で処理**され、ローカルモードではいかなるサーバーにも内容を送信しません。

**自分で「クラウド」モデルを選んだ場合**（リモートの音声認識 / 翻訳 / 要約 / 読み上げ）に限り、該当する音声またはテキストが当社のサーバーを経由して上流の AI サービス提供者へ転送され、利用量と課金の記録が生成されます。いつでもローカルモデルに戻せます。

データ処理の詳細は **[プライバシーポリシー](https://voxmin.top/en/privacy.html)** と **[利用規約](https://voxmin.top/en/terms.html)** をご覧ください。

## よくある質問

<details>
<summary><b>VoxMinutes は無料ですか？</b></summary>

主要機能は完全に無料で、オープンソース（AGPL-3.0）です。ローカルの文字起こし・翻訳・議事録・デスクトップ字幕は時間制限も回数制限もなく、アカウント登録も不要です。
</details>

<details>
<summary><b>ネット接続は必要ですか？データは送信されますか？</b></summary>

ローカルモデルの場合、モデルのダウンロードが終われば**完全にオフライン**で動作します。音声・文字起こし・翻訳・要約はすべてお使いの PC 上で処理され、デバイスの外には出ません。サーバーに送信されるのは、自分でクラウドモデルを選んだときの該当部分だけです。ローカル機能には影響しません。
</details>

<details>
<summary><b>専用の GPU は必要ですか？普通のノート PC でも動きますか？</b></summary>

CPUだけでも動作します。速度はモデルと環境により異なります。
</details>

<details>
<summary><b>対応している OS は？</b></summary>

Windows 10/11 x64版を公開中。macOS版は開発中、Linux版は計画中です。
</details>

<details>
<summary><b>どの会議アプリで使えますか？</b></summary>

特定のアプリに依存せず、**システムレベル**で音声を取得するため、Zoom、Teams、Google Meet、Feishu、ウェビナー、講義、配信、ポッドキャストのいずれでも使えます。ノート PC を会議室に持ち込んで対面の打ち合わせを録音することもできます。
</details>

<details>
<summary><b>インストール時に警告が出ました。どうすればいいですか？</b></summary>

Windows版はコード署名がなく、SmartScreen が表示される場合があります。入手先とリリースページの SHA-256 をご確認ください。 [GitHub Releases](https://github.com/Longt-audio/voxminutes-releases/releases/latest)

</details>

<details>
<summary><b>100 クレジットでどれくらい使えますか？引き換えコードはどこに入れますか？</b></summary>

100クレジットで文字起こしのみなら、Doubaoのリアルタイムで約150分、Qwen 3.1のファイルで約500分です。 [モデルと料金](https://voxmin.top/ja/#models)

[公式サイト](https://voxmin.top/ja/#pricing)でクレジットパックを購入すると、支払い完了後に引き換えコードが自動で表示されます。アプリを開き「アカウント → チャージ／引き換え」に貼り付けると反映されます。残高はアカウントに紐づくので、PC の買い替えや再インストールでも消えません。
</details>

## ライセンス

本プロジェクトは **AGPL-3.0** ライセンスです。詳細は [LICENSE](LICENSE) を参照してください。

## コントリビューション

Issue と Pull Request を歓迎します。提出前に `cargo check --workspace`、`cargo test`、`cd frontend && pnpm build` が通ることを確認してください。

- 🐛 バグ報告 / 機能リクエスト：[Issues](https://github.com/Longt-audio/voxminutes/issues)
- 💬 質問 / アイデアの共有：[Discussions](https://github.com/Longt-audio/voxminutes/discussions)
- ⭐ VoxMinutes が役に立ったら、**スター**をお願いします —— より多くの人に知ってもらえます！

---

<div align="center">

**公式サイト [voxmin.top](https://voxmin.top/ja/)** · [ダウンロード](https://voxmin.top/ja/#download) · [クレジット](https://voxmin.top/ja/#pricing) · [よくある質問](https://voxmin.top/ja/#faq) · [プライバシーポリシー](https://voxmin.top/en/privacy.html) · [利用規約](https://voxmin.top/en/terms.html)

**VoxMinutes** — あなたの声、あなたのデータ。

</div>
