# `testkit` 测试插件界面夹具

集成测试将不同测试角色组装为临时插件目录时，会将此处同名的 `.slint` 文件复制为插件内的 `ui/main.slint`：

- `ticker.slint`：每 100 ms 递增一次 `seq` 属性的定时更新角色。
- `form.slint`：包含输入框、按钮、1000 行列表及多类型属性的综合表单角色（同时用于 `badmsg ui`、`stale ui`、`flood`）。
- `badui.slint`：包含语法错误的界面文件，用于测试报错展示与修复后热重载。
- `asker.slint`：用于测试确认框、通知条与边角点击交互，结果写回 `last` 属性。
- `longset.slint`：用于测试超大文本属性写入上限、错误态回传与基础交互。
