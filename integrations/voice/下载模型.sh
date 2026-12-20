#!/usr/bin/env bash
# 下载 Computer Live 听写用到的模型（约 230 MB），放进 LING 数据目录的 models/（默认 ~/.ling/models，可用 LING_HOME 或第一个参数改）。
# 全部来自 sherpa-onnx 的公开发布页，下载一次即可；已有的文件跳过。
set -euo pipefail
dest="${1:-${LING_HOME:-$HOME/.ling}/models}"
base="https://github.com/k2-fsa/sherpa-onnx/releases/download"
work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
mkdir -p "$dest"

fetch() { echo "· 下载 $1" >&2; curl -fL --retry 3 -sS -o "$work/$2" "$base/$1"; }
unpack() { fetch "$1" pack.tar.bz2; rm -rf "$work/x"; mkdir -p "$work/x"; tar xjf "$work/pack.tar.bz2" -C "$work/x"; ls -d "$work"/x/*/ | head -1; }

# 1. 听写：SenseVoice（中英日韩粤）
if [ ! -f "$dest/sense-voice/model.int8.onnx" ]; then
  src="$(unpack asr-models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17.tar.bz2)"
  mkdir -p "$dest/sense-voice"; cp "$src/model.int8.onnx" "$src/tokens.txt" "$dest/sense-voice/"
fi

# 2. 断句：Silero VAD
[ -f "$dest/silero_vad.onnx" ] || { fetch asr-models/silero_vad.onnx silero_vad.onnx; cp "$work/silero_vad.onnx" "$dest/"; }

echo "模型已就绪：$dest"
