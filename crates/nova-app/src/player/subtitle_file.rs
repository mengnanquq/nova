// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 本地字幕文件选取：**系统 XDG FileChooser portal**（`org.freedesktop.portal.FileChooser`）。
//!
//! 为什么是门户而不是自己写一个文件浏览器：沙箱（Flatpak / portal 管理的 namespace）里
//! **只有门户**能给出用户点选过的路径——沙箱外的进程本来就能读文件，Wayland 并不限制
//! 文件访问（这条早期注释写错过，与 Wayland 无关）；但即使用户能读，让系统对话框挑路径
//! 也仍然是对的：一份实现覆盖 GNOME / KDE / wlroots 系（`xdg-desktop-portal-gtk` 等）
//! 所有桌面，不必把 GTK / Qt 拖进依赖。没有门户（没装 `xdg-desktop-portal`、
//! 没有会话总线）时**明确失败**并把短文案交给界面，不静默。
//!
//! 范围：这条路只处理**用户本机挑的一个文件**。服务端侧的外挂字幕轨道
//! （Jellyfin / Emby 的 `MediaStream` 给 `DeliveryUrl` / `IsExternal`）是**另一条**路径，
//! 这次没做（见 `docs/ui-architecture.md`「外挂字幕（本地文件）」的「范围」）。
//!
//! 三条硬约束（见 `docs/ui-architecture.md`「音轨 / 字幕菜单」）：
//!
//! 1. **只接受本地常见字幕文件**：门户回执里的 URI 必须能落成**本地文件路径**
//!    （`file://` 或裸绝对路径），且扩展名在白名单里、文件真的存在。`http(s)://`
//!    一律拒绝——外挂字幕这条路不发任何网络请求（模块只碰会话总线），
//!    也**绝不把服务器令牌附到任何字幕地址上**。
//! 2. **不记录路径**：日志里只有静态的"失败类别"（[`error_class`]），不写选中的文件名 /
//!    路径 / URI，也不把 `zbus::Error` 的 `Display` 打出去（它可能夹带门户错误文本里的
//!    路径）。
//! 3. **不阻塞 UI**：整个流程在 tokio 上跑（[`Player::pick_subtitle_file`] 只
//!    spawn 一个任务），回执走 [`Message::SubtitleFilePicked`]。
//! 4. **只信门户本人**：回执按 `sender`（`org.freedesktop.portal.Desktop` 的**唯一名**）
//!    过滤。请求对象路径是可推算的公开信息（`…/request/<我们的唯一名>/<令牌>`），
//!    只按 path / interface / member 订阅等于相信任何会说话的进程（见 [`subscribe`]）。
//!
//! [`Player::pick_subtitle_file`]: super::Player::pick_subtitle_file
//! [`Message::SubtitleFilePicked`]: super::Message::SubtitleFilePicked

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::StreamExt;
use zbus::message::Type as MessageType;
use zbus::names::OwnedUniqueName;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, MatchRule, MessageStream};

/// 门户服务名 / 对象路径 / 接口（xdg-desktop-portal 的固定值）。
const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_OBJECT: &str = "/org/freedesktop/portal/desktop";
const FILECHOOSER_IFACE: &str = "org.freedesktop.portal.FileChooser";
/// 请求对象的接口：回执是一个 `Response(u32, a{sv})` 信号。
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";

/// 对话框左上角的标题。
const DIALOG_TITLE: &str = "选择字幕文件";

/// 等用户挑完文件的上限。到点就放掉在飞请求（对话框本身归门户管，不受影响）；
/// 超时只是让我们能再次发起选择，而不是永远卡在"有一次在飞"。
const PICK_TIMEOUT: Duration = Duration::from_secs(600);

/// 门户对象的接收队列深度：一次选择只会有几条信号，留一点余量避免丢回执。
const REQUEST_QUEUE: usize = 8;

/// `StartServiceByName` 的上限。D-Bus 激活本身会**阻塞到服务起来**（或失败），
/// 门户起不来时不能把整次选择挂在这里——到点就按"门户不可用"收尾。
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(20);

/// 激活成功后等名字落地的上限（`StartServiceByName` 返回时通常已经落地，这里只是兜底）。
const OWNER_WAIT: Duration = Duration::from_secs(2);

/// 界面上的失败文案（短句，能塞进字幕菜单一行）。
pub(crate) const NO_PORTAL: &str = "无法打开文件选择对话框";
/// 门户返回的不是本地字幕文件（远端 URI / 不支持的后缀）。
pub(crate) const NOT_SUBTITLE: &str = "选中的文件不是字幕文件";
/// 选中的路径不在磁盘上（文件被删 / 无权限）。
pub(crate) const MISSING_FILE: &str = "字幕文件不存在或无法读取";
/// 门户说"成功"却没给任何文件：接口异常。
pub(crate) const NO_FILE_RETURNED: &str = "文件选择没有返回文件";

/// 常见文本字幕后缀（小写比较）。图形字幕只收 `.sup`（PGS）。
///
/// 白名单而不是黑名单：`.txt` / 任意后缀都可能被点中，而这些不是字幕，
/// 引擎（mpv）会静默失败——用户只看到"选了没反应"。
pub(crate) const SUBTITLE_EXTENSIONS: &[&str] = &[
    "srt", "ass", "ssa", "vtt", "sub", "smi", "sami", "ttml", "dfxp", "sup",
];

/// 一次选择的结局。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PickOutcome {
    /// 用户选了本地字幕文件。
    Picked(PathBuf),
    /// 用户取消了对话框（无副作用：不动轨道、不记偏好）。
    Cancelled,
    /// 失败：`&'static str` 是给界面的短文案（不含路径）。
    Failed(&'static str),
}

/// 弹一次文件选择对话框；失败 / 取消都返回可读结局，**不 panic**。
///
/// 必须在一个 tokio runtime 里 await（返回值回主线程由调用方的 `post` 负责）。
pub(crate) async fn choose_subtitle_file(token: &str) -> PickOutcome {
    let connection = match Connection::session().await {
        Ok(connection) => connection,
        Err(error) => {
            tracing::warn!(
                target: "nova_app",
                class = error_class(&error),
                "外挂字幕：连接会话总线失败"
            );
            return PickOutcome::Failed(NO_PORTAL);
        }
    };
    pick_with(&connection, token, PICK_TIMEOUT).await
}

