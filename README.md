# 推理小说阅读管理助手

本地优先的书籍管理工具：**Tauri GUI（Windows 桌面 / Android）**，附带的 Rust CLI 已弃用（源码保留，见[下文](#cli已弃用)）。
导入 EPUB 时自动完成元数据增强（claspclub 匹配、LLM 简介融合、封面抓取、豆瓣短评精选），
提供统一拼音命名书库、豆瓣短评知识库、系列合并、内置阅读器、WebDav 多设备同步与"书虫"AI 阅读助手。
以推理小说为主要场景，但**同样适用于其他类型书籍**（手动提供豆瓣链接即可，见[下文](#不止推理小说)）。

**核心承诺：你自己的原始 EPUB 文件永远不被修改** —— 所有元数据只写入书库副本与本地数据库。

---

## 功能总览

| 模块 | 说明 |
| :--- | :--- |
| 书库管理 | 多书库（书库名 slug 唯一、独立主题色/固定标签），EPUB 以 `[系列拼音-N] 作者拼音-书名拼音.epub` 统一命名；**封面缺失自动恢复**（启动时扫描，按 本地缓存 → EPUB 内嵌 → 远程来源 依次找回，设置页可手动触发） |
| 智能导入 | 单本 / 批量（递归扫描）/ 拖拽；自动匹配 claspclub 条目 → LLM 融合无剧透简介 → 封面下载（OSS/豆瓣防盗链兜底）→ 豆瓣短评按有用数取 top5（≥15 汉字过滤）；无匹配时可手动粘贴豆瓣书籍页链接（任意类型书籍） |
| 书架 | 阅读状态（想读/在读/已读）、多维度筛选、拼音排序、实时搜索 |
| 内置阅读器 | 按章节渲染 EPUB 正文（统排样式），字号调节、进度记忆、移动端滑动手势；「排版」可选上下滚动或自动分页（左右/上下翻页，页高对齐行栅格不切割文字） |
| 书架视图 | 网格 / 列表（封面左、信息右）/ 仅封面三种显示方式，封面大小可调（窄屏默认小） |
| 系列合并 | 多选同系列书籍合并为单个 EPUB，资源重写 + LLM 融合简介，保留各卷来源与短评 |
| 书虫 AI | 右下角悬浮助手：查询书架、搜索/读取 EPUB 正文；查暗扣书籍与九类百科、豆瓣短评/热门书评及全文，回复携带来源和工具轨迹；会话可导出/导入 |
| WebDav 同步 | 每书库独立配置（坚果云 / NextCloud 等），**推拉双向整库覆盖**，移动端与 PC 互通 |
| 数据统计 | LLM 用量按服务商/模型累计，按价格表实时换算成本（元），支持花费预算自动熔断 |

### Readest 系列兼容

- 新导入或编辑的书自动写入 Readest 可识别的系列信息。可以只填系列名，卷号留空时文件名前缀为 `[系列拼音]`。只有明确填写第 1 卷才会写入 `-1` 和对应的卷号。
- 旧书可在 **设置 → 书库 → 修复系列信息** 中批量补齐。仅处理当前书库中已登记系列的 EPUB 副本，已兼容的文件会跳过。工具不会访问云端，也不会改动导入原件。
- 修复会改变 EPUB 文件指纹。已经在 Readest 阅读过的书，建议先备份阅读进度。已有书目可能需要重新导入才能刷新。需要跨设备同步时，在修复设备上推送书库，其他设备再拉取。

### 更新来源与作者

在书籍详情打开 **来源管理**，点 **重新获取全部**，依次更新这本书关联的 claspclub 和豆瓣资料与短评。中途可停止，已完成的来源会保留。某个来源失败时会列出原因，没取到有效短评时保留原短评。个人书评不参与替换。

如需更新书架上的作者，在目标来源点 **采用作者**。也可以单独采用封面、简介，或重设标签和系列。自动继承系列要求全部 claspclub 来源的系列名和卷号一致。采纳元数据会更新书库副本，可能改变文件名及 Readest 指纹。

### 字数统计

- 书架顶部点开册数与字数，可看当前搜索、筛选结果的总字数、每册均值和各阅读状态的分布。书架支持按字数排序，单本详情显示精确计数。
- 后台按 EPUB 的阅读顺序统计。汉字、假名和韩文音节逐字计，连续外文字母或数字按词计。跳过导航、注音、脚本、标记为隐藏的元素、空白和标点。扉页、附录等排在阅读顺序内的文字可能计入，图片不做 OCR。
- 只读取书库副本，按文件 SHA-256 在本机缓存统计结果。统计中和无法读取的书不参与均值。

### WebDAV 同步

- **同步到云端** 会上传变更的 EPUB、封面和当前书库的数据库快照，移除云端多出的书籍和封面。其他书库的记录与全局 LLM 用量不会写进新快照。
- **从云端同步** 会先核对云端数据库快照和目录，再下载 EPUB 与封面。传输成功后按目标书库覆盖数据库（含短评、来源、书评），删除本地多出的文件。旧版平铺目录仍支持无快照导入。
- 仅手动触发，**仅对当前书库生效**。同步期间可查看进度并打断。
- 同名 EPUB 和封面用 **SHA-256** 比较，即使长度相同也能发现内容变化。客户端每次校验本地文件，先查本机缓存，必要时再读云端清单。兼容坚果云官方 HTTPS 服务的无引号 ETag。
- 推送成功后维护 `mystery_novel.hashes.v1.json`。新设备已有相同文件时可以复用清单，空设备仍需下载书籍和封面。清单缺失、损坏、文件版本变化或服务端未提供可用 ETag 时会逐个校验。数据库快照每次整份传输。
- 「跳过」只数 EPUB。「缓存命中」包含 EPUB 和封面，分别列出本机与云端清单的命中数。
- 遇到 HTTP 429 或 503 会降到串行并有限重试。若服务端要求长时间等待或持续拒绝请求，同步会暂停。稍后再次选择原来的同步方向，已完成的文件可复用，未完成的单个文件从头传输。
- 从云端拉取会沿用来源书库的添加顺序。旧版快照按来源书籍 ID 排序。未登记的文件按文件名依次补入书架。
- [坚果云的 WebDAV 限制](https://help.jianguoyun.com/?p=2064)按单次列目录返回的文件和文件夹合计 750 项计算。书籍和封面分别计数，接近 700 项时新增文件会放入云端的 `mna-part-0001/` 等目录。电脑和手机上的书库仍保持平铺。**使用分目录前请先更新所有同步设备**，旧客户端无法识别子目录中的书籍。
- 如果旧目录已达到上限，或者快照中的文件缺失，应用会停止覆盖和清理。请保留旧云端目录，在资料完整的设备上改用一个新的远程目录并推送成功，再让其他设备切换到同一目录拉取。首次上传仍可能触发按时段计算的请求限额。
- ⚠️ 覆盖语义：任一方向的同步都会以源端为准，**目标端多出的书籍（含书评）会被移除**，请先想清楚方向。
- 推荐坚果云：在坚果云网页版「账户信息 → 安全选项」添加应用密码，填入 WebDav 页签即可。
- 凭据明文保存在本机 config.toml；远端布局 `{远程目录}/{书库名}/`，同名书库跨设备自动对齐。

---

## 使用方法

### GUI（推荐）

```bash
# 开发调试（桌面）：自动拉起 vite 与应用窗口
cargo tauri dev

# 独立构建（不经 tauri CLI）：必须启用 custom-protocol 特性才会内嵌前端，
# 否则产物运行时依赖 vite dev server，直接运行会是白屏
cd frontend && npm install && npm run build && cd ..
cargo build --manifest-path src-tauri/Cargo.toml --features tauri/custom-protocol
# 运行 target/debug/mystery-gui.exe
```

> ⚠️ **不要**用裸 `cargo build` / `cargo build --workspace` 后直接运行
> `target/debug/mystery-gui.exe` —— 那是开发模式产物（前端走 devUrl 的
> vite dev server，未内嵌），dev server 没在跑就是白屏；启动时的报错弹窗
> 也会给出同样的指引。开发用 `cargo tauri dev`，出包用 `cargo tauri build`。

首次启动会引导**创建书库**（选择本地目录）。

- **加书**：工具栏「＋ 加书」选择单个 EPUB；「批量加书」选择文件夹递归导入
  （下拉菜单中可开启「唯一结果自动导入」。仅中文书名且 claspclub 唯一匹配时跳过确认，多结果中即使有同名项也要手选）。
- **书架**：「显 示」菜单切换网格 / 列表 / 仅封面视图并调整封面大小；「多选」进入批量模式，
  可批量改状态/删除，或开启「合并模式」合并系列。
- **阅读**：详情页「阅读」打开内置阅读器；滚动模式下 `←/→` 键或点按左右边缘翻章，
  分页模式下翻页；移动端支持左右滑动手势；「排 版」可切换滚动 / 自动分页（左右或上下翻页）。
- 点书架右上角「设置」可切换书库、LLM、WebDAV 和网络四个标签。手机窄屏下标签在顶部，内容区独立滚动。
  LLM 未配置时一切功能照常（简介直接拼接、书评手动输入），只是少了 AI 增强。

### CLI（已弃用）

> ⚠️ **CLI 已弃用**：不再通过 CI 构建与发布，新功能只进 GUI。
> 源码保留（`src/main.rs`，核心库与 GUI 共用），有需要可自行编译：
> `cargo build --release`（产物 `target/release/mystery-novel-agent(.exe)`）。
> 既有命令与行为不变，文档保留供参考。

```bash
cargo run -- add <EPUB 或文件夹>            # 导入并增强元数据（文件夹 = 批量）
cargo run -- add <EPUB> --merged            # 合并本模式（多选 claspclub 条目）
cargo run -- list [--limit N] [--search 关键词]
cargo run -- finish                         # 标记读完 + AI 书评对话
cargo run -- delete <ID>                    # 删除书籍（原始文件不动）
cargo run -- sync                           # 检测已连接的阅读设备并复制书籍
cargo run -- merge --series <系列名>        # 按系列名合并；或 --ids 1,2,3 按书籍 ID 合并
cargo run -- library set <PATH>             # 配置书库路径
cargo run -- shelf                          # 渲染 HTML 书架到书库目录
```

CLI 与 GUI 共用同一份 config.toml 与数据库。

### 数据位置

- 桌面：配置 `%APPDATA%/mystery-novel-agent/config.toml`（Windows）或
  `~/.config/mystery-novel-agent/config.toml`（Linux/macOS）；
  数据库同目录下 `mystery_novel.db`。
- Android：应用私有目录（`app_data_dir`），书库目录首次创建时由内置文件浏览器选择
  （建议选择应用私有目录，避免系统"所有文件访问"授权问题）。

### 试用指南

仓库 `sample/` 目录下提供了两本可供试用的 EPUB（详见 [sample/README.md](sample/README.md)）：

- 绫辻行人《钟表馆事件》—— 长篇小说代表；
- 大山诚一郎《密室收藏家》—— 短篇小说集代表。

两本书在推理小说数据库[暗扣 (claspclub)](https://claspclub.com/) 与豆瓣上均有资料，
可以完整体验"匹配 → 元数据增强 → 短评抓取"的导入流水线。快速上手：

1. 克隆仓库后先安装前端依赖：`cd frontend && npm install && cd ..`；
   然后 `cargo tauri dev` 启动应用，创建一个书库（目录随意，书会被复制进去，原始文件不动）；
2. 「＋ 加书」选择 `sample/` 下的 EPUB → 在搜索结果中确认匹配（可编辑书名/作者/标签）；
3. 导入后在详情页查看封面、无剧透简介、豆瓣短评；「阅读」试读内置阅读器；
4. 想体验 AI 增强（LLM 简介融合、书虫助手、AI 书评），先在「设置 → LLM」填入任意
   OpenAI 兼容服务的 Endpoint 与 API Key —— 未配置时一切功能照常，只是少了 AI 部分。

### 不止推理小说

目前的自动化数据源以推理小说为主（claspclub 为推理小说专门站），但**本工具同样适合管理其他类型的书籍**：

- **豆瓣是通用数据源**：导入时若 claspclub 无匹配，可以跳过搜索、直接粘贴
  `book.douban.com/subject/...` 书籍页链接（每行一条，支持同一本书的多个版本），
  即可回填书名/作者/简介/封面并抓取豆瓣短评 —— 文学、社科、漫画、轻小说均可如此入库；
- **导入后随时补挂**：详情页「来源」管理弹窗可随时粘贴豆瓣链接添加来源、重抓短评、
  将某来源的封面/简介设为书籍主数据；
- **标签体系自定义**：每个书库可设置自己的固定标签（默认"推理小说"，可改为
  "文学"、"轻小说"等），标签亦可逐本编辑，因此可以为不同类型的书分别建库。

---

## 构建

### 环境要求

- Rust 1.85+（edition 2024）
- Node.js 18+ 与 npm（前端为 React + Vite）
- Tauri CLI：`cargo install tauri-cli --version ^2`
- Android 构建（可选）：Android Studio（SDK + NDK r27+）、JDK 17、
  环境变量 `ANDROID_HOME` 与 `NDK_HOME`

### 桌面

```bash
cargo install tauri-cli --version "^2"
cd frontend && npm install && cd ..
cargo tauri dev        # 开发调试
cargo tauri build      # 产出安装包（target/release/bundle/）
```

### Android

```bash
cargo tauri android init        # 仅首次
cargo tauri android dev         # 真机/模拟器调试
cargo tauri android build       # 产出 APK/AAB
```

> **移动端存储说明**：
> - 封面缓存固定存放于**应用私有目录**（`{应用数据目录}/covers`），不会被系统图库收录，也不受书库目录权限影响；
> - EPUB 仍保存在创建书库时选择的目录。若选择公共存储（如 `/storage/emulated/0/...`），
>   需在系统设置中授予应用「所有文件访问」权限 —— 同步遇写入失败时会弹窗引导一键跳转授权页；
> - 不想授予权限的话，把书库目录设为应用私有目录即可（`fs_roots` 中的应用数据目录），无需任何授权。

### 仅 CLI（已弃用）

```bash
# CLI 已弃用（不随 CI 构建发布），以下为自行编译方式；产物：target/release/mystery-novel-agent(.exe)
cargo build --release
```

### GitHub 构建

推送 `v主版本.次版本.修订号` 标签会构建 Windows、Linux、Android、macOS 安装包，并检查 iOS 真机和模拟器的 Rust 编译。全部成功后才会发布。普通 `main` 推送不触发构建。

可选的缓存预热入口在 **Actions → build-release → Run workflow**，选择默认分支 `main`。运行一次会编译各目标以填充依赖缓存，耗用构建时间，用临时密钥完成 Android 构建，不使用正式签名密钥或上传安装包。后续标签可以复用默认分支缓存。适合依赖升级后或准备连续发版时使用。

### 测试与静态检查

```bash
cargo test --workspace          # 单元测试（数据库/同步/爬虫解析等）
node --test frontend/tests/*.test.mjs
npm --prefix frontend run build # tsc 类型检查 + 前端打包
cargo run -- --help             # 验证 CLI 结构
```

---

## 调试

- **debug 版 mystery-gui.exe 打开是白屏/报错弹窗**：裸 `cargo build` 的产物
  未内嵌前端（运行时加载 devUrl）——用 `cargo tauri dev` 开发、
  `cargo tauri build` 出包，或独立构建时加
  `--features tauri/custom-protocol`（见[使用方法](#gui推荐)）。
- **日志**：`tracing` 全局日志，`RUST_LOG=debug cargo tauri dev` 提升级别；
  WebDav 同步、导入降级链的关键节点均有 info/warn 日志；
  GUI 日志同时写入数据目录 `app.log`（release 下 stdout 不可见时用于事后诊断）。
- **桌面 DevTools**：debug 构建下右键 → 检查（Inspect），Network 页可看到全部 `invoke` IPC 调用。
- **Android**：`adb logcat -s tauri` 查看原生日志；debug 构建可在 chrome://inspect 调试 WebView。
- 在手机或电脑上打开「设置 → WebDAV → 查看同步日志」，可查看最近的同步记录和重试原因，点「刷新」读取最新日志。
- **同步排查**：
  - 连接失败 → 检查地址是否以 `http(s)://` 开头、账号/应用专用密码；
  - 云端目录为空 → 需先在另一台设备「同步到云端」；
  - 封面不显示 → 封面文件名为内容哈希，跨设备自动重定位到本地书库 `covers/` 目录，
    确认推送端已执行过一次「同步到云端」。

## 架构速览

```text
src/            Rust 核心库（CLI 与 GUI 共用）
├── main.rs       clap CLI 路由
├── ingestion.rs  导入流水线（搜索→选择→增强→写库副本→入库）
├── spider.rs     claspclub API + 豆瓣短评解析
├── agent.rs      LLM 客户端（多 Provider）
├── webdav.rs     WebDAV 推送/拉取（整库覆盖），webdav/ 提供清单校验和限流退避
├── book_text/word_count.rs     EPUB 字数统计和设备本地缓存
├── db.rs         SQLite（建表/迁移/查询/远端快照覆盖）
├── config.rs     config.toml（多书库 + 多 Provider LLM + WebDav）
└── ...

src-tauri/      Tauri GUI 壳（桌面 + Android）
frontend/       React + Vite 前端
```

依赖分层无环：`ingestion → {spider, agent, db, config, library}`。详见 [ARCHITECTURE.md](ARCHITECTURE.md)。

## 开发方向

以下为规划中的方向（**尚未实现**），按优先级大致排序：

1. **轻小说数据源**：基于[轻小说机翻机器人](https://n.novelia.cc/)设计新的数据源，
   支持 web 小说与文库本轻小说的元数据匹配与内容管理，与现有 claspclub / 豆瓣来源并列。
2. **论文支持**：在 EPUB 之外增加对论文的管理 —— 提取摘要与正文内容供 agent 理解，
   并基于内容自动生成标签。
3. **数据源插件化**：将 claspclub、豆瓣、轻小说机翻机器人这些数据源重构为插件形式，
   提供统一的数据源接口，支持用户自行编写扩展接入新的站点。

## 许可

仅供个人学习与阅读管理使用；claspclub / 豆瓣数据版权归原站所有。
