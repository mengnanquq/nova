#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# 起一个真实的 Jellyfin 用于阶段 2 的集成测试（不是 mock）。
#
#   scripts/jellyfin-dev.sh up      启动、完成初始化、生成样片、确保 Movies 库在且扫描，打印 NOVA_JELLYFIN_* 环境变量
#   scripts/jellyfin-dev.sh env     只打印环境变量（容器需已在跑）
#   scripts/jellyfin-dev.sh down    停止并保留数据
#   scripts/jellyfin-dev.sh reset   停止并删除数据（下次 up 会重新初始化）
#
# 数据目录：.dev/jellyfin（已 gitignore）。端口默认 18096，避开用户自己的 8096。
# 容器以当前 uid/gid 运行，避免 .dev 下出现 root 所有、删不掉的配置文件。
#
# `up` 是幂等的：每次都会（重新）确认容器在跑、Movies 库存在且指向容器内 /media、
# 样片存在且时长够 live 用例用。库被手工删掉时 `up` 会补建并重新扫描。

set -euo pipefail

NAME=nova-jellyfin
PORT="${NOVA_JELLYFIN_PORT:-18096}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DATA="$ROOT/.dev/jellyfin"
MEDIA="$ROOT/target/testdata"
# 容器里看到的媒体目录。建库时**必须**传容器内路径：宿主路径在容器里不存在，
# Jellyfin 会照收这个库但扫出 0 个条目（症状：up 之后 Items 一直为空）。
CONTAINER_MEDIA="/media"
# 样片时长要满足所有 live 用例：Jellyfin 侧最长的是
# `live_first_frame_hwdec_tracks_seek`（播到 2.5s，再 seek 到 2500ms 的中点）。
# 10 秒留足余量，也覆盖纯本地素材用例里最长的 8 秒（那些用例自己生成，不用这份）。
CLIP_SECONDS=10
CLIP_NAME="testsrc_1080p60_${CLIP_SECONDS}s.mp4"
USER_NAME="nova"
PASSWORD="nova-dev-pass"
LIBRARY="Movies"
BASE="http://127.0.0.1:$PORT"
IMAGE="jellyfin/jellyfin:latest"

auth_header() {
  echo "Authorization: MediaBrowser Client=\"NovaDev\", Device=\"ci\", DeviceId=\"nova-dev\", Version=\"0.1.0\""
}

wait_ready() {
  # 不要用日志判断：`docker start` 之后旧日志里就有 "Startup complete"，
  # 而服务器稳定运行一段时间后那条日志又会滚出尾部，两头都会骗人。
  # 可靠信号是 HTTP：启动中 `/Users` 会返回 503（Kestrel 还没接管），就绪后是 401/200。
  local public users
  for _ in $(seq 1 180); do
    public=$(curl -fsS --max-time 2 "$BASE/System/Info/Public" 2>/dev/null || true)
    if python3 -c 'import sys,json; sys.exit(0 if json.load(sys.stdin).get("Version") else 1)' <<<"$public" 2>/dev/null; then
      users=$(curl -sS -o /dev/null -w '%{http_code}' --max-time 2 "$BASE/Users" 2>/dev/null || echo 000)
      case "$users" in
        503|000|"") : ;;
        *) return 0 ;;
      esac
    fi
    sleep 1
  done
  echo "Jellyfin 180s 内没有就绪，看 docker logs $NAME" >&2
  return 1
}

# GET /Startup/User 会触发 _userManager.InitializeAsync() 创建首个用户；
# POST /Startup/User 只负责给它改名和设密码（用户不存在时返回 404）。
# 顺序错了就会卡在 "404 Not Found" —— 这是 Jellyfin 12 的行为。
bootstrap() {
  local completed
  completed=$(curl -fsS "$BASE/System/Info/Public" |
    python3 -c 'import sys,json;print(json.load(sys.stdin).get("StartupWizardCompleted",False))')

  if [ "$completed" != "True" ]; then
    curl -fsS "$BASE/Startup/User" -H "$(auth_header)" >/dev/null
    curl -fsS -X POST "$BASE/Startup/User" \
      -H "$(auth_header)" -H 'Content-Type: application/json' \
      -d "{\"Name\":\"$USER_NAME\",\"Password\":\"$PASSWORD\"}" >/dev/null
    curl -fsS -X POST "$BASE/Startup/Complete" -H "$(auth_header)" >/dev/null
  fi

  token=$(authenticate) || {
    echo "认证失败：用户 $USER_NAME 不存在或密码不对。试 scripts/jellyfin-dev.sh reset" >&2
    return 1
  }

  ensure_library

  # 等扫描出条目（最多 60s）。
  for _ in $(seq 1 60); do
    local count
    count=$(curl -fsS "$BASE/Items?Recursive=true&IncludeItemTypes=Movie&Limit=1" \
      -H "Authorization: MediaBrowser Token=\"$token\"" |
      python3 -c 'import sys,json;print(json.load(sys.stdin).get("TotalRecordCount",0))' 2>/dev/null || echo 0)
    [ "$count" -gt 0 ] && break
    curl -fsS -X POST "$BASE/Library/Refresh" -H "Authorization: MediaBrowser Token=\"$token\"" >/dev/null 2>&1 || true
    sleep 1
  done
}

# 部分条目路径（`Locations`）；库不存在时返回空。
library_paths() {
  curl -fsS "$BASE/Library/VirtualFolders" \
    -H "Authorization: MediaBrowser Token=\"$token\"" |
    python3 -c 'import sys,json
name=sys.argv[1]
for folder in json.load(sys.stdin):
    if folder.get("Name")==name:
        print("\n".join(folder.get("Locations") or []))' "$LIBRARY"
}

