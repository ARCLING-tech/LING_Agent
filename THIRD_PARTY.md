# 第三方来源与许可

| 来源 | 许可与用途 |
|---|---|
| [OpenAI Codex](https://github.com/openai/codex/tree/39c29c3bb620f91e84a3bb266bb496dfb697c101) | Apache-2.0。补丁解析和终端公式渲染。见 `Codex-LICENSE.txt`、`Codex-NOTICE.txt`。 |
| [Cua](https://github.com/trycua/cua/tree/cac33bb5539dcc09d25b077e517ff92372b89ab2) | MIT。精简副本放在 `vendor/cua/`（Computer Use 用到的 8 个 Rust crate，其中 Linux 后端有 LING 的修改；macOS 版 Computer Live 也复用其中的 `platform-macos` 截屏和读界面），来源和改动见 `vendor/cua/来源.md`，许可证见 `Cua-LICENSE.txt`、`Cua-NOTICES.md`。 |
| [FreeFall](https://github.com/walidboulanouar/freefall/tree/67d375713405aab12cea4bc5eadab121d822af71) | MIT。精简副本放在 `vendor/freefall/`（只含 Python 包和 Rust 的 protocol、core、linux、windows 客户端；core 加了一处可选的「按名字打开 App」接口，windows 客户端截屏时关掉系统黄框，其余未改），来源见 `vendor/freefall/来源.md`，许可证见 `FreeFall-LICENSE.txt`。 |
| [noVNC 1.7.0 源码](https://github.com/novnc/noVNC/archive/refs/tags/v1.7.0.tar.gz) | MPL-2.0。远程网页携带打包后的 `integrations/remote/novnc.js`。见 `noVNC-LICENSE.txt`、`noVNC-MPL-2.0.txt`。 |
| [pako](https://github.com/nodeca/pako) | MIT。随 noVNC 打包。见 `pako-LICENSE.txt`。 |
| [python-build-standalone](https://github.com/astral-sh/python-build-standalone) | 发布包里的 `python` 文件夹是它打好的 CPython 3.12（PSF 许可证；内含 OpenSSL、SQLite、zlib 等，各自许可证在 `python` 文件夹里）。FreeFall 的 Python 依赖（mcp、pydantic、uvicorn、cryptography、pyobjc / pywin32 等）一并装在里面，许可证见各自的 `*.dist-info`。打包时由 `integrations/release/准备FreeFall.sh` 下载并按官方 SHA256SUMS 校验，不随源码分发。 |
| [X.Org 客户端库](https://www.x.org/)、[libxkbcommon](https://xkbcommon.org/)、[libbsd](https://libbsd.freedesktop.org/)、[libmd](https://www.hadrons.org/software/libmd/) | MIT/X11 及 BSD 类许可。Linux 发布包的 `lib` 文件夹附带 Ubuntu 22.04 的 libX11、libXi、libXtst、libXext、libxcb、libXau、libXdmcp、libxkbcommon、libbsd、libmd，供没有桌面的系统启动 `ling`；各自的版权与许可在 `lib/版权`。打包时由 `integrations/release/准备Linux桌面库.sh` 下载并按 SHA256 校验，不随源码分发。 |
| [sherpa-onnx](https://github.com/k2-fsa/sherpa-onnx) | Apache-2.0。Computer Live 的本机听写，经 `sherpa-onnx` crate 链接，编译时下载官方预编译库（内含 ONNX Runtime，MIT）。 |
| [SenseVoice](https://github.com/FunAudioLLM/SenseVoice)、[Silero VAD](https://github.com/snakers4/silero-vad) | 分别按各自模型许可使用（SenseVoice 模型许可、MIT）。不随源码分发，由 `integrations/voice/下载模型.sh` 从 sherpa-onnx 发布页下载。 |

上述许可文件收录于 [third_party/licenses](third_party/licenses/)。Rust 普通依赖的包声明见 [Rust依赖许可证.tsv](third_party/Rust依赖许可证.tsv)。
