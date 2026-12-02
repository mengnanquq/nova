# 真实断流 → 自动重连 → 继续出帧（端到端验收）

这条验收补的是阶段 4 出口条件里长期空着的一项：**端到端重连没有被真实断流触发过**。
旧尝试是 localhost + 整片读进 mpv 缓存后 `docker pause` 服务端 50 秒——缓存里还有整片，
播放根本不缺数据，自然不会有 `Network`，也就没有重连。

## 用例与命令

- 用例：`nova-app` 的
  `player::tests::reconnect_live::live_disconnect_is_recovered_by_product_auto_reconnect`
- 源码：`crates/nova-app/src/player/tests/reconnect_live.rs`
- `#[ignore]`：默认不跑；需要真实 libmpv、GPU/EGL 与 ffmpeg，但**不需要显示会话、真实
  Jellyfin、凭证或窗口输入**。

```bash
CARGO_TARGET_DIR=/home/qqmr/nova/target/w-rm-reconnect-live \
  cargo test -p nova-app --lib -- --ignored --nocapture --test-threads=1 \
  live_disconnect_is_recovered_by_product_auto_reconnect
```

## 它到底走的是哪条产品路径

不是“在测试里自己写一个重试循环”，也不是只测引擎：

- 真实 `MpvEngine` 接到 `nova-app::player::Host`（渲染用 EGL surfaceless，`ao=null`，
  测试线程代替产品主线程驱动 `render`）；
- 真实 `Player` / `Session`：`begin` → `Player::tick` → `pump_events` →
  `schedule_reconnect` → `reconnect_if_due` → `retry`；
- 真实 `Local` + `Provider`：起播前刷新、取直链都走产品实现；私有服务只替代服务端的
  HTTP 端点；
- 用例**从不调用** `Player::retry`，也不设置 `retry_at`。服务恢复后，只有产品自己的
  退避到点才会重新 `open`。

## 断流怎么造

进程内私有 HTTP 服务（`127.0.0.1:0`，不监听公网）从 ffmpeg 现场合成的 120 秒 MP4 里
发数据：

1. **首次请求只发 768 KiB 就挂住**（不关连接、不再发一个字节）。768 KiB 只够缓存约十秒，
   ring 预读因此是**有限**的，缓存吃完后必须真的等网络；这避免了“整片已缓存”的假断流。
2. 引擎网络看门狗在最后一次新字节后约 12 秒报 `EngineEvent::Error(Network)`；
3. 观察到会话进入 `Failed(Network)` 且产品已安排重连后，服务切到“恢复”状态：新连接按
   Range 全速发送；
4. 旧连接继续挂住（真实断线的连接不会自己复活），恢复只影响新连接。

素材、临时数据目录、令牌（只在内存里）都由用例创建并在结束时删除；日志只打印位置、
帧数、请求条数与 Range 起点，**不打印 URL、查询串或令牌**。

## 断言（全部来自产品状态）

| 阶段 | 断言 |
|---|---|
| 断流前 | 首帧已到、位置 ≥ 2s、渲染帧 > 0（断流发生在“已经在播”之后） |
| 断流 | `session.error() == Some(Network)`，由真实断流触发；不是手工注入 |
| 重连 | 恢复服务后出现**新的流请求**；观察到 `Failed → Opening`，重开位置不小于断流位置 |
| 恢复 | 不手工 retry，位置继续推进 ≥ 2s，渲染帧继续增加 ≥ 5，会话不再挂错误 |

## 实测证据（2026-12-02，Intel Arc B580 / VA-API，headless EGL）

连续三次运行全部通过（单次约 28–30 秒）：

```text
断流：位置 11.4s，帧 287，请求 1 条，用时 23.510s
状态 Failed → Opening（位置 11.4s，auto_retry=0，retry_at=None，请求 1）
状态 Opening → Buffering（位置 11.4s，auto_retry=0，retry_at=None，请求 1）
状态 Buffering → Playing（位置 11.44s，auto_retry=0，retry_at=None，请求 3）
恢复：重开位置 11.4s，现在 13.4s，帧 287→339，
      新请求 [("GET", 0), ("GET", 681437)]（断流后累计 3 条）
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 455 filtered out; finished in 29.20s
```

读法：

- 断流时位置 11.4s、287 帧；768 KiB 的有限预读已经播完，Network 在最后一次新字节后
  约 12 秒到（总用时 23.6s，含起播）。
- 重连后的 `Opening` 位置仍是 **11.4s**，没有回到 0；产品把会话位置交给新的
  `OpenRequest.with_resume_at`。
- 恢复后的流请求有两条：一条从 `Range 0` 读容器头，一条从 **681437 字节**续读媒体数据；
  位置推进到 13.4s、帧数 287→339，说明是实际继续出帧，不是只把 UI 状态改回来。

## 覆盖边界（不要拿这条用例证明这些）

- **私有本地 HTTP**，不是真实 WAN / 反代 / 服务端重启；不覆盖 DNS、TLS、鉴权、
  服务端返回错误页。
- 只验**视频继续出帧**与会话位置恢复；不验服务端 `Sessions/Playing` 进度回写、
  `PlaySessionId` 补取、Emby 的进度落盘（这些另有单测/真机项）。
- 不覆盖 Sound、窗口 / 合成器 / 用户输入；引擎固定 `ao=null`，渲染走 EGL surfaceless，
  播放器由测试线程驱动 `tick` / `render`。
- 只制造一次断流并只用掉第一次自动重连；**未覆盖 5 次退避耗尽后落到错误卡**的路径
  （该路径由 `a_scheduled_reconnect_hides_the_error_card_and_keeps_buffering` 等单测
  覆盖排期与界面，不是本条端到端验收）。
- 不覆盖断流期间用户暂停 / 拖动 / 切轨；这些操作会改变网络看门狗的“是否在等数据”
  判据，需另开场景。
- 旧连接在恢复后仍挂着直到用例进程结束；真实网络里旧 socket 的 FIN/RST 时机更复杂，
  本条只要求产品用**新连接**续播。

## 与引擎级 live 用例的分工

`nova-playback-mpv/tests/live.rs` 的
`live_stream_dying_mid_playback_reports_network_error` 只证明**引擎**会在断流后报
`Network`；本条证明 **`nova-app` 的自动重连接线**会消费这个错误、用会话位置重新
`open`，并在服务恢复后继续出帧。两条都需要，不能互相替代。
