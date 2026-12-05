# koma 内存与体积极限剖析（M3 双二进制拆分 → M4 合体实测）

> 状态：**已落地，release 实测**。§0.5 是 M4 五线合体后的最新门禁数据；
> §1–§9 保留 M3 拆分过程的完整解剖与历史基线。
>
> 环境：macOS 27.0.1 (26A434) / arm64 / 24 GiB RAM / 内置屏
> 1800×1169 pt @2×（3600×2338 px）；rustc 1.100.1；cargo 1.102.0；
> koma 依赖本地 NSH 0.8.0。所有二进制均为 `--release`。
>
> 本文回答一个问题：**一个常驻菜单栏截图工具，物理极限到底在哪？**
> 结论来自 `footprint(1)`、`vmmap(1)`、`heap(1)`、`otool(1)`、
> `codesign(1)` 与 `tccd` 日志，不接受拍脑袋。

## 0. 结论先行

| 指标 | 拆分前（单二进制） | 拆分后 | 变化 |
|---|---:|---:|---:|
| 常驻 launcher 二进制（strip 后） | 10.95 MiB | **0.34 MiB** | **−96.9 %** |
| 常驻 launcher 二进制（未 strip） | 13.37 MiB | 0.48 MiB | −96.4 % |
| helper 二进制（strip 后） | —（单二进制兼任） | 5.33 MiB | — |
| `Koma.app` 总体积 | ≈ 11 MiB | **5.7 MiB** | **−48 %** |
| launcher 直接启动 → 菜单栏可用 | 68.7 ms（中位） | **60.1 ms**（中位） | −12.5 % |
| launcher 在 bundle 内启动 | 76.2 ms（中位） | **62.3 ms**（中位） | −18.2 % |
| 常驻 footprint（裸目录直跑） | 11.19–11.20 MiB | **10.94–11.02 MiB** | −0.17 至 −0.26 MiB（≈−2 %） |
| 常驻 footprint（bundle 内直跑） | 12.34–12.41 MiB | **11.74–11.88 MiB** | −0.46 至 −0.67 MiB（≈−4 %） |
| 常驻 RSS（裸目录直跑） | 42.84–45.03 MiB | 45.56–47.59 MiB | 噪声内，未下降 |
| capture helper 峰值 | 43.20 MiB（10 ms 采样）/ 50.61 MiB（峰值字段） | 43.16–43.30 / 50.64 MiB | 无回退 |
| pin 常驻 | 19.9–20.0 MiB | 19.70–19.91 MiB | 无变化 |
| OCR helper 峰值 | 107–130 MiB | 111.55–115.77 MiB | 无回退 |

**三个最重要的发现：**

1. **拆分把常驻二进制从 10.95 MiB 打到 0.34 MiB，这是数量级收益。**
   单二进制把 ScreenCaptureKit、Vision、AVFoundation、ImageIO、CoreML 等
   25 个 dylib 写进了常驻进程的 `LC_LOAD_DYLIB`；拆分后 launcher 只剩
   AppKit/Foundation/Carbon/CoreGraphics/QuartzCore 等 9 个。
2. **常驻 footprint 已经贴着 AppKit 地板，靠拆分只能再省 ~0.2–0.6 MiB。**
   裸 ObjC `NSStatusItem` 程序在同一台机器上是 10.81 MiB；新 launcher
   裸目录直跑是 10.94–11.02 MiB，只高 0.13–0.21 MiB。继续往下压需要放弃
   `NSStatusItem`，而不是继续删依赖。
3. **`< 30 ms` 启动目标在本机达不到：AppKit 状态栏的物理地板约 69–75 ms。**
   裸 ObjC 版中位 72.7 ms，新 launcher 反而更快（60.1 ms）。这是
   `NSApplication` + `NSStatusBar` + 菜单/快捷键安装的固定成本，不是
   Rust 或 objc2 的开销。详见 §7。

RSS 没有下降，甚至个别轮次更高。这不是拆分“变胖了”，而是 macOS 的
`ps rss` 把 dyld shared cache 的 clean/shared 页也计入进程，跨进程比较时
噪声可达数 MiB；同一组进程的 `vmmap` 文件映射 resident 总和，新 launcher
反而少了 **68.5 MB**。物理 footprint 才是 Activity Monitor 的 “Memory”，
也是本文的判定口径（详见 §4.3 与 §6）。

