# koma 架构（V1）与内存基线

> 状态：**M0–M4 完成并合入 `main`**（M1 见 §8，M2 见 §9，M3 双二进制见
> [`memory-profile.md`](memory-profile.md)，M4 合体见 §10）。本文档是 V1 的
> 实现依据，不是愿景稿；所有结论都来自本机 NSH 0.8.0 源码、可运行的
> M0–M4 和实测数据。
>
> 环境：macOS 27.0.1 (26A434) / arm64；rustc 1.100.1；cargo 1.102.0；
> `nsh 0.8.0 (96acc34 nightly 2026-12-02)`；NSH 源码
> `/Users/blueberrycongee/blueberrycongee/nsh`；koma 通过
> `../nsh/crates/...` 的 Cargo path 依赖构建。
>
> **M4 备注（合体后最新）**：常驻进程是 `koma` launcher（strip 后
> 0.37 MiB，裸目录 footprint 10.91–10.97 MiB），按需进程是
> `koma-helper`（5.44 MiB，含 NSH/SCK/Vision/ImageIO）。launcher 只编译
> 纯 `std` 的 `config.rs`，绝不链接 NSH/SCK/Vision；30 ms 启动目标被实测
> 否决（AppKit 地板 ~69–75 ms）。下面 M0/M1/M2 的“一个二进制”描述和数字
> 保留为历史基线，M4 的跨模块闭环与最新门禁见 §10，`footprint`/`vmmap`
> 解剖、profile 实验与 TCC 证据见 [`memory-profile.md`](memory-profile.md)。

## 0. 结论（TL;DR）

1. **纯 Rust，不用 TSX。** koma 只依赖 `nsh-core`、`nsh-base` 与
   `nsh-platform-macos`，并关闭 `nsh-platform-macos` 的全部默认 feature：
   不链接 QuickJS、WebView、编辑器、语法高亮、SVG(resvg)、终端、绘图。
   TSX 运行时要多带一套 JS VM 和字节码加载，实测常驻内存、RSS、二进制
   体积都明显更差（§2.1）。
2. **一个二进制，两种进程角色。**
   - `koma`（无参数）= 常驻 **agent**：纯 AppKit `NSStatusItem` + Carbon
     全局快捷键 + 拉起辅助进程。**永不创建窗口、不启动 NSH 引擎。**
   - `koma --m0-panel`（M0；V1 为 `--capture` / `--pins` / `--settings`）
     = 按需 **helper**：NSH + AppKit 窗口，任务结束/窗口关闭即退出。
   - 原因不是洁癖：macOS 进程**第一次显示过任何窗口后**，AppKit /
     WindowServer / Core Animation 会留下约 **5 MiB 不可回收**的进程级状态
     （裸 ObjC 状态栏程序实测 10.7 → 15.3 MiB）。若常驻进程自己弹 Overlay，
     “关掉截图后回到 15 MB 以下”在 AppKit 上做不到。进程隔离把这份成本
     关进短命 helper，agent 始终回到基线（§6）。
3. **像素归 Apple 原生框架，chrome 归 NSH。**
   - 原生：ScreenCaptureKit 抓屏、CoreGraphics/ImageIO 像素与合成、
     Vision OCR、`NSView`/`CALayer` 预览与标注画布、`NSStatusItem`
     （agent 里直接 objc2）。
   - NSH：helper 里的窗口生命周期（Panel/Popup/Overlay 属性）、工具栏、
     设置、OCR 结果面板、Pin 的右键菜单与 UI 组件。
4. **M4 实测（release，`scripts/measure-memory.sh` 两次全绿）：** agent
   空闲 **10.91–10.97 MiB**（硬门槛 12 MiB）；带完整标注的 capture helper
   峰值 **27.3–30.7 MiB**，覆盖层中位 **181–200 ms**；单张 1980×982 px 的
   Pin 常驻 **19.7–19.9 MiB**（75–95 ms 出现）；Vision 热调用
   **318–359 ms**，OCR helper 峰值 108–111 MiB；滚动长截图 selftest 峰值
   **4.81–4.86 MiB**；设置面板峰值 25.1–25.4 MiB；所有 helper 退出后
   agent 回落到 **10.81–10.88 MiB**。双二进制体积：
   launcher **0.37 MiB**、helper **5.44 MiB**、`Koma.app` **6.4 MiB**、
   `.dmg` **4.0 MB**。
5. **M0 实测（release，`scripts/measure-memory.sh`）：**

   | 角色/状态 | physical footprint | RSS | 说明 |
   |---|---:|---:|---|
   | agent 空闲 | **11.2–11.4 MiB**（三次 11.24/11.38/11.39） | 45 MiB | 硬红线 15 MiB，余量 ≥3.6 MiB |
   | helper 峰值（M0 面板全开） | **23.6–23.9 MiB**（三次 23.61/23.66/23.86） | 96 MiB | 含 NSH 引擎、隐藏宿主窗口、面板、native probe |
   | helper 退出后 agent | **11.1–11.3 MiB** | 45 MiB | 回落基线（测量差 −0.09 ~ −0.12 MiB） |
   | 二进制 | 12.9 MiB | — | `opt-level="z"` + fat LTO |
   | agent 启动到可用 | 56 ms | — | exec → 菜单栏/快捷键安装完成 |
   | helper exec → 面板打开 | 77 ms | — | 进程隔离的交互延迟可接受 |

   对照：打包后的 NSH/TSX 纯菜单栏 app 为 **23.24 MiB footprint / 102.8 MiB
   RSS / 21 MiB 二进制**；裸 ObjC `NSStatusItem` app 为 10.69 MiB / 43.5 MiB。

## 1. NSH 调研：源码事实

### 1.1 两种写法的真实差异

NSH 的桌面运行时是 `crates/nsh-platform-macos`：

- **TSX app**：`nsh-engine` 的 `js-core` feature 拉入 QuickJS
  (`crates/nsh-js`)、字节码/source map、签名包等；`nsh-platform-macos`
  默认 feature 还包含 `editor`、`rich-editor`、`highlight`、`math`、
  `plot`、`term`、`emoji-picker`、`svg`、`websocket`、`updater`。
- **纯 Rust app**：`AppSource::Rust(Root::of::<C>())` 直接把组件树交给
  engine，不需要 JS VM。用
  `nsh-platform-macos = { default-features = false }` 后：
  - 不链接 QuickJS / oxc_sourcemap / 包验证；
  - 不链接 resvg / syntect / ropey / ratex / vte；
  - `nsh-base` 仍会作为平台依赖被链接，但只用 `core` 部分。
- 两边共用同一套 `nsh-core` 元素树、布局、CoreText 排版和 AppKit
  视图宿主；差别在运行时、包体和启动路径，不在窗口能力。

实测（本机，release）：

| 形态 | footprint | RSS | 二进制 | 备注 |
|---|---:|---:|---:|---|
| 裸 ObjC `NSStatusItem`（无 NSH） | 10.69 MiB | 43.5 MiB | 50 KiB | AppKit 地板 |
| koma Rust agent（本项目） | **11.2–11.4 MiB** | 45 MiB | 12.9 MiB | 纯 objc2，无 NSH 引擎 |
| NSH Rust，无宿主窗口 | 12.6 MiB | 69 MiB | — | engine+surface，无 tray |
| NSH Rust + NSH tray | 14.9 MiB | 79 MiB | — | 旧 M0 变体 |
| NSH Rust + `run_app`（隐藏宿主窗 + 应用菜单）+ tray | 19.9 MiB | 89 MiB | — | 旧 M0 变体 |
| 打包 NSH/TSX 菜单栏 app | 23.24 MiB | 102.8 MiB | 21 MiB | `nsh package --target macos` |

结论：**koma 不用 TSX**。不是因为 TSX 不能做，而是同样的菜单栏常驻，
TSX 的 VM + 运行时让基线直接越过 15 MiB；而 koma 的 UI 都是编译期确定的
Rust 组件，没有热更新/脚本化需求。

### 1.2 NSH 已有的窗口能力（可直接用）

`crates/nsh-platform-macos/src/window.rs`、`crates/nsh-core/src/desktop*`：

- 窗口模型 v2：隐藏的 app host；每个 `<Window>`/`open_window()` 是独立
  `NSWindow`，有独立 root view tree、键盘 scope、placement 和关闭策略。
- `WindowKind`：
  - `Normal`：普通窗口；
  - `Dialog`：模态、`closeOnEscape`；
  - `Panel`：浮动（`NSFloatingWindowLevel`）、非激活、无任务栏；
  - `Popup`：无边框、浮动、全 Space、失焦关闭、Esc 关闭；
  - `Overlay`：无边框、透明、`AboveDock`、全 Space、`pointerEvents: none`
    （点击穿透）、不可聚焦、无阴影 —— **适合纯展示 HUD，不适合选区**。
- `WindowAttributes` 已覆盖截图工具要的属性：
  `frame: None`、`transparent`、`level`（`normal`/`floating`/`aboveDock`/
  `desktopIcon`）、`workspaces`（`current`/`all`）、`pointerEvents`、
  `shadow`、`activate`、`focusable`、`closeOnEscape`/`Blur`/`Press`、
  `resizable`/`movable`、`sizeToContent`、`restoreBounds`。
- macOS 映射（`window.rs`）：
  - `aboveDock` → `NSStatusWindowLevel`（在 Dock 和菜单栏之上）；
  - `workspaces: all` → `CanJoinAllSpaces | FullScreenAuxiliary`，
    可覆盖其他 app 的全屏 Space；
  - `Popup` 同样带 `FullScreenAuxiliary`。
- 创建/关闭是运行时命令：`open_window(Window) -> Option<WindowRef>`，
  `WindowRef::close()`；关闭后窗口的视图树和 native component 会被
  dispose（M0 已用 `Drop` 日志验证）。
- 托盘 `set_tray()`：`NSStatusItem` + `NSMenu`，支持 title/tooltip/菜单项。
- 全局快捷键 `register_global_shortcut()`：Carbon `RegisterEventHotKey`，
  **不需要 Accessibility / Input Monitoring 授权**；冲突时注册失败。
- 原生挂载：`NativeComponent` + `native("name")` 元素；组件返回
  `Retained<NSView>`，由 NSH 按布局填入容器；`ComponentContext` 可
  `emit` 事件、报告尺寸。`AppView` 可嵌入宿主，`set_ui_sets` 可收缩
  UI 注册表。
- Canvas：`<Canvas>` 用 CoreGraphics 重放；但**每秒绘制 ≥10 次的 canvas
  会切到 Core Animation 异步绘制路径，进程多约 50 MiB graphics memory**
  (`canvas.rs` 顶部注释)。因此标注画布**不用** NSH Canvas。
