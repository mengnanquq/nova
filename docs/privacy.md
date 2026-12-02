# Nova 会发送和保存哪些数据？

Nova 不要求注册 Nova 账号，也不向项目方发送使用统计或崩溃报告。下面说明桌面客户端的运行行为，不包括系统包管理器、浏览器或媒体服务器自己的日志和更新检查。说明依据是源码核对，不是对所有部署的网络抓包。

## 哪些操作会联网？

| 场景 | 接收方与数据 |
|---|---|
| 连接、浏览媒体库 | 你配置的 Emby / Jellyfin 服务器接收登录请求，以及之后带访问令牌的库、条目、图片等请求。有已保存的服务器时，后台刷新也会联网，不需要再次点击登录。 |
| 播放与续播 | Nova 请求播放资源，向媒体服务器上报正在播放的条目、位置及停止状态。网络失败时部分上报会在本机排队，恢复后重试。播放和图片的实际网络目标还取决于资源地址与重定向。 |
| 客户端元数据补全（默认关闭） | 开启后，Nova 根据条目的外部 ID 到 TVmaze、Wikidata / Wikipedia 或 TMDB 查缺失内容，不拿你的媒体库片名做模糊搜索。后续请求可能使用来源返回的百科页面标题、图片路径等；图片由相应图床或 CDN 提供。第三方能看到连接的 IP 和所请求的内容，但 Nova 不把媒体服务器的登录凭证或播放进度附给刮削服务。 |
| 点击来源或许可链接 | Nova 只把允许域名下的 HTTPS 链接交给系统浏览器。网页随后发出哪些请求，由浏览器和网站决定。 |

如果不想向元数据来源发起新查询，在设置中关闭「客户端刮削」。关闭后不显示已有的补全内容，但不会因此删除缓存，也不影响媒体服务器同步或播放上报。

## 崩溃日志（只在本机，可自己导出）

Nova 不是崩溃上报服务的一部分：**不上传、不自动发送**任何崩溃信息。

- Rust panic 时，`nova-app` 的 panic hook 在数据目录的 `crash/` 下写一份报告（Unix 目录 `0700` /
  文件 `0600`，目录收不到 `0700` 就拒绝写；Windows 依赖 `%LOCALAPPDATA%` 的用户目录 ACL。
  最多保留 20 份，旧的先删）。报告只有**白名单
  字段**：格式版本、应用版本、UTC 时间、操作系统与架构、**线程类别**（固定为 `main` /
  `tokio` / `nova` / `other`，不是线程名）、panic payload 的**类型**（`string` / `other`）、
  源码位置（编译期常量，`crates/…` 相对路径；形不成这个形状就记 `unknown`）。
- 报告**不记录** panic 的动态文案、URL、访问令牌、TMDB key、媒体路径、数据目录路径或用户名。
  不联网、不写 `nova.db`、不改任何设置。
- 设置页「隐私」一行的「导出崩溃日志」把报告**按白名单重建**成一个文件写到
  `<数据目录>/crash/exports/nova-crash-<UTC>-<pid>-<序号>.txt`（Unix `0600`；Windows 依赖目录 ACL。最多 10 份），成功后页面上
  显示**完整路径**。是否把它附给维护者由你决定；Nova 不会替你发出去。导出只认本程序的
  严格文件名与固定字段（手改过 / 不是本程序写的文件整份丢弃，原文件名与正文其他内容都不写进
  导出包），只读普通文件、不跟随符号链接 / 重解析点、不覆盖已有文件；目录不是 `0700` 时先收紧，
  收不到就拒绝导出。没有报告与没有权限是两句不同的提示，不会把权限问题说成"没有记录"。
