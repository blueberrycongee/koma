<p align="center">
  <img src="assets/banner.png" alt="Koma —— 只留一帧，不留一兆。" width="100%">
</p>

<p align="center">
  <a href="https://github.com/blueberrycongee/koma/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/blueberrycongee/koma/actions/workflows/ci.yml/badge.svg"></a>
  <img alt="macOS 14+" src="https://img.shields.io/badge/macOS-14%2B-111111?logo=apple&logoColor=white">
  <img alt="idle footprint" src="https://img.shields.io/badge/%E5%B8%B8%E9%A9%BB%E5%86%85%E5%AD%98-11.3%20MiB-1F6FEB">
  <img alt="MIT" src="https://img.shields.io/badge/license-MIT-2EA043">
</p>

<p align="center">
  <a href="README.md">English</a> · <strong>简体中文</strong>
</p>

> **只留一帧，不留一兆。**
>
> Koma 是一个常驻仅 **10.9 MiB** 的原生 macOS 截图工具：微信级截图与标注、
> 120 Hz 热路径、滚轮缩放的悬浮贴图、低内存滚动长截图、完全离线的 Vision
> OCR、原生设置面板，以及为 AI Agent 准备的一键落盘路径。

没有 WebView，没有 Electron，没有 JavaScript VM。常驻的菜单栏 agent 用
Rust + `objc2` 编写，像素交给 `AppKit`、`CoreGraphics`、`ScreenCaptureKit`
和 `Vision`；所有窗口都住在短命的辅助进程里，退出时把 AppKit 状态一并带走。

## 为什么是 Koma

- **常驻 10.9 MiB，退出即清零。** 菜单栏 agent 从不创建窗口。截图、贴图、
  OCR、滚动长截图和设置各自运行在辅助进程里，结束后 agent 回到空闲基线
  （实测截图后 −0.09 至 −0.11 MiB）。任务结束后不会残留 `CGImage`、`IOSurface`、
  WindowServer 窗口或交接 PNG。
- **120 Hz 级跟手。** 截图辅助进程每 4 ms 泵一次 UI；`perf-probe.sh` 用
  200 个按 120 Hz 节拍注入的事件压真实覆盖层：三次合体门禁的中位在
  **0.09–0.63 ms**（P99 ≤ 2.9 ms）；贴图拖拽 **0.09 ms**、缩放
  **0.13 ms**——全部远在 8.3 ms 单帧预算内。
- **长截图不付内存账单。** 工具栏 `L` 把选区交给点击穿透的滚动辅助进程：
  每 180 ms 只抓该区域，保留灰度重叠带和磁盘 spool（从不保留整帧），
  流式写出 PNG，所以再长的页面峰值也只有几 MiB。
- **完整的微信截图流程，原生像素。** 多显示器冻结覆盖层、智能窗口吸附、
  8× 像素放大镜、六种标注工具与样式栏、撤销/重做，以及 Retina 像素级
  精确输出。
- **像窗口一样顺手的贴图。** 拖拽移动，滚轮/触控板围绕光标缩放 20 %–400 %，
  `⌘0` 复位，右键复制/保存/取路径/OCR，或把不透明度降到 50 % 临摹底图。
- **离线、零成本的 OCR。** 使用 Apple `Vision.framework`，不需要 API Key、
  不联网、没有按次计费。支持简体中文、繁体中文和英文。Vision 超过
  100 MiB 的工作集只存在于一个马上退出的进程里。
- **为 Agent 工作流而生。** 在截图里按 `⌘⇧C`，图片直接落到配置的临时
  目录（默认 `/tmp/koma/…png`），绝对路径进入剪贴板——粘贴给 Claude Code、
  Codex、Cursor 或其他 Agent，全程没有保存对话框。
- **可配置。** `~/.config/koma/config.toml`（或 `$KOMA_CONFIG`）保存
  快捷键、保存目录、文件名前缀、PNG/JPEG 与质量、临时目录、默认标注
  颜色/粗细、放大镜开关和开机自启。常驻 launcher 每 2 秒热重载，设置
  面板（`⌘,`）里的修改立即生效，无需重启。
