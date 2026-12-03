// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 引擎启动参数与 mpv option 拼装。
//!
//! 所有 mpv 选项都在 `docs/research/player.md` 的「实现清单」里逐条对应过，**不要凭记忆
//! 加选项**：清单之外的项必须有实测依据才能进来。

use std::ffi::c_int;
use std::path::PathBuf;

/// 网络读超时（秒）：多久没有新数据就判定“网络卡死”。
///
/// 语义是**无数据超时**，不是总时长：mpv 把它按 FFmpeg 的 `timeout`（微秒）交给
/// http 协议，即“socket I/O 多久没有数据就失败”（`stream/stream_lavf.c`：
/// `av_dict_set(dict, "timeout", opts->timeout * 1e6)`）。实测（mpv 0.42 +
/// FFmpeg n9.0.2，`--curl-enabled=no`）：服务端发完响应头就不回 body，15 秒整报
/// `Connection timed out`；限速 200 KB/s 但一直有数据的慢线路连续播 30 秒以上不会被判超时。
///
/// **0.42 默认的 libcurl 后端不读这个值**（`stream/stream_curl.c` 只设
/// `CURLOPT_CONNECTTIMEOUT_MS`），所以它只能给“没有 libcurl、退回 FFmpeg http”的
/// 构建兜底；真正生效的是 worker 里取这个值的网络看门狗（见 `worker::NETWORK_STALL_LIMIT`）。
///
/// **12 秒 = 界面卡死判定（[`nova_playback::STALL_TIMEOUT`]，15 秒）减 3 秒**：只是给
/// 网络看门狗留一段余量，**不承诺网络侧永远先到**——网络计时从 worker 收到本次 `open`
/// 后最近一次字节进展起算，界面的 15 秒从 `Session::begin` 起算，两个起点不同。界面那条
/// 仍然是有界的兜底（首帧前有有效字节进展时不算卡死，见 `Session::tick`）。
pub const NETWORK_TIMEOUT_SECS: u64 = 12;

/// 平台默认的硬解模式。
///
/// 注意 `*-copy` 一律不用：ADR-0001 实测 4K HEVC 10bit 下 `vaapi-copy` 比软解还慢 67%，
/// 硬解省下的时间全被 GPU→CPU 回读吃掉。
pub fn default_hwdec() -> &'static str {
    default_hwdec_for(TargetOs::current())
}

/// 目标平台。默认值选型是按平台定的，抽成枚举是为了让三个平台的映射在 Linux 上也能测。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TargetOs {
    Linux,
    Windows,
    MacOs,
    Other,
}

impl TargetOs {
    pub(crate) fn current() -> Self {
        if cfg!(target_os = "linux") {
            Self::Linux
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Other
        }
    }
}

/// 各平台的零拷贝硬解后端：
///
/// - Linux：`vaapi`（`MPV_RENDER_PARAM_DRM_DISPLAY_V2` 传 render node 之后才是真零拷贝）；
/// - Windows：`d3d11va`（是否真零拷贝取决于 GL 与 D3D11 的 interop，见
///   `docs/playback-platforms.md`）；
/// - macOS：`videotoolbox`（CVPixelBuffer → GL 纹理，不需要我们传原生资源）。
pub(crate) fn default_hwdec_for(target: TargetOs) -> &'static str {
    match target {
        TargetOs::Linux => "vaapi",
        TargetOs::Windows => "d3d11va",
        TargetOs::MacOs => "videotoolbox",
        // 其它平台交给 mpv 自己挑安全的那个（目前不发布）。
        TargetOs::Other => "auto-safe",
    }
}

