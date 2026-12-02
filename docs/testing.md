# 测试与开发服务端

## 分层

| 层 | 跑什么 | 需要什么 |
|---|---|---|
| 单元测试 | `nova-core` 的模型与轨道选择、各层映射函数 | 无 |
| 集成测试（mock） | `nova-provider` 用 wiremock 验证请求形状、认证头、分页、重试 | 无 |
| 集成测试（真实） | 对真实 Jellyfin 走完整流程：登录 → 媒体库 → 条目 → 资源 → 播放地址 | docker |
| 真机渲染测试 | `spikes/slint-mpv-gl` 的 Windows/GPU 用例 | GPU + 显示会话 |

启动参数只剩三个（`--debug-socket` / `-h/--help` / `-V/--version`），对应的端到端用例在
`crates/nova-app/tests/cli.rs`：`--help` 里只有这三个参数（并含数据目录与环境变量说明）、
`--version` 打印版本、以及**每个别的参数都报错 + 打印 USAGE + 非 0 退出**（`--print-view` /
`--snapshot` / `--play` / `--window-size` 等移除掉的参数逐个列在用例里）。界面能力（尺寸 / 搜索 /
自截 / 起播）不靠启动参数，由调试通道覆盖。

## 共享领域类型与语言归一化

| 用例 | 钉住什么 |
|---|---|
| `nova-provider` `tests/core_type_compat.rs::provider_reexports_are_the_core_types` | `nova_provider::{Library, Page, SortBy}` 与 `nova_core::{Library, Page, SortBy}` 是**同一个类型**（函数签名互换的编译期断言），旧公共路径不能靠重复定义“兼容” |
| `nova-provider` `tests/sort_by_legacy_import.rs` | 只 `use nova_provider::SortBy;`（不引入任何 trait）就能调固有方法 `SortBy::as_api()`，取值仍是历史 wire 值——把源码兼容钉死 |
| `core_type_compat.rs::empty_kinds_and_paged_request_keep_wire_params` | 空 `kinds` 的默认 `IncludeItemTypes=Movie,Series,Season,Episode`、`StartIndex` / `Limit`、`SortBy=DatePlayed` / `SortOrder=Ascending` 原样发出；`Page` 的 `start` / `limit` / `total` 回显不变 |
| `nova-core` `tests/language_normalization.rs` | ISO 639-2 → 639-1（`eng`/`chi`/`zho-Hant`）、大小写与区域子标签、`und`/`unknown`/`mul`/`zxx` → 未标注；`Language::new` 与旧 prefs JSON（存的是 `chi`/`zho`）保持原样，不被静默改写 |
| `nova-playback-mpv` `events::tests::mpv_language_codes_use_the_shared_normalization_rule` | mpv 的 `lang=eng` 归一成 `en` 后用 `select_audio` 能命中用户偏好的 `en`（与 provider 同一规则） |


## 添加服务器的连接失败分类（证书 vs. 连不上）

| 用例 | 钉住什么 |
|---|---|
| `nova-app` `tests/add_server_tls.rs::self_signed_certificate_is_reported_as_tls` | 真实自签名 HTTPS 服务端（`tests/data/self-signed.{crt,key}` + rustls 服务端，真握手）→ `AddServerErrorKind::Tls`，不是 `Connect`（修复前这里是 `Connect`：笼统的“连不上”）；补充说明不含密码，失败不写服务器记录 |
| `nova-app` `tests/add_server_tls.rs::refused_connection_stays_connect` | 端口没开（绑定后立即释放）→ 仍然是 `Connect`，证书分类不会误吃普通连接失败 |
| `nova-provider` `client::tests::self_signed_certificate_is_recognized_by_type` / `other_failures_are_not_reported_as_certificate_problems` | 类型判定本身：两层 `io::Error` 包着 `rustls::Error::InvalidCertificate` 能穿过（真实链形），`DecryptError` / `ConnectionRefused` 不算证书问题 |
| `nova-app` `connect::tests::certificate_failures_map_to_tls` | `ProviderError::Tls` → 「证书校验失败」那一句文案（探测与认证两条分类路径都是） |

不引入 `rcgen`：证书用 openssl 生成一次并当作 fixture 签入（`CA:FALSE` + SAN 含
`127.0.0.1`，所以失败原因正好是 `UnknownIssuer`），测试只需 `rustls` + `tokio-rustls`
（本来就在 `Cargo.lock` 里，不新增下载）；比在测试里现生成更接近“用户手上那张自签名证书”，
也不需要系统 `openssl` 二进制。

## 崩溃日志（`nova-app` `tests/crash_report.rs` + `ui.rs` 单测）

panic hook 是**进程级**的，装进测试进程会改掉 libtest 自己的 hook，所以端到端用
**同一测试二进制的子进程**（环境变量 `NOVA_CRASH_TEST_CHILD=panic` 标记，子进程里装
hook 后带哨兵 payload panic）。真机文件权限按 `unix` 断言。

| 用例 | 钉住什么 |
|---|---|
| `crash_report.rs::panic_writes_a_private_report_without_the_payload` | 真实子进程 panic → `<数据目录>/crash/` 一份报告，目录 `0700` / 文件 `0600`；报告含版本 / 时间 / 平台 / 源码位置 / `payload=string`，`thread` 只能是固定类别（`main`/`tokio`/`nova`/`other`，不是测试名）；**不含** payload 里的 URL、令牌、媒体路径，也不含数据目录路径；stderr 的原有 panic 输出照旧（旧 hook 仍被链式调用，与本地报告是两条路径） |
| `crash_report.rs::old_reports_are_pruned_to_the_retention_limit` | 预置 25 份旧报告 + 一次真 panic → 只剩最新 `MAX_REPORTS`（20）份，最旧的 6 份被删 |
| `crash_report.rs::prune_ignores_files_that_are_not_nova_reports` | 剪枝只认严格文件名：`crash-…-evil.txt` / `notes.txt` 一根不动（前后缀匹配不算） |
| `crash_report.rs::export_rebuilds_only_whitelisted_fields` | 手改文件（URL 版 `location`、合法字段后夹带额外行）整份丢弃；合法报告按白名单重建成 `===== report =====`，**不写原文件名、不照抄正文**（URL / 哨兵 / 原文件名都不在包里） |
| `crash_report.rs::export_bundles_reports_privately_and_skips_symlinks` | 两份真报告 → 一个 `0600` 导出包（含重建后的白名单字段、无 payload 哨兵）；符号链接伪装成报告不被读入；再导一次是新文件，不覆盖上一份 |
| `crash_report.rs::export_accepts_reports_from_other_panic_sources` | `location` 白名单是 `crates/…` 前缀、不是 `crash.rs`：`main.rs` / `nova-ui` 页面写的报告都能导出，降级成 `unknown` 的也能 |
| `crash_report.rs::export_reports_a_format_mismatch_when_nothing_parses` | 有候选文件但全解析不出来 → 「格式不匹配」，不是「没有本地崩溃记录」，且不留 `exports/` |
| `crash_report.rs::export_with_only_symlinks_fails` / `export_without_reports_fails_and_writes_nothing` | 没有可导出的普通文件时明确失败，不产生 `exports/` 空文件 |
| `crash_report.rs::a_symlinked_crash_directory_is_refused` | `crash/` 被换成符号链接时拒绝导出，外部目录里不多任何文件 |
| `nova-app` `crash.rs::thread_names_map_to_fixed_categories` / `file_names_must_match_the_exact_shape` / `parse_report_is_strict` / `export_errors_tell_not_found_from_permission` / `private_dir_tightens_existing_permissions` | 线程名→固定类别；文件名严格形状；解析拒绝多余行 / URL 版 location / 任意线程名；NotFound 与 PermissionDenied 文案不同；已有目录收紧后复查 `0700` |
| `nova-app` `ui.rs::settings_export_writes_a_private_bundle_and_shows_the_path` / `.._without_reports_shows_the_reason_only` | 设置页按钮走 `crash::export`：真实写盘 `0600`、状态行给完整路径；没有记录时只显示原因、不留空文件 |
| `nova-ui` `tests/settings_page.rs::enter_on_the_crash_export_row_exports_once_and_shows_the_outcome` | 焦点槽（`export_slot()` = 返回之后）、`Enter` 恰好触发一次回调；成功行显示路径、失败行显示原因 |
| `nova-ui` `viewmodel::settings::tests::export_and_credit_links_take_focus_slots_after_the_back_button` | 槽号由视图模型算：返回 → 导出 → 许可链接；内置 key 时整体前移 |

报告字段的白名单是硬约束：加字段前先确认它不是运行时拼出来的用户数据（panic 文案、
URL、凭证、媒体路径都不行），并同时改 `docs/privacy.md` 与这里的断言。导出侧同理：
**只按白名单重建**，不原样拼文件内容，也不把原文件名 / 任意 `location` 写进包。
`open_no_follow` 用 `rustix` 的 `O_NOFOLLOW`（安全 crate，本仓库不新增 `unsafe`）。

## libmpv 真机用例（`nova-playback-mpv/tests/live.rs`）

全部 `#[ignore]`，默认不跑（CI 没有 libmpv / GPU）：

> 整个测试目标是 `#![cfg(target_os = "linux")]`：GL 上下文用 `libEGL` 的 surfaceless
> 平台建（`tests/support/headless_gl.rs` 里 `dlopen("libEGL.so.1")`）。macOS 没有 EGL、
> Windows 的 EGL 是 ANGLE 的可选组件，所以 `live.rs` / `tracks.rs` / `soak.rs` 在那边
> 编译成空目标，**不会假装跑过**；两平台的验收清单与未验证项见
> `docs/playback-platforms.md`。

跨平台符号层的那部分不靠真机：哨兵过滤、缓存世代、平台入口点顺序都是 `--lib` 里的纯逻辑
用例（`ffi::wgl_failure_sentinels_are_not_callable`、`ffi::begin_proc_epoch_drops_stale_
cache_and_resolver` 等，见 `docs/playback-platforms.md` §6），Linux 上就能跑，不需要 GPU。

| 用例 | 需要 |
|---|---|
| `live_first_frame_hwdec_tracks_seek` | Jellyfin + GPU |
| `live_drop_without_close_is_clean` | Jellyfin + GPU |
| `live_hwdec_mismatch_is_reported` | Jellyfin + GPU |
| `live_reopen_after_exit_pause_starts_playing` | GPU + ffmpeg（素材现生成） |
| `live_short_clip_reports_ended_with_eof_position_and_survives_seeks` | GPU + ffmpeg（素材现生成） |
| `live_metrics_report_codecs_size_drops_and_first_frame` | GPU + ffmpeg（素材现生成；调试通道 `metrics` / `capture` 读的就是这份 `EngineMetrics`） |
| `live_polled_eof_guard_ignores_stale_true_and_still_reports_the_end` | GPU + ffmpeg（素材现生成） |
| `live_render_fills_whole_target_with_dirty_host_state` | GPU + ffmpeg（素材现生成） |
| `live_stalled_http_stream_reports_network_error_within_the_timeout` | GPU + ffmpeg（素材现生成）；起播阶段挂住的本地 HTTP 服务，最后一次新字节后约 12 秒（网络看门狗窗口）必须报 `Network` |
| `live_fast_local_stream_does_not_trip_the_network_watchdog` | GPU + ffmpeg（素材现生成）；快速本地 HTTP、缓存读满后稳定播放 32 秒，每 3 秒记一次 `metrics`，不能报 `Network` |
| `live_stream_dying_mid_playback_reports_network_error` | GPU + ffmpeg（素材现生成）；服务端全速发 1.5 MB 后挂住，先进入 `paused-for-cache`，再过约 12 秒报 `Network` |
| `live_slow_but_steady_stream_is_not_a_network_timeout` | GPU + ffmpeg（素材现生成）；限速 200 KB/s 但持续有数据，连播 20 秒不能报超时 |

```bash
# 一键准备：起服务端（首次拉镜像 + 初始化 + 建库 + 生成样片，约 1–2 分钟）、
# 导出 NOVA_JELLYFIN_*，然后跑全部 live 用例。
./scripts/jellyfin-dev.sh up        # 幂等：连续跑两次都成功；库被删了会补建并重扫
eval "$(./scripts/jellyfin-dev.sh env)"
cargo test -p nova-playback-mpv --test live -- --ignored --test-threads=1

# 单跑一条（这条不需要 Jellyfin：素材自己用 ffmpeg 生成）
WAYLAND_DISPLAY=wayland-1 XDG_RUNTIME_DIR=/run/user/1000 \
  cargo test -p nova-playback-mpv --test live -- --ignored --test-threads=1 \
  live_short_clip_reports_ended_with_eof_position_and_survives_seeks
```

**缺环境 = 失败，不是跳过**：三条 Jellyfin 用例（`live_first_frame_*` / `live_drop_*` /
`live_hwdec_*`）在没设 `NOVA_JELLYFIN_URL` 时直接 `panic!` 并提示先跑
`jellyfin-dev.sh up`，不再 `eprintln!("跳过…") + return` 把没跑的用例算进“全部通过”。
它们本来就是 `#[ignore]`，只有显式 `--ignored` 才会执行；CI 只跑 `nova-scrape` 的
`tmdb_live -- --ignored`，不跑这里，所以缺服务端不会把 CI 弄红。

**报告 live 结果必须写「执行 N / 跳过 M / 失败 K」**（后面可以附命令与
`test result:` 那一行）。`cargo test` 汇总里的 `N passed` 只数执行过的用例，
没有任何字段能区分“跑过且通过”与“跳过”，所以只写“全部通过”不算报告。按现在的策略，
正常情况下跳过是 **0**：12 条用例在环境齐备时全部执行。

`live_hwdec_mismatch_is_reported` 钉两件事（`nova-playback::hwdec_is_acceptable` 的规则：
`auto*` 只要没落回 `no` 就算成功；显式模式要求精确匹配）：请求 `auto` 时
`is_hwdec_degraded()` 必须等于 `!hwdec_is_acceptable("auto", 实际值)`（本机 `auto`→`vaapi`，
**不算**降级）；再请求一个本机
不可能生效的具体模式（按 `auto` 的实际值换厂商 API，Intel 上就是 `nvdec`），此时必须
降级且 `hwdec_notice()` 带上请求值与实际值。

### 端到端断流重连（`nova-app`）

