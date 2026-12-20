# WinPic

WinPic 是一个基于 Rust 的 Windows 原生图片查看器：`winit` 事件循环 + `wgpu`（DirectX 12）画布 + 轻量 `egui` 占位页、悬浮 HUD 与信息面板。设计文档见 [docs/DESIGN.md](docs/DESIGN.md)。

当前进度：**M0 骨架、M1 极速画布、M2 目录预读与动图、M3 悬浮 HUD 与视图变换、M4 Windows 深度集成、M5a 胶片条 / EXIF / 直方图、M5b 结构拆分 / Tile Pyramid / ICC / SVG、M5c 大图解码内存预算与悬停 HUD 收尾已完成**。GitHub Actions 会在推送 `v*` 标签或手动触发时自动测试、构建并发布 Windows 便携版（见[发布（GitHub Actions）](#发布github-actions)）。

## 2026-12-20 修订（悬停 HUD / 边缘导航 / 缓存封顶 / 延迟 egui）

- **悬停式 HUD**：顶部信息胶囊与底部按钮胶囊各自在指针进入窗口顶部 60 pt / 底部 64 pt 热区（或已显示的胶囊本身）时立即出现，移出热区或离开窗口后立即隐藏；不再有 220 ms 淡入 / 1.5 s 自动淡出状态机与计时器，静止时事件循环保持纯 `Wait`。底部胶囊只保留 7 个本地化按钮：适应 (`0`) / 1:1 (`1`) / 顺时针 (`R`) / 逆时针 (`L`) / 播放暂停 (`Space`) / 全屏 (`F11` / `Enter`) / 缩略图 (`T`)；`H`/`V` 翻转、`+`/`-` 缩放等仍通过键盘可用。
- **左右边缘悬停导航**：鼠标进入画布左右边缘中部的胶囊热区且该方向可切换时，显示上一张 / 下一张半透明胶囊；点击胶囊直接切图，不会触发拖拽或双击缩放；到首/末张、无图或信息面板打开时不显示。
- **延迟 egui 首帧 latch**：`RenderContext` 新增 `image_only_presented`，在呈现首图（包括 `Suboptimal` / `Outdated` / `Lost` 路径）后置位；纯函数 `should_present_image_only` 保证“只抢跑一帧”，随后必定进入 `render_egui` 惰性创建 egui 渲染器，修复图片-only 分支反复拦截、导致 HUD / 边缘胶囊 / 信息面板永远不显示的回归。`src/render/context.rs` 新增 1 项对应测试。
- **缓存策略收紧**：解码资源 LRU 的默认容量封顶由 1.5 GiB 降为 **512 MiB**；每次预读窗口变化时立即裁剪窗口外 RGBA 等效 >64 MiB 的大图及其解码耗时记录；wgpu 设备创建改用 `MemoryHints::MemoryUsage`。详见下方“M5c 能力”。
- **验证状态**：上述改动由 `cargo test --offline` 的 **364 项**单元测试覆盖（`cargo fmt --check` 与 `cargo clippy --all-targets -- -D warnings` 通过）；`docs/screenshots` 中的 M3/M4/M5a 截图与下方旧实机验收记录产生于悬停 HUD 改版之前，新的悬停 HUD / 边缘导航 / 缓存裁剪尚未重新做实机截图与完整人工验收。

## M5c 能力

- **按物理内存自适应的解码预算**：不再使用固定的 512 MiB 上限。`src/memory.rs` 在启动时通过 `GlobalMemoryStatusEx` 读取一次物理内存，取 `min(总内存, 2 × 可用内存) / 8`，限制在 **512 MiB – 2 GiB** 之间作为单缓冲区解码预算（解码器原生输出缓冲与最终 RGBA8 缓冲都受它约束）；`image` 的 `Limits::max_alloc`、解码前的尺寸检查、SVG 光栅化与 `DecodeError::Alloc.limit_bytes` 全部改用该运行时预算。16 GiB 内存、8 GiB 可用及以上的机器得到 2 GiB 上限；8 GiB 内存、6 GiB 可用得到 1 GiB；内存很小或无法查询时退回 512 MiB。
- **缓存容量与解码线程跟随内存**：解码资源池的 LRU 默认容量 = `min(2 × 解码预算, 可用内存的一半, 512 MiB)`，且不低于 `min(解码预算, 512 MiB)`；由于解码预算下限就是 512 MiB，**默认值恒为 512 MiB**（可用 `config.toml` 的 `cache_limit_mb` 覆盖，`prefetch_radius` 覆盖预读半径）。每次预读窗口变化（`set_window_extent`）都会立即裁剪窗口外 RGBA 等效 >64 MiB 的大图并清除其解码耗时记录，窗口内图片仍按普通 LRU 管理。解码 worker 默认取 `min(核数-1, 4)`（至少 2），并从可用内存中先扣除缓存预留，再按每线程 `2 × 解码预算`（解码器原生缓冲 + 最终缓冲的瞬态峰值）计算可负担线程数，限制在 `1..=该默认值`（内存未知或可用内存未上报时直接使用默认值）；同时按当前图估算尺寸限制在途解码总字节（默认 1 GiB），超大图一次只解一张。不透明图片在 CPU 缓存中以 RGB8（3 B/px）保留、仅逐 tile 展开为 RGBA8 上传；静态图 GPU 上传完成后若 RGBA 等效 >256 MiB 则释放 CPU 副本（复制/壁纸/直方图按需从磁盘重解）。信息面板的缓存行显示当前 LRU 容量；wgpu 设备以 `MemoryHints::MemoryUsage` 创建。
- **错误文案说明“17 MB 文件为何要 517 MiB”**：`DecodeError::Alloc` 现在写明是**解码后 RGBA8 内存**（并给出 MiB 近似），同时指出压缩文件可以小得多，例如 `image 14256x9504 needs 541956096 bytes (516.8 MiB) of RGBA8 memory to decode; the compressed file can be much smaller. This exceeds the current decode memory budget of ...`。用户反馈的 14256×9504 JPEG 文件仅约 17 MB，但解码为 RGBA8 需要 `14256 × 9504 × 4 = 541,956,096` 字节（约 516.8 MiB），旧固定上限必然拒绝；在本机（64 GiB 内存）新预算为 2 GiB，可直接打开。
- **缩略图使用 JPEG 降采样解码**：胶片条缩略图改用 `zune-jpeg` 的 reduced-IDCT（`decode_thumbnail_file`）：按目标最长边（128 px）选择最小的 1/8 步进缩放（1/8、1/4、3/8、1/2、5/8、3/4、7/8），在解码阶段直接输出小尺寸 RGB，再按 EXIF 方向旋转并应用 ICC 转换。14256×9504 的缩略图从约 517 MiB 全解码降为约 6 MiB（1/8 缩放，1782×1188 RGB），在低内存机器上也不会因全解码失败；非 JPEG、小图、无损 JPEG 与无法降采样的情况回退到原有全解码路径。
- **M5c 已知限制**：预算在进程启动时计算一次并缓存，运行期间不随可用内存变化；低于 512 MiB 预算下限的机器（或 8 GiB 内存但可用不足 4 GiB）仍可能打不开 516.8 MiB 的单张图；缓存默认容量为 512 MiB，RGBA 等效超过 512 MiB 的图片（如 14256×9504，约 516.8 MiB）解码上屏后不会留在 LRU，切回时需重新解码；窗口外 RGBA 等效 >64 MiB 的大图会在预读窗口变化时立即裁剪；缩略图降采样仅针对 JPEG，PNG/WebP/GIF/BMP/SVG 缩略图仍走全解码；1:1 显示仍需要完整 RGBA8 帧（受预算约束）。

## M5b 能力

- **结构拆分**：`src/app.rs`（约 3500 行）拆为 `src/app/mod.rs`（状态、类型、事件循环、窗口与渲染）与三个子模块：`directory.rs`（打开文件/目录、扫描/重扫、导航、播放步进、资源应用）、`actions.rs`（剪贴板、删除、壁纸、定位、置顶、信息面板/胶片条开关、右键菜单、文件关联、配置文件）、`overlays.rs`（HUD/胶片条/信息面板/Toast 组装、缩略图纹理同步与淘汰、EXIF/直方图请求）。行为不变，M1–M5a 全部测试与实机验证通过。
- **Tile Pyramid 分块渲染**：任一边超过 2048 px 的图片按 2048×2048 切片上传（`TILE_SIZE = 2048`，普通图片仍是单纹理单次绘制）；每块有独立纹理、mip 链、bind group 与 uniform，并带 1 px 重叠 apron（相邻像素进入边框参与过滤/mip，消除跨块接缝）。shader 增加 `source_size / tile_origin / tile_size / tile_texels / texel_scale / apron`，按源坐标裁剪到所属 tile 的核心区域，因此旋转/翻转/1:1 `textureLoad`/mip 采样在所有分块上保持与单纹理一致；`draw` 只提交与视口相交的 tile（旋转/翻转后的四角包围盒判定），平移/缩放不重传，`update_uniforms` 同样跳过不可见 tile。动画帧更新按 tile 原地重传。分块图的 mip 链用单个 command encoder 一次提交（trace 输出 copy/write/mip 分段耗时）；首帧先 presents 降采样预览、其余 tile 按 ~6 ms/帧预算在后续帧补传（可见 tile 优先）。冷启动时 egui 渲染器延迟到首张图片呈现之后创建。
- **相机最小缩放适配**：`Camera2D::min_zoom()` 取 `min(1%, fit_zoom)`，超长图（如 1,000,000 px 宽，Fit ≈ 0.1%）可以完整 Fit，而不是被钳在 1%；普通图片仍保持 1%–6400%。
- **ICC 色彩管理**：解码器从 PNG `iCCP`、JPEG `APP2 ICC_PROFILE`、WebP `ICCP`、GIF 应用扩展读取原始 ICC Profile（`image` crate 的 `icc_profile`），由纯 Rust 的 `qcms 0.3.0` 在解码后、进入缓存前把非 sRGB 配置转换到 sRGB（直通 Alpha 保留，不透明度标志不变）；无配置或 sRGB 配置不改动像素；解析失败/不支持的配置保持原始像素并写 trace。`config.toml` 新增 `color_management = true|false`（默认 `true`），设为 `false` 时显示原始像素值。直方图、缩略图、剪贴板、壁纸都基于转换后的 sRGB 像素。
- **SVG 支持（M5b 新增格式）**：按内容嗅探（跳过 BOM/XML 声明/注释/DOCTYPE 后根元素为 `<svg`），由纯 Rust 的 `resvg 0.51`（`usvg` + `tiny-skia`）在解码时按固有尺寸光栅化为直通 Alpha 的 RGBA8：最长边不足 1024 px 放大到 1024，超过 8192 则缩到 8192，并受 32768 px 单边上限与运行时解码预算约束；文本使用系统字体，相对路径的 `<image href>` 以 SVG 所在目录解析（`decode_file`/`decode_asset_file`），内存字节（`decode_bytes`）不解析外部资源。SVG 与普通图片共用缓存、胶片条、EXIF（无）、直方图、ICC 与分块渲染路径；坏 SVG 显示错误占位页。目录扫描、文件关联、打开对话框与占位页文案均已加入 `svg`。
- **M5a 审查修正（P2/P3）**：① 胶片条滚动后可见范围变化时立即同步缩略图请求并请求重绘（不等下一次输入）；② GPU 缩略图纹理上限 256 张（LRU，保护当前项 ±12 与胶片条可见范围，超出时释放最旧纹理并置空，CPU 缩略图缓存保留以便重新上传；`evict_thumb_indices` 为纯函数并有 3 项测试）；③ EXIF 先用共享零占用读取器嗅探前 16 字节，GIF/BMP 直接返回空摘要；ASCII 字段统一裁剪空白与 NUL；曝光时间拒绝 0、负数与非有限值；④ 壁纸 A/B 文件跨进程初值改为比较修改时间：都存在选较旧者、只存在一个选缺失槽位、都不存在选 0（`wallpaper_start_slot` 有测试），避免新进程覆盖上一进程刚设置的壁纸路径。
- **M5b 审查修正**：① 单帧 GIF / 单帧动画 WebP 在提前返回 `ImageAsset::Static` 之前应用 ICC 转换（此前会跳过色彩管理）；② `looks_like_srgb` 的 `mluc` 标签改为带长度校验的 `decode_mluc`（记录头/偏移/长度均检查，4–7 字节的畸形标签不再 panic，新增截断与越界测试）；③ SVG 的系统字体库改为进程级 `OnceLock<FontdbResolver>` 复用，避免每次解码（含缩略图线程）重复扫描 `C:\Windows\Fonts`；④ 分块渲染的 `update_uniforms` 只更新与视口相交的 tile（与 `draw` 使用同一剔除谓词），超大图高倍率下减少无用 uniform 写入；⑤ SVG 尺寸校验的错误不再误标为 PNG（`validate_dimensions` 的格式改为可选）；⑥ 清理 `overlays.rs` 重复的文档注释；⑦ 占位页（拖放/扫描/空目录/坏图）不再用 `CentralPanel`，改为 `Order::Background` + `interactable(false)` 的 `egui::Area`（新模块 `src/ui/placeholder.rs`），根 `Ui` 的可用矩形不再被吃空，`is_pointer_over_egui()` 恢复为只在 HUD/胶片条/信息面板/Toast 上为真，占位页与坏图页上的右键菜单、鼠标侧键 Back/Forward 恢复透传。
- **格式扩展评估**：AVIF 与 JPEG XL 本轮未引入。`image` 的 `avif` 特性只提供 `ravif` 编码，解码需 `dav1d`/`libavif` 的 C 工具链（本机无 nasm/cmake 保证，且会引入非 Rust 构建依赖）；`jpegxl-rs` 为 GPL-3.0-or-later 且需构建 C++ libjxl；纯 Rust 的 `jxl-oxide`（MIT/Apache）与 `rav1d` 虽可行，但依赖树与二进制体积显著增加，留待后续专项评估。SVG 采用 `resvg`，已在进程内实现并验证；未引入任何 COM/WIC 磁盘路径。


## M5a 能力

- **缩略图胶片条**：`T` 键、HUD 的 `T` 按钮或右键菜单“缩略图胶片条 (T)”开关底部居中的横向胶片条；每个目录条目一格（当前项高亮描边、悬停高亮与文件名提示、未生成时占位、坏图显示 `!`）。缩略图由独立的后台线程 `winpic-thumbs` 按优先级（当前 → 左右邻 → 胶片条可见范围）解码并缩放（JPEG 走 reduced-IDCT 降采样、其余格式全解码后 Lanczos3 缩放，最长边 128 px、不放大），以 RGBA 字节计费的 64 MiB LRU 缓存 + 失败负缓存；仅解码首帧、不调用 Shell/COM 缩略图 Handler，主线程只做纹理上传。
- **胶片条交互**：鼠标滚轮在胶片条上横向滚动（不缩放/不切图/不穿透到画布），当前图片变化时自动居中（用户手动滚动后保持位置，直到当前项再次变化）；点击缩略图跳转（重置自动跳过计数，标题/索引同步）；胶片条上的左键、右键、侧键、滚轮均不穿透到画布。`T` 关闭时释放 GPU 纹理、清空预取窗口，缓存保留以便瞬时重开。
- **EXIF 信息行**：信息面板在基础信息后追加相机（Make + Model）、镜头、快门（`1/N s` 或 `x.x s`）、光圈（`f/x.x`）、ISO、焦距（`N mm`）、拍摄时间（有则显示）；由 `kamadak-exif` 在后台线程读取，无 EXIF 或读取失败不显示任何 EXIF 行。EXIF 标签为 SHORT/LONG 成对整数时同样可解析（兼容 Pillow 写出的夹具）。
- **直方图**：信息面板底部绘制 RGB + 亮度（Rec.601，`(299R+587G+114B+500)/1000` 取整）四条曲线，四通道共用同一峰值比例；`alpha == 0` 的像素跳过；空图显示占位横线。与 EXIF 一样在后台线程按 `(路径, 帧)` 计算并带序号丢弃过期结果，大图打开面板不阻塞 UI；动画播放期间保持上一帧直方图，暂停/逐帧后更新。
- **信息面板布局**：信息行 + EXIF 行 + 直方图组成的单张卡片（`Area` 自动约束在屏幕内），窄窗口自动收窄并换行；打开面板时清空旧缓存并重新请求，切换图片后旧结果因路径不匹配被忽略。
- **M4 审查修正**：单实例互斥体/管道名带当前登录会话 ID（`LocalWinPic.SingleInstance.s<session>`），跨会话不再互相干扰；`ShellExecuteW` 返回值按 `SE_ERR_*` 语义映射（不再当作 Win32 错误码）；`DecodedImage` 记录 `opaque`，不透明图上传/更新走零拷贝快路径，半透明图仍预乘 Alpha；壁纸临时文件改为 `%TEMP%\WinPic\wallpaper-0.png` / `wallpaper-1.png` 交替写入，避免 Windows 缓存旧图；信息面板文件大小刷新改用 `paths_equal` 比较路径。

## M4 能力

- **TOML 配置**：启动时读取 `%APPDATA%\WinPic\config.toml`（缺失时使用默认值，首次“打开配置文件”时按带注释的模板创建）。支持 `language = auto|zh|en`、`theme = auto|dark|light`、`single_instance = true|false`（默认 `false`，多开）、`wheel = zoom|navigate`、`color_management = true|false`（M5b，默认 `true`）。优先级为环境变量（`WINPIC_LANG` / `WINPIC_THEME`）> 配置文件 > 系统；未知键、未知节、畸形行或非法值只影响对应项并写入 trace，其余设置照常生效。
- **单实例模式（可选）**：`single_instance = true` 时用 `Local\WinPic.SingleInstance` 命名互斥体保证唯一实例，命名管道 `\\.\pipe\WinPic.SingleInstance` 转发第二个进程的文件/文件夹参数（空参数则激活已有窗口并取消最小化），转发成功后第二进程退出；`WINPIC_TRACE` 记录收到的路径与转发结果。默认关闭以保持多开。
- **文件关联（仅 HKCU）**：右键菜单可注册/移除 `WinPic.Image`（`.jpg .jpeg .png .webp .gif .bmp .svg`），写入 `HKCU\Software\Classes\WinPic.Image`、`Applications\win_picture.exe`、各扩展名 `OpenWithProgids`（REG_NONE，不抢默认值）、`HKCU\Software\WinPic\Capabilities` 与 `RegisteredApplications`，然后打开 Windows“默认应用”设置页让用户选择；**不注册缩略图/预览 Handler、不写 COM/ShellEx、不改扩展名默认值**。移除只删 WinPic 自己的键与值并刷新 Shell 关联缓存；另有 `--register-association` / `--unregister-association` 命令行开关供脚本与排障使用。
- **回收站删除**：`Delete` 键或右键菜单“移入回收站”通过 `IFileOperation`（`FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI | FOFX_RECYCLEONDELETE`）删除当前文件，成功后自动切到下一张（或上一张/空页）并移除列表项；文件被其他程序占用时提示“文件被其他程序占用，无法移入回收站；请关闭占用它的程序后按 Delete 重试”，菜单项同时变为“重试移入回收站”。**不使用永久删除**，始终可回收。
- **剪贴板**：`Ctrl+C` 复制**当前画面**——把 R/L/H/V 视图变换烘焙到源分辨率像素（不含缩放/平移/窗口尺寸），以 `CF_DIBV5`（32 位 BGRA + sRGB + Alpha 掩码）和 `CF_DIB` 回退同时写入；`Ctrl+Shift+C` 以 `CF_HDROP` 复制当前文件路径（资源管理器可直接粘贴文件）。
- **桌面壁纸**：右键“设为桌面壁纸”把当前画面设为壁纸。未变换且源为 BMP/JPEG/PNG 时直接把原路径交给 Windows；旋转/翻转或 GIF/WebP 源则把当前帧按视图变换烘焙后渲染到 `%TEMP%\WinPic\wallpaper-0.png` / `wallpaper-1.png`（交替写入，避免系统缓存旧图）再设置（`IDesktopWallpaper`，失败回退 `SystemParametersInfoW(SPI_SETDESKWALLPAPER)`）。
- **原生右键菜单与文件对话框**：画布右键弹出 Win32 菜单（打开文件…、在资源管理器中定位、复制图片、复制文件路径、设为桌面壁纸、移入回收站/重试、旋转/翻转、窗口置顶（勾选）、图片信息、缩略图胶片条（勾选，M5a）、注册/移除文件关联、打开配置文件）；`Ctrl+O` 打开 `IFileOpenDialog` 图片选择框（初始目录为当前图片所在目录，带图片/全部文件过滤器）。
- **置顶与信息面板**：菜单“窗口置顶”用 `SetWindowLevel(AlwaysOnTop/Normal)` 切换；`I` 键或菜单“图片信息”打开右上角信息面板（文件名、路径、格式、图像尺寸、播放状态/帧、显示尺寸、缩放、视图变换、目录位置、文件大小、解码缓存占用；M5a 追加 EXIF 行与直方图），`Esc` 先关闭面板；面板在窄窗口下自动收窄并换行。
- **Toast 反馈**：操作结果显示在底部 HUD 上方的半透明卡片（成功/信息/错误三种色调），2.4 s 后 220 ms 淡出并自动消失；最多同时 3 条。Toast 不获取键盘焦点、不拦截点击/滚轮；淡出结束事件循环回到纯 `Wait`（空闲 CPU 仍为 0）。
- **M4 画质修正**：上传纹理前对 RGBA 做**预乘 Alpha**（`premultiply_rgba`），棋盘格合成改为 `rgb + checker * (1 - a)`，消除半透明边缘的亮边/暗边；`DecodedImage::new` 扫描 alpha 标记 `opaque`，不透明图片保持原字节并走零拷贝上传/更新快路径。
- **M3 审查修正**：路径比较统一为 `paths_equal`（大小写/分隔符等价）；HUD 顶栏按宽度三级降级并裁剪；到期事件不再向事件循环传过期 deadline；`camera.rs` 清理过时 `allow(dead_code)`。

## M3 能力

- **非破坏性视图变换**：`R` / `L` 顺时针 / 逆时针旋转 90°，`H` / `V` 水平 / 垂直翻转；只改变视图变换（`ViewTransform` + shader uniform），不改写源文件、不产生 CPU 像素拷贝。变换后 Fit 模式自动按新显示尺寸重新适配，手动缩放时保持缩放与中心对应的画面位置；1:1 仍为严格的 1 图片像素 = 1 物理屏幕像素，旋转后像素对齐与采样路径（`textureLoad` / 最近邻 / mip）照常生效。
- **悬停式悬浮 HUD**：顶部信息胶囊显示文件名、显示分辨率（有旋转/翻转时为 `源宽×源高 → 显示宽×高`）、缩放百分比、`i / n`、动图帧指示与当前变换标记（`R90°` / `R180°` / `R270°` / `H-Flip`）；底部按钮胶囊提供 7 个本地化按钮：适应 (`Fit`)、1:1、顺时针 (`CW`)、逆时针 (`CCW`)、播放/暂停、全屏、缩略图 (`Strip`)，悬停时显示带快捷键的提示。两个胶囊各自独立：指针进入窗口顶部 60 pt / 底部 64 pt 热区（或已显示的胶囊本身）时立即出现，移出热区或窗口后立即隐藏；不使用淡入淡出计时器，静止时事件循环保持纯 `Wait`（空闲 CPU 为 0）。顶部栏按宽度三级降级（完整 `源→显示` 分辨率 + 带“帧”前缀的帧计数 → 仅显示尺寸 + 帧前缀 → 仅显示尺寸 + 无帧前缀），仍放不下时省略文件名并把内容裁剪在胶囊内；HUD 由 egui 在画布之上绘制（同一 render pass，先图后 UI）。
- **边缘悬停导航**：鼠标进入画布左 / 右边缘中部的胶囊热区（10 pt 内缩、52×168 pt、外扩 16 pt 触发显示）且该方向可导航时，显示上一张 / 下一张半透明箭头胶囊；点击胶囊直接切图，不触发画布拖拽或双击缩放。首/末张不显示对应胶囊，信息面板打开或无图时不显示。
- **HUD 不穿透**：顶部 / 底部胶囊区域上的点击与滚轮不会落到画布（不会误触拖拽、缩放或双击）；HUD 按钮使用不带焦点的 `Sense::CLICK` 自绘控件，点击后全局快捷键继续有效。
- **全屏**：`F11` / `Enter` 切换无边框全屏（当前显示器），`Esc` 先退出全屏、再按一次才关闭窗口；HUD 的全屏按钮同步切换。
- **主题与语言**：跟随系统深浅色自动切换 HUD 配色；界面文案跟随系统语言（中文 / English），可用 `WINPIC_LANG=zh|en` 强制语言、`WINPIC_THEME=dark|light` 强制主题，便于验证与固定外观。

## M2 能力

- **目录浏览**：命令行/拖放传入文件夹即可打开；传入单个文件时先立即显示该文件，同时后台扫描父目录并挂载同目录图片。目录内只列出受支持的扩展名（jpg/jpeg/png/webp/gif/bmp/svg，大小写不敏感），使用 Windows `StrCmpLogicalW` 自然排序（`img2` 在 `img10` 之前，与资源管理器一致）。
- **异步扫描**：扫描与目录监听都在后台线程完成，不阻塞窗口与首图显示。
- **有界解码池与预读**：1–4 个解码 worker（默认 `min(核数-1, 4)` 且至少 2，M5c 起再按可用内存限制，见上），普通图片按 `N, N+1, N-1, N+2, N-2`（预读半径 2）预读；按当前图尺寸动态收窄——大图（>64 MiB）±1、超大图（>256 MiB）只预读上次翻图方向的 1 张。解码结果按 RGBA 字节数进入 LRU 缓存（默认容量封顶 512 MiB，见 M5c）；预读窗口变化时，窗口外 RGBA 等效 >64 MiB 的大图会立即被裁剪，回到该图时需重新解码。切到已预读的图片直接命中缓存，不重新解码，且日志报告其真实解码耗时；解码失败按路径做负缓存，避免反复重试。快速连按方向键时，120 ms 窗口内的中间图只移动索引/标题、不启动全尺寸解码，停下后才解码目标图与邻居。
- **切图与容错**：`←`/`→`、`A`/`D`、鼠标侧键、`Home`/`End` 切换；打开文件夹时若开头若干文件损坏，自动跳过直到找到第一张可解码的图片；坏图显示错误占位页，其余导航不受影响。窗口标题显示 `文件名 (i/n)`。
- **动图播放**：GIF 与动态 WebP 解码全部帧（完整合成到画布、RGBA8、WebP 逐帧应用 EXIF 方向），按帧延迟自动播放；`Space` 暂停/继续，`.` / `,` 暂停并逐帧前进/后退（循环回绕）；有限循环播放完停在最后一帧。零延迟帧按 100 ms 显示。GIF 读取 `NETSCAPE2.0`/`ANIMEXTS1.0` 循环次数；**没有循环扩展或扩展畸形（块头 / 标识不符）的 GIF 只播放一次**，与常见查看器一致；WebP 的“总播放次数”换算为“首次之后的额外轮数”。
- **低功耗动画时钟**：动画播放使用 `ControlFlow::WaitUntil(下一帧时间)`，每帧只唤醒一次；静止图片、暂停的动图、最小化/被遮挡的窗口使用纯 `Wait`（无定时唤醒、空闲 CPU 为 0）。窗口恢复可见时从当前帧重新计时，不补帧、不跳帧。
- **目录监听刷新**：使用 `notify` 监听当前目录，150 ms 去抖后后台重扫；当前文件仍存在时保持正在显示的文件（只更新索引与标题，不重启动画），当前文件被删除/重命名时切到相邻位置，目录变空时显示空目录占位页。
- **拖放**：拖入图片文件打开该文件并挂载父目录；拖入文件夹打开该目录。
- **上限与保护**：单个源文件读取上限 512 MiB（元数据预检 + 实际读取封顶，超限报 `FileTooLarge`）；单张图片单边 ≤ 32768 px、单缓冲区解码预算按物理内存动态取 512 MiB–2 GiB（M5c，旧版固定 512 MiB）；动画最多 600 帧且所有帧 RGBA 合计 ≤ 256 MiB，超限在收集过程中即报错，不会先全量展开。

## M1 能力

- **零占用文件读取**：Windows 下以 `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE` 打开文件，一次读入 `Vec<u8>` 后立即关闭句柄；解码只面对内存切片，不使用 `mmap`、不长期持有文件句柄、不调用 Shell/COM 解码器。
- **基础解码**：JPEG / PNG / WebP / GIF / BMP（M5b 追加 SVG），按文件内容嗅探格式；首批只解码静态首帧（动图帧调度在 M2）；使用 `image` 内置 EXIF Orientation 自动纠正 1–8 方向。
- **首图抢跑**：启动参数或拖放文件时，仅向后台线程派发单张目标图解码；结果通过 `EventLoopProxy<AppEvent>` 唤醒主循环，携带递增 `GenerationId`，过期结果直接丢弃。主线程不做图片读盘或解码。
- **2D 视口相机**：Fit 与严格 1:1（1 图片像素 = 1 物理屏幕像素，与 Windows 125%/150% 缩放无关）；滚轮以鼠标为锚点缩放（1%–6400%）；左键拖拽平移；双击 / `0` / `1` 以 120ms 指数缓动在 Fit 与 1:1 之间切换；窗口缩放时 Fit 模式自动重新适配。
- **WGSL 图像管线**：全屏三角形采样，透明像素下方程序化绘制固定 8 物理像素的棋盘格；缩小时使用完整 mip 链 + 三线性采样；放大到 ≥200% 切换最近邻；恰好 1:1 时用 `textureLoad` 按物理像素取纹素，避免任何插值发虚；图片与 egui 在同一个 render pass 内先图后 UI。
- **超限保护**：请求适配器最大 2D 纹理尺寸（本机为 16384）；M5b 起超过该上限或任一边超过 2048 px 的图片按 Tile Pyramid 分块上传，不再被拒绝。
- **事件驱动循环**：静止时不请求重绘；实测图片显示后空闲 4 秒 CPU 时间为 0 ms。

## 构建与运行

环境：Rust 1.99（edition 2024）、Windows 10/11、支持 DirectX 12 的显卡；使用 MSVC 工具链。

```powershell
cargo build --release --offline
.\target\release\win_picture.exe .\path\to\image.jpg
```

也可以直接 `cargo run --release -- .\path\to\image.jpg`。不带参数启动时显示拖放占位页；窗口打开后也可把图片文件拖入窗口。

打开文件夹：`cargo run --release -- .\path\to\folder`，或在已打开的窗口中把文件夹拖入窗口。

### 发布（GitHub Actions）

推送 `v*` 标签即可自动创建 GitHub Release；也可在 Actions 页面手动运行 `Release` 工作流（`workflow_dispatch`，默认按 `Cargo.toml` 的版本生成 `v<version>` 标签，或通过 `tag` 输入指定标签）：

```powershell
git tag v1.0.1
git push origin v1.0.1
```

- `.github/workflows/release.yml`（`windows-latest`，`permissions: contents: write`）依次执行：检出代码（`fetch-depth: 0`，按分支/标签引用拉取完整历史，避免依赖远端按裸 SHA 取对象）→ 删除本地 `.cargo/config.toml` 的 rsproxy 镜像配置（CI 改用 crates.io）→ 安装 stable 工具链 → 缓存 cargo → `cargo fmt --all -- --check` → `cargo test --locked` → `cargo build --release --locked` → 打包与校验和 → 通过 `softprops/action-gh-release@v3` 创建或更新 Release（自动生成 release notes）。
- Release 资产：`win_picture-<tag>-windows-x64.zip`（含 `win_picture.exe` 与 `README.md`）、`win_picture-<tag>-windows-x64.zip.sha256`（同时记录 zip 与 exe 的 SHA256）、单独的 `win_picture.exe`。
- `.github/workflows/ci.yml` 在 push / pull request / 手动触发时于 `windows-latest` 运行 `cargo fmt --all -- --check`、`cargo clippy --locked --all-targets -- -D warnings`、`cargo test --locked`，同样在 CI 中移除 rsproxy 镜像配置。本地开发可继续保留 `.cargo/config.toml`；依赖版本由已提交的 `Cargo.lock` 与 `--locked` 固定。

## M1 操作

| 操作 | 行为 |
| :--- | :--- |
| 鼠标滚轮 | 以光标为锚点缩放（1%–6400%） |
| 左键拖拽 | 平移；到图片边界后不露背景 |
| 双击画布 | Fit ↔ 1:1 平滑切换 |
| `0` | 动画切换到 Fit |
| `1` | 动画切换到 1:1（以视口中心为锚点） |
| `+` / `=`、`-` | 以视口中心步进放大/缩小（每步 1.25×） |
| `Esc` | 全屏时先退出全屏；非全屏时关闭窗口 |

## M2 操作

| 操作 | 行为 |
| :--- | :--- |
| `←` / `→`、`A` / `D` | 上一张 / 下一张（到两端停止，不循环） |
| 鼠标侧键 Back / Forward | 上一张 / 下一张 |
| `Home` / `End` | 第一张 / 最后一张 |
| `Space` | 暂停 / 继续当前动图（静态图片无效果；有限循环播完后按 Space 从头重播） |
| `.` / `,` | 暂停并逐帧前进 / 后退（首尾循环） |
| 拖入文件夹 / 图片 | 打开该目录 / 打开该文件并挂载父目录 |

以上快捷键在按住 `Ctrl`/`Alt`/`Win` 时不触发，避免抢占系统组合键。

## M3 操作

| 操作 | 行为 |
| :--- | :--- |
| `R` / `L` | 顺时针 / 逆时针旋转 90°（仅视图，不改文件） |
| `H` / `V` | 水平 / 垂直翻转（仅视图，不改文件） |
| `F11` / `Enter` | 切换无边框全屏 |
| `Esc` | 先退出全屏；不在全屏时关闭窗口 |
| 底部 HUD 按钮（悬停显示） | 适应 / 1:1 / 顺时针 / 逆时针 / 播放暂停 / 全屏 / 缩略图（7 个本地化按钮；英文为 Fit / 1:1 / CW / CCW / Play·Pause / Fullscreen / Strip） |
| 鼠标移到顶部 / 底部热区 | 显示对应的顶部信息胶囊 / 底部按钮胶囊；移出热区或窗口立即隐藏（无淡入淡出计时器） |
| 鼠标移到窗口左 / 右边缘中部 | 该方向可切换时显示上一张 / 下一张边缘胶囊；点击直接切图，不触发拖拽或双击 |

## M4 操作

| 操作 | 行为 |
| :--- | :--- |
| `Ctrl+O` | 打开图片选择框（初始目录为当前图片所在目录） |
| `Ctrl+C` | 复制当前画面（R/L/H/V 变换已烘焙，源分辨率，不含缩放/平移） |
| `Ctrl+Shift+C` | 复制当前文件路径（CF_HDROP） |
| `Delete` | 把当前文件移入回收站，成功后自动切到下一张；占用冲突时提示并可重试 |
| `I` | 打开/关闭图片信息面板；面板打开时 `Esc` 先关闭面板 |
| 右键画布 | 原生上下文菜单：打开文件、定位、复制图片/路径、设为壁纸、删除/重试、旋转/翻转、置顶、信息、文件关联、打开配置 |
| 右键菜单 → 窗口置顶 | 切换 `AlwaysOnTop`（菜单项带勾选状态） |

## M5a 操作

| 操作 | 行为 |
| :--- | :--- |
| `T` | 打开/关闭缩略图胶片条（HUD 的 `T` 按钮与右键菜单同效） |
| 胶片条上滚轮 | 横向滚动缩略图（上滚 = 更早的图片）；不缩放、不切图 |
| 点击缩略图 | 跳转到该图片 |
| `I` 打开信息面板 | 追加 EXIF 行与 RGB/亮度直方图（后台计算） |

## M4 配置与集成说明

- **配置文件**：`%APPDATA%\WinPic\config.toml`（`APPDATA` 为空时回退 `%USERPROFILE%\AppData\Roaming\WinPic\config.toml`）。模板与键含义见 `src/config.rs::to_toml`；严格解析 `parse_strict` 可无损往返模板。
- **优先级**：`WINPIC_LANG=zh|en` / `WINPIC_THEME=dark|light` 覆盖配置文件，配置文件覆盖系统检测（`GetUserDefaultLocaleName` / 注册表 `AppsUseLightTheme`）。
- **滚轮模式**：默认 `wheel = "zoom"` 保持 M1 行为；`wheel = "navigate"` 时画布上滚轮每格切换上一张/下一张，HUD 胶囊上的滚轮仍不穿透。
- **单实例**：默认关闭（多开）。开启后第二个进程把参数经命名管道转发给第一个进程后退出；无参数启动则激活已有窗口。互斥体名为 `Local\WinPic.SingleInstance`，管道名为 `\\.\pipe\WinPic.SingleInstance.s<登录会话 ID>`，不同登录会话互不干扰。
- **剪贴板约定**：复制的是**当前视图旋转/翻转后的像素**，源分辨率、不带缩放/平移；动图复制当前帧。DIB 为 32 位 BGRA、自下而上、`CF_DIBV5` 带 Alpha 掩码与 sRGB，另附 `CF_DIB` 兼容回退。
- **回收站**：始终使用 `IFileOperation` + `FOF_ALLOWUNDO`（可回收，不永久删除）；不弹确认框（Delete 键/菜单即确认）；被占用时显示共享冲突提示并保留“重试移入回收站”菜单项。
- **壁纸**：BMP/JPEG/PNG 且无视图变换时直接传原路径；否则渲染到 `%TEMP%\WinPic\wallpaper-0.png` / `wallpaper-1.png`（交替写入，避免系统缓存旧图）再设置。
- **文件关联**：只写 HKCU 下 WinPic 自有键，不注册缩略图/预览 Handler、不写 ShellEx/CLSID、不抢扩展名默认值；`--register-association` / `--unregister-association` 可在命令行注册/清理。
- **预乘 Alpha**：`render::image_pipeline::premultiply_rgba` 在上传/更新纹理前执行，`checkerboard.wgsl` 按预乘 alpha 合成；不透明像素保持不变。

## 架构（M5b）

- `src/ui/placeholder.rs`：占位页（初始拖放、扫描中、空目录、坏图）在 `Order::Background` 的 `interactable(false)` `Area` 中绘制，不占用根 `Ui` 可用矩形；`PlaceholderState` 携带全部显示状态；3 项测试（含“CentralPanel 会吃空根 Ui”的根因回归）。
- `src/app/`：`mod.rs`（状态、类型、`ApplicationHandler`、窗口/输入/渲染、悬停状态边界重绘、`wallpaper_start_slot`、`draw_placeholder_ui` 组装 `PlaceholderState`）、`directory.rs`（21 个方法：打开目标/文件/目录、扫描与重扫、导航、播放、预读窗口、资源应用、缩略图事件）、`actions.rs`（17 个方法：剪贴板、删除、壁纸、定位、置顶、信息/胶片条开关、右键菜单、文件关联、打开配置）、`overlays.rs`（21 个方法 + 纯函数 `edge_nav_zones` / `evict_thumb_indices`：HUD/左右边缘悬停导航/胶片条/信息面板/Toast 组装、悬停状态、缩略图纹理同步与上限、EXIF/直方图请求）；各子模块 `use super::*`，方法为 `pub(super)`。
- `src/render/image_pipeline.rs` + `checkerboard.wgsl`：`GpuImage` 由单纹理改为 `tiles: Vec<GpuTile>`；`TILE_SIZE = 2048`；`tile_grid` / `tile_rects` 划分、`tile_pixels` 裁剪并仅对透明图预乘、`tile_intersects_viewport` 视口剔除（四角经视图变换映射后与视口求交）；uniform 为 96 字节（`center / zoom / checker_size / display_size / viewport_size / transform / source_size / tile_origin / tile_size / tile_texels / texel_scale / apron`）；块间 1 px apron 参与过滤与 mip，`update` 逐 tile 重传动画帧；超限图先上传降采样预览、其余 tile 按每帧约 6 ms 预算补传；`ImageUploadError` 移除 `TextureTooLarge`。13 项测试（含 `tile_grid`、小设备上限、像素裁剪、apron、旋转后的视口包围盒、缩放预览因子与逐轴 texel scale）。
- `src/camera.rs`：`fit_zoom()` 钳制到 `[min_zoom(), MAX_ZOOM]`；`min_zoom()` = `min(MIN_ZOOM, fit)`（fit 不可计算时回退 1%）；`zoom_at` / 动画目标 / 不变量断言使用动态下界；38 项测试（含 1,000,000 px 超长图 Fit 与普通图仍为 1%）。
- `src/color.rs`：`IccOutcome`、`looks_like_srgb`（解析 `desc` 标签的 ASCII / `mluc` UTF-16 描述，sRGB 配置直接跳过转换）、`convert_to_srgb`、`manage_image`（单帧，消费 profile）、`manage_frames`（动图，复用同一 transform）、进程级开关 `set_enabled`；5 项测试 + `tests/fixtures/color/`（`display_p3.icc`、`srgb.icc`、P3/sRGB 的 PNG/JPEG/RGBA 夹具）。
- `src/decoder/`：`DecodedImage.icc_profile`（解码时从 PNG/JPEG/WebP/GIF 读取，转换后清空）；`decode_bytes` / `decode_gif_asset` / `decode_webp_asset` 接入 `color::manage_image(s)`；`vector.rs`（`looks_like_svg`、`raster_size`、`decode_svg_bytes`、`demultiply_premultiplied_rgba`，6 项测试）；`decode_file` / `decode_asset_file` / `decode_bytes` / `decode_asset_bytes` 识别 SVG。
- `src/config.rs`：新增 `color_management`（默认 `true`），模板与严格解析往返覆盖该键；35 项测试。
- `src/fs/scanner.rs`：`SUPPORTED_EXTENSIONS` 追加 `svg`；`src/platform/assoc.rs` / `shell.rs`：关联与打开对话框过滤器追加 `.svg`；`src/i18n.rs`：占位页支持格式文案追加 SVG。

## 架构（M5a）

- `src/thumbs.rs`：`ThumbnailService`（单后台线程 `winpic-thumbs`、`DEFAULT_MAX_SIDE = 128`、`DEFAULT_CAPACITY_BYTES = 64 MiB`）、`fit_within` / `resize_rgba`（fast_image_resize Lanczos3，按 `opaque` 决定是否处理 alpha）/ `generate_thumbnail`、`ThumbEvent`；按窗口优先级队列、LRU + 失败负缓存、`set_window` / `cached` / `failure` / `clear` / `clear_failures` / `shutdown`；16 项测试。
- `src/exif.rs`：`ExifSummary`（camera/lens/exposure/aperture/iso/focal_length/taken）与 `from_bytes` / `from_path`；RATIONAL 与 SHORT/LONG 成对整数兼容；8 项测试 + `tests/fixtures/decoder/exif_full.jpg` 夹具。
- `src/histogram.rs`：`Histogram`（R/G/B/luma 各 256 桶、`sampled` 像素数）、`from_rgba`（跳过 `alpha == 0`、Rec.601 亮度）、`is_empty` / `peak` / `normalized`；5 项测试。
- `src/ui/filmstrip.rs`：`Filmstrip`（可见性与滚动状态，自己管理横向偏移，不依赖 egui 滚轮平滑）、`FilmstripOutput`（点击索引、悬停、卡片矩形、可见索引范围）、`ThumbLookup`；底部居中卡片、仅绘制/命中视口内格子、当前项高亮与自动居中、悬停文件名提示；5 项测试。
- `src/ui/info.rs`：信息面板在原有行后追加 EXIF 行与直方图（`paint_histogram` / `paint_channel`，四通道共用峰值，`HISTOGRAM_HEIGHT = 74`）；面板为单张自动约束卡片，窄窗口自动收窄换行；5 项测试。
- `src/ui/hud.rs`：`HudAction::ToggleFilmstrip`、`HudInfo.filmstrip`，底部含胶片条开关按钮（开启时高亮；悬停 HUD 改版后为 7 个本地化按钮中的“缩略图 / Strip”）；`HudOutput.rects` 不变。
- `src/app/`（M5b 起拆分，原 `src/app.rs`）：`AppEvent::ThumbnailReady / InfoReady`、胶片条与信息面板集成（`sync_thumb_textures` 按当前 ±12 与可见范围排队并上传纹理、`refresh_info_metadata` 后台计算 EXIF+直方图并按 `(path, frame, seq)` 丢弃过期结果、`handle_filmstrip_wheel` 把垂直滚轮映射为横向滚动）、`T` 键与菜单/HUD 动作、胶片条区域输入拦截、目录变化时清理/重建纹理、`about_to_wait` 不变（worker 事件经 `EventLoopProxy` 唤醒）。
- `src/i18n.rs`：`info_exif_*`、`info_histogram`、`menu_filmstrip`、`hud_filmstrip` 中英文字段；`ready_status` 更新为 M5a。

## 架构（M4）

- `src/config.rs`：`Config`（language/theme/single_instance/wheel）、宽松/严格 TOML 解析、环境变量与系统回退、模板序列化与保存；35 项测试。
- `src/platform/single_instance.rs`：命名互斥体 `try_acquire`、命名管道 `forward_open` / `spawn_listener`；6 项测试 + 跨进程实机验证。
- `src/platform/assoc.rs`：纯函数 `registry_plan` / `unregister_plan`、`register` / `unregister` / `register_and_open_settings`（只写 HKCU，不写 COM Handler）；11 项测试。
- `src/platform/shell.rs`：`IFileOperation` 回收站删除（含共享冲突探测分类）、`CF_DIBV5`/`CF_DIB`/`CF_HDROP` 剪贴板、`IFileOpenDialog`、`TrackPopupMenu` 菜单、`SHOpenFolderAndSelectItems` 定位、`IDesktopWallpaper` + `SystemParametersInfoW` 壁纸、`ShellExecuteW`；10 项测试。
- `src/ops.rs`：把视图变换烘焙为像素的 `transform_image`、壁纸原图直传判定 `can_use_original_as_wallpaper`；6 项测试。
- `src/ui/toast.rs`：`ToastQueue`（最多 3 条、2.4 s + 220 ms 淡出、`next_deadline` 驱动重绘）；6 项测试。
- `src/ui/info.rs`：`InfoPanel`（右上角、不抢焦点、不拦截输入、窄窗自适应）；5 项测试。
- `src/app.rs`：M4 动作分发（剪贴板/删除/壁纸/定位/置顶/信息/关联/配置）、右键菜单与 Toast 集成、`AppEvent::OpenPath/Activate` 单实例事件、`about_to_wait` 合并 Toast 截止时间、信息面板文件大小惰性刷新。
- `src/main.rs`：配置加载、单实例互斥/转发/监听、`--register-association` / `--unregister-association` 维护开关。

## 架构（M3）

- `src/ui/hud.rs`：纯悬停驱动的悬浮 HUD（`hover_state` 以顶部 60 pt / 底部 64 pt 热区与上一帧胶囊矩形独立计算两个胶囊的显隐，`show` 绘制顶部信息与底部 7 个本地化按钮并返回 `HudAction` / `HudOutput.rects`；无淡入淡出状态机与计时器），不依赖 GPU 管线；`top_bar_items` / `fit_top_bar` 三级降级；9 项测试（热区边界、独立显隐、7 按钮本地化、顶栏降级）。
- `src/ui/mod.rs`：UI 模块入口。
- `src/camera.rs`：`ViewTransform`（顺时针 0–3 个 90° + 水平镜像）与 `Camera2D` 的旋转 / 翻转 / `display_size` / 显示↔源坐标映射；变换自动取消动画，Fit 时重新适配、手动缩放时保持画面位置。
- `src/render/image_pipeline.rs` + `checkerboard.wgsl`：uniform 携带 `display_size` 与 `transform`（48 字节布局），shader 在采样前撤销翻转与旋转；1:1 的 `textureLoad` 按源像素坐标取纹素。
- `src/app.rs`：HUD 动作分发、F11/Enter 全屏、Esc 语义、HUD / 边缘导航热区输入拦截（点击 / 滚轮 / 侧键不穿透；边缘胶囊点击直接切图）、悬停边界变化时请求重绘、`about_to_wait` 合并动画 / 播放 / Toast / 延迟导航截止时间（HUD 本身无计时器）；`displayed_path` / `displayed_index` 保护重扫时的当前画面。
- `src/i18n.rs`：HUD 文案（中文 / English）；`WINPIC_LANG` 覆盖系统语言。

## 架构（M2）

- `src/fs/`：`scanner.rs`（扩展名过滤、自然排序、浅层扫描）、`natural.rs`（Windows `StrCmpLogicalW` + 可移植回退）、`watcher.rs`（`notify` + 150 ms 去抖，回调在去抖线程）、`mod.rs`（对外导出）。
- `src/cache/`：`lru.rs`（按字节计费的 O(1) LRU，`retain` 批量裁剪）、`pool.rs`（固定 worker 解码池、滑动预读窗口、generation/cancel 过期丢弃、失败负缓存、窗口外大图立即裁剪、在途解码估算字节上限）、`mod.rs`。
- `src/decoder/`：`ImageAsset`（`Static` / `Animated { frames, loop_count }`）、`decode_asset_file/bytes`、`LoopCount`、`AnimationFrame`；原有 `decode_file/bytes` 保持返回首帧。
- `src/session.rs`：不依赖窗口/GPU/文件系统的纯状态机——目录重扫协调 `reconcile_directory`、`Playback` 播放时钟（暂停/继续/步进/有限循环/`rearm`）、导航钳制，便于单测。
- `src/app.rs`：`AssetPool` 事件接入、扫描/重扫/自动跳过、`WaitUntil` 动画时钟、遮挡/最小化暂停、键盘与侧键输入、占位 UI（扫描中/空目录/扫描失败/坏图）。
- `src/trace.rs`：新增目录扫描、资源就绪、动画帧与可见性切换诊断。

## 诊断

设置环境变量 `WINPIC_TRACE` 可在不改变正常路径的前提下输出启动/解码/输入诊断：

- `WINPIC_TRACE=1`：写入 stderr（调试构建有控制台时可见）；
- `WINPIC_TRACE=<文件路径>`：追加写入该文件（release 构建为 Windows GUI 子系统，推荐用这种方式）。

日志包含启动各阶段耗时（事件循环、窗口创建、wgpu 初始化分项、解码、上传 + mipmap、首帧呈现）以及滚轮锚点、拖拽、双击、动画结束等输入/相机状态；M2 增加目录扫描数量、每张图的帧数与 request-to-image 耗时、动图逐帧到期时间、窗口隐藏/恢复导致的动画时钟暂停与重排，便于性能回归和交互核对。

## 实测（本机）

环境：RTX 4060 Ti、Windows 125% DPI、窗口客户区 1400×900 物理像素、release 构建；以下为多次运行范围。

| 场景 | 解码 | 上传纹理 + mip 链 | 首帧（进程启动 → 呈现） | 工作集 |
| :--- | :--- | :--- | :--- | :--- |
| 4K PNG（3840×2160） | 约 20 ms | 约 6–8 ms | 约 0.39–0.44 s | 约 177 MB |
| 8K JPEG（7680×4320） | 约 75–102 ms | 约 28–75 ms | 约 0.40–0.50 s | 约 305–311 MB |
| 8K 宽 PNG（8192×4320） | 约 69 ms | 约 26 ms | 约 0.39 s | 约 318 MB |

M2 实测（release，同一台机器）：

| 场景 | 结果 |
| :--- | :--- |
| 文件夹首次打开（4K PNG 目录） | 首图 request-to-image 约 23 ms；ready 约 0.39 s（受 wgpu 初始化限制） |
| 预读命中后连续切图（4K PNG × 4） | request-to-image 约 2.6–3.0 ms（仅纹理上传 + mipmap，不再解码）；一次 43 ms 为偶发上传抖动 |
| 动图播放（3 帧 × 250 ms GIF） | 相邻帧日志间隔约 250 ms，节奏稳定 |
| 最小化/恢复 | 最小化期间无动画帧推进；恢复后从当前帧重新计时 |
| 空闲/暂停/有限循环播完 | 进程 CPU 时间增量 0 ms |

**性能结论**：4K/8K 首图均能在约半秒内上屏，满足 M1 “4K/8K 秒出图”的验收目标；缩放/平移只更新 uniform 与 GPU 矩阵，无 CPU 像素重算。首帧的瓶颈不是解码，而是 wgpu 初始化：其中适配器枚举/暴露约 190–215 ms、设备创建约 55–90 ms、图片管线约 13–16 ms；egui renderer 早期约 45–55 ms，现已改为首图呈现后惰性创建，不再位于首帧关键路径（上表实测数据采集于该优化之前，未重新计时）。窗口本身在启动后约 30 ms 内创建完成。设计文档中“首帧 < 80 ms”的 KPI 目前受 wgpu 首次设备初始化开销限制，尚未达成；后续可考虑后台预创建 GPU 设备或评估更轻的呈现路径，但这会改变 M1 的简单结构，留待后续性能专项。

## 验证

- `cargo test --offline`：**364 项**单元测试全部通过（decoder 70（tests 64 + vector 6）、cache 51（lru 15 + pool 36）、fs 34（natural 7 + scanner 8 + watcher 19）、camera 38、session 17、render 14（context 1 + image_pipeline 13）、exif 8、histogram 5、color 5、thumbs 16、memory 5、ui 28（hud 9 + toast 6 + info 5 + filmstrip 5 + placeholder 3）、config 35、ops 6、platform 27（assoc 11 + shell 10 + single_instance 6）、app 5（wallpaper 1 + overlays 4，其中 overlays 含边缘导航几何测试））。覆盖五格式 + SVG 解码、EXIF 1–8 方向、GIF/WebP 全帧与循环语义、动画帧/字节上限、源文件读取上限、按内存自适应的解码/缓存预算、JPEG reduced-IDCT 缩略图（方向/ICC/回退）、LRU 与解码池（含窗口外大图裁剪与 `retain`）、自然排序、去抖监听、目录重扫、播放时钟、相机与动态最小缩放、分块划分与视口剔除、apron 与缩放预览、ICC P3→sRGB 转换（与 Pillow/lcms 对照）、缩略图纹理淘汰、壁纸槽位、悬停 HUD（热区、独立显隐、7 按钮本地化、顶栏降级）与延迟 egui 首帧 gate 等。
- `cargo clippy --offline --all-targets -- -D warnings`：通过，无警告。
- `cargo fmt --all -- --check`：通过。
- GitHub Actions：`.github/workflows/ci.yml` 在 push / pull request 上运行 fmt、clippy 与 test；`.github/workflows/release.yml` 在 `v*` 标签或手动触发时运行测试与 release 构建并发布 GitHub Release（见“发布（GitHub Actions）”）。2026-12-20 首次远端运行：push `main` 的 CI 与推送 `v1.0.1` 标签的 Release 均通过（[Release v1.0.1](https://github.com/teamwhile123-tech/win-picture/releases/tag/v1.0.1)），发布资产为 zip、SHA256 校验和与独立 exe。本地同样执行了 fmt / clippy / test / release 构建步骤。
- M2 实机验证（release，`WINPIC_TRACE`）：命令行打开文件夹与单文件、自然排序（实测标题序列：`anim_2play.webp, anim_3f.gif, img1, img2, IMG3, img4_broken, img5, img10, img11, img20, still`，`img2` 在 `img10` 前、大小写不敏感）、左右键/`Home`/`End`/侧键、坏图跳过与错误页、空目录页、全坏目录、`Space`/`.`/`,`、有限循环停止、目录增删实时刷新（当前文件保持、标题索引更新）、最小化暂停与恢复、M1 滚轮/拖拽/双击/`0`/`1` 回归。
- M3 实机验证（release，`WINPIC_TRACE`；**旧版淡入淡出 HUD 时期记录**）：`R`/`L`/`H`/`V` 四方向与组合变换（用四象限 + 十字标记的测试图核对方向：R90 / R180 / R270 / R270+H-Flip 均与定义一致）；Fit 与 1:1 下旋转后的像素对齐与居中；变换后滚轮/拖拽/双击/`0`/`1` 的锚点与边界；HUD 淡入、1.5 s 自动淡出、悬停保持、淡出后进程 CPU 时间增量 0 ms；HUD 顶部 / 底部胶囊上的点击与滚轮不穿透到画布（trace 中无 wheel/drag 记录）；底部按钮（下一张 / 放大 / R 等）生效；点击 HUD 后 `R` 等快捷键仍有效；`F11` 进入全屏（2560×1440 无边框）、`Esc` 先退全屏且进程存活、再按 `Esc` 关闭；中英文（`WINPIC_LANG=en`）与深浅色（`WINPIC_THEME=light`）布局；动图帧指示与播放/暂停按钮；最小窗口宽度 420 pt 下胶囊不溢出；空目录页 / 坏图页不显示 HUD。
- 开发期用独立的 offscreen GPU 校验程序验证了：1:1 像素精确、透明像素棋盘格与半透明混合、2× 最近邻、缩小 mip 采样、超限/尺寸不匹配错误（该临时程序未入库）。
- 实机截图见 [docs/screenshots](docs/screenshots)（M3/M4/M5a 部分截图为悬停 HUD 改版前录制）：4K/8K Fit、8K 宽图、透明 PNG 的 Fit/1:1、空闲占位页与错误提示页；M2 新增目录浏览、动图播放/步进、坏图页、空目录页；M3 新增 HUD（显示 / 隐身 / 英文 / 浅色）、旋转 90/180/270、翻转、1:1 旋转、全屏、动图帧指示；M4 新增信息面板（中/英文、浅色）、右键菜单、打开对话框、剪贴板 Toast、共享冲突提示、透明 PNG 预乘 Alpha、420 pt 窄窗口；M5a 新增胶片条/滚动/信息面板 EXIF+直方图/英文浅色/420 pt 窄窗；M5b 新增超大图分块（Fit/1:1/旋转 Fit）、SVG 渲染、Display P3→sRGB 转换（`m5b-tile-fit.png`、`m5b-tile-1to1.png`、`m5b-tile-rot270-fit.png`、`m5b-svg.png`、`m5b-icc-p3.png`）与占位页（`m5b-placeholder-idle.png`、`m5b-placeholder-empty.png`、`m5b-placeholder-error.png`、`m5b-placeholder-narrow-en-light.png`）。
- M5b 实机验证（release，`WINPIC_TRACE`，本机 RTX 4060 Ti / Windows 125% DPI，`target\testdata\m5b_tiles\wide_20000x1500.png` 与 `target\testdata\m5b_folder` 30 张含 EXIF、动图、透明 PNG、P3/sRGB ICC 图片、SVG 与坏 SVG）：20000×1500 PNG 在 20000 > 16384 的情况下正常打开，trace 记录 `tile pyramid: 20000x1500 uploaded as 10 tiles`（解码 0.0 ms、上传 57.4 ms），Fit 下整条 10 块无缝显示（7%），`1` 进入 1:1 后跨块区域像素正确，`R` 旋转到 270° 后各块位置正确、`0` 回到旋转后 Fit（4%），全程无 `TextureTooLarge`；Display P3 PNG（400×200 四象限）实机 350% 下屏幕采样值为 `(216,93,24) / (192,117,40) / (129,129,129) / (0,205,72)`，与 Pillow/lcms 的 sRGB 参考值逐项一致，trace 记录 `icc: converted 400x200 from embedded profile to sRGB`；`zz_icc_srgb.jpg` 不触发转换、像素与无配置版本一致；SVG（`zz_vector.svg` 600×400 含渐变/半透明/中文文本）光栅化为 1024×683 并正确显示渐变、半透明青色方块与系统字体文本，`zz_small.svg` 120×80 放大到 1024×683 显示清晰；坏 SVG（`zz_broken.svg`）显示错误占位页并给出 usvg 解析原因，其余图片导航不受影响；M5b 胶片条在 30 张目录中正常显示当前项高亮与滚动。占位页修复实机验证：无参数启动的拖放页、空目录页（`m5b_empty`）与坏图页（`zz_broken.png`）上右键均能弹出 16 项原生菜单（无图时定位/复制/壁纸置灰，坏图页“在资源管理器中定位/复制文件路径”可用），坏图页上鼠标侧键 Back 切到上一张 `zz_anim.gif (20/32)`、Forward 回到 `zz_broken.png (21/32)`；英文浅色 + 窄窗（682×541 物理像素）下占位页文案居中且不裁切；图片页的 `1`、拖拽平移、右键菜单回归正常。
- M5a 实机验证（release，`WINPIC_TRACE`，本机 RTX 4060 Ti / Windows 125% DPI，`target\testdata\m5a_folder` 22 张含 EXIF JPEG、坏图、动图、透明 PNG；**旧版 HUD 时期记录**）：`T` 开关胶片条，缩略图在后台线程 1–3 ms/张生成并全部上传，主线程无解码；当前项高亮，切换图片后自动居中；点击缩略图跳转（标题 `img_05.png (5/22)`、`img_10.jpg (10/22)` 等）；胶片条上滚轮横向滚动（上滚/下滚均生效、不缩放不切图，trace 无 `wheel zoom`）；画布上滚轮仍缩放（`zoom 175.78%`）；胶片条上的左键不触发画布拖拽/双击；`T` 关闭后纹理释放、缓存保留，再次打开瞬时显示；删除文件（回收站）后胶片条列表同步移除、当前项保持/切换正确；坏图缩略图显示 `!` 且不崩溃；空目录/坏图页不显示胶片条；420 pt 窄窗口胶片条自动收窄；英文浅色主题下胶片条、HUD、信息面板与右键菜单一致；胶片条可见 + HUD 淡出后 6 s CPU 增量 0 ms，信息面板 + 胶片条同时打开 5 s CPU 增量 0 ms。信息面板在 `zz_exif_photo.jpg` 上显示相机 `WinPicCam TestModel X1`、镜头 `TestLens 50mm`、快门 `1/250 s`、光圈 `f/2.8`、`ISO 200`、焦距 `50 mm`、拍摄时间 `2024:05:01 12:34:56`，并绘制 RGB + 亮度直方图；普通 PNG/JPG 无 EXIF 时不显示 EXIF 行、仍绘制直方图；`Esc` 先关闭面板；右键菜单 20 项（新增“缩略图胶片条 (T)”带勾选、无图时置灰）。
- M4 实机验证（release，`WINPIC_TRACE`，本机 RTX 4060 Ti / Windows 125% DPI；**旧版 HUD 时期记录**）：`Ctrl+C` 写入 `CF_DIBV5`（124 字节头、`w=640 h=360 bpp=32 comp=3`、sRGB、Alpha 掩码）+ `CF_DIB`，旋转 90° 后复制得到 `360×640`（变换已烘焙）；`Ctrl+Shift+C` 写入 `CF_HDROP`（`wide=True`、完整 Unicode 路径）；`Delete` 把文件移入回收站（回收站条目增加、目录列表移除、自动切到下一张），用 `FileShare.None` 占用文件时提示共享冲突并保持文件、释放后可重试成功；`I` 打开信息面板（含文件大小/缓存）、`Esc` 先关闭面板；右键菜单（M4 时 15 项，M5a 增至 20 项）全部可读（中/英文/勾选/置灰）、“窗口置顶”切换后再次打开带勾、设为壁纸对 JPG 直接生效且对旋转后的图片生成 `%TEMP%\WinPic\wallpaper-0.png` / `wallpaper-1.png`（M4 审查后改为交替文件名）、在资源管理器中定位成功；`Ctrl+O` 打开对话框（初始目录=当前图片目录、图片/全部文件过滤器）并可取消；文件关联 `--register-association` 写入 HKCU 各键（`OpenWithProgids` 为 REG_NONE、无 ShellEx/CLSID），`--unregister-association` 完整清理且不影响其他关联；配置文件 `single_instance=true` 时第二进程退出并把 `img5.png` 转发给第一进程（标题变为 `img5.png (5/5)`），无参数启动可把最小化窗口恢复；`wheel=navigate` 时滚轮切到上一张；`WINPIC_LANG=en` + `WINPIC_THEME=light` 下信息面板/Toast/菜单为英文浅色；透明 PNG 在棋盘格上半透明区域无亮边/暗边；静态图+HUD 淡出后 10 s CPU 增量 0 ms；420 pt 窄窗口顶栏不溢出；`F11` 全屏 / `Esc` 先退全屏再关闭、`R/L/H/V`、`←/→`、`Home/End`、`Space`、拖拽、双击等 M1–M3 回归通过。

![4K Fit](docs/screenshots/04_4k_fit.png)
![8K Fit](docs/screenshots/05_8k_fit.png)
![透明 PNG 1:1](docs/screenshots/08_alpha_1to1.png)
![M2 目录浏览](docs/screenshots/m2-folder-navigation.png)
![M2 动图播放](docs/screenshots/m2-animation-gif.png)
![M2 空目录](docs/screenshots/m2-empty-folder.png)

M5b：超大图分块（20000×1500，Fit / 1:1 / 旋转 270° 后 Fit）、SVG 与 ICC P3→sRGB：

![M5b 分块 Fit](docs/screenshots/m5b-tile-fit.png)
![M5b 分块 1:1](docs/screenshots/m5b-tile-1to1.png)
![M5b 旋转 270° Fit](docs/screenshots/m5b-tile-rot270-fit.png)
![M5b SVG](docs/screenshots/m5b-svg.png)
![M5b ICC P3](docs/screenshots/m5b-icc-p3.png)

M5b 占位页（右键/侧键可透传）与窄窗英文浅色：

![M5b 拖放占位页](docs/screenshots/m5b-placeholder-idle.png)
![M5b 空目录占位页](docs/screenshots/m5b-placeholder-empty.png)
![M5b 坏图占位页](docs/screenshots/m5b-placeholder-error.png)
![M5b 窄窗英文浅色占位页](docs/screenshots/m5b-placeholder-narrow-en-light.png)
![M3 HUD](docs/screenshots/m3-hud-visible.png)
![M3 HUD 隐身](docs/screenshots/m3-hud-hidden.png)
![M3 旋转 90°](docs/screenshots/m3-rotate-90.png)
![M3 1:1 旋转](docs/screenshots/m3-actual-1to1-rotated.png)
![M3 全屏](docs/screenshots/m3-fullscreen.png)
![M3 英文 HUD](docs/screenshots/m3-hud-english.png)
![M3 浅色 HUD](docs/screenshots/m3-hud-light.png)
![M4 信息面板](docs/screenshots/m4-info.png)
![M4 信息面板 英文浅色](docs/screenshots/m4-info-en-light.png)
![M4 共享冲突 Toast](docs/screenshots/m4-delete-shared.png)
![M4 复制成功 Toast](docs/screenshots/m4-toast-copied.png)
![M4 打开对话框](docs/screenshots/m4-open-dialog.png)
![M4 透明 PNG 预乘 Alpha](docs/screenshots/m4-alpha-premultiplied.png)
![M4 420pt 窄窗口](docs/screenshots/m4-narrow-420.png)
![M5a 胶片条](docs/screenshots/m5a-filmstrip.png)
![M5a 胶片条滚动](docs/screenshots/m5a-filmstrip-scroll.png)
![M5a 信息面板 EXIF 与直方图](docs/screenshots/m5a-info-exif.png)
![M5a 英文浅色胶片条与信息面板](docs/screenshots/m5a-filmstrip-info-en-light.png)
![M5a 420pt 窄窗口](docs/screenshots/m5a-narrow-420.png)

## 已知限制（M1/M2/M3 范围）

- 动图仅支持 GIF 与动态 WebP；APNG 仍按静态首帧显示。
- **GIF 循环语义**：无 `NETSCAPE2.0`/`ANIMEXTS1.0` 扩展、或扩展块头 / 标识不符的 GIF 只播放一次（`LoopCount::Finite(0)`）；不再沿用 `image` crate 的无限循环默认值。
- 解码任务无法中途打断：切走或关闭时只是丢弃结果，正在解码的那张大图仍需在 worker 线程内跑完（换窗/退出时等待当前解码返回）；GIF/WebP 解码在内存中进行全帧合成，超大动图会在收集阶段被上限拒绝。
- 缓存键（含负缓存）按词法规范化路径（Windows 下统一 `\`、去掉多余尾分隔符、Unicode 小写折叠），不解析 `..` / 符号链接 / 8.3 短名；同一文件的等价写法可能仍占用两个缓存条目。文件被替换后需等一次目录重扫（或重新打开）才会清除失败记录。
- 动图每帧仍会重建 mip view 与 bind group（可复用优化留待后续）；rescan 时若同路径资源重新解码，会保留当前动画/相机状态。
- 目录监听只对受支持的图片文件事件触发重扫；纯目录元数据事件（无扩展名）会被忽略。
- 没有幻灯片 / 图片编辑；M4 已提供信息面板、右键菜单、回收站删除、剪贴板、壁纸、文件关联与单实例，M5a 已提供缩略图胶片条、EXIF 与直方图。
- 解码层限制：单边 ≤ 32768 px、单缓冲区解码内存预算按物理内存取 512 MiB–2 GiB（M5c；低于下限的小内存机器仍可能拒绝约 517 MiB 的大图）、动画 600 帧/256 MiB、源文件 512 MiB。GPU 侧 M5b 起按 2048×2048 分块，不再受单张纹理上限限制；单张分块图会占用多张纹理（例如 32768×1500 为 16 块），每块独立 mip 链。
- ICC 色彩管理（M5b）：仅对 RGB 配置转换到 sRGB（不处理 CMYK/Gray 配置，遇到则保持原像素）；仅在解码时读取配置，不支持按显示器配置做 Display P3 输出；`color_management = false` 可关闭。
- **M4 已知限制**：右键菜单是 `TrackPopupMenu` 阻塞模态，菜单打开期间事件循环暂停（关闭后恢复，不丢状态）；壁纸临时 PNG 交替写到 `%TEMP%\WinPic\wallpaper-0.png` / `wallpaper-1.png` 并留在磁盘（Windows 记住该路径）；文件关联仅写 HKCU、需要用户在系统“默认应用”页确认，不注册缩略图/预览 Handler；单实例默认关闭，互斥体/管道仅限当前登录会话（`Local\`）；剪贴板复制按当前帧在 UI 线程烘焙（大图会有一次短暂同步拷贝），`Ctrl+C` 不包含缩放/平移；Toast 不接收点击，信息面板不提供编辑；`Delete` 无确认框，但始终进回收站。
- **M5b 已知限制**：Tile Pyramid 按 2048×2048 切块并各自生成 mip 链（块间已带 1 px apron 重叠边框参与过滤/mip，极端缩放下的接缝问题已消除），但未实现按倍率重建的低分辨率金字塔层；分块图首帧先呈现降采样预览、其余 tile 在后续帧逐块补传。SVG 在解码时按固定分辨率光栅化（最长边 1024–8192 px），深度放大不会按倍率重新光栅化，放大到 200% 以上会看到像素放大；SVG 文本依赖系统字体，`<image href>` 外部资源仅在按文件路径打开时解析；不支持 SVGZ 文件扩展名（仅扫描 `.svg`）。AVIF / JPEG XL / RAW / HEIC 未支持。胶片条缩略图对 SVG 同样按首帧光栅化后的图像缩放。
- **M5a 已知限制**：胶片条缩略图仅解码首帧（GIF/动态 WebP 的缩略图不随播放更新）；缩略图缓存按 RGBA 字节计 64 MiB，目录极大时旧缩略图会被逐出并按需重新解码；EXIF 仅覆盖 `kamadak-exif` 能从容器读取的格式（GIF/BMP 通常无 EXIF），且只读取一组常用标签；直方图仅在信息面板打开时计算，动画播放期间不逐帧重算（暂停/逐帧后更新）；胶片条卡片与信息面板在极窄/极矮窗口下由 `Area` 自动约束，可能与 Toast 短暂重叠（Toast 显示在胶片条上方）；胶片条不拦截键盘焦点，不提供拖拽排序；原 `src/app.rs` 已在 M5b 拆分为 `src/app/` 子模块。
- 首帧性能受 wgpu 初始化限制，见上文“性能结论”；M4 已用预乘 Alpha 修正半透明边缘与 mipmap 暗边，egui 渲染器已改为首图呈现之后惰性创建（`image_only_presented` 只允许抢跑一帧，字体定义仍在启动时加载）。HUD 改为纯悬停显示（无 1.5 s 自动淡出），底部仅 7 个本地化按钮；上一张/下一张由左右边缘胶囊承担，翻转与步进缩放不在 HUD 上（仍可用键盘）。
- 没有缩略图/预读之外的整目录缓存；预读按当前图 RGBA 等效尺寸与上次翻图方向自适应（≤64 MiB：±半径，默认 2；64–256 MiB：±1；>256 MiB：仅同方向 1 张），半径与缓存上限可用 `config.toml` 的 `prefetch_radius` / `cache_limit_mb` 覆盖。

## 代码审查入口

- `src/memory.rs`（M5c）：物理内存查询（`GlobalMemoryStatusEx`）、`decode_budget_for` / `cache_capacity_for` / `decode_workers_for` 纯策略、进程级一次性缓存与 5 项测试。
- `src/decoder/`：零占用读取、格式嗅探、EXIF、GIF/WebP 动图、按内存自适应的解码预算、JPEG reduced-IDCT 缩略图解码（`decode_thumbnail_file` / `jpeg_thumbnail_scale`）与 70 项测试（`src/decoder/tests.rs` 与 `tests/fixtures/decoder/`；M2 夹具可由 `generate_fixtures.py` 复现）。
- `src/fs/`：目录扫描、自然排序、监听与 34 项测试。
- `src/cache/`：字节 LRU（含 `retain` 批量裁剪）、解码池（含窗口外大图立即裁剪与在途解码估算字节上限）、预读窗口与 51 项测试。
- `src/session.rs`：目录重扫协调、播放时钟、大小/方向自适应预读范围与 17 项测试。
- `src/camera.rs`：Camera2D 数学、边界钳制、动画、`ViewTransform` 旋转/翻转与 38 项测试。
- `src/ui/hud.rs`：纯悬停 HUD（`hover_state` 顶部/底部热区独立显隐、`show` 绘制顶部信息与底部 7 个本地化按钮、顶栏三级降级）；9 项测试（含顶栏降级 4 项）。
- `src/ui/toast.rs` / `src/ui/info.rs`：Toast 队列与信息面板；6 + 5 项测试。
- `src/config.rs`：TOML 配置、优先级与模板；35 项测试。
- `src/ops.rs`：视图变换烘焙与原图壁纸判定；6 项测试。
- `src/platform/`：`shell.rs`（Win32 Shell 交互，10 项测试）、`assoc.rs`（HKCU 文件关联，11 项测试）、`single_instance.rs`（单实例，6 项测试）、`window_ext.rs`（系统主题/语言）。
- `src/app/`：`mod.rs` 为应用状态、`AppEvent`/GenerationId、事件循环、输入映射与渲染帧组装（含首图抢跑、egui 懒首帧、边缘导航点击门控）；`directory.rs` 为目录打开/扫描/重扫、导航、预读窗口（含快速连按合并）与资源应用；`actions.rs` 为 Shell 动作分发（剪贴板/删除/壁纸/定位/置顶/信息/关联/配置）与右键菜单；`overlays.rs` 为 HUD、左右边缘悬停导航、胶片条/缩略图同步、信息面板/Toast 组装与 EXIF/直方图请求。
- `src/thumbs.rs` / `src/exif.rs` / `src/histogram.rs` / `src/ui/filmstrip.rs`：缩略图后台服务、EXIF 摘要、直方图、胶片条 UI 与各自测试。
- `src/render/image_pipeline.rs` + `checkerboard.wgsl` + `mipmap.wgsl`：纹理上传、tile 划分与 apron、分阶段预览上传、mip 链、采样与棋盘格、视图变换采样；13 项测试。
- `src/render/context.rs`：wgpu 初始化（`MemoryHints::MemoryUsage`）、同一 render pass 内图片 + egui、延迟创建 egui 渲染器与 `image_only_presented` 一次性抢跑 latch（`should_present_image_only`，1 项测试）、egui 纹理 delta 清理。
- `src/trace.rs`：`WINPIC_TRACE` 诊断。