## 0.5 M4 合体实测（最新）

五条战线（120 Hz、双二进制瘦身、配置/设置、滚动长截图、图标/DMG/CI）合入
`main` 后，同一台机器、同一套脚本的最终数字：

| 指标 | 数值 | 门禁 |
|---|---:|---|
| 常驻 launcher 二进制（strip） | **0.37 MiB** | < 0.6 MiB ✅ |
| `koma-helper`（strip） | **5.44 MiB** | — |
| `Koma.app` / `.dmg` | **6.4 MiB / 4.0 MB** | — |
| 常驻 agent footprint（裸目录） | **10.81–11.00 MiB** | ≤ 12 MiB ✅ |
| capture helper 带标注峰值 | **27.00–27.66 MiB** | ≤ 96 MiB ✅ |
| 覆盖层可交互（中位） | **171–185 ms** | ≤ 200 ms ✅ |
| pin 稳态 / 出现 | **19.86–21.16 MiB / 65–70 ms** | ≤ 24 MiB ✅ |
| Vision 热调用 / OCR 峰值 | **270–333 ms / 116–130 MiB** | ≤ 3000 ms / ≤ 256 MiB ✅ |
| 滚动长截图 selftest 峰值 | **4.81–4.83 MiB**（260×812 px 逐像素一致） | ≤ 256 MiB ✅ |
| 设置面板峰值 | **31.08–31.22 MiB**（配置往返 PASS） | ≤ 192 MiB ✅ |
| 所有 helper 退出后的 agent | **10.81–10.91 MiB**（−0.09 至 −0.11 MiB） | 增量 ≤ 0.5 MiB ✅ |
| 120 Hz 热路径 | 悬停 0.126 ms / 选区 0.143 ms / 画笔 0.125 ms / 马赛克 0.114 ms；pin 拖拽 0.087 ms / 缩放 0.127 ms | 中位 < 1 ms、P99 < 8.3 ms ✅ |
| 测试 | **134**（115 library + 19 launcher/config） | 全绿 ✅ |

启动仍是 AppKit `NSStatusItem` 的物理地板（60 ms 左右），`< 30 ms` 目标
保持“实测否决”。`Koma.app` 比 M3 大 0.7 MiB，来自 599 KiB 的
`Koma.icns`、两份菜单栏模板和完整 plist；`koma-helper` 增加 0.11 MiB，
来自滚动拼接器、配置/设置面板和 `objc2-*` 最小 feature 的补齐。

## 1. 测量口径

### 1.1 工具与命令

```bash
# 物理 footprint（Activity Monitor 的 Memory；TASK_VM_INFO.phys_footprint）
footprint -p <pid> -f bytes
footprint -p <pid> -f bytes | awk '/phys_footprint:/ {print $2}'

# 峰值：内部 10 ms 采样，比外部 100 ms 轮询多抓到一次 50 MiB 级别的
# 合成瞬时峰值
footprint --pid <pid> --sample 0.01 --sample-duration 3 -f bytes

# 虚拟内存分类
vmmap -summary <pid>
vmmap <pid>                         # 按 region 聚合到文件/segment

# 堆对象
heap <pid>

# 二进制依赖与段大小
otool -L target/release/koma
size -m target/release/koma
otool -l target/release/koma | awk '/segname/{s=$2} /vmsize/{print s,$2}'

# TCC 归属
log show --last 1m --style compact --predicate 'process == "tccd"'
```

### 1.2 “裸目录直跑” vs “bundle 内直跑”

- **裸目录直跑**：`target/release/koma`，无 `Info.plist`、无 bundle。
  用于对比代码本身；拆分前后的同口径数据。
- **bundle 内直跑**：`Koma.app/Contents/MacOS/koma`，有 `Info.plist`、
  `LSUIElement`、bundle identifier。比裸目录高约 0.8–1.2 MiB，因为
  LaunchServices/应用注册会初始化更多状态；基线 bundle 同样付这笔钱。
- **LaunchServices 启动**：`open -a Koma.app`，用户真实路径；启动延迟
  另加 LaunchServices 的调度，本文只报 bundle 内直跑的中位数，避免把
  `open` 的异步返回算进进程启动。

### 1.3 footprint 与 `task_info` 的口径差