- 图片：`Image`/`ImageSrc` 走 NSH 共享图片 loader（ImageIO 解码、128 MiB
  预算、按视图尺寸缩略图、CA display copy）。**不适合全屏零拷贝快照**，
  会多一次解码/缩略图/预算记账；截图快照由专用 native view 管理。

### 1.3 NSH 没有、需要原生补齐的能力

| 能力 | 由谁提供 | 集成方式 |
|---|---|---|
| 屏幕/窗口枚举、单帧抓屏 | ScreenCaptureKit（`objc2-screen-capture-kit`，需 macOS 14+） | helper 的 native 模块，`SCShareableContent` + `SCScreenshotManager` |
| 屏幕录制权限 | CoreGraphics `CGPreflight/RequestScreenCaptureAccess` | helper 启动时检查；失败给 NSH onboarding 面板 |
| 放大镜像素采样 | CoreGraphics (`CGImage` 区域绘制/1×1 采样) | native `CaptureView` |
| 标注渲染与合成 | CoreGraphics / `CALayer` / `NSView.draw` | native `CaptureView` + annotation layer |
| 最终 PNG 编码 | ImageIO (`CGImageDestination`) | helper native |
| OCR | Vision (`VNRecognizeTextRequest`) | helper 后台队列 + autoreleasepool |
| 剪贴板图像 | AppKit `NSPasteboard`/`NSImage` | helper native |
| 另存为 | `NSSavePanel`（NSH 也有文件面板，但这里要完全控制） | helper native |
| 窗口级悬浮/贴图 | AppKit `NSWindow`（NSH 窗口 + attribute 已够） | NSH `Panel`/`Popup` + `aboveDock`/`all spaces` |
| 菜单栏常驻 | AppKit `NSStatusItem`（agent 中直接用 objc2） | `src/agent.rs` |

原生 crate 统一使用与 NSH 相同的 objc2 0.6.5 / 0.3.2 代际（NSH 已
re-export `objc2`、`objc2_app_kit`、`objc2_foundation`，其余 Apple crate
按 0.3.2 引入），避免同一框架出现两份类型。

### 1.4 为什么不把 NSH 放进常驻 agent

同一份 M0 代码的对照实验（无用户交互，5 s 后取 footprint）：

| 变体 | footprint |
|---|---:|
| 裸 AppKit `NSStatusItem` | 10.69 MiB |
| NSH engine + 空 root、无 tray、无窗口 | 12.6 MiB |
| 上一行 + NSH `set_tray` | 14.9 MiB |
| `run_app` + NSH tray（隐藏宿主窗 + 应用菜单） | 19.9 MiB |
| 本项目 agent（objc2 `NSStatusItem` + Carbon，无 NSH） | **11.2–11.4 MiB** |

NSH 的 tray/menu 编码、隐藏宿主窗口和标准应用菜单对“只显示一个菜单栏
图标”来说是不必要的 2–8 MiB。agent 因此只用 objc2 实现菜单栏和快捷键；
NSH 留在真正需要 UI 的 helper 里。

## 2. 进程架构

```
launchd / Finder
└── koma (agent, LSUIElement, 常驻)
    ├── NSStatusItem + NSMenu            (objc2, 无窗口)
    ├── Carbon RegisterEventHotKey ⌘⇧A   (无辅助功能权限)
    ├── 配置/临时文件清理
    └── spawn（同一可执行文件）
        ├── koma --capture   ← 每次截图一个进程；完成/取消/超时即退出
        ├── koma --pin …     ← 每张贴图一个进程（M2 起）；窗口关闭即退出
        ├── koma --ocr …     ← 每次 OCR 一个进程；面板关闭即退出
        └── koma --settings  ← 设置窗口关闭即退出（M3）
```

- **TCC 身份**：所有角色是同一个可执行文件/同一个 app bundle。Screen
  Recording 只需授权一次；agent 不碰 SCK，helper 使用同一授权。
- **启动延迟**：M0 实测 agent 56 ms 可用；helper exec→面板 77 ms。截图
  总延迟 = 77 ms + SCK 单帧抓取（M1 实测），仍在“按下快捷键立即可见”
  的范围。
- **失败隔离**：截图/OCR/Pin 崩溃不影响 agent；helper 自带 deadline
  （M0 selftest 6 s 兜底），agent 对同一角色做 1 s 防抖，避免连点开一堆。
- **禁止**：agent 创建任何 `NSWindow`；helper 在空闲时保留隐藏 Overlay；
  跨任务复用窗口；把 `CGImage` 放进全局缓存。

## 3. V1 功能架构

### 3.1 全局快捷键 → 截图

1. agent 启动时注册 Carbon 热键（默认 `⌘⇧A`，配置可改）。
2. 按下：agent 立即 `spawn(current_exe, "--capture")`；不等待、不切换
   前台 app。
3. helper：
   - `CGPreflightScreenCaptureAccess()`；无权限 → 显示 NSH onboarding
     （“打开系统设置”按钮 + 重启提示），然后退出。
   - `SCShareableContent` 取显示器与窗口列表；
   - 记录 `NSEvent.mouseLocation`（按下瞬间的指针位置）作为初始选区锚点；
   - 按显示器抓帧（§3.2），创建 Overlay 窗口（§3.3）。
4. 用户操作：拖拽选区 / 移动 / 点窗口自动吸附 / Esc 取消。
5. 动作完成或取消：关闭所有窗口，释放缓冲区，进程退出。

### 3.2 ScreenCaptureKit 抓屏

- 用 `SCShareableContent.current`（或 `excludingDesktopWindows:onScreenWindowsOnly:`）
  一次取 `displays` 与 `windows`。
- 单帧优先用 **`SCScreenshotManager.captureImage(contentFilter:configuration:)`**
  （macOS 14+，NSH 本身也要求 macOS 14+）：一次性 CGImage，无需维护
  `SCStream`/`IOSurface` 池，任务结束即可释放。连续帧/光标跟随不需要。
- `SCStreamConfiguration`：
  - `width/height` = 显示器像素尺寸（`SCDisplay.width/height`，已含 Retina）；
  - `showsCursor = false`（光标由 overlay 自己画，否则截进图里）；
  - `captureResolution = .best`；`scalesToFit = false`；
  - 不开启音频。
- 只抓**需要**的显示器：
  - 启动时先抓指针所在显示器（立即可交互）；
  - 拖拽跨屏时再抓目标显示器（一次性，几十 ms）；未进入的屏幕不占内存。
  - 跨屏选区需要所有经过屏幕的冻结图；已抓的保留到本次任务结束。
- 窗口列表：
  - 过滤 `windowLayer == 0`、`frame` 非空、不在屏幕外、owner 不是 koma、
    不是桌面/Dock/菜单栏；
  - `SCWindow.frame` 是**全局 points、左上原点**，直接用于吸附；
  - 指针命中测试 + 8 pt 吸附容差；按住 Option 在重叠窗口间循环；
  - 拖拽时四条边分别吸附最近窗口边（容差 8 pt），保留最小 1×1。

### 3.3 多显示器 Overlay 与坐标

每个显示器一个窗口，窗口内容是一个 native `CaptureView`：

- 窗口属性（NSH）：
  `WindowKind::Normal`（或 `Popup`），`frame: None`、`transparent: true`、
  `level: AboveDock`、`workspaces: All`、`shadow: false`、
  `movable/resizable: false`、`closable: false`、`focusable: true`、
  `closeOnEscape: true`。
  `AboveDock` = `NSStatusWindowLevel`，`workspaces: All` 自动带
  `CanJoinAllSpaces | FullScreenAuxiliary`，覆盖菜单栏、Dock 和其他 app
  的全屏 Space。若某些系统版本仍被系统 UI 压住，native 侧在
  `viewDidMoveToWindow` 里把 `NSWindow.level` 提到
  `NSScreenSaverWindowLevel`（一次性，退出即还原）。
- 每个窗口 frame 精确等于 `NSScreen.frame`（points），内容 view 的
  `bounds` 同尺寸；`contentsScale = screen.backingScaleFactor`。
- 只有一个窗口成为 key（指针所在屏）；其余窗口可接收鼠标但不抢焦点。
- 坐标转换（全程用 f64，避免 1 px 漂移）：
  - AppKit 全局 points：原点在主屏**左下**，y 向上；
  - CG/SCK 全局 points：原点在主屏**左上**，y 向下；
  - 主屏高度 `H = NSScreen.screens[0].frame.height`；
  - `y_tl = H - y_bl`（点坐标，不涉及缩放）；
  - 显示器局部像素：
    `px = (x_tl - display.frame.origin.x) * scale`，
    `py = (y_tl - display.frame.origin.y) * scale`；
  - 窗口/选区输出用**像素矩形**（`CGRect` in pixels），保存/复制/OCR
    都以像素为准，避免 Retina 2× / 非整数缩放误差；
  - 镜像屏：`NSScreen` 与 `SCDisplay` 的 frame 相同，按同一屏处理；
  - 旋转屏：以 `SCDisplay.frame` 的宽高为准，不做假设。
- 拖拽跨屏：mouseDown 的窗口在按键期间持续收到 `mouseDragged`（即使
  指针离开窗口），把每个事件转成全局 points 再分派给逻辑选区；不要
  依赖“指针进入另一个窗口”的事件。

### 3.4 精准放大镜

- 选区前/拖拽中显示在指针旁（跟随但不遮挡指针）：
  - 15×13 像素采样区（15×8 = 120、13×8 = 104 pt 的预览），固定 8×；
  - 用 `CGBitmapContext`（15×13 px，约 780 B）从冻结 `CGImage` 的
    局部矩形绘制；`interpolationQuality = .none` 保持像素边界；
  - 整张卡片是浅色浮层：`rgba(248,249,251,0.95)` 底、0.5 pt 发丝边、
    `10pt` 圆角、原生投影；预览区盖上圆角裁剪，不再是网格；
  - 中心像素 RGB 从同一块 15×13 buffer 里读，三行读数写
    `x, y`（像素/全局 points）、`#RRGGBB`（前面一个 8 pt 色块）；
  - 十字准星是**静态路径**（不随指针重绘），选区尺寸胶囊（`W × H`）
    和悬停标签都是 overlay 的 `CATextLayer`，不进冻结图。
- 生命周期：放大镜 bitmap context 在每次移动时复用（只重绘内容）；
  选区结束/取消时 `context = nil`、释放 CGImage 区域引用。绝不复制
  整屏到 CPU 内存。

### 3.5 标注系统

数据模型（Rust，`Vec<Shape>` + redo 栈）：

```rust
enum Shape {
    Rect { rect: CGRect, color: Color, width: f32 },
    Ellipse { rect: CGRect, color: Color, width: f32 },
    Arrow { from: CGPoint, to: CGPoint, color: Color, width: f32 },
    Pen { points: Vec<CGPoint>, color: Color, width: f32 },
    Mosaic { points: Vec<CGPoint>, brush: f64 },
    MosaicRect { rect: CGRect, block: f64 },
    Text { origin: CGPoint, text: String, color: Color, size: f32 },
}
struct Annotations { shapes: Vec<Shape>, redo: Vec<Shape>, draft: Option<Shape> }
```