/// 在**给定连接**上走一遍门户（生产是会话总线，用例是私有总线）。
async fn pick_with(connection: &Connection, token: &str, timeout: Duration) -> PickOutcome {
    match open_with_portal(connection, token, timeout).await {
        Ok(outcome) => outcome,
        Err(error) => {
            // 只记**静态类别**：`Display` 里可能有动态内容（socket 路径、门户错误文本、
            // 甚至用户选中的文件名），一条都不进日志。
            tracing::warn!(
                target: "nova_app",
                class = error_class(&error),
                "外挂字幕：文件选择门户不可用"
            );
            PickOutcome::Failed(NO_PORTAL)
        }
    }
}

/// 真正走门户的那一段（错误全交给 [`pick_with`] 归类）。
async fn open_with_portal(
    connection: &Connection,
    token: &str,
    timeout: Duration,
) -> zbus::Result<PickOutcome> {
    // 先解析门户的**唯一名**：回执要按发送者过滤（见 [`subscribe`]）。
    let owner = portal_owner(connection).await?;
    let sender = connection
        .unique_name()
        .map(|name| name.to_string())
        .unwrap_or_default();
    let expected = request_path(&sender, token);
    // 回执是**单播到请求对象**的信号，而请求对象是门户用 `handle_token` 推出来的：
    // 先订阅那个路径、再发 OpenFile，才不会有"回执早于订阅"的竞态
    // （xdg-desktop-portal 文档要求的写法）。
    let mut stream = subscribe(connection, &expected, &owner).await?;

    let proxy = zbus::Proxy::new(connection, PORTAL_DEST, PORTAL_OBJECT, FILECHOOSER_IFACE).await?;
    // 不传父窗口句柄：Wayland 下需要 `xdg-foreign` 导出的句柄，winit 没给这条通路；
    // 空串是门户文档里"没有父窗口"的写法。代价是对话框不跟随主窗口（非模态）。
    let parent_window = "";
    let options = open_options(token);
    let handle: OwnedObjectPath = proxy
        .call("OpenFile", &(parent_window, DIALOG_TITLE, options))
        .await?;
    if handle.as_str() != expected {
        // 门户应该用我们给的 `handle_token` 推出同一个路径。不一致时改订阅它给的
        // 真实路径（尽力而为：回执可能已经到过，那就按超时处理）。
        tracing::warn!(
            target: "nova_app",
            "外挂字幕：门户返回的请求路径与 handle_token 推算值不一致"
        );
        stream = subscribe(connection, handle.as_str(), &owner).await?;
    }

    let received = tokio::time::timeout(timeout, response(&mut stream)).await;
    match received {
        Ok(Some((code, results))) => Ok(outcome_from_response(code, &results)),
        // 流被关掉 / 没等到回执。
        Ok(None) => Ok(PickOutcome::Failed(NO_PORTAL)),
        Err(_) => {
            tracing::warn!(target: "nova_app", "外挂字幕：等待文件选择回执超时");
            Ok(PickOutcome::Failed(NO_PORTAL))
        }
    }
}

/// 订阅某个请求对象上的 `Response` 信号，**只收门户本人发的**。
///
/// 请求对象路径是公开可推算的：`…/request/<调用者的唯一名>/<handle_token>`。任何能连上
/// 会话总线的进程都可以往这个路径上发一条 `Response(0, {uris:[file:///…]})`——只按
/// path / interface / member 订阅，等于让随便哪个进程替用户"选"一个文件（路径还能是
/// 它自己造的）。所以 `sender` 必须钉在 `org.freedesktop.portal.Desktop` 的**唯一名**上：
/// 门户没装 / 没起来时连 `GetNameOwner` 都失败（早失败，不订阅）。
async fn subscribe(
    connection: &Connection,
    request: &str,
    owner: &OwnedUniqueName,
) -> zbus::Result<MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(owner.as_str())?
        .interface(REQUEST_IFACE)?
        .member("Response")?
        .path(request)?
        .build();
    MessageStream::for_match_rule(rule, connection, Some(REQUEST_QUEUE)).await
}

/// `org.freedesktop.portal.Desktop` 当前的所有者（唯一名）。
///
/// **`GetNameOwner` 不会触发 D-Bus 激活**：桌面的常态是有 `.service` 文件、门户进程还没起
/// （`$XDG_CURRENT_DESKTOP` 下第一次有人要文件对话框时才拉起）。把 `NameHasNoOwner` 直接当
/// "没装门户"会在这种完全合法的环境里误报不可用，所以这里先按标准动作
/// `StartServiceByName`（`flags = 0`：已在跑不算错，没在跑就拉起来）再读 owner。
///
/// 真的没装（没有 `.service` 文件）时 `StartServiceByName` 回 `ServiceUnknown`；
/// `.service` 有但 Exec 起不来时回 `Spawn.*`。两种都归到"门户不可用"，日志只记静态类别。
async fn portal_owner(connection: &Connection) -> zbus::Result<OwnedUniqueName> {
    let dbus = zbus::fdo::DBusProxy::new(connection).await?;
    let name = zbus::names::WellKnownName::try_from(PORTAL_DEST)?;
    match dbus.get_name_owner(name.clone().into()).await {
        Ok(owner) => Ok(owner),
        // 没在跑（但可能可激活）：先激活。
        Err(zbus::fdo::Error::NameHasNoOwner(_) | zbus::fdo::Error::ServiceUnknown(_)) => {
            activate_portal(&dbus, name.clone()).await;
            // 激活失败也走这里：读不到 owner 就是同一个结局（门户不可用），
            // 区别只在上面那条 warn 的类别。
            wait_for_owner(&dbus, name).await
        }
        // `fdo::Error` → `zbus::Error`（`Error::FDO`），调用方只关心"哪一类失败"。
        Err(error) => Err(error.into()),
    }
}

/// 按标准方式激活门户（`org.freedesktop.DBus.StartServiceByName`）。
///
/// 失败**不**在这里定结局：与"激活成功但名字还没落地"共用后面的 [`wait_for_owner`]，
/// 最终都落到"读不到 owner → 门户不可用"。
async fn activate_portal(dbus: &zbus::fdo::DBusProxy<'_>, name: zbus::names::WellKnownName<'_>) {
    tracing::info!(target: "nova_app", "外挂字幕：门户未运行，按 D-Bus 激活");
    let activated =
        tokio::time::timeout(ACTIVATION_TIMEOUT, dbus.start_service_by_name(name, 0)).await;
    match activated {
        Ok(Ok(_status)) => {}
        // 失败原因只记类别：没装（ServiceUnknown）/ 派生的进程立刻退出（Spawn.*）……
        Ok(Err(error)) => {
            tracing::warn!(
                target: "nova_app",
                class = fdo_error_class(&error),
                "外挂字幕：D-Bus 激活门户失败"
            );
        }
        Err(_) => tracing::warn!(target: "nova_app", "外挂字幕：D-Bus 激活门户超时"),
    }
}