launcher 自带的 `phys_footprint`（`task_info(TASK_VM_INFO)`）在同一时刻
比 `footprint(1)` 低约 1.5–2.3 MiB：前者只算 task 自己的 dirty/compressed
账本，后者还归集了部分 graphics/IOSurface 与共享账本。**门禁一律用
`footprint(1)`**；代码里的自测日志只用于趋势，不用于对外的“占用”数字。

## 2. 拆分前：单二进制法医解剖

### 2.1 二进制：13.37 MiB 未 strip / 10.95 MiB strip

```
$ otool -L target/release/koma | tail -n +2 | wc -l
25
```

直接依赖里有：

```
Carbon, ScreenCaptureKit, UniformTypeIdentifiers, CoreMedia, AVFoundation,
Vision, CoreGraphics, CoreFoundation, IOKit, Network, ImageIO, IOSurface,
AppKit, CoreData, CoreText, CoreImage, CloudKit, QuartzCore, CoreVideo,
Metal, Foundation, libSystem, libiconv, libobjc, CoreServices
```

这些不是“代码里有才加载”：`LC_LOAD_DYLIB` 是 dyld 启动时就要解析的。
即使 agent 从不调用 Vision/SCK，dyld 仍会加载 Vision、TextRecognition、
CoreML、MIL、CMCapture、CloudKit、CoreData、Metal 的依赖图，这就是
常驻 RSS 45 MiB 的主要来源，也是二进制 13.37 MiB 的来源。

旧二进制的段：

| 段 | virtual | resident | 说明 |
|---|---:|---:|---|
| `__TEXT` | 6320 KiB | 1440 KiB | 4.5 MB `__text` + 0.74 MB `__const` |
| `__DATA_CONST` | 400 KiB | 400 KiB | 全部 dirty |
| `__DATA` | 48 KiB | 48 KiB | 全部 dirty |
| `__LINKEDIT` | 6960 KiB | 32 KiB | 符号/重定位，strip 后大幅缩小 |
| 合计文件 | 14,016,072 B（13.37 MiB） | | 打包 `strip -x` 后 11,482,944 B（10.95 MiB） |

`heap` 在 agent 里看到 **915 个 ObjC 类、180 个 Swift 类、74 个 C++ 类、
173 个 CFType**，其中 koma 自己只有 `KomaMenuTarget` 一个类；其余都是
AppKit/Foundation/LaunchServices/SkyLight/CoreSVG 等系统框架初始化。

### 2.2 常驻 footprint 的 11.2 MiB 来自哪里

`vmmap -summary`（空闲 agent，裸目录直跑）：

```
Physical footprint:         11.2M
Writable regions: Total=111.8M written=7937K resident=8065K
MALLOC ZONE                         VIRTUAL   RESIDENT      DIRTY  ALLOCATED  FRAG
DefaultMallocZone_0x101418000        36.6M      6272K      6272K      3190K    50%
QuartzCore_0x1014f4000                480K       368K       368K        24K    94%
objc-class_rw_t_0x1014c8000           112K       112K       112K        50K    56%
TOTAL                                37.2M      6752K      6752K      3264K    52%
```

拆开看：

| 类别 | dirty/resident | 来源 |
|---|---:|---|
| Malloc zones | **6.27 MiB** | 27,462 个节点；live 3.19 MiB，碎片 3.08 MiB（50 %） |
| `__DATA_DIRTY` | **1.20 MiB** | 系统 dylib 的延迟绑定/类数据 |
| `__DATA` | 0.71 MiB | 系统 dylib + 自身 48 KiB |
| `__DATA_CONST` | 0.40 MiB | 自身 400 KiB + 系统 |
| `__AUTH` | 0.31 MiB | 系统 |
| page table | 0.59 MiB | 页表 |
| `__TEXT`（自身） | 1.44 MiB resident，clean | 不进 footprint |
| 其他 | ~0.3 MiB | Stack、OS Alloc、IOKit、CoreAnimation… |

`heap` 的 27,462 个节点里，koma 自己的菜单/字符串只占几 KB 量级：

```
9228  non-object                 1302864 B
3252  CFString                    169776 B
1021  Class.methodCache._buckets   225920 B
605   NSMutableDictionary(Storage) 228864 B
131   CFDictionary(Value Storage)  118416 B
291   NSDictionary                 118192 B
...
```