- 渲染分三层，均在 `CaptureView` 内：
  1. **base layer**：冻结快照 `CALayer.contents = CGImage`，只设置一次；
  2. **annotation layer**：透明 `CALayer`/`NSView`，只重绘脏矩形；
     绘制矩形、箭头、画笔、马赛克预览、文字、十字准星；
  3. **UI layer**：NSH 工具栏是独立 `Popup` 窗口；选区尺寸、提示文字
     可画在 annotation layer。
- 这样鼠标移动只重绘标注层，不重绘整屏快照；避免 NSH Canvas 的
  高频异步路径（~50 MiB）。
- **马赛克**：双模式——默认「框选打码」拖出矩形（`Shift` 正方形、
  `Option` 中心对称，钳制在选区内），矩形精确映射到冻结帧，按 `block`
  将区域用 `CGBitmapContext` box 缩到「每块一像素」，再以最近邻贴回矩形；
  「涂抹」沿用块网格 + 笔刷圆采样。两种模式的预览与导出都走同一份像素
  计算，框外不溢色、边缘无透明缝。拖动矩形时复用同一个 `CALayer` 并叠加
  1 pt 淡蓝参考框，松手后参考框消失，只有干净的马赛克像素。
- **文字**：点击位置放一个原生 `NSTextField`（支持中文输入法/IME），
  提交后成为 `Shape::Text`；字体/字号/颜色固定可选；不做富文本。
- **画笔**：`mouseDragged` 收集点，距离阈值 1.5 px 去重；绘制用
  quadratic 平滑；点集上限（如 10k）防止异常长笔画。
- **撤销/重做**：`⌘Z` / `⌘⇧Z`；工具栏按钮；只操作 `shapes`，内存是
  几何数据（KB 级）。
- **颜色/粗细**：工具栏 6 色 + 3 档线宽；应用到新 shape；不改变已画
  shape（V1 不做单条编辑）。
- 最终合成：新建 `CGBitmapContext`（选区像素尺寸，sRGB，premultiplied
  BGRA），`draw` 冻结图裁剪区，再重放所有 shape；得到用于复制/保存/
  OCR/Pin 的唯一 `CGImage`。合成后立即释放 context 和源图裁剪引用。

### 3.6 工具栏与一键动作

工具栏是 NSH `WindowKind::Popup`（无边框、透明、`aboveDock`、全 Space、
非激活），内容用 Rust 组件：

`[矩形] [椭圆] [箭头] [画笔] [文字] [马赛克] | [Pin] [长图] [OCR] [临时] |
[撤销] [重做] [保存] [取消] [复制]` —— 15 个纯矢量细线图标（`rect`、`ellipse`、
`arrow`、`pen`、`text`、`mosaic`、`pin`、`scroll`、`ocr`、`temp`、`undo`、
`redo`、`save`、`cancel`、`copy`；见 8.4），二级胶囊（3 档粗细 + 6 个预设色）
在工具激活时展开；悬停 150 ms 出现轻量胶囊提示（「矩形  R」「滚动长截图  L」…）。

- **复制**：合成 `CGImage` → `NSImage`/PNG →
  `NSPasteboard.general.clearContents()` + `writeObjects([NSImage])`
  （同时提供 PNG/TIFF 类型）；完成后释放。
- **保存**：`NSSavePanel`，默认
  `~/Pictures/koma/koma-YYYYMMDD-HHMMSS.png`；ImageIO 写 PNG。
- **保存临时文件并复制路径**（给 AI Agent 用）：
  - 写入 `~/Library/Caches/koma/shots/koma-<timestamp>-<rand>.png`
    （若目录不可用则 `NSTemporaryDirectory()`）；
  - 复制**绝对路径字符串**到剪贴板；
  - agent 定期清理：保留 7 天或总量 ≤200 MiB；helper 退出前不删除
    （用户要立即粘贴）。
- **Pin**：合成 PNG 落盘（同一临时目录）→ 拉起/唤醒 `koma --pins`
  （通过 Unix socket 或 `--file` 参数），然后本 helper 退出。Pin 进程
  读取文件后即可删除源文件（或关闭 Pin 时删除）。
- **OCR**：只对选区裁剪图做识别（不是整屏）：
  - `VNImageRequestHandler(cgImage:options:)`；
  - `VNRecognizeTextRequest`：`recognitionLevel = .accurate`，
    `recognitionLanguages = ["zh-Hans", "en-US"]`（可配），
    `usesLanguageCorrection = true`；
  - 后台队列 + `autoreleasepool`；结果按 `boundingBox` 从上到下、
    从左到右排序；
  - 完成后拷贝全文到剪贴板，并显示 NSH 结果面板（可选中/复制的文本 +
    “复制全部”“关闭”）；关闭面板即释放 request/handler/裁剪图；
  - Vision 的模型加载是进程级一次性成本，随 helper 退出释放。
- **快捷键**：`Enter` 复制，`⌘S` 保存，`⌘⇧S` 保存临时并复制路径，
  `Esc` 取消，`⌘Z/⌘⇧Z` 撤销/重做，`⌘C` 复制，`⌘A` 全选屏幕；方向键
  微调选区（±1 px，Shift ±10 px）。
- **选区调整**：选区出现 8 个手柄，可拖动边/角重设；选区内部可整体
  拖动；`Shift` 约束正方形/正圆，`Option` 从中心画；`⌘A` 全屏；双击
  选区内部 = 复制并结束；双击某个窗口 = 选中整窗。开始标注后选区固定
  （与微信一致），避免移动标注坐标系。
- **窗口自动吸附**：指针移动时高亮窗口边界；单击直接选整窗；拖拽时
  吸附四条边；`Option` 循环重叠窗口。
- **放大镜复制颜色**：按 `C` 或点击放大镜的 HEX 值复制颜色。

### 3.7 与微信截图的交互对照

| 微信交互 | koma V1 | 实现位置 |
|---|---|---|
| 热键唤起、立即冻结屏幕 | ✅ | agent Carbon → helper SCK |
| 多显示器、Retina 精准对齐 | ✅ | §3.2/§3.3 像素坐标 |
| 窗口边界自动识别/吸附 | ✅ | §3.2 SCWindow + §3.6 |
| 悬停高亮窗口、点击选整窗 | ✅ | `CaptureView` hover |
| 拖拽选区、重新调整、整体移动 | ✅ | 8 handles + move |
| Shift 正方形/正圆、Option 从中心 | ✅ | 选区 modifier |
| 像素级放大镜 + 十字准星 + 坐标/RGB/HEX | ✅ | §3.4；`C` 复制颜色 |
| 矩形、椭圆、箭头、自由画笔、马赛克、文字 | ✅ | §3.5 |
| 颜色/粗细选择 | ✅ | §3.6 工具栏 |
| 撤销/重做（按钮 + ⌘Z/⌘⇧Z） | ✅ | `Annotations` |
| 尺寸标签、选区外暗化 | ✅ | annotation/UI layer |
| 双击复制、Enter 复制、⌘A 全屏 | ✅ | §3.6 |
| Esc 取消 | ✅ | `closeOnEscape` |
| 复制图像 / 另存为 | ✅ | §3.6 |
| 保存临时文件并复制路径 | ✅ | §3.6（koma 增强） |
| 贴图：置顶/跨 Space/全屏、拖拽、滚轮缩放 | ✅ | §3.7 |
| 贴图右键：复制/保存/OCR/关闭、Esc 关闭 | ✅ | §3.7 |
| 本地 OCR 中英文、结果可选中复制 | ✅ | §3.6 |
| 滚动长截图（可滚动窗口拼接） | ⏳ M3 | §3.8（内存受限，见下） |
| 截图像素级标注可再编辑（选中/移动某条） | ❌ V1 不做 | 与微信一致，只有撤销/重做 |

### 3.8 滚动长截图（M3，内存受限设计）

微信的“滚动截图”不在本期最小闭环里，但架构上留出入口：对选中的窗口/
区域用 `SCStream`（或按 100–150 ms 间隔重复 `SCScreenshotManager`）取帧，
用相邻帧的重叠行做相关性匹配，只把新增行追加到一张“长图”位图；用户滚动
时实时拼接，达到高度上限（如 30000 px）或内存上限时停止。

内存约束：
- 长图本身可达数百 MB；超过 64 MiB 时改为**分块落盘**（每块 PNG 写到
  `~/Library/Caches/koma/long/`），最终再流式编码为一张 PNG，避免同时
  持有全分辨率长图；
- `SCStream` 只在长截图 helper 内存在，结束/取消即销毁；
- 该功能放在 M3，独立 `--scroll` helper，不污染普通截图的常驻/峰值预算。

### 3.9 悬浮贴图 Pin

> **M2 实现改为「每张贴图一个 `--pin` 进程」**，理由与实测见 §9.5；
> 下面保留 M1 的设计草案作为对照（共享一个 `--pins` 进程）。

- 所有 Pin 共享一个 `koma --pins` helper 进程；最后一个 Pin 关闭即退出。
- 每个 Pin 是一个 NSH `Panel` 窗口：
  - `frame: None`、`transparent`、`shadow: true`、`level: AboveDock`、
    `workspaces: All`、`movable: false`、`resizable: false`、
    `focusable: true`、`closeOnEscape: true`；
  - 内容：native `PinView`（`CALayer.contents = CGImage`，圆角/阴影由
    窗口或 layer 处理）。
- 交互（全部在 `PinView` 的 mouse/scroll 事件里）：
  - **拖拽**：`mouseDown` 记录窗口原点，`mouseDragged` 设置
    `NSWindow.setFrameOrigin`；不改变图片大小；
  - **滚轮无极缩放**：`scrollWheel` 以指针为锚点，`scale *= exp(delta*0.05)`，
    限制 0.1×–8×；同步调整窗口 frame 大小；缩放后 `layer.contents` 不变，
    只改 bounds/contentsScale，避免重新解码；
  - **右键菜单**：复制、另存为、OCR、关闭；
  - **Esc**：关闭当前 Pin；
  - 可选：双击复制、`⌘W` 关闭。
- 跨 Space/全屏：`NSStatusWindowLevel` + `CanJoinAllSpaces |
  FullScreenAuxiliary`；若系统版本仍把 Pin 压在全屏 app 下，native 侧
  提升 `NSWindow.level` 到 `NSScreenSaverWindowLevel` 并设置
  `collectionBehavior = .canJoinAllSpaces | .fullScreenAuxiliary`。
- 内存：每个 Pin 一张解码图 + CA display copy；Pin 进程 base ~14–16 MiB。
  关闭最后一个 Pin 后进程退出，内存归零。

### 3.10 设置