- **小而可审计。** 两个 Mach-O：常驻 0.37 MiB 的 launcher + 按需加载的
  5.44 MiB helper；`Koma.app` 6.4 MiB，`.dmg` 4.0 MB。没有后台网络请求、
  没有自动更新器、没有遥测。MIT 许可。

## 20 秒上手

1. 按 <kbd>⌃</kbd><kbd>⌘</kbd><kbd>A</kbd>，屏幕冻结；拖一个区域，或点一个窗口。
2. 画矩形、箭头或文字；在样式栏里调整颜色和粗细。
3. <kbd>Enter</kbd> 或 <kbd>⌘</kbd><kbd>C</kbd> 复制带标注的像素；
   <kbd>P</kbd> 把它贴到屏幕上；<kbd>O</kbd> 交给 Vision 识字。
4. <kbd>⌘</kbd><kbd>⇧</kbd><kbd>C</kbd> 把图片落到 `/tmp/koma` 并复制路径；
   <kbd>L</kbd> 把同一选区变成滚动长截图。

## 功能

### 截图

- **全局快捷键** —— 通过 Carbon 注册微信同款 `⌃⌘A`，不需要辅助功能权限。
  被占用时自动回退到 `⌥⌘A`、`⌃⇧A`、`⌘⇧A`，菜单里会显示当前生效的组合。
  菜单里的「截图」项也会启动同一个辅助进程；快捷键是 AppKit 的 key
  equivalent，系统自己右对齐画出 `⌃⌘A`，标题里不写键名。
- **ScreenCaptureKit，Retina 精确** —— 每块显示器抓取一张冻结帧，尺寸为
  `points × backingScaleFactor`。首帧在后台线程抓取，与覆盖层启动重叠；
  只有光标跨到另一块屏幕时才按需抓取。
- **冻结覆盖层** —— 每块显示器一个覆盖层，位于所有 Space 与全屏 App 之上。
  原生 `CALayer` 树绘制暗色蒙版、选择边框、八个控制点和实时尺寸，UI
  引擎里不缓存图片。
- **智能窗口吸附** —— 用 `CGWindowListCopyWindowInfo` 过滤出真实窗口；
  悬停时把该窗口从蒙版里「抠」出来，旁边只挂一个浅色 `W × H` 胶囊
  （App 名和标题在窗口列表里，重复反而等于没信息）。单击选中整个窗口，
  `Option` 在重叠窗口间循环，拖到边缘 8 pt 内自动吸附。
- **精确选区** —— 自由拖拽、八个缩放控制点、选区内部拖动、`Shift`
  正方形、`Option` 从中心绘制、`⌘A` 全屏、方向键移动 1 px
  （`Shift` 10 px）、双击/`Enter`/`⌘C` 复制、右键先清除再退出、
  `Esc` 先清除再退出。
- **像素放大镜** —— 15×13 像素采样、8× 最近邻放大，浮在浅色卡片里
  （0.5 pt 发丝边 + 系统阴影，没有网格），中心十字线是静态路径；
  实时显示像素坐标、RGB 和 HEX。按 `C` 复制颜色并短暂提示「Copied #HEX」。
  靠近屏幕边缘时自动翻转，选区确定后隐藏。
- **动作** —— 复制（剪贴板同时放 PNG 和 TIFF）、保存（`NSSavePanel`）、
  临时（写入 `/tmp/koma/koma-YYYYMMDD-HHMMSS.png` 并复制绝对路径）、取消。
  工具栏是一条 40 pt 高的浅色磨砂胶囊，15 个图标全部用同一条 1.45 pt
  圆头矢量细线绘制（`src/sf_icon.rs`）：零图片资产、任意 Retina 倍率锐利；
  悬停 150 ms 后浮出极轻的胶囊提示，写着中文名和淡灰快捷键。

### 标注

- **六种工具** —— 矩形、椭圆、箭头、自由画笔、马赛克（框选打码或涂抹）、
  文字。快捷键 `R` / `E` / `A` / `B` / `M` / `T`，或点工具栏。