绝大多数是 AppKit/Foundation/LaunchServices 启动时创建的。**结论：11.2 MiB
不是 koma 的 Rust 数据结构，而是 macOS 菜单栏应用的地板。** 这也解释了
为什么拆分后只降到 10.94–11.02 MiB：砍掉的是 NSH 的静态 `__OBJC`/`__DATA` 和
未使用的 Rust 元数据，系统框架的 dirty 账本没有变。

### 2.3 旧单二进制为什么“不用也背着”

- `otool -L` 的 25 个框架是进程启动成本，不是按需成本。
- 旧 agent 的 `vmmap` 里能看到 ScreenCaptureKit、Vision、CoreML、
  TextRecognition、CMCapture、CloudKit、CoreData、Metal 等映射；
  footprint 只算 dirty，所以这些 clean 页不直接进 11.2 MiB，但它们进
  RSS，并且拖慢 dyld/启动。
- 旧二进制 13.37 MiB 中，NSH/SCK/Vision/ImageIO/CoreText 的代码和元数据
  占了大部分；agent 实际只跑 `agent.rs`。

## 3. 拆分设计

### 3.1 两个 Mach-O

```
Koma.app/Contents/MacOS/
├── koma           # 常驻 launcher：NSStatusItem + Carbon 热键 + 进程管理
└── koma-helper    # 按需短命：NSH / SCK / Vision / 标注 / Pin / OCR
```

- `src/main.rs` 只声明 `agent` 模块，不 `use koma::…`。Rust/Cargo 不会把
  未引用的 lib 或依赖链进最终 Mach-O；`otool -L` 只剩 9 个 dylib。
- `src/lib.rs` 只保留 helper 模块；`run()` 在无参数时打印用法并退出，
  **不再回落到 agent**。
- `src/bin/koma-helper.rs` 是 helper 入口，初始化 `env_logger` 后调用
  `koma::run()`。
- `agent.rs` 自己实现 `task_info` footprint 读取，去掉对
  `nsh-platform-macos::perf` 的依赖，也去掉 `env_logger`（见 §3.3）。
- agent 用 `current_exe().parent()/koma-helper` 定位 helper；可用
  `KOMA_HELPER` 覆盖。`koma --capture/--pin/--ocr/--tcc-probe` 会把参数
  转发给 helper 并等待退出，所以旧的 CLI/脚本仍然可用。
- helper 内部 spawn pin/OCR 时仍用 `current_exe()`，因此自然指向
  `koma-helper`，不会递归回 launcher。

### 3.2 依赖裁剪

所有 `objc2-*` 都把 `default-features = false` 打开，再只列出用到的
class/feature。默认 feature 不是“多几个类型”，而是会 `#[link]` 更多
framework（CloudKit/CoreData/Metal/…）。

| crate | 拆分前 | 拆分后 |
|---|---|---|
| `objc2-app-kit` | 默认：所有 AppKit class | NSH 已用的 73 个 class + `NSSavePanel` |
| `objc2-foundation` | 默认：所有 Foundation class | 显式 41 个（`NSArray`、`NSString`、`NSTimer`、`NSGeometry`…） |
| `objc2-core-foundation` | 默认 + 4 个 feature | `CFArray/CFAttributedString/CFCGTypes/CFData/CFDictionary/CFNumber/CFString/CFURL` |
| `objc2-core-graphics` | 默认：全部 | 显式 `CGBitmapContext/CGColor/CGContext/CGDirectDisplay/CGEvent/CGImage/CGPath/CGWindow…` |
| `objc2-quartz-core` | 默认：全部 | `CALayer/CAShapeLayer/CATextLayer/CATransaction/…` |
| `objc2-screen-capture-kit` | 默认：7 个 feature，含 AVFoundation/CoreMedia/UTI | `SCError/SCScreenshotManager/SCShareableContent/SCStream` + 基础 |
| `objc2-core-text` | 默认：全部 | `CTFont/CTLine/CTStringAttributes/CTParagraphStyle` 等 |
| `objc2-image-io` | 默认：全部 | `CGImageSource/CGImageDestination/CGImageProperties` |
| `objc2-vision` | 已是 `default-features=false` | 保持最小集 |
| `env_logger` | launcher + helper 都带 | **launcher 不带**；helper 保留 |