- `~/Library/Application Support/koma/config.json`：
  - `shortcut`（默认 `mod+shift+a`）、`saveDir`、`tempDir`、
    `ocrLanguages`、`afterCapture`（copy/save/pin）、`pinOpacity` 等。
- `koma --settings` helper：NSH 表单；保存后写文件并通知 agent。
- agent 用文件监听（`notify` 或 `DispatchSource`）重载；快捷键变更时
  先 `UnregisterEventHotKey` 再注册。
- V1 可先固定默认值，设置页作为 M3 项；架构上不阻塞。

## 4. 内存预算与生命周期红线

### 4.1 预算表

| 状态 | 目标 footprint | 说明 |
|---|---:|---|
| **空闲态（agent）** | **≤ 12 MiB**（红线 15） | M0 实测 11.2–11.4 MiB；不含 helper |
| 截图态 helper base | ≤ 16 MiB | NSH + AppKit + 隐藏宿主窗 |
| 截图态：单屏 6K | ≤ 3× RGBA + 32 MiB | 冻结图 + CA copy + 标注层 + 放大镜/工具栏 |
| 截图态：双 5K | ≤ 2× 单屏估算 + 32 MiB | 只抓经过的显示器 |
| OCR 峰值 | base + 裁剪图 + Vision 临时 | 裁剪图后立即释放 |
| Pin 进程（一张贴图） | 实测 **~20 MiB**（1980×982 px 图） | 每张一个进程；关窗即退出 |
| OCR helper | 实测峰值 **107–110 MiB**（Vision 缓冲） | 短命进程，面板关闭即归还 |
| 释放后 | **helper 进程 0；agent 回到 ±0.5 MiB** | 进程退出是最终回收 |

具体数值（RGBA = W×H×4）：

- 3456×2234（14" MBP 2×）≈ 30.9 MB/份；
- 5120×2880（5K）≈ 59.0 MB/份；
- 6016×3384（6K XDR）≈ 81.4 MB/份。

V1 的简单实现会同时持有“冻结 `CGImage` + CA display copy + 标注层”，
所以单 6K 峰值约 240–260 MB；这是**截图态**的临时峰值，不是常驻。
如果 M1 实测峰值不可接受，按优先级优化：

1. 标注层分块（只给画过的 tile 分配 backing store）；
2. 冻结图只保留 `CALayer.contents`，另存一张 1/2 或 1/4 采样图用于
   放大镜/马赛克；最终输出时对选区重新 `SCScreenshotManager` 抓一帧
   全分辨率（多 ~50–100 ms）；
3. 非当前显示器延迟抓取（已列入设计）；
4. 限制同时抓取的显示器数量（>2 时提示或只抓指针屏 + 邻接屏）。

### 4.2 生命周期规则（Day-1 约束）

- agent：**禁止**创建 `NSWindow`、禁止 `NSPanel`、禁止 NSH 引擎；只允许
  `NSStatusItem`/`NSMenu` 和 Carbon 热键。
- helper：每个任务一个进程；窗口关闭、动作完成、Esc、deadline（默认
  60 s 无选区）任一触发即 `quit()`；进程退出前 `applicationWillTerminate`
  里只做必要的临时文件清理，不等待。
- 每个 `CGImage`/`CGBitmapContext`/`CGContext`/`NSImage` 都有明确 owner：
  - `Retained`/`CFRetained` 局部持有；
  - 替换 `layer.contents` 前先 `layer.contents = nil`；
  - 标注合成后立刻把源图/裁剪图置 nil；
  - 不把快照放进 NSH 图片缓存、不放进全局 `static`。
- SCK：单帧 API，不创建常驻 `SCStream`；`SCShareableContent` 结果只在
  本次 helper 内使用；完成后释放。
- Vision：每次 OCR 一个 `autoreleasepool`；request/handler 不缓存；
  识别完释放裁剪图。
- 禁止常驻隐藏 Overlay；禁止跨任务复用窗口；禁止在 agent 里持有可能
  增长的数据结构（日志环形缓冲除外，上限 64 KiB）。
- 调试构建的 `debug_assert`：agent 启动后检查
  `NSApplication.windows.count == 0`；helper 关闭后检查窗口计数为 0。

### 4.3 自动验证

`scripts/measure-memory.sh`（M0 起每轮迭代必跑）：

1. 启动 agent，5 s 后取 `footprint --pid` 与 `ps -o rss=`；
2. 启动 `--m0-panel --selftest` helper，轮询 helper 峰值；
3. 等 helper 退出（必须 exit 0），确认日志有 `probe #1 dropped`；
4. 再取 agent footprint；
5. 断言：agent ≤ 15 MiB；helper 退出后 agent 增量 ≤ 0.5 MiB；
6. 输出 PASS/FAIL，CI 可直接用。

M1 起扩展为：SCK 抓帧 → 选区 → 标注 → 复制 → 退出，记录
`capture_peak`、`helper_exit_ms`、`agent_after`；M2 加 OCR 与保存路径；
M3 加 Pin 进程的创建/关闭。

## 5. 里程碑

### M0（已完成）

- [x] 纯 Rust + NSH path 依赖可构建；`nsh-platform-macos` 关闭默认 feature。
- [x] agent：`NSStatusItem`、菜单、Carbon `⌘⇧A`、进程 spawn。
- [x] helper：NSH `Panel` 按需创建；native `NSView` probe 挂载。
- [x] 关闭面板 → helper 退出；probe `Drop`；agent 回到基线。
- [x] release 构建、启动延迟、footprint/RSS 基线与脚本。

### M1：抓屏与选区（已完成，见 §8）

- [x] SCK 单帧抓屏（指针屏优先，跨屏延迟抓取）。
- [x] 多显示器 Overlay（NSH 窗口 + native `CaptureView`）。
- [x] 窗口列表、悬停高亮、边界吸附、Option 循环。
- [x] 十字准星、尺寸标签、放大镜检查（坐标/RGB/HEX）。
- [x] 工具栏（NSH Popup）+ 复制 / 保存 / 临时路径 / 取消。
- [x] 退出路径：Esc、动作完成、60 s deadline；内存脚本扩展。
- [x] 验收：常驻 ≤15 MiB；单屏峰值 23.6–42.1 MiB；overlay 162–198 ms。

### M2：标注、Pin 与 OCR（已完成，见 §9）

- [x] 矩形/椭圆/箭头/画笔/马赛克/文字；颜色/粗细；二级样式条；撤销/重做。
- [x] 最终合成按像素倍率重放 → 复制 / 保存 / 临时路径 / Pin。
- [x] `koma --pin …`：每张贴图一个低内存进程，拖拽、滚轮缩放、右键菜单。
- [x] Vision OCR（中英）+ 结果面板 + `koma --ocr …` 短命进程。
- [x] 验收：标注期间不重绘整屏快照；OCR 后释放裁剪图；helper/Pin/OCR 退出 0；
      单测覆盖箭头顶点、马赛克块网格、撤销/重做、合成像素、Pin 缩放钳制、
      Vision 端到端；`scripts/measure-memory.sh` 全部 PASS。

### M3：设置与发布

- `--pins` helper：多 Pin、拖拽、滚轮缩放、右键菜单、Esc、跨 Space。
- 设置窗口 + 配置热重载；热键冲突提示。
- app bundle、`LSUIElement`、签名/公证、TCC onboarding、首次授权引导。
- 崩溃/退出清理；临时文件清理策略；CI 内存门禁。
- 验收：Pin 进程关闭后 0 残留；agent 永不创建窗口；发布包在干净机器
  上通过首次截图流程。

## 6. 风险与待验证项

1. **TCC 与 helper**：同一 bundle 的 helper 是否能复用 Screen Recording
   授权，需要在 M1 第一天用打包 app 验证。若不能，改为 XPC service 或
   把抓屏放回主可执行文件（但会破坏 15 MiB 红线，需重新评估）。
2. **全屏 Space 覆盖**：`NSStatusWindowLevel + FullScreenAuxiliary` 在
   多显示器 + 其他 app 全屏下的实际层级，需要 M1 用真实全屏 app 验证；
   native 提级 `NSScreenSaverWindowLevel` 是兜底。
3. **6K 峰值**：3× RGBA 的估算需要在 M1 实测；分块标注/重新抓帧是
   预设优化，不改变架构。
4. **SCK 首次抓帧延迟**：冷启动可能与 TCC/框架加载有关；M1 记录
   p50/p95；必要时 agent 预热（但预热不得创建窗口/常驻 buffer）。
5. **中文输入法**：标注文字用原生 `NSTextField`，需验证在无边框
   `aboveDock` 窗口中的输入法候选窗位置与焦点。
6. **Vision 语言包**：`zh-Hans` 需要系统语言资源；离线可用性在目标
   macOS 版本上验证；失败时降级为英文并提示。
7. **Pin 缩放清晰度**：`layer.contents` 放大默认线性；像素级放大时可
   切 `magnificationFilter = .nearest`，需要在 1×/2× 屏上对比。
8. **许可证**：NSH 为 Apache-2.0；koma 以 path 依赖链接并分发二进制时，
   需在发行物中保留 Apache-2.0 NOTICE/许可文本。发布前确认。
9. **打包**：M0 直接运行 `target/release/koma`；V1 需要 app bundle +
   `LSUIElement` + 单二进制多角色。`nsh package` 的默认 runner 只跑
   `Root::App`，不适用于 koma 的 agent/helper 双角色，需要自定义
   bundling 脚本（Info.plist + 复制二进制），不复用 nsh 的 runner。

## 7. 决策记录

| # | 决策 | 理由 |
|---|---|---|
| D1 | 纯 Rust，拒绝 TSX | 常驻内存/体积/启动全面更优；无脚本化需求 |
| D2 | agent/helper 双角色，进程隔离 | AppKit 首次窗口后固定 ~5 MiB 不可回收 |
| D3 | agent 不用 NSH，objc2 直写 `NSStatusItem` | NSH tray + engine 多 3.5 MiB |
| D4 | helper 用 NSH 管窗口/工具栏/设置 | 窗口属性、Rust 组件、主题、菜单成熟 |
| D5 | 截图/标注用 native `NSView`/`CALayer` | NSH Canvas 高频路径 ~50 MiB，`Image` 走缓存/缩略图 |
| D6 | SCK 单帧 `SCScreenshotManager`，不建常驻 `SCStream` | 单次截图无需流；buffer 生命周期最短 |
| D7 | 所有 Pin 共用一个 helper 进程 | 降低多 Pin 固定开销；最后一个关闭即全部释放 |
| D8 | OCR 只在 helper 内、只对选区 | Vision 模型/中间缓冲随进程退出 |
| D9 | 临时文件放 `~/Library/Caches/koma/shots` | 路径稳定、可清理、适合喂给 AI Agent |
| D10 | M0 用面板而不是 Overlay 验证 | 先验证进程/窗口/native 生命周期，再做像素 |