/// Linux/Windows 上要交给 mpv 的 `gpu-api` 取值；macOS（与未知平台）返回 `None`。
///
/// 为什么 macOS 不能设 `gpu-api=opengl`：mpv 0.42 的 `gpu-api` 是
/// `OPT_SETTINGSLIST(context_type_list, &ra_ctx_type_obj_list)`
/// （`video/out/gpu/context.c:216`），合法值由 `get_type_desc`（同文件 `:172-192`）从
/// `contexts[]`（同文件 `:78-137`）枚举出的 `type` 字符串得来。macOS 上那个列表里只有
/// `ra_ctx_dummy`（`type = "auto"`，同文件 `:71`）与 `HAVE_COCOA && HAVE_SWIFT` 下的
/// `ra_ctx_vulkan_mac`（`type = "vulkan"`，`video/out/vulkan/context_mac.m:156`）；
/// `type = "opengl"` 的 ra_ctx 全在 `video/out/opengl/context_*.c`，受 `HAVE_EGL_X11` /
/// `HAVE_GL_WIN32` / `HAVE_GL_DXINTEROP` / `HAVE_EGL_WAYLAND` / `HAVE_GL_X11` /
/// `HAVE_EGL_DRM` / `HAVE_EGL_ANGLE_WIN32` / `HAVE_EGL_ANDROID` 控制，macOS 上一个都不成
/// 立。所以 `gpu-api=opengl` 在 macOS 上必返 -7（`MPV_ERROR_OPTION_FORMAT`）——CI run
/// 47043357661 的原始错误就是 `mpv option gpu-api: … error setting option (error -7)`。
///
/// 不需要它：`vo=libmpv` 的 GL 路径（`video/out/opengl/libmpv_gl.c:53-56`）只从
/// `ra_ctx_conf` 读 `debug`，根本不读 `context_type_list`；render API 由调用方传的
/// `MPV_RENDER_PARAM_API_TYPE=opengl` 决定（`video/out/gpu/libmpv_gpu.c:47-56`）。
///
/// **不要把 -7 加进 `is_skippable_option` 的跳过规则**：那是错误码级的放宽，会把
/// 真正的“值写错了”一起吞掉；这里只是**不设**一个在 macOS 上没有意义的 option。
pub(crate) fn gpu_api_value(target: TargetOs) -> Option<&'static str> {
    match target {
        // 已实测：这两个平台上 `gpu-api=opengl` 被接受（绝不能被本改动影响）。
        TargetOs::Linux | TargetOs::Windows => Some("opengl"),
        // macOS：没有 opengl 型 ra_ctx（见上文）。
        TargetOs::MacOs => None,
        // 不发布、也未实测有 opengl 型 ra_ctx：不猜，交给 mpv 默认值。
        TargetOs::Other => None,
    }
}

/// Linux 上 VAAPI 零拷贝要交给 mpv 的 DRM render node 候选路径。
///
/// 默认先看环境变量 `NOVA_DRM_RENDER_NODE`，再扫 `/dev/dri/renderD*`。
/// **不假设只有 renderD128**：多 GPU 机器上可能是 renderD129…，且顺序不保证。
pub fn drm_render_node_candidates() -> Vec<PathBuf> {
    if let Ok(path) = std::env::var("NOVA_DRM_RENDER_NODE") {
        if !path.is_empty() {
            return vec![PathBuf::from(path)];
        }
    }
    let mut nodes: Vec<(u32, PathBuf)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/dev/dri") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if let Some(number) = name.strip_prefix("renderD") {
                if let Ok(number) = number.parse::<u32>() {
                    nodes.push((number, entry.path()));
                }
            }
        }
    }
    // 按 node 编号排序，让「第一个能打开的」在多卡机器上也可复现。
    nodes.sort_by_key(|(number, _)| *number);
    nodes.into_iter().map(|(_, path)| path).collect()
}

/// 引擎启动参数。
///
/// 默认值就是产品配置（`docs/research/player.md` §五）；测试只需要改 `audio_output`。
#[derive(Clone, Debug)]
pub struct EngineOptions {
    hwdec: Option<String>,
    audio_output: Option<String>,
    drm_render_node: Option<PathBuf>,
    extra_mpv_options: Vec<(String, String)>,
    log_level: String,
    block_for_target_time: bool,
    volume: f32,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            hwdec: None,
            audio_output: None,
            drm_render_node: None,
            extra_mpv_options: Vec::new(),
            log_level: "warn".to_string(),
            block_for_target_time: true,
            volume: 1.0,
        }
    }
}

impl EngineOptions {
    /// 产品默认配置。
    pub fn new() -> Self {
        Self::default()
    }

    /// 覆盖硬解模式（默认按平台取 [`default_hwdec`]）。
    pub fn hwdec(mut self, mode: impl Into<String>) -> Self {
        self.hwdec = Some(mode.into());
        self
    }

    /// 音频输出驱动名。测试必须传 `"null"`（绝不出声），产品不要设。
    pub fn audio_output(mut self, name: impl Into<String>) -> Self {
        self.audio_output = Some(name.into());
        self
    }

    /// 指定 DRM render node（不设则按 [`drm_render_node_candidates`] 扫描）。
    pub fn drm_render_node(mut self, path: impl Into<PathBuf>) -> Self {
        self.drm_render_node = Some(path.into());
        self
    }

    /// 追加一条 mpv option（初始化前设置）。
    pub fn option(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_mpv_options.push((name.into(), value.into()));
        self
    }

    /// libmpv 日志级别（`no`/`error`/`warn`/`info`/`v`/`debug`）。
    pub fn log_level(mut self, level: impl Into<String>) -> Self {
        self.log_level = level.into();
        self
    }

    /// 是否让 `mpv_render_context_render` 阻塞到目标显示时间。
    ///
    /// 默认 `true`：这是 render API 下唯一正确的 A/V 同步方式（调研 §二，
    /// `--untimed` 对 render API 无效）。只有做吞吐测量时才该设 `false`。
    pub fn block_for_target_time(mut self, yes: bool) -> Self {
        self.block_for_target_time = yes;
        self
    }