`nsh-base` / `nsh-platform-macos` 本来就是 `default-features = false`，
没有 QuickJS/编辑器/终端/绘图/SVG。

### 3.3 launcher 的 logger：为什么要自己写 50 行

`env_logger 0.11` 会拉入 `env_filter`、`anstream`、`anstyle`、`jiff`（时间）
等。对每 2 秒才输出一行的常驻进程，这是纯负担。launcher 改成：

```rust
pub fn init_logging() {
    let level = match std::env::var("RUST_LOG").ok().as_deref() {
        Some(v) if v.contains("trace") => log::LevelFilter::Trace,
        Some(v) if v.contains("debug") => log::LevelFilter::Debug,
        Some(v) if v.contains("info") => log::LevelFilter::Info,
        Some(v) if v.contains("off") => log::LevelFilter::Off,
        _ => log::LevelFilter::Info,
    };
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(level);
}
```

效果：launcher 未 strip 从 1.85 MiB 降到 **0.48 MiB**，strip 后从
1.19 MiB 降到 **0.34 MiB**。helper 继续用 `env_logger`（它本来就要带
NSH，logger 不是瓶颈）。

### 3.4 release profile

```toml
[profile.release]
lto = "fat"
codegen-units = 1
opt-level = "z"
panic = "abort"
debug = false
strip = "none"        # bundle 脚本用 Xcode strip -x
incremental = false
```

`strip = "none"` 不是忘了 strip：当前工具链的 `rust-objcopy` 加载
`libLLVM.dylib` 失败（SIGABRT），Cargo 的 `strip = "symbols"` 会让构建
报错；`scripts/bundle-app.sh` 在签名前用系统 `strip -x`，效果等价，且
保留 ObjC runtime 需要的动态符号。

profile 变体实测（均 `strip -x`）：

| profile | launcher | helper | 结论 |
|---|---:|---:|---|
| **`z` + fat + abort（采用）** | **356,144 B** | **5,586,080 B** | 最小 |
| `s` + fat + abort | 356,056 B | 7,598,528 B | launcher 持平，helper +36 % |
| `z` + thin + abort | 457,480 B | 14,401,936 B | launcher +28 %，helper +158 % |
| `z` + fat + unwind | 372,920 B | 7,060,416 B | launcher +4.7 %，helper +26 % |

`opt-level = "z"`、fat LTO、`panic = "abort"` 三个都保留：helper 对
size 最敏感，`z/fat/abort` 比任一替代至少小 26 %。

## 4. 实测结果

### 4.1 二进制体积

| 文件 | bytes | MiB |
|---|---:|---:|
| 旧单二进制（未 strip） | 14,016,072 | 13.37 |
| 旧单二进制（strip 后，打包） | 11,482,944 | 10.95 |
| 新 `koma`（未 strip） | 499,064 | 0.48 |
| **新 `koma`（strip 后，打包签名）** | **354,224** | **0.34** |
| 新 `koma-helper`（未 strip） | 11,665,576 | 11.13 |
| **新 `koma-helper`（strip 后，打包签名）** | **5,586,080** | **5.33** |
| `Koma.app`（du） | — | **5.7** |

新 launcher 的直接依赖只剩 9 个：

```
Carbon, libiconv, AppKit, QuartzCore, CoreGraphics,
Foundation, CoreFoundation, libobjc, libSystem
```

### 4.2 启动延迟

从 `exec` 到日志出现 “menu bar item … installed”（菜单、状态项、快捷键
全部安装完成），5 次热启动取中位；冷启动单列：

| 场景 | 旧单二进制 | 新 launcher |
|---|---:|---:|
| 裸目录直跑，热启动中位 | 68.7 ms | **60.1 ms** |
| 裸目录直跑，5 次范围 | 68.0–73.2 ms | 49.9–65.0 ms |
| 裸目录直跑，冷启动 | 511.6 ms | 219.2–406.3 ms |
| bundle 内直跑，热启动中位 | 76.2 ms | **62.3 ms** |
| bundle 内直跑，5 次范围 | 60.8–83.7 ms | 58.8–87.3 ms |
| 裸 ObjC `NSStatusItem` 对照 | 72.7 ms | — |