## 8. M1 实现与实测（本轮）

> 环境：macOS 27.0.1 / arm64；内置 1800×1169 pt @2×（3600×2338 px）；
> rustc 1.100.1；release 构建。M1 代码为 `src/sc.rs`、`capture_view.rs`、
> `session.rs`、`ui.rs`、`capture_app.rs`、`geometry.rs`、`windows.rs`。

### 8.1 实测

`scripts/measure-memory.sh`（三次完整运行 + 五次纯延迟运行）：

| 指标 | 实测 | 门禁 |
|---|---:|---|
| agent 空闲 footprint | **11.25–11.44 MiB** | ≤ 15 MiB |
| agent RSS | 42–45 MiB | — |
| helper 抓屏峰值 footprint | **23.4–42.1 MiB** | ≤ 64 MiB（本机屏） |
| helper 退出码 | 0 | 0 |
| agent helper 退出后 | 11.25–11.36 MiB | 增量 ≤ 0.5 MiB |
| 实测增量 | **−0.05 ~ −0.09 MiB** | ≤ 0.5 MiB |
| `--capture` → overlay 可交互 | **149–197 ms**，中位 164–192 ms | 三次取中位 ≤ 200 ms |
| SCK precapture | 106–136 ms | — |
| `--synthetic` → overlay | 131 ms | — |
| 二进制 | 13.2 MiB | — |

峰值 23.6 与 42.1 的差异来自采样时机：ScreenCaptureKit 返回的
`CGImage` 由 IOSurface 支撑，只有在 CA 合成/首次读取后才全部计入
`phys_footprint`；42.1 MiB 是“冻结帧完全驻留 + CA display copy”的状态。
两者都远低于 6K 估算的 240 MiB，因为 M1 只有一个冻结帧、一个标注层
（矢量）和一个约 240×240 px 的放大镜上下文。

### 8.2 SCK 实现要点

- 显示器枚举用 CoreGraphics（`CGGetActiveDisplayList` +
  `CGDisplayBounds` + `CGDisplayModeGetPixelWidth/GetWidth`），不用
  `NSScreen.screens`：后者冷启动约 40 ms，而 CG 在 1 ms 内给出同样的
  top-left points 和真实 backing scale（1800 pt / 3600 px = 2×）。
  裸二进制（未打包）的 `CGDisplayPixelsWide` 会返回 1× 兼容尺寸，所以
  scale 必须从 display mode 的 pixel/point 比值取，不能从
  `CGDisplayPixelsWide` 取。
- `SCShareableContent.getShareableContentExcludingDesktopWindows(true,
  onScreenWindowsOnly: true)`；首次约 20–45 ms，之后约 15 ms。
- `SCDisplay.width/height` 是 **points**（本机 1800×1169），而
  `SCStreamConfiguration.width/height` 是 **pixels**：必须
  `round(frame.w × backingScaleFactor)`（3600×2338），否则得到 1× 图。
  `scalesToFit = false`, `showsCursor = false`。
- `SCScreenshotManager.captureImage(filter:configuration:)` 单帧；本机
  90–115 ms。不创建 `SCStream`、不建 IOSurface 池。
- **预抓取与 NSH 启动重叠**：`--capture` 在 `run_app` 前启动
  `sc::spawn_precapture`（后台线程 connect + capture），主线程同时初始化
  NSH；`Session::begin` 只在需要时等待该 channel。这样 106–126 ms 的抓屏
  与约 80–120 ms 的 NSH 启动重叠，overlay 在 162–198 ms 可交互。
- 跨屏：首个 overlay 只覆盖指针屏；`Session::ensure_pointer_display` 由
  120 ms tick 驱动，指针进入未冻结屏时懒连接 SCK、抓该屏并开第二个
  overlay；拖拽跨屏时鼠标事件仍由起始窗口接收，选区是全局坐标。

### 8.3 TCC 验证（同二进制 `--tcc-probe`）

打包 `scripts/bundle-app.sh` 生成 `build/Koma.app`
（`com.blueberrycongee.koma`, `LSUIElement=true`, ad-hoc signed）：

| 启动方式 | 责任进程/TCC 主体 | `CGPreflightScreenCaptureAccess` |
|---|---|---:|
| Terminal 直接执行 `Koma.app/Contents/MacOS/koma --tcc-probe` | Terminal | **true**（继承 Terminal 授权） |
| `open -n -a build/Koma.app --args --tcc-probe …` | LaunchServices → 该 bundle | **false**（独立 TCC 主体） |
| 同 bundle 的 `--capture --headless`（Terminal 直接执行） | Terminal | true，完整截图/复制闭环 |

结论：**Screen Recording 授权属于 bundle（bundle id + 代码签名），
不属于“哪个进程角色”**。LaunchServices 首次启动的 Koma.app 需要用户
在引导弹窗里批准一次；之后 agent spawn 的 `koma --capture` 是同一
bundle/同一可执行文件，复用该授权，不需要第二次授权。ad-hoc 签名的
cdhash 每次构建都变，系统会把它当成新 app（重新询问）；正式发布应使用
稳定 Developer ID。M1 用 `permission::guide_and_exit` 在缺权限时显示
原生引导（打开“系统设置 › 隐私与安全性 › 屏幕录制”），绝不静默返回
空截图。

### 8.4 Overlay、输入与工具栏的工程细节

- **Overlay 窗口**：NSH `WindowKind::Overlay` + `pointer_events: Auto` +
  `focusable: true`，`level: AboveDock`，`workspaces: All`
  （`CanJoinAllSpaces | FullScreenAuxiliary`），每个显示器一个
  `NSWindow`，frame 精确等于 `NSScreen.frame`。native 侧再次把
  `NSWindow.level` 提到 `NSStatusWindowLevel`、`orderFrontRegardless()`
  并 `activateIgnoringOtherApps(true)`——否则从 Terminal 启动时
  overlay 可能只在本 app 内可见/得不到键盘。
- **Native `CaptureView`**：layer-hosting `NSView`，root layer 的
  `contents` 是冻结 `CGImage`；`shade` 是 even-odd `CAShapeLayer`
  （整屏减选区），`hover`/`border` 是 `CAShapeLayer`，8 个手柄是
  `CALayer`，尺寸/悬停标签是 `CATextLayer`。鼠标移动只改 layer 几何，
  不重新栅格化整屏。`setFrameSize:` 里补一次 `refresh()`：首次布局发生
  在 `viewDidMoveToWindow` 之后，否则 base layer 会在 0×0 时设置。
- **放大镜**：`CGImageCreateWithImageInRect` 取 15×13 像素，画进一个
  可复用的 15×13 px bitmap context，`interpolationQuality = .none` +
  layer `magnificationFilter = nearest`；十字线是静态 `CAShapeLayer`，
  中心格与色块各一个 layer；RGB 直接从同一块 buffer 读。
  位置由 `geometry::magnifier_origin` 四边翻转让位。
- **键盘**：NSH 的 root view 占据 first responder，且 overlay 是非激活
  panel，因此 `CaptureView.keyDown:` 不可靠。M1 在 helper 主线程安装
  `NSEvent.addLocalMonitorForEventsMatchingMask([.keyDown,
  .flagsChanged])`，在 responder 之前消费 koma 的快捷键（Esc/Enter/
  ⌘A/⌘C/⌘S/⌘⇧C/方向键/C）。toolbar 的 `on_press` 在 NSH engine 线程，
  通过 `session::dispatch(MainAction)` 回主线程；主线程的 AppKit 输出
  动作绝不直接在 engine 线程调用。
- **工具栏**：NSH `Popup`，窗口级 `Backdrop::None`，内容自己是 40pt 高、
  10pt 圆角的浅色磨砂胶囊（`rgba(248,249,251,0.95)` + 0.5pt 发丝边），
  `macos_backdrop(Popover, BehindWindow, Active)` 让截图在下面虚化；
  `focusable: false`（不抢 overlay 的键盘、不出现焦点环）。15 个按钮统一
  30×30pt，图标是 `src/sf_icon.rs` 的 `koma-sf-icon` 原生组件：每条
  `NSBezierPath` 用 1.45 pt 圆头圆角描边（绿勾 1.65 pt），画进同一块
  30×30 模板 canvas，`contentTintColor` 跟随激活/禁用/危险色。每个图标先按
  规格画，再在 8× 位图上量出墨迹包围盒、把它的中心平移到 (15,15)，所以
  15 个图标共用同一条光学中线（2× 实测 |Δ| ≤ 0.5 px）。
  `session` 计算 `toolbar_origin`（下方→上方→选区内部底端），engine 侧
  `ui::pump` 每 8 ms 处理 `OpenToolbar/MoveToolbar/CloseToolbar/
  OpenOverlay/CloseOverlays/Quit`。`WindowRef` 永远只在 engine 线程持有。
- **进程边界**：agent 只做 NSStatusItem/Carbon/进程管理；第一次
  `spawn_capture` 后把 `Child` 存在 `Mutex` 里，`try_wait()` 仍在运行就
  拒绝第二次 spawn。helper 60 s 无操作 deadline（headless 8 s），
  动作/取消/最后窗口关闭都走 `quit()`；进程退出即回收所有 CGImage、
  CA layer 和 NSH 窗口。

### 8.5 已知限制（M2 已按此接入，见 §9）

- 本机只有一块屏，跨屏拖拽/第二个 overlay 的实测留给多屏环境；坐标、
  `local_part`、`dominant_screen` 和跨屏合成已有单元测试。
- Carbon 热键注册返回 0（⌃⌘A 未被占用），菜单项已实测可拉起 helper；
  macOS 不接受合成 `CGEvent` 触发 `RegisterEventHotKey`，因此热键的
  物理按键验证留给真机手按（代码路径与 M0 一致）。
- 全屏复制时 TIFF 是未压缩的（本机 3600×2338 约 33 MiB）——粘贴板
  兼容性要求；它在 helper 的瞬时峰值内，进程退出即归还。
- M2 槽位（已实现）：`CaptureView` 新增 `anno_root` 容器层，不影响
  base/遮罩；`output::compose` 在其后重放 `Vec<Shape>`；工具栏标注组接上
  `MainAction::{Undo,Redo,Tool,Width,Color,Ocr,Pin}`；Vision OCR 在选区
  裁剪图上跑 `VNRecognizeTextRequest`（独立线程 + autoreleasepool），
  结果面板走 NSH `Panel`。实现与实测见 §9。

## 9. M2 实现与实测（本轮）

> 环境同 §8：macOS 27.0.1 / arm64；内置 1800×1169 pt @2×（3600×2338 px）；
> release 构建。M2 代码为 `src/annotations.rs`、`render.rs`、`text_input.rs`、
> `pin.rs`、`ocr.rs`、`ocr_app.rs`，并改动了 `session.rs`、`capture_view.rs`、
> `ui.rs`、`output.rs`、`geometry.rs` 与 `scripts/measure-memory.sh`。