/// 读门户的所有者，最多等 [`OWNER_WAIT`]（激活成功后名字通常立刻就在）。
async fn wait_for_owner(
    dbus: &zbus::fdo::DBusProxy<'_>,
    name: zbus::names::WellKnownName<'_>,
) -> zbus::Result<OwnedUniqueName> {
    let deadline = tokio::time::Instant::now() + OWNER_WAIT;
    loop {
        match dbus.get_name_owner(name.clone().into()).await {
            Ok(owner) => return Ok(owner),
            Err(zbus::fdo::Error::NameHasNoOwner(_) | zbus::fdo::Error::ServiceUnknown(_))
                if tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// 把 `zbus::Error` 归类成**静态**字符串：日志里只出现它。
///
/// `Display` 不能进日志——`MethodError` 的第二段是门户 / 总线给的自由文本，里面可能带
/// 文件路径；`Connection` 变体带 socket 地址。
fn error_class(error: &zbus::Error) -> &'static str {
    match error {
        zbus::Error::InputOutput(_) => "io",
        zbus::Error::Connection(_, _) => "connect",
        zbus::Error::Names(_) => "name",
        zbus::Error::InvalidMatchRule => "match-rule",
        zbus::Error::MethodError(name, _, _) => method_error_class(name.as_str()),
        // `GetNameOwner` / `StartServiceByName` 这类 fdo 调用的错误也是自由文本。
        zbus::Error::FDO(error) => fdo_error_class(error),
        _ => "other",
    }
}

/// `fdo::Error` → 静态类别（`Display` 里可能是任意文本，不进日志）。
fn fdo_error_class(error: &zbus::fdo::Error) -> &'static str {
    match error {
        zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_) => {
            "service-unknown"
        }
        zbus::fdo::Error::UnknownMethod(_) => "unknown-method",
        zbus::fdo::Error::UnknownObject(_) => "unknown-object",
        zbus::fdo::Error::InvalidArgs(_) => "invalid-args",
        zbus::fdo::Error::Failed(_) => "failed",
        zbus::fdo::Error::Disconnected(_) => "disconnected",
        zbus::fdo::Error::NoReply(_) => "no-reply",
        zbus::fdo::Error::Timeout(_) => "timeout",
        _ => "fdo",
    }
}

/// D-Bus 错误名 → 静态类别。错误**名**是接口里固定的；错误**文本**是自由文本，不用。
fn method_error_class(name: &str) -> &'static str {
    match name {
        "org.freedesktop.DBus.Error.ServiceUnknown"
        | "org.freedesktop.DBus.Error.NameHasNoOwner" => "service-unknown",
        "org.freedesktop.DBus.Error.UnknownMethod" => "unknown-method",
        "org.freedesktop.DBus.Error.UnknownObject" => "unknown-object",
        "org.freedesktop.portal.Error.InvalidArgument" => "invalid-argument",
        "org.freedesktop.portal.Error.Failed" => "portal-failed",
        _ => "method-error",
    }
}

/// 等到本请求对象的 `Response`（`(response_code, results)`）。
///
/// 匹配规则已经限定到我们的请求路径，这里再核一次类型 / 路径：队列里不该有别的东西，
/// 但"解析失败就跳过"不能变成"解析失败就 panic"。
async fn response(stream: &mut MessageStream) -> Option<(u32, HashMap<String, OwnedValue>)> {
    while let Some(message) = stream.next().await {
        let Ok(message) = message else {
            continue;
        };
        if message.message_type() != MessageType::Signal {
            continue;
        }
        let Ok(parsed) = message
            .body()
            .deserialize::<(u32, HashMap<String, OwnedValue>)>()
        else {
            continue;
        };
        return Some(parsed);
    }
    None
}

/// 门户回执 → 结局。`0` = 用户确认，`1` = 用户取消，其它 = 门户报错。
fn outcome_from_response(code: u32, results: &HashMap<String, OwnedValue>) -> PickOutcome {
    match code {
        0 => {
            let uris = results
                .get("uris")
                .and_then(|value| Vec::<String>::try_from(value.clone()).ok())
                .unwrap_or_default();
            outcome_from_uris(&uris)
        }
        1 => PickOutcome::Cancelled,
        _ => PickOutcome::Failed(NO_PORTAL),
    }
}

/// 门户给的 URI 列表 → 结局（只取第一个：`multiple` 永远是 `false`）。
fn outcome_from_uris(uris: &[String]) -> PickOutcome {
    let Some(uri) = uris.first() else {
        return PickOutcome::Failed(NO_FILE_RETURNED);
    };
    let Some(path) = local_subtitle_path(uri) else {
        tracing::warn!(target: "nova_app", "外挂字幕：门户返回的不是本地文件路径");
        return PickOutcome::Failed(NOT_SUBTITLE);
    };
    if !is_subtitle_path(&path) {
        tracing::warn!(target: "nova_app", "外挂字幕：选中的文件后缀不在字幕白名单里");
        return PickOutcome::Failed(NOT_SUBTITLE);
    }
    if !path.is_file() {
        tracing::warn!(target: "nova_app", "外挂字幕：选中的文件不存在");
        return PickOutcome::Failed(MISSING_FILE);
    }
    PickOutcome::Picked(path)
}

/// 门户回执里的 URI → 本地路径。
///
/// - `file://` URI：转成本地路径（`localhost` 等同本机，其它主机名一律拒绝）；
/// - 裸绝对路径：原样接受（有些门户 / 测试直接回路径）；
/// - 其它 scheme（`http://` / `https://` / …）、相对路径：`None`。
pub(crate) fn local_subtitle_path(uri: &str) -> Option<PathBuf> {
    let uri = uri.trim();
    if uri.is_empty() {
        return None;
    }
    match url::Url::parse(uri) {
        Ok(url) => {
            // 只认本机文件。这一行同时钉住"绝不把选中的地址当 URL 发出去"：
            // 远端地址连解释都不解释，直接拒绝。
            if url.scheme() != "file" {
                return None;
            }
            url.to_file_path().ok()
        }
        Err(_) => {
            let path = PathBuf::from(uri);
            path.is_absolute().then_some(path)
        }
    }
}

