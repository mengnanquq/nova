# 隐私与网络行为

本文对照当前源码列出 Nova 在运行时会向外/向本地发送什么、存什么、不做什么。
不是抓包结论，所有条目都附源码位置，读者可自行复核。

## 结论先说

- **没有账号体系、没有遥测、没有自动更新**。代码里没有遥测或 updater 相关实现。
- 默认不发任何第三方请求；客户端刮削默认关闭（`crates/nova-core/src/prefs.rs:67,92`）。
- 所有出网只发生在：连接你自己的媒体服务器、你主动开启刮削、你点击外部链接。
- 密钥只进系统密钥环，不在 SQLite / 日志里。

## 运行期默认行为（不需用户操作）

- 日志只写 `stderr`，默认级别 `warn`（`crates/nova-app/src/logging.rs:28,40-49`）；`NOVA_LOG` 可调，不会落盘。
- 本地数据目录 `~/.local/share/nova`（`NOVA_DATA_DIR` 可改）；删除只丢缓存（README）。
- 图片缓存落盘在数据目录下（`crates/nova-images/src/cache.rs:257-280`）。
- 进度补发队列落盘在数据目录下（`crates/nova-playback/src/progress.rs:1545-1569`）。

## 用户主动触发的网络

### 连接媒体服务器

- 服务器地址由用户填写；出网目标仅该地址（`crates/nova-provider/src/client.rs:103,121,225`）。
- 请求带 `User-Agent: Nova/<version>`（`crates/nova-provider/src/client.rs:1381`）。
- HTTPS 始终校验证书，无跳过选项（`crates/nova-provider/src/client.rs:1379-1384`）。
- 播放进度按用户设置的间隔（默认 10s，最小 5s）上报到该服务器
  （`crates/nova-core/src/prefs.rs:64,133`）；失败落盘、恢复后补发。

### 客户端刮削（默认关）

- 开关：`prefs.scrape_enabled`，默认 `false`（`crates/nova-core/src/prefs.rs:92`）。
- 关闭时：不发请求、不显示已缓存内容（`crates/nova-app/src/scrape.rs:1-40`）。
- 开启后，只把条目的外部 id（TMDB/IMDb/TVDB id）发给第三方；不发片名、简介、服务器地址、令牌、观看记录（README + `crates/nova-app/src/scrape.rs`）。
- 第三方来源与默认地址：
  - TVmaze `https://api.tvmaze.com`（`crates/nova-scrape/src/config.rs:17,34`）
  - Wikidata `https://www.wikidata.org`（`...:19,35`）
  - Wikipedia `https://zh.wikipedia.org` / `https://en.wikipedia.org`（`...:21-23,36-37`）
  - TMDB `https://api.themoviedb.org/3`（`...:25`），仅在有 key 时参与（`crates/nova-app/src/scrape.rs:74-80`）。
- 图片会下载到本地缓存；TMDB 条款下缓存最长 180 天（`crates/nova-app/src/scrape.rs:52`）。
- 来源优先级见 `crates/nova-app/src/scrape.rs` 的 `priority`。

### 外部链接（浏览器）

- 仅 `xdg-open` 打开白名单域的 https 链接（`crates/nova-app/src/settings.rs:39-45,238-245`）：
  `themoviedb.org`、`tvmaze.com`、`wikidata.org`、`wikipedia.org`、`creativecommons.org`。
- 拒绝 http、userinfo、非白名单域、IP 字面量、punycode 同形域（`crates/nova-app/src/settings.rs:224-228`）。

## 凭证与密钥

- 访问令牌与 TMDB API Key 存进系统密钥环（Secret Service），SQLite 只记键名
  （`crates/nova-secrets/src/lib.rs:13,166-201`；`crates/nova-app/src/settings.rs:13`）。
- TMDB key 条目名 `tmdb/api-key`（`crates/nova-app/src/settings.rs:23`）。
- `NOVA_CREDENTIALS=memory` 时凭证只在本次运行内有效（`crates/nova-app/src/settings.rs:920-935`）。
- 密钥不写日志；调试快照只记录 `tmdb_key_set` / `tmdb_key_source`（README 测试说明）。

## 调试通道

- `--debug-socket <path>` 仅本地 Unix socket，不监听网络，无鉴权/加密，仅开发用
  （`crates/nova-app/src/debug.rs:1-30`；`crates/nova-app/src/args.rs:21,59`）。
- 默认不开启。

## 未实现 / 不做的

- 无遥测、无崩溃上报、无自动更新（代码检索无相关实现）。
- 清缓存不会清密钥环；密钥环条目需在设置页删除或卸载应用时处理。

## 注意

- 服务器图片与播放地址指向的主机由用户配置的服务器决定，Nova 不控制这些主机。
- 本说明以源码为准；若发现不一致请以源码为准并提 issue。