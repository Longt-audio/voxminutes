# 第三方素材与许可说明（THIRD-PARTY NOTICES）

本仓库分发的部分音频资源来自第三方，列表如下。

## 语音测试音频（`frontend/src-tauri/example_audio_*.wav`）

### 1. SenseVoice 官方测试音频（zh / en / ja / ko / yue）

- 来源：`sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17` 模型包 `test_wavs/`
  （由 [FunAudioLLM/SenseVoice](https://github.com/FunAudioLLM/SenseVoice) 转换，
  [k2-fsa/sherpa-onnx](https://github.com/k2-fsa/sherpa-onnx) 分发）
- 许可：MIT（随模型包分发）

### 2. FLEURS 样本（vi / bs / gu / kn / ms / tl / no / is）

- 来源：Google FLEURS 数据集（<https://huggingface.co/datasets/google/fleurs>），
  具体配置与样本 ID 见 `scripts/test-audio/manifest.json`
- 许可：**CC BY 4.0**（<https://creativecommons.org/licenses/by/4.0/>）
- 引用：Conneau et al., "FLEURS: Few-shot Learning Evaluation of Universal
  Representations of Speech", NeurIPS 2022.

### 3. Mozilla Common Voice 17 样本（其余新增语言）

- 来源：Mozilla Common Voice 17（经 HuggingFace 镜像 `fsicoli/common_voice_17_0`），
  具体 clip 见 `scripts/test-audio/manifest.json`
- 许可：**CC0 1.0**（<https://creativecommons.org/publicdomain/zero/1.0/>）

## 自建合成音频（es / fr / de / it / pt / ru）

由本项目自建云端服务器上的 Supertonic 3 TTS 服务（在服务器上使用 sherpa-onnx 推理，并非用户设备端离线 TTS）生成，无第三方素材权利问题。