create_library() {
  # 必须传容器内路径（/media）；用 --data-urlencode 避免斜杠被当成查询串分隔。
  curl -fsS -X POST -G "$BASE/Library/VirtualFolders" \
    -H "Authorization: MediaBrowser Token=\"$token\"" \
    --data-urlencode "name=$LIBRARY" \
    --data-urlencode "collectionType=movies" \
    --data-urlencode "refreshLibrary=true" \
    --data-urlencode "paths=$CONTAINER_MEDIA" >/dev/null
}

# 每次 `up` 都走一遍：容器与数据都在时，建库接口会报错（库已存在），
# 所以先查虚拟文件夹；库不在（被手工删了 / 首次）就补建，路径不对就重建。
ensure_library() {
  local paths
  paths=$(library_paths 2>/dev/null || true)
  if [ -z "$paths" ]; then
    echo "建 Movies 库（$CONTAINER_MEDIA）…" >&2
    create_library
    return 0
  fi
  if ! grep -qxF "$CONTAINER_MEDIA" <<<"$paths"; then
    echo "Movies 库的路径是 [$(tr '\n' ' ' <<<"$paths")]，不是 $CONTAINER_MEDIA；重建…" >&2
    curl -fsS -X DELETE -G "$BASE/Library/VirtualFolders" \
      -H "Authorization: MediaBrowser Token=\"$token\"" \
      --data-urlencode "name=$LIBRARY" >/dev/null || true
    create_library
    return 0
  fi
  echo "Movies 库已存在且指向 $CONTAINER_MEDIA" >&2
}

# 样片：live 用例要 1080p60 + 音轨（`pick_item` 按名字里的 `1080p60` 挑条目，
# `live_first_frame_hwdec_tracks_seek` 断言 tracks_audio >= 1）。
# 只在缺失时生成：一份 10 秒 1080p60 有几十 MB，每次 up 重生成只是白等。
ensure_media() {
  mkdir -p "$MEDIA"
  local clip="$MEDIA/$CLIP_NAME"
  if [ -s "$clip" ]; then
    echo "样片已在：$clip" >&2
    return 0
  fi
  command -v ffmpeg >/dev/null || {
    echo "缺 ffmpeg，无法生成 live 测试样片（$CLIP_NAME）" >&2
    exit 69
  }
  echo "生成样片 $CLIP_NAME（${CLIP_SECONDS}s 1080p60 + 音轨）…" >&2
  ffmpeg -v error -f lavfi -i "testsrc=duration=$CLIP_SECONDS:size=1920x1080:rate=60" \
    -f lavfi -i "sine=frequency=440:duration=$CLIP_SECONDS" \
    -c:v libx264 -preset veryfast -crf 28 -pix_fmt yuv420p \
    -c:a aac -b:a 128k -shortest -movflags +faststart -y "$clip"
}

authenticate() {
  curl -fsS -X POST "$BASE/Users/AuthenticateByName" \
    -H "$(auth_header)" -H 'Content-Type: application/json' \
    -d "{\"Username\":\"$USER_NAME\",\"Pw\":\"$PASSWORD\"}" |
    python3 -c 'import sys,json;print(json.load(sys.stdin)["AccessToken"])'
}

print_env() {
  cat <<EOF
export NOVA_JELLYFIN_URL=$BASE
export NOVA_JELLYFIN_USER=$USER_NAME
export NOVA_JELLYFIN_PASS=$PASSWORD
export NOVA_JELLYFIN_LIBRARY=$LIBRARY
EOF
}

# 容器以 root 启动过一次就会在 .dev 下留下宿主删不掉的 root 文件，
# 所以清理借同镜像跑一次 root 的 rm。
wipe_data() {
  rm -rf "$DATA" 2>/dev/null || true
  if [ -d "$DATA" ]; then
    docker run --rm -v "$ROOT/.dev:/d" --entrypoint sh "$IMAGE" -c 'rm -rf /d/jellyfin'
  fi
}

case "${1:-up}" in
  up)
    command -v docker >/dev/null || { echo "需要 docker" >&2; exit 69; }
    if ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
      echo "拉取 $IMAGE ..." >&2
      docker pull "$IMAGE" >/dev/null
    fi
    ensure_media
    mkdir -p "$DATA/config" "$DATA/cache"
    docker rm -f "$NAME" >/dev/null 2>&1 || true
    docker run -d --name "$NAME" \
      --user "$(id -u):$(id -g)" \
      -p "127.0.0.1:$PORT:8096" \
      -v "$DATA/config:/config" \
      -v "$DATA/cache:/cache" \
      -v "$MEDIA:$CONTAINER_MEDIA:ro" \
      -e JELLYFIN_PublishedServerUrl="$BASE" \
      "$IMAGE" >/dev/null
    wait_ready
    bootstrap
    print_env
    ;;
  env)
    wait_ready
    print_env
    ;;
  down)
    docker stop "$NAME" >/dev/null 2>&1 || true
    echo "已停止（数据保留在 $DATA）"
    ;;
  reset)
    docker rm -f "$NAME" >/dev/null 2>&1 || true
    wipe_data
    echo "已删除容器与 $DATA"
    ;;
  *)
    echo "用法: $0 {up|env|down|reset}" >&2
    exit 64
    ;;
esac
