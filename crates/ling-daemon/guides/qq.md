# 接入 QQ

QQ 用 QQ 开放平台的机器人接入。

用户要做：
1. 电脑浏览器打开 QQ 开放平台 q.qq.com，用 QQ 扫码登录并完成开发者认证（个人也可以）。
2. 创建一个「QQ 机器人」。
3. 在「开发设置」里复制机器人的 App ID 和 AppSecret。
4. 机器人还没上线审核时，只能在「沙箱配置」里添加的 QQ 号私聊使用：把用户自己的 QQ 号加进沙箱的「私聊」名单。这种情况环境填 sandbox；已上线的机器人填 live。
5. 把 App ID、AppSecret 和环境（sandbox 或 live）交给 LING。

LING 自己做：用 channels（action connect，channel qq，fields.values 依次填 App ID、AppSecret、sandbox 或 live）写入配置，自动打开渠道，得到 /start 配对口令。

用户接着做：用 QQ 打开和这个机器人的私聊，把 /start 配对口令原样发过去。配对成功后 LING 会发一句测试消息。
也可以在终端运行 `ling qq login` 完成同样的配置。