引擎级 live 只证明“断流会报 `Network`”；产品自己的自动重连接线由
`nova-app` 的 `player::tests::reconnect_live::live_disconnect_is_recovered_by_product_auto_reconnect`
验收：真实 `MpvEngine` + `Player`/`Session`，私有本地 HTTP 服务首次只发 768 KiB 就挂住
（ring 预读有限，缓存吃完后真的等网络）→ 产品报 `Network` 并按退避自动 `open` →
恢复服务后**不手工 retry**，新请求 / 会话位置 / 渲染帧继续推进。命令、断言、实测证据与
覆盖边界见 [断流重连验收](testing/reconnect-acceptance.md)。这条与引擎级 live 是两层，
不能互相替代。

GL 上下文用 `libEGL` 的 surfaceless 平台建，音轨固定 `ao=null`（**绝不发出声音**），
所以不需要窗口；带 `NOVA_JELLYFIN_URL` 的用例仍然要串行（`--test-threads=1`，同一
`DeviceId` 再登录会吊销旧令牌）。

真实 mpv 会按时送 `eof-reached` 属性通知，所以 `live_short_clip_*` **不**能证明
“属性通知丢失时轮询兜底生效”（那个场景在真机上无法稳定复现）。轮询的语义由单测
锁住（`worker::tests::polled_eof_*` / `file_loaded_order_keeps_the_eof_position`）：
`false` 直接落地；`true` 只在**同一拍实时读**的 `time-pos` 与 `duration` 满足
`time_pos + 40ms >= duration` 时才落地（这两个值**只在 `eof-reached` 已经是 `true` 的
那一拍才读**，其余拍不采样；`poll_properties` 除 250ms 定时一拍，另在
`FileLoaded` 与 `PlaybackRestart` 各调一次）。`live_polled_eof_guard_*` 用真 mpv
钉住“不误报”那半边：片尾前 1 秒暂停、片尾后拖回中段都不许报 `Ended`，而拖到 100%
与真的播到片尾仍然要报。

## 轨道验收（`nova-playback-mpv/tests/tracks.rs`）

两项独立验收，都是 `#[ignore]`，需要 libmpv + GPU（EGL surfaceless）+ ffmpeg，
**不需要 Jellyfin、不建窗口、`ao=null` 不出声**：

- 无声双音轨：`TracksChanged` 枚举 2 条音轨 → `select_audio` 切换 → 用
  `EngineMetrics::audio_codec` 读回已选轨（两条音轨编码不同）→ 切换前后位置继续推进；
- PGS 图形字幕：`tests/support/pgs.rs` 手写最小 `.sup`（320×120 白块），封装进纯色背景的
  mkv，比较**渲染纹理的字幕区域像素**（开/关 PGS 各 38400 像素），不只验证枚举。

素材都在临时目录现造（ffmpeg 双音轨 / 仓库内 PGS 生成器），不碰用户媒体、不下载样本。
没有 ffmpeg 时用例打印“跳过”并返回（缺工具，不是通过）；ffmpeg 在但素材生成失败则直接
失败并打印命令行与 stderr。判定数字、夹具边界与本次实测结果见
[`testing/track-acceptance.md`](testing/track-acceptance.md)。

```bash
cargo test -p nova-playback-mpv --test tracks -- --ignored --test-threads=1 --nocapture
```

## 服务端外挂字幕（`PlaybackInfo` → 临时文件 → mpv）

`MediaStream.is_external` / `DeliveryUrl` 的接线分三层验证，不靠“菜单里看得到”就算过：

| 用例 | 钉住什么 |
|---|---|
| `nova-provider` `security.rs::external_subtitle_is_fetched_from_playback_info_with_auth_header` | wiremock 的 `PlaybackInfo` → 映射出外挂轨 → 同源取回；认证走 `Authorization` 头、查询串里**没有** `api_key`；`subrip` 落成 `srt` 扩展名，`Debug` 不打印正文 |
| `security.rs::external_subtitle_refuses_cross_origin_and_never_sends_the_token` | 跨源绝对地址 / 带 `user:pass@` / `file://` 全部在发请求前拒绝；另一个 MockServer 收到 **0** 个请求，错误里没有令牌或地址 |
| `security.rs::external_subtitle_does_not_follow_redirects` | 302 到另一个源时返回 `Unsupported`；目标 MockServer 收到 **0** 个请求（认证头不会跟着 `Location` 走）；3xx 响应体里的 `Message` 也不会进错误 |
| `security.rs::external_subtitle_never_relays_the_server_error_body` | 4xx 响应体里的 `Message`（回显地址 / 令牌）不会进错误；一律换成静态原因 |
| `security.rs::external_subtitle_is_bounded_in_size` | 带 `Content-Length` 的 10 MiB + 1 字节响应在读取正文前被拒绝 |
| `security.rs::external_subtitle_is_bounded_without_a_content_length` | 裸 TCP 发 11 MiB chunked 响应（无 `Content-Length`），流式读取的累积上限同样拒绝 |
| `nova-playback-mpv` `subtitles::tests::urls_are_rejected_before_touching_the_network` | 引擎层只接受本地文件；`http(s)` / `file` 都在发请求前报错，错误里没有令牌 |
| `nova-app` `player::server_subtitle::tests::writes_a_private_file_and_removes_it_on_drop` | 临时目录 `0700`、文件 `0600`；`Drop` 后文件与目录都不存在 |
| `player::server_subtitle::tests::oversized_or_empty_downloads_are_refused_before_writing` | 落盘边界也会拒绝超过 10 MiB 或空的下载（不假设所有 provider 实现守约） |
| `player::tests::stale_server_subtitle_result_is_dropped_without_replacing_the_newer_request` | 旧请求晚到不覆盖新请求，旧临时文件立刻删除 |
| `player::tests::failed_server_subtitle_keeps_the_previous_external_file_and_selection` | 取回失败恢复点击前的选择，原本能看的旧外挂文件仍存在 |
| `player::tests::selecting_embedded_or_off_cancels_and_removes_the_server_subtitle_file` | 改选内嵌轨 / 关闭时作废在飞请求并立刻删临时文件 |
| `player::tests::reset_aborts_the_pending_server_subtitle_fetch` | 换片 / 退出时 `abort` 在飞任务（不只是丢弃结果） |
| `player::tests::server_subtitle_success_selects_external_file_and_reset_removes_it` | 成功后 `SubtitleSelection::External` 指向私有文件；换片 / 退出清理路径会删文件 |
| `player::tests::server_external_selection_hides_the_engine_carrier_track` | 服务端轨选中时菜单只给服务端行打勾，隐藏引擎里的临时文件载体；本地文件选中时按引擎 `sid` 打勾，两套入口不互相冒充 |
| `nova-app` `player::tests::server_subtitle_live::live_server_external_subtitle_reaches_mpv` | 真实 mpv + ffmpeg + mock Jellyfin：`PlaybackInfo` 选定外挂轨 → provider 取回 → `0600` 文件 → `select_subtitle` 后读回 `sid=1`；退出后临时文件消失 |

真实 mpv 用例默认 `#[ignore]`（需要 libmpv、EGL、ffmpeg）：

```bash
cargo test -p nova-app --lib -- --ignored --nocapture --test-threads=1 \
  live_server_external_subtitle_reaches_mpv
```

**实测边界**：文本外挂字幕（SRT）已在本机跑通；位图外挂字幕（PGS `.sup`）走同一条下载 /
落盘 / `sub-add` 路径，但没有用真实片源做像素级验收。跨源 `DeliveryUrl` 是**拒绝**而不是
代理下载；需要跨源字幕源时应由产品明确设计，而不是把服务器令牌发过去。本地文件入口已随
`feat/rm-sub-picker` 合入（`U` / 字幕菜单「加载外挂字幕…」），与服务端外挂轨共用引擎的
本地 `sub-add` 路径；本地文件本身不经过网络。

## 2 小时播放长跑（soak）

[路线图](roadmap.md)中的两小时验收使用真实 libmpv 和 GPU 渲染：以 1 倍速连续播放至少
7200 秒墙钟时间，播放位置与渲染帧数都必须推进。以正式运行的 `verify` 返回 `PASS` 为准；
短跑只用来检查环境与判定逻辑。

它**不在** `cargo test --workspace`，也**不在**上面那条「跑全部 live 用例」的命令里：

| 层 | 怎么被挡住 |
|---|---|
| `Cargo.toml` 的 `required-features = ["soak"]` | 不开 `--features soak` 时 cargo 根本不编译 `tests/soak.rs` |
| `#[ignore]` | 带了 feature 仍要显式 `--ignored` |
| `NOVA_SOAK_MEDIA` / `NOVA_SOAK_DIR` | 缺环境直接失败并打印用法（不静默跳过、不拿短素材顶替） |
| `scripts/playback-soak.sh smoke` 默认 25s | 短跑必须单独标注，不冒充正式验收 |

```bash
# 短跑（约 70s = 25s 正跑 + 8s EOF 负向对照 + 33s 暂停负向对照），素材现生成到 mktemp 目录
scripts/playback-soak.sh smoke
# 正式验收：7300s（≥7200）+ systemd RuntimeMaxSec=7800s；返回时已确认出首帧且在推进
scripts/playback-soak.sh start
scripts/playback-soak.sh status   # 单元状态 + 最新心跳 + journal 尾
scripts/playback-soak.sh verify   # 退出码 0=PASS / 2=RUNNING / 1=FAIL
scripts/playback-soak.sh clean    # 停单元 + 只删自己那一个 run 目录（校验所有者与标记文件）
```

`CARGO_TARGET_DIR` 取环境变量（默认 `target/`）；素材、日志都在 `mktemp -d` 建的 0700
随机目录里，运行目录记在 `$XDG_STATE_HOME/nova-playback-soak/last-run`，所以 `status` /
`verify` 不需要记住路径，`clean` 也不会对用户可任设的路径做 `rm -rf`。

**素材**（编码/分辨率/帧率/帧数/md5 都写在 run 目录的 `media.txt`）：30s `testsrc` +
一个横向移动的红块 → `-c:v libx264 -preset veryfast -crf 32 -g 60 -pix_fmt yuv420p`
（640×360 @ 30fps）+ `-c:a aac -b:a 64k -ac 2`，再用
`-stream_loop 269 … -c copy -t 8100` 拼成一段 8100s 的单文件（实测 116 MB / 242 814 帧，
拼装约 2s，不重新编码）。生成时会比第 1s 与第 20s 的灰度帧 md5，不同才认为「真有运动」。
音轨固定 `ao=null`，GL 用 EGL surfaceless：**不出声、不需要显示会话**。

**判定**（纯逻辑在 `tests/support/soak_judge.rs`，由 `tests/soak_judge.rs` 在普通
`cargo test --workspace` 里跑，不需要 GPU / mpv / ffmpeg）：

| 代号 | 条件 | 依据 |
|---|---|---|
| `no_first_frame` | 20s 内没有一帧渲染进纹理 | 与 `live.rs::open_and_probe` 的首帧预算一致 |
| `engine_error` | 出现 `EngineEvent::Error` | 任何错误都不许「吞掉继续跑」 |
| `early_eof` | 预算没跑满就到了片尾 | `keep-open` 会停在片尾，只看「进程还活着」抓不到 |
| `position_stalled` | `time-pos` 30s 不涨 | 12s 是引擎网络看门狗，30s = 2.5 倍窗口 |
| `frames_stalled` | 渲染帧数 30s 不涨 | 钉住「有进程没播」（位置在走、画面没动） |
| `too_short` | 墙钟 < 7200s | 出口条件本身 |
| `rate_too_slow` / `rate_too_fast` | 位置/墙钟比不在 0.95..=1.05 | 150s 实测 0.999；区间只用来抓加速 / 虚拟时钟 |

**证据**（每个 run 目录一份，可回查）：

- `soak.log`：每分钟一行 `t=+hh:mm:ss elapsed=… pos=… rendered=… dropped=… errors=… hwdec=… codec=… size=… rate=… buffering=… rss_kb=… fds=… threads=…`
- `metrics.csv`：同一批读数的机器可读版，`verify` 校验位置与帧数**严格单调增长**
- `status.json`：原子替换的心跳（`state` / `elapsed_seconds` / `position_seconds` /
  `rendered_frames` / `dropped_frames` / `errors` / `fails` / `rss_kb` / `open_fds` /
  `threads`）；`state=running` 时 `verify` 要求心跳 180s 内更新
- 单元：`systemd-run --user --unit=nova-playback-soak-<UTC>`，`RuntimeMaxSec` 兜底，
  `journalctl --user -u <unit>` 看 stdout；`start` 只有在「首帧 + 位置 + 帧数都推进」之后
  才报 running

负向对照（`smoke` 每次都跑，证明「卡住会失败」不是纸面规则）：
`soak_negative_control_short_clip_is_rejected`（8s 素材 + 60s 预算 → 实测 8.0s 即判
`early_eof`）、`soak_negative_control_paused_playback_is_rejected`（第 3s 主动 `pause()`
→ 实测 33.1s 判 `position_stalled`）。

**覆盖边界**：不覆盖窗口 / 合成器（无窗口，EGL surfaceless 直连 render API）、音频输出
设备（`ao=null`）、真实服务器直链与断线重连（本地文件，不碰网络 / Jellyfin / 用户数据 /
凭证）、非本机硬解（`hwdec` 走平台默认，本机实测 `vaapi`）、磁盘 I/O 压力（素材在 tmpfs
上）。硬解是否生效只记录（每分钟一行的 `hwdec=` 与 `status.json` 的 `hwdec`），**不**作为
这条长跑的失败条件——硬解断言归 `live_hwdec_*` 与调试通道的 `metrics` / `capture`。

## 播放失败的错误分类（`err-526`）

状态码分类的回归全部是单测 / wiremock，不需要真机（真实 mpv 0.42 的 prefix 是实测的，
写在 `nova-playback-mpv/src/error.rs` 的 `STREAM_PREFIXES` 注释里）：