    /// 起播音量（`0.0..=1.0`，超出范围会被夹住）。
    pub fn volume(mut self, volume: f32) -> Self {
        self.volume = volume;
        self
    }

    /// 请求的硬解模式（解析过平台默认值之后的实际字符串）。
    pub fn requested_hwdec(&self) -> String {
        self.requested_hwdec_for(TargetOs::current())
    }

    /// 同上，但按指定目标平台解析默认值（单测要在 Linux 上断言 macOS 的清单）。
    pub(crate) fn requested_hwdec_for(&self, target: TargetOs) -> String {
        match &self.hwdec {
            Some(mode) => mode.clone(),
            None => default_hwdec_for(target).to_string(),
        }
    }

    pub(crate) fn log_level_value(&self) -> &str {
        &self.log_level
    }

    pub(crate) fn block(&self) -> bool {
        self.block_for_target_time
    }

    pub(crate) fn start_volume(&self) -> f32 {
        if self.volume.is_finite() {
            self.volume.clamp(0.0, 1.0)
        } else {
            1.0
        }
    }

    /// DRM render node 的候选顺序（显式设置优先）。
    pub(crate) fn render_node_candidates(&self) -> Vec<PathBuf> {
        match &self.drm_render_node {
            Some(path) => vec![path.clone()],
            None => drm_render_node_candidates(),
        }
    }

    /// 拼出要交给 libmpv 的 option 列表（顺序固定，便于断言与排查）。
    ///
    /// 每一条都能在 `docs/research/player.md` §五 找到出处；`fps`/`vd-lavc-*` 之类
    /// 没有实测依据的项一律不加。
    pub fn mpv_options(&self) -> Vec<(String, String)> {
        self.mpv_options_for(TargetOs::current())
    }

    /// 同上，但按指定目标平台拼清单。
    ///
    /// 抽成参数的目的是：macOS 与 Linux 的差异（`gpu-api` 不设、默认硬解不同）可以在
    /// Linux 上跑的单测里断言，不用等 macOS runner。
    pub(crate) fn mpv_options_for(&self, target: TargetOs) -> Vec<(String, String)> {
        let mut options: Vec<(String, String)> = vec![
            // 不读用户配置、不跑脚本：库嵌入必须完全受控。
            ("config".into(), "no".into()),
            ("load-scripts".into(), "no".into()),
            // `load-scripts=no` 管不到内置的 ytdl_hook（它由 `--ytdl` 控制）：直链不需要
            // yt-dlp。开着它会让 yt-dlp 对播放直链再发一次请求，并把它的
            // `HTTP Error 403: Forbidden` 写进 mpv 日志，把 curl 真正拿到的状态码
            // （如 526）盖掉、误报成「登录状态已失效」（mpv 0.42 实测）。
            // 不影响外挂字幕（`sub-auto=exact` 走 mpv 自己的字幕加载）与其它选项。
            ("ytdl".into(), "no".into()),
            ("terminal".into(), "no".into()),
            // 嵌入式渲染：VO 必须是 libmpv，否则 mpv 会自己开窗。
            ("vo".into(), "libmpv".into()),
            ("hwdec".into(), self.requested_hwdec_for(target)),
            // audio 是最鲁棒的同步方式；interpolation 在 audio 模式下无效，显式关掉。
            ("video-sync".into(), "audio".into()),
            ("interpolation".into(), "no".into()),
            // 字幕进同一条色调映射链（HDR 片源下字幕亮度不会跟画面脱节）。
            ("blend-subtitles".into(), "video".into()),
            ("sub-auto".into(), "exact".into()),
            // mpv 0.42 的合法取值只有 no/yes/scale/force/strip（`style` 是 mpv 手册里
            // 早已移除的旧值）。`yes` 就是"用 sub-text-* 覆盖 ASS 自带样式"，语义相同。
            ("sub-ass-override".into(), "yes".into()),
            // mpv 自己的 OSD 全关：所有提示由 Nova 的界面负责。
            //
            // 背景：播放页左下出现一个「5.1」方块盖住暂停/静音键。实测它**不是**
            // OSD：把 `osd-level` 在 0/1 之间来回切、关字幕、不动任何控件，方块都照样在，
            // 且它的位置与尺寸严格跟着**视频画面**走（1920×1080 窗口 x110..199 y944..1014；
            // 1920×1200 窗口（视频上下各 60px letterbox）同尺寸、y 整个下移 60；1600×900 窗口
            // 按 1600/1920 等比缩小）——那是片子自带的「5.1ch」角标，属于画面内容。
            //
            // 这几项仍然要关：mpv 的 OSD 文字 / 进度条是画进**我们交给 Slint 的那张视频纹理**
            // 的，一旦出现就盖在画面里、与 Nova 自己的控件重叠（且不会走我们的 UI 文案）。
            // 手册 `--osd-level=<0-3>`：0 = "OSD completely disabled (subtitles only)"——
            // 字幕由 mpv 照旧渲染（`blend-subtitles=video`），OSD 文本与 OSD 进度条一起消失。
            ("osd-level".into(), "0".into()),
            ("osd-bar".into(), "no".into()),
            // HDR → SDR：Slint 的纹理接口只吃 8bit RGBA，没有 10bit 直通路径。
            ("tone-mapping".into(), "auto".into()),
            ("dither-depth".into(), "auto".into()),
            // `audio` 是**轨道选择**选项（no/auto/序号），不是开关；"启用音频"对应 `auto`。
            ("audio".into(), "auto".into()),
            // idle + keep-open：EOF 之后保持最后一帧并等待下一条命令，不销毁 VO。
            ("idle".into(), "yes".into()),
            ("keep-open".into(), "yes".into()),
            // 网络读超时 12 秒：**必须短于**界面侧 15 秒卡死判定（`STALL_TIMEOUT`），
            // 否则两条同值、先到的那个生效，界面的错误卡会闪一下再被自动重连接手。
            // 时序说明见 `docs/ui-architecture.md`「网络超时与看门狗」。默认 60 秒时，
            // 线路断了要等一分钟才走自动重连；12 秒既够覆盖 WAN 起播读头部（实测 6 MB
            // 附件 + 8 Mbps 约 7.5 秒），又不会让用户对着卡住的画面干等。
            ("network-timeout".into(), NETWORK_TIMEOUT_SECS.to_string()),
        ];
        // `gpu-api` 紧跟在 `vo` 后面（Linux/Windows 才有，见 `gpu_api_value`）。
        if let Some(api) = gpu_api_value(target) {
            let at = options
                .iter()
                .position(|(name, _)| name == "vo")
                .map_or(options.len(), |index| index + 1);
            options.insert(at, ("gpu-api".into(), api.into()));
        }
        if let Some(ao) = &self.audio_output {
            options.push(("ao".into(), ao.clone()));
        }
        options.extend(self.extra_mpv_options.iter().cloned());
        options
    }
}

