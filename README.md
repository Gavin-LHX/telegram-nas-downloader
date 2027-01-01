# Telegram NAS Downloader (Rust)

一个面向低内存 NAS 的超轻量 Telegram 视频自动归档服务。**v0.2.0 起已使用纯 Rust 全量重写为单二进制文件（约 10 MB）**，内置现代化 **WebUI 控制面板**、**Telegram Bot 遥控与推送**、**移动端 Mini App** 以及完整的 **CLI 工具链**，无需 Python 运行时。

> 原先经过内存优化的 Python 版本已完整归档保存在本地 `legacy-python` 分支；`main` 分支为主力 Rust 版本。
>
> 请只下载和保存你有权归档的内容，并遵守 Telegram 服务条款、群组/频道规则和当地法律法规。

## 内存占用实测对比（同一演示库启动 `telegram-nas web`）

| 版本 | 空闲 `VmRSS` | 较原版降幅 | 备注 |
|---|---:|---:|---|
| Python 原始版（FastAPI + Pydantic + Telethon） | **75.6 MB** | 基准 | — |
| Python 内存优化版（`legacy-python` 分支） | **58.1 MB** | **-23.1%** | 切换 Starlette、限制实体/SQLite/日志缓存、`MALLOC_ARENA_MAX=2` |
| **Rust 重写版（当前 `main`）** | **10.4 MB** | **-86.3%** | 私有堆 `RssAnon` 仅 **1.5 MB**；完整浏览 WebUI + Mini App + SSE + 视频 Range 播放后峰值仅 **11.2 MB** |

## 主要功能

- **极低资源占用**：Rust + Tokio（限制 2~4 工作线程）+ `grammers` MTProto + 内嵌 `rusqlite`（低缓存 PRAGMA）+ 静态编译内嵌前端资源，单二进制即可运行。
- **实时监听与历史补抓**：自动监听指定群组/频道的新视频消息，并支持按条数补抓历史消息与失败记录一键重试。
- **现代化 WebUI 控制面板（`/`）**：
  - 实时总览（SSE 实时下载进度、速率、ETA、NAS 磁盘剩余空间与频道统计）。
  - 浏览器内登录 Telegram 个人账号（支持手机号验证码 + 2FA 两步验证，以及二维码扫码登录）。
  - 可视化勾选监听频道/群组并热重载，无需手动重启容器。
  - 下载记录分页搜索、按状态/频道筛选、HTML5 视频在线预览（HTTP Range 拖拽播放）与安全删除。
  - 代理连通性测试、内置 Xray VLESS 配置生成器、实时运行日志流。
  - 可选 WebUI 访问密码（`WEBUI_PASSWORD` / `web.password`），带 HMAC-SHA256 会话与登录防爆破限流。
- **Telegram Bot 遥控 + 移动端 Mini App（`/miniapp`）**：
  - 常用命令与内联按钮遥控（状态查询、启停监听、历史补抓、失败重试、日志查看）。
  - **直接给 Bot 转发视频（基于 MTProto，突破 Bot API 20MB 限制）或发送 `t.me/...` 消息链接**，即可直接归档到 NAS。
  - 支持完成/失败/补抓汇总自动推送，附带一键重试与打开 Mini App 按钮。
  - 专属移动端 Mini App（`/miniapp`），通过 Telegram `initData` HMAC-SHA256 签名自动校验身份并按白名单放行。
- **完全兼容旧版配置与数据**：直接复用现有 `config.yaml`、`.env`、`state.sqlite3` 下载状态库与 `xray-config.json`（仅首次从 Python 版升级时需通过 WebUI 扫码或验证码重新登录一次 Telegram 会话）。

## 项目结构

```text
.
├── Cargo.toml                  # Rust 项目与依赖配置（含体积优化 release profile）
├── src/                        # Rust 服务端源码（MTProto、Bot、下载器、Axum WebUI、CLI）
├── assets/                     # 编译期嵌入二进制的 WebUI 与 Mini App 前端静态资源
├── packaging/fnos/             # 飞牛 fnOS 原生 .fpk 应用包源码与图标
├── scripts/build-fpk.sh        # fnpack 一键打包 .fpk 脚本
├── tests/                      # Rust 集成测试（配置、SQLite、Bot、Mini App、Web 路由）
├── config.example.yaml         # 本地运行配置示例
├── config.docker.example.yaml  # Docker/NAS 运行配置示例
├── docker-compose.yml          # Docker Compose 部署文件（含可选 Xray sidecar）
├── Dockerfile                  # 多阶段精简构建（rust:1-slim-bookworm -> debian:bookworm-slim）
├── .env.example                # 环境变量示例
├── .gitignore                  # Git 忽略规则
└── .dockerignore               # Docker 构建忽略规则
```