- **Apple 色板与粗细** —— 红 `#F44336`（默认）、琥珀、微信绿 `#07C160`、
  系统蓝 `#007AFF`、白、黑 `#1C1C1E`；三档粗细分别对应描边宽度、马赛克
  块大小或文字字号。`Shift` 画正方形/
  正圆并从锚点出发，`Option` 从中心绘制。
- **样式栏** —— 工具栏下方弹出的紧凑第二栏，选中绘图工具时出现。
  马赛克使用专属样式栏（`框选 / 涂抹 ｜ 三档块大小`），不再显示无意义的
  颜色圆点；其余五个工具仍显示三档粗细和六个色块。
- **不吞中文的输入** —— 点击处会出现一个无边框透明原生 `NSTextView`；
  marked text、输入法候选窗和多字组合都由 AppKit 处理，不会丢失。
  `⌘Enter` 或点击外部提交，`Esc` 取消。
- **撤销/重做** —— `⌘Z` / `⌘⇧Z` 与工具栏的撤销/重做图标；没有可撤销内容
  时图标自动变淡。历史记录存的是图形描述，只有几 KB。
- **像素级精确输出** —— 复制/保存/临时/贴图都按显示器真实倍率，把同一组
  矢量路径、CoreText 文字位图和马赛克网格重放进一张预乘位图。Retina
  像素与预览完全一致。

### 悬浮贴图

- **贴图**（`P` / `⌘P`）把带标注的选区写成临时 PNG，在选区的逻辑位置启动
  `koma --pin …`，然后截图辅助进程立刻退出。冻结的 3600 px 大图和覆盖层
  当场归还。
- 每张贴图都是独立的约 20 MiB 进程：无边框、原生阴影、发丝描边、圆角，
  位于普通窗口之上，覆盖所有 Space 与全屏 App。
- **拖拽**移动；**滚轮或双指捏合**围绕光标缩放 20 %–400 %，并短暂显示
  `125%` 徽标；**`⌘0`** 回到 100 %；**`⌘C`** 复制；**`⌘S`** 保存；
  **`Esc`/`⌘W`** 关闭。右键菜单包含复制、保存、取临时路径、本地 OCR、
  复位、50 %/100 % 不透明度、关闭。
- 关闭贴图即退出进程，不留任何东西。

### 本地 OCR

- **OCR**（`O`）裁出带标注的选区，交给 `koma --ocr`，截图辅助进程随即退出。
  OCR 进程负责解码、识别并显示结果面板，因此 Vision 的工作集不会和
  覆盖层重叠。
- 只用 Apple `Vision.framework`：`VNRecognizeTextRequest` 的 `.accurate`
  模式，`zh-Hans`、`zh-Hant`、`en-US`，开启语言纠正，在后台线程的
  `autoreleasepool` 中执行。离线、免费、不需要 API Key。
- 结果面板：可选中/滚动的原生 `NSTextView`，复制全部（`⌘C`）与关闭
  （`Esc`）；没有文字时显示「未识别到文字」。贴图的右键菜单也能调用。

### 滚动长截图

- **长图**（工具栏 `L`）把确认选区的全局矩形交给
  `koma-helper --scroll --x … --y … --w … --h …`，随后截图进程立刻退出：
  整屏冻结帧和覆盖层在第一行拼接结果到达前就已释放。
- 滚动辅助进程画一个点击穿透的发光边框和紧凑控制条（实时高度、帧数、
  复制/保存/临时/取消；`Esc` 取消、`Enter` 复制）。它每 180 ms 只抓
  **所选区域**，确认新行后立即丢弃整帧。
- **低内存是结构性的**：只保留灰度重叠带和磁盘 spool，从不保留帧。
  `--scroll --selftest` 用合成长页做逐像素校验，峰值 **4.81–4.83 MiB**。

### 设置