/// 历史取值在 mpv 0.42 上不被接受时的等价替换。
///
/// 默认值已经改成合法值了；这个表留着是为了兼容**用户传入**的旧配置（`NOVA_MPV_OPTIONS`
/// 之类的覆盖），以及旧版本客户端写进配置文件的残留值。其它选项失败必须直接报错，
/// 不允许静默改配置。
pub(crate) fn fallback_for(name: &str, value: &str) -> Option<&'static str> {
    match (name, value) {
        ("sub-ass-override", "style") => Some("yes"),
        ("audio", "yes") => Some("auto"),
        _ => None,
    }
}

/// `MPV_ERROR_OPTION_NOT_FOUND`（`client.h` 里是 -5）。
///
/// 单独命名是为了让「按错误码分支」的地方不出现裸魔法数字；`-5` 是 libmpv 的
/// **公开 ABI**（`mpv_error` 枚举顺序固定），不随版本变。
pub(crate) const OPTION_NOT_FOUND: c_int = -5;

/// 这份 libmpv 没编入 lua 时，哪两个 option 不存在也可以跳过。
///
/// 背景（macOS 随包 `Mpv.framework`，`labyrinth-apps/libmpv-builds`
/// darwin-20261124-mpv0.42.0）：对那份 dylib 跑 `strings -a`，`ytdl` / `load-scripts` /
/// `lua` / `osc` 的出现次数都是 **0**，而 Linux 的 libmpv（带 lua）里前两个都有。
/// 所以它没有 lua，`mpv_set_option_string("ytdl"/"load-scripts")` 返回 -5
/// （`MPV_ERROR_OPTION_NOT_FOUND`），`MpvEngine::new` 在设参数阶段就失败。
///
/// 这两个 option 我们传的都是 `no`，目标本身就是「不加载脚本、不用 yt-dlp」：
/// 没有 lua 的构建没有脚本加载器、也没有内置的 ytdl_hook，**目标已自然满足**，
/// 跳过等价于已关闭。
///
/// 名单必须保持这么窄（`load-scripts` / `ytdl` 两个字面量）：放宽到「任何 option 缺了
/// 都跳过」会把拼错的 option 名也吞掉，等于静默丢配置。
pub(crate) fn skippable_when_missing(name: &str) -> bool {
    matches!(name, "load-scripts" | "ytdl")
}

/// 这次失败能不能按「本 libmpv 没有 lua」跳过：**名字与错误码都要对上**。
///
/// 同名 option 的其它错误码（典型是 -7 `MPV_ERROR_OPTION_FORMAT`：值不合法）说明是
/// 我们传错了值，必须照旧直接失败。
pub(crate) fn is_skippable_option(name: &str, rc: c_int) -> bool {
    rc == OPTION_NOT_FOUND && skippable_when_missing(name)
}