- **原生崩溃抓不到**：`SIGSEGV` / `SIGBUS` / `SIGKILL`（例如 libmpv / GL 驱动里炸掉、被
  OOM killer 或 `kill -9` 杀掉）不经过 Rust 运行时，panic hook 不会执行，所以没有报告。
  Windows 上的访问冲突 / 进程被终止同样是原生崩溃，也不产生报告。这类
  现场归操作系统的 core dump 管（发行版常见的 `systemd-coredump` + `coredumpctl`，或内核
  `kernel.core_pattern`），Nova 不读取、不上传、也不会替你打开 core 文件：core 是整段进程
  内存，可能包含令牌与媒体路径。需要时请按发行版文档自行处理（例如
  `coredumpctl list nova-desktop` / `coredumpctl info`），并注意其中的隐私内容。

## 哪些数据留在设备上？

- **数据目录**由 `NOVA_DATA_DIR` 指定；未指定时按平台取：Linux/BSD 用 `$XDG_DATA_HOME/nova`，再回退到 `~/.local/share/nova`；macOS 用 `~/Library/Application Support/nova`（显式设置 `XDG_DATA_HOME` 时优先）；Windows 用 `%LOCALAPPDATA%\nova`，再回退到 `%USERPROFILE%\AppData\Local\nova` 与 `%APPDATA%\nova`。`nova.db` 保存服务器记录、媒体索引、偏好及本地列表，`images/` 保存图片，`pending-progress.json` 用于待补发的进度。删除整个目录不是只清海报：本地设置、列表和尚未送达的进度也会丢失。已经上报到服务器的数据不因此删除。
- **登录凭证**与媒体索引分开。密码不写入应用数据库；持久化的媒体服务器访问令牌和用户填写的 TMDB key 使用操作系统凭证存储（Linux Secret Service、macOS Keychain、Windows Credential Manager）。密钥环不可用时退回内存；`NOVA_CREDENTIALS=memory` 可显式使用内存。启动时的可用性探测只读（`NoEntry` 也算后端可用），不会往用户的密钥环里写探针口令。删除数据目录不等于删除系统密钥环中的条目。
- **服务端外挂字幕**：只在内存里经 provider 用认证头向**当前服务器同源**地址取回，不跟随重定向；字节落成系统临时目录里的私有子目录 / 文件（Unix `0700` / `0600`；Windows 用 `%TEMP%` 下的用户私有目录与文件 ACL），只有本地路径交给 mpv。换片、退出播放页、改选内嵌轨或切服时删除；不会写进 `nova.db`、日志或图片缓存。
- **发布包的 TMDB key** 是随程序分发的共享读取凭证，可从二进制提取，不是用户自己的密钥。有内置 key 时不会为此读取用户的 TMDB 密钥环条目；有 key 不会自动打开刮削。
- **日志与调试**：Nova 默认以 `warn` 级别写标准错误，不自动上传日志；终端重定向或系统日志服务可能保留输出。调试通道默认关闭，只有传入 `--debug-socket <path>` 才在 Linux / macOS 创建权限为 `0600` 的本地 Unix socket；Windows 暂不提供调试通道（未验证本地命名管道的当前用户访问控制），传入该参数只打一条 `warn` 并继续运行 GUI，不监听、不写令牌文件。能连接 Unix socket 的同一系统用户进程可以查询媒体信息、触发播放甚至请求窗口截图；不要把它转发给不受信任的程序。

## 核对入口

- [本地数据与凭证后端](../crates/nova-app/src/env.rs)、[数据库与图片缓存](../crates/nova-app/src/local.rs)、[进度上报与补发](../crates/nova-app/src/player/sink.rs)
- [默认偏好](../crates/nova-core/src/prefs.rs)、[元数据来源](../crates/nova-scrape/src/config.rs)、[百科查询](../crates/nova-scrape/src/wikimedia.rs)、[元数据补全与开关](../crates/nova-app/src/scrape.rs)
- [外部链接与密钥设置](../crates/nova-app/src/settings.rs)、[日志输出](../crates/nova-app/src/logging.rs)、[崩溃报告与本地导出](../crates/nova-app/src/crash.rs)、[调试通道及可执行命令](debugging.md)
