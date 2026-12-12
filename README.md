<div align="center">

<img src="src/assets/swallow.svg" alt="SwallowMail" width="80" height="80" />

# SwallowMail

**轻量级桌面邮件客户端** — 基于 Tauri 2.0 · React 18 · Rust

多账户管理 · 邮件规则 · 统一收件箱 · 草稿与打印 · 托盘常驻 · 暗色模式 · 本机加密存储

[![Tauri](https://img.shields.io/badge/Tauri-2.0-blue?logo=tauri&logoColor=white)](https://v2.tauri.app/)
[![React](https://img.shields.io/badge/React-18-61DAFB?logo=react&logoColor=white)](https://react.dev/)
[![Rust](https://img.shields.io/badge/Rust-2021-000000?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![TypeScript](https://img.shields.io/badge/TypeScript-5.5-3178C6?logo=typescript&logoColor=white)](https://www.typescriptlang.org/)
[![License](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/Platform-Windows-0078D4?logo=windows&logoColor=white)]()

</div>

---

## 📸 预览

<!-- 添加应用截图后取消注释 -->
<!--
<div align="center">
  <img src="docs/screenshots/light.png" alt="亮色模式" width="45%" />
  <img src="docs/screenshots/dark.png" alt="暗色模式" width="45%" />
</div>
-->

> 📷 添加截图：将应用截图放入 `docs/screenshots/` 目录，然后取消上方注释。

---

## ✨ 功能特性

### 📬 账户管理
- **多账户支持** — QQ 邮箱、163 邮箱、126 邮箱、Gmail、Outlook 及自定义 IMAP/SMTP
- **预设配置** — 内置主流邮箱服务商的 IMAP/SMTP 参数，开箱即用
- **账户编辑** — 修改显示名、密码、服务器配置
- **OAuth2 授权（后端已实现，界面接入中）** — 微软设备码授权、access token 缓存与过期刷新、refresh token 加密存储均已实现；账户添加界面尚未接入，Outlook 消费级邮箱目前仍提示暂不支持

### 📨 邮件收发
- **IMAP 同步** — 文件夹浏览与邮件列表同步
- **实时推送** — 收件箱使用 IMAP IDLE，服务器一有变化立即同步；不支持 IDLE 时自动回退到定时轮询
- **分页加载** — 首次同步只取最新 50 封，可「加载更早邮件」继续向前翻页
- **双密度模式** — 紧凑 / 舒适两种列表密度
- **安全阅读** — HTML / 纯文本切换，iframe sandbox 隔离渲染
- **撰写发送** — 附件上传、账户签名自动附加
- **草稿箱** — 未写完的邮件可保存到账户实际草稿箱（`uid = 0` 纯本地记录），支持续写覆盖与删除，不参与服务器增量同步
- **收件人补全** — 输入收件人时按历史联系人自动补全，按往来次数排序
- **打印邮件** — 只输出主题、收发件人与正文，不带侧边栏与邮件列表
- **邮件操作** — 已读/未读、星标、删除、移动

### 🧠 高级功能
- **统一收件箱** — 跨账户聚合所有收件邮件
- **搜索与线程** — 邮件搜索与会话线程视图
- **规则过滤器** — 按 Subject / From / To 匹配，支持 MoveTo / MarkRead / MarkFlagged / Delete
- **规则自动应用** — 同步新邮件时自动执行匹配规则
- **文件夹映射** — 自定义 Sent / Drafts / Trash / Junk 对应的服务器文件夹
- **定时同步** — 可配置同步间隔
- **桌面通知** — 新邮件系统通知
- **托盘常驻** — 可设置关闭窗口时隐藏到托盘，隐藏后 IDLE 与定时同步照常运行；托盘菜单提供显示主窗口 / 立即收取 / 退出，托盘图标同步未读数

### 🔒 安全与性能
- **密码加密** — AES-256-GCM 加密存储，每次加密使用随机 nonce（密文格式 `aes:<base64(nonce||ciphertext)>`）
- **密钥绑定本机** — 加密密钥随机生成后交给 Windows DPAPI 保护，再存入数据库；复制 `swallowmail.db` 到其他电脑/用户无法解密
- **XSS 清洗** — 后端用 `ammonia` 按 HTML5 白名单解析清洗（脚本、事件属性、伪协议、meta refresh 全部移除），前端再用 sandbox iframe 隔离渲染
- **连接池** — IMAP 连接池上限 10，严格按最久未使用顺序淘汰
- **并行同步** — 多账户 `Promise.all` 并行执行
- **错误类型** — 存储层与命令层使用 `thiserror` 枚举，不再用字符串拼接错误
- **单元测试** — `cargo test` 覆盖纯函数、加密/迁移、LRU 与 SQLite 读写层；前端用 Vitest + Testing Library 覆盖账户解析、统一收件箱和分页逻辑

### 🎨 界面
- **暗色模式** — CSS 变量 + 系统偏好检测 + 手动切换
- **国际化** — 中文（zh-CN）/ 英文（en）

---

## 🛠️ 技术栈

<div align="center">

| | 技术 |
|:---:|:---:|
| **框架** | ![Tauri](https://img.shields.io/badge/Tauri-2.0-blue?logo=tauri&logoColor=white) |
| **前端** | ![React](https://img.shields.io/badge/React-18-61DAFB?logo=react&logoColor=white) ![TypeScript](https://img.shields.io/badge/TypeScript-5.5-3178C6?logo=typescript&logoColor=white) ![Zustand](https://img.shields.io/badge/Zustand-4.5-orange) |
| **后端** | ![Rust](https://img.shields.io/badge/Rust-2021-000000?logo=rust&logoColor=white) |
| **构建** | ![Vite](https://img.shields.io/badge/Vite-5-646CFF?logo=vite&logoColor=white) ![Cargo](https://img.shields.io/badge/Cargo-build-DEA584?logo=rust&logoColor=white) |
| **存储** | ![SQLite](https://img.shields.io/badge/SQLite-bundled-003B57?logo=sqlite&logoColor=white) |
| **加密** | ![AES](https://img.shields.io/badge/AES-256--GCM-critical) ![SHA2](https://img.shields.io/badge/SHA-256-blue) |
| **协议** | IMAP · SMTP |
| **i18n** | i18next · react-i18next |

</div>

### Rust 核心依赖

| 用途 | 依赖 |
|:---:|:---|
| 邮件解析 | `mail-parser` |
| IMAP 客户端 | `imap` + `native-tls` |
| SMTP 发送 | `lettre` |
| 数据库 | `rusqlite` (bundled) |
| 加密 | `aes-gcm` + `sha2` + `base64` |
| OAuth2 | `ureq`（微软设备码与 token 端点）+ `sha2` |
| 密钥保护 | `windows-sys`（DPAPI） |
| HTML 清洗 | `ammonia` |
| 异步运行时 | `tokio` |
| 序列化 | `serde` + `serde_json` |
| 时间处理 | `chrono` |
| 正则匹配 | `regex` |
| 错误处理 | `thiserror` + `anyhow` |

---

## 🏗️ 架构概览

```
┌─────────────────────────────────────────────────────┐
│                    SwallowMail                       │
├──────────────────────┬──────────────────────────────┤
│     Frontend (React)  │      Backend (Rust/Tauri)    │
│  ┌────────────────┐  │  ┌────────────────────────┐  │
│  │   Components   │  │  │     Tauri Commands     │  │
│  │  Account/Mail/ │  │  │  IMAP Pool / Rules     │  │
│  │  Compose/Common│  │  ├────────────────────────┤  │
│  ├────────────────┤  │  │      Mail Module       │  │
│  │    Stores      │  │  │  Account / Folder /    │  │
│  │  Zustand State │  │  │  IMAP / SMTP / Store   │  │
│  ├────────────────┤  │  ├────────────────────────┤  │
│  │   i18n / CSS   │  │  │ SQLite + DPAPI 密钥    │  │
│  └────────────────┘  │  └────────────────────────┘  │
└──────────────────────┴──────────────────────────────┘
```

---

## 📁 项目结构

```
SwallowMail/
├── src/                              # 前端源码 (React + TypeScript)
│   ├── components/
│   │   ├── account/                  #   账户管理（添加/编辑对话框）
│   │   ├── common/                   #   通用组件（设置/侧边栏/Toast）
│   │   ├── compose/                  #   撰写邮件窗口
│   │   └── mail/                     #   邮件列表与阅读器
│   ├── stores/
│   │   ├── mailStore.ts              #   主状态管理（Zustand）
│   │   └── settingsStore.ts          #   设置状态（persist 持久化）
│   ├── i18n/                         #   国际化资源
│   │   ├── zh-CN.json
│   │   └── en.json
│   ├── styles/
│   │   └── global.css                #   全局样式 + 暗色模式变量
│   ├── App.tsx
│   └── main.tsx
├── src-tauri/                        # 后端源码 (Rust)
│   └── src/
│       ├── lib.rs                    #   Tauri 入口，AppState，命令注册
│       ├── commands.rs               #   Tauri 命令，IMAP 连接池，规则自动应用
│       └── mail/
│           ├── model.rs              #   数据模型 + 服务商预设表（单一来源）
│           ├── account/mod.rs        #   账户工厂（由预设表驱动）
│           ├── folder/               #   文件夹构建与名称本地化（按语言缓存）
│           ├── imap/                 #   IMAP 连接与邮件同步
│           │   ├── client.rs         #     连接管理与 Modified UTF-7 解码
│           │   ├── pool.rs           #     严格 LRU 连接池
│           │   └── sync.rs           #     分页同步、RFC 2047 解码、正文/附件提取
│           ├── rules.rs              #   规则匹配（纯函数，可单测）
│           ├── text.rs               #   主题归一化 / 预览截断 / ammonia HTML 清洗
│           ├── crypto.rs             #   AES-256-GCM 密码加密 + DPAPI 密钥保护/迁移
│           ├── smtp/mod.rs           #   SMTP 发送
│           └── store/mod.rs          #   SQLite 持久层（StoreError + 密码迁移）
├── index.html
├── package.json
└── src-tauri/Cargo.toml
```

---

## 🚀 快速开始

### 环境要求

| 依赖 | 版本 | 安装 |
|:---:|:---:|:---|
| Node.js | >= 18 | [nodejs.org](https://nodejs.org/) |
| Rust | >= 1.70 | [rust-lang.org](https://www.rust-lang.org/tools/install) |
| Windows SDK | - | [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/) |

> 💡 **Windows 用户**：需安装 [Visual Studio C++ Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/)（勾选 "C++ build tools" 工作负载）。

### 安装与运行

```bash
# 1. 克隆项目
git clone https://github.com/your-username/SwallowMail.git
cd SwallowMail

# 2. 安装前端依赖
npm install

# 3. 启动开发模式（Rust 依赖首次自动编译）
npm run tauri dev
```

### 构建发布

```bash
# 构建生产版本
npm run tauri build
```

构建产物位于 `src-tauri/target/release/bundle/`。

### 开发命令

| 命令 | 说明 |
|:---|:---|
| `npm run dev` | 启动 Vite 前端开发服务器 |
| `npm run tauri dev` | 启动 Tauri 开发模式（前端 + 后端热重载） |
| `npm run build` | 构建前端（TypeScript 检查 + Vite 打包） |
| `npm run test` | 运行前端 Vitest 测试 |
| `npm run tauri build` | 完整构建发布版本 |
| `cargo check` | 仅检查 Rust 编译（在 `src-tauri/` 目录下） |
| `cargo test` | 运行 Rust 单元测试（在 `src-tauri/` 目录下） |
| `npx tsc --noEmit` | 仅检查 TypeScript 类型 |

### 测试

```bash
# Rust：协议解码、HTML 清洗、加密/迁移、LRU、SQLite 读写
cd src-tauri && cargo test

# 前端：账户解析、统一收件箱、分页状态、草稿、联系人补全、打印
npm test
```

---

## 🔐 安全设计

| 措施 | 说明 |
|:---:|:---|
| **密码加密** | AES-256-GCM 加密存储，每次加密使用由系统 CSPRNG 生成的随机 nonce |
| **密钥保护** | 随机 32 字节密钥由 Windows DPAPI（当前用户范围）保护后存入数据库；换机器/换用户无法解保护 |
| **格式兼容** | 可解密旧版编译期密钥写下的 `aes:` 与更早的 `enc:` 数据；打开数据库时自动迁移到本机密钥 |
| **HTML 渲染** | iframe sandbox 隔离，禁止脚本执行与外部跳转 |
| **XSS 清洗** | 后端用 `ammonia` 按 HTML5 白名单解析，只保留白名单标签/属性；`script`、事件属性、`javascript:`、`data:`、meta refresh 均被移除 |
| **传输加密** | IMAP / SMTP 连接使用 SSL/TLS |

> ⚠️ 本项目是**本地加密存储**，不是端到端加密（E2E）——邮件在服务器上仍是明文。
>
> 密钥保护依赖 Windows DPAPI，因此当前发布目标仅 Windows；macOS / Linux 需要接入
> Keychain / Secret Service 才能达到同等的「绑定本机」效果（见 Roadmap）。
>
> 注意：DPAPI 保护的是「密钥」，不是整个数据库。邮件正文、主题等元数据仍以明文存放在
> SQLite 中；如果需要连元数据一起加密，应迁移到 SQLCipher。

---

## 💾 数据存储

| 项目 | 说明 |
|:---:|:---|
| 数据库 | `swallowmail.db`（SQLite，随应用数据目录存储） |
| 密码 | AES-256-GCM 加密，随机 nonce，密文内含 nonce |
| 密钥 | 随机 32 字节密钥经 Windows DPAPI 保护后存于 `app_meta` 表，不落明文 |
| 迁移 | 旧版 `enc:` / 编译期密钥 `aes:` 可读并自动重加密；消息表缺 `attachments`、账户表缺 `folder_mapping` 时自动补列 |

---

## 🗺️ Roadmap

- [ ] Outlook OAuth2 授权界面接入（后端设备码授权与 token 刷新已完成）
- [ ] 草稿箱自动保存
- [ ] 邮件标签/分类系统
- [ ] PGP/MIME 端到端加密
- [ ] 统一收件箱的服务端分页
- [ ] macOS / Linux 适配（接入 Keychain / Secret Service 保护密钥）
- [ ] 插件系统
- [ ] 多语言扩展（日语、韩语等）

---

## 🤝 Contributing

欢迎贡献！请遵循以下流程：

1. Fork 本仓库
2. 创建功能分支：`git checkout -b feature/your-feature`
3. 提交更改：`git commit -m 'Add some feature'`
4. 推送分支：`git push origin feature/your-feature`
5. 提交 Pull Request

### 编码规范

- **Rust**：新增 Tauri 命令须在 `lib.rs` 的 `invoke_handler` 中注册；AppState 锁定顺序：先 store 后 imap_sessions
- **TypeScript**：所有 UI 文本须添加 i18n key（`zh-CN.json` + `en.json`）；组件使用函数式组件 + hooks
- **数据库**：Schema 变更须向后兼容（`ALTER TABLE ADD COLUMN` 带 `DEFAULT`）

---

## 🙏 致谢

| 项目 | 用途 |
|:---|:---|
| [Tauri](https://v2.tauri.app/) | 跨平台桌面应用框架 |
| [React](https://react.dev/) | 用户界面构建 |
| [Zustand](https://github.com/pmndrs/zustand) | 轻量级状态管理 |
| [imap](https://crates.io/crates/imap) | IMAP 协议客户端 |
| [lettre](https://crates.io/crates/lettre) | SMTP 邮件发送 |
| [mail-parser](https://crates.io/crates/mail-parser) | 邮件格式解析 |
| [rusqlite](https://crates.io/crates/rusqlite) | SQLite 绑定 |
| [aes-gcm](https://crates.io/crates/aes-gcm) | AES-256-GCM 加密 |

---

## 📄 License

本项目基于 [MIT License](LICENSE) 开源。

---

<div align="center">

**SwallowMail** — 用 Rust 与 React 打造的轻量邮件体验

</div>