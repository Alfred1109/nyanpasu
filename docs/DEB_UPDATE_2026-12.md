# 2026-12-10 Linux deb 更新

本次按“保留现有定制功能，更新后台服务、内核及必要依赖”完成，应用安装包版本为 **3.0.5**，目标架构为 Linux amd64。

- 项目主分支快进到 `origin/main` 的 `957800965d8c8288b764766f020f562f84a0ecd8`。这两次远端新增提交仅清理 GitHub Actions。
- 后台服务采用官方 [nyanpasu-runtime v2.0.5](https://github.com/libnyanpasu/nyanpasu-runtime/releases/tag/v2.0.5) Linux GNU 发布文件，下载归档经过官方 SHA256 校验。
- 稳定内核采用官方 [Mihomo v1.19.34](https://github.com/MetaCubeX/mihomo/releases/tag/v1.19.34)，保留 amd64-v1 兼容目标及归档摘要校验。随包 Alpha 为 `alpha-8800161`。
- 服务版本、规范仓库地址及各平台发布摘要写入 `manifest/version.json`。后续准备资源使用经过兼容性验证的固定服务版本；重新生成内核清单会保留该服务记录。
- 客户端继续采用现有 IPC 与类型导出依赖，按 `backend/Cargo.lock` 构建。此前未完成的本地 Specta/IPC 迁移已备份，调整为使用服务 v2 保留的兼容接口，保留现有定制客户端。构建工具链固定为 `nightly-2026-12-07`。

## 安装迁移

deb 包含 Python 3 依赖和 `postinst`。已有 systemd 服务升级时，从现有服务注册读取桌面配置及数据目录，验证其属于同一非 root 用户，原子建立 root 所有、0600 权限的 `native-store-owner.json`。该记录是服务 v2 启动内核所必需。

迁移保留现有服务单元；原来运行的服务会重启，原来运行的 Mihomo 内核会恢复。原来停止的服务保持停止。全新安装由客户端设置页注册服务。已存在的有效用户归属记录保持不变；不匹配或权限异常的记录会报告错误并保留原文件。

服务 v2 上游已移除 Clash Premium 服务支持。当前使用并验收的是 Mihomo；迁移遇到正在运行的其他旧内核时，会在重启服务前明确报错，要求先切换到 Mihomo。Clash Premium 的客户端普通运行模式仍保留。

安装包已在本机由 3.0.4 升级至 3.0.5；真实 systemd 服务迁移完成，原有桌面用户、订阅配置与静默启动设置保留。安装前已备份旧程序、用户配置、数据和服务注册。

## 验证

- Rust 库测试：84 通过，3 忽略，0 失败。
- TypeScript：scripts、interface、ui、nyanpasu 四个项目检查通过；修改的 TypeScript 文件 ESLint 通过。
- 资源摘要、下载失败保留旧文件、代理模式及真实 Mihomo 功能测试：8 通过。
- 前端 Vite 生产构建、Rust release 构建及 Tauri deb 打包成功。
- 解包检查应用 `3.0.5`、服务 `2.0.5`、Mihomo `1.19.34`，应用诊断确认 `Bundle type: Some(Deb)`。解包后的服务、内核与迁移脚本摘要和打包输入一致。
- 使用独立挂载、PID、网络命名空间，以及解包后的实际发布文件，重演 v1 服务运行内核 → 执行 deb 迁移 → v2 服务恢复内核。使用项目现有 Rust IPC 客户端验证读取状态、启动、HTTP API 就绪、配置 payload 热加载和停止。
- 隔离测试同时验证用户归属迁移幂等性、0600 权限与不匹配记录保留。测试中的 systemd 管理命令由隔离进程控制器替代，未连接主机 D-Bus；真实主机安装验收结果见下节。

构建仍有既有的 Rust 未使用项、未来兼容性以及前端大分块／浏览器数据陈旧警告，均未阻止构建与上述检查。

安装包、SHA256 及本次验证记录位于 `output/`。原本地修改的补丁和源码备份保存在 `output/deb-update-20261210-020408/`。

## 本机安装验收

2026-12-10 安装后的实际状态：

- dpkg：`nyanpasu 3.0.5 install ok installed`；安装包 SHA256 为 `f228694a512842f7397c41dbd9e1f69a6c35f5d5b2518d9530dfc2e28c0f4415`。
- systemd：后台运行，IPC 返回服务 `2.0.5`，内核 `Running`、健康 `Healthy`，连续失败次数为 0。
- 实际内核 HTTP API 返回 `v1.19.34`；代理快照 10 项、提供商 2 项、规则 12142 条；规则模式、混合端口 7890、TUN 开启。
- 通过本机代理访问 GitHub 返回 HTTP 200；客户端已启动并保留原有静默启动设置，打开主面板后已目视确认流量曲线、连接统计和服务运行状态正常。
- 安装前备份位于本机 `~/.local/state/nyanpasu-install-backups/20261210-021615-v3.0.5/`，包含旧程序、配置、用户数据与 systemd 注册；备份不上传 GitHub。

源码同步保留构建、迁移、测试和说明。`output/` 中的安装包与验证产物，以及独立上游源码副本 `backend/nyanpasu-runtime/` 保留本地；项目实际构建通过版本清单下载服务，不依赖该源码副本。