拆分省掉的是 dyld 解析 16 个额外 framework、以及 6 MB 级 `__TEXT` 的
映射/重定位；剩下的 60 ms 是 AppKit 状态栏初始化的固定成本（§7）。

### 4.3 常驻 footprint 与 RSS

裸目录直跑（无 `Info.plist`）：

| 指标 | 旧单二进制 | 新 launcher |
|---|---:|---:|
| footprint | 11.19–11.20 MiB | **10.94–11.02 MiB** |
| RSS | 42.84–45.03 MiB | 45.56–47.59 MiB |

bundle 内直跑（同一份 `Info.plist`、`LSUIElement`）：

| 指标 | 旧单二进制 | 新 launcher |
|---|---:|---:|
| footprint | 12.34–12.41 MiB | **11.74–11.88 MiB** |
| RSS | 49.84–49.91 MiB | 51.77–51.94 MiB |

**footprint 结论：**裸目录省 0.22 MiB（2.0 %），bundle 内省 0.60 MiB
（4.8 %）。bundle 内省得更多，是因为旧二进制在应用注册后会把更多
SCK/Vision 的 clean 页也带进账本；launcher 已经没有这些映射。

**RSS 为什么没降：**`ps rss` 把 dyld shared cache 中所有已驻留的
clean/shared 页都算进进程。把同一时刻两个进程的 `vmmap` 按文件聚合：

```
旧单二进制文件映射 resident 总和: 1,742,388 KiB
新 launcher 文件映射 resident 总和: 1,673,825 KiB
                                      差 −68.5 MiB
```

新 launcher 实际映射的库页更少，但 `ps` 的数字受系统级 page cache、
采样时机、其他 agent 进程影响，跨进程比较会出现 ±2–3 MiB 的漂移。
因此本文以 `footprint` 为准；RSS 只作为“没有爆炸”的旁证。

**离地板有多近：**

| 进程 | footprint | 说明 |
|---|---:|---|
| 裸 ObjC `NSStatusItem`（51 KiB） | **10.81 MiB** | AppKit 地板 |
| 新 launcher（裸目录） | 10.94–11.02 MiB | 只高 **0.13–0.21 MiB** |
| 新 launcher（bundle） | 11.74–11.88 MiB | bundle 注册成本 |

### 4.4 helper 的峰值与延迟

| 场景 | 旧（M2 基线） | 新（本分支） |
|---|---:|---:|
| capture → overlay 可交互（`--capture --headless`） | 175/182/190 ms | 178–193 ms（受系统负载影响） |
| SCK precapture | 129–140 ms | 132–133 ms |
| capture 峰值（10 ms 内部采样） | 43.20 MiB | 43.16–43.30 MiB |
| capture 峰值（`phys_footprint_peak`） | 50.61 MiB | 50.64 MiB |
| pin 常驻（1980×982） | 19.9–20.0 MiB | 19.70–19.91 MiB |
| pin ready | 78–87 ms | 77 ms |
| OCR Vision 热调用 | 330–390 ms | 344 ms |
| OCR helper 峰值 | 107–130 MiB | 111.55–115.77 MiB |
| helper 退出后 launcher | 11.2–11.4 MiB | 10.84–10.95 MiB |

helper 的代码路径没有改，所以这些数字与 M2 基线一致；拆分只改变“谁背
这些框架”，不改变 capture/pin/OCR 的算法峰值。

### 4.5 TCC：helper 是否归属同一个 bundle

这是拆分最容易被忽略的风险：`Koma.app/Contents/MacOS/koma` 启动
`Koma.app/Contents/MacOS/koma-helper` 时，Screen Recording 授权是否
仍然算在 `com.blueberrycongee.koma` 头上？

用 `open -a Koma.app --args --tcc-probe /tmp/koma-tcc.txt` 让 launcher
在 LaunchServices 下转发给 helper，然后读 `tccd` 日志：

```
AUTHREQ_CTX: service=kTCCServiceScreenCapture, preflight=yes
AUTHREQ_ATTRIBUTION:
  responsible={identifier=com.blueberrycongee.koma,
               responsible_path=/private/tmp/koma-bundle/Koma.app/Contents/MacOS/koma}
  accessing={identifier=koma-helper-<cdhash>,
             binary_path=/private/tmp/koma-bundle/Koma.app/Contents/MacOS/koma-helper}
AUTHREQ_SUBJECT: subject=com.blueberrycongee.koma
```