### 9.1 实测（`scripts/measure-memory.sh`，三次连续 PASS）

| 指标 | 实测 | 门禁 |
|---|---:|---|
| agent 空闲 footprint | **11.27–11.52 MiB** | ≤ 15 MiB |
| agent RSS | 45 MiB | — |
| capture 峰值（六个标注 + 合成，`--annotate`） | **27.1–42.7 MiB** | ≤ 96 MiB |
| helper 退出码 | 0 | 0 |
| agent helper 退出后 | 11.2–11.4 MiB | 增量 ≤ 0.5 MiB |
| 实测增量 | **−0.05 ~ −0.09 MiB** | ≤ 0.5 MiB |
| `--capture` → overlay 可交互 | **150–203 ms**（六次的中位 162–184） | ≤ 200 ms（三次中位） |
| SCK precapture | 122–141 ms | — |
| Pin（1980×982 px 图，常驻） | **19.89–20.02 MiB** | ≤ 24 MiB |
| Pin 出现耗时 | 78–87 ms | — |
| Pin 退出码 / agent 增量 | 0 / 0 | 0 / ≤ 0.5 MiB |
| Vision 热调用 | **327–390 ms** | ≤ 3000 ms |
| OCR helper 就绪 | 331–393 ms | — |
| OCR helper 峰值 | 107–130 MiB | ≤ 256 MiB |
| OCR 退出码 / agent 增量 | 0 / 0 | 0 / ≤ 0.5 MiB |
| 二进制 | 11.0 MiB | — |
| `cargo test` | **66 passed** | 全绿 |

三次 capture 峰值 27–43 MiB 的差异仍是采样时机：SCK 的 `CGImage` 由
IOSurface 支撑，只有 CA 提交后才全部计入 footprint；注解本身是 KB 级
几何，马赛克预览是「每块一像素」的小位图。6 MiB 的标注/合成开销远低于
§4.1 对 6K 的估算，因为本机只冻结一帧、只合成一张选区图。

**首次 OCR 的一次性成本**：新构建的二进制第一次调用 Vision 时，macOS
会为它的签名编译/缓存识别模型，本机实测 **13.5–24 s**；同一构建后续调用
稳定在 330–390 ms。发布版使用固定 Developer ID 签名时该成本只在首张截图后
发生一次。`scripts/measure-memory.sh` 因此先做一次不计时的预热，再测
热路径耗时与峰值，并把「cold start」单独打印出来。

### 9.2 标注模型：一份几何，两种画布

`src/annotations.rs` 只有纯几何与数据：

```rust
enum Shape {
    Rect   { rect, style },  Ellipse { rect, style },
    Arrow  { from, to, style }, Pen { points: Vec<Point>, style },
    Mosaic { points: Vec<Point>, brush: f64 },
    Text   { origin, text, color, size },
}
struct Annotations { shapes: Vec<Shape>, redo: Vec<Shape> }  // undo/redo
```

- 坐标是**选区局部 points**（选区左上角为原点，y 向下）；一次仿射矩阵
  `ViewTransform` 把它送到两个画布：
  - 预览：`tx = 选区在该屏的局部 x`，`ty = 视图高度 − 局部 y`（AppKit
    layer 的 y 向上）；
  - 导出：`scale = 屏倍率`，`ty = 位图高度`（CoreGraphics y 向上）。
  同一个 `CGPath` 经 `CGPathCreateCopyByTransformingPath` 给 `CAShapeLayer`，
  导出时则把矩阵 `concat` 到 bitmap context 后填充/描边同一路径——预览与
  文件不可能各写一套几何。
- 箭头是**一个填充多边形**（矩形杆 + 三角头），头宽 `3.6×线宽`、头长
  `4.2×线宽`（上限为箭长的 85 %），所以细箭头锐、粗箭头像微信；顶点由
  `arrow_polygon()` 生成并有单测。
- 画笔用二次贝塞尔的中点平滑（`pen_segments()`）：每两个采样点的中点为
  段终点、中间采样点为控制点，首段起笔、末段连到最后一点；采样去重阈值
  1.2 pt，单笔上限 4000 点。
- 马赛克把选区划成 `brush × brush` 的方块网格，**只取被笔刷圆覆盖或笔尖
  所在的块**，按折线密集采样（步长 brush/4）保证快速拖动不断线；块颜色
  来自冻结帧对应的像素区域——把该区域 `CGContext` 缩小到「每块一像素」
  （box 均值），再以最近邻放大绘制，因此预览与导出是同一份块数据。块网格
  剪裁到选区内，不会画出没有源像素的块。
- 文字用 CoreText（`CTLine` + 系统 UI 字体）渲染成小位图：按 `\n` 分行、
  取最大行宽，预览用屏倍率、导出用输出倍率，`CALayer.contents` 与
  `CGContextDrawImage` 用的是同一张图。中文由 CoreText 的字体回退覆盖。
- 撤销/重做是 `Vec<Shape>` 两个栈（新 shape 清空 redo），上限 400 条；
  每条只是几何，KB 级。

`src/render.rs` 是唯一的「形状长什么样」实现：`text_image()`、
`mosaic_image()`、`mosaic_rect_image()`、`draw_shapes()`（导出）。预览侧
`capture_view::shape_layers()` 只负责把同样的路径/位图塞进
`CAShapeLayer`/`CALayer`。

### 9.3 预览分层与交互

- `CaptureView` 里新增一个 `anno_root` 容器层：矢量形状是
  `CAShapeLayer`（frame = 视图，path 已变换到 layer 坐标），文字/马赛克是
  小 `CALayer`（`contents` = 位图，马赛克 `magnificationFilter = nearest`）。
  冻结帧仍是 root layer 的 `contents`，鼠标移动只改几何，从不重绘整屏。
- 只在**历史变化**（`state.revision`）时重建已提交形状的图层；拖动中的
  草稿由 `draft_version` 单独重建，一次拖动最多几层。
- 工具激活后选区固定（与微信一致）：在选区内按下即开始画，不再移动/缩放
  选区。`Shift` 正方形/正圆并保持拖拽象限，`Option` 从中心画。新选区会
  清空旧标注（标注坐标是选区局部的，跨选区没有意义）。
- 文字工具在点击处插入一个无边框透明 `NSTextView`（`src/text_input.rs`）：
  它自己处理 marked text、候选窗与组合输入——**中文 IME 不吞字**。编辑期间
  helper 的 key monitor 只拦 `Esc`（取消）与 `⌘Enter`（确认），其余按键全部
  交给 text view；点击别处也会先确认。`setHorizontallyResizable` + 通知
  观察者让它随输入变宽。
- 工具栏是浅色磨砂胶囊（548×40pt）：六个标注工具、Pin / 长图 / OCR / 美化 /
  临时、撤销 / 重做 / 保存 / 取消 / 复制，图标全部是手绘矢量细线（无图片
  资产，Retina 矢量）。撤销/重做的可用态由 NSH signal 驱动（主线程写、
  engine 线程读），图标 `contentTintColor` 随之变淡。二级样式条
  （252×36pt，3 档粗细圆点 + 6 个预设色圆点）是第二个 Popup，紧贴工具栏
  右对齐，工具关闭时一起收起。
- 图标是 `native("koma-sf-icon")` 子视图：必须同时 `pointer_events: none`
  （NSH 的 picking 用几何，不看 `hitTest:`）和 `hitTest: → nil`（AppKit
  的 dispatch），否则按钮收不到点击；工具按钮的 action 用 `Tool as u8`
  而不是行内下标（工具栏顺序与 `Tool::ALL` 不同）。
- 悬停提示是 `src/tooltip.rs` 的一个共享 `NSPanel`（无边框、非激活、
  `NSStatusWindowLevel + 4`、`ignoresMouseEvents`、无动画）：图标自己的
  `NSTrackingArea`（`ActiveAlways`，非激活 popup 里也触发）在 150 ms 后
  让胶囊上浮，移到相邻按钮时同一轮 runloop 内改字换位（0 ms），离开工具栏
  立即撤下；`save_now()` / `hide_toolbar()` / 按下 overlay 都会同步
  `orderOut`。面板在第一次悬停时才创建，之后复用。
- `Esc` 分层退出：取消文字 → 取消工具 → 清空选区 → 退出 helper。
- overlay 是**非激活 panel**，但 helper 在创建 overlay 时调用
  `activateIgnoringOtherApps(true)`，并在每次 `mouseDown` 重新激活一次：
  否则另一个 app 抢回激活后，`Esc`/`⌘Z`/工具字母都会发给那个 app（本机实测
  过一次，表现为「快捷键突然失灵」）。

**两个 NSH/AppKit 细节（M2 修复）**：

1. 工具栏和样式条与 overlay 同为 `NSStatusWindowLevel`；macOS 在点击时把
   **被点的窗口**提到同层最前，于是点选区会把按钮埋到 overlay 下面。
   `session::raise_popups()` 把这两个小窗口提到 `NSStatusWindowLevel + 2`，
   按钮在整次截图里都可点（`--preview` + 合成点击已验证）。
2. NSH Popup 的 `Backdrop::Hud` 在非激活 app 里会渲染成浅色底板，套在深色
   内容外像一圈灰边；改为 `Backdrop::None`，让 koma 自己的圆角面板成为
   唯一背景。

### 9.4 像素级输出

`output::compose()` 先按像素画出选区底图（跨屏时逐屏裁剪），再调用
`render::draw_shapes()` 用**同一个输出倍率**重放标注：

- 矢量：`concat(scale, -scale, 0, height_px)` 后在模型坐标系里填充/描边
  （线宽按 points，矩阵自动放大）；
- 文字/马赛克：位图按像素矩形直接 `drawImage`（1:1，无需二次缩放）；
- 复制、保存、临时路径、Pin 全部走这一条路径，所见即所得。

单测 `output::compose_replays_annotations_at_device_pixels` 在合成的
100×50 px 冻结帧上画一个红框，断言：描边落在预期像素、框内像素与未标注
合成逐像素相同、框外完全不变（标注不污染底图）。

### 9.5 Pin：每张贴图一个进程

- **决策变更**：M1 计划所有 Pin 共用一个 `--pins` helper（§3.9、D7）。M2
  改为 `koma --pin <png> --x <x> --y <y> --w <w> --h <h>`：capture helper
  把合成图写入 `/tmp/koma/pin-<pid>.png`、以选区的逻辑坐标拉起 pin、立刻
  `quit()`。好处：
  - 整屏冻结帧、overlay 与 NSH 引擎在贴图出现的瞬间就被回收（M1 的共享
    进程会一直背着 ~40 MiB 的 capture 状态）；
  - 多张贴图互不影响，关一张只结束一个进程；
  - pin 进程不需要 NSH：纯 AppKit 一个 `NSPanel` + 一张 `CGImage`。