## 安全与脱敏说明

以下包含敏感凭据或实际运行数据的文件已在 `.gitignore` 与 `.dockerignore` 中排除，切勿提交到公开仓库：

- `.env`（可能包含 `TELEGRAM_API_ID`、`TELEGRAM_API_HASH`、`TELEGRAM_BOT_TOKEN`、`WEBUI_PASSWORD`、`VLESS_LINK`）
- `data/`（`config.yaml`、`telegram.session`、`bot.session`、`state.sqlite3`、`xray-config.json`）
- `downloads/`（实际下载的视频文件）

## 申请 Telegram API（与可选 Bot）

1. 打开 [my.telegram.org](https://my.telegram.org) 登录个人账号，进入 `API development tools` 创建应用，记录 `api_id` 与 `api_hash`。
2. （可选）如需使用 Telegram Bot 遥控与 Mini App，可在 Telegram 中找 `@BotFather` 执行 `/newbot` 获取 `TELEGRAM_BOT_TOKEN`。

## 飞牛 fnOS 原生 `.fpk` 一键安装（最省内存推荐）

相比 Docker 容器，原生 `.fpk` 直接在飞牛 fnOS 上以低权限专用用户 `telegram_nas` 运行静态链接的 Rust 单二进制（零 glibc 依赖，空闲内存仅约 **10 MB**）：

1. 前往 [GitHub Releases](https://github.com/Gavin-LHX/telegram-nas-downloader/releases) 下载最新 `telegram-nas-fnos-x86_64-v*.fpk`。
2. 登录飞牛 fnOS 桌面 -> 打开 **应用中心** -> 点击 **手动安装** -> 上传 `.fpk` 文件（社区未签名包会提示“未经验证应用”，确认继续即可）。
3. 在安装向导中**手动填写 WebUI 监听端口**（默认 `18680`，支持 `1024-65535` 任意未占用端口），访问密码与代理地址均为可选（可留空，稍后在 WebUI 或飞牛「应用设置」中随时修改）。
4. 安装完成后，点击桌面的 **Telegram NAS** 图标进入 WebUI 完成 Telegram 扫码登录、勾选监听频道与 Bot/Mini App 配置。
5. 视频默认归档至共享目录 `telegram_nas/downloads`（可在飞牛文件管理中直接查看）；如需保存到其他 NAS 文件夹，可在「应用中心 -> Telegram NAS -> 应用设置」授权对应目录后在 WebUI 中修改保存路径。

如需自行本地构建 `.fpk`：

```bash
# 安装 musl-tools 并编译静态二进制
rustup target add x86_64-unknown-linux-musl
CC_x86_64_unknown_linux_musl=musl-gcc cargo build --release --target x86_64-unknown-linux-musl --bin telegram-nas

# 下载 fnpack 并打包 .fpk（产物位于 dist/）
curl -fSL -o /tmp/fnpack https://static2.fnnas.com/fnpack/fnpack-1.3.4-linux-amd64
chmod +x /tmp/fnpack
FNPACK_BIN=/tmp/fnpack ./scripts/build-fpk.sh
```

## Docker 部署（通用 NAS 使用）

### 1. 初始化配置

```bash
cp .env.example .env
mkdir -p data
cp config.docker.example.yaml data/config.yaml
```

编辑 `.env`：

```env
TELEGRAM_API_ID=123456
TELEGRAM_API_HASH=replace_with_your_api_hash
# 可选：WebUI 访问密码
WEBUI_PASSWORD=
# 可选：Telegram Bot Token（用于遥控、通知和 Mini App 鉴权）
TELEGRAM_BOT_TOKEN=
# 可选：外网访问 WebUI 端口（默认 8080）
WEBUI_PORT=8080
```

编辑 `docker-compose.yml`，把左侧目录改成你的 NAS 视频目录（可选取消注释 `mem_limit: 128m` 进一步限制容器内存上限）：

```yaml
volumes:
  - ./data:/data
  - /volume1/video/telegram:/downloads
```

### 2. 构建并启动 WebUI 服务

```bash
docker compose build
docker compose up -d telegram-nas
```

启动后访问 `http://<你的NAS_IP>:8080` 即可打开 WebUI 面板，按页面引导完成：
1. 在「系统设置」核对或填写 API 凭据、代理与 Bot 配置；
2. 在「Telegram 账号」通过**二维码扫码**或**手机号验证码**完成登录；
3. 在「频道与群组」勾选需要监听归档的频道/群组并保存生效。

### 3. 使用代理或内置 Xray + VLESS（可选）

- **已有 HTTP/SOCKS5 代理**：在 WebUI「系统设置 -> 网络与代理」填写 `http://192.168.1.10:7890` 或 `socks5://192.168.1.10:10808` 并点击测试连通性即可（Rust 版同时原生支持 SOCKS5 和 HTTP CONNECT 代理）。
- **内置 Xray sidecar**：在 WebUI「内置 Xray VLESS 配置生成器」粘贴 `vless://...` 链接生成 `/data/xray-config.json`（或执行 `docker compose run --rm telegram-nas telegram-nas xray-config --output /data/xray-config.json`），将代理设为 `socks5://xray:10808`，然后启动：

```bash
docker compose --profile xray up -d
```

### 4. 配置 Telegram Bot 与 Mini App（可选）

1. 在 WebUI「系统设置 -> Telegram Bot 与 Mini App」启用 Bot、填入 Bot Token（或通过 `.env` 的 `TELEGRAM_BOT_TOKEN` 注入）。
2. 如希望在 Telegram 内直接打开移动端控制台，为 WebUI 配好 HTTPS 域名（如 `https://nas.example.com`），并在设置中填入 `miniapp_url`（会自动拼接 `/miniapp` 并注册 Bot 菜单按钮）。
3. **智能白名单**：当 `allowed_user_ids` 留空时，默认仅放行当前已登录的个人 Telegram 账号本人；如需授权其他成员，填入逗号分隔的用户数字 ID 即可。

## 本地 Rust 编译与 CLI 运行

需要 Rust 1.85+（支持 Edition 2024）：

```bash
cp .env.example .env
cp config.example.yaml config.yaml

# 编译 release 单二进制（约 10 MB）
cargo build --release --bin telegram-nas

# 启动 WebUI + 后台监听 + Bot（推荐）
./target/release/telegram-nas -c config.yaml web --host 0.0.0.0 --port 8080

# 纯命令行模式（无 WebUI）
./target/release/telegram-nas -c config.yaml auth
./target/release/telegram-nas -c config.yaml list-chats
./target/release/telegram-nas -c config.yaml backfill --limit 500
./target/release/telegram-nas -c config.yaml run
./target/release/telegram-nas xray-config --output ./data/xray-config.json
```

运行测试套件：

```bash
cargo test --all-targets
```

## 从旧版 Python 升级说明

- **完全保留的数据**：`data/config.yaml`、`.env`、`data/state.sqlite3`（已下载记录自动续用、不会重复下载）、`data/xray-config.json`。
- **唯一需要重新操作的步骤**：由于底层 MTProto 客户端由 Python `Telethon` 切换为 Rust `grammers`，旧版 `telegram.session` 格式不通用。首次启动新版后，在 WebUI 中重新扫码或验证码登录一次即可自动生成新会话文件。
- 如需查阅或回退至低内存优化后的 Python 版本，可切换至 `legacy-python` 分支。

## 常见问题

### `Invalid cross-device link` 怎么办？

将临时目录放到 `/downloads` 同挂载目录下（如 `tmp_dir: /downloads/.tmp`）。程序在跨设备移动失败时也会自动采用 copy + delete 兜底。

### 文件目录模板变量有哪些？

默认模板为 `{chat_title}/{date:%Y-%m}/{message_id}_{filename}`，支持变量：`chat_id`、`chat_title`、`message_id`、`date`（支持 strftime 格式化如 `{date:%Y-%m}`）、`filename`、`ext`。

### 数字频道 ID 在 YAML 中怎么写？

```yaml
download:
  chats:
    - -1001234567890
```

第一个 `-` 是 YAML 列表符号，第二个 `-100...` 是 Telegram 负数频道 ID。