/// 后缀是否属于[白名单](SUBTITLE_EXTENSIONS)（大小写不敏感）。
pub(crate) fn is_subtitle_path(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|ext| ext.to_str()) else {
        return false;
    };
    let extension = extension.to_ascii_lowercase();
    SUBTITLE_EXTENSIONS.contains(&extension.as_str())
}

/// `OpenFile` 的选项（`a{sv}`）。
///
/// 只放有确定语义的几项：`handle_token`（请求路径由它推出来）、`multiple` / `directory`
/// 固定为假、`filters` 把对话框筛到字幕后缀。`modal` 不放：没有父窗口时门户会忽略它。
fn open_options(token: &str) -> HashMap<String, Value<'static>> {
    let mut options: HashMap<String, Value<'static>> = HashMap::new();
    options.insert("handle_token".to_owned(), Value::from(token.to_owned()));
    options.insert("multiple".to_owned(), Value::from(false));
    options.insert("directory".to_owned(), Value::from(false));
    options.insert("filters".to_owned(), Value::Array(subtitle_filters()));
    options
}

/// `filters` 的值：`a(sa(us))`，一项"字幕文件"。
///
/// 门户文档里的结构是 `(名称, [(过滤类型, 通配符), …])`：过滤类型 `u` 是
/// `GtkFileFilterFlags`，`0` = 按文件名匹配。**每个通配符单独一项**（不是把数组塞进
/// 一条），写成 `a(sas)` 门户会直接拒绝整次调用。
fn subtitle_filters() -> zbus::zvariant::Array<'static> {
    let sample = zbus::zvariant::Structure::from((0u32, "*.srt"));
    let pattern_signature = sample.signature().clone();
    let mut patterns = zbus::zvariant::Array::new(&pattern_signature);
    for extension in SUBTITLE_EXTENSIONS {
        let glob = format!("*.{extension}");
        // 传 `String`（不是 `&str`）：值要在返回的 `Array<'static>` 里活下去。
        let pattern = zbus::zvariant::Structure::from((0u32, glob));
        if patterns.append(Value::Structure(pattern)).is_err() {
            // 元素就是按同一份签名构造出来的，签名不匹配只可能是上面的构造写错了；
            // `options_filters_use_the_portal_signature` 会在测试里先炸。
            // 不打 `Display`：错误文本不进日志（只留一条静态说明）。
            tracing::warn!(target: "nova_app", "外挂字幕：构造字幕过滤器失败");
        }
    }
    let filter = zbus::zvariant::Structure::from(("字幕文件", patterns));
    let filter_signature = filter.signature().clone();
    let mut filters = zbus::zvariant::Array::new(&filter_signature);
    if filters.append(Value::Structure(filter)).is_err() {
        tracing::warn!(target: "nova_app", "外挂字幕：构造字幕过滤器失败");
    }
    filters
}

/// 门户请求对象路径：`/org/freedesktop/portal/desktop/request/<SENDER>/<TOKEN>`。
///
/// `SENDER` 是连接的唯一名（`:1.42`）去掉前导冒号、把 `.` 换成 `_`；`TOKEN` 必须只含
/// `[A-Za-z0-9_]`，否则自己算出来的路径和门户给的不一样。
fn request_path(sender: &str, token: &str) -> String {
    format!(
        "/org/freedesktop/portal/desktop/request/{}/{}",
        sanitize(sender),
        sanitize(token)
    )
}

