# LING Agent — Personal Agent CLI

[简体中文](README.md) | English

LING Agent is a personal AI agent that we develop. It belongs to the same category as Grok Bot, Claude Duet and Muse: an always-on agent that remembers what the user has asked of it, carries out tasks on its own once assigned, and reports back when they are done. It keeps working in the background after the chat window is closed.

Unlike those products, LING runs in the terminal:

- **Self-hosted**: it does not run on a third-party cloud computer, but on the user's own computer or server, and works directly on that machine.
- **No app interface**: conversations take place in the terminal; when away from the computer, the user can message it through WeChat, Telegram and other channels.
- **Your choice of model**: not tied to any vendor. It uses the user's own API keys and supports OpenAI, Anthropic, Gemini, DeepSeek, MiniMax, Xiaomi MiMo, Qwen, Kimi, Zhipu GLM and others.
- **Local data**: chat history, memory and files are stored only on the user's own machine.
- **Three platforms**: macOS, Windows and Linux.

This project is not related to Ant Group's Ling (Bailing) large language models.

> **Note:** the LING interface is currently available in Chinese only.

## Use cases

LING does not need anyone watching over it, so it is well suited to a spare device that stays on, such as a Mac mini, an old laptop, a NAS, a personal Linux server or a cloud server. Once it is set up, the user can message it from a phone through WeChat or Telegram and have it complete tasks on that device.

## Features

- **Conversation and memory**: chat in the terminal; past conversations are kept and can be searched.
- **Reminders and background tasks**: timed reminders; complex tasks are carried out in the background by sub-agents, which send the results back to the user. Sub-agents plan their work in steps, and LING gives brief progress updates without flooding the user.
- **Multiple messaging channels**: WeChat and Telegram, plus Feishu (Lark), DingTalk, WeCom, QQ and WhatsApp. LING guides the user through connecting each platform step by step. Results are sent back to the channel the task came from.
- **Computer Use**: sub-agents complete tasks in the background using a separate browser, without taking over the user's screen. Suited to tasks assigned remotely that need no supervision.
- **Computer Live**: when the user is at the computer, they can give instructions by voice or text and LING operates that computer on the spot, with a capsule at the top of the screen showing what it is doing and its replies. The feature is similar to OpenAI's Skydive and is built on the open-source project [FreeFall](https://github.com/walidboulanouar/freefall), tightly integrated with the personal agent: during a conversation the user can ask it to act at any time, and the conversation resumes when it is done. A "just do it" mode carries out a one-sentence request immediately and hands the computer back when finished.
- The two ways of operating the computer are chosen by situation: Computer Live when the user is at the computer, Computer Use when they are not. The user can also say explicitly which one to use.
- Also included: an MCP service, a local password vault, web search (the model's built-in search, or search services such as Bocha, Tavily and Brave), image generation, and a remote web page that can be opened in a phone browser.

## Extended use: connecting AI hardware

The full version of LING that we use internally is connected to physical AI hardware, such as a desktop AI companion. In this setup LING plays the back-end role: the hardware handles perception and movement, while LING handles thinking, memory and carrying out tasks. We see this as the real purpose of LING: bringing all kinds of AI devices and services into a single agent so that they work together.

The idea is close to the back end of Xiaozhi AI. The difference is that LING is itself a complete personal agent, with memory, background tasks, multiple messaging channels and the ability to operate a computer. Connecting hardware gives this agent a physical body.

The public version does not include the hardware integration. Because LING runs on the user's own machine and its source code is public, users can modify and extend it for their own devices. Devices and services exposed through MCP (smart home devices, for example) can be connected today. We will also gradually open up some of our own hardware, including the head module of a desktop AI device, for reference.

## Installation

1. Download the archive for your platform from the [Releases](../../releases) page:

   | Platform | File | Requirements |
   |---|---|---|
   | macOS | `ling-<version>-mac-arm64.zip` | Apple silicon (M series); Intel Macs are not supported |
   | Windows | `ling-<version>-windows-x86_64.zip` | 64-bit Windows |
   | Linux | `ling-<version>-linux-x86_64.zip` | x86_64, glibc 2.35 or later (e.g. Ubuntu 22.04+, Debian 12+, Fedora 36+) |

2. Extract the archive.
3. Double-click 「点击该文件直接安装」 ("click this file to install"). When installation finishes, open a new terminal window, type `ling` and press Enter. The first run opens a setup guide; choose a model and enter your key as prompted.

The package already contains the speech recognition model and the Python environment needed by Computer Live, so nothing else needs to be downloaded after installation. See 「使用说明.md」 (usage notes, in Chinese) in the package for details.

## Common commands

| Command | Description |
|---|---|
| `ling` | Open the chat interface. Type `/exit` or press Ctrl+D to leave it; LING keeps running in the background |
| `ling stop` | Stop LING running in the background |
| `ling channels` | Show the connection status of each messaging channel |
| `ling clean` | Factory reset: delete all data (settings, conversations, memory, files), keeping the program |
| `ling delete` | Uninstall completely: delete all data and the program |

Before running, `clean` and `delete` list what will be deleted and only proceed after you type `yes`.

## Models

LING does not include a model; it uses the user's own API keys. Currently supported:

- OpenAI (Responses API)
- Anthropic (Claude)
- Gemini
- Services compatible with the Chat Completions API, such as DeepSeek
- ChatGPT web channel: sign in with your own ChatGPT account (unofficial interface; it may be rate-limited or stop working)

Conversation, sub-agents and Computer Live can each be set to a different model.

## Data storage

All data stays on the user's own computer. We do not run any servers and do not collect any user data.

- `~/.ling`: settings, keys, conversations, memory, tasks, logs and the password vault
- `~/LingFiles`: files sent and received. Files older than 30 days are cleaned up automatically, except those in the `LongTerm` folder

Speech recognition for Computer Live runs locally; no audio is uploaded.

## Notes

- Computer Live really operates the user's computer. On first use on macOS, the terminal needs four permissions: Accessibility, Screen Recording, Input Monitoring and Microphone.
- The Linux version can be installed on servers without a desktop; the desktop libraries it needs are included in the package. Computer Live requires a desktop.
- The Windows version is not code-signed. On first run Windows may show a security warning; click "More info" and then "Run anyway".
- The interface is currently available in Chinese only.

## Developer documentation

Building from source, manual configuration, module switches and channel setup are covered in the [developer documentation](docs/开发者文档.md) (in Chinese).

## License

LING Agent is source-available under the [PolyForm Noncommercial 1.0.0](LICENSE) license; the English text of the license is authoritative.

- **Individuals and non-profit organizations**: individuals, as well as non-profit organizations such as schools, charities, research institutions and government bodies, may freely use and modify the software for non-commercial purposes without asking for permission.
- **Commercial organizations**: commercial organizations should email info@arclingcn.com describing their intended use. Once they receive our written permission, they may also use and modify the software free of charge. See [COMMERCIAL.md](COMMERCIAL.md) (in Chinese).
- **No resale**: selling LING Agent unchanged as a product is not allowed. Sharing it for free is not resale, but the license must be kept when sharing.

The contributor agreement is in [CLA.md](CLA.md) (in Chinese). Third-party components are used under [their own licenses](THIRD_PARTY.md).

This project is maintained by ARCLING. The names and logos of the project and its maintainer are not covered by the license.

## Repository history

LING Agent grew out of a personal assistant I built for my own use. Because the original development history contained personal information, we started this repository afresh from the first official release, 1.0.0, and did not keep the earlier history. Commit history from that point on is kept as normal.
