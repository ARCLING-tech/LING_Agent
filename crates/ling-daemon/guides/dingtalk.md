# 接入钉钉

钉钉用「企业内部应用 + 机器人 + Stream 模式」接入，不需要公网地址。

用户要做：
1. 电脑浏览器打开钉钉开放平台 open-dev.dingtalk.com，用自己的钉钉登录（需要是某个组织的成员；没有组织可以在钉钉里免费创建一个自己的团队）。
2. 「应用开发」里创建「企业内部应用」。
3. 在应用里添加「机器人」能力，消息接收模式选「Stream 模式」，保存。
4. 在「版本管理与发布」里发布应用。
5. 在「凭证与基础信息」里复制 Client ID（也叫 AppKey，机器人的 RobotCode 与它相同）和 Client Secret（AppSecret），交给 LING。

LING 自己做：用 channels（action connect，channel dingtalk，fields.values 依次填 Client ID、Client Secret）写入配置，自动打开渠道，得到 /start 配对口令。

用户接着做：在钉钉里搜索这个机器人，打开单聊，把 /start 配对口令原样发过去。配对成功后 LING 会发一句测试消息。
也可以在终端运行 `ling dingtalk login` 完成同样的配置。