/// 唯一名 / 令牌 → 可以作为 D-Bus 路径元素的字符串。
///
/// 门户的规则是"去掉唯一名开头的 `:`，把 `.` 换成 `_`"（`:1.42` → `1_42`）。
/// 其它非字母数字字符一并换成 `_`（令牌是我们自己给的，只有 `[A-Za-z0-9_]`）。
fn sanitize(name: &str) -> String {
    name.trim_start_matches(':')
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// 每次选择的 `handle_token`（含代数，两次并发选择不会撞在同一个请求对象上）。
pub(crate) fn request_token(generation: u64) -> String {
    format!("nova_subtitle_{generation}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(value: Value<'static>) -> OwnedValue {
        OwnedValue::try_from(value).expect("OwnedValue")
    }

    /// 门户回执里最常见的形式：`file:///…` URI → 本地路径。
    #[test]
    fn file_uris_become_local_paths() {
        assert_eq!(
            local_subtitle_path("file:///tmp/%E5%AD%97%E5%B9%95.srt"),
            Some(PathBuf::from("/tmp/字幕.srt")),
            "百分号编码要解码"
        );
        assert_eq!(
            local_subtitle_path("file://localhost/tmp/a.ass"),
            Some(PathBuf::from("/tmp/a.ass")),
            "localhost 等同本机"
        );
        assert_eq!(
            local_subtitle_path("  /tmp/a.srt  "),
            Some(PathBuf::from("/tmp/a.srt")),
            "裸绝对路径也接受（前后空白忽略）"
        );
    }

    /// 远端地址 / 别的 scheme / 相对路径一律拒绝：这条路不出网。
    #[test]
    fn remote_and_relative_locations_are_rejected() {
        for uri in [
            "http://host/sub.srt",
            "https://host/sub.srt",
            "ftp://host/sub.srt",
            "file://remote-host/tmp/a.srt",
            "relative/sub.srt",
            "",
            "   ",
        ] {
            assert_eq!(local_subtitle_path(uri), None, "{uri} 不该变成本地路径");
        }
    }

    /// 后缀白名单：常见文本字幕 + `.sup`，其余（含无后缀）都不收。
    #[test]
    fn only_common_subtitle_extensions_are_accepted() {
        for name in [
            "/tmp/a.srt",
            "/tmp/a.SRT",
            "/tmp/a.ass",
            "/tmp/a.ssa",
            "/tmp/a.vtt",
            "/tmp/a.sub",
            "/tmp/a.smi",
            "/tmp/a.sami",
            "/tmp/a.ttml",
            "/tmp/a.dfxp",
            "/tmp/a.sup",
        ] {
            assert!(is_subtitle_path(Path::new(name)), "{name} 应该收");
        }
        for name in ["/tmp/a.mp4", "/tmp/a.txt", "/tmp/a", "/tmp/a.srt.bak"] {
            assert!(!is_subtitle_path(Path::new(name)), "{name} 不该收");
        }
    }

    /// 门户回执的三种代号：确认 / 取消 / 报错。
    #[test]
    fn response_codes_map_to_outcomes() {
        let dir = tempfile::tempdir().expect("临时目录");
        let file = dir.path().join("字幕.srt");
        std::fs::write(&file, "1\n00:00:01,000 --> 00:00:02,000\nhi\n").expect("写字幕");
        let uri = format!("file://{}", file.display());
        let mut results = HashMap::new();
        results.insert(
            "uris".to_owned(),
            owned(Value::Array(zbus::zvariant::Array::from(vec![uri]))),
        );
        assert_eq!(
            outcome_from_response(0, &results),
            PickOutcome::Picked(file.clone())
        );
        assert_eq!(
            outcome_from_response(1, &results),
            PickOutcome::Cancelled,
            "取消是独立结局，不是失败"
        );
        assert_eq!(
            outcome_from_response(2, &HashMap::new()),
            PickOutcome::Failed(NO_PORTAL)
        );
    }

    /// 回执里没有 `uris` / URI 不是本地 / 不是字幕 / 文件不在：四种失败都有明确文案。
    #[test]
    fn unusable_results_are_reported_without_leaking_paths() {
        assert_eq!(
            outcome_from_uris(&[]),
            PickOutcome::Failed(NO_FILE_RETURNED)
        );
        assert_eq!(
            outcome_from_uris(&["https://host/sub.srt".to_owned()]),
            PickOutcome::Failed(NOT_SUBTITLE)
        );
        assert_eq!(
            outcome_from_uris(&["file:///tmp/movie.mp4".to_owned()]),
            PickOutcome::Failed(NOT_SUBTITLE)
        );
        assert_eq!(
            outcome_from_uris(&["file:///nonexistent/nova-tests/secret-name.srt".to_owned()]),
            PickOutcome::Failed(MISSING_FILE)
        );
        // 文案里不得出现路径片段（界面只显示这几句短文案）。
        for text in [NO_PORTAL, NOT_SUBTITLE, MISSING_FILE, NO_FILE_RETURNED] {
            assert!(!text.contains('/') && !text.contains(".srt"), "{text}");
        }
    }

    /// 请求路径必须与门户的推算规则一致（否则订阅的路径永远收不到回执）。
    #[test]
    fn request_path_follows_the_portal_naming_rule() {
        assert_eq!(
            request_path(":1.42", "nova_subtitle_7"),
            "/org/freedesktop/portal/desktop/request/1_42/nova_subtitle_7"
        );
        assert_eq!(
            request_token(3),
            "nova_subtitle_3",
            "令牌里不能出现路径分隔符"
        );
        for generation in [0u64, 1, u64::MAX] {
            let token = request_token(generation);
            assert!(
                token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "{token}"
            );
        }
    }

    /// `filters` 的签名是门户要的 `a(sa(us))`：类型写错，门户会直接拒绝整次调用。
    #[test]
    fn options_filters_use_the_portal_signature() {
        use zbus::zvariant::Type;

        let filters = subtitle_filters();
        assert_eq!(
            filters.signature().to_string(),
            "a(sa(us))",
            "门户的 filters 类型"
        );
        assert_eq!(filters.inner().len(), 1, "只有一个「字幕文件」过滤器");
        assert_eq!(
            <HashMap<String, Value<'_>> as Type>::SIGNATURE.to_string(),
            "a{sv}",
            "选项字典的签名"
        );

        let options = open_options("nova_subtitle_1");
        match options.get("handle_token") {
            Some(Value::Str(token)) => assert_eq!(token.as_str(), "nova_subtitle_1"),
            other => panic!("handle_token 应该是字符串，实际 {other:?}"),
        }
        assert!(
            matches!(options.get("multiple"), Some(Value::Bool(false))),
            "multiple 固定为假"
        );
        assert!(
            matches!(options.get("directory"), Some(Value::Bool(false))),
            "directory 固定为假"
        );
        assert!(
            matches!(options.get("filters"), Some(Value::Array(_))),
            "要有字幕过滤器"
        );
    }

    /// 错误归类必须是**静态**字符串：`zbus::Error` 的 `Display` 里可能有路径。
    #[test]
    fn error_classes_are_static_tags() {
        let path = "/home/somebody/private/nova-秘密字幕.srt";
        let cases = [
            zbus::Error::InputOutput(std::sync::Arc::new(std::io::Error::other(path))),
            zbus::Error::FDO(Box::new(zbus::fdo::Error::Failed(path.to_owned()))),
            zbus::Error::Failure(path.to_owned()),
        ];
        for error in &cases {
            let class = error_class(error);
            assert!(
                !class.contains('/') && !class.contains("srt"),
                "归类里不许出现路径：{class}"
            );
            assert!(
                class.chars().all(|c| c.is_ascii_lowercase() || c == '-'),
                "归类是固定的短标签：{class}"
            );
        }
        assert_eq!(
            error_class(&zbus::Error::FDO(Box::new(zbus::fdo::Error::Failed(
                path.to_owned()
            )))),
            "failed"
        );
        // 门户整次调用被拒：按错误**名**归类，自由文本（可能含路径）不看。
        assert_eq!(
            method_error_class("org.freedesktop.portal.Error.InvalidArgument"),
            "invalid-argument"
        );
        assert_eq!(
            method_error_class("org.freedesktop.portal.Error.Failed"),
            "portal-failed"
        );
        assert_eq!(method_error_class(path), "method-error");
    }

    // ---- 私有总线 + 桩门户：真的走一遍 D-Bus 往返，但不碰用户会话 ----

    /// 一条**私有**总线：自己写的 `dbus-daemon` 配置（独立 socket、独立 `servicedir`），
    /// 用完就杀。
    ///
    /// 用例**绝不连用户自己的会话总线**——那条路上可能真有一个门户，会弹出一个没人点的
    /// 真对话框；私有总线上只有一个我们自己的桩门户。
    struct PrivateBus {
        child: std::process::Child,
        address: String,
        /// 配置文件所在目录：`dbus-daemon` 启动时读它，进程活着期间不能删。
        _config: tempfile::TempDir,
    }

    impl PrivateBus {
        /// 起一条私有总线；`services` 给定时该目录里的 `.service` 文件可被激活。
        /// 本机没有 `dbus-daemon` 时返回 `None`（用例自己声明跳过）。
        fn start(services: Option<&Path>) -> Option<Self> {
            let config_dir = tempfile::tempdir().ok()?;
            let servicedir = match services {
                Some(dir) => format!("  <servicedir>{}</servicedir>\n", dir.display()),
                None => String::new(),
            };
            // 只用最小配置：私有 socket（`tmpdir`）、本机进程用 EXTERNAL 认证、
            // 放开策略（这是测试总线，不是产品策略）。
            let config = format!(
                r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
{servicedir}</busconfig>
"#
            );
            let config_path = config_dir.path().join("bus.conf");
            std::fs::write(&config_path, config).ok()?;
            // stdout 落文件而不是管道：被激活的服务**继承** daemon 的 stdout，管道读端一旦
            // 被丢掉，那个进程写 stdout 就是 EPIPE（Rust 侧直接 panic，退出码 101）——
            // 而激活目标正是测试二进制自己。文件不会。
            let log_path = config_dir.path().join("daemon.log");
            let stdout = std::fs::File::create(&log_path).ok()?;
            let mut child = std::process::Command::new("dbus-daemon")
                .args([
                    "--config-file",
                    &config_path.to_string_lossy(),
                    "--nofork",
                    "--print-address=1",
                ])
                .stdout(std::process::Stdio::from(stdout))
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok()?;
            // 等 daemon 把地址写进日志（正常是立刻，最多等 5 秒）。
            let mut address = String::new();
            for _ in 0..500 {
                address = std::fs::read_to_string(&log_path).unwrap_or_default();
                let first = address.lines().next().unwrap_or_default().trim().to_owned();
                if !first.is_empty() {
                    address = first;
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if address.is_empty() {
                let _ = child.kill();
                return None;
            }
            Some(Self {
                child,
                address,
                _config: config_dir,
            })
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// 桩门户收到 `OpenFile` 之后做的事（回执的几种时序 / 作恶方式）。
    enum Reply {
        /// 在 `OpenFile` 返回**之前**就发回执（"早到信号"）。
        Early(u32, Vec<String>),
        /// 先返回 handle，回执由用例在稍后触发（正常时序）。
        Deferred(u32, Vec<String>),
        /// 什么都不发：钉住有限超时。
        Silent,
        /// `OpenFile` 直接报错，错误文本里带一个路径。
        Error,
        /// 另一个连接先发一条伪造的 `Response(0, …)`，门户本人随后发"取消"。
        Spoofed(String),
    }

    /// 已经准备好的一条 `Response` 信号（发出去就完事）。
    struct DeferredReply {
        connection: Connection,
        destination: Option<String>,
        path: String,
        code: u32,
        uris: Vec<String>,
    }

    impl DeferredReply {
        async fn send(self) {
            let mut results: HashMap<&str, Value<'_>> = HashMap::new();
            if !self.uris.is_empty() {
                results.insert("uris", Value::from(self.uris));
            }
            let sent = self
                .connection
                .emit_signal(
                    self.destination.as_deref(),
                    self.path.as_str(),
                    REQUEST_IFACE,
                    "Response",
                    &(self.code, results),
                )
                .await;
            assert!(sent.is_ok(), "发回执失败：{sent:?}");
        }
    }

    /// 只实现门户的 `FileChooser.OpenFile`：算出请求对象路径，按 [`Reply`] 发回执。
    struct StubPortal {
        connection: Connection,
        reply: Reply,
        outbox: std::sync::Arc<std::sync::Mutex<Option<DeferredReply>>>,
        rogue: Option<Connection>,
    }

    #[zbus::interface(name = "org.freedesktop.portal.FileChooser")]
    impl StubPortal {
        async fn open_file(
            &self,
            #[zbus(header)] header: zbus::message::Header<'_>,
            _parent_window: String,
            _title: String,
            options: HashMap<String, OwnedValue>,
        ) -> zbus::fdo::Result<OwnedObjectPath> {
            let token = options
                .get("handle_token")
                .and_then(|value| String::try_from(value.clone()).ok())
                .unwrap_or_else(|| "nova_subtitle_unknown".to_owned());
            let caller = header
                .sender()
                .map(|name| name.to_string())
                .unwrap_or_default();
            let path = request_path(&caller, &token);
            let destination = Some(caller);
            let reply_for = |connection: Connection, code: u32, uris: Vec<String>| DeferredReply {
                connection,
                destination: destination.clone(),
                path: path.clone(),
                code,
                uris,
            };
            match &self.reply {
                Reply::Early(code, uris) => {
                    reply_for(self.connection.clone(), *code, uris.clone())
                        .send()
                        .await;
                }
                Reply::Deferred(code, uris) => {
                    *self.outbox.lock().expect("锁") =
                        Some(reply_for(self.connection.clone(), *code, uris.clone()));
                }
                Reply::Spoofed(forged) => {
                    let rogue = self.rogue.as_ref().expect("伪造连接");
                    reply_for(rogue.clone(), 0, vec![forged.clone()])
                        .send()
                        .await;
                    reply_for(self.connection.clone(), 1, Vec::new())
                        .send()
                        .await;
                }
                Reply::Silent => {}
                Reply::Error => {
                    return Err(zbus::fdo::Error::Failed(
                        "/home/somebody/private/nova-秘密字幕.srt: 拒绝".to_owned(),
                    ));
                }
            }
            OwnedObjectPath::try_from(path)
                .map_err(|error| zbus::fdo::Error::Failed(error.to_string()))
        }
    }

    /// 私有总线 + 桩门户上跑一次 `pick_with`；本机没有 `dbus-daemon` 时返回 `None`。
    fn run_portal_case(reply: Reply, timeout: Duration) -> Option<PickOutcome> {
        let bus = PrivateBus::start(None)?;
        let deferred = matches!(reply, Reply::Deferred(..));
        let outbox = std::sync::Arc::new(std::sync::Mutex::new(None));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio 运行时");
        Some(runtime.block_on(async move {
            let client = zbus::connection::Builder::address(bus.address.as_str())
                .expect("总线地址")
                .build()
                .await
                .expect("客户端连接");
            let rogue = match &reply {
                Reply::Spoofed(_) => Some(
                    zbus::connection::Builder::address(bus.address.as_str())
                        .expect("总线地址")
                        .build()
                        .await
                        .expect("伪造连接"),
                ),
                _ => None,
            };
            let portal = zbus::connection::Builder::address(bus.address.as_str())
                .expect("总线地址")
                .build()
                .await
                .expect("桩门户连接");
            portal.request_name(PORTAL_DEST).await.expect("门户总线名");
            portal
                .object_server()
                .at(
                    PORTAL_OBJECT,
                    StubPortal {
                        connection: portal.clone(),
                        reply,
                        outbox: outbox.clone(),
                        rogue,
                    },
                )
                .await
                .expect("导出 FileChooser");

            let pick = tokio::spawn({
                let client = client.clone();
                async move { pick_with(&client, "nova_subtitle_test", timeout).await }
            });
            if deferred {
                // 等桩门户真的收到 `OpenFile`（它把"发回执"的工具放进 outbox）。
                let mut waited = 0u64;
                let pending = loop {
                    if let Some(pending) = outbox.lock().expect("锁").take() {
                        break pending;
                    }
                    assert!(waited < 5_000, "桩门户没有收到 OpenFile");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    waited += 10;
                };
                pending.send().await;
            }
            pick.await.expect("选择任务")
        }))
    }

    /// 成功 + **早到信号**：门户在 `OpenFile` 返回之前就把回执发了；因为我们先订阅
    /// （并且按发送者过滤）再调用，这条回执不能丢。
    #[test]
    fn portal_success_survives_a_response_that_arrives_before_the_handle() {
        let dir = tempfile::tempdir().expect("临时目录");
        let file = dir.path().join("字幕.srt");
        std::fs::write(&file, "1\n00:00:01,000 --> 00:00:02,000\nhi\n").expect("写字幕");
        let Some(outcome) = run_portal_case(
            Reply::Early(0, vec![format!("file://{}", file.display())]),
            Duration::from_secs(5),
        ) else {
            return eprintln!("跳过 portal_success_…：本机没有 dbus-daemon");
        };
        assert_eq!(outcome, PickOutcome::Picked(file));
    }

    /// 取消：`OpenFile` 先返回 handle、回执晚一步到（正常时序）→ `Cancelled`，
    /// 不是失败、也不碰任何状态。
    #[test]
    fn portal_cancel_arriving_after_the_handle_is_cancelled() {
        let Some(outcome) = run_portal_case(Reply::Deferred(1, Vec::new()), Duration::from_secs(5))
        else {
            return eprintln!("跳过 portal_cancel_…：本机没有 dbus-daemon");
        };
        assert_eq!(outcome, PickOutcome::Cancelled);
    }

    /// 没人发回执：必须在**有限**超时后给可读失败，不能把调用方挂住。
    #[test]
    fn portal_silence_times_out() {
        let started = std::time::Instant::now();
        let Some(outcome) = run_portal_case(Reply::Silent, Duration::from_millis(300)) else {
            return eprintln!("跳过 portal_silence_…：本机没有 dbus-daemon");
        };
        assert_eq!(outcome, PickOutcome::Failed(NO_PORTAL));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "超时没生效：{:#?}",
            started.elapsed()
        );
    }

    /// 门户报错（错误文本里带路径）：结局是**静态**文案，路径不进界面、也不进日志。
    #[test]
    fn portal_errors_come_back_as_static_text() {
        let Some(outcome) = run_portal_case(Reply::Error, Duration::from_secs(5)) else {
            return eprintln!("跳过 portal_errors_…：本机没有 dbus-daemon");
        };
        assert_eq!(outcome, PickOutcome::Failed(NO_PORTAL));
        assert!(!NO_PORTAL.contains("srt"));
    }

    // ---- D-Bus 激活：`GetNameOwner` 不触发激活，必须自己 `StartServiceByName` ----

    /// 把「测试二进制自己」写成可激活的门户服务。
    ///
    /// 总线的激活就是 `fork+exec` 一个程序：让 `Exec` 重新拉起本测试二进制，跑那个
    /// `#[ignore]` 的 [`portal_stub_service_process`]——它抢下门户名、导出桩
    /// `FileChooser`，然后一直服务到总线断开。
    fn write_portal_service_file(services: &Path, exe: &Path, exec: Option<&str>) {
        let exec = match exec {
            Some(exec) => exec.to_owned(),
            None => format!(
                "{} --exact player::subtitle_file::tests::portal_stub_service_process --ignored",
                exe.display()
            ),
        };
        std::fs::write(
            services.join("org.freedesktop.portal.Desktop.service"),
            format!("[D-BUS Service]\nName={PORTAL_DEST}\nExec={exec}\n"),
        )
        .expect("写 .service");
    }

    /// 在私有总线上连一个客户端连接（用例自己拿它当"应用"）。
    fn client_on(runtime: &tokio::runtime::Runtime, bus: &PrivateBus) -> Connection {
        runtime
            .block_on(
                zbus::connection::Builder::address(bus.address.as_str())
                    .expect("总线地址")
                    .build(),
            )
            .expect("客户端连接")
    }

    /// **可激活但没在跑**：`GetNameOwner` 只回 `NameHasNoOwner`，必须
    /// `StartServiceByName` 把门户拉起来（桌面常态——`.service` 在、进程没起）。
    ///
    /// 激活目标是测试二进制自己：总线派生一个新进程，它抢下门户名并回一条"选中"。
    #[test]
    fn portal_is_activated_when_nothing_owns_the_name() {
        let Ok(exe) = std::env::current_exe() else {
            return eprintln!("跳过 portal_is_activated_…：拿不到测试二进制路径");
        };
        let services = tempfile::tempdir().expect("service 目录");
        write_portal_service_file(services.path(), &exe, None);
        let Some(bus) = PrivateBus::start(Some(services.path())) else {
            return eprintln!("跳过 portal_is_activated_…：本机没有 dbus-daemon");
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio 运行时");
        let client = client_on(&runtime, &bus);

        let outcome = runtime.block_on(async {
            // 前提：门户**没在跑**（否则这个用例测不到激活，等于白跑）。
            let dbus = zbus::fdo::DBusProxy::new(&client).await.expect("bus proxy");
            let name = zbus::names::BusName::try_from(PORTAL_DEST).expect("总线名");
            assert!(
                matches!(
                    dbus.get_name_owner(name).await,
                    Err(zbus::fdo::Error::NameHasNoOwner(_))
                ),
                "用例前提：激活前门户不该有 owner"
            );
            pick_with(&client, "nova_subtitle_activated", Duration::from_secs(30)).await
        });
        match outcome {
            PickOutcome::Picked(path) => {
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default();
                assert!(
                    name.starts_with("nova-activated-") && name.ends_with(".srt"),
                    "选中的应该是激活起来的桩门户给的文件：{name}"
                );
                assert!(path.is_file(), "桩门户给的文件要真的在盘上");
                let _ = std::fs::remove_file(&path);
            }
            other => panic!("激活后应该能选到文件，实际 {other:?}"),
        }
    }

    /// **确实没装**：`servicedir` 里没有门户的 `.service`，激活只能回 `ServiceUnknown` →
    /// 可读失败，且**有界**（不挂住）。
    ///
    /// 同时塞一个别的服务，证明这个 `servicedir` 真的生效了（否则"未安装"可能只是配置
    /// 没读到，用例就成了假绿）。
    #[test]
    fn uninstalled_portal_fails_fast_after_activation() {
        let services = tempfile::tempdir().expect("service 目录");
        std::fs::write(
            services.path().join("com.example.NotAPortal.service"),
            "[D-BUS Service]\nName=com.example.NotAPortal\nExec=/bin/false\n",
        )
        .expect("写占位 .service");
        let Some(bus) = PrivateBus::start(Some(services.path())) else {
            return eprintln!("跳过 uninstalled_portal_…：本机没有 dbus-daemon");
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio 运行时");
        let client = client_on(&runtime, &bus);
        let started = std::time::Instant::now();
        let outcome = runtime.block_on(async {
            let dbus = zbus::fdo::DBusProxy::new(&client).await.expect("bus proxy");
            let activatable = dbus.list_activatable_names().await.expect("可激活清单");
            assert!(
                activatable
                    .iter()
                    .any(|name| name.as_str() == "com.example.NotAPortal"),
                "私有总线没有读到我们的 servicedir：{activatable:?}"
            );
            assert!(
                !activatable.iter().any(|name| name.as_str() == PORTAL_DEST),
                "这个用例要的是「门户没装」"
            );
            pick_with(&client, "nova_subtitle_missing", Duration::from_secs(10)).await
        });
        assert_eq!(outcome, PickOutcome::Failed(NO_PORTAL));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "激活失败也要有界：{:#?}",
            started.elapsed()
        );
    }

    /// `.service` 在、但 `Exec` 起不来（半装坏的环境）：激活报错 → 同样是有界失败。
    #[test]
    fn broken_portal_service_still_reports_unavailable() {
        let Ok(exe) = std::env::current_exe() else {
            return eprintln!("跳过 broken_portal_…：拿不到测试二进制路径");
        };
        let services = tempfile::tempdir().expect("service 目录");
        write_portal_service_file(services.path(), &exe, Some("/bin/false"));
        let Some(bus) = PrivateBus::start(Some(services.path())) else {
            return eprintln!("跳过 broken_portal_…：本机没有 dbus-daemon");
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio 运行时");
        let client = client_on(&runtime, &bus);
        let started = std::time::Instant::now();
        let outcome = runtime.block_on(pick_with(
            &client,
            "nova_subtitle_broken",
            Duration::from_secs(10),
        ));
        assert_eq!(outcome, PickOutcome::Failed(NO_PORTAL));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "激活失败不该把选择挂住：{:#?}",
            started.elapsed()
        );
    }

    /// 被总线激活时才会跑到这里：抢下 `org.freedesktop.portal.Desktop`、导出桩
    /// `FileChooser`，回一条 `Response(0, {uris:[自己写的临时 .srt]})`；总线断开就退出
    /// （再留 120s 兜底，不漏孤儿进程）。
    #[test]
    #[ignore = "由 D-Bus 激活时单独拉起，正常测试不跑"]
    fn portal_stub_service_process() {
        // 只认总线激活注入的 `DBUS_STARTER_ADDRESS`：**不**回退到
        // `DBUS_SESSION_BUS_ADDRESS`——那样有人在真桌面上跑 `--ignored` 时，这个桩
        // 就会去抢用户会话总线上的门户名字（真门户没起时还会抢到手），冒充 120s。
        let Ok(address) = std::env::var("DBUS_STARTER_ADDRESS") else {
            return;
        };
        let file = std::env::temp_dir().join(format!("nova-activated-{}.srt", std::process::id()));
        std::fs::write(&file, "1\n00:00:01,000 --> 00:00:02,000\nhi\n").expect("写字幕");
        let uri = format!("file://{}", file.display());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio 运行时");
        runtime.block_on(async move {
            let connection = zbus::connection::Builder::address(address.as_str())
                .expect("总线地址")
                .build()
                .await
                .expect("连上激活总线");
            connection
                .request_name(PORTAL_DEST)
                .await
                .expect("门户总线名");
            connection
                .object_server()
                .at(
                    PORTAL_OBJECT,
                    StubPortal {
                        connection: connection.clone(),
                        reply: Reply::Early(0, vec![uri]),
                        outbox: std::sync::Arc::new(std::sync::Mutex::new(None)),
                        rogue: None,
                    },
                )
                .await
                .expect("导出 FileChooser");
            // 总线断开（父用例结束、daemon 被杀）时这个流会结束；120s 只是兜底。
            let mut stream = MessageStream::from(connection.clone());
            let _ = tokio::time::timeout(Duration::from_secs(120), async {
                while stream.next().await.is_some() {}
            })
            .await;
        });
        let _ = std::fs::remove_file(&file);
    }

    /// 伪造回执：另一个连接往**同一个**请求路径发 `Response(0, {uris:[真字幕]})`，
    /// 门户本人随后发"取消"。只认门户发送者 → 结局必须是取消；没有发送者过滤就会是
    /// `Picked(伪造的那个文件)`（等于让任意本机进程替用户选文件）。
    #[test]
    fn forged_responses_from_other_senders_are_ignored() {
        let dir = tempfile::tempdir().expect("临时目录");
        let forged = dir.path().join("伪造.srt");
        std::fs::write(&forged, "1\n").expect("写字幕");
        let Some(outcome) = run_portal_case(
            Reply::Spoofed(format!("file://{}", forged.display())),
            Duration::from_secs(5),
        ) else {
            return eprintln!("跳过 forged_…：本机没有 dbus-daemon");
        };
        assert_eq!(
            outcome,
            PickOutcome::Cancelled,
            "只认门户本人发的回执（伪造的 Picked 必须被丢掉）"
        );
    }
}
