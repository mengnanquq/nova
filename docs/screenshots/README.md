# 截图

README 里用的界面截图，都是应用**自己**拍的（窗口 back buffer / 离屏渲染），
不依赖 screencopy 协议，也不会抓到别人的窗口。

| 文件 | 页面 | 说明 |
|---|---|---|
| `home.jpg` | 首页 | 主推大图 + 「继续观看」「最近添加」两行（纵向滚过一屏，让整行海报露出来） |
| `library.jpg` | 媒体库 | 「海外电影」库的网格，海报齐全，带数量与排序按钮 |
| `detail.jpg` | 详情页 | 电影详情：背景大图、简介、播放 / 我的列表、播放版本下拉 |
| `search.jpg` | 搜索页 | 查询词「蜘蛛侠」，本地缓存立即出结果 |
| `series.jpg` | 剧集详情 | 「鬼灭之刃」：hero 的「播放 第1季第1集」+ 选集面板（季选择器、集行缩略图与进度） |
| `player.jpg` | 播放页 | 播到 70%，控制层可见（进度条、音量、字幕、音轨、倍速、全屏） |

图片从 1920×1052 的原始截图缩到 1440 宽、转 JPEG（质量 86，`-strip`），
每张 90–180 KB，六张合计约 850 KB。

## 重新生成

需要一台连着媒体服务器的开发机（截图里的数据来自真实服务器缓存，不是构造的 mock），
并且装了 `socat`：

```bash
cargo build --release -p nova-app
./target/release/nova-desktop --debug-socket /tmp/nova.sock &

S=/tmp/nova.sock
send() { printf '%s\n' "$1" | socat - UNIX-CONNECT:$S; }
shot() { send "{\"cmd\":\"screenshot\",\"path\":\"$1\"}"; }

# 窗口尺寸用调试通道设（没有 --window-size 启动参数），设完等重排结算
send '{"cmd":"resize","width":1920,"height":1080}'
send '{"cmd":"wait","ms":500}'

# 首页：先往下滚 260px，让「继续观看」整行进入窗口
send '{"cmd":"scroll","x":960,"y":700,"dy":-260}'
shot /tmp/home.png

# 媒体库：切到海报齐全的那个库
send '{"cmd":"tab","library":"<媒体库 id>"}'
shot /tmp/library.png

# 详情页 / 搜索页
send '{"cmd":"open","item":"<条目 id>"}'
send '{"cmd":"wait","ms":800}'
shot /tmp/detail.png
send '{"cmd":"search","term":"蜘蛛侠","page":true}'
send '{"cmd":"wait","ms":800}'
shot /tmp/search.png

# 剧集详情：open 一个**剧集**条目，等缩略图落地再截（集行没有缩略图时文字顶格，
# 看着像没加载完）；选集面板在 hero 下方，1024 以上的窗口能一屏带到前两集
send '{"cmd":"open","item":"<剧集 id>"}'
send '{"cmd":"wait","ms":2000}'
shot /tmp/series.png

# 播放页：open 后按 Enter 起播（先 view 确认焦点在播放入口），
# 控制层 3 秒无输入就隐藏，所以截之前先 `key Down` 唤醒
send '{"cmd":"open","item":"<条目 id>"}'
send '{"cmd":"key","key":"Enter"}'
send '{"cmd":"wait","ms":2500}'
send '{"cmd":"key","key":"Down"}'
shot /tmp/player.png

send '{"cmd":"quit"}'
```

`screenshot` 命令是异步的（等文件出现即可），窗口坐标与目标清单见
[`../debugging.md`](../debugging.md)。缩放与压缩：

```bash
for n in home library detail series search player; do
  magick /tmp/$n.png -resize 1440x -strip -quality 86 -sampling-factor 4:2:0 -interlace JPEG \
    docs/screenshots/$n.jpg
done
```

截图里出现的是开发机上那份缓存里的媒体库、海报与片名。换图时顺手挑一屏**没有**
缺海报占位卡（灰底大写字母）的库，占位卡看着像加载失败。