- **原生设置面板**（`⌘,` 或菜单「设置…」）：全局快捷键（录制 + 四组预设）、
  保存目录、文件名前缀、PNG/JPEG + 质量、临时目录、默认标注颜色/粗细、
  放大镜开关、开机自启。
- **一个小文件**——`~/.config/koma/config.toml`（或 `$KOMA_CONFIG`），
  手写解析、逐项回退、原子写入。每个控件即时生效：launcher 每 2 秒轮询
  极小的 reload 标记并重新注册快捷键，后续截图使用新的默认值。
- **开机自启**写入用户级 `LaunchAgent`，关闭设置即删除 plist。设置面板
  运行在 `koma-helper`；常驻 launcher 只编译纯 `std` 的 config 模块。

### 和 Agent 一起用

- **临时路径**（截图里 `⌘⇧C`，或工具栏的链接图标）把合成后的图片写到配置的
  临时目录（默认 `/tmp/koma`），并把绝对路径放进剪贴板。整个链路没有保存
  对话框，也没有文件选择器；PNG/JPEG 跟随配置的默认格式。
- 贴图右键菜单也提供同一动作，从屏幕到 Agent 提示词只差一个快捷键。
- 图片被消费它的辅助进程删除。`/tmp/koma` 里只可能积累过期的交接 PNG，
  随时可以手动清空。

## 实测，不是营销数字

环境：macOS 27.0.1，arm64，1800×1169 pt @2×（3600×2338 px）内置显示器，
release 构建，`scripts/measure-memory.sh` 连续三次。内存为
`/usr/bin/footprint` 的 `phys_footprint`，不是 RSS。

| 阶段 | 物理内存 | 时间 | 说明 |
|---|---:|---:|---|
| agent 空闲（只有菜单栏） | **10.91–10.97 MiB** | 冷启动 60 ms | RSS 50 MiB；硬门槛 ≤ 12 MiB |
| 截图辅助进程，带全部标注的峰值 | **27.3–30.7 MiB** | **181–200 ms** 中位覆盖层可交互 | 冻结帧 + 合成位图；门槛 ≤ 96 MiB |
| 截图结束后的 agent | 10.81–10.88 MiB | — | 变化 **−0.09 MiB** |
| 单张贴图，1980×982 px | **19.7–19.9 MiB** 稳态 | **75–95 ms** 出现 | 门槛 ≤ 24 MiB；关闭退出码 0 |
| 贴图关闭后的 agent | 10.81 MiB | — | 无残留 |
| OCR 辅助进程，Vision 热调用 | **108–111 MiB 峰值** | **318–359 ms** | Vision 自己的缓冲，位于短命进程 |
| 滚动辅助进程，`--selftest` | **4.81–4.86 MiB 峰值** | **12.6–13.9 ms** 拼出 260×812 px | 8 帧、6 次追加、逐像素一致、spool 790 KiB |
| 设置辅助进程 | **25.1–25.4 MiB 峰值** | 自行打开并关闭 | 配置往返 PASS；无残留 |
| 常驻 launcher 二进制（strip 后） | **0.37 MiB** | — | 未 strip 0.53 MiB |
| 按需 helper 二进制（strip 后） | **5.44 MiB** | — | NSH + SCK + Vision + ImageIO |
| `Koma.app` / `.dmg` | **6.4 MiB / 4.0 MB** | — | 图标、模板图、完整 plist，dSYM 在 App 旁 |

全新构建后的第一次 Vision 调用要给模型编译一次性成本（这台机器上
13.5–25 s），macOS 会按 App 签名缓存；上表的 270–333 ms 是之后用户
实际看到的热路径。滚动辅助进程的 selftest 不需要 TCC 授权；真实路径
每 180 ms 只抓所选区域。5K/6K 显示器的截图峰值会按自身一帧大小缩放
（W×H×4 字节），所以门槛写成 96 MiB 而不是某个固定值。在你的机器上复测：

```sh
./scripts/measure-memory.sh
```

### 为什么 agent 能这么小