结论：

- **TCC subject 是 bundle `com.blueberrycongee.koma`，不是 helper 的
  Mach-O 文件名/自动 identifier。** 用户给 `Koma.app` 授予一次屏幕录制，
  helper 就复用同一授权。
- 直接 exec `Koma.app/Contents/MacOS/koma-helper --tcc-probe` 会显示
  `preflight=true`，但那是终端/iTerm 的授权（responsible process 是
  终端）。必须经 LaunchServices 启动才是真实用户路径，见上面的
  `responsible={…Koma.app…/koma}`。
- ad-hoc 签名每次构建 cdhash 都变，TCC 会把每次构建当新 app，需要重新
  授权；Developer ID 签名可保持授权。这是签名策略问题，不是拆分问题。
- helper 的嵌套签名 identifier 是自动生成的 `koma-helper-<hash>`，但
  TCC 仍按 bundle subject 记账；上面的 `AUTHREQ_SUBJECT` 是直接证据。

## 5. capture 峰值解剖：23.4 → 42.1 MiB 是不是双份 33 MiB？

不是。把每一块算清楚：

| 块 | 大小 | 说明 |
|---|---:|---|
| helper 基础（NSH + AppKit + NSH 宿主窗） | ~10.8–11.0 MiB | 启动后、抓屏前 |
| 冻结帧 `CGImage`（3600×2338 BGRA） | 3600×2338×4 = **33.67 MB ≈ 32.1 MiB** | `SCScreenshotManager` 单帧 |
| 基础 + 冻结帧 | **≈ 43.2 MiB** | 10 ms 采样抓到的 43.16–43.20 MiB |
| 选中区域合成位图（1980×982 BGRA） | 1980×982×4 = **7.78 MB ≈ 7.42 MiB** | 只合成选区，不是全屏 |
| `phys_footprint_peak` | **≈ 50.6 MiB** | 43.2 + 7.4，短命瞬时 |

关键点：

- **没有第二份 33 MiB 的全屏拷贝。** overlay 用 `CALayer.contents` 直接
  挂冻结帧；合成只创建选区大小的 bitmap（7.4 MiB），不是全屏
  `NSBitmapImageRep`/`CGContext`。旧 M2 文档里的 23.4 MiB 是“基础+冻结帧
  尚未完全驻留”，42.1 MiB 是“冻结帧完全驻留”，两者差的就是那 32 MiB
  单帧本身，不是 duplicate。
- 峰值时 `ps rss` 可以到 ~146 MB，但其中大部分是 WindowServer/CA 的
  clean/shared 图形页，不进进程的 dirty `phys_footprint`。进程自己的
  dirty 账本是 43–50 MiB。
- **物理底线：**一张全屏冻结帧是必须的（否则 overlay 没有像素），
  选区合成位图是输出必须的。如果选区等于全屏，输出也要一份 32 MiB，
  峰值会到 ~75 MiB；6K（6016×3384）单帧 81.4 MB，基础+帧 ~92 MiB，
  全屏合成 ~173 MiB。当前 96 MiB 门禁对应 3600×2338 + 部分选区，换 6K
  屏要按 `base + 2 × W×H×4` 重算。
- 想再降只能二选一：
  1. **牺牲“所见即所得”**：用户画完选区后再向 SCK 要一次“只抓选区”，
     峰值降到 selection 大小，但多一次 100 ms 级 SCK 往返，且要处理
     overlay 消失/窗口变化；
  2. **放弃 CPU 冻结帧**：让 SCK stream 直接把 IOSurface 交给 CA，进程
     不持有 32 MiB；但裁剪/标注/导出仍要把像素读回 CPU，读回时还是
     一份，复杂度高，收益只在中段。
  当前设计选择“一次冻结、全本地、无网络”，43–50 MiB 的短命峰值是
  这个选择的物理代价，且发生在 helper 里，launcher 不受影响。

## 6. 与 AppKit 地板的对照

同一台机器、同一套 `NSApplication + NSStatusBar + NSMenu + Carbon` 操作：