| 用例 | 钉住什么 |
|---|---|
| `nova-playback-mpv` `error::tests::ytdl_forbidden_does_not_mask_the_curl_status` | 真实日志尾部（curl 526 + ytdl_hook 的 403）→ `http_status` 是 526、分类 `Network`（修复前是 403 → `Auth`） |
| `error::tests::server_side_and_rate_limit_errors_are_retryable_network_errors` | 429 / 500 / 502 / 503 / 526 / 599 → `Network` 且 `is_retryable`；其他 4xx 仍是 `NotFound` |
| `error::tests::ytdl_only_lines_never_become_auth` | 只有 ytdl_hook 行时不当成流后端，绝不判 `Auth` |
| `error::tests::http_status_only_reads_stream_lines_and_the_number_after_the_marker` | 只看流后端 prefix、只取 `HTTP error ` 后面的三位数（同行里的大小 / 字节数不算） |
| `options::tests::ytdl_hook_is_disabled_for_direct_urls` | `ytdl=no` 在默认选项里（外挂字幕的 `sub-auto` 不受影响） |
| `worker::tests::log_tail_lines_carry_their_prefix_and_stay_redacted` | `log_tail` 行是 `[level] prefix: text` 且已脱敏 |
| `nova-provider` `retry.rs::a_526_from_playback_info_is_a_retryable_http_error_and_keeps_the_session` | wiremock：`PlaybackInfo` 回 526 → `ProviderError::Http{526}`、`is_transient`、令牌与 `AuthState` 不变 |
| `nova-app` `player::tests::a_526_from_the_stream_keeps_the_session_authorized` | 起播取直链 526 → 文案「服务器不可达」且不含「登录」，`AuthState` 仍是 `Authorized` |
| `player::tests::server_side_errors_never_ask_the_user_to_log_in_again` | 5xx / 429 的播放页文案不说「登录」；只有 `Unauthorized`（401）说重新登录 |

## 元数据补全真机用例（`nova-scrape/tests/{live,tmdb_live}.rs`）

两个文件都是 `#[ignore]`，默认不跑；离线行为全部由 `nova-scrape/tests/scrape.rs`
（wiremock）覆盖。

| 用例 | 打到谁 | 需要什么 |
|---|---|---|
| `tests/live.rs` | TVmaze、Wikidata / Wikipedia（免 key） | 网络 |
| `tests/tmdb_live.rs` | TMDB（≤3 次请求） | 环境变量 `NOVA_TMDB_LIVE_KEY`；没设置时直接返回、算通过 |

CI 的 `tmdb-live` job 只在 master 的 push 上运行，从 GitHub environment `TMDB key`
的 secret `TMDB_KEY` 取 key 填进 `NOVA_TMDB_LIVE_KEY`；PR 不跑。key 不进仓库，
测试输出先脱敏。发布包的**内置** key 走另一条通道（`NOVA_TMDB_KEY`），与 live 测试
互不相干。

**设不设 `NOVA_TMDB_KEY`，测试都必须全绿。** `build.rs` 对「未设置 / 只有空白」按
未内置处理；测试不读这个编译期变量：需要内置 key 的用例走
`Local::open_with(env, builtin)` 显式传假 key，其余用例传 `None`，
所以同一份源码在「设了假 key 的构建」里跑出来的结果与没设时一致。
`nova-app/tests/*.rs` 里的集成用例同样只用 `open_with(…, None)` 或假 key。

## 客户端刮削的应用侧接入（S3a）

`nova-app` 侧的合并 / 触发 / 清理在 `crates/nova-app/src/scrape.rs`，测试在同目录的
`scrape/tests.rs`（wiremock + 真实临时 SQLite）：

| 用例 | 钉住什么 |
|---|---|
| `merge_prefers_server_and_fills_only_gaps` | 服务端简介 / 海报优先；刮削只补空 |
| `merge_priority_movie_is_tmdb_then_wikipedia` / `merge_priority_series_is_tvmaze_then_tmdb_then_wikipedia` | 来源优先级表；没有 TMDB key 时 TMDB 行不参与 |
| `overview_prefers_chinese_across_sources` | 中文简介跨来源优先 |
| `disabled_scrape_shows_no_cached_overlay` | 关闭功能时**连已缓存的刮削内容也不显示** |
| `dismissed_items_get_no_overlay_and_no_target` | 已解除匹配的条目整条不参与 |
| `disabled_scrape_makes_zero_requests` | 关闭时 `received_requests` 为空；同一组 mock 打开后真的发请求 |
| `no_external_id_makes_zero_requests` | 没有外部 id 时零请求 |
| `failure_records_backoff_and_retries_later` | 404 → `no_match` 行、`fetched_at = 0`、退避期间不到期 |
| `stale_result_is_dropped` | 详情代次 / 路由不匹配的刮削结果丢弃（`ui::accept_detail`） |
| `nova-app` `local::settings_toggle_tests::stale_scrape_write_result_is_dropped` | 连点开关两个写库请求并发时，旧序号的 `actual` 整份丢弃，不覆盖新值 |
| `episode_stills_come_from_the_series_row` | 一次剧集请求写完整部剧的剧照；读回不发请求 |
| `purge_runs_at_startup_and_keeps_fresh_rows` | 过期 TMDB 行与**图片文件**一起删，新鲜行留着 |
| `purge_removes_images_written_by_the_image_service` | 走 `ImageService` 真实落盘路径种图，purge 后文件与索引都不在 |
| `tvmaze_failure_is_recorded_alongside_wikipedia_success` | TVmaze 404 + Wikipedia 成功时两行都落库，第二次 plan 不请求 |
| `tvmaze_backoff_stops_repeated_requests_after_total_failure` | 两来源都失败后 TVmaze 进入退避，第二次一个请求都不发 |
| `rate_limited_retry_after_extends_the_backoff` | 429 的 `Retry-After` 覆盖退避表 |
| `overview_credit_follows_the_source_that_actually_displayed` | 正文来自 TMDB 时署名 TMDB 并带 notice |
| `overlay_parses_the_episode_json_once` | 327 集 JSON 每个来源只解析一次 |
| `list_overlay_does_not_read_dismissed_flags` | 列表页不查 `scrape_dismissed`，详情页仍读 |
| `debug_json_reports_dismissed_even_when_disabled` | 关闭刮削时 `view.detail.scrape.dismissed` 如实反映 |
| `slowfill_batch_is_capped_and_deduplicated` | 慢补每轮 ≤4、同一条目不重复 |
| `disabled_scrape_orchestration_makes_zero_requests` | `scrape_enabled=false` 时按需 / 慢补 / 每日清理入口零请求 |
| `episode_json_serialization_runs_on_a_blocking_thread` | 327 集 JSON 序列化确实在 spawn_blocking 线程上 |
| `debug_override_does_not_write_prefs` | `{"cmd":"scrape"}` 只写内存，prefs 仍是关 |
| `debug_json_reports_sources_fields_and_credits` | `view.detail.scrape` 的字段与署名行 |
| `episode_numbers_walk_up_to_the_series` | 集 → 季 → 剧集的季号 / 集号解析 |

图片管线的两条不变量在 `crates/nova-app/src/images.rs` 的单测里：
`scraped_and_server_images_have_distinct_keys`（合成 URL / 缓存键 / 磁盘分桶都不同）与
`scrape_urls_never_reach_the_provider_fetcher`（两个方向都钉：`nova-scrape://` 不走
`ProviderFetcher`，所以不可能带服务器令牌；刮削海报降级后的服务端图反过来必须走它）。

**下载错误的分类**（provider 拒绝 vs 真实 2xx 空响应；以前两者都是 `EmptyBody`）：

| 用例 | 钉住什么 |
|---|---|
| `nova-app` `images::tests::a_provider_decode_failure_reaches_the_fetcher_as_a_rejection` | `ProviderFetcher` 真的把 provider 的 `Decode` 交给上层：`Err(FetchError::Rejected { kind: Decode })`，不是 `Ok(Vec::new())`（修复前这里返回空体，回归线就靠它） |
| `nova-app` `images::tests::provider_rejections_are_not_reported_as_empty_bodies` | `Decode` / `InvalidResponse` / `Server` / `Tls` / `Credentials` / `Unsupported` 各自映射到对应的 `RejectKind`，只带脱敏地址，错误文本不带服务端文本与查询串 |
| `nova-app` `images::tests::provider_failures_keep_their_status_and_retry_semantics` | 401 / 403 / 404 / 5xx / 429 保留真实状态码；`Unavailable` / `Transient` 可重试；`Rejected` 永久失败；`NoToken` 仍走“本次跳过” |
| `nova-app` `images::tests::a_rejected_fetch_is_not_an_empty_body` | 缓存层能分开：`Rejected{Decode}` → `ImageError::Fetch(FetchError::Rejected)`，真空响应 → `ImageError::EmptyBody` |
| `nova-app` `images::tests::provider_rejections_log_only_the_static_kind` | 捕获实际 `tracing` 事件：warn 只含脱敏 `endpoint` 与静态 `kind`，服务端原文 / `api_key` / 查询串都不进日志；错误文本同样只有静态文案。断言在**独立子进程**里跑（见下） |

**捕获日志的断言要独占进程（子进程里跑）**。`tracing` 的 callsite `Interest` 缓存
与全局 max level 是**进程级**状态：任何一个用例新建 / 丢弃 scoped subscriber，
`tracing-core` 都会把所有 callsite 的 interest 重算一遍。同一二进制里几百个用例
并行装卸 subscriber 时，`images::tests::provider_rejections_log_only_the_static_kind`
被实测出过「本用例的 `warn!` callsite 被缓存成 `never`」：事件在宏里就被短路，
`CaptureSubscriber::enabled` 一次都没被调用，`LevelFilter::current()` 却仍是 `TRACE`
（同一时刻新注册的 callsite 照常收到事件），断言于是报「静态分类没进日志」——
看着像生产代码把日志写丢了。规律是**单独跑必过、全量并行才偶发**（`--test-threads` 拉满
+ 多路并发复现率很高；空跑 `cargo test -p nova-app --lib` 几十次都不出）。

所以这条用例拆成两半：`…log_only_the_static_kind` 只负责用 `current_exe()` 起一个
`--exact …_in_child --ignored --test-threads=1` 的子进程，并断言子进程输出里有
`1 passed`（过滤名写错会变成「0 个用例、退出码 0」的假绿）且退出码为 0；
断言正文在 `…_in_child` 里，**一条都没放宽**（仍然要求两条 warn 真的被捕获、
日志与错误文本里没有动态内容）。子进程里只有它一个用例，没人能重算它的 callsite
interest。`--test-threads=1` 只用在那个子进程里，不是让整套门禁串行。

