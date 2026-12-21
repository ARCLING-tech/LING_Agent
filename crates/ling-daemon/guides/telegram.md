# 接入 Telegram

Telegram 要先创建一个属于用户自己的机器人，拿到它的 Token，再和它配对。整个过程约 3 分钟。

用户要做（在 Telegram 里）：
1. 搜索 @BotFather（带蓝色认证标记的官方账号），点开，发送 /newbot。
2. 按提示给机器人起一个显示名（随意，比如「我的 LING」）。
3. 再起一个用户名，必须以 bot 结尾，且没人用过（比如 my_ling_2026_bot）。
4. BotFather 会回一段话，里面有一行形如 123456789:AAH... 的 Token。把这一整行复制给 LING。
   Token 相当于这个机器人的密码，只发给 LING，不要发到群里或公开的地方。

LING 自己做：用 channels（action connect，channel telegram，fields.token 填 Token）写入配置，自动打开 Telegram 渠道，然后得到一行 /start 配对口令。

用户接着做：
5. 在 Telegram 里点 BotFather 回复中的机器人链接（t.me/机器人用户名），打开和机器人的私聊。
6. 把 LING 给的那一行 /start xxxx 原样发给机器人。

配对成功后 LING 会收到通知，再往 Telegram 发一句测试消息。只有配对的这个本人私聊能指挥 LING，别人给机器人发消息不会被处理。

换绑：换一个机器人就重新走一遍，把新 Token 交给 LING；同一个机器人换人，需要重新配对。
也可以在终端运行 `ling telegram login` 完成同样的配置。
配对迟迟不成功、发了 /start 没有反应时，先用 `ling telegram status` 或 channels status 看状态；常见原因是这台电脑连不上 Telegram 的服务。