- **窗口**：`NSPanel` + `Titled | FullSizeContentView | NonactivatingPanel`，
  标题栏透明/隐藏、三个红绿灯隐藏 → 观感仍是「无边框 + 原生阴影 + 1 px
  细边 + 4 px 圆角」，但 `canBecomeKeyWindow` 为真，`⌘C/⌘S/⌘0/Esc` 才收得到
  （无边框窗口默认永远不能成为 key）。`level = NSStatusWindowLevel`、
  `CanJoinAllSpaces | FullScreenAuxiliary`、`hidesOnDeactivate = false`。
- **拖拽**：`mouseDown` 记下窗口原点与指针，`mouseDragged` 直接
  `setFrameOrigin`；拖动/缩放后 `keep_visible()` 保证至少 60 pt 留在屏内。
- **无极缩放**：`scrollWheel` 的 `scrollingDeltaY` 走指数步进
  `scale *= exp(delta * 0.02)`（触控板捏合走 `magnifyWithEvent`），钳制在
  **20 %–400 %**；缩放以指针为锚点（`pin_zoom()`），保持宽高比，右上角
  角标显示 `125%` 0.9 s 后消失。`⌘0` 回到 100 %。
- **右键菜单**：复制图像 / 另存为 PNG… / 保存临时文件并复制路径 / 本地
  OCR 识字 / 重置 100 % / 半透明 50 %（或 100 %）/ 关闭贴图。
  菜单项由 `MenuTarget` 派发到 `Pin`（与 agent 的菜单同一套 objc2 写法）。
- **位图解码**：`CGImageSourceCreateWithURL` + `kCGImageSourceShouldCacheImmediately`
  在删除临时文件**之前**强制解码。实测教训：ImageIO 默认惰性解码，先删
  文件会让 CGImage 变成「能读出尺寸、画不出像素」的空图——M2 最初遇到的
  Pin 空白就是这个原因；M1 的 `synthetic_frame` 也有类似的坐标 bug
  （`height * t / 8` 把 8 条色带压进底部 1/8 屏），一并修复并加了
  「合成帧处处不透明」的单测。
- **内存**：AppKit 地板（~10.4 MiB）+ 解码位图（1980×982 × 4 ≈ 7.8 MiB）
  + 窗口 backing（960×480 × 4 ≈ 1.8 MiB）≈ **19.9–20.0 MiB**；贴图内容
  越大占用越高，与屏幕尺寸无关。关闭窗口 → `windowWillClose` →
  `NSApplication.terminate` → 进程退出 0，零残留。

### 9.6 OCR：Vision + 短命面板进程

- **流程**：工具栏 `OCR`（`O`）→ `compose()` 出标注后的选区图 →
  `/tmp/koma-ocr/shot-<pid>.png` → 拉起 `koma --ocr <path>` →
  capture helper 立刻退出（40 MiB 冻结帧与 overlay 同时消失）。Pin 的右键
  「本地 OCR 识字」走同一条路。
- **识别**（`src/ocr.rs`）：`VNRecognizeTextRequest`，
  `recognitionLevel = .accurate`，`recognitionLanguages = ["zh-Hans",
  "zh-Hant", "en-US"]`，`usesLanguageCorrection = true`，
  `automaticallyDetectsLanguage = true`；`VNImageRequestHandler(cgImage:)` +
  `performRequests` 放在**独立线程**、整个调用包在一个 `autoreleasepool`
  里，结果只把 `String`/置信度/归一化包围盒拷出来，handler/request/
  observation 随 pool 释放。行序按 `boundingBox` 从上到下、同一行内从左到右
  （y 容差取行高一半）。
- **面板**（`src/ocr_app.rs`）：NSH `Panel`，标题行显示「N 字 · X ms ·
  离线 Vision」，正文是原生 `NSTextView`（可划选复制、垂直滚动），底部
  「复制全部 ⌘C」「关闭 Esc」；无文字时优雅显示「未识别到文字」。`⌘C` 由
  主线程的 local key monitor 处理，`Esc` 走 NSH 的 `close_on_escape`。
- **文件交接**：OCR helper 解码 → 识别 → 才删除临时文件（同样的惰性解码
  陷阱，见 §9.5）。
- **耗时**：热调用 327–334 ms（1980×982、45 行的截图）；首次调用有一次性
  模型编译（13–24 s）。峰值 107–110 MiB 是 Vision 自己的中间缓冲，全部
  在短命 helper 内，agent 不受影响。

### 9.7 快捷键与界面（M2 全量）

| 按键 | 作用 |
|---|---|
| `⌃⌘A`（回退 `⌥⌘A` / `⌃⇧A` / `⌘⇧A`） | 全局唤起截图 |
| 拖拽 / `Shift` / `Option` | 选区 / 正方形·正圆 / 从中心 |
| `⌘A`、方向键、`Shift`+方向键 | 全屏、1 px、10 px 微调 |
| `R` `E` `A` `B` `M` `T` | 矩形、椭圆、箭头、画笔、马赛克、文字 |
| 再按同一工具键 | 关闭该工具（收起样式条） |
| `⌘Z` / `⌘⇧Z` | 撤销 / 重做（工具栏按钮同步可用态） |
| `⌘Enter` | 确认文字标注 |
| `Esc` | 取消文字 → 关闭工具 → 清空选区 → 退出 |
| `Enter` / `⌘C` | 复制并退出 |
| `⌘S` / `⌘⇧C` | 另存为 / 落盘临时文件并复制路径 |
| `O` / `P`（或 `⌘P`） | OCR / Pin（都让 capture helper 退出） |
| Pin：拖拽 / 滚轮·捏合 / `⌘0` / `⌘C` / `⌘S` / `Esc` | 移动 / 20–400 % 缩放 / 重置 / 复制 / 另存 / 关闭 |

### 9.8 自动化测试（M2）

`cargo test`：**66 passed**。M2 新增：

- `annotations`: 预设色、档位映射（线宽/马赛克块/字号）、箭头顶点随线宽
  与方向、画笔中点平滑与单点落笔、采样去重与点数上限、马赛克块网格
  （连续无洞、单点、块大小随档位、排序去重）、撤销/重做状态机、历史上限、
  `ViewTransform` 映射、文字权重回推。
- `geometry`: `Rect::expanded`、Pin 缩放钳制 20 %/400 %、以指针为锚点缩放
  （含回退到 100 %）、滚动步进单调有界、离屏拖拽的最小可见钳制。
- `render`: 文字排版（1 行 vs 2 行、空串）、文字位图确有彩色像素、矢量
  矩形落在预期像素、箭头实心且头部更宽、马赛克块颜色（红/蓝分界）、
  矩形马赛克块数/精确覆盖/框外透明/行方向、文字/马赛克目标矩形位置。
- `output`: 标注合成逐像素校验（描边、内部不变、外部不变）。
- `pin`: 命令行解析、缺少参数/正面尺寸校验、PNG 往返解码（并断言交接
  文件被删除）。
- `ocr`: 行序排序；**真实 Vision 端到端**——用 CoreGraphics 渲染
  「koma screenshot 123 / 截图工具」的 `CGImage`，调用本地识别模块，断言
  中英文关键词、字数、耗时；空白图不报错、零字符。
- `sc`: 合成冻结帧处处不透明（回归 M1 的色带 bug）。
- `session`: 拖拽草稿几何（矩形/椭圆/箭头/画笔/马赛克双模式、越界裁剪）、
  「单击不算图形」、样式条贴靠、紧凑马赛克宽度与翻位、预设色索引往返。

### 9.9 已知限制与后续接口

- 文字标注是「一次性」的：确认后不能双击再编辑（与微信一致，靠撤销重做）。
- 跨屏选区里的马赛克只采样选区中心所在的那块屏（导出倍率也取该屏），
  与工具栏/文字一致；多屏异倍率下的马赛克边缘可能有半像素差异。
- OCR 面板与选图不在同一个进程：面板期间不能再改选区（这是低内存的代价，
  也是设计意图）。
- Vision 首次模型编译的 13–25 s 会落在第一张截图的 OCR 上；后续可以在
  agent 空闲时做一次「预热」helper（不创建窗口、不驻留缓冲）来把它挪到
  后台。
- Pin 暂无「贴图内再标注」「贴图组管理」「贴图位置持久化」。
- M4 已完成滚动长截图（§10.3）、设置窗口（§10.2）、双二进制打包与
  DMG/CI；签名/公证、首次启动引导仍是后续项。

### 9.10 决策记录（M2 增补）

| # | 决策 | 理由 |
|---|---|---|
| D7′ | Pin 改为**每张一个进程**，废弃共享 `--pins` | capture 状态在贴图出现后立刻归零；多贴图互不影响；单贴图 ~20 MiB 且有上限 |
| D11 | 标注几何只存一份，预览与导出靠同一个仿射矩阵/同一批位图 | 预览/文件不可能漂移；像素级导出可单测 |
| D12 | 文字用原生 `NSTextView`（而非 canvas 自绘输入） | 中文 IME 的 marked text/候选窗由 AppKit 负责，不吞字 |
| D13 | 马赛克是「每块一像素」的位图 + 最近邻放大 | 与「块平均」语义一致；内存 KB 级；导出与预览同源 |
| D14 | 工具栏/样式条提到 `NSStatusWindowLevel + 2` | 点击 overlay 会把同层窗口压到下面，按钮必须更高一层 |
| D15 | Pin 用 `Titled + FullSizeContentView + 隐藏标题栏` | 无边框窗口无法成为 key，快捷键会失效；隐藏标题栏后观感不变 |
| D16 | PNG 解码用 `kCGImageSourceShouldCacheImmediately`，先解码后删文件 | ImageIO 惰性解码；删除文件会让 CGImage 画不出像素 |

## 10. M4：五线合体、跨模块闭环与最终门禁（本轮）

五条独立战线在 `main` 上按 A → E → B → C → D 合入，冲突只在
`src/agent.rs`、`src/lib.rs`、`README.md` 和 `scripts/bundle-app.sh`。合体
原则是：**重依赖只进 helper，launcher 只保留 AppKit + Carbon + 纯 std 的
config。**

### 10.1 双二进制与依赖边界

| 产物 | 大小（打包 strip 后） | 链接 |
|---|---:|---|
| `Koma.app/Contents/MacOS/koma` | **0.37 MiB** | AppKit / Foundation / Carbon / QuartzCore / CoreGraphics |
| `Koma.app/Contents/MacOS/koma-helper` | **5.44 MiB** | 上述 + NSH + ScreenCaptureKit + Vision + ImageIO + CoreText |
| `Koma.app` | **6.4 MiB** | 图标、菜单栏模板 `@1x/@2x`、完整 plist、LICENSE |
| `Koma-0.1.0-arm64.dmg` | **4.0 MB** | UDZO + `/Applications` 链接 + SHA256 |