| 实现 | 二进制 | 启动中位 | footprint | RSS |
|---|---:|---:|---:|---:|
| 裸 ObjC `NSStatusItem`（51 KiB） | 51,328 B | 72.7 ms | 10.81 MiB | 42.66 MiB |
| 旧 koma 单二进制（裸目录） | 10.95 MiB | 68.7 ms | 11.19 MiB | 42.84–45.03 MiB |
| **新 koma launcher（裸目录）** | **0.34 MiB** | **60.1 ms** | **10.94–11.02 MiB** | 45.56–47.59 MiB |

新 launcher 只比裸 ObjC 地板高 **0.13–0.21 MiB** 的 footprint，启动还更快；
多出来的 0.13–0.21 MiB 是 Rust std/objc2 的类元数据、Carbon 热键和 6 个菜单项。
**这就是“常驻菜单栏 + 全局快捷键”的物理极限。** 再往下只能：

- 不做 `NSStatusItem`（改用私有 SkyLight/StatusBar API）——风险高、不可移植；
- 不做 Carbon 热键（改用 `NSEvent` 全局监听）——需要 Accessibility/Input
  Monitoring 权限，体验更差；
- 不要菜单（只留快捷键）——省不了 0.13–0.21 MiB，且失去可发现性。

## 7. 未达成的目标与原因

| 目标 | 结果 | 原因 |
|---|---|---|
| launcher 二进制 < 1 MiB | **0.34 MiB ✅** | 拆分 + feature 裁剪 + 自写 logger + strip |
| launcher 启动 < 30 ms | **60.1 ms ❌** | AppKit 状态栏地板 69–75 ms；30 ms 需要放弃 `NSStatusItem` |
| 常驻 footprint 明显下探 | **−0.17 至 −0.26 MiB（裸）/ −0.46 至 −0.67 MiB（bundle）** | 已贴 AppKit 地板；6.2 MiB malloc 是系统框架初始化 |
| 常驻 RSS 大幅下降 | **未下降（噪声内 +2–3 MiB）** | `ps rss` 计入 shared cache clean 页；`vmmap` 文件 resident 实际 −68.5 MB |
| capture 峰值不增加 | **43.16 / 50.64 MiB，与基线一致 ✅** | 拆分不改 capture 算法 |
| helper TCC 同一 bundle | **✅ `AUTHREQ_SUBJECT=com.blueberrycongee.koma`** | `tccd` 日志直接证据 |

## 8. 复现

```bash
# 1. 构建两个 bins
cargo build --release --bins

# 2. 单元/集成测试（134 个，含 Vision 与滚动拼接）
cargo test

# 3. 打包（strip + 双签名 + 校验）
./scripts/bundle-app.sh /tmp/koma-bundle

# 4. 裸目录门禁（launcher + sibling helper；含 scroll/settings selftest）
./scripts/measure-memory.sh target/release/koma
./scripts/perf-probe.sh target/release/koma

# 5. TCC 归属（LaunchServices 路径）
open -a /tmp/koma-bundle/Koma.app --args --tcc-probe /tmp/koma-tcc.txt
cat /tmp/koma-tcc.txt
log show --last 1m --style compact --predicate 'process == "tccd"' \
  | grep -iE 'koma|ScreenCapture' | tail

# 6. 体积/依赖
ls -l target/release/koma target/release/koma-helper
otool -L target/release/koma
```

`scripts/measure-memory.sh` 的 OCR 段会先做两次冷启动预热：Vision 的
一次性模型编译在慢机器上可能超过 helper 的 30 s wire timeout，第一次
调用会在缓存落盘前被结束；第二次完成编译，第三次才是门禁测量的热调用。

## 9. 后续可做（按收益排序）

1. **把 helper 再拆成 capture / pin / ocr 三个**：pin 进程不再加载
   Vision/SCK，OCR 进程不再加载 NSH；代价是总包体增加，收益是每个
   short-lived 进程的 RSS/footprint 更低。适合下一步做，不属于本次
   “双二进制”范围。
2. **capture 仅在用户画完选区后再抓一次**：峰值从 `base + full frame +
   selection` 降到 `base + selection`，但多一次 SCK 往返；适合大屏/6K。
3. **SCK IOSurface 直通 CA**：省掉冻结帧的 CPU 拷贝，但裁剪/标注仍要
   读回；复杂度高，收益只在中段。
4. **Developer ID 签名**：不是内存优化，但能让 TCC 授权跨构建保留，
   避免每次 ad-hoc 重签都重新授权。
