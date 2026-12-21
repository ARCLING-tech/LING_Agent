# 接入 WhatsApp

WhatsApp 走 Meta 官方的 WhatsApp Business 平台，步骤是几个平台里最多的，而且 Meta 需要把消息推送到一个公网 HTTPS 地址，用户得自己有一个能转发到这台电脑的 HTTPS 域名。先确认用户有这个条件再继续。

用户要做：
1. 打开 developers.facebook.com，创建一个应用，类型选「商务」，添加「WhatsApp」产品。
2. 在 WhatsApp「API 设置」里拿到 Phone Number ID 和访问令牌（长期使用请生成系统用户的永久令牌）。
3. 在应用「设置 → 基本」里复制 App Secret。
4. 自己想一串随机字符作为 Webhook 验证口令（Verify Token）。
5. 把这四项交给 LING。
6. 在 WhatsApp「配置」里把 Webhook 回调地址设为自己的 HTTPS 域名，这个域名要转发到这台电脑的 127.0.0.1:47829/whatsapp；验证口令填第 4 步那串；订阅 messages 字段。

LING 自己做：用 channels（action connect，channel whatsapp，fields.values 依次填 Phone Number ID、访问令牌、App Secret、Verify Token）写入配置，自动打开渠道，得到 /start 配对口令。

用户接着做：用本人的 WhatsApp 给这个商务号码发 /start 配对口令。配对成功后 LING 会发一句测试消息。
也可以在终端运行 `ling whatsapp login` 完成同样的配置。
