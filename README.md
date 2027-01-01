<div align="center">
  <img src="docs/assets/logo.svg" alt="TV Buddy 台标" width="88" height="88" />
  <h1>TV Buddy</h1>
</div>

> 自托管的 IPTV 代理服务。带网页管理面板，单二进制部署，静态 musl 编译。

[![Release](https://img.shields.io/github/v/release/HasonHuang/TV-Buddy?logo=github)](https://github.com/HasonHuang/TV-Buddy/releases/latest)
[![CI](https://github.com/HasonHuang/TV-Buddy/actions/workflows/ci.yml/badge.svg)](https://github.com/HasonHuang/TV-Buddy/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-linux--amd64%20%7C%20linux--arm64-lightgrey.svg)](#支持平台)
[![Rust](https://img.shields.io/badge/rust-2021-orange.svg)](https://www.rust-lang.org/)

TV Buddy 把上游 IPTV 直播源转成你自己的订阅地址。它改写、缓存、再分发 HLS/DASH 流，并提供工程单、录制、回看、台标库、安全管控与备份恢复。

服务只用一个二进制运行。Linux 版本静态链接。前端资源内嵌在二进制中，不需要 Node 或数据库。默认监听 `9900` 端口。

- **行为兼容**：配置键面、面板接口与播放链路对齐闭源 IPTV Proxy v0.8.2。可直接替换运行。
- **低配置可跑**：1 vCPU / 128 MB 内存 / 1 GB 磁盘即可运行，配合前置 CDN 承载多观众。见 [低配置部署](docs/design/18-low-spec-deployment.md)。

---

## 目录

- [功能](#功能)
- [支持平台](#支持平台)
- [快速开始](#快速开始)
- [首次使用](#首次使用)
- [配置](#配置)
- [低配置部署](#低配置部署)
- [命令行管理](#命令行管理)
- [从源码构建](#从源码构建)
- [测试](#测试)
- [接口](#接口)
- [文档](#文档)
- [已知限制](#已知限制)
- [贡献](#贡献)
- [免责声明](#免责声明)
- [许可证](#许可证)

---

## 功能

### 直播分发

| 能力 | 说明 |
| --- | --- |
| 六种工作模式 | `proxy`、`redirect`、`rewrite`、`passthrough`、`remux`、`dash`。分组设默认值，频道可单独覆盖 |
| 协议 | HLS（`.m3u8`）、DASH（`.mpd`）、MPEG-TS |
| 切片缓存 | 磁盘与内存索引可限，按频道设上限 |
| 切片伪装 | 切片路径改名，不暴露上游地址 |
| 订阅聚合 | 合并多个远端订阅源，支持过滤、`*`/`?` 通配符与位置 |
| 托管同步 | 定时抓取远端 M3U，物化为分组与频道。可管理、可授权、可进 EPG |
| 预取 | 开播前预取首批切片，减少首帧等待 |
| 探测下线 | 分组或频道可开「探测失败下线」。失败的频道不进订阅，成功后自动恢复 |
| CDN 兜底 | 响应头加缓存策略，空响应不落 CDN |

### 节目单（EPG）

- 源管理：面板「节目指南 → EPG 源」。一个源可挂多个 URL，按优先级合并。
- 单个 URL 可设 User-Agent 与请求头。源可设刷新间隔、优先级与启用开关。
- 健康状态：每个源与每个 URL 显示最近一次采集结果、频道数、节目数与覆盖时间。
- 绑定：源刷新后按频道 ID 或显示名精确匹配。未匹配的频道可在「频道绑定」手动选择。
- 绑定可复用其他频道的 EPG。手工绑定优先于自动绑定。
- 关键字规则：节目标题命中关键字时自动开始、停止或录制。
- 规则条件支持全部满足、任一满足、全部不满足，可嵌套。
- 采集：XML 源与脚本源。
- 翻译：接 MTranServer，批量翻译标题与描述。
- 输出：`/sub/<令牌>/epg.xml`，面板「节目指南」。
- 订阅注入：开启后自动写入 `x-tvg-url`。

### 录制与回看

- 定时录制：按时间窗自动录制，产出入库。
- HLS 与 DASH：DASH 录制用 ffmpeg `-c copy` 并轨，产出 MKV。
- 本地回看：把录制产物转成可播放的清单。
- 时移：按 `playseek` 区间回放已录制的切片。

### 面板与运维

- 12 个管理分区，另有独立台标库与解封页面。
- 设备凭证：每个设备一个订阅凭证。新建时可自定义；建成后不可修改。
- 台标库：上传、重命名、按名称相似度推荐、批量应用。
- 素材：视频与字幕上传，ffmpeg 状态检测。
- 安全：播放 Token 查看与轮换、IP 统计、封禁解封。
- 备份：一键导出 gzip(tar)，一键回滚。
- 多 VPS：通过分享密钥同步 Token 与封禁表。
- 观测：运行指标、运行日志、缓存占用。
- 交互式 CLI：启停、改端口、改口令、更新、重装、卸载。

---

## 支持平台

| 平台 | 架构 | 产物 | 服务管理 |
| --- | --- | --- | --- |
| Linux | amd64（x86_64） | 静态 musl 二进制 | systemd / OpenRC |
| Linux | arm64（aarch64） | 静态 musl 二进制 | systemd / OpenRC |
| macOS | arm64（Apple Silicon） | 原生 Mach-O 二进制 | 手动运行 / launchd |

Linux 版本是静态链接的 musl 二进制。macOS 版本是系统原生二进制。

以下能力为可选，用到时才需要：

| 依赖 | 用于 |
| --- | --- |
| `ffmpeg` | DASH 录制、素材转换 |
| `ffprobe` | 分辨率识别 |
| systemd 或 OpenRC | Linux 开机自启（安装脚本自动选择） |
| NGINX | 反向代理，可选。安装脚本可代装 |
| Python 3 | EPG 脚本源（默认命令名 `python3`） |

面板可以安装 ffmpeg 与 ffprobe。打开「系统状态」或「视频素材」页，点「安装 ffmpeg / ffprobe」。
安装到数据库目录的 `tools/ffmpeg` 与 `tools/ffprobe`，不需要 root。
面板安装的版本优先于系统 `PATH`。删除后回退系统版本。
下载源是 `eugeneware/ffmpeg-static` 的静态构建，GPLv3。
镜像可用 `TV_BUDDY_FFMPEG_BASE_URL` 覆盖。

### macOS arm64

发布包只含二进制和运行说明，不含 `install.sh`。`install.sh` 只支持 Linux。

```bash
tar -xzf tv-buddy-<version>-macos-arm64.tar.gz
cd tv-buddy-<version>-macos-arm64
xattr -d com.apple.quarantine ./tv-buddy   # 未签名，首次运行需要
./tv-buddy ./tv-buddy.db
```

限制：

- 包未签名。macOS 会被 Gatekeeper 拦截。
- 不注册系统服务。需要开机自启时用 launchd。
- EPG 脚本默认调用 `python3`。请安装 Python，并确保命令名是 `python3`，或修改脚本配置。
- Docker 镜像仍是 Linux。macOS 的 Docker Desktop 运行 `linux/arm64` 镜像；Windows 主机可用 Docker Desktop 运行 `linux/amd64` 镜像，但本项目不提供 Windows 原生二进制。

---

## 快速开始

### 一键安装（推荐）

```bash
curl -fsSL https://raw.githubusercontent.com/HasonHuang/TV-Buddy/main/install.sh | sh
```

脚本按如下步骤工作：

1. 读取 `uname -m`，选 `amd64` 或 `arm64`。
2. 从最新 Release 下载 `tv-buddy-<version>-linux-<arch>.tar.gz`。
3. 校验同名 `.sha256` 文件。
4. 解包到 `/opt/tv-buddy`。
5. 注册 systemd 或 OpenRC 服务。
6. 启动服务。

安装前会询问两件事：是否使用低配参数，是否安装 NGINX。回答 `y` 表示是，回车或 `n` 表示否。
NGINX 选 `y` 时，脚本用系统包管理器安装 NGINX（apk、apt、dnf、yum），
把反向代理配置写为默认站点，并把原配置备份为 `<文件>.bak.<时间>`。
配置校验失败时恢复原配置。

装完就能打开面板。加 `--no-start` 可只装不启动。

指定版本或仓库：

```bash
sudo sh install.sh --version v2026.0.0
sudo sh install.sh --version v2026.0.0 --repo HasonHuang/TV-Buddy
```

> 预发布 tag（带 `-beta`、`-rc` 等后缀）不会被 GitHub 的 `/releases/latest` 选中。仓库里只有预发布版本时，脚本自动退回最新一条 Release，并在下载前打印提示。

### 手动安装

```bash
# 1) 下载并解包
tar -xzf tv-buddy-<version>-linux-arm64.tar.gz
cd tv-buddy-<version>-linux-arm64

# 2) 安装（包内自带 install.sh，不再下载）
sudo ./install.sh
```

### 更多安装方式

| 场景 | 命令 |
| --- | --- |
| 从仓库本地构建包安装 | `sudo ./install.sh --local` |
| 指定归档 | `sudo ./install.sh --archive dist/tv-buddy-<version>-linux-arm64.tar.gz` |
| 指定 URL | `sudo ./install.sh --archive https://example.com/pkg.tar.gz` |
| 只装文件，不注册服务 | `./install.sh --prefix "$HOME/tv-buddy" --no-service` |
| 自定义目录并启动 | `sudo ./install.sh --prefix /srv/tv-buddy` |
| 只装不启动 | `sudo ./install.sh --no-start` |

`install.sh` 选项：

| 选项 | 说明 |
| --- | --- |
| `--prefix <目录>` | 安装目录。默认 `/opt/tv-buddy` |
| `--archive <路径或 URL>` | 指定 tar.gz 安装包 |
| `--version <tag>` | 从 Release 装指定版本。默认最新 |
| `--repo <owner/name>` | Release 所在仓库。默认内置 |
| `--local` | 不从 Release 下载，改用本地 `dist/` 中的包 |
| `--no-service` | 不注册 systemd/OpenRC 服务 |
| `--no-link` | 不创建命令软链 |
| `--no-start` | 安装后不启动服务 |
| `--low-spec` | 写入低配参数：省内存、省 CPU。不询问 |
| `--no-low-spec` | 不写入低配参数。不询问 |
| `--nginx` | 安装 NGINX 并写入反向代理配置。不询问 |
| `--no-nginx` | 不安装 NGINX。不询问 |
| `-h`、`--help` | 显示帮助 |

不加 `--low-spec` 或 `--no-low-spec` 时，安装前询问是否使用低配参数。
脚本显示检测到的内存与 CPU 核数。无交互终端时默认不使用。
不加 `--nginx` 或 `--no-nginx` 时，安装前询问是否安装 NGINX。
无交互终端时默认不安装。`--nginx` 需要 root。

### 安装内容

默认装到 `/opt/tv-buddy`：

```text
/opt/tv-buddy/
  tv-buddy                            # 服务二进制
  tv-buddy.db                         # 配置 + 用户 + 令牌（首次启动生成，权限 600）
  tv-buddy.log                        # 运行日志
  cache/                              # 缓存，含 admin_initial_credentials.txt
  tv-buddy.sh                         # 管理脚本
/usr/local/bin/tv-buddy               # 命令软链，可用 --no-link 跳过
```

服务单元按系统自动选择 systemd 或 OpenRC。

### Docker 镜像

仓库根目录的 `Dockerfile` 构建运行镜像。镜像内是静态 musl 二进制，不含 Node 与 Rust。

```bash
docker build -t tv-buddy .
docker run -d --name tv-buddy \
  -p 9900:9900 \
  -v tv-buddy-data:/data \
  tv-buddy
```

| 项 | 值 |
| --- | --- |
| 数据目录 | `/data`（数据库、缓存、初始口令文件） |
| 端口 | `9900` |
| 运行用户 | 容器内用户 `tvbuddy`，UID/GID `10001`。宿主机不需要同名用户 |
| 健康检查 | `GET http://127.0.0.1:9900/api/health` |
| 版本号 | `--build-arg TV_BUDDY_VERSION=<版本>`，默认 `dev` |
| ffmpeg | 默认不装。需要 DASH 录制或素材转换时加 `--build-arg WITH_FFMPEG=1`，或在面板安装 |

首次启动后读取初始口令：

```bash
docker exec tv-buddy cat /data/cache/admin_initial_credentials.txt
```

用绑定挂载代替命名卷时，先创建目录并设置数字属主：

```bash
sudo install -d -o 10001 -g 10001 /srv/tv-buddy
docker run -d --name tv-buddy -p 9900:9900 -v /srv/tv-buddy:/data tv-buddy
```

`tvbuddy` 与 `10001` 只存在于容器内。宿主机不需要创建该用户。
`ls -l` 显示 `10001 10001` 是正常现象。
默认命名卷由 Docker 初始化。首次启动不需要 chown。只有绑定挂载需要设置属主。
SELinux 主机使用绑定挂载时，给挂载加 `:Z`。多个容器共享同一目录时用 `:z`。

`tests/manual/local/docker-compose.yml` 复用同一份 `Dockerfile` 的 `local-test` 目标，验证安装流程。

### Docker Compose

仓库根目录的 `docker-compose.yml` 使用已发布镜像，不在本地构建。

```bash
docker compose up -d
docker compose logs -f
```

| 项 | 值 |
| --- | --- |
| 服务名 | `tv-buddy` |
| 镜像 | `hason666/tv-buddy:latest`。生产环境请改为固定 tag |
| 端口 | `${TV_BUDDY_PORT:-9900}` 映射到容器 `9900` |
| 数据卷 | 默认命名卷 `tv-buddy-data` 挂到 `/data`。设置 `TV_BUDDY_DATA` 可改用宿主机目录 |
| 初始口令 | `TV_BUDDY_INITIAL_PASSWORD`。仅首次启动生效。留空则随机生成 |
| 日志 | `json-file`，单文件 10 MB，最多 3 个 |
| 子进程回收 | `init: true`。ffmpeg 与 python3 需要 |

读取初始口令：

```bash
docker compose exec tv-buddy cat /data/cache/admin_initial_credentials.txt
```

改端口：

```bash
TV_BUDDY_PORT=8080 docker compose up -d
```

首次启动可用环境变量指定口令：`TV_BUDDY_INITIAL_PASSWORD='你的口令' docker compose up -d`。它只在首次启动、用户表为空时生效。已有数据卷不会改口令。
要改已有部署的口令，打开面板「用户与设备」，在 `admin` 行点「重置密码」。
无法打开面板时，在容器内用二进制改库：

```bash
printf '%s\n' '新口令' | docker compose exec -T tv-buddy \
  /opt/tv-buddy/tv-buddy passwd admin --db /data/tv-buddy.db --stdin
docker compose restart   # 让现有会话失效。本版起，新口令在下次登录时生效。
```

`--db` 必须是数据库文件，不要传 `/data` 目录。口令必须经标准输入传入：用 `-T` 加 `printf` 管道。`docker exec` 不带 `-i` 时标准输入为空，命令会报「密码太短」。
容器内没有管理脚本。不要执行 `./tv-buddy update`；升级用 `docker compose pull`。

更新镜像：

```bash
docker compose pull
docker compose up -d --force-recreate
```

停止服务。默认保留数据卷：

```bash
docker compose down
```

加 `-v` 会同时删除数据卷。只在确认要清空数据时使用。

用绑定挂载代替命名卷时，先创建目录并设置数字属主，再设置 `TV_BUDDY_DATA`：

```bash
sudo install -d -o 10001 -g 10001 /opt/tv-buddy/data
TV_BUDDY_DATA=/opt/tv-buddy/data docker compose up -d
```

`TV_BUDDY_DATA` 必须是绝对路径。也可写入 `.env` 文件。容器内数据目录固定为 `/data`。不要挂载 `/opt/tv-buddy`：该目录存放二进制。
SELinux 主机使用绑定挂载时，把挂载改为 `${TV_BUDDY_DATA}:/data:Z`。不要给命名卷加 `:Z`。

#### 运行用户

默认运行用户是容器内的 `tvbuddy`，UID/GID `10001`。宿主机不需要创建该用户。

| 需求 | `user:` | 数据目录 |
| --- | --- | --- |
| 默认。推荐 | 不设置 | 命名卷不需要 chown。绑定挂载执行 `sudo install -d -o 10001 -g 10001 <目录>` |
| 其他用户 | `"1000:1000"` | 绑定挂载的属主改为 `1000:1000`。命名卷先改卷内属主 |
| root | `"0:0"` | 不需要 chown。权限过大。不推荐 |

root 运行时，进程是 root。子进程也是 root，例如 ffmpeg 与 python3。数据库与日志文件归 root。改回非 root 前，重新执行 chown。只在临时排障时使用 root。

自定义 UID 与命名卷：先改卷内容属主。

```bash
docker run --rm --user 0 --entrypoint chown \
  -v tv-buddy-data:/data hason666/tv-buddy:latest -R <UID>:<GID> /data
```

修改已有部署的运行用户：先停止服务。再改数据目录属主。然后修改 `user:`。最后启动服务。

```bash
docker compose stop
sudo chown -R <UID>:<GID> <数据目录>
docker compose up -d
```

如果跳过 chown，旧数据库文件权限是 `0600`。新用户不能写。

镜像不含 ffmpeg 与 python3。ffmpeg / ffprobe 可在面板安装，或构建时加 `--build-arg WITH_FFMPEG=1`。面板不安装 python3；EPG 脚本源需要 Python 时，按 [`docs/design/12-python-scripts.md`](docs/design/12-python-scripts.md) 自建镜像并安装 python3（Alpine 下 `apk add --no-cache python3`）。

低配部署见 [`docs/design/18-low-spec-deployment.md`](docs/design/18-low-spec-deployment.md)。

### Docker Hub 自动发布

推送 `v*` 标签时，CI 先跑测试和发布包，再构建 `linux/amd64` 与 `linux/arm64` 镜像并推送到 Docker Hub。两个架构用原生 runner 各自编译，最后合并成一个 manifest。

仓库需要配置两个 Secrets：

| Secret | 用途 |
| --- | --- |
| `DOCKERHUB_USERNAME` | Docker Hub 用户名 |
| `DOCKERHUB_TOKEN` | Docker Hub 访问令牌，权限选 Read & Write |

镜像名是 `<DOCKERHUB_USERNAME>/tv-buddy`。稳定版本打 `latest`，预发布版本（tag 含 `-`）只打版本号。

```bash
docker pull <DOCKERHUB_USERNAME>/tv-buddy:latest
docker run -d --name tv-buddy -p 9900:9900 -v tv-buddy-data:/data \
  <DOCKERHUB_USERNAME>/tv-buddy:latest
```

---

## 首次使用

安装完成后执行：

```bash
sudo tv-buddy url     # 打印面板地址与初始口令文件的绝对路径
sudo tv-buddy start   # 启动服务（安装后默认已启动）
```

打开面板：

```text
http://<host>:9900/page/panel
```

`http://<host>:9900/` 默认跳转到 `/page/panel`。`GET /page/panel` 返回面板 HTML。未登录时，页面显示登录表单。没有独立登录页。

首次启动生成账号 `admin`，口令随机，写在：

```text
/opt/tv-buddy/cache/admin_initial_credentials.txt
```

这个位置是固定的，与启动方式、工作目录、缓存配置都无关。装了别的目录时，
`sudo tv-buddy url` 会打印实际路径。

查看口令：

```bash
sudo cat /opt/tv-buddy/cache/admin_initial_credentials.txt
```

文件只有首次启动生成一次，两行，权限 600。想直接指定口令，安装时给环境变量：

```bash
TV_BUDDY_INITIAL_PASSWORD='你的口令' sudo -E sh install.sh
```

> **先改口令。** 执行 `sudo tv-buddy pass '新口令' admin`。改后旧会话立即失效。

接下来在面板里加分组与频道，配置只在面板里改。

订阅地址只有一个入口，在面板「我的订阅」页复制：

```text
http://<host>:9900/sub/<令牌>/playlist.m3u   # 该用户的订阅
http://<host>:9900/sub/<令牌>/<分组>/playlist.m3u  # 该用户单个分组的订阅
http://<host>:9900/sub/<令牌>/epg.xml[.gz]   # 该用户的节目单
```

每个用户默认可见全部分组。需要收紧时，在「用户与设备」里开启「只开放指定分组」与「只开放指定频道」。令牌在同一个弹窗里管理。普通用户登录后可在「我的订阅」页查看自己的设备与订阅地址。该页只读；添加或撤销设备需要管理员操作。侧栏有「自助解封」分区，面板内即可解封。当前地址被封禁时，「我的订阅」页顶部也显示解封卡。
旧路径 `/api/sub/...`、`/panel/api/...` 与 `/health` 在本次主版本内仍可用。新部署请使用新地址。
全局 `/playlist.m3u` 与 `/{gid}/playlist.m3u` 已停用，返回 `404`。分组订阅用 `/sub/<令牌>/<分组>/playlist.m3u`。

---

## 配置

配置存在 `<prefix>/tv-buddy.db`。面板是唯一入口。

下面的 JSON 是**键名参考**。存进数据库的文档就是这个形状。

```json
{
  "server": { "bind": "[::]:9900", "log_level": "info" },
  "auth": { "token_enabled": true, "ip_guard_enabled": true },
  "cache": { "disk_path": "./cache" },
  "groups": [
    {
      "id": "demo",
      "name": "示例分组",
      "mode": "proxy",
      "access": "public",
      "channels": [
        { "id": "c1", "name": "示例频道", "url": "http://example.com/live.m3u8" }
      ]
    }
  ]
}
```

常用可选项：

| 段 | 键 | 说明 |
| --- | --- | --- |
| `[cache.segments]` | `per_channel_max` | 每频道切片上限 |
| `[cache.prefetch]` | `enabled`、`concurrency` | 预取开关与并发 |
| `[cache]` | `limit_mb`、`auto_tune` | 磁盘缓存总上限（`0` = 自动）与自动估算开关 |
| `[cache.ttl]` | `sub_url_secs`、`segment_secs` | 订阅地址与切片有效期（`segment_secs = 0` = 自动） |
| `[cache.gc]` | `max_age_secs` | 过期删除；`0` = 不按时间删除 |
| `[cdn]` | `enabled` | CDN 兜底（只控制响应头与错误状态） |
| `[subtitle.translate]` | `enabled`、`url` | 字幕机翻 |
| `[epg.translate]` | `enabled`、`mtran_url` | 节目单翻译 |
| `[[groups]]` | `mode`、`format`、`mpd_keep_seconds` | 分组行为 |

`[auth]` 的播放凭证与 IP 管控默认开启。IP 管控默认 `max_sessions_per_ip = 1`，
同一出口 IP 同时只保留 1 路播放会话。多人共用网络时改大。

IP 统计保留 7 天。超过该时长没有活动的地址自动移除。封禁到期的记录也自动移除。改 `ip_stats_ttl_days`，`0` = 永久保留统计。

IP 封禁按服务看到的来源地址匹配。直接映射容器端口时，容器运行时会改写源地址（常见为网关地址）。要按客户端真实地址封禁，请经 NGINX 反代并传递 `X-Forwarded-For`。见 [`docs/deploy/03-nginx.md`](docs/deploy/03-nginx.md)。IPv4 与 IPv6 是不同地址，需要分别封禁。

生效方式：面板保存立即生效。`[cache].disk_path` 需要重启。EPG 源、绑定与规则已迁入面板与数据库，保存即生效。
`[epg]` 的其余键仍需要重启。

### 翻译服务

节目单与字幕共用 MTranServer 客户端。先请求 `/translate/batch`，失败回退 `/translate`。地址可写根地址、`/translate` 或 `/translate/batch`。

配置示例、面板入口、接口与联调脚本见 [`docs/design/17-translation.md`](docs/design/17-translation.md)。

`https://translate.ipacel.cc/translate` 是社区试用服务。可用性、速度与额度不保证。生产环境建议自建 MTranServer。

---

## 低配置部署

TV Buddy 可在 **1 vCPU / 128 MB 内存 / 1 GB 磁盘** 的实例上运行。前提是前面挂 CDN，把播放流量挡在边缘。

安装时脚本会询问是否使用低配参数。也可加 `--low-spec` 跳过询问：

```bash
sudo ./install.sh --low-spec
```

参数含义、切换步骤、服务端配置、CDN 控制台、验收与排障见 [`docs/design/18-low-spec-deployment.md`](docs/design/18-low-spec-deployment.md)。
样例配置：[`docs/design/config-low-spec.json`](docs/design/config-low-spec.json)。
原理与公式：[`docs/design/06-low-spec-optimization.md`](docs/design/06-low-spec-optimization.md)。

---

## 命令行管理

安装后可用 `tv-buddy` 管理服务。命令由 `<prefix>/tv-buddy.sh` 提供。

```bash
sudo tv-buddy            # 交互菜单
sudo tv-buddy status
sudo tv-buddy port 8080
sudo tv-buddy pass 'new-password' admin
sudo tv-buddy log 200
```

| 命令 | 作用 |
| --- | --- |
| `tv-buddy` / `menu` | 打开交互菜单 |
| `start` / `stop` / `restart` | 启停服务 |
| `status` | 查看状态 |
| `log [行数]` | 查看日志。终端下持续跟随 |
| `url` | 打印面板地址与账号 |
| `port <N>` | 修改面板端口并重启 |
| `pass` / `passwd [密码] [账号]` | 修改口令，可指定账号。无参数进入交互 |
| `version` | 显示版本 |
| `update` | 更换二进制与管理脚本，保留数据库 |
| `reinstall` | 备份数据库、重置配置后重装（用户保留；未给新口令时保留原口令） |
| `install [参数]` | 在发布包目录调用 `install.sh` |
| `uninstall` | 移除服务。询问是否删除数据 |

`reload` 是 `restart` 的兼容别名，会重启服务，不重读配置。重读配置用面板「重读配置」。

直接改配置（离线或脚本）：

```bash
sudo /opt/tv-buddy/tv-buddy config get server.bind --db /opt/tv-buddy/tv-buddy.db
sudo /opt/tv-buddy/tv-buddy config set server.log_level debug --db /opt/tv-buddy/tv-buddy.db
```

`config get` 默认隐藏密钥，`--reveal` 显示原文；`config get .` 打印整份配置。`config set` 对未知键告警，`--allow-extra` 关闭告警。`config set/import/reset` 用 `revision` 条件保存；并发冲突时 `set` 重试，`import/reset` 报错。`import --force` 与 `reset --force` 覆盖前把当前配置写到 `<库>.bak.json`（权限 0600）。写入后仍需重读配置或重启。

`update` 从归档更新时同时刷新管理脚本。服务单元不更新；发布包变更了单元时，重跑包内 `install.sh`。

二进制也能自更新：

```bash
sudo /opt/tv-buddy/tv-buddy update --check
sudo /opt/tv-buddy/tv-buddy update --version v2026.10 --restart
```

只替换二进制，不改管理脚本与服务单元；旧二进制备份为 `<二进制>.bak`。容器内替换不持久，生产升级用 `docker compose pull`。

`update` 的更新源按优先级读取：

```bash
TV_BUDDY_BIN=/path/to/tv-buddy tv-buddy update
TV_BUDDY_ARCHIVE=/path/to/pkg.tar.gz tv-buddy update
TV_BUDDY_URL=https://example.com/tv-buddy-{arch}.tar.gz tv-buddy update
```

三项都没有时，先查 `<prefix>/dist` 与 `<prefix>/../dist`，再回退到 GitHub Release：

```bash
sudo tv-buddy update                                 # 最新 Release
sudo TV_BUDDY_VERSION=v2026.0.0 tv-buddy update    # 固定版本
```

下载的 Release 包会校验同名 `.sha256`。校验不通过时不替换二进制。

无人值守重装设 `TV_BUDDY_YES=1`。重装默认保留口令；要改口令加 `TV_BUDDY_PASS`。卸载时该变量会直接删除数据。

---

## 从源码构建

### 环境要求

| 工具 | 版本 |
| --- | --- |
| Rust | stable（见 `rust-toolchain.toml`） |
| Node.js | 18 或更高（只构建前端时需要） |
| Docker | 只交叉编译发布包时需要 |

### 本地构建

```bash
# 首次克隆后启用提交前格式检查
scripts/install-hooks.sh

# 1) 前端（Vite + React + TS → frontend/dist）
scripts/build-frontend.sh

# 2) 后端（Rust）：先自动运行 cargo fmt --all，再构建
scripts/build.sh --release

# 3) 运行
target/release/tv-buddy ./tv-buddy.db
```

数据库路径要写成路径形式（如 `./tv-buddy.db`）。裸词按未知子命令拒绝，避免误在当前目录建库。

直接运行 `cargo build` 不会自动格式化。请优先使用 `scripts/build.sh`；启用 git hooks 后，提交含 Rust 改动的变更前会校验格式。

### 交叉编译静态二进制

```bash
rustup target add aarch64-unknown-linux-musl x86_64-unknown-linux-musl
cargo build --release --target aarch64-unknown-linux-musl
```

### 构建发布包

```bash
scripts/build-release.sh            # amd64 与 arm64 两个静态 musl 包
scripts/verify-release.sh arm64     # 校验：静态链接 + 启动 + /api/health
```

产物在 `dist/tv-buddy-<version>-linux-<arch>.tar.gz`，含二进制、启停脚本、安装脚本与服务单元。CI 产出的资产名与本地一致。

构建用 Docker `rust:1-alpine`。镜像宿主三元组即 `*-linux-musl`，直接产出静态二进制。容器无外网，依赖来自宿主 `~/.cargo` 缓存。

### 发布

GitHub Actions 只在推送 `v*` tag 时执行。流水线三阶段：前端构建 → 格式/静态检查/测试 → 交叉编译。通过后自动创建 Release 并上传 `tv-buddy-<version>-linux-<arch>.tar.gz` 与 `.sha256`。

```bash
git tag v2026.4.0
git push origin v2026.4.0
```

---

## 测试

```bash
cargo test                 # 单元测试与契约测试
cargo clippy --all-targets
cargo fmt --all --check
```

端到端冒烟脚本按功能拆分，每个脚本自起真实服务与伪上游：

```bash
scripts/smoke-m0.sh   # 健康检查、登录、状态、配置读写、鉴权、兜底
scripts/smoke-m1.sh   # 分组/频道 CRUD、导出、订阅与 access 过滤、播放 Token
scripts/smoke-m2.sh   # 播放链路、切片伪装、缓存窗口、302 占位
scripts/smoke-m3.sh   # 直连模式：redirect/rewrite/passthrough、remux/dash 就绪语义
scripts/smoke-m4.sh   # 热重载、看门狗冷却、缓存状态与清空、指标与日志
scripts/smoke-cli.sh  # CLI：端口、密码、启停、更新、重装、卸载保留数据
```

其余脚本覆盖 EPG、台标、备份、安全、订阅聚合、素材、分享、面板、解析脚本、Remux、录制、回看、DASH 与翻译。完整列表：

```bash
ls scripts/smoke-*.sh
```

部分脚本需要 `ffmpeg`（Remux、录制、回看）或外网（真实翻译服务）。

`scripts/compare-p0.sh` 在相同夹具下与本实现对比目标 v0.8.2，需要容器 `iptv82`。

---

## 接口

全部路由见 [`docs/design/03-http-contract.md`](docs/design/03-http-contract.md)。常用入口：

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/api/health` | 健康检查，返回 `ok` |
| `GET` | `/sub/<令牌>/playlist.m3u` | 用户订阅，只含该用户可见频道 |
| `GET` | `/sub/<令牌>/<分组>/playlist.m3u` | 该用户单个分组的订阅；不可见或归档分组返回 `404` |
| `GET` | `/sub/<令牌>/epg.xml[.gz]` | 用户节目单 |
| `GET` | `/api/play/{gid}/{cid}.m3u8`（或 `.mpd`） | 入口清单 |
| `GET` | `/api/play/{gid}/{cid}/video/index.txt` | 媒体清单 |
| `POST` | `/api/panel/login` | 面板登录 |
| `GET` | `/api/panel/me` | 当前账号、订阅地址、自己的设备与可见频道 |
| `GET` | `/api/panel/health` | 本机健康摘要 |

<details>
<summary>展开全部面板与播放接口</summary>

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/media/{gid}/{cid}/<P>_<S>.<ext>` | 伪装切片（忽略 `Range`） |
| `GET`/`PUT` | `/api/panel/config` | 读取 / 全量保存配置 |
| `GET` | `/api/panel/groups/export` | 导出全部分组 |
| `GET` | `/api/panel/groups/{gid}/export` | 导出单个分组 |
| `POST` | `/api/panel/groups` | 新建分组 |
| `PUT`/`DELETE` | `/api/panel/groups/{gid}` | 局部更新 / 删除分组 |
| `POST` | `/api/panel/groups/{gid}/channels` | 新建频道 |
| `PUT`/`DELETE` | `/api/panel/groups/{gid}/channels/{cid}` | 局部更新 / 删除频道 |
| `POST` | `/api/panel/groups/import[/m3u]` | 批量导入分组（JSON / M3U） |
| `POST` | `/api/panel/groups/{gid}/detach` | 分组转为手工 |
| `POST` | `/api/panel/groups/{gid}/channels/{cid}/detach` | 频道转为手工 |
| `GET`/`PUT` | `/api/panel/playlist` | 读取 / 保存订阅源配置 |
| `POST` | `/api/panel/playlist/sources` | 新建订阅源 |
| `PUT`/`DELETE` | `/api/panel/playlist/sources/{id}` | 保存 / 删除订阅源 |
| `PUT` | `/api/panel/playlist/settings` | 保存全局同步设置 |
| `GET` | `/api/panel/playlist/profile/export` | 导出订阅源配置档案（`?ids=` 可重复） |
| `POST` | `/api/panel/playlist/profile/inspect` | 预检配置档案冲突与引用 |
| `POST` | `/api/panel/playlist/profile/import` | 按决策导入配置档案 |
| `GET` | `/api/panel/subs/status` | 订阅源状态与同步差异 |
| `POST` | `/api/panel/subs/sync` | 立即同步（异步） |
| `DELETE` | `/api/panel/subs/{id}/content` | 清理某源内容（可转手工） |
| `POST` | `/api/panel/reload` | 立即重读配置 |
| `GET` | `/api/panel/cache/stats` | 缓存条目与占用 |
| `POST` | `/api/panel/cache/flush` | 清空缓存（保留 `dash/`） |
| `POST` | `/api/panel/cdn/estimate` | 立即估算推荐 TTL 与磁盘上限 |
| `GET` | `/api/panel/stats` | 运行指标 |
| `GET` | `/api/panel/logs` | 最近运行日志 |
| `GET` | `/api/panel/security/token` | 当前播放 Token 与宽限旧值 |
| `POST` | `/api/panel/security/token/rotate` | 轮换 Token |
| `GET` | `/api/panel/security/ip/stats?limit=&offset=` | 分页返回 IP 请求统计与封禁状态 |
| `POST` | `/api/panel/security/ip/{ban,unban}` | 封禁 / 解封地址 |
| `GET` | `/api/panel/backup?include=` | 导出 gzip(tar) 备份 |
| `POST` | `/api/panel/restore` | 恢复备份并重载 |
| `GET` | `/static/logo/<file>` | 台标图片 |
| `GET` | `/api/panel/logo/list` | 台标列表 |
| `POST` | `/api/panel/logo/{upload,delete,rename,apply}` | 台标管理 |
| `GET` | `/api/panel/logo/match-report` | 缺台标、坏引用与未使用 |
| `POST` | `/api/panel/logo/suggest` | 按名称相似度推荐台标 |
| `GET` | `/api/panel/assets/list` | 视频素材列表 |
| `POST` | `/api/panel/assets/{upload,remove}` | 上传 / 删除视频素材 |
| `GET` | `/api/panel/assets/ffmpeg-status` | ffmpeg / ffprobe 检测 |
| `POST` | `/api/panel/tools/ffmpeg/{install,remove}` | 安装 / 删除面板 ffmpeg / ffprobe（管理员） |
| `GET`/`POST` | `/api/panel/subtitle/*` | 字幕列表、上传、删除、下载 |
| `GET`/`POST` | `/api/panel/resolver/{scripts,script,remove}` | 解析脚本管理 |
| `GET` | `/api/share/pull?key=` | 多 VPS 同步载荷 |
| `GET` | `/api/panel/dash/tracks/:gid/:cid` | DASH 轨道列表 |
| `POST` | `/api/panel/dash/scan-url` | 解析任意 MPD |
| `GET` | `/api/panel/epg/{status,mappings,match-report}` | EPG 状态、映射与匹配报告 |
| `POST` | `/api/panel/epg/{refresh,mapping}` | 立即采集、设置或清除映射 |
| `GET`/`POST` | `/api/panel/epg/sources` | 源列表、新增或更新源 |
| `DELETE` | `/api/panel/epg/sources/:id` | 删除源及其绑定 |
| `POST` | `/api/panel/epg/sources/:id/refresh` | 只采集一个源 |
| `GET` | `/api/panel/epg/bindings` | 全部频道的绑定状态 |
| `PUT`/`DELETE` | `/api/panel/epg/bindings/:gid/:cid` | 手工绑定或清除 |
| `POST` | `/api/panel/epg/bindings/:gid/:cid/copy` | 复用其他频道的绑定 |
| `GET`/`POST` | `/api/panel/epg/rules` | 关键字规则列表、新增或更新 |
| `POST` | `/api/panel/epg/rules/preview` | 预览节目单未来窗口内的命中（最多 48 小时） |
| `DELETE` | `/api/panel/epg/rules/:id` | 删除规则与它生成的待执行任务 |

</details>

---

## 目录结构

```text
src/
  main.rs          启动入口。只做参数、日志、状态、监听
  lib.rs           库根：模块声明
  state.rs         共享状态（ArcSwap 配置快照 + 改动串行化 + 缓存目录）
  config.rs        配置入口；config/store.rs 为 SQLite 存储；config/model.rs 为键面模型
  playlist.rs      M3U 订阅渲染
  proxy.rs         清单改写、切片索引与字节缓存；proxy/{media,modes,segments}.rs
  auth.rs          面板会话、播放 Token；auth/{play_token,session}.rs
  http.rs          路由、提取器、错误映射、内嵌静态资源
frontend/          Vite + React + TS 面板（12 个管理分区 + 独立台标/解封页）
scripts/           构建、发布与冒烟测试脚本
packaging/         服务单元与管理脚本
docs/              规格、逆向发现、设计与对拍报告
tests/             路由级集成测试（起真实服务 + 伪上游）
```

---

## 文档

| 文档 | 内容 |
| --- | --- |
| [`docs/spec/`](docs/spec/) | 目标规格（`S-*`）与验证基线 |
| [`docs/findings/`](docs/findings/) | 逆向证据（`F-*`、`D-*`） |
| [`docs/design/`](docs/design/) | 实现方案：选型、架构、HTTP 契约、低配优化、翻译 |
| [`docs/deploy/`](docs/deploy/) | 部署与运维：Linux 安装、Docker、NGINX 反代、CDN、升级与备份 |
| [`docs/design/03-http-contract.md`](docs/design/03-http-contract.md) | 路由表与接口契约 |
| [`docs/design/11-subscription-sync.md`](docs/design/11-subscription-sync.md) | 定时订阅、托管同步与管理规则 |
| [`docs/design/12-python-scripts.md`](docs/design/12-python-scripts.md) | Python 脚本开发：解析脚本与 EPG 采集脚本 |
| [`docs/design/17-translation.md`](docs/design/17-translation.md) | 翻译服务：协议、配置、面板接口与联调 |
| [`docs/design/18-low-spec-deployment.md`](docs/design/18-low-spec-deployment.md) | 低配置部署：参数、切换、CDN 控制台、验收与排障 |
| [`PROGRESS.md`](PROGRESS.md) | 进度与缺口。唯一进度权威 |

---

## 已知限制

- **平台**：Linux amd64/arm64、macOS arm64。Windows 不在支持范围。macOS 不提供系统服务集成。
- **Remux**：纯 Rust 切片。冷启动时在首批切片产出前返回 `503 remux warming up`，不是恒 503。
- **DASH**：已把 MPD 转成 HLS。需要 `SegmentTimeline`，或 `SegmentTemplate@duration` 加总时长。CENC/ClearKey 不解密，按原字节代理。
- **缓存**：只有磁盘后端，切片正文不进入进程内存。`cache.limit_mb` 是每 60 秒扫描后的回收目标，不是实时硬上限；两次扫描之间占用可能短时超过上限。
- **EPG**：录制前后缓冲与部分私有端点未实现。公开 EPG 页与全局 `/epg.xml` 已删除，改用 `/sub/<令牌>/epg.xml` 或面板「节目指南」。
- **订阅托管**：同步一次写整份配置。大清单会增加写入时间。单源上限 20000 条，空清单默认拦截。上游分组改名按旧组删除、新组创建处理。
- **探测下线**：只在下一次探测后生效。默认周期 300 秒。只隐藏订阅清单，直接播放地址仍可用。
- **录制**：DASH 频道要求直播 MPD 且系统有 ffmpeg。静态 MPD 报「录制区间内无可用切片」。
- **未实现**：`l1`/`l2` 限流、每 IP 会话上限、`random_id_enabled` 的随机 ID 行为、`compat_mode`、`srt_ua_keywords`、`socks5`。部分只保留配置键。
- **兼容差异**：P0 对拍 22 项用例差异为 0。

---

## 贡献

欢迎提 issue 与 pull request。

提交前请确认：

1. `cargo fmt --check` 与 `cargo clippy -- -D warnings` 通过。
2. `cargo test` 通过。
3. 改动涉及播放链路时，跑对应 `scripts/smoke-*.sh`。
4. 改行为时同步更新 `docs/design/` 与 `PROGRESS.md`。

写作约定：简体中文，按 ASD-STE100 简化技术写作。短句、主动语态、一般现在时、一句一义。

---

## 免责声明

本项目只用于学习、研究与个人合法的自托管场景。

使用者必须自行确认：所接入的直播源已获授权，使用方式符合当地法律与内容服务商的条款。作者不对任何滥用行为负责。

目标程序派生的内容按不可信数据处理。本项目不复制目标的源码、前端资源与面板文案。

---

## 许可证

[MIT](LICENSE) © 2026 Hason