| 进程模型 | 空闲内存 | 二进制 | 结论 |
|---|---:|---:|---|
| 裸 AppKit `NSStatusItem`（无引擎） | 10.69 MiB | 50 KiB | AppKit 地板 |
| **Koma agent（本项目）** | **10.91–10.97 MiB** | 0.37 MiB | 只比地板高 0.1–0.3 MiB；所有 UI 在辅助进程 |
| NSH Rust 引擎，无宿主窗口 | 12.6 MiB | — | 仅引擎本身 |
| NSH Rust + NSH tray | 14.9 MiB | — | 越过 15 MiB 预算 |
| NSH `run_app` + tray | 19.9 MiB | — | 隐藏宿主窗口 + 应用菜单 |
| 打包后的 NSH/TSX 菜单栏 App | 23.24 MiB | 21 MiB | 是 Koma 的 2 倍，JS VM 常驻 |

这些是同一台机器、同一套方法下的 M0/M2 数据；保留旧 NSH 变体是为了
解释设计取舍。重点不是 `objc2` 有什么魔法，而是 agent 根本不拥有窗口，
也不加载 UI 引擎。

## 快捷键

| 场景 | 按键 | 动作 |
|---|---|---|
| 任意位置 | `⌃⌘A` | 开始截图（可配置；回退 `⌥⌘A`、`⌃⇧A`、`⌘⇧A`） |
| 任意位置 | `⌘,` | 打开设置面板 |
| 选区 | 拖拽 / `Shift` / `Option` | 选择；正方形；从中心 |
| 选区 | `⌘A` | 选择整块显示器 |
| 选区 | 方向键 / `Shift`+方向键 | 移动 1 px / 10 px |
| 放大镜 | `C` | 复制像素颜色 HEX |
| 标注 | `R` `E` `A` `B` `M` `T` | 矩形、椭圆、箭头、画笔、马赛克、文字 |
| 标注 | `⌘Z` / `⌘⇧Z` | 撤销 / 重做 |
| 文字 | `⌘Enter` / 点击外部 | 提交文字标注 |
| 文字 | `Esc` | 取消文字标注 |
| 动作 | `Enter` / `⌘C` | 复制带标注的选区并退出 |
| 动作 | `⌘S` | 保存… |
| 动作 | `⌘⇧C` | 写入临时图片并复制绝对路径 |
| 动作 | `L` | 把当前选区变成滚动长截图 |
| 动作 | `O` | 本地 Vision OCR，然后退出截图辅助进程 |
| 动作 | `P` / `⌘P` | 贴图，然后退出 |
| 动作 | `Esc` | 取消文字 → 退出工具 → 清除选区 → 退出 |
| 动作 | 右键 | 清除选区，再退出 |
| 贴图 | 拖拽 | 移动 |
| 贴图 | 滚轮 / 捏合 | 围绕光标缩放 20 %–400 % |
| 贴图 | `⌘0` | 缩放复位到 100 % |
| 贴图 | `⌘C` / `⌘S` | 复制 / 保存 |
| 贴图 | `Esc` / `⌘W` | 关闭并退出贴图进程 |
| OCR 面板 | `⌘C` / `Esc` | 复制全部文字 / 关闭 |

## 为什么它能这么小

AppKit 进程在创建第一个窗口之后，即使窗口关闭，也会留下约 **5 MiB
不可回收的 WindowServer / Core Animation 状态**。如果常驻 agent 自己弹
截图覆盖层，这笔成本就永远留在常驻内存里。Koma 把约束做成了结构：

| 进程 | 生命周期 | 拥有什么 |
|---|---|---|
| `koma` launcher | 常驻 | `NSStatusItem` + 模板图标、Carbon 全局快捷键、配置热重载、辅助进程管理 |
| `koma-helper --capture` | 一次截图 | 冻结帧、覆盖层、放大镜、标注、工具栏 |
| `koma-helper --pin <png>` | 直到关闭 | 一张解码位图、一个面板、缩放状态 |
| `koma-helper --ocr <png>` | 一次 OCR | Vision 请求/观察结果、结果面板 |
| `koma-helper --scroll …` | 一次长截图 | 点击穿透边框、控制条、拼接 spool |
| `koma-helper --settings` | 直到关闭 | 设置窗口与它的 NSH 引擎 |