- `src/main.rs` 用 `#[path = "agent.rs"]` 和 `#[path = "config.rs"]` 编译
  launcher；`agent.rs` 直接 `use objc2_*`（不经 NSH），`config.rs` 是纯
  `std`。NSH / SCK / Vision / CoreText / ImageIO 全部只在 `src/lib.rs`
  的 helper 里出现。
- launcher 把 `--capture`、`--pin`、`--ocr`、`--scroll`、`--settings`、
  `--tcc-probe`、`--perf-probe` 转发给同目录 `koma-helper`，角色本身由
  helper 解释；命令行兼容性不依赖重复实现。
- `Cargo.toml` 保留 E 线的 `default-features = false` 裁剪，并按 A/B/C 实际
  用到的符号补最小 feature（`objc2-screen-capture-kit/libc`、
  `objc2-app-kit/alloc` 等），`Cargo.lock` 只有一个版本。

### 10.2 配置 → 截图体验

`koma-helper --settings` 与 launcher 共用 `src/config.rs`：

| 配置 | 生效位置 |
|---|---|
| `hotkey` | launcher 的 Carbon 注册；改键后 2 s 内 `UnregisterEventHotKey` + 重注册 |
| `save_dir` / `file_prefix` | `output::save_panel` 的初始目录与默认文件名 |
| `image_format` / `jpeg_quality` | `output::write_image`（PNG 或 JPEG 压缩因子） |
| `temp_dir` | `output::temp_dir`（`⌘⇧C`、贴图交接、滚动临时路径共用） |
| `default_color` / `default_weight` | 新 `Session` 的初始 `Style` |
| `show_magnifier` | `mouse_moved` / `mouse_dragged` 是否点亮放大镜 |
| `launch_at_login` | `launch_agent` 写/删用户级 `LaunchAgent` |

设置面板每次修改都立即写盘并 bump `reload` 标记；launcher 的 2 s tick 读取
几个字节的标记，重新注册热键并更新「截图」项的 key equivalent 与状态栏
tooltip，不重启进程。

面板本身是 macOS grouped inset form：`#F5F5F7` 页面 + 三张白色 10pt 圆角
卡片（通用 / 保存 / 标注），每行「左标签 + 右控件」，行间 0.5pt 发丝线。
没有重复标题、完成按钮或开发说明；快捷键是单行录制胶囊（Esc 取消、非默认
时出现「恢复默认」），格式/质量/粗细用浅灰底白块分段控件。质量为条件行：
只有 `image_format = jpeg` 才渲染，PNG 时不占位。窗口内容 448×468pt
（标题栏另算，整个窗口 500pt），高度按「含质量行」一次定死：切到 JPEG
时窗口不跳，PNG 时底部留一行空位。

设置页的高度是定值还有一个副作用：PNG 模式下底部约 54pt 是空的。它比
「每次切格式都改窗口尺寸」便宜得多（NSH 没有跨平台 resize API），换成
JPEG 就刚好填满。

### 10.3 滚动长截图 → 工具栏闭环

- 选区确认后，工具栏出现滚动长截图图标（提示「滚动长截图  L」）；`L`
  与点击走同一个 `MainAction::Scroll`。
- `scroll_now()` 读取选区的全局矩形 `(x, y, w, h)`，spawn 同目录
  `koma-helper --scroll --x … --y … --w … --h …`，随后立刻
  `CloseOverlays + Quit`。冻结帧、覆盖层、NSH 引擎在滚动 helper 抓第一帧
  之前就已释放。
- 滚动 helper 只抓该区域（默认 180 ms），用灰度重叠带 + 磁盘 spool 拼接，
  从不保留整帧；`--scroll --selftest` 在无 TCC 情况下逐像素校验 260×812
  的合成长页，峰值 **4.81–4.86 MiB**。

### 10.3.1 菜单栏：三项，键位交给 AppKit

菜单只有 `截图` / `设置…` / `退出 koma`（外加两条分隔线）。标题里不写快捷键：
Carbon 的当前组合先映射成 `NSMenuItem.keyEquivalent` + `keyEquivalentModifierMask`
（`⌃⌥⇧⌘` 顺序与 `Hotkey::label` 一致，Shift 时换成移位后的字符），由 AppKit
自己右对齐画成 `⌃⌘A`。`⌘,` 与 `⌘Q` 是原生 key equivalent，菜单项在 koma 不在
前台时也能由 AppKit 匹配。组合被占用时 `install_hotkey` 回退，`apply_config`
只改这两项（key equivalent + 状态栏 tooltip），不重建菜单。

### 10.3.2 Overlay 的刷新键

`refresh()` 是热路径：选区边框、8 个手柄、悬停描边、尺寸胶囊都靠「上次的
值」跳过重绘（`border_key` / `hover_key` / `shade_key`）。`border_key` 存的是
`(selection, dragging)` 而不是只有 `selection`——手柄在 `Drag::New` 期间故意
隐藏，如果 key 只有矩形，松开鼠标时矩形没变，整块会被跳过，手柄就永远
不出现（真机拖拽实测）。悬停胶囊只写尺寸（`W × H`）：`State::hover_label`
和 `session::size_label` 已删，尺寸由 `capture_view` 的 `size_label` 统一画。

### 10.4 菜单栏原生模板图标

`agent.rs` 启动时先试 `NSImage::imageNamed("menubar-template")`（AppKit 会
自动解析 `@2x`），再回退 `NSBundle.pathForResource`、bundle 内
`../Resources/menubar-template.png`、开发态 `assets/menubar-template.png`；
找到后 `setTemplate(true)`、18 pt，并切到 `ImageOnly`。浅色/深色菜单栏由
系统反色，Retina 用 `@2x`。找不到资产时回退文字 `koma`。

### 10.5 120 Hz 热路径与门禁

`scripts/perf-probe.sh` 以 120 Hz 节拍向真实覆盖层注入 200 个事件/阶段，
再驱动活贴图的拖拽/缩放：

| 阶段 | 中位 | P99 |
|---|---:|---:|
| 悬停 + 放大镜 | 0.286 ms | 1.098 ms |
| 选区拖拽 | 0.625 ms | 1.708 ms |
| 画笔 | 0.322 ms | 1.310 ms |
| 马赛克 | 0.327 ms | 1.506 ms |
| 贴图拖拽 | 0.090 ms | 1.584 ms |
| 贴图缩放 | 0.125 ms | 1.368 ms |

（三次合体门禁的中位区间为 0.09–0.63 ms；上表是最终一次。）


全部通过 `< 1.0 ms` 中位 / `< 8.3 ms` P99 门槛。

### 10.6 最终门禁（全部实跑）

1. `cargo fmt --check` ✅
2. `cargo test` ✅ **172**（148 library + 24 launcher/config，含 Vision 与
   滚动拼接；首次 Vision 先预热）
3. `cargo build --release --bins` ✅
4. `./scripts/perf-probe.sh` ✅ 六个阶段全 PASS
5. `./scripts/measure-memory.sh` ✅ 常驻 10.91–10.97 MiB / capture
   27.3–30.7 MiB / pin 19.7–19.9 MiB / OCR 108–111 MiB / scroll
   4.81–4.86 MiB / settings 25.1–25.4 MiB，所有 helper 退出零残留
6. `./scripts/bundle-app.sh` ✅ `codesign --verify --strict`（bundle +
   两个 Mach-O）与 `plutil -lint`
7. `./scripts/build-dmg.sh` ✅ 挂载校验 App/图标/Applications 链接/版本/
   签名，SHA256 已写出

### 10.7 决策记录（M4 增补）

| # | 决策 | 理由 |
|---|---|---|
| D17 | launcher 直接依赖 `objc2-*`，不通过 `nsh_platform_macos` 转出口 | 编译期就不可能把 NSH 拉进常驻 Mach-O；二进制 0.37 MiB 是证据 |
| D18 | `config.rs` 被两个 crate 根分别编译（launcher 与 helper） | 设置必须被 launcher 读取才能热重载；纯 std 保证零依赖 |
| D19 | 滚动截图由 capture helper spawn 后立刻退出 | 冻结帧是最大的一块内存；滚动 helper 只需要选区，不需要整屏 |
| D20 | 菜单栏图标先 `imageNamed` 再回退路径 | AppKit 的命名查找自动处理 `@2x` 与缓存；开发态仍能显示图标 |
| D21 | 输出格式在写盘时按扩展名推断，缺省才用配置 | 用户在保存面板里改成 `.png` 时不会被“默认 JPEG”覆盖 |

### 10.8 工具栏细线图标与 150 ms 悬停胶囊（本轮补丁）

工具栏不再用混排的 SF Symbols，改成一套手绘矢量细线（`src/sf_icon.rs`）：

- 15 个 glyph 共用一个 30×30 模板 canvas 和 **1.45 pt** 圆头圆角描边
  （绿勾 1.65 pt、取景框里的 A 1.3 pt），`NSBezierPath` 纯路径，无图片资产。
- 每个 glyph 先在 8× 位图上量出墨迹包围盒，把中心平移到 (15,15)；2× 截图
  实测墨迹包围盒中心与按钮框中心的偏差 15 个全部为 **0.00 px**（门禁
  ≤ 0.5 px）。`KOMA_ICON_FRAMES=1` 会打印每个图标的屏幕框，
  `scripts/ink-align.py` 对着截图复测这套几何。
- 悬停提示换成 `src/tooltip.rs` 的共享 `NSPanel`：无边框、非激活、
  `NSStatusWindowLevel + 4`、`ignoresMouseEvents`、关闭了窗口动画。图标自己的
  `NSTrackingArea`（`ActiveAlways`）在指针停留 **150 ms** 后弹出胶囊
  （`rgba(28,30,34,0.90)`、6 pt 圆角、11.5 pt 白字 + 55% 白快捷键）；
  实测三次进入为 150.2 / 150.1 / 150.8 ms，相邻按钮切换 0 ms（同一轮
  runloop 改字换位，120 ms 宽限只用于按钮间 2 pt 缝隙）。离开工具栏、
  按下 overlay、`hide_toolbar()`、`save_now()` 与 `hide_windows_now()` 都会
  立即 `orderOut`；面板在第一次悬停时才创建，之后复用（+0.5 MiB 一次，
  重复悬停不增长，从未悬停时为 0）。
- 本轮门禁：`cargo fmt --check`、`cargo test`（129 + 24）、
  `cargo build --release --bins`（koma 自身 0 warning）、
  `./scripts/perf-probe.sh`（多次运行最差中位 0.12–0.50 ms、P99
  0.51–1.93 ms）、`./scripts/measure-memory.sh`（常驻 10.78–10.97 MiB /
  capture 27.7–42.1 MiB / pin 19.8–20.0 MiB / scroll 4.81–4.83 MiB /
  settings 25.1–25.3 MiB，helper 全退出零残留）。