/// 可跳过时给日志用的说明；不可跳过返回 `None`。
///
/// 文案要能自证：哪个 option、为什么（未编入 lua）、跳过的语义（等价于已关闭）。
pub(crate) fn skip_reason(name: &str, rc: c_int) -> Option<String> {
    is_skippable_option(name, rc)
        .then(|| format!("本 libmpv 未编入 lua：{name} 不存在，等价于已关闭"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value_of<'a>(options: &'a [(String, String)], name: &str) -> Option<&'a str> {
        options
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    #[test]
    fn default_options_match_the_research_checklist() {
        let options = EngineOptions::new().mpv_options();
        let expected = [
            ("config", "no"),
            ("load-scripts", "no"),
            // 直链不需要 yt-dlp；开着它会把 yt-dlp 自己的 403 写进日志、盖掉真实的
            // 状态码（见 `mpv_options`）。
            ("ytdl", "no"),
            ("vo", "libmpv"),
            // `gpu-api` 只在真有 "opengl" 型 ra_ctx 的平台上设，所以不写在这份固定清单里，
            // 而是按平台追加（见 `gpu_api_value`）。
            ("hwdec", default_hwdec()),
            ("video-sync", "audio"),
            ("interpolation", "no"),
            ("blend-subtitles", "video"),
            ("sub-auto", "exact"),
            ("sub-ass-override", "yes"),
            // mpv 的 OSD 必须全关（它的文字/进度条会被画进交出去的视频纹理）。
            ("osd-level", "0"),
            ("osd-bar", "no"),
            ("tone-mapping", "auto"),
            ("dither-depth", "auto"),
            ("audio", "auto"),
            ("idle", "yes"),
            ("keep-open", "yes"),
            // 网络超时是无数据超时（不是总时长），比界面 15 秒卡死判定短 3 秒。
            ("network-timeout", "12"),
        ];
        for (name, value) in expected {
            assert_eq!(value_of(&options, name), Some(value), "选项 {name} 不对");
        }
        // 没有要求测音时不要出现 ao=null（否则产品就没声音了）。
        assert_eq!(value_of(&options, "ao"), None);
        // `gpu-api` 随平台：Linux/Windows 是 `opengl`，macOS 不设（mpv 0.42 的
        // `contexts[]` 里没有 opengl 型 ra_ctx，设了必然 -7，见 `gpu_api_value`）。
        assert_eq!(
            value_of(&options, "gpu-api"),
            gpu_api_value(TargetOs::current())
        );
        // copy 类硬解在 4K 下比软解还慢，配置层不得默认使用。
        assert!(!EngineOptions::new().requested_hwdec().contains("copy"));
    }

    /// mpv 自己的 OSD 必须全关（它的文字/进度条会被画进我们交给 Slint 的视频纹理里）。
    /// 字幕不受影响：`osd-level=0` 是 "OSD completely disabled (subtitles only)"。
    #[test]
    fn mpv_osd_is_disabled_but_subtitles_stay() {
        let options = EngineOptions::new().mpv_options();
        assert_eq!(value_of(&options, "osd-level"), Some("0"));
        assert_eq!(value_of(&options, "osd-bar"), Some("no"));
        // 字幕仍然交给 mpv 渲染（关 OSD 不能顺手关字幕）。
        assert_eq!(value_of(&options, "blend-subtitles"), Some("video"));
        assert_ne!(value_of(&options, "sub-visibility"), Some("no"));
    }

    /// 直链不需要 yt-dlp：内置的 ytdl_hook 会把 yt-dlp 子进程的 `HTTP Error 403`
    /// 写进 mpv 日志，盖掉 curl 的真实状态码（526 → 403 → 误报「登录已失效」）。
    #[test]
    fn ytdl_hook_is_disabled_for_direct_urls() {
        let options = EngineOptions::new().mpv_options();
        assert_eq!(value_of(&options, "ytdl"), Some("no"));
        // 外挂字幕不受影响：`sub-auto` 仍然开。
        assert_eq!(value_of(&options, "sub-auto"), Some("exact"));
    }

    #[test]
    fn test_options_silence_audio_and_keep_order() {
        let options = EngineOptions::new()
            .audio_output("null")
            .option("msg-level", "all=warn")
            .mpv_options();
        assert_eq!(value_of(&options, "ao"), Some("null"));
        assert_eq!(value_of(&options, "msg-level"), Some("all=warn"));
        // 追加项排在固定清单之后，ao 在固定清单之后、追加项之前。
        let ao = options.iter().position(|(k, _)| k == "ao").unwrap_or(0);
        let extra = options
            .iter()
            .position(|(k, _)| k == "msg-level")
            .unwrap_or(0);
        assert!(ao < extra);
    }

    /// 网络读超时必须下发，值就是 [`NETWORK_TIMEOUT_SECS`]（12 秒，无数据超时）。
    ///
    /// 默认 60 秒时线路断了要干等一分钟才走自动重连；12 秒既覆盖 WAN 起播读头部
    /// （实测 6 MB 附件 + 8 Mbps 约 7.5 秒），又比界面 15 秒卡死判定早 3 秒。
    #[test]
    fn network_timeout_is_pinned_to_twelve_seconds() {
        let options = EngineOptions::new().mpv_options();
        assert_eq!(value_of(&options, "network-timeout"), Some("12"));
        assert_eq!(NETWORK_TIMEOUT_SECS, 12);
    }

    /// 网络超时必须**严格短于**界面卡死判定，并留出足够余量（≥ 2 秒）。
    ///
    /// 两者同值时谁先到谁生效：界面那条 15 秒的 `Stalled` 会先把错误卡画出来，
    /// 自动重连随后才到，用户看到的就是“错误卡闪一下”。网络侧先触发、再由
    /// `Player::schedule_reconnect` 接手，重连期间界面只显示“缓冲中”。
    #[test]
    fn network_timeout_stays_below_the_ui_stall_timeout() {
        let network = std::time::Duration::from_secs(NETWORK_TIMEOUT_SECS);
        assert!(
            network < nova_playback::STALL_TIMEOUT,
            "网络超时 {network:?} 必须短于界面卡死判定 {:?}",
            nova_playback::STALL_TIMEOUT
        );
        assert!(
            nova_playback::STALL_TIMEOUT - network >= std::time::Duration::from_secs(2),
            "余量太小：两个计时器起点不同，界面侧可能先到"
        );
        // 12 < 15 只是数值上的余量，不是“网络一定先到”的承诺：会话计时从 begin
        // 开始，worker 的网络窗口从收到 open 之后才开始。
    }

    #[test]
    fn hwdec_override_wins_over_platform_default() {
        let options = EngineOptions::new().hwdec("no").mpv_options();
        assert_eq!(value_of(&options, "hwdec"), Some("no"));
        assert_eq!(
            EngineOptions::new().hwdec("vaapi").requested_hwdec(),
            "vaapi"
        );
    }

    #[test]
    fn render_node_env_override_has_priority() {
        let options = EngineOptions::new().drm_render_node("/dev/dri/renderD129");
        assert_eq!(
            options.render_node_candidates(),
            vec![PathBuf::from("/dev/dri/renderD129")]
        );
    }

    #[test]
    fn volume_is_clamped_and_nan_safe() {
        assert_eq!(EngineOptions::new().volume(2.0).start_volume(), 1.0);
        assert_eq!(EngineOptions::new().volume(-1.0).start_volume(), 0.0);
        assert_eq!(EngineOptions::new().volume(f32::NAN).start_volume(), 1.0);
        assert_eq!(EngineOptions::new().volume(0.25).start_volume(), 0.25);
    }

    #[test]
    fn fallbacks_only_cover_verified_options() {
        assert_eq!(fallback_for("sub-ass-override", "style"), Some("yes"));
        assert_eq!(fallback_for("audio", "yes"), Some("auto"));
        assert_eq!(fallback_for("hwdec", "vaapi"), None);
        assert_eq!(fallback_for("sub-ass-override", "no"), None);
    }

    /// 只有「没有 lua 的 libmpv」才允许跳过 `load-scripts` / `ytdl` 的 `OPTION_NOT_FOUND`。
    ///
    /// macOS 随包的 `Mpv.framework`（darwin-20261124-mpv0.42.0）里 `strings -a` 数
    /// `ytdl` / `load-scripts` / `lua` / `osc` 全是 0 次——它没编 lua，这两个 option
    /// 根本不存在，`mpv_set_option_string` 返回 -5。此时「不加载脚本、不用 yt-dlp」的
    /// 目标已经自然满足，跳过等价于已关闭。
    #[test]
    fn lua_only_options_are_skippable_when_missing() {
        for name in ["load-scripts", "ytdl"] {
            assert!(skippable_when_missing(name), "{name} + -5 应当可跳过");
            assert!(is_skippable_option(name, OPTION_NOT_FOUND));
            assert!(skip_reason(name, OPTION_NOT_FOUND).is_some());
        }
    }

    /// 别的 option 缺了就说明这份 libmpv 和我们的选项清单对不上，必须照旧直接失败。
    ///
    /// 注意 `gpu-api` 仍在这张名单里：macOS 上我们**不设**它（见 `gpu_api_value`），但
    /// Linux/Windows 照旧设 `opengl`；只要设了，它不存在就是真问题，不能跳过。
    #[test]
    fn other_missing_options_still_fail() {
        for name in [
            "config",
            "vo",
            "hwdec",
            "gpu-api",
            "sub-ass-override",
            "network-timeout",
            "",
            "load-scripts-extra",
        ] {
            assert!(!skippable_when_missing(name), "{name} + -5 不能跳过");
            assert!(!is_skippable_option(name, OPTION_NOT_FOUND));
            assert_eq!(skip_reason(name, OPTION_NOT_FOUND), None);
        }
    }

    /// 同名 option 的**其它**错误码（如 -7 `OPTION_FORMAT`）不是「没有 lua」，
    /// 一律照旧失败——放宽错误码会把真正的配置错误也一起吞掉。
    #[test]
    fn other_error_codes_still_fail_for_lua_only_options() {
        for name in ["load-scripts", "ytdl"] {
            for rc in [
                -1,  // MPV_ERROR_EVENT_FAILED
                -6,  // MPV_ERROR_OPTION_FORMAT（老版本头文件里的 -6，与 -7 同义）
                -7,  // MPV_ERROR_OPTION_FORMAT
                -8,  // MPV_ERROR_OPTION_ERROR
                -9,  // MPV_ERROR_PROPERTY_NOT_FOUND
                -20, // MPV_ERROR_GENERIC
                0, 1, -2,
            ] {
                assert!(!is_skippable_option(name, rc), "{name} + rc {rc} 不能跳过");
                assert_eq!(skip_reason(name, rc), None, "{name} + rc {rc} 不能跳过");
            }
        }
    }

    /// 跳过时必须留下可查的痕迹：日志文案要写明「未编入 lua」与「等价于已关闭」。
    #[test]
    fn skip_reason_says_why_and_what_it_means() {
        let reason = skip_reason("ytdl", OPTION_NOT_FOUND).unwrap_or_default();
        assert!(reason.contains("ytdl"), "{reason}");
        assert!(reason.contains("lua"), "{reason}");
        assert!(reason.contains("等价于已关闭"), "{reason}");
        let reason = skip_reason("load-scripts", OPTION_NOT_FOUND).unwrap_or_default();
        assert!(reason.contains("load-scripts"), "{reason}");
        assert!(reason.contains("lua"), "{reason}");
    }

    /// 跳过规则必须**只**覆盖清单里真实存在的两条：名字写错了就静默跳过，等于把
    /// `load-scripts` 拼错的 bug 藏起来。
    #[test]
    fn skippable_names_are_exactly_the_lua_options_in_the_checklist() {
        let options = EngineOptions::new().mpv_options();
        for name in ["load-scripts", "ytdl"] {
            assert!(
                options.iter().any(|(key, _)| key == name),
                "跳过表里的 {name} 不在默认选项清单里"
            );
            assert_eq!(value_of(&options, name), Some("no"));
        }
    }

    #[test]
    fn default_hwdec_is_zero_copy_on_every_platform() {
        assert!(!default_hwdec().contains("copy"));
        if cfg!(target_os = "linux") {
            assert_eq!(default_hwdec(), "vaapi");
        }
    }

    /// 三平台的硬解选型必须拿到各自的原生零拷贝后端（不是 `auto`、也不是 `*-copy`）。
    ///
    /// 在 Linux 上也要能把 Windows/macOS 的映射断言一遍：这两条路径没有真实机器可跑，
    /// 至少保证选项层不会把 `d3d11va` 写成 `vaapi`（历史上默认值分支被写错过）。
    #[test]
    fn hwdec_mapping_covers_every_target() {
        assert_eq!(default_hwdec_for(TargetOs::Linux), "vaapi");
        assert_eq!(default_hwdec_for(TargetOs::Windows), "d3d11va");
        assert_eq!(default_hwdec_for(TargetOs::MacOs), "videotoolbox");
        assert_eq!(default_hwdec_for(TargetOs::Other), "auto-safe");
        for target in [
            TargetOs::Linux,
            TargetOs::Windows,
            TargetOs::MacOs,
            TargetOs::Other,
        ] {
            assert!(
                !default_hwdec_for(target).contains("copy"),
                "{target:?} 默认选了 copy 类硬解"
            );
        }
        // 当前平台取的就是映射表里的值（两者不能是两套逻辑）。
        assert_eq!(default_hwdec(), default_hwdec_for(TargetOs::current()));
    }

    /// `gpu-api` 的合法值由 mpv 从：ra_ctx 列表枚举得到，macOS 上没有 "opengl" 型。
    ///
    /// mpv 0.42 `video/out/gpu/context.c:78-137` 的 `contexts[]` 在 macOS 上只有
    /// `ra_ctx_dummy`（`type = "auto"`，同文件 `:71`），以及 `HAVE_COCOA && HAVE_SWIFT`
    /// 下的 `ra_ctx_vulkan_mac`（`type = "vulkan"`，`video/out/vulkan/context_mac.m:156`）。
    /// `gpu-api` 是 `OPT_SETTINGSLIST(context_type_list, &ra_ctx_type_obj_list)`
    /// （同文件 `:216`），合法值来自 `get_type_desc`（同文件 `:172-192`）从这个列表枚举出的
    /// `type` 字符串：opengl 型的 ra_ctx 只在 x11egl/win/wayland/glx/dxinterop/drm_egl/
    /// angle/android 里（`video/out/opengl/context_*.c`），`HAVE_*` 在 macOS 全为假。
    /// 所以 `gpu-api=opengl` 在 macOS 上必返 -7（`MPV_ERROR_OPTION_FORMAT`）；CI run
    /// 47043357661 已实测：
    /// `raw=Some("mpv option gpu-api: mpv_set_option_string(gpu-api) 失败: error setting
    /// option (error -7)")`。
    ///
    /// 而我们本来就不需要它：`vo=libmpv` 的 GL 路径（`video/out/opengl/libmpv_gl.c:53`）
    /// 只从 `ra_ctx_conf` 读 `debug`，不碰 `context_type_list`；render API 由调用方传的
    /// `MPV_RENDER_PARAM_API_TYPE=opengl` 决定（`video/out/gpu/libmpv_gpu.c:47-56`）。
    #[test]
    fn gpu_api_is_opengl_only_where_a_gl_ra_ctx_exists() {
        assert_eq!(gpu_api_value(TargetOs::Linux), Some("opengl"));
        assert_eq!(gpu_api_value(TargetOs::Windows), Some("opengl"));
        assert_eq!(
            gpu_api_value(TargetOs::MacOs),
            None,
            "macOS 没有 opengl 型 ra_ctx"
        );
        // 不发布的平台不去猜：没实测过有 opengl 型 ra_ctx 就不设置。
        assert_eq!(gpu_api_value(TargetOs::Other), None);
        assert_eq!(
            gpu_api_value(TargetOs::current()),
            if cfg!(target_os = "macos") {
                None
            } else {
                Some("opengl")
            }
        );
    }

    /// 平台参数化的选项清单：macOS 少一条 `gpu-api`，其余与 Linux 逐条相同。
    ///
    /// 这条测试保证“两种平台都能在 Linux 上断言”：不给 `mpv_options` 加平台参数的话，
    /// macOS 分支就只能靠 CI 的 macOS runner 才会被跑到。
    #[test]
    fn macos_option_list_differs_only_by_gpu_api() {
        let mac = EngineOptions::new().mpv_options_for(TargetOs::MacOs);
        // macOS 不设 gpu-api；vo=libmpv 与 render API 没有关系，必须保留。
        assert_eq!(value_of(&mac, "gpu-api"), None);
        assert_eq!(value_of(&mac, "vo"), Some("libmpv"));
        // 硬解默认值也要跟着目标平台走（不是 Linux 的 vaapi）。
        assert_eq!(value_of(&mac, "hwdec"), Some("videotoolbox"));

        for target in [TargetOs::Linux, TargetOs::Windows] {
            let options = EngineOptions::new().mpv_options_for(target);
            assert_eq!(value_of(&options, "gpu-api"), Some("opengl"), "{target:?}");
            assert_eq!(value_of(&options, "vo"), Some("libmpv"), "{target:?}");
        }

        // 除去 gpu-api 与按平台取的 hwdec，两份清单必须逐条相同（顺序也相同）。
        let linux: Vec<(String, String)> = EngineOptions::new()
            .mpv_options_for(TargetOs::Linux)
            .into_iter()
            .filter(|(name, _)| name != "gpu-api" && name != "hwdec")
            .collect();
        let mac: Vec<(String, String)> = mac
            .into_iter()
            .filter(|(name, _)| name != "gpu-api" && name != "hwdec")
            .collect();
        assert_eq!(mac, linux);
    }

    /// `hwdec` 是 `OPT_STRINGLIST`（`video/decode/vd_lavc.c:156`），合法值不被 option
    /// 解析阶段校验，所以 `videotoolbox` 在 macOS 上不会 -7；这里锁住清单里仍是那个名字。
    #[test]
    fn macos_hwdec_name_is_videotoolbox() {
        let options = EngineOptions::new().mpv_options_for(TargetOs::MacOs);
        assert_eq!(value_of(&options, "hwdec"), Some("videotoolbox"));
        assert!(
            !options.iter().any(|(k, _)| k == "gpu-api"),
            "macOS 不能设 gpu-api"
        );
    }

    /// `vo=libmpv` 与 render API 的 API 类型是两条独立路径，任何平台都不能改 `vo`。
    #[test]
    fn vo_stays_libmpv_on_every_platform() {
        for target in [
            TargetOs::Linux,
            TargetOs::Windows,
            TargetOs::MacOs,
            TargetOs::Other,
        ] {
            let options = EngineOptions::new().mpv_options_for(target);
            assert_eq!(value_of(&options, "vo"), Some("libmpv"), "{target:?}");
        }
    }
}