launcher 会把 `koma --capture/--pin/--ocr/--scroll/--settings` 转发给同目录
的 helper，原有命令行继续可用。

agent 不启动 NSH、不创建窗口、不持有帧。辅助进程短命，删除交接 PNG 后
退出，内核收回它们的 AppKit/Vision 工作集。agent 不使用 NSH 引擎，是因为
引擎 + tray 本身就要多 2–8 MiB；截图像素走原生 `CALayer`/CoreGraphics，
而不是引擎的图片缓存（高频 canvas 路径可能额外增加约 50 MiB 图形内存）。

完整设计——坐标处理、TCC 身份、生命周期规则、内存预算和里程碑——见
[`docs/architecture.md`](docs/architecture.md)。

## 安装

### DMG（Apple silicon）

从 [Releases](https://github.com/blueberrycongee/koma/releases) 下载
`Koma-<version>-arm64.dmg`，打开后把 **Koma** 拖进 **Applications**。
镜像里是 App + 常规的 `Applications` 符号链接，卷名为 `Koma`。

第一次截图时，按系统提示允许**屏幕录制**。Koma 的全局快捷键不需要
辅助功能权限。

> GitHub Actions 构建的发布产物默认是 ad-hoc 签名。需要 Developer ID 签名、
> Apple 公证与装订（staple）时，请在本地运行
> [`scripts/notarize.sh`](scripts/notarize.sh)（流程见
> [CONTRIBUTING.md 的 Versioning & Releases](CONTRIBUTING.md#versioning--releases)）。
> 如果 Gatekeeper 拒绝 ad-hoc 版本，右键点击 App 选择「打开」，或清除下载隔离：
>
> ```sh
> xattr -dr com.apple.quarantine /Applications/Koma.app
> ```

### Homebrew

Cask 模板在
[`packaging/homebrew/koma.rb`](packaging/homebrew/koma.rb)。它还没有提交到
`homebrew/cask`；发布 tag 后填入 SHA256，即可从自己的 tap 使用。

## 构建与运行

需要 macOS 14+、Xcode 命令行工具、Rust 1.97+（edition 2024）。
`Cargo.toml` 通过兄弟目录路径依赖 NSH，所以把两个仓库 clone 在一起：

```sh
git clone https://github.com/blueberrycongee/koma.git
git clone https://github.com/longbridge/nsh.git
cd koma

cargo build --release --bins              # koma（launcher）+ koma-helper
cargo test                                # 172 个测试，含 Vision 与滚动拼接
./scripts/version.sh check                 # Cargo.toml = Cargo.lock = cask；CHANGELOG 有 [Unreleased]
./scripts/perf-probe.sh                   # 120 Hz 热路径，每阶段 200 帧
./scripts/measure-memory.sh               # 延迟 + 内存 + 截图/贴图/OCR/滚动/设置门槛
./scripts/bundle-app.sh                   # build/Koma.app（双二进制、图标、ad-hoc）
./scripts/build-dmg.sh                    # build/Koma-<version>-arm64.dmg + SHA256
open build/Koma.app                        # 常驻菜单栏 launcher
```

CI 固定在开发此树时的 NSH revision：`440b2d2c5`（v0.8.0-397）。如果本地
NSH 更新了，请同时更新 path crates 和 `Cargo.lock`。

### 打包与验证

```sh
./scripts/build-dmg.sh
# build/Koma-0.1.0-arm64.dmg
# build/Koma-0.1.0-arm64.dmg.sha256

./scripts/measure-memory.sh                # 延迟 + 内存 + 截图/贴图/OCR/滚动/设置门槛
./scripts/generate-icons.py --check        # 图标/icns/模板完整性（需要 Pillow）
```

`bundle-app.sh` 会同时打包 `koma` 与 `koma-helper` 两个 Mach-O，写入完整
`Info.plist`（图标、版本、版权、`LSMinimumSystemVersion = 14.0`、
`LSUIElement = true`、屏幕录制用途说明），把符号保留在
`build/Koma.app.dSYM`，对两个发布二进制执行 strip 并分别验证签名，默认
ad-hoc 签名，也支持真实签名身份。完整的正式发布链路是
`scripts/notarize.sh`：

```sh
CODESIGN_IDENTITY="Developer ID Application: Your Name (TEAMID)" \
NOTARY_PROFILE="your-notarytool-profile" \
  ./scripts/notarize.sh
```

它会以 Hardened Runtime + 时间戳签名 App，提交公证并装订 App（可选
`INSTALL_APP=1` 安装到 `/Applications`），然后对 DMG 签名、公证、装订并刷新
SHA256。两个凭据都只从环境变量读取，不写入仓库。

`build-dmg.sh` 准备 `Koma.app` 与 `/Applications` 符号链接，用 `hdiutil`
生成压缩 UDZO 镜像，以只读方式挂载，逐项校验 App、图标、符号链接、版本和
签名，卸载后写出 SHA256。

### 重新生成视觉资产

App 图标（`assets/icon.png`、`assets/Koma.icns`）、18 pt 菜单栏模板
（`assets/menubar-template.png`、`@2x`）和 README 横幅都由同一个脚本生成：

```sh
python3 -m pip install --user Pillow
./scripts/generate-icons.py
```

图标集由 `iconutil` 构建（10 个表示，16 → 1024 px，@1x/@2x），并用
`--check` 验证。生成结果已提交到仓库，构建 Koma 本身不需要 Python 或
Pillow。

开发规则、内存门槛和进程拆分说明见 [`CONTRIBUTING.md`](CONTRIBUTING.md)。

## CI 与发布

- **CI**（`.github/workflows/ci.yml`）把 Koma 与 `longbridge/nsh` 并排
  checkout，先校验 `Cargo.toml`、`Cargo.lock`、Homebrew cask 与
  `CHANGELOG.md` 的版本一致，安装 stable Rust，运行
  `cargo fmt -p koma --check`、预热 Vision 的一次性模型缓存、
  `cargo test --locked`、`cargo build --release --bins`，打包 `Koma.app`，
  再校验 plist、图标、`LSUIElement`、两个二进制和两份签名。
- **发布**（`.github/workflows/release.yml`）在 `v*` tag 上运行：先拒绝与
  `Cargo.toml` 不一致或缺少 `CHANGELOG.md` 发版记录的 tag，然后测试、构建
  `Koma.app`、封装 `Koma-<version>-arm64.dmg`、生成 SHA256，并把两者附加到
  GitHub Release。发布任务运行在 GitHub 的 `macos-15` Apple silicon 镜像上，
  因此产物是 arm64。

发布工作流默认不配置签名凭据，所以 CI 产物是 ad-hoc 签名。Developer ID
签名、Apple 公证与装订由本地 `scripts/notarize.sh` 完成；证书身份和
notarytool profile 都从环境变量注入。

## 状态

M0–M4 已全部完成并合入 `main`：微信风格完整标注、样式栏与撤销/重做、像素
级合成、独立低内存进程的悬浮贴图、离线 Vision OCR、120 Hz 热路径、双二进制
拆分（0.37 MiB launcher + 5.44 MiB helper）、配置热重载与设置面板、开机
自启、低内存滚动长截图、菜单栏模板图标、图标集、App 打包、DMG 分发和 CI。

门禁共 172 个测试（148 个库测试 + 24 个 launcher/config 测试），外加
`perf-probe.sh`、`measure-memory.sh`、`bundle-app.sh` 和 `build-dmg.sh`。
下一步：首次启动/TCC 引导，以及正式签名、公证的发布通道。

## 许可证

MIT © blueberrycongee。见 [`LICENSE`](LICENSE)。

Koma 链接 [NSH](https://github.com/longbridge/nsh)（Apache-2.0）。分发链接
NSH 的二进制时必须保留其许可证和任何 NOTICE 文件。