同理，**别靠串行跑门禁掩盖这类问题**：串行只是把窗口变窄。崩溃日志那边的 panic hook
（[上面](#崩溃日志nova-app-testscrash_reportrs--ui-rs-单测)）已经因为同一个理由用了子进程。

**没有 `Primary` 时的海报兜底**（起始层级静态选定；`Thumb` 永久失败才降到 `Backdrop`，最后是首字母）：

| 用例 | 钉住什么 |
|---|---|
| `nova-app` `images::tests::poster_without_a_primary_falls_back_to_the_server_thumb` | 无 `Primary` 有 `Thumb`：界面键仍是海报、端点换成 `Images/Thumb`、宽度 640、版本 tag 取自 `Thumb` 地址（不是 `poster_tag`） |
| `nova-app` `images::tests::poster_without_a_primary_or_thumb_falls_back_to_the_backdrop` | 只剩 `Backdrop`：用背景图（可能是父条目的）兜底，tag 取 `backdrop_tag` |
| `nova-app` `images::tests::poster_with_a_primary_is_not_replaced_by_a_fallback` | 有 `Primary` 时兜底不生效（仍是 300 宽的 `Images/Primary`） |
| `nova-app` `images::tests::poster_without_any_image_is_not_requested` | 三张都没有（或只有空串）→ 不发请求，卡片留首字母 |
| `nova-ui` `tests/poster_fallback.rs::a_wide_fallback_poster_is_center_cropped_into_the_portrait_slot` | 16:9 兜底图按 `cover` 居中裁进 5:7 海报槽：图区内 0 个红像素（`contain` / `fill` 都会露出来）、图区宽高比 5:7（无黑边） |
| `nova-app` `images::tests::a_broken_fallback_thumb_falls_back_to_the_backdrop` | `Thumb` 永久失败（404）且有 `Backdrop` → 同一个海报键改请求 `Backdrop`，不回头重试 `Thumb` |
| `nova-app` `images::tests::a_broken_thumb_and_backdrop_leave_only_the_initials` | `Thumb` 与 `Backdrop` 都 404 → 每级只请求一次，最后留首字母 |
| `nova-app` `images::tests::a_526_is_requested_once_per_backoff_window` | 可重试失败（5xx）按键退避：窗口内反复进视口只发一次，窗口过后再发一次 |
| `nova-app` `images::tests::a_refreshed_primary_replaces_the_fallback_poster` | 已显示兜底图的条目刷新后有了 `Primary` → 再进视口时改请求 `Primary` |
| `nova-app` `images::tests::a_rejected_fallback_thumb_still_falls_back_to_the_backdrop` | provider 拒绝（`FetchError::Rejected`）也是永久失败：`poster-thumb` 被拒后改请求 `poster-backdrop`，每级只试一次 |

**刮削海报的服务端兜底层级**（`ScrapedPoster` 键：第三方 → 服务端 `Thumb` → `Backdrop` → 首字母）：

| 用例 | 钉住什么 |
|---|---|
| `nova-app` `scrape::tests::a_scraped_poster_spec_carries_the_server_fallbacks` | `image_spec` 给刮削海报接上 `poster-thumb` → `poster-backdrop`，界面键不换（修复前没有下一级） |
| `nova-app` `scrape::tests::a_scraped_poster_key_without_a_row_starts_at_the_server_thumb` | 刮削行已不在（解除匹配 / 重新刮削中）时同一个键直接从服务端 `Thumb` 开始，不给出“没有请求” |
| `nova-app` `images::tests::a_broken_scraped_poster_falls_back_to_the_server_thumb` | 第三方 404 → 同一界面键改请求服务端 `Thumb`；断言降级后的 URL 换成 `nova-image://`（走带令牌的 `ProviderFetcher`） |
| `nova-app` `images::tests::a_broken_scraped_poster_and_thumb_fall_back_to_the_backdrop` | 第三方与 `Thumb` 都 404 → 降到服务端 `Backdrop`，出了图 |
| `nova-app` `images::tests::a_dead_scraped_poster_leaves_only_the_initials` | 三级都坏 → 显示首字母，且三级各只请求一次（降级记录生效） |
| `nova-app` `images::tests::the_scraped_fallback_chain_stays_on_the_provider_route` | 链上每一级都是 `nova-image://` + `ImageOrigin::Server` 且宽度 640；刮削那一级是 `Remote` |
| `nova-app` `images::tests::scrape_urls_never_reach_the_provider_fetcher` | 分流两边都钉：刮削地址不经过 provider；降级后的服务端地址反过来必须经过 provider（无会话时是 `Unavailable`） |
| `nova-app` `images::tests::the_visible_poster_source_follows_the_fallback_chain` | 调试通道的 `poster_source` 与取图顺序同口径（`primary` / `scraped` / `thumb` / `backdrop` / `none`） |
| `nova-app` `debug_data::tests::poster_source_reports_the_fallback_level` | `items` / `info` 把刮削 / `Thumb` / `Backdrop` 兜底报成对应来源（修复前一律 `none`），`has_poster` 与之一致 |

**可见窗口**（首页行 / 媒体库网格 / 详情页选集）的用例：

| 用例 | 钉住什么 |
|---|---|
| `nova-ui` `tests/image_window.rs::detail_episode_thumbnails_follow_the_visible_window` | 200 集的季打开时只请求可见行 ± 预取行的剧照，滚到底部才请求最后几集 |
| `nova-ui` `tests/image_window.rs::detail_window_follows_keyboard_focus` | 键盘 `↓` 换集后焦点那一集的剧照进入请求集合 |
| `nova-ui` `tests/image_window.rs::switching_seasons_reports_only_the_new_season_thumbnails` | 切季后请求集合整个换成新一季，旧季的不出现 |
| `nova-app` `ui::tests::opening_a_200_episode_season_requests_only_the_visible_thumbnails` | 走真实 `Shell::open_detail`：`ImageScope::Detail` 的可见集合 ≤ 12 张剧照，滚到底部后最后一集进来 |
| `nova-app` `images::tests::switching_seasons_drops_queued_thumbnails_of_the_old_season` | 切季后旧季还没开始的剧照请求一张都不下载，且「已请求」标记被解除 |
| `nova-ui` `tests/image_window.rs::off_screen_detail_reports_an_empty_window` | 离开详情页后的延迟上报是**整份空集** |
| `nova-app` `ui::tests::leaving_detail_does_not_repopulate_the_released_scope` | 同上，走真实 `Shell`：`release_images_for_page` 之后 `ImageScope::Detail` 保持空 |
| `nova-ui` `tests/image_window.rs::movie_detail_requests_poster_and_backdrop_without_thumbnails` | 电影没有集行（窗口恒空）时仍请求海报 + 背景图，且一张剧照都不请求（补覆盖） |
| `nova-ui` `tests/image_window.rs::empty_season_requests_poster_and_backdrop_without_thumbnails` | 0 集的季同上：只剩常驻键，不请求任何剧照（补覆盖） |
| `nova-ui` `tests/detail_episodes.rs::episode_rows_top_matches_the_first_row_position` | 选集面板的几何不变量：`episode-rows-top`（「内容块下沿 − 集行总高」反推）== 第一条集行的真实 y（±1px），覆盖季菜单展开 / 简介折行 / 800 宽；集行后面加 footer 或改行高即变红 |
| `nova-ui` `tests/image_window.rs::detail_window_at_a_mid_scroll_position_covers_exactly_the_visible_rows` | 滚到第 ~50 行时请求的剧照**正好**是「可见行 ± 3」那一段（按 `episode-rows-top` + `detail-scroll-y` + `detail-viewport-h` 复算后逐行对账；off-by-one 或预取行数改了都变红） |
| `nova-app` `ui::tests::session_recovery_prefetch_does_not_queue_the_whole_season` | 会话恢复重排预取时详情页只带「海报 / 背景图 + 可见窗口的剧照」 |

## 性能取舍的计时口径（库页卡片简介）

提交 `fb2b2f2` 的取舍：库页卡片简介**不另行优化**（不截断、不预渲染，卡面照原样带
简介文本）。这是个**取舍**，不是外部标准：判据是本次任务自定的 **5 ms** —— 简介相关
的成本（`card_view` 里的简介字段 + `.slint` 装配里简介那部分）低于它就不改代码，因为
可选的两条路都要付代价（截断卡面简介改视觉 / 预渲染首行多一份布局），收益抵不过
复杂度。这不是硬指标，换一批数据重新量、超过 5 ms 就该回头做。

复现命令（`#[ignore]`，默认不跑；合成副本，规模对齐真实库）：

```bash
cargo test -p nova-app --lib library_overview_timing -- --ignored --nocapture
```

口径：4546 部电影（真实「海外电影」库的条目数）、每部 ≈567 字节简介（合计 2.34 MB，
与真实库的 2.5 MB 同量级）；各量 5 次取中位数。本机 debug 构建实测：

| 项 | 中位 |
|---|---|
| `library_view` 全流程（SQLite 读 + JSON 解码 + `card_view`） | 20.5 ms |
| 其中 `card_view`（4546 张） | 1.5 ms |
| 把简介置空后的 `card_view`（差值 = 简介字段本身） | 1.24 ms（Δ 0.27 ms） |
| `App::set_library`（Slint 装配，1280×800 无头软件渲染器） | 6.2 ms |

结论：大头是 SQLite 读 + JSON 解码（≈19 ms），简介本身只有零点几 ms 到毫秒级，
所以不动代码。真机库副本（磁盘 SQLite、release 档）在提交 `fb2b2f2` 里量到
`library_view` 29 ms、`card_view` ≈0.5 ms、Slint 装配 2.8–3.9 ms，结论一致
（那次的量法未写进仓库，能复现的是上表这条命令；两个口径的**量级**一致）。

依赖方向：`nova-app` 直接依赖 `nova-scrape`（转换行结构、按目标抓）与 `reqwest`
（第三方图片的独立客户端）。`nova-storage` 仍然不依赖 `nova-scrape`。

编排入口的零请求测试用 `#[cfg(test)] Local::set_scrape_bases` 把来源地址指向 wiremock
（生产路径仍是 `BaseUrls::default`），覆盖 `Shell::open_detail` 的按需刮削、
`Shell::slowfill_visible` 与 `purge_expired_tmdb_scrape`；打开调试开关后同一个入口必须
真的打到 mock，证明「空」不是因为地址没接上。

## 设置页与顶栏锚定

| 用例 | 钉住什么 |
|---|---|
| `nova-ui` `tests/navbar_anchoring.rs::right_entrances_are_anchored_and_tabs_never_underlap` | 首页 / 库页 / 搜索页 / 设置页 × 800×600、960×600、1280×800：右侧入口完整落在窗口右缘留白内；标签视口右沿 ≤ 右侧容器左沿；设置页标签区一直延伸到 gutter（无死区） |
| `nova-ui` `tests/navbar_anchoring.rs::search_and_settings_pages_highlight_no_tab` | 首页高亮 0、库页透传 `current_tab`、搜索页 / 设置页 `current-index = -1` |
| `nova-ui` `tests/settings_page.rs::leaving_settings_by_tab_replaces_the_settings_route` | 设置页点「华语电影」后栈顶是目标库（不是 `[Home, Settings, Library]`），`settings_return` / `restore-chrome-focus` 不残留，`Esc` 回首页 |
| `nova-ui` `tests/ctrl_f_matrix.rs::ctrl_f_from_settings_replaces_the_settings_route` | 设置页 `Ctrl+F` 同样替换栈顶并清现场 |
| `nova-ui` `tests/settings_page.rs::returning_from_settings_restores_the_navbar_focus` | 返回设置前的顶栏槽位 + `nav-active` 与 `focus-layer` 门控（焦点环真的画得出来） |
| `nova-ui` `pages::app::tests::home_tab_no_op_requires_the_home_route` | `home.nav.tab.0` 的空操作豁免只认 `Route::Home`（栈为空 / 停在别的页时不豁免） |

## 设置页的 TMDB key 与来源许可（S4b）

| 用例 | 钉住什么 |
|---|---|
| `nova-app` `settings::tests::tmdb_key_round_trips_through_the_store` | key 存进密钥环（条目名 `tmdb/api-key`）、读得出来、删掉就没了 |
| `nova-app` `settings::tests::invalid_tmdb_key_is_rejected_before_writing` | 形状不合法（空串 / 长度不对 / 非十六进制）时**一个字节都不写**，错误文案不含输入 |
| `nova-app` `settings::tests::key_save_failure_keeps_previous_key_and_reports_error` | 注入的 `FailingStore` 写失败：保留旧 key、错误里没有明文、不清缓存 |
| `nova-app` `settings::tests::deleting_the_key_purges_tmdb_rows_and_images` | 删 key 清掉 TMDB 行**和**图片文件（种一行 + 一个缓存文件，两者都不在） |
| `nova-app` `settings::tests::replacing_the_key_also_purges_tmdb_rows` | 换成不同的 key 也清；重存同一个 key 不清 |
| `nova-app` `settings::tests::memory_credentials_mode_reports_not_persistent` | `NOVA_CREDENTIALS=memory` 时状态行写明「本次运行内有效」并带上 `credential_note` 原文 |
| `nova-app` `settings::tests::key_status_quotes_the_credential_note_and_speaks_in_settings_terms` | 退化时状态行 = 设置页语义（「重启后需要重新填写」）+ note 原文；不出现「重新登录」 |
| `nova-app` `settings::tests::settings_copy_never_contains_markdown_backticks` | 设置页的全部可见文案（`.slint` 字符串字面量 + 常量 + 运行期拼出来的错误）里没有反引号 / 代码块 |
| `nova-app` `ui::tests::key_task_join_failure_keeps_the_previous_key` | `spawn_blocking` 的 join 失败时保留原来的 key（`key_saved == false`，错误里没有明文） |
| `nova-app` `tests/builtin_key_shape.rs::ambiguous_shapes_are_resolved_the_same_way_on_both_sides` | 两条最易漂移的形状与 `nova_scrape::TmdbKey::parse` 同判：总长 32 的 `eyJ` + 29 位十六进制算 v4 令牌；32 位、含 `-` / `_`、不以 `eyJ` 开头的一律拒绝 |
| `nova-app` `tests/builtin_key_shape.rs::build_script_shape_matches_nova_scrape` | `build.rs` 的形状校验（`build_support/tmdb_key_shape.rs`）与 `nova_scrape::validate_tmdb_key` 对同一组输入逐条一致（含上面两条、首尾空白、31/33 位、非十六进制、`eyJ` 边界） |
| `nova-app` `ui::tests::builtin_key_build_rejects_save_and_delete` | 内置 key 构建：保存 / 删除 key 的回调直接拒绝（写序号不动、key 仍是内置值、`tmdb_rows` 不变） |
| `nova-app` `ui::tests::settings_focus_target_names_the_license_links` | `view.settings.focus.target` 对导出槽给 `settings.crash.export`、对许可链接槽给 `settings.credit.N`（越界 / 没有链接时给 `null`） |
| `nova-app` `settings::tests::debug_json_never_prints_the_key` | 调试快照里永远没有 key 明文（只有 `tmdb_key_set` / `tmdb_key_source` / `tmdb_rows` / 凭证后端口径 / 许可链接） |
| `nova-app` `settings::tests::debug_json_reports_the_builtin_key_source_without_the_key` | 内置 key 构建：快照只有 `tmdb_key_source=builtin` 与「已内置于本构建」状态行，**没有** key 本身 |
| `nova-app` `settings::tests::builtin_key_wins_and_leaves_the_user_entry_alone` | 内置 key 优先：`Local::tmdb_key()` / `ScrapeSettings.tmdb_key` 都是内置 key；密钥环里的用户条目原样留着（不读不用不删） |
| `nova-app` `settings::tests::builtin_key_does_not_purge_existing_tmdb_rows` | 内置 key 变化不 purge（已有的 TMDB 行照常统计） |
| `nova-app` `tmdb_key::tests::resolve_prefers_builtin_and_never_falls_back_to_the_user_key` | `KeySource::resolve` 的四种组合（有无内置 × 有无用户 key）；内置优先，内置为空白时算未内置 |
| `nova-app` `tmdb_key::tests::debug_never_prints_the_key` | `ResolvedKey` 的 `Debug` 不含明文 |
| `nova-app` `local::settings_toggle_tests::apply_key_result_is_rejected_for_a_builtin_key` | 内置 key 构建：`apply_key_result` 对 `Some(用户 key)` / `None` 都返回 `false`，内置 key 不变；没有内置 key 的对照仍会落地 |
| `nova-app` `local::settings_toggle_tests::open_with_takes_the_builtin_key_from_the_argument_not_the_environment` | `Local::open_with` 的内置 key 只从参数进（`None` / 假 key / 空白），不读编译期环境变量 |
| `nova-app` `tests/builtin_key_shape.rs` | `build.rs` 的形状校验与 `nova_scrape::validate_tmdb_key` 逐条同口径（同一份源码被两边 `#[path]` 包含） |
| `nova-app` `scrape::tests::builtin_key_is_the_one_sent_to_tmdb` | 内置 + 用户 key 同时存在时，wiremock 看到 TMDB 请求带的是**内置** key，用户 key 一个字节都不发 |
| `nova-app` `settings::tests::external_urls_are_limited_to_https_on_allowlisted_hosts` | 白名单：`http`、带 userinfo、`evil-themoviedb.org`、`themoviedb.org.evil.com` 全部拒绝；白名单域与其子域放行 |
| `nova-app` `settings::tests::allowlist_rejects_ip_literals_and_punycode_lookalikes` | IP 字面量（`https://1.2.3.4/`）与 `xn--` 同形域（显式 punycode / IDN 规范化）都拒绝 |
| `nova-app` `settings::tests::open_external_uses_the_injected_opener_and_skips_rejected_urls` | 注入的 opener：只记录调用、被拒的 URL 一次都不打开、opener 失败只记 warn |
| `nova-ui` `tests/settings_page.rs::arrows_walk_the_settings_rows_and_enter_activates_each` | 有 key 区时槽位 `0..4`，不存在的槽被跳过；`Enter` 各触发**恰好一次**回调 |
| `nova-ui` `tests/settings_page.rs::builtin_key_build_has_no_key_area_and_focus_reaches_the_last_credit` | 内置 key 构建：清单里没有任何 `settings.key.*` 目标、状态行是「TMDB：已内置于本构建」；槽位由 Rust 算（开关 → 返回 → 导出 → 许可链接），`↓` 走到最后一条、`Enter` 只触发那一条 opener；`state_digest` 有 `key_source=builtin` 且没有 32 位十六进制串 |
| `nova-ui` `viewmodel::settings::tests::builtin_key_drops_the_key_slots_and_keeps_the_credits_reachable` | 内置 key 时 `back_slot()=1`、`export_slot()=2`、`credits_slot()=3`，中间不经过任何 key 槽 |
| `nova-app` `ui::tests::settings_focus_target_follows_a_builtin_key_build` | 内置 key 构建的 `view.settings.focus.target`：槽 `1` 是 `settings.back`、`2` 起是 `settings.credit.N`，不会给出 key 区 id |
| `nova-ui` `tests/settings_page.rs::save_and_delete_buttons_follow_the_input_and_the_saved_key` | 「保存」只在输入非空时出现、「删除 key」只在已保存时出现（目标清单） |
| `nova-ui` `tests/settings_page.rs::enter_on_the_key_rows_saves_and_deletes_once` | `Enter` 在保存 / 删除上各只触发一个回调；保存回调本身不清空输入，成功落地后 `clear_settings_key_input` 清空、焦点回到输入槽 |
| `nova-ui` `tests/settings_page.rs::key_input_is_masked_and_clears_after_save` | 输入框打码（源码断言 `input-type: InputType.password`）、`state_digest` 只有长度指纹、保存成功后清空 |
| `nova-ui` `tests/settings_page.rs::key_input_is_kept_until_the_save_actually_succeeds` | 形状校验失败 / 写密钥环失败都保留输入内容并显示错误，只有成功才清空 |
| `nova-ui` `tests/settings_page.rs::keyboard_walks_to_the_last_license_link_and_scrolls_it_into_view` | 800×600 下从开关一路 `↓` 到**最后一条许可链接**：每一步的焦点控件都在视口里，走到底时 notice 原文完整可见，`Enter` 只触发 opener |
| `nova-ui` `tests/settings_page.rs::tmdb_logo_sits_with_the_notice_not_with_the_tvmaze_line` | TMDB logo 排在许可行之后、紧挨 notice（与 notice 的间距小于与 TVmaze 行的距离） |
| `nova-ui` `tests/settings_page.rs::credit_rows_grow_when_the_text_wraps_at_800px` | 800 宽下许可行折行时行高跟着 `preferred-height` 长（最后一行不会被裁） |
| `nova-ui` `tests/detail_scrape.rs::credit_rows_grow_when_the_text_wraps_at_800px` | 同上，详情页署名行 |
| `nova-ui` `tests/settings_page.rs::credit_links_are_registered_and_click_opens_the_url` | 每行许可链接一个 `settings.credit.N`，点击把 URL 交给上层（不打开浏览器） |
| `nova-ui` `tests/detail_scrape.rs::credits_render_one_line_each_and_only_link_the_rows_with_a_page` | 详情页只有带来源页的署名行可点（`detail.credit.N`），TMDB notice 行不可点 |
| `nova-ui` `tests/interaction_targets.rs::settings_key_and_credit_targets_are_registered` | key 区的条件目标与许可链接都登记、`TouchArea` 覆盖率不漏项 |
| `nova-app` `tests/interaction_sweep.rs::settings_page_sweep_skips_the_three_writing_targets` | 扫描跳过开关 / 保存 / 删除（写偏好、写密钥环）与许可链接（开浏览器），无 dead，扫完回设置页 |

真机上的 key 全链路（填非法 key → 假 key → 删 key 清 TMDB 行）用副本 +
`NOVA_CREDENTIALS=memory` 走两段式流程，见「真机测试用真实数据」。

## 详情页刮削纠错与署名

| 用例 | 钉住什么 |
|---|---|
| `nova-app` `ui::tests::rematch_forgets_the_scraped_image_keys_before_repasting` | 解除 / 重新匹配 / 恢复匹配**三种动作**都在重贴前 `ImageService::forget` 当前刮削图片键（`begin_window_for_test` 模拟 `started`，断言落地后清掉、再上报能重新装载） |
| `nova-app` `ui::tests::stale_scrape_action_does_not_repaste_the_detail` | `UiMessage::ScrapeAction` 的代次守卫：离开详情页后迟到的动作被丢弃（哨兵标题不被覆盖；同代次的对照组必须落地） |
| `nova-ui` `tests/detail_scrape.rs::repasting_after_rematch_keeps_focus_on_the_hero_row_and_enter_does_not_play` | 同一部剧重贴详情后焦点按逻辑目标换算（`pages::detail::rebase_focus`）：hero 行从 3 格变 1 格时焦点 clamp 回 hero 行，`Enter` 不起播（`on_play` / `on_play_episode` 两个 spy） |
| `nova-ui` `tests/detail_scrape.rs::credits_start_on_the_same_left_edge_as_the_overview` | 署名块与简介**左沿相同**（探针 `detail-overview-left` / `detail-credit-left`，署名在条件子树里由块自己上报 `absolute-position.x`） |
| `nova-ui` `tests/detail_scrape.rs::multi_version_row_keeps_the_scrape_slots_after_the_versions` | 多版本（`sources.len() > 1`）+ 两个纠错按钮的完整焦点槽：`0` 播放、`1..=n` 版本、末尾两个纠错按钮，到头不越界 |
| `nova-ui` `tests/detail_scrape.rs::arrows_reach_the_scrape_buttons_and_enter_activates_them` | `Enter` 在纠错按钮上**只发那一个回调**：play spy 为空、季菜单不展开 |

## 异步等待：轮询条件，不睡固定时长

后台任务（图片预取、`begin()` 投递 `OpenReady`）的完成时间取决于机器负载，
**不能用固定 `sleep` 或很短的超时来判定结果**：机器一忙，任务还没轮到就断言，
测试会在 CI 上偶发红灯。约定是：

- 轮询“条件成立”再断言（成功即立刻返回），上限放宽到 10 秒；超时才失败，
  失败信息写清“等的是什么条件”。例如 `images::tests::leaving_home_discards_queued_prefetch`、
  `player::tests::wait_for_open`。
- 必须验证“超时 / 慢响应”的用例（如 `timeouts_are_retried`），让客户端超时与
  服务端延迟保持悬殊倍数（1s 对 10s），别用 120ms 这种贴近调度抖动的判据。
- 断言语义不能为了稳定而放宽：原来测“排队中的预取被丢弃”，改完仍然要证明
  只有已开始的那一张发过请求，而不是“最终没报错”。
- **别用墙钟阈值断言“锁被占多久”**：`nova-storage` `tests/storage.rs` 的
  `chunked_deletes_keep_reads_responsive` 曾断言“删除期间单次读 < 500ms”，本机 20–30ms、
  CI 上 548ms 偶发红——慢盘 + 抢占会把一批 200 行的删除本身拖到几百毫秒。现在的判据是
  结构性的：一次 `delete_items` 是一个事务且整段持锁，读者只可能看到“某一批删完、下一批
  还没开始”的条目数，所以断言读者在写线程跑完之前看到 `0 < count < 4000`（不止一次），
  并且写线程每批之间等读者完整跑过一轮（`Condvar`，5 秒上限）再删下一批。写线程改成
  一次删 4000 行时中间值不可能出现，必红。

### 要等第二副作用时，轮询里也必须排空界面消息

后台任务常常“先写库、再投递 `UiMessage`”。主线程处理那条消息才会产生第二个副作用
（重贴详情、解除图片的“已请求”标记、重新调度刮削……），所以：

- 等“库里的标记 / 状态字段”变了的轮询（副作用 A）**不代表**消息已落地。之后如果还要
  等 / 断言依赖消息的副作用 B（比如 wiremock 真的收到重新刮削的请求），那个轮询的**每
  一轮**都要先 `channel_drain` 再取值（`ui::tests::drain_until_value` /
  `drain_expecting_nothing`），不能只问 wiremock 收到了几个请求。
- 反面教材：`restore_clears_the_flag_and_reschedules_the_scrape` 等完库标记
  就只轮询 mock 请求数，重新调度刮削的那条消息一直没人处理，CI 上偶发红灯。
- “零请求 / 零消息 / 没写缓存”这类负面断言只能靠时间窗证明：每轮同样先排空消息，
  再检查有没有“坏事”发生（`QUIET_WINDOW`）；能用可观察的“已处理”信号时就别用窗口。

## 播放页覆盖层：可读性与安全区几何

这两条都是**无头**回归，不需要引擎 / 服务器（起播相关项目在体检时服务器不可达，只靠测试）。
用例在 `crates/nova-ui/tests/player_overlay_geometry.rs`：

| 用例 | 钉住什么 |
|---|---|
| `center_play_icon_never_reaches_into_the_subtitle_safe_area` | 暂停态中央大播放图标与字幕安全区（`subtitle-safe-inset` 顶边）**两矩形不相交**；800×600 / 1280×720 / 1280×800 / 1600×900 四个尺寸。探针是 `AppWindow::player-center-play-top/bottom`。修复前 800×600 下下沿 344 > 安全区顶边 333.6，必红 |
| `title_row_metadata_stays_readable_on_a_bright_frame` | 亮帧（`common::bright_frame`）上标题行的副标题 `#ADADAD` 对底色的 WCAG 对比度 ≥ 4.5:1；标题留空，保证测的是元信息而不是白标题。按 `player-title-top/bottom` 裁 `take_snapshot()`，算 sRGB 相对亮度（背景取中位数、字色取最大值）。去掉 `player-title-scrim` 修正层后实测约 3.7:1，必红 |
| `subtitle_stays_readable_on_a_textured_bright_frame` | 同一行文字压在**带纹理的亮字卡**上（`common::bright_text_card`：米白底 + 2px 白条，模拟片中白字卡 / 白字幕）：副标题 `#ADADAD` 对**最坏背景像素**的对比度 ≥ 7:1（AAA；纹理底不给 AA 的余量）。最坏背景取**无字参照帧**（同一视图 / 同一帧 / 同一遮罩，只把副标题留空）整带最亮的像素，不用“剔除字形像素”——按亮度阈值剔除抗锯齿边缘会把分类阈值本身量成背景（坡度更宽 / 笔画更细时必然漏），CI 上实测恰好是字色亮度的一半（1.81:1），旧口径在本机是 24/255（7.93:1）。两帧参照测到的是 23/255、**7.99:1**，与字体 / hinting 无关。控制层隐藏（所有遮罩都不画）时同一帧整带最亮 255，对比度只剩 2.2:1，遮罩一浅就红 |
| `subtitle_scrim_fades_without_a_seam` | 标题带遮罩的淡入区**不是一条横边**：纯中灰帧（`common::solid_frame(128)`）+ 空标题，逐行取中间 60% 列的平均亮度，8 行跨度的坡度 ≤ 2.5/255，过渡区高度 15%–30% 视口高；800×600 / 1280×800 / 1920×1080 都要满足。用 8 行跨度而不是相邻行，是为了把 8-bit 合成的 ±1 四舍五入压掉（旧版单行差 4/255 里约 1–2 级是噪声）。`9c13783`（2em 淡入）实测 2.62/255、过渡区 6.7% / 9.0% / 12.0%，必红；现在 1.12 / 1.50 / 1.88，21.9% / 21.9% / 21.8% |
| `player_page_targets_are_unique_and_stay_stable` | 删掉 `player_shell.slint` 画布里的重复 `targets` / `background` 声明后，`targets` 清单逐字段不变（打印 `TARGET id x y w h`，修改前后可直接 diff）；同时钉住 id 不重复、传输行目标仍在 |

ASS `\pos` 字幕不受 `sub-pos` 影响、启动时无焦点指示，这两条是**已知限制 /
设计行为**，没有代码改动：判定依据写在 `docs/ui-architecture.md` 的「控制层」与「首页焦点模型」。

## 外挂字幕的文件选择（平台）

「加载外挂字幕…」/`U` 走系统文件对话框：Linux 是 `org.freedesktop.portal.FileChooser`
（`zbus`），macOS / Windows 是系统原生对话框（`osascript` / PowerShell）。两条实现都只把
**本地绝对路径**交给引擎，白名单后缀与失败文案一致。

**平台边界**：下面的 D-Bus 用例只在 Linux 编译与运行（`player/mod.rs` 按
`cfg(target_os = "linux")` 选择 portal 实现）；macOS / Windows 的原生对话框纯函数用例
（`player::subtitle_file::tests`，验证空输出=取消、绝对路径+后缀白名单、UTF-8 单行输出）
只在对应目标上编译。Windows 的路径规则**只接盘符绝对路径**（`C:\…` / `C:/…`），
UNC（`\\server\share`、`//server/share`）、设备/远端命名空间（`\\?\…`、`\\.\…`）、
盘符相对路径、ADS 与 DOS 设备名在 `is_file` **之前**就被拒；纯规则在
`player::local_path::tests::windows_accepts_only_drive_absolute_paths`（Linux 也能跑），
Windows 上另有“UNC 缺失文件必须回「不是字幕」而不是「文件不存在」”的用例。原生对话框的
真实交互需要 GUI 会话，本仓库**没有自动化真机用例**，也未在 Windows / macOS 上验收。

Linux portal 路径的测试分两层：

1. **纯函数**（URI→路径、后缀白名单、回执代号、请求路径、过滤器签名、错误归类）；
2. **真 D-Bus 往返，但在一条私有总线上**：用例自己写一份最小 `dbus-daemon` 配置并起进程
   （独立 socket、独立 `servicedir`，`Drop` 时杀掉），再挂一个只实现 `FileChooser.OpenFile`
   的**桩门户**。它不连用户自己的会话总线——那条路上可能真有一个门户，会弹出一个没人点的
   真对话框。`dbus-daemon` 不在的机器上这些用例打印一行原因后跳过。
   被激活的那个进程就是**测试二进制自己**（`--exact … portal_stub_service_process --ignored`）：
   总线 `fork+exec` 它，它抢下门户名再回一条回执。`daemon` 的 stdout 落文件而不是管道——
   激活出来的子进程会继承它，管道读端一关，子进程写 stdout 就 EPIPE（Rust 侧直接 panic）。
   用例之间**不共享**任何总线态：一条总线一个 `dbus-daemon`（独立 socket + 独立 `servicedir`）、
   一个令牌、一个桩子进程；桩子进程只认 `DBUS_STARTER_ADDRESS`（激活注入），**不**回退到
   `DBUS_SESSION_BUS_ADDRESS`，否则有人在真桌面上跑 `--ignored` 时它会去抢真门户的名字。
   并发隔离是实测过的：`--test-threads=96` 单跑 25 轮、外加 6 路全量并发 100+ 轮，
   这几条 D-Bus 用例零失败（同期被压出来的只有纯计时类断言）。

生产路径在测试构建里由 `Player::pick_subtitle_file` 的 `cfg!(test)` 短路，**界面测试
不会弹窗**；D-Bus 层由 `pick_with(connection, token, timeout)` 直接跑。

| 用例 | 钉住什么 |
|---|---|
| `nova-app` `player::subtitle_file::tests::file_uris_become_local_paths` | `file:///a/b.srt` → `/a/b.srt`；`file://localhost/...` 视为本机；`file://other-host/...` 拒绝 |
| `…remote_and_relative_locations_are_rejected` | `http(s)://`、`ftp://`、裸相对路径一律 `None`——**绝不把 URL 交给网络** |
| `…only_common_subtitle_extensions_are_accepted` | 白名单（`srt/ass/ssa/vtt/sub/smi/sami/ttml/dfxp/sup`），大小写不敏感，`.mp4` / 无后缀拒绝 |
| `…response_codes_map_to_outcomes` | 门户回执代号 0 → `Picked`、1 → `Cancelled`、2 及其它 → `Failed` |
| `…unusable_results_are_reported_without_leaking_paths` | 没有 URI / 远端 URI / 非字幕 / 文件不存在四种失败，**文案里不出现路径**（不记敏感信息） |
| `…request_path_follows_the_portal_naming_rule` | 请求对象路径 = `…/request/<唯一名去掉冒号、点换下划线>/<令牌>`（`:1.42` + `nova_subtitle_7` → `…/request/1_42/nova_subtitle_7`） |
| `…options_filters_use_the_portal_signature` | 过滤器签名是 `a(sa(us))`：每个通配符是 `(0u32, glob)` 结构而不是字符串（写错门户会回 `InvalidArgs`） |
| `player::tests::subtitle_file_receipts_only_apply_to_the_session_that_asked` | 接线：本地路径 → `SubtitleSelection::External` 并真的下发引擎；取消无副作用；失败只给短提示；`session_seq` 变了 / 被新一次选择取代 / 没有在飞请求的回执整条丢弃；没有会话时不弹 |
| `player::view::tests::external_subtitle_marks_the_engine_external_track` | 引擎报上来的外挂轨（`is_external`）在 `External` 选择下打勾并标「外挂文件」；选内嵌轨 / 关闭时外挂轨不打勾 |
| `…portal_success_survives_a_response_that_arrives_before_the_handle` | 私有总线 + 桩门户：回执在 `OpenFile` 返回**之前**就到了（先订阅再调用）+ 按发送者过滤 → `Picked(那个文件)`，早到信号不丢 |
| `…portal_cancel_arriving_after_the_handle_is_cancelled` | 正常时序（先 handle、回执晚一步）→ `Cancelled` |
| `…portal_silence_times_out` | 没人发回执 → 在给定超时（用例给 300ms）后返回 `Failed`，不挂住 |
| `…portal_errors_come_back_as_static_text` | 门户 `OpenFile` 报错（错误文本里带路径）→ 结局是**静态**文案 |
| `…forged_responses_from_other_senders_are_ignored` | 另一个连接往同一请求路径发伪造 `Response(0, {uris:[真字幕]})`、门户随后发"取消" → 必须是 `Cancelled`。去掉 `sender` 过滤这条立刻变红（等于让任意本机进程替用户选文件） |
| `…portal_is_activated_when_nothing_owns_the_name` | **可激活但没在跑**（桌面常态）：用例先断言门户此时没有 owner（`NameHasNoOwner`），再走完整流程——`StartServiceByName` 把测试二进制自己拉起来当桩门户，回执是它自己写的 `nova-activated-*.srt` → `Picked`。把激活那一步删掉这条立刻变红 |
| `…uninstalled_portal_fails_fast_after_activation` | **确实没装**：`servicedir` 里没有门户的 `.service`（同时放一个别的服务，断言它出现在 `ListActivatableNames` 里，证明 `servicedir` 真被读到）→ 激活回 `ServiceUnknown` → `Failed`，且有界不挂住 |
| `…broken_portal_service_still_reports_unavailable` | `.service` 在但 `Exec=/bin/false`（半装坏的环境）→ 激活失败（`Spawn.ChildExited`）→ 同样是有界失败 |
| `…error_classes_are_static_tags` | `zbus::Error` 的 `Display` 可能带路径（`IOError` / 门户自由文本 / `Connection` 的 socket 地址）：归类只能是固定短标签，日志里没有动态文本 |
| `…empty_dialog_output_is_a_cancel`（macOS / Windows） | 原生对话框成功退出但没打印路径 = 取消；`null` / 空白同义，不产生副作用 |
| `…picked_paths_are_validated_like_the_portal_path`（macOS / Windows） | 原生对话框返回的路径同样过绝对路径 + 后缀白名单 + `is_file()`；相对路径 / `.txt` / 文件不存在分别给出静态短文案 |
| `…dialog_output_uses_the_first_non_empty_utf8_line`（macOS / Windows） | 只取第一条非空 UTF-8 行（PowerShell 的 `\r\n` 也能处理），非 UTF-8 输出整条丢弃，不猜路径 |
| `player::tests::external_subtitles_only_take_local_absolute_paths` | 带 scheme 的地址（`http(s)://` / `file://`）与相对路径**不下发引擎**、给「字幕文件不存在或无法读取」——那条路会把服务器令牌写进对那个地址的请求 |
| `nova-ui` `tests/player.rs::subtitle_file_row_and_u_key_request_a_local_subtitle_file` | 点 `player.menu.subtitle.external` 与按 `U` 走**同一条**回调；菜单保持打开、不伪造提示 |
| `…subtitle_notice_reaches_the_ui_and_grows_the_menu_by_one_row` | 失败文案到达界面，菜单整块向上长一行（提示行必须算进菜单高度；漏掉就会被砍在面板外面） |
| `nova-ui` `tests/interaction_targets.rs` | `player.menu.subtitle.external` 在 `ActionRow` 的覆盖率清单里（真的注册成可点目标） |

真机（需要桌面会话 + `xdg-desktop-portal` 与 `-gtk`/`-kde` 后端之一），手动。
先确认装没装（**别看 `PATH`**，门户是总线激活的）：

```bash
ls -l /usr/lib/xdg-desktop-portal /usr/lib64/xdg-desktop-portal \
      /usr/share/dbus-1/services/org.freedesktop.portal.Desktop.service
busctl --user call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus \
      NameHasOwner s org.freedesktop.portal.Desktop          # 桌面常态是 b false
busctl --user call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus \
      StartServiceByName su org.freedesktop.portal.Desktop 0 # u 1 = 刚被激活（不弹对话框）
```

```bash
cargo run -p nova-app            # 连真实服务器，播任意条目
# 1. 按 S（或点控制条的字幕按钮）→ 点「加载外挂字幕…」，或直接按 U
# 2. 系统文件对话框出现；选一个 .srt/.ass → 菜单多一条「外挂文件」并打勾，画面出现字幕
# 3. 再点一次、在对话框里取消 → 轨道与提示都不变（无副作用）
# 4. 选一个 .mp4 / 不存在的文件 → 菜单末尾多一行「选中的文件不是字幕文件」/「字幕文件不存在或无法读取」
# 5. 在没有 portal 的机器（或停掉 xdg-desktop-portal）→ 同一行给「无法打开文件选择对话框」
```

第 4、5 步的文案由纯逻辑用例钉住，第 1、2、3 步的**协议时序**由私有总线 + 桩门户的
用例钉住。**真门户的激活已实测过一次**（见上面三条命令：真实会话总线上
`NameHasOwner` 为假 → `StartServiceByName` 返回 `u 1` → 拿得到 owner），但
**`OpenFile` → 真对话框那一段没有跑过**（这台机器上没有 `WAYLAND_DISPLAY`，也不该在
别人的桌面上弹窗）。所以第 2、3 步仍然是"未验证"。私有总线上的桩门户**不能**替代真门户的
对话框验证。

## 交互目标与"死按钮"测试

这两组测试对应一个真实事故：媒体库的「排序：最近添加 ▼」**点了没反应**——回调注册了，
实现是空的（`tracing::debug!("…阶段 3 不提供切换")`），而当时没有任何测试能发现它。
"界面能点哪些东西"是可断言的：

| 文件 | 作用 |
|---|---|
| `crates/nova-ui/tests/interaction_targets.rs` | 目标清单本身：每页非空、id 唯一、`kind` 合法、矩形非零且在窗口内；**`TouchArea` 覆盖率**（见下）；点击后确实能产出新目标（排序/版本下拉） |
| `crates/nova-app/tests/interaction_sweep.rs` | 行为：用真实 SQLite 缓存 + 无头后端，对每个目标"悬停 → 点击"，断言有足够多的目标产生状态变化，且"没反应"的目标必须出现在 `KNOWN_DEAD` 里 |
| `crates/nova-ui/tests/sweep_restore.rs` | 恢复器：快照与当前值一致时**不**重写视图模型（不重建网格 / 不清图片窗口）；首页每行的行内横向滚动在扫描后写回快照位置（否则旧坐标会点到邻卡），没被扫描点过的行也不能被整份数组写回拖回行首 |

运行：

```bash
cargo test -p nova-ui --test interaction_targets
cargo test -p nova-ui --test sweep_restore
cargo test -p nova-app --test interaction_sweep
```

### `TouchArea` 覆盖率（不留白名单漏洞）

`interaction_targets.rs` 会**扫描 `ui/**/*.slint`** 里所有 `TouchArea` 声明，逐个要求登记：

```rust
const TOUCH_AREAS: &[Case] = &[
    Case { file: "library.slint", component: "LibraryPage", entry: "sort-area",
           pages: &["library"], coverage: Coverage::Targets(&["library.sort"]) },
    Case { file: "components/add_server.slint", component: "AddServerDialog",
           entry: "<anonymous#1>", pages: &[],
           coverage: Coverage::NoTarget("面板自身的事件拦截层：没有点击行为") },
    …
];
```

- 新增 `TouchArea` 而不登记 → `touch_areas_are_classified` 失败（列出所有未登记的项）；
- `NoTarget` **必须写理由**（空理由会失败）；理由要能解释"为什么它不是可枚举控件"；
- 登记表里列了但代码里已经不存在的项也会失败（改名/删除后要同步删掉）。

### `KNOWN_DEAD` 的维护约定

`interaction_sweep.rs` 里的 `KNOWN_DEAD` 是"**点击后状态没有任何变化**且已确认可以接受"的
目标清单，每条带一行原因：

```rust
const KNOWN_DEAD: &[(&str, &str, &str)] = &[
    ("*", "library.nav.search-input", "顶栏搜索框已经聚焦时再点它：只把光标移到点击处…"),
    ("*", "dialog.address", "对话框打开时地址框已自动聚焦；再点它只是移动光标…"),
];
```

`page` 写 `"*"` 表示**条件性**目标（只在特定状态才在清单里），只豁免、不要求每次出现。

- `dead` **不是失败**：有的按钮只改局部状态（悬停态），有的是"点当前项"的空操作。
- 但测试会双向核对：**出现新的 dead → 红灯**（多半是新按钮忘了接行为），
  **清单里的项又活了 → 也红灯**（清单过时，删掉它）。
- 两类目标**不进**这份清单（扫描结果里直接带了标记，`dead()` 会跳过它们）：
  - `skipped`：`SWEEP_NEVER_CLICK` 里"故意不点"的目标（精确 id + 前缀两段）与
    `SWEEP_SKIP_ON_PLAYER_ERROR` 里"错误卡状态下不点"的目标，判据是
    [`nova_ui::SweepEntry::is_dead`]——`dialog.connect`（点了会真的发起登录）、
    `player.back`（点了会结束播放会话）、`player.retry`（错误卡上的重试会
    `end_session` + 重开会话）、`detail.scrape.unmatch` / `detail.scrape.rematch`
    （详情页刮削纠错：会**写入库**（`scrape_dismissed` / `scrape_cache`）并**发第三方
    请求**，恢复器撤不回来）、`player.menu.audio.*` / `player.menu.subtitle.*`
    （会关菜单、写轨道偏好并上报 `TrackChange`，而且菜单一关后面菜单行的坐标就
    落到画面上）；错误卡状态下还要加 `player.play-pause` / `player.center-play`
    （错误态下它们就是重试；非错误态只是播放 / 暂停，所以只能按状态判，见
    `docs/debugging.md` 的「不点击清单」）；
  - `no_op`：点了、状态也没变，但是设计如此的**预期空操作**——当前所在的库标签
    （`library.nav.tab.N`）就是这种：写死 id 的 `KNOWN_DEAD` 装不下它，改由
    `App::sweep` 识别：**按库 id**（不是 id 里的下标，标签顺序一变下标就指到别的库；
    库 id 由 targets 登记信息里的标签文字反查）比当前路由的库 id，且只在状态确实
    没变时才标。
- 加条目之前先问一句"这真的是设计如此，还是功能没写完？"——排序按钮当初
  就是"回调空实现"，它应该被修掉，而不是写进白名单。
- 真机上的完整清单用 `--debug-socket` 的 `sweep` / `dead` 命令拿（见 `docs/debugging.md`）。

## 横幅上的「重试」：刷新进行中与证书失败

「重试」是**界面层**的状态，不进 `nova_app::status::Status`：`Shell::retrying` 管横幅文案，
`Shell::refresh_in_flight`（在飞条数）管重入，`Local::refresh_generation` 管“旧结果不许盖新结果”。对应的
回归测试都在 `crates/nova-app/src/ui.rs` 的 `tests` 里，用真实的 `retry_refresh` + wiremock
（不是造一条 `Refreshed` 消息）：

| 用例 | 钉住什么 |
|---|---|
| `retrying_shows_reconnecting_and_hides_the_banner_when_it_succeeds` | 点下去**立刻**（不等后台任务）`banner.text` 含「正在重新连接」、`banner.action` 为空、`refreshing`/`retrying` 为真；刷新成功后横幅收起（`banner.visible:false`）、两个标志回 false |
| `a_failed_retry_restores_the_failure_banner_and_the_retry_button` | 服务端 500 → 横幅回到「无法刷新服务器数据」且 `banner.action` 又是「重试」，用户不用再猜该做什么 |
| `retrying_twice_only_refreshes_once` | 连点三次只发一次 `/Views` 请求：`refresh_in_flight` 挡住重入，`refresh_generation` 只 +1（用例走鼠标点击；键盘 `Enter` 走同一条 `banner-action` 回调，重入守卫一样生效，见下一节） |
| `a_stale_refresh_result_cannot_bring_the_failure_banner_back` | 旧代次的 `Refreshed`（失败）晚到，不能把已经成功、横幅已收起的界面刷回失败态 |
| `a_finished_refresh_does_not_release_a_third_one_while_another_is_running` | 两次刷新重叠、新的那次先结束：在飞计数只减一份，调试通道的第三条 `refresh` 仍被拒绝；旧的那次也结束后才放行 |
| `a_tls_failure_has_no_retry_button`（+ `status.rs` 的同名单元测试、`refresh.rs` 的 `a_tls_failure_is_tagged_…`） | `ProviderError::Tls` → `RefreshFailed { kind: Tls }` → 横幅没有「重试」，动作换成「换地址」，文案说“信任证书 / 换地址”；普通网络失败仍有「重试」 |
| `the_tls_banner_action_opens_the_add_server_dialog` | 证书横幅的「换地址」真的可点（`banner.action` 目标存在），点下去打开应用内的添加服务器对话框 |

这几条都**在修复前必红**（重试不换横幅 → 文案断言失败；没有重入守卫 → 请求数 3≠1；
没有代次守卫 → 横幅被刷回失败态；`Tls` 不分家 → 动作标签仍是非空的「重试」）。改横幅 /
刷新入口时先跑它们。真机上后台自动刷新**进行中不显示任何东西**（静默同步）：
`view.refreshing:true` 而 `view.banner.visible:false` 是进行中的正常状态；**失败照常出横幅**
（`view.banner.visible:true` + 失败文案），不会因为“是后台刷新”就静默掉。

## 横幅的键盘可达与文案宽度

| 用例 | 钉住什么 |
|---|---|
| `crates/nova-ui/tests/banner_focus.rs`：`banner_action_is_reachable_with_the_keyboard` | 媒体库页 `↑` 到顶栏、再 `↑` 到横幅（`focus_layer == "banner"`、`banner_focus == 0`），`Enter` 触发**恰好一次** `banner-action` 并退回内容层 |
| 同上：`focus_leaves_the_banner_when_the_action_swaps_it_for_a_retrying_notice` | 「重试」→「正在重新连接…」（没有按钮）后焦点退回顶栏、方向键照常工作，再 `↑` 进不了空层 |
| 同上：`focus_falls_back_to_the_navbar_when_the_banner_disappears` | 横幅整个消失时停在横幅层的焦点回顶栏，`Esc` 仍然只退一层 |
| 同上：`a_banner_without_an_action_is_not_a_focus_layer` | 没有动作按钮的横幅不占焦点层（`↑` 停在顶栏） |
| 同上：`the_banner_target_is_still_registered_for_the_debug_channel` | `targets` 里仍有 `banner.action`，点击与 `Enter` 走同一条回调 |
| 同上：`detail_page_reaches_the_banner_from_the_first_row` | 详情页没有顶栏：hero 按钮行按 `↑` 直接到横幅（`focus_layer == "banner"`），`Enter` 触发恰好一次回调并回内容层，`↓` 也直接回内容层 |
| 同上：`detail_page_has_no_banner_layer_without_an_action` | 详情页里横幅换成「正在重新连接…」（没有按钮）时焦点退回内容层（不冒出一个画不出来的顶栏），再 `↑` 进不了横幅层 |
| 同上：`the_banner_is_hidden_while_playing_and_comes_back_afterwards` | 播放页 `banner.visible == false`（文案 / 动作清空），`App::banner()` 仍非空；播放期间设新横幅也不显示；退出播放回详情页后按最新文案重新出现 |
| 同上：`hiding_the_banner_clears_the_probe_text_and_action` | `set_banner(None)` 后 `banner.text` / `banner.action` 都是空串（调试通道不会读到上一句） |
| `crates/nova-app/tests/banner_copy_fit.rs`：`every_banner_copy_fits_at_800_and_960` | **所有**会出横幅的状态（`NoServer` / `MissingToken`（含长地址、带凭证说明）/ `Expired`（短 / 长地址）/ `RefreshFailed` 的 `Retryable` 与三种证书原因）在 **800 与 960** 宽下整句画得下：用 `.slint` 的几何探针 `banner-probe-text-width`（实际分配宽）与 `banner-probe-text-preferred-width`（不换行所需宽），后者 ≤ 前者才算没被 elide |
| `crates/nova-app/src/ui.rs`：`the_view_probe_reports_the_detail_season_menu_state` | `view.detail.season_open` / `season_cursor` 读的是即时 `.slint` 属性（展开 / 移光标立刻可见），且与顶层 `detail_drop_open`（「播放版本」下拉）分开 |

这几组都**在修复前必红**：焦点用例里详情页 `↑` 不动（横幅动作不在焦点链里）、播放页仍画着横幅；
`set_banner(None)` 后 `banner.text` 仍是上一句；宽度用例里「登录已过期 / 未登录」的文案要
704px，800 宽只剩 652px；季菜单探针缺失时 `view.detail` 里根本没有 `season_open` / `season_cursor`。
`view.focus_layer == "banner"` / `view.banner_focus` 是真机上的对应探针（见 `docs/debugging.md`）。

## 取帧：视频区统计与等帧失败的错误文案

两条都是 `crates/nova-app/src/player/gl.rs` 的纯单元测试（不建窗口、不碰 mpv / 服务器）：

| 用例 | 钉住什么 |
|---|---|
| `black_video_with_white_controls_is_still_black` | 800×600 窗口 + 1920×1080 视频、视频区全黑，只在顶部箭头带 / 底部标题带 + 按钮行 / 中央暂停图标画白字：**视频区统计必须判黑**。修复前用整窗统计（均值 40.2、方差 8628），必红 |
| `video_area_with_content_looks_like_video` | 同一套几何，左右两翼有暗但有结构的画面（均值 30 / 方差 900）→ 判有画面，暗场景不会被误判成全黑 |
| `unknown_video_size_still_ignores_the_controls` | 视频尺寸未知（`metrics` 里 `width`/`height` 为 null）时退回整窗，但仍然躲开上下两带与中央一列 |
| `video_picture_rect_is_letterboxed_and_centered` / `video_sample_boxes_avoid_the_overlay_chrome` | `image-fit: contain` 的画面矩形（横屏 800×450@y75、竖屏左右黑边）与统计区域坐标（垂直中间一半、左右各 25% 宽） |
| `frame_timeout_error_explains_what_is_missing` | 超时文案包含“等不到帧回调”与离屏渲染的失败原因 |
| `crates/nova-app/src/ui.rs`：`frame_timeout_on_a_hidden_window_reports_a_clear_error` | 窗口隐藏 + 宽限期已过：`Shell::take_frame` **立刻**回 `等不到帧回调…；离屏渲染也失败：窗口已隐藏`，不拿到一帧看不见的像素、也不把 `take_snapshot is not supported …` 原文丢出来。修复前拿到的是一帧软件渲染的像素，必红 |

真机上这两项的对应探针：`metrics` 回包的 `frame.regions`（统计区域坐标）、
`frame.looks_like_video`（只看视频区）与 `metrics_error`（等帧失败时的明确错误）。

## 真机测试用真实数据

真机（Wayland 窗口 + 调试通道）验证一律用真实数据目录 `NOVA_DATA_DIR=$HOME/.local/share/nova`
与真实服务器，不用副本——副本会掩盖真实数据才有的问题（库规模、归属、凭证状态）。约束：

- 同一时刻只跑**一个**写真实目录的实例：统一用 `flock /tmp/nova-real.lock <命令>` 启动，后来者自动排队；
  用完 `{"cmd":"quit"}` 退出，只结束自己启动的进程；
- 真实目录只能用默认凭证模式；`NOVA_CREDENTIALS=memory` 会让 GUI 在没有令牌时运行，只允许用在副本上；
- 不登录、不写密钥环、不手改 `servers.auth_state`；
- 播放会向服务端提交进度：只用少数指定条目，开始前记录基线、结束后列出改动过的续播点；
  单集试播只挑**未看过、不在「继续观看」里**的集，每次只播 3–5 秒，播前记录该集的续播点与
  已看状态；第一次试播后立即核对，只要续播点或「继续观看」有变化就停止试播。
  不调用任何改写服务端观看记录的接口（标记已看 / 未看等）；
- 会改变 schema 或批量删写缓存的改动，测试前先 `sqlite3 nova.db ".backup /tmp/…"` 备份；
  断网、过期、无令牌这类破坏性场景只在副本上做（`.backup` 数据库 + 复制 `images/`）。
- **未合并分支的数据库 schema 迁移只能在副本上验证，不准迁移真实库**：迁移一旦在真实库
  上跑过，master 与其他分支（版本号更低、不认新 schema）就读不了真实库，整个工作区一起
  停摆。做法：`.backup` 出副本 → `PRAGMA user_version` 改成该分支支持的版本、按需回退
  新增列（例如 `fix/search-fold` 的 `search_key`）→ 只让分支进程用 `NOVA_DATA_DIR`
  指向副本（凭证仍用默认的）；真实库只做只读操作。

**播放验收走调试通道**（没有 `--play` / `--capture` 这类启动参数）：

> `play` 与手动点播放按钮**完全同一条路径**：会向服务端上报 `Started` / `Progress`，
> 退出时发 `Stopped`，**会改真实的续播点**。在真实目录上验收前先记一份当时的续播点
> （`{"cmd":"info","item":"<id>"}` 的 `resume_secs`），播完再记一次，确认差异是预期的
> 那一段；不想动续播点就只在副本上跑。

```bash
flock /tmp/nova-real.lock ./target/release/nova-desktop --debug-socket /tmp/nova.sock &
printf '{"cmd":"resize","width":1280,"height":800}\n' | socat - UNIX-CONNECT:/tmp/nova.sock
printf '{"cmd":"play","item":"6489"}\n'                | socat - UNIX-CONNECT:/tmp/nova.sock  # 直达起播（剧集会选一集）
printf '{"cmd":"wait","ms":3000}\n'                    | socat - UNIX-CONNECT:/tmp/nova.sock
printf '{"cmd":"view"}\n'                              | socat - UNIX-CONNECT:/tmp/nova.sock   # player.*：playing / position_ms / error
printf '{"cmd":"metrics"}\n'                           | socat - UNIX-CONNECT:/tmp/nova.sock   # 首帧 / 编码 / 丢帧 / 缓冲 / 画面
printf '{"cmd":"capture","seconds":5,"path":"/tmp/player.png"}\n' | socat - UNIX-CONNECT:/tmp/nova.sock
printf '{"cmd":"key","key":"Escape"}\n'                | socat - UNIX-CONNECT:/tmp/nova.sock
printf '{"cmd":"quit"}\n'                              | socat - UNIX-CONNECT:/tmp/nova.sock
```

判据是 `view.player`：`playing=true`、`position_ms` 在两次 `view` 之间增长、`error` 为空；
`metrics` 给出首帧耗时 / 编码 / 丢帧 / 缓冲 / 画面亮度方差；`capture` 用与原工具相同的
阈值给出 `passed` / `failures`（播到素材结尾算通过）。手动路径（`open` → `view` 确认焦点 →
`key Enter`）仍然可用，用于验证“按 Enter 起播”这条界面路径。

**设置页的 TMDB key 走两段式**（key 存取不能落进真实密钥环）：

- **A 段（真实目录 + 默认凭证 + `flock`，只读）**：进设置页，读 `view.settings` 核对
  `tmdb_key_source`（发布包是 `builtin`，开发构建没有用户 key 时是 `none`）与
  `tmdb_key_set` 反映真实情况，截一张 960 宽的设置页图确认 logo / notice / 许可行；
  **不点** key 控件与外链；内置 key 的构建里本来就没有 key 控件（清单里没有
  `settings.key.*`），状态行是「TMDB：已内置于本构建」；
- **B 段（副本 + `NOVA_CREDENTIALS=memory`）**：`.backup` 数据库 + `cp -a images`，
  在副本里种一行 `source='tmdb'` 的 `scrape_cache` 行，然后：填形状非法的 key → 报错、
  `tmdb_key_set=false`；填形状合法的**假** 32 位十六进制 key → 保存成功、
  `credentials_persistent=false`；点「删除 key」→ `tmdb_key_set=false`、`tmdb_rows=0`。
  用完删掉副本。**不使用任何真实 TMDB key。**

**内置 key 的发布构建怎么验（不碰真实 key / 不碰 `target/release`）**：

- 全量测试不设 `NOVA_TMDB_KEY`（CI 同款）：`build.rs` 按未内置处理，所有已有用例照常；
- 设假 key 再跑一遍全量测试（独立构建目录，避开没设 key 的那份缓存）：结果必须同样是
  全绿——测试不读 `NOVA_TMDB_KEY`，内置 key 只经 `Local::open_with` 的参数进；
- 用**假 key** 单独构建到独立目录：`NOVA_TMDB_KEY=0123456789abcdef0123456789abcdef
  CARGO_TARGET_DIR=target/w-bk-fake cargo build -p nova-app`。用真实数据目录 + 默认
  凭证 + `flock` 启动（只打开设置页，不点开关、不发 TMDB 请求），`view` 里应看到
  `tmdb_key_source=builtin`、清单里没有 `settings.key.*`，状态行是「TMDB：已内置于本构建」；
  截一张 960 宽的设置页图。退出后用 `strings` 确认假 key 真的在二进制里（证明注入成功，
  **不是**证明 key 正确），然后删掉这个构建目录。假的构建绝不能放进
  `target/release` 或 `dist/`。
- 形状非法值（例如 `NOVA_TMDB_KEY=badkey`）跑一次 `cargo check`：编译失败，输出是
  一条普通的 `error:`（`build.rs` 打 `cargo::error=` 后正常返回），**不能出现**
  `badkey`，也不能出现 `panicked`（build.rs 零 panic）。
  `nova-app/tests/builtin_key_shape.rs::build_script_reports_bad_shape_as_a_cargo_error`
  静态钉住这一点（源码里必须是 `cargo::error=`，且没有任何 `panic!` / `unwrap(` 等）。
- `build.sh` 只测失败路径：`env -u NOVA_TMDB_KEY packaging/appimage/build.sh` 在检查处
  退出，`.dev/` 与 `dist/` 没有新文件、也没有触发编译。**不要跑成功的打包**（会写
  `target/release`）。
- 复用二进制的 key 核对：`packaging/appimage/tests/skip_build_rejects_a_binary_without_the_key.sh`
  （CI 的 `check` job 也跑）用 `NOVA_SKIP_BUILD=1 NOVA_BIN=<临时目录里的假二进制>` 走
  「不含 key / 只含别的 key」两条失败路径：脚本在打包前 `die`、提示「先重新编译」、
  不回显 key、`.dev/` 与 `dist/` 一个文件都不多。`NOVA_BIN` 只为这个测试存在。

## 并行开发：一个任务一个分支

多个人（或多个代理）同时改代码时，每个任务独占一个 worktree，互不共享工作区：

```bash
git worktree add ../nova-wt/<任务> -b fix/<任务> master
cd ../nova-wt/<任务>
export CARGO_TARGET_DIR=$PWD/../../nova/target/w-<任务>   # 独立构建目录，避免互相锁
```

- 只在自己的 worktree 里修改、测试、提交；不推送、不动 master；
- 审查通过后合并进 master，在 master 上跑全量测试、clippy、fmt，再推送；
- **任务结束立即清理**：`git worktree remove ../nova-wt/<任务>`、`git branch -d fix/<任务>`、
  `rm -rf target/w-<任务>`，以及该任务在 `/tmp` 下留下的截图、日志、socket 与副本。
  每个构建目录动辄几十 GB，不清理会很快吃满磁盘。

## 起一个真实 Jellyfin

```bash
scripts/jellyfin-dev.sh up      # 首次拉镜像；生成样片；确保 Movies 库存在并扫描 target/testdata
scripts/jellyfin-dev.sh env     # 打印环境变量（可直接 eval）
scripts/jellyfin-dev.sh down    # 停（保留数据）
scripts/jellyfin-dev.sh reset   # 清库（下次 up 重新初始化）
```

`up` 是幂等的：每次都重新确认容器在跑、样片存在且够长、Movies 库存在且指向容器内
`/media`。库被手工删掉时 `up` 会查 `GET /Library/VirtualFolders` 发现缺失并用
`POST /Library/VirtualFolders` 补建（`refreshLibrary=true`）再等扫描出条目，所以
“连续两次 `up` 都成功”是可验证的验收项。注意两处路径口径：建库传的是**容器内**
`/media`（传宿主路径时 Jellyfin 照收但扫出 0 个条目），宿主目录是 `target/testdata`。
样片由脚本用 ffmpeg 生成一次（`testsrc_1080p60_10s.mp4`，10 秒 1080p60 + 音轨；
`live_first_frame_hwdec_tracks_seek` 要播到 2.5s 再 seek 到中点，2 秒的素材不够），
名字里带 `1080p60` 是因为 `pick_item` 按它挑条目、并要求至少一条音轨。

它做的事，以及**为什么必须按这个顺序**（踩过）：

1. 容器以当前 uid/gid 运行，否则 `.dev/` 下会出现 root 所有、宿主删不掉的配置文件。
2. `GET /Startup/User` 才会触发 `InitializeAsync()` 创建首个用户；`POST /Startup/User`
   只是给它改名设密码，没有用户时返回 **404**（Jellyfin 12 的行为，和 10.x 不同）。
3. 先 `POST /Startup/Complete` 再建用户，会导致向导关闭后所有 `/Startup/*` 变 401，只能 `reset`。
4. 就绪判断看 HTTP：`/System/Info/Public` 应答之后，`/Users` 从 503（Kestrel 还没接管）变成 401/200 才算就绪；不要看日志里的 `Startup complete`（`docker start` 后旧日志里就有，跑久了又会滚出尾部）。`scripts/jellyfin-dev.sh` 的 `wait_ready` 就是这样判断的。

## 真实集成测试的已知环境特性

- 测试素材是 ffmpeg 生成的短片，文件名会被 Jellyfin 解析成奇怪的标题（`hevc10_1080p_3s.mp4` → `hevc10`），
  且没有联网元数据源，所以 `RunTimeTicks`、`ImageTags` 可能为空。
  **provider 的映射必须把"字段缺失"当成正常输入**，不能假设服务端一定填了。
- 直链播放：`GET /Videos/{id}/stream?static=true&api_key=<token>` 支持 Range，
  实测返回 `206 / video/mp4`。注意 token 出现在 URL 里，所以这个 URL 的 `Debug` 必须脱敏。
- `POST /Items/{id}/PlaybackInfo` 返回 `PlaySessionId`、`SupportsDirectPlay`、`MediaSources`。

## Jellyfin 12.4 的 API 事实（实测，写代码前先看）

下表的实测来源：不带版本的来自 **Jellyfin 12.4**（docker，`scripts/jellyfin-dev.sh`）；
写着「实测 Emby 4.x / 4.15」的来自一台真实 **Emby 4.15** 服务器的只读请求。
两边的行为**没有**逐条交叉验证：换一套服务器前按它自己的版本重新确认。

| 事实 | 影响 |
|---|---|
| `GET /Items?Fields=MediaSources` **有效**，会带回 `MediaSources` | 列表可以直接带资源 |
| `Overview` / `ProviderIds` 也是列表默认不返回、必须显式写进 `Fields=` 的 | 不请求时全库简介 / 外部 id 为空（真机：7324 部电影里简介非空 0 条） |
| `DateCreated` 同样要显式请求（列表类端点），详情与 `/Shows/NextUp` 默认带 | 不请求时入库时间是 `null`，「最近添加」只能按标题排；格式实测 `2023-05-01T12:34:56.0000000Z`（七位小数 + `Z`，Emby / Jellyfin 一致），解析在 `mapping::parse_server_date` |
| `UserData.LastPlayedDate` 在**列表**响应里可能不给：实测 Emby 4.15 的 `/Items`（含 `Filters=IsResumable`）与 `/Items/Resume` 一律是 `null`（连看过的也一样），单条详情端点才给（**Jellyfin 未验证**） | 「继续观看」的**顺序不按它排**，按服务端 Resume 的返回顺序（`resume_rank`）；播放时间只留在 `payload` 里，不单独占列。不要拿自己的写库时间当播放时间 |
| `/Users/{id}/Items/Resume` 默认按 `DatePlayed` 倒序返回（`SortBy=DatePlayed&SortOrder=Descending` 与默认一致；`Ascending` 被忽略）。实测的是 **Emby 4.15 服务器；Jellyfin 未验证** | 顺序抄它，不自己按标题 / 本地时间重排 |
| `/Items/Resume` **不带** `Recursive=true`（或 `IncludeItemTypes`）时返回空列表，即使服务端有几十条续播（Emby 4.15 实测；Jellyfin 未验证） | 请求必须带 `Recursive=true` + `IncludeItemTypes=Movie,Episode`（与首页那一行实际展示的类型一致：只有电影与集有续播点）；实测带上后立刻返回 35 条 |
| `/Items/Resume` 支持 `EnableUserData=false` / `EnableImages=false` / 空 `Fields=`：同样 35 条续播，响应体 **278,911 → 10,847 字节**（Emby 4.15 只读实测；Jellyfin 未验证） | 只要顺序，别把 `UserData` / 图片 / `MediaSources` 拉回来（`client::resume_items` 就是这么请求的） |
| `/Items?Filters=IsResumable&SortBy=DatePlayed&SortOrder=Descending` 的顺序**不可靠**：实测 Emby 4.15 的第 9 / 10 条与逐条详情的 `LastPlayedDate` 不符（Jellyfin 未验证） | 不要用它当顺序来源；用 `/Items/Resume`（同一台机器上与详情日期逐条一致） |
| `RunTimeTicks` **不是** `ItemFields` 的合法值，加了会被静默忽略 | 列表拿不到时长；详情与 `PlaybackInfo` 才有 |
| 列表响应**不含 `ParentId`** | 条目无法在列表路径上确定父项 |
| `Limit` 数的是服务端原始记录（含 `Folder`） | 按 `Limit=5` 请求时可能只拿到 3 个可播放条目 |
| `Folder` 条目调 `PlaybackInfo` 返回 **400** | `sources()` 把 400/404 当作"没有资源" |
| `MediaSources.Container` 在不同端点取值不同（`mp4` vs `mov,mp4,m4a,...`） | 不能当扩展名用 |
| 同一 `DeviceId` 再次登录会**吊销旧令牌** | 集成测试必须串行，否则互相踢下线 |
| `/Users/{id}/Views` 带 `ChildCount` | 媒体库条目数有值 |

## 验证续播必须用长素材

Jellyfin 的 `UpdatePlayState` 对**片长不足 300 秒**的条目直接标记"已看完"并把位置清零
（见 `docs/roadmap.md` 里的三道闸门表）。用几秒的测试片验证进度回写，会得到假阴性，
并且这个"已看完"状态不会因为重新播放而自动恢复，需要 `DELETE /UserPlayedItems/{id}` 复位。

## 环境变量

`NOVA_TMDB_KEY` 不是测试用的：它只在**发布构建**里把 TMDB key 内置进二进制
（`build.sh` 强制要求），CI 不设它（`build.rs` 按未内置处理）。本地要不要设都可以：
测试一律通过 `Local::open_with(env, builtin)` 显式传 `None` / 假 key，
不读这个编译期变量，所以**设与不设都应当全绿**。TMDB 的 live 测试用另一个变量
`NOVA_TMDB_LIVE_KEY`。

真实集成测试通过环境变量找服务端。`nova-playback-mpv/tests/live.rs` 与
`nova-app/tests/jellyfin_live.rs` 都是同一口径：**缺 `NOVA_JELLYFIN_URL` 就失败**
（`require_server()` 直接 panic，提示先跑 `scripts/jellyfin-dev.sh up`，不再打印“跳过”并返回）；
`NOVA_JELLYFIN_USER` / `NOVA_JELLYFIN_PASS` 有默认值 `nova` / `nova-dev-pass`。
两边都是 `#[ignore]`，只有显式 `--ignored` 才会跑（CI 不跑，见下文「CI 策略」）。
环境变量：

```bash
export NOVA_JELLYFIN_URL=http://127.0.0.1:18096
# 另外两个可省略（默认 nova / nova-dev-pass，与 jellyfin-dev.sh 建的用户一致）
export NOVA_JELLYFIN_USER=nova
export NOVA_JELLYFIN_PASS=nova-dev-pass
```

`jellyfin_live.rs::refresh_persists_items_and_images` 断言登录 + 刷新后条目数增加、
首页出现真实标题；海报那一条**只在服务端真给了海报时**才断言文件落到 `<data>/images`，
因为 `jellyfin-dev.sh` 起的库是 `EnableInternetProviders=false` +
`EnableChapterImageExtraction=false`，样片也没有内嵌封面，Jellyfin 不会为视频抽帧生成
Primary 图（实测 `ImageTags` 是空对象、`Chapters` 为空）。这个环境下打一行说明，不判失败。

## 平台适配（Windows / macOS）的测试边界

应用层（`nova-app` / `nova-ui` / `nova-secrets`）的平台分支**只在 Linux 上验证过**，
Windows / macOS 目标没有 CI 运行器。可自动验证的部分与验证方式：

| 项 | 用例 | 说明 |
|---|---|---|
| 数据目录规则 | `nova-app::env::tests::data_dir_follows_xdg_rules_like_the_cli` / `…macos_uses_application_support` / `…windows_uses_local_appdata` | 平台是 `DataDirEnv` 的显式字段，三个平台都能在 Linux 上跑；Windows 不会拿 `HOME` 当候选 |
| 图形后端版本锚点 | `nova-app::ui::tests::desktop_opengl_requirement_is_3_2_and_linux_is_a_noop` | 固定 Windows / macOS 启动要求的桌面 GL 版本（Slint 1.19 `BackendSelector::require_opengl_with_version`）；Linux 启动路径是 no-op。真实 GL 3.2 上下文与窗口创建需要 Windows / macOS 真机，**未验收** |
| Windows 调试通道 | `nova-app::debug::tests::windows_debug_endpoint_is_explicitly_unsupported`（Windows） | `serve` 显式返回失败且不写端口/令牌文件；GUI 不受影响。Linux 上不编译该用例，`serve` 的 Unix 分支由 socket 权限用例覆盖 |
| Unix 调试 socket 权限 | `…the_debug_socket_is_private_to_the_user` | `cfg(unix)`，Linux / macOS 都适用 |
| Windows 本地路径规则 | `player::local_path::tests::windows_accepts_only_drive_absolute_paths` / `…windows_local_absolute_rejects_unc_and_devices`（Windows） | 纯字符串规则在 Linux 上跑；拒绝 UNC / `\\?\` / `\\.\` / ADS / DOS 设备名，盘符相对也拒 |
| Windows 重解析点判定 | `nova-app::fs_guard::tests::only_the_reparse_attribute_bit_is_treated_as_reparse` | 只认 `FILE_ATTRIBUTE_REPARSE_POINT`；crash 读取用 `FILE_FLAG_OPEN_REPARSE_POINT` 打开后再复查，临时目录/文件同样复查，失败即关闭 |
| 原生字幕对话框 | `player::subtitle_file::tests::{empty_dialog_output_is_a_cancel,picked_paths_are_validated_like_the_portal_path,dialog_output_uses_the_first_non_empty_utf8_line}` + Windows 的 `…windows_unc_and_device_paths_are_rejected_before_filesystem_access` | 只在 macOS / Windows 目标编译；真实弹窗需要 GUI 会话，**没有自动化用例** |
| 凭证后端 | `nova-secrets` 的 `available_keyring_roundtrip`（`#[ignore]`） | 需要解锁的 Keychain / Credential Manager / Secret Service；普通单测只验证对象安全与构造 |

Windows / macOS 的播放链路（libmpv、D3D11 / VideoToolbox、原生运行器）不在本表的范围内，
需要对应的原生 runner 与真机环境；没有记录之前不要把这两个平台算作已验证。

## CI 策略

CI 只跑不依赖外部服务的测试（单元 + wiremock）。真实 Jellyfin 测试在本地或专门的 pipeline 里跑，
避免 CI 因为拉镜像、端口、扫描时序而随机红。Windows / macOS 目标目前**没有 CI 作业**。
