# 测试音频（语音模型测试用）

`frontend/src-tauri/example_audio_<lang>.wav` 的来源、生成方式与许可见本文件与
仓库根目录 `THIRD_PARTY_NOTICES.md`。测试弹窗按「所选模型支持 ∩ 有音频」展示语言下拉，
参考文本在 `frontend/src/lib/testAudioCorpus.ts`（由 `apply_assets.py` 生成）。

## 61 个语言与来源

| 类别 | 语言 | 来源 | 说明 |
|---|---|---|---|
| 官方真人 | en / ja / ko / yue | SenseVoice 官方 `test_wavs`（随模型包，MIT） | 单人声 |
| 自建合成 | zh / es / fr / de / it / pt / ru / ar / bg / cs / da / el / et / fi / hi / hr / hu / id / lt / lv / nl / pl / ro / sk / sl / sv / tr / uk / vi(历史) | Supertonic 3 TTS（VPS `vox-supertonic`，31 语种）；zh 用 MiMo TTS | 男女双声：第 1 句女声、第 2 句男声，句间 0.5s |
| Common Voice | af / as / be / bn / ca / fa / he / hy / ka / kk / mk / mn / mr / ne / pa / ps / sr / ta / te / th / ur | Mozilla Common Voice 17（CC0） | 真人语音、单人声 |
| FLEURS | bs / gu / kn / ms / tl / no / is / vi(最终版) | Google FLEURS（CC-BY-4.0） | 真人语音、单人声 |

> zh：2026-10-18 用户反馈 SenseVoice 官方中文样音口音较重，改为 **MiMo TTS**
> 标准普通话（冰糖女声 + 苏打男声）。
>
> vi 曾用 Supertonic 合成，但两轮跨模型回环都识别为乱码（越南语发音不可用），
> 已按预案改为 FLEURS 真人样本（`sentences.json` 有记录）。

## 脚本

| 脚本 | 用途 |
|---|---|
| `generate.py` | 自建 TTS 合成（读 `sentences.json`；`--only` 可指定语言） |
| `fetch_human.py` | 从 Common Voice / FLEURS 取一条真人样本（`--only` 可指定语言） |
| `verify_audio.py` | 回环质检：过网关批量 ASR，与参考文本比对（需 `VOX_LICENSE`） |
| `apply_assets.py` | 汇总音频 → 生成 `testAudioCorpus.ts` + `tauri.conf.json` resources |
| `manifest.json` | 真人样本的 source / clip id / 转写 / 许可（自动生成） |
| `sentences.json` | 自建 TTS 的台词（改台词后需重新生成并跑 apply_assets） |

### 重新生成

```bash
# 在能访问自建 TTS 与 HuggingFace 的机器上（VPS）：
python3 generate.py --out /tmp/testaudio                 # 合成
python3 fetch_human.py --out /tmp/testaudio              # 真人样本
VOX_LICENSE=vx-... python3 verify_audio.py --dir /tmp/testaudio
# 把 wav + manifest.json 拷回本地后：
python3 apply_assets.py
```

> ⚠️ 已知 QA 比对误差：泰语（无空格）与旁遮普语（Deepgram 用天城文转写）在编辑距离
> 指标上会偏高，属正常现象。

## 语言支持的事实来源

- 网关 `src/asrLanguages.ts` 是**唯一事实来源**：`/v1/models` 按模型下发 `language_codes`；
- Deepgram Nova-3 支持 60 个基础语言码（官方 Models & Languages 文档，2026-10-17 核对）；
- Qwen 按型号区分：qwen3 系列 28 个、qwen-audio-3.x 系列 30 个（官方文档，2026-10-17 核对）；
- 豆包流式官方仅中英文；录音文件版官方写「中英文、方言、小语种」但未列确切语言码，
  维持保守 zh/en（避免选了不被上游识别的码反而退化为自动检测）。

## 许可

- SenseVoice `test_wavs`：MIT（随模型包分发）
- Common Voice 17：CC0 1.0
- FLEURS：CC BY 4.0（需保留出处；引用见 `THIRD_PARTY_NOTICES.md`）
