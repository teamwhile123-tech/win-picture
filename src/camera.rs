//! Camera2D：WinPic 的 2D 视口相机。
//!
//! 坐标系与约定：
//! - 图片坐标：单位为图片像素，原点在图片左上角，x 向右、y 向下；
//! - 屏幕坐标：单位为物理像素，原点在视口左上角，x 向右、y 向下；
//! - `zoom` 表示「1 图片像素对应多少物理屏幕像素」，`zoom == 1.0` 即严格 1:1；
//! - 本模块只接受物理像素，不感知 DPI / 逻辑像素，也不依赖 winit、系统时钟或平台 API；
//!   动画完全由调用方传入的 `dt` 推进，因此行为确定、可单元测试。
//!
//! 边界规则（`clamp_center`）：
//! - 某一轴图片显示尺寸（图片尺寸 * zoom）不超过视口尺寸时，该轴始终居中；
//! - 否则 `center` 被限制在 `[view/(2*zoom), image - view/(2*zoom)]`，
//!   保证图片在该轴始终铺满视口、不露背景；
//! - 缩放、拖拽、立即模式、视口变化以及动画的每一帧都会执行该钳制。
//!
//! 视图变换（M3，非破坏性，零像素拷贝）：
//! - `ViewTransform` 描述旋转 + 水平镜像，规范形式 `display = flip_h(rot_cw^r(source))`；
//! - 相机内部所有几何（`center`、`screen_to_image` / `image_to_screen`、Fit、1:1、边界钳制）
//!   都基于「显示尺寸」`display_size`（rotation 为奇数时交换宽高）；
//! - `image_size()` 仍返回源图尺寸，`viewport()` 不变；
//! - `display_to_image` / `image_to_display` 在显示坐标与源图像坐标（shader 采样坐标）之间换算。

use std::ops::{Add, AddAssign, Mul, Neg, Sub, SubAssign};
use std::time::Duration;

/// 最小缩放：1%。
pub const MIN_ZOOM: f64 = 0.01;
/// 最大缩放：6400%。
pub const MAX_ZOOM: f64 = 64.0;
/// Fit 与 1:1 之间切换动画的时长（毫秒）。
pub const ANIMATION_DURATION_MS: u32 = 120;

/// 动画总时长。
const ANIMATION_DURATION: Duration = Duration::from_millis(ANIMATION_DURATION_MS as u64);

/// 二维点 / 向量。图片坐标与物理屏幕坐标都用它表示。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    /// 构造一个点。
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }

    /// 原点 `(0, 0)`。
    pub const ZERO: Self = Self::new(0.0, 0.0);
}

impl Add for Point {
    type Output = Self;

    fn add(self, rhs: Self) -> Self {
        Self::new(self.x + rhs.x, self.y + rhs.y)
    }
}

impl AddAssign for Point {
    fn add_assign(&mut self, rhs: Self) {
        self.x += rhs.x;
        self.y += rhs.y;
    }
}

impl Sub for Point {
    type Output = Self;

    fn sub(self, rhs: Self) -> Self {
        Self::new(self.x - rhs.x, self.y - rhs.y)
    }
}

impl SubAssign for Point {
    fn sub_assign(&mut self, rhs: Self) {
        self.x -= rhs.x;
        self.y -= rhs.y;
    }
}

impl Mul<f64> for Point {
    type Output = Self;

    fn mul(self, rhs: f64) -> Self {
        Self::new(self.x * rhs, self.y * rhs)
    }
}

impl Mul<Point> for f64 {
    type Output = Point;

    fn mul(self, rhs: Point) -> Point {
        Point::new(self * rhs.x, self * rhs.y)
    }
}

impl Neg for Point {
    type Output = Self;

    fn neg(self) -> Self {
        Self::new(-self.x, -self.y)
    }
}

/// 非破坏性视图变换（旋转 + 水平镜像），不拷贝像素。
///
/// 规范形式：`display = flip_h(rot_cw^rotation(source))`
/// - `rotation`：顺时针 90° 的档数（0..=3）；
/// - `flip_h`：在旋转后的显示画面上做水平镜像。
///
/// 显示尺寸在 rotation 为奇数时交换宽高；`display_to_image` / `image_to_display`
/// 在「显示坐标」与「源图像坐标」之间换算（归一化后按顺时针旋转与水平镜像映射）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ViewTransform {
    rotation: u8,
    flip_h: bool,
}

impl ViewTransform {
    /// 恒等变换：不旋转、不镜像。
    pub const IDENTITY: Self = Self {
        rotation: 0,
        flip_h: false,
    };

    /// 顺时针 90° 的档数（0..=3）。
    pub fn rotation(self) -> u8 {
        self.rotation & 3
    }

    /// 是否启用了水平镜像。
    pub fn flipped(self) -> bool {
        self.flip_h
    }

    /// 视觉上把当前显示画面顺时针旋转 90°。
    ///
    /// 规范形式下：未镜像时 rotation + 1，已镜像时 rotation - 1（镜像会反转旋转方向）。
    pub fn rotate_clockwise(self) -> Self {
        let rotation = if self.flip_h {
            (self.rotation + 3) & 3
        } else {
            (self.rotation + 1) & 3
        };
        Self {
            rotation,
            flip_h: self.flip_h,
        }
    }

    /// 视觉上把当前显示画面逆时针旋转 90°。
    pub fn rotate_counter_clockwise(self) -> Self {
        let rotation = if self.flip_h {
            (self.rotation + 1) & 3
        } else {
            (self.rotation + 3) & 3
        };
        Self {
            rotation,
            flip_h: self.flip_h,
        }
    }

    /// 视觉上把当前显示画面水平镜像（切换 `flip_h`）。
    pub fn flip_horizontal(self) -> Self {
        Self {
            flip_h: !self.flip_h,
            ..self
        }
    }

    /// 视觉上把当前显示画面垂直镜像。
    ///
    /// 垂直镜像 = 水平镜像 ∘ 旋转 180°，因此规范形式为 `rotation + 2` 且 `flip_h` 取反
    /// （只加 2 是 180° 旋转而不是垂直镜像）。
    pub fn flip_vertical(self) -> Self {
        Self {
            rotation: (self.rotation + 2) & 3,
            flip_h: !self.flip_h,
        }
    }

    /// 显示尺寸：rotation 为奇数时交换宽高。
    pub fn display_size(self, image_size: (u32, u32)) -> (u32, u32) {
        if (self.rotation & 1) == 1 {
            (image_size.1, image_size.0)
        } else {
            image_size
        }
    }

    /// 显示像素坐标 → 源图像像素坐标（对应 shader 采样）。
    ///
    /// `display_size` 为显示尺寸；源尺寸由旋转档数推导（奇数档交换宽高）。
    /// 步骤：显示归一化 → 撤销 flip_h（`ud = 1 - ud`）→ 逆旋转 → 乘源尺寸。
    #[allow(dead_code)] // Display→source mapping: inverse of the shader path, covered by tests.
    pub fn display_to_image(self, display: Point, display_size: (u32, u32)) -> Point {
        let dw = display_size.0 as f64;
        let dh = display_size.1 as f64;
        // 源尺寸：旋转奇数档时显示尺寸已交换，再交换一次即还原。
        let (sw, sh) = if (self.rotation & 1) == 1 {
            (dh, dw)
        } else {
            (dw, dh)
        };
        let mut ud = if dw > 0.0 { display.x / dw } else { 0.0 };
        let vd = if dh > 0.0 { display.y / dh } else { 0.0 };
        if self.flip_h {
            ud = 1.0 - ud;
        }
        let (us, vs) = match self.rotation & 3 {
            0 => (ud, vd),
            1 => (vd, 1.0 - ud),
            2 => (1.0 - ud, 1.0 - vd),
            _ => (1.0 - vd, ud),
        };
        Point::new(us * sw, vs * sh)
    }

    /// 源图像像素坐标 → 显示像素坐标（`display_to_image` 的逆运算）。
    #[allow(dead_code)] // Source→display mapping: inverse of the shader path, covered by tests.
    pub fn image_to_display(self, image: Point, image_size: (u32, u32)) -> Point {
        let sw = image_size.0 as f64;
        let sh = image_size.1 as f64;
        let (dw, dh) = self.display_size(image_size);
        let (dw, dh) = (dw as f64, dh as f64);
        let us = if sw > 0.0 { image.x / sw } else { 0.0 };
        let vs = if sh > 0.0 { image.y / sh } else { 0.0 };
        let (ud0, vd0) = match self.rotation & 3 {
            0 => (us, vs),
            1 => (1.0 - vs, us),
            2 => (1.0 - us, 1.0 - vs),
            _ => (vs, 1.0 - us),
        };
        let ud = if self.flip_h { 1.0 - ud0 } else { ud0 };
        Point::new(ud * dw, vd0 * dh)
    }
}

/// 一次进行中的相机动画：从创建动画时的当前状态缓动到目标状态。
#[derive(Debug, Clone, Copy)]
struct Animation {
    start_zoom: f64,
    start_center: Point,
    target_zoom: f64,
    target_center: Point,
    /// 已推进的时间。精确累加 `Duration`，避免浮点计时误差导致 120ms 无法精确结束。
    elapsed: Duration,
}

/// 2D 视口相机（纯物理像素，左上角原点）。
#[derive(Debug, Clone, Copy)]
pub struct Camera2D {
    image_size: (u32, u32),
    viewport: (u32, u32),
    /// 非破坏性视图变换（旋转 / 水平镜像）。
    transform: ViewTransform,
    /// 1 图片像素对应的物理屏幕像素数。
    zoom: f64,
    /// 视口中心对应的显示坐标（未变换时即源图像坐标）。
    center: Point,
    animation: Option<Animation>,
}

impl Camera2D {
    /// 以 Fit 模式创建相机：`zoom = fit_zoom()`，`center = 图片中心`。
    pub fn new(image_size: (u32, u32), viewport: (u32, u32)) -> Self {
        let mut camera = Self {
            image_size,
            viewport,
            transform: ViewTransform::IDENTITY,
            zoom: 1.0,
            center: Point::ZERO,
            animation: None,
        };
        camera.fit_now();
        camera
    }

    /// 原始图片尺寸（图片像素，未变换）。
    pub fn image_size(&self) -> (u32, u32) {
        self.image_size
    }

    /// 视口尺寸（物理像素）。
    #[allow(dead_code)] // Public camera surface; covered by tests.
    pub fn viewport(&self) -> (u32, u32) {
        self.viewport
    }

    /// 当前视图变换（旋转 / 水平镜像）。
    pub fn transform(&self) -> ViewTransform {
        self.transform
    }

    /// 当前显示尺寸：rotation 为奇数时交换宽高。相机所有几何都基于它。
    pub fn display_size(&self) -> (u32, u32) {
        self.transform.display_size(self.image_size)
    }

    /// 当前缩放：每 1 图片像素对应的物理屏幕像素数。
    pub fn zoom(&self) -> f64 {
        self.zoom
    }

    /// 当前缩放百分比（`zoom * 100`）。
    pub fn zoom_percent(&self) -> f64 {
        self.zoom * 100.0
    }

    /// 视口中心对应的显示坐标。
    pub fn center(&self) -> Point {
        self.center
    }

    /// Fit 缩放：基于显示尺寸 `min(vw/dw, vh/dh)`，钳制到 `[min_zoom(), MAX_ZOOM]`（小图会被放大）。
    pub fn fit_zoom(&self) -> f64 {
        // 尺寸为 0 的畸形输入按 1 处理，避免除零产生 inf / NaN。
        let (dw, dh) = self.display_size();
        let iw = dw.max(1) as f64;
        let ih = dh.max(1) as f64;
        let vw = self.viewport.0 as f64;
        let vh = self.viewport.1 as f64;
        (vw / iw).min(vh / ih).clamp(self.min_zoom(), MAX_ZOOM)
    }

    /// 允许的最小缩放（M5b）：通常是 1%，但当图片极大时下探到 Fit 缩放，
    /// 使 Fit 永远能完整显示整张图（例如 200k px 长的全景图 Fit ≈ 0.005）。
    /// 永远不高于 1%，也不会是 0 或负数。
    pub fn min_zoom(&self) -> f64 {
        let (dw, dh) = self.display_size();
        let iw = dw.max(1) as f64;
        let ih = dh.max(1) as f64;
        let vw = self.viewport.0 as f64;
        let vh = self.viewport.1 as f64;
        let fit = (vw / iw).min(vh / ih);
        if fit.is_finite() && fit > 0.0 {
            fit.min(MIN_ZOOM)
        } else {
            MIN_ZOOM
        }
    }

    /// 当前是否处于 Fit 状态（zoom 与 center 均在容差内等于 Fit 目标）。
    pub fn is_at_fit(&self) -> bool {
        let fit = self.fit_zoom();
        let (dw, dh) = self.display_size();
        let target_center = self.display_center();
        let zoom_tol = 1e-9 * fit.max(1.0);
        let cx_tol = 1e-9 * (dw as f64).max(1.0);
        let cy_tol = 1e-9 * (dh as f64).max(1.0);
        (self.zoom - fit).abs() <= zoom_tol
            && (self.center.x - target_center.x).abs() <= cx_tol
            && (self.center.y - target_center.y).abs() <= cy_tol
    }

    /// 是否有进行中的动画。
    pub fn is_animating(&self) -> bool {
        self.animation.is_some()
    }

    /// 更新视口尺寸（物理像素）：取消动画并钳制 `center`；不会自动 Fit，
    /// 是否 Fit 由 app 根据其 fit 模式决定（需要时调用 `fit_now`）。
    pub fn set_viewport(&mut self, viewport: (u32, u32)) {
        self.animation = None;
        self.viewport = viewport;
        self.center =
            Self::clamp_center(self.display_size(), self.viewport, self.zoom, self.center);
    }

    /// 立即切到 Fit：取消动画、`zoom = fit_zoom()`、`center = 显示中心`。
    pub fn fit_now(&mut self) {
        self.animation = None;
        self.zoom = self.fit_zoom();
        self.center = Self::clamp_center(
            self.display_size(),
            self.viewport,
            self.zoom,
            self.display_center(),
        );
    }

    /// 立即切到 1:1（`zoom = 1.0`），并尽量保持 `anchor_screen` 下的显示坐标不变，然后钳制。
    #[allow(dead_code)] // Immediate-mode API; the app animates and tests use it.
    pub fn actual_size_now(&mut self, anchor_screen: Point) {
        if !Self::is_finite_point(anchor_screen) {
            return;
        }
        self.animation = None;
        let anchor_image = self.screen_to_image(anchor_screen);
        let vc = self.viewport_center();
        let target_zoom = 1.0;
        let target_center = Point::new(
            anchor_image.x + (vc.x - anchor_screen.x) / target_zoom,
            anchor_image.y + (vc.y - anchor_screen.y) / target_zoom,
        );
        self.zoom = target_zoom;
        self.center = Self::clamp_center(
            self.display_size(),
            self.viewport,
            target_zoom,
            target_center,
        );
    }

    /// 以 120ms 动画切换到 Fit 模式。
    pub fn animate_to_fit(&mut self) {
        let target_zoom = self.fit_zoom();
        let target_center = Self::clamp_center(
            self.display_size(),
            self.viewport,
            target_zoom,
            self.display_center(),
        );
        self.start_animation(target_zoom, target_center);
    }

    /// 以 120ms 动画切换到 1:1，`anchor_screen` 为锚点（锚点下显示坐标尽量不变），
    /// 目标 `center` 同样按 1:1 的边界钳制。
    pub fn animate_to_actual(&mut self, anchor_screen: Point) {
        if !Self::is_finite_point(anchor_screen) {
            return;
        }
        let anchor_image = self.screen_to_image(anchor_screen);
        let vc = self.viewport_center();
        let target_zoom = 1.0;
        let target_center = Self::clamp_center(
            self.display_size(),
            self.viewport,
            target_zoom,
            Point::new(
                anchor_image.x + (vc.x - anchor_screen.x) / target_zoom,
                anchor_image.y + (vc.y - anchor_screen.y) / target_zoom,
            ),
        );
        self.start_animation(target_zoom, target_center);
    }

    /// 以 `anchor_screen`（物理像素）为锚点立即缩放 `factor` 倍。
    ///
    /// zoom 限制在 `[MIN_ZOOM, MAX_ZOOM]`；缩放后锚点下的显示坐标尽量保持不变，
    /// 若边界钳制导致无法保持则以不露背景为准。任何有效调用都会取消进行中的动画。
    pub fn zoom_at(&mut self, anchor_screen: Point, factor: f64) {
        if !factor.is_finite() || factor <= 0.0 || !Self::is_finite_point(anchor_screen) {
            return;
        }
        self.animation = None;

        let target_zoom = (self.zoom * factor).clamp(self.min_zoom(), MAX_ZOOM);
        if target_zoom == self.zoom {
            // factor == 1 或已经顶到缩放上下限：zoom 不变，只确保 center 仍在边界内。
            self.center =
                Self::clamp_center(self.display_size(), self.viewport, self.zoom, self.center);
            return;
        }

        // 先记录锚点下的显示坐标，再更新 zoom 并反推 center。
        let anchor_image = self.screen_to_image(anchor_screen);
        let vc = self.viewport_center();
        let target_center = Point::new(
            anchor_image.x + (vc.x - anchor_screen.x) / target_zoom,
            anchor_image.y + (vc.y - anchor_screen.y) / target_zoom,
        );
        self.zoom = target_zoom;
        self.center = Self::clamp_center(
            self.display_size(),
            self.viewport,
            target_zoom,
            target_center,
        );
    }

    /// 立即平移 `delta_screen` 物理像素：内容随光标移动（向右拖则图片向右，
    /// 即 `center` 减小 `delta / zoom`），然后钳制。取消进行中的动画。
    pub fn pan_by(&mut self, delta_screen: Point) {
        if !Self::is_finite_point(delta_screen) {
            return;
        }
        self.animation = None;
        let target_center = Point::new(
            self.center.x - delta_screen.x / self.zoom,
            self.center.y - delta_screen.y / self.zoom,
        );
        self.center =
            Self::clamp_center(self.display_size(), self.viewport, self.zoom, target_center);
    }

    /// 推进动画 `dt`；返回推进后是否仍在动画中。
    ///
    /// - 时长 120ms，指数缓出（`1 - 2^(-10t)` 归一化）；
    /// - zoom 在对数空间插值，center 线性插值，每帧都执行边界钳制；
    /// - 累计时间达到 120ms 时精确落到目标并清除动画（返回 `false`）；
    /// - 没有动画时直接返回 `false`，不改变状态。
    pub fn tick(&mut self, dt: Duration) -> bool {
        let Some(mut anim) = self.animation else {
            return false;
        };
        anim.elapsed = anim.elapsed.saturating_add(dt);

        if anim.elapsed >= ANIMATION_DURATION {
            // 结束：精确落到目标并清除动画。
            self.zoom = anim.target_zoom;
            self.center = Self::clamp_center(
                self.display_size(),
                self.viewport,
                anim.target_zoom,
                anim.target_center,
            );
            self.animation = None;
            return false;
        }

        let t = anim.elapsed.as_nanos() as f64 / ANIMATION_DURATION.as_nanos() as f64;
        let eased = ease_out_expo(t);
        // zoom 在对数空间插值：中间值为几何插值而非算术插值。
        self.zoom = anim.start_zoom * (anim.target_zoom / anim.start_zoom).powf(eased);
        let center = Point::new(
            anim.start_center.x + (anim.target_center.x - anim.start_center.x) * eased,
            anim.start_center.y + (anim.target_center.y - anim.start_center.y) * eased,
        );
        // 每一帧都钳制：动画过程中同样不露背景。
        self.center = Self::clamp_center(self.display_size(), self.viewport, self.zoom, center);
        self.animation = Some(anim);
        true
    }

    /// 屏幕坐标（物理像素）→ 显示坐标（相机坐标空间；未变换时即源图像坐标）。
    ///
    /// 若需要源图像坐标（shader 采样），再用
    /// `transform().display_to_image(point, display_size())` 换算。
    pub fn screen_to_image(&self, p: Point) -> Point {
        let vc = self.viewport_center();
        Point::new(
            (p.x - vc.x) / self.zoom + self.center.x,
            (p.y - vc.y) / self.zoom + self.center.y,
        )
    }

    /// 显示坐标 → 屏幕坐标（物理像素）。
    #[allow(dead_code)] // Inverse mapping: used by tests and upcoming overlays.
    pub fn image_to_screen(&self, p: Point) -> Point {
        let vc = self.viewport_center();
        Point::new(
            (p.x - self.center.x) * self.zoom + vc.x,
            (p.y - self.center.y) * self.zoom + vc.y,
        )
    }

    // ------------------------------------------------------------------
    // 非破坏性视图变换（R / L / H / V）
    // ------------------------------------------------------------------

    /// 视觉上把当前显示画面顺时针旋转 90°（不拷贝像素）。
    ///
    /// 取消进行中的动画；变换前处于 Fit 则变换后重新 Fit；否则保持 zoom，
    /// 视口中心点按视觉操作映射到新显示坐标（CW: `(H_old - y, x)`），再按新显示尺寸钳制。
    pub fn rotate_clockwise(&mut self) {
        let next = self.transform.rotate_clockwise();
        self.apply_transform(next, |center, old_display| {
            Point::new(old_display.1 as f64 - center.y, center.x)
        });
    }

    /// 视觉上把当前显示画面逆时针旋转 90°；center 映射为 `(y, W_old - x)`。
    pub fn rotate_counter_clockwise(&mut self) {
        let next = self.transform.rotate_counter_clockwise();
        self.apply_transform(next, |center, old_display| {
            Point::new(center.y, old_display.0 as f64 - center.x)
        });
    }

    /// 视觉上水平镜像当前显示画面；center 映射为 `(W_old - x, y)`。
    pub fn flip_horizontal(&mut self) {
        let next = self.transform.flip_horizontal();
        self.apply_transform(next, |center, old_display| {
            Point::new(old_display.0 as f64 - center.x, center.y)
        });
    }

    /// 视觉上垂直镜像当前显示画面；center 映射为 `(x, H_old - y)`。
    pub fn flip_vertical(&mut self) {
        let next = self.transform.flip_vertical();
        self.apply_transform(next, |center, old_display| {
            Point::new(center.x, old_display.1 as f64 - center.y)
        });
    }

    /// 应用一次视图变换：取消动画；变换前处于 Fit 则按新显示尺寸重新 Fit，
    /// 否则保持 zoom 并把旧显示坐标下的 `center` 通过 `map_center` 映射到新显示坐标后钳制。
    fn apply_transform(
        &mut self,
        next: ViewTransform,
        map_center: impl Fn(Point, (u32, u32)) -> Point,
    ) {
        // “变换前是否处于 Fit”必须在改动 transform 之前判断。
        let was_at_fit = self.is_at_fit();
        self.animation = None;
        let old_display = self.display_size();
        let old_center = self.center;
        self.transform = next;
        if was_at_fit {
            // 保持 Fit：按新的显示尺寸重新计算 fit zoom 与中心。
            self.fit_now();
        } else {
            let mapped = map_center(old_center, old_display);
            self.center = Self::clamp_center(self.display_size(), self.viewport, self.zoom, mapped);
        }
    }

    // ------------------------------------------------------------------
    // 内部辅助
    // ------------------------------------------------------------------

    /// 视口中心在屏幕坐标中的位置（物理像素）。
    fn viewport_center(&self) -> Point {
        Point::new(self.viewport.0 as f64 * 0.5, self.viewport.1 as f64 * 0.5)
    }

    /// 显示中心在显示坐标中的位置。
    fn display_center(&self) -> Point {
        let (dw, dh) = self.display_size();
        Point::new(dw as f64 * 0.5, dh as f64 * 0.5)
    }

    fn is_finite_point(p: Point) -> bool {
        p.x.is_finite() && p.y.is_finite()
    }

    /// 将 `center` 钳制到合法范围。纯函数，便于在动画插值中复用。
    ///
    /// `display_size` 为显示尺寸（旋转 90°/270° 时宽高已交换）。
    /// - 该轴显示尺寸 `display * zoom <= view`：居中（`center = display / 2`）；
    /// - 否则：`center ∈ [view / (2 * zoom), display - view / (2 * zoom)]`。
    fn clamp_center(
        display_size: (u32, u32),
        viewport: (u32, u32),
        zoom: f64,
        center: Point,
    ) -> Point {
        let clamp_axis = |image_len: f64, view_len: f64, value: f64| -> f64 {
            if image_len * zoom <= view_len {
                image_len * 0.5
            } else {
                let min = view_len / (2.0 * zoom);
                let max = image_len - min;
                if min >= max {
                    // 极端浮点边界（显示尺寸与视口几乎相等）：退化为居中，避免 clamp 的 min > max。
                    image_len * 0.5
                } else {
                    value.clamp(min, max)
                }
            }
        };
        Point::new(
            clamp_axis(display_size.0 as f64, viewport.0 as f64, center.x),
            clamp_axis(display_size.1 as f64, viewport.1 as f64, center.y),
        )
    }

    /// 当前状态是否已在目标状态的容差内（用于避免播放没有位移的空动画）。
    fn is_nearly_at(&self, zoom: f64, center: Point) -> bool {
        let zoom_tol = 1e-9 * zoom.abs().max(1.0);
        let (dw, dh) = self.display_size();
        let cx_tol = 1e-9 * (dw as f64).max(1.0);
        let cy_tol = 1e-9 * (dh as f64).max(1.0);
        (self.zoom - zoom).abs() <= zoom_tol
            && (self.center.x - center.x).abs() <= cx_tol
            && (self.center.y - center.y).abs() <= cy_tol
    }

    /// 从当前画面开始一段到 `(target_zoom, target_center)` 的 120ms 动画。
    /// 若当前已在目标状态（容差内），直接精确落位并清除动画。
    fn start_animation(&mut self, target_zoom: f64, target_center: Point) {
        let target_zoom = target_zoom.clamp(self.min_zoom(), MAX_ZOOM);
        let target_center = Self::clamp_center(
            self.display_size(),
            self.viewport,
            target_zoom,
            target_center,
        );
        if self.is_nearly_at(target_zoom, target_center) {
            self.zoom = target_zoom;
            self.center = target_center;
            self.animation = None;
            return;
        }
        self.animation = Some(Animation {
            start_zoom: self.zoom,
            start_center: self.center,
            target_zoom,
            target_center,
            elapsed: Duration::ZERO,
        });
    }
}

/// 指数缓出：`1 - 2^(-10t)` 归一化到 `[0, 1]`，`t = 1` 时精确返回 `1.0`。
fn ease_out_expo(t: f64) -> f64 {
    if t <= 0.0 {
        0.0
    } else if t >= 1.0 {
        1.0
    } else {
        (1.0 - 2f64.powf(-10.0 * t)) / (1.0 - 2f64.powf(-10.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// 宽松比较：绝对误差 1e-9，或相对误差 1e-12（大坐标）。
    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-9 + 1e-12 * a.abs().max(b.abs())
    }

    #[track_caller]
    fn assert_close(a: f64, b: f64) {
        assert!(close(a, b), "期望 {b}，实际 {a}（差值 {}）", (a - b).abs());
    }

    #[track_caller]
    fn assert_point_close(a: Point, b: Point) {
        assert_close(a.x, b.x);
        assert_close(a.y, b.y);
    }

    /// 相机不变量：zoom 在范围内、center 有限且满足边界（居中或铺满视口）。
    #[track_caller]
    fn assert_invariants(cam: &Camera2D) {
        // 所有几何都基于显示尺寸（旋转 90°/270° 时宽高已交换）。
        assert_eq!(
            cam.display_size(),
            cam.transform().display_size(cam.image_size()),
            "display_size 必须等于 transform 作用于 image_size 的结果"
        );
        let (iw, ih) = (cam.display_size().0 as f64, cam.display_size().1 as f64);
        let (vw, vh) = (cam.viewport().0 as f64, cam.viewport().1 as f64);
        let z = cam.zoom();
        let c = cam.center();
        let tol = 1e-7 + 1e-12 * iw.max(ih).max(vw).max(vh);

        assert!(z.is_finite(), "zoom 必须有限：{z}");
        assert!(z > 0.0, "zoom 必须为正：{z}");
        assert!(
            (cam.min_zoom() - 1e-12..=MAX_ZOOM + 1e-12).contains(&z),
            "zoom 越界：{z}"
        );
        assert!(c.x.is_finite() && c.y.is_finite(), "center 必须有限：{c:?}");

        // x 轴
        if iw * z <= vw {
            assert_close(c.x, iw * 0.5);
        } else {
            let min = vw / (2.0 * z);
            let max = iw - min;
            assert!(
                c.x >= min - tol && c.x <= max + tol,
                "center.x={} 超出 [{min}, {max}]",
                c.x
            );
            let left = cam.image_to_screen(Point::new(0.0, 0.0)).x;
            let right = cam.image_to_screen(Point::new(iw, 0.0)).x;
            assert!(left <= tol, "左边缘露背景：{left}");
            assert!(right >= vw - tol, "右边缘露背景：{right}（视口宽 {vw}）");
        }
        // y 轴
        if ih * z <= vh {
            assert_close(c.y, ih * 0.5);
        } else {
            let min = vh / (2.0 * z);
            let max = ih - min;
            assert!(
                c.y >= min - tol && c.y <= max + tol,
                "center.y={} 超出 [{min}, {max}]",
                c.y
            );
            let top = cam.image_to_screen(Point::new(0.0, 0.0)).y;
            let bottom = cam.image_to_screen(Point::new(0.0, ih)).y;
            assert!(top <= tol, "上边缘露背景：{top}");
            assert!(bottom >= vh - tol, "下边缘露背景：{bottom}（视口高 {vh}）");
        }
    }

    /// 4000x3000 图片 + 1000x800 视口：Fit = 0.25，center = (2000, 1500)。
    fn standard_camera() -> Camera2D {
        Camera2D::new((4000, 3000), (1000, 800))
    }

    /// 完整管线：源图像坐标 → 显示坐标（视图变换）→ 屏幕物理像素（相机）。
    fn source_to_screen(cam: &Camera2D, source: Point) -> Point {
        let display = cam.transform().image_to_display(source, cam.image_size());
        cam.image_to_screen(display)
    }

    /// 完整管线：屏幕物理像素 → 显示坐标 → 源图像坐标（shader 采样坐标）。
    fn screen_to_source(cam: &Camera2D, screen: Point) -> Point {
        let display = cam.screen_to_image(screen);
        cam.transform()
            .display_to_image(display, cam.display_size())
    }

    #[test]
    fn point_arithmetic() {
        let a = Point::new(1.5, -2.0);
        let b = Point::new(0.5, 4.0);
        assert_eq!(a + b, Point::new(2.0, 2.0));
        assert_eq!(a - b, Point::new(1.0, -6.0));
        assert_eq!(a * 2.0, Point::new(3.0, -4.0));
        assert_eq!(2.0 * a, Point::new(3.0, -4.0));
        assert_eq!(-a, Point::new(-1.5, 2.0));
        assert_eq!(Point::default(), Point::ZERO);
        let mut c = Point::new(1.0, 2.0);
        c += Point::new(3.0, 4.0);
        assert_eq!(c, Point::new(4.0, 6.0));
        c -= Point::new(1.0, 1.0);
        assert_eq!(c, Point::new(3.0, 5.0));
    }

    #[test]
    fn new_starts_fitted_and_centered() {
        let cam = standard_camera();
        assert_eq!(cam.image_size(), (4000, 3000));
        assert_eq!(cam.viewport(), (1000, 800));
        assert_close(cam.fit_zoom(), 0.25);
        assert_eq!(cam.zoom(), 0.25);
        assert_close(cam.zoom_percent(), 25.0);
        assert_eq!(cam.center(), Point::new(2000.0, 1500.0));
        assert!(cam.is_at_fit());
        assert!(!cam.is_animating());

        // 视口中心对应图片中心
        assert_eq!(
            cam.image_to_screen(Point::new(2000.0, 1500.0)),
            Point::new(500.0, 400.0)
        );
        // 横向刚好铺满，纵向上下各留 25 物理像素
        assert_eq!(
            cam.image_to_screen(Point::new(0.0, 0.0)),
            Point::new(0.0, 25.0)
        );
        assert_eq!(
            cam.image_to_screen(Point::new(4000.0, 3000.0)),
            Point::new(1000.0, 775.0)
        );
        assert_invariants(&cam);
    }

    #[test]
    fn fit_upscales_small_images_and_letterboxes() {
        // 100x50 小图在 1000x800 视口中放大 10 倍：横向铺满、纵向居中留边
        let cam = Camera2D::new((100, 50), (1000, 800));
        assert_close(cam.fit_zoom(), 10.0);
        assert_eq!(cam.zoom(), 10.0);
        assert_eq!(cam.center(), Point::new(50.0, 25.0));
        assert_eq!(
            cam.image_to_screen(Point::new(0.0, 0.0)),
            Point::new(0.0, 150.0)
        );
        assert_eq!(
            cam.image_to_screen(Point::new(100.0, 50.0)),
            Point::new(1000.0, 650.0)
        );
        assert!(cam.is_at_fit());
        assert_invariants(&cam);

        // 100x400 竖长小图：纵向铺满、横向居中
        let cam = Camera2D::new((100, 400), (1000, 800));
        assert_close(cam.fit_zoom(), 2.0);
        assert_eq!(cam.center(), Point::new(50.0, 200.0));
        assert_eq!(
            cam.image_to_screen(Point::new(0.0, 0.0)),
            Point::new(400.0, 0.0)
        );
        assert_eq!(
            cam.image_to_screen(Point::new(100.0, 400.0)),
            Point::new(600.0, 800.0)
        );
        assert!(cam.is_at_fit());
        assert_invariants(&cam);
    }

    #[test]
    fn anchor_zoom_keeps_image_point_under_cursor() {
        let mut cam = standard_camera();
        let anchor = Point::new(321.5, 217.25);
        let before = cam.screen_to_image(anchor);
        assert_point_close(before, Point::new(1286.0, 769.0));

        cam.zoom_at(anchor, 2.5);
        assert_close(cam.zoom(), 0.625);
        // 锚点下的图片坐标不漂移（目标未触及边界）
        let after = cam.screen_to_image(anchor);
        assert_point_close(after, before);
        assert_point_close(cam.center(), Point::new(1571.6, 1061.4));
        assert_point_close(cam.image_to_screen(before), anchor);
        assert_invariants(&cam);
    }

    #[test]
    fn successive_anchor_zooms_do_not_drift() {
        // 多个不同锚点连续放大：每一步锚点下的图片坐标都严格保持，无累计漂移
        let mut cam = standard_camera();
        let anchors = [
            Point::new(123.25, 456.5),
            Point::new(777.0, 88.0),
            Point::new(500.0, 400.0),
        ];
        for anchor in anchors {
            let before = cam.screen_to_image(anchor);
            cam.zoom_at(anchor, 1.7);
            let after = cam.screen_to_image(anchor);
            assert_point_close(after, before);
            assert!(!cam.is_animating());
            assert_invariants(&cam);
        }
        assert_close(cam.zoom(), 0.25 * 1.7 * 1.7 * 1.7);
    }

    #[test]
    fn zoom_is_clamped_to_range_and_invalid_factors_are_ignored() {
        let mut cam = standard_camera();
        let center = Point::new(500.0, 400.0);
        cam.zoom_at(center, 1e9);
        assert_eq!(cam.zoom(), MAX_ZOOM);
        assert_close(cam.zoom_percent(), 6400.0);
        // 以视口中心为锚点：center 不变
        assert_eq!(cam.center(), Point::new(2000.0, 1500.0));
        assert_invariants(&cam);

        cam.zoom_at(center, 1e-12);
        assert_eq!(cam.zoom(), MIN_ZOOM);
        assert_close(cam.zoom_percent(), 1.0);
        assert_eq!(cam.center(), Point::new(2000.0, 1500.0));
        assert_invariants(&cam);

        // 反复在上下限附近缩放：始终满足范围与边界
        for factor in [1.0, 2.0, 1e300, 0.5, 1e-300, 1.0] {
            cam.zoom_at(Point::new(100.0, 100.0), factor);
            assert!(cam.zoom() >= MIN_ZOOM && cam.zoom() <= MAX_ZOOM);
            assert_invariants(&cam);
        }
        assert_eq!(cam.zoom(), MIN_ZOOM);

        // 顶到 MAX 后，以左上角 (0,0) 为锚点缩放：目标 center 恰被钳到最小边界
        let mut edge = standard_camera();
        edge.zoom_at(Point::ZERO, 1e300);
        assert_eq!(edge.zoom(), MAX_ZOOM);
        assert_eq!(edge.center(), Point::new(7.8125, 6.25));
        assert_eq!(
            edge.image_to_screen(Point::new(0.0, 0.0)),
            Point::new(0.0, 0.0)
        );
        assert_invariants(&edge);

        // 非法输入不会污染状态
        let mut clean = standard_camera();
        let zoom_before = clean.zoom();
        let center_before = clean.center();
        for bad in [f64::NAN, 0.0, -1.0, f64::INFINITY, f64::NEG_INFINITY] {
            clean.zoom_at(Point::new(300.0, 200.0), bad);
            assert_eq!(clean.zoom(), zoom_before);
            assert_eq!(clean.center(), center_before);
        }
        clean.zoom_at(Point::new(f64::NAN, 200.0), 2.0);
        assert_eq!(clean.zoom(), zoom_before);
        assert_eq!(clean.center(), center_before);
        clean.pan_by(Point::new(f64::NAN, 0.0));
        clean.pan_by(Point::new(f64::INFINITY, 0.0));
        assert_eq!(clean.center(), center_before);
        clean.actual_size_now(Point::new(f64::NAN, 100.0));
        assert_eq!(clean.zoom(), zoom_before);
        clean.animate_to_actual(Point::new(f64::NAN, 100.0));
        assert!(!clean.is_animating());
    }

    #[test]
    fn zoom_out_at_anchor_centers_image_smaller_than_viewport() {
        let mut cam = standard_camera();
        let anchor = Point::new(900.0, 700.0);
        cam.zoom_at(anchor, 0.01);
        // 0.25 * 0.01 低于 MIN_ZOOM，被钳到 1%；40x30 的显示尺寸小于视口，因此居中
        assert_eq!(cam.zoom(), MIN_ZOOM);
        assert_eq!(cam.center(), Point::new(2000.0, 1500.0));
        assert_invariants(&cam);
        // 拖拽也无法移动小于视口的图片
        cam.pan_by(Point::new(123.0, 456.0));
        assert_eq!(cam.center(), Point::new(2000.0, 1500.0));
    }

    #[test]
    fn drag_moves_image_with_cursor_and_clamps_to_edges() {
        let mut cam = standard_camera();
        cam.zoom_at(Point::new(500.0, 400.0), 4.0);
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.center(), Point::new(2000.0, 1500.0));

        let image_point = Point::new(2000.0, 1500.0);
        let before = cam.image_to_screen(image_point);
        assert_eq!(before, Point::new(500.0, 400.0));
        // 向右下拖 (100, 50) 物理像素：图片跟手向右下移动
        cam.pan_by(Point::new(100.0, 50.0));
        let after = cam.image_to_screen(image_point);
        assert_close(after.x, before.x + 100.0);
        assert_close(after.y, before.y + 50.0);
        assert_close(cam.center().x, 1900.0);
        assert_close(cam.center().y, 1450.0);
        assert_invariants(&cam);

        // 拖回原位
        cam.pan_by(Point::new(-100.0, -50.0));
        assert_point_close(cam.center(), Point::new(2000.0, 1500.0));

        // 向右下拖到极限：center 到最小边界，图片左上角对齐视口左上角
        cam.pan_by(Point::new(100000.0, 100000.0));
        assert_point_close(cam.center(), Point::new(500.0, 400.0));
        assert_eq!(
            cam.image_to_screen(Point::new(0.0, 0.0)),
            Point::new(0.0, 0.0)
        );
        assert_invariants(&cam);

        // 向左上拖到极限：center 到最大边界，图片右下角对齐视口右下角
        cam.pan_by(Point::new(-100000.0, -100000.0));
        assert_point_close(cam.center(), Point::new(3500.0, 2600.0));
        assert_point_close(
            cam.image_to_screen(Point::new(4000.0, 3000.0)),
            Point::new(1000.0, 800.0),
        );
        assert_invariants(&cam);
    }

    #[test]
    fn pan_is_noop_when_image_fits_viewport() {
        let mut cam = standard_camera();
        // 缩小到 1000x750 在 1000x800 视口内（横向恰好铺满，纵向居中）
        cam.zoom_at(Point::new(500.0, 400.0), 1.0);
        cam.pan_by(Point::new(100.0, 50.0));
        assert_eq!(cam.center(), Point::new(2000.0, 1500.0));
        assert_invariants(&cam);
    }

    #[test]
    fn actual_size_sets_zoom_to_one_and_preserves_anchor() {
        let mut cam = standard_camera();
        cam.zoom_at(Point::new(500.0, 400.0), 2.0);
        assert_eq!(cam.zoom(), 0.5);
        let anchor = Point::new(300.0, 200.0);
        let image_before = cam.screen_to_image(anchor);
        assert_point_close(image_before, Point::new(1600.0, 1100.0));

        cam.actual_size_now(anchor);
        assert_eq!(cam.zoom(), 1.0);
        assert_close(cam.zoom_percent(), 100.0);
        assert!(!cam.is_animating());
        // 锚点下的图片坐标不变
        assert_point_close(cam.screen_to_image(anchor), image_before);
        assert_eq!(cam.center(), Point::new(1800.0, 1300.0));
        // 严格 1 图片像素 = 1 物理屏幕像素
        assert_eq!(cam.image_to_screen(Point::new(1600.0, 1100.0)), anchor);
        assert_eq!(
            cam.image_to_screen(Point::new(1601.0, 1101.0)),
            Point::new(301.0, 201.0)
        );
        assert_invariants(&cam);
    }

    #[test]
    fn actual_size_clamps_center_at_boundaries() {
        // 锚点在视口左上角：1:1 下数学上的 center 越过左上边界，被钳制
        let mut cam = standard_camera();
        cam.actual_size_now(Point::new(0.0, 0.0));
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.center(), Point::new(500.0, 400.0));
        assert_eq!(
            cam.image_to_screen(Point::new(0.0, 0.0)),
            Point::new(0.0, 0.0)
        );
        assert_invariants(&cam);

        // 锚点在视口右下方之外：center 被钳到右下边界
        let mut cam = standard_camera();
        cam.actual_size_now(Point::new(9000.0, 7000.0));
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.center(), Point::new(3500.0, 2600.0));
        assert_point_close(
            cam.image_to_screen(Point::new(4000.0, 3000.0)),
            Point::new(1000.0, 800.0),
        );
        assert_invariants(&cam);
    }

    #[test]
    fn animate_to_actual_runs_120ms_and_lands_exactly() {
        let mut cam = standard_camera();
        let anchor = Point::new(300.0, 200.0);
        let anchor_image_before = cam.screen_to_image(anchor);
        assert_point_close(anchor_image_before, Point::new(1200.0, 700.0));

        cam.animate_to_actual(anchor);
        assert!(cam.is_animating());
        // 动画开始时画面保持原样
        assert_eq!(cam.zoom(), 0.25);
        assert_eq!(cam.center(), Point::new(2000.0, 1500.0));

        // dt = 0：不推进，但仍在动画
        assert!(cam.tick(Duration::ZERO));
        assert_eq!(cam.zoom(), 0.25);
        assert_eq!(cam.center(), Point::new(2000.0, 1500.0));

        // 60ms：指数缓出，zoom 对数插值，center 线性插值
        assert!(cam.tick(Duration::from_millis(60)));
        assert!(cam.is_animating());
        let eased = (1.0 - 2f64.powf(-5.0)) / (1.0 - 2f64.powf(-10.0));
        assert_close(eased, 992.0 / 1023.0);
        let expected_zoom = 0.25 * (1.0f64 / 0.25).powf(eased);
        assert_close(cam.zoom(), expected_zoom);
        assert_close(cam.center().x, 2000.0 - 600.0 * eased);
        assert_close(cam.center().y, 1500.0 - 600.0 * eased);
        // 缓出：半程时间已完成约 97% 的进度，而非 50%
        assert!(eased > 0.9);
        // zoom 在对数空间插值：结果不同于算术插值
        let arithmetic_zoom = 0.25 + (1.0 - 0.25) * eased;
        assert!(
            (cam.zoom() - arithmetic_zoom).abs() > 1e-3,
            "zoom 应在对数空间插值：{} vs 算术 {arithmetic_zoom}",
            cam.zoom()
        );
        assert!(cam.zoom() > 0.25 * 4f64.sqrt());
        assert_invariants(&cam);

        // 累计 119ms 仍在动画
        assert!(cam.tick(Duration::from_millis(59)));
        assert!(cam.is_animating());
        // 累计正好 120ms：结束，精确落到目标
        assert!(!cam.tick(Duration::from_millis(1)));
        assert!(!cam.is_animating());
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.zoom_percent(), 100.0);
        assert_eq!(cam.center(), Point::new(1400.0, 900.0));
        assert!(!cam.is_at_fit());
        // 锚点下的图片坐标未漂移
        assert_point_close(cam.screen_to_image(anchor), anchor_image_before);
        assert_invariants(&cam);

        // 结束后继续 tick 不再改变画面
        assert!(!cam.tick(Duration::from_millis(16)));
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.center(), Point::new(1400.0, 900.0));
    }

    #[test]
    fn animate_to_actual_with_clamped_target_matches_immediate_mode() {
        let anchor = Point::new(0.0, 0.0);
        let mut cam = standard_camera();
        cam.animate_to_actual(anchor);
        assert!(cam.is_animating());
        assert!(!cam.tick(Duration::from_millis(120)));
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.center(), Point::new(500.0, 400.0));

        let mut immediate = standard_camera();
        immediate.actual_size_now(anchor);
        assert_eq!(cam.zoom(), immediate.zoom());
        assert_eq!(cam.center(), immediate.center());
        assert_invariants(&cam);
    }

    #[test]
    fn animate_to_fit_lands_exactly_on_fit_and_retargets_mid_animation() {
        let mut cam = standard_camera();
        cam.actual_size_now(Point::new(300.0, 200.0));
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.center(), Point::new(1400.0, 900.0));
        assert!(!cam.is_at_fit());

        cam.animate_to_fit();
        assert!(cam.is_animating());
        // 动画开始时状态不变
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.center(), Point::new(1400.0, 900.0));

        // 60ms：zoom 1.0 -> 0.25 在对数空间插值到约 0.2608
        assert!(cam.tick(Duration::from_millis(60)));
        assert!(cam.is_animating());
        let eased = (1.0 - 2f64.powf(-5.0)) / (1.0 - 2f64.powf(-10.0));
        let mid_zoom = 0.25f64.powf(eased);
        assert_close(cam.zoom(), mid_zoom);
        assert!(cam.zoom() > 0.25 && cam.zoom() < 0.5);
        // 横向仍宽于视口：center.x 走线性插值
        assert_close(cam.center().x, 1400.0 + 600.0 * eased);
        // 纵向显示高度 3000 * 0.2608 < 800：动画中途同样被钳制为居中
        assert!(3000.0 * cam.zoom() < 800.0);
        assert_eq!(cam.center().y, 1500.0);
        assert_invariants(&cam);

        // 中途重定向：从当前画面重新动画到 1:1，旧动画被替换
        let anchor = Point::new(300.0, 200.0);
        let anchor_image_before = cam.screen_to_image(anchor);
        let mid_zoom = cam.zoom();
        let mid_center = cam.center();
        cam.animate_to_actual(anchor);
        assert!(cam.is_animating());
        assert_eq!(cam.zoom(), mid_zoom);
        assert_eq!(cam.center(), mid_center);
        // 新动画从 0 开始：0ms tick 不改变画面
        assert!(cam.tick(Duration::ZERO));
        assert_eq!(cam.zoom(), mid_zoom);
        assert_eq!(cam.center(), mid_center);
        // 120ms 后精确落到 1:1，锚点下的图片坐标保持不变（目标未触及边界）
        assert!(!cam.tick(Duration::from_millis(120)));
        assert!(!cam.is_animating());
        assert_eq!(cam.zoom(), 1.0);
        assert_point_close(cam.screen_to_image(anchor), anchor_image_before);
        assert_invariants(&cam);

        // 从 1:1 动画回 Fit：精确落位
        cam.animate_to_fit();
        assert!(cam.is_animating());
        assert!(!cam.tick(Duration::from_millis(120)));
        assert_eq!(cam.zoom(), 0.25);
        assert_eq!(cam.center(), Point::new(2000.0, 1500.0));
        assert!(cam.is_at_fit());
        assert_invariants(&cam);
    }

    #[test]
    fn animation_clamps_every_frame() {
        // Fit -> 1:1，锚点在左上角（目标被钳制）
        let mut cam = standard_camera();
        cam.animate_to_actual(Point::new(0.0, 0.0));
        assert!(cam.is_animating());
        for i in 0..12 {
            let still_animating = cam.tick(Duration::from_millis(10));
            assert_eq!(still_animating, i < 11, "第 {} 帧", i + 1);
            assert_invariants(&cam);
        }
        assert!(!cam.is_animating());
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.center(), Point::new(500.0, 400.0));

        // 放大并拖到边界后 Fit 回去：同样每帧钳制，结束精确
        let mut cam = standard_camera();
        cam.zoom_at(Point::new(50.0, 60.0), 8.0);
        assert_eq!(cam.zoom(), 2.0);
        cam.pan_by(Point::new(-1000.0, -1000.0));
        cam.animate_to_fit();
        assert!(cam.is_animating());
        for i in 0..12 {
            let still_animating = cam.tick(Duration::from_millis(10));
            assert_eq!(still_animating, i < 11, "第 {} 帧", i + 1);
            assert_invariants(&cam);
        }
        assert!(!cam.is_animating());
        assert_eq!(cam.zoom(), 0.25);
        assert_eq!(cam.center(), Point::new(2000.0, 1500.0));
        assert!(cam.is_at_fit());
    }

    #[test]
    fn animation_state_depends_only_on_total_elapsed_time() {
        let anchor = Point::new(300.0, 200.0);
        let mut chunked = standard_camera();
        let mut single = standard_camera();
        chunked.animate_to_actual(anchor);
        single.animate_to_actual(anchor);

        for dt in [16u64, 16, 8, 30] {
            assert!(chunked.tick(Duration::from_millis(dt)));
        }
        assert!(single.tick(Duration::from_millis(70)));
        assert_eq!(chunked.zoom(), single.zoom());
        assert_eq!(chunked.center(), single.center());
        assert!(chunked.is_animating());
        assert!(single.is_animating());

        // 剩余 50ms 后两者都精确结束
        assert!(!chunked.tick(Duration::from_millis(50)));
        assert!(!single.tick(Duration::from_millis(50)));
        assert_eq!(chunked.zoom(), 1.0);
        assert_eq!(chunked.center(), Point::new(1400.0, 900.0));
        assert_eq!(chunked.zoom(), single.zoom());
        assert_eq!(chunked.center(), single.center());
    }

    #[test]
    fn manual_operations_cancel_animation() {
        // zoom_at 取消动画
        let mut cam = standard_camera();
        cam.animate_to_actual(Point::new(300.0, 200.0));
        assert!(cam.tick(Duration::from_millis(20)));
        let z = cam.zoom();
        cam.zoom_at(Point::new(500.0, 400.0), 1.25);
        assert!(!cam.is_animating());
        assert_close(cam.zoom(), z * 1.25);
        let c = cam.center();
        assert!(!cam.tick(Duration::from_millis(500)));
        assert_close(cam.zoom(), z * 1.25);
        assert_eq!(cam.center(), c);

        // pan_by 取消动画
        let mut cam = standard_camera();
        cam.zoom_at(Point::new(500.0, 400.0), 4.0);
        assert_eq!(cam.zoom(), 1.0);
        cam.animate_to_fit();
        assert!(cam.tick(Duration::from_millis(20)));
        assert!(cam.is_animating());
        let z = cam.zoom();
        let c = cam.center();
        cam.pan_by(Point::new(10.0, -10.0));
        assert!(!cam.is_animating());
        assert_eq!(cam.zoom(), z);
        assert_close(cam.center().x, c.x - 10.0 / z);
        assert_close(cam.center().y, c.y + 10.0 / z);
        let c2 = cam.center();
        assert!(!cam.tick(Duration::from_millis(500)));
        assert_eq!(cam.zoom(), z);
        assert_eq!(cam.center(), c2);

        // fit_now 取消动画并立即 Fit
        let mut cam = standard_camera();
        cam.zoom_at(Point::new(300.0, 200.0), 2.0);
        cam.animate_to_fit();
        assert!(cam.tick(Duration::from_millis(24)));
        assert!(cam.is_animating());
        cam.fit_now();
        assert!(!cam.is_animating());
        assert_eq!(cam.zoom(), 0.25);
        assert_eq!(cam.center(), Point::new(2000.0, 1500.0));
        assert!(cam.is_at_fit());
        assert!(!cam.tick(Duration::from_millis(500)));
        assert_eq!(cam.zoom(), 0.25);

        // actual_size_now 取消动画并立即 1:1，锚点保持
        let mut cam = standard_camera();
        let anchor = Point::new(300.0, 200.0);
        cam.animate_to_actual(anchor);
        assert!(cam.tick(Duration::from_millis(30)));
        assert!(cam.is_animating());
        let anchor_image_before = cam.screen_to_image(anchor);
        cam.actual_size_now(anchor);
        assert!(!cam.is_animating());
        assert_eq!(cam.zoom(), 1.0);
        assert_point_close(cam.screen_to_image(anchor), anchor_image_before);
        assert!(!cam.tick(Duration::from_millis(500)));
        assert_eq!(cam.zoom(), 1.0);
    }

    #[test]
    fn set_viewport_clamps_center_but_does_not_auto_fit() {
        let mut cam = standard_camera();
        cam.zoom_at(Point::new(500.0, 400.0), 4.0); // 1:1
        cam.pan_by(Point::new(5000.0, 5000.0)); // 拖到左上边界
        assert_point_close(cam.center(), Point::new(500.0, 400.0));
        assert_eq!(cam.zoom(), 1.0);

        // 视口变大：zoom 不变，不自动 Fit；center 按新边界收紧
        cam.set_viewport((2000, 1600));
        assert_eq!(cam.viewport(), (2000, 1600));
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.center(), Point::new(1000.0, 800.0));
        assert!(!cam.is_animating());
        assert!(!cam.is_at_fit());
        assert_close(cam.fit_zoom(), 0.5);
        assert_invariants(&cam);

        // 视口继续变大到超过 1:1 的图片显示尺寸：图片居中
        cam.set_viewport((5000, 4000));
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.center(), Point::new(2000.0, 1500.0));
        assert!(!cam.is_at_fit()); // fit 为 1.25，而不是 1.0
        assert_invariants(&cam);

        // 是否 Fit 由 app 决定：调用 fit_now 后才进入 Fit
        cam.fit_now();
        assert_eq!(cam.zoom(), 1.25);
        assert_eq!(cam.center(), Point::new(2000.0, 1500.0));
        assert!(cam.is_at_fit());
        assert_invariants(&cam);
    }

    #[test]
    fn set_viewport_cancels_animation() {
        let mut cam = standard_camera();
        cam.animate_to_actual(Point::new(300.0, 200.0));
        assert!(cam.tick(Duration::from_millis(30)));
        assert!(cam.is_animating());
        let z = cam.zoom();
        cam.set_viewport((1200, 900));
        assert!(!cam.is_animating());
        assert_eq!(cam.viewport(), (1200, 900));
        assert_eq!(cam.zoom(), z);
        let c = cam.center();
        assert!(!cam.tick(Duration::from_millis(500)));
        assert_eq!(cam.zoom(), z);
        assert_eq!(cam.center(), c);
        assert_invariants(&cam);
    }

    #[test]
    fn animate_when_already_at_target_does_not_animate() {
        let mut cam = standard_camera();
        assert!(cam.is_at_fit());
        cam.animate_to_fit();
        assert!(!cam.is_animating());
        assert_eq!(cam.zoom(), 0.25);
        assert_eq!(cam.center(), Point::new(2000.0, 1500.0));
        assert!(!cam.tick(Duration::from_millis(120)));

        // 已在 1:1：animate_to_actual 不再动画
        cam.actual_size_now(Point::new(300.0, 200.0));
        assert_eq!(cam.zoom(), 1.0);
        assert!(!cam.is_at_fit());
        cam.animate_to_actual(Point::new(700.0, 650.0));
        assert!(!cam.is_animating());
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.center(), Point::new(1400.0, 900.0));

        // 图片尺寸恰好等于视口：Fit 即 1:1，两个方向都不产生动画
        let mut exact = Camera2D::new((1000, 800), (1000, 800));
        assert_eq!(exact.zoom(), 1.0);
        assert!(exact.is_at_fit());
        exact.animate_to_actual(Point::new(123.0, 456.0));
        assert!(!exact.is_animating());
        assert_eq!(exact.zoom(), 1.0);
        assert_eq!(exact.center(), Point::new(500.0, 400.0));
        exact.animate_to_fit();
        assert!(!exact.is_animating());
        assert_eq!(exact.center(), Point::new(500.0, 400.0));
    }

    #[test]
    fn is_at_fit_tracks_zoom_and_center() {
        let mut cam = standard_camera();
        assert!(cam.is_at_fit());
        cam.zoom_at(Point::new(500.0, 400.0), 1.05);
        assert!(!cam.is_at_fit());
        cam.zoom_at(Point::new(500.0, 400.0), 1.0 / 1.05);
        assert!(cam.is_at_fit()); // 容差内回到 Fit
        cam.zoom_at(Point::new(100.0, 100.0), 1.2);
        assert!(!cam.is_at_fit());

        cam.animate_to_fit();
        assert!(!cam.is_at_fit()); // 动画期间尚未到位
        assert!(cam.tick(Duration::from_millis(60)));
        assert!(!cam.is_at_fit());
        assert!(!cam.tick(Duration::from_millis(60)));
        assert!(cam.is_at_fit());

        // 小图的 Fit 是放大倍率，1:1 不是 Fit
        let mut small = Camera2D::new((100, 50), (1000, 800));
        assert!(small.is_at_fit());
        assert_close(small.zoom(), 10.0);
        small.actual_size_now(Point::new(500.0, 400.0));
        assert_eq!(small.zoom(), 1.0);
        assert!(!small.is_at_fit());
    }

    #[test]
    fn screen_and_image_coordinates_roundtrip() {
        let configs = [
            ((4000, 3000), (1000, 800)),
            ((1, 1), (1000, 800)),
            ((100_000, 50_000), (1920, 1080)),
            ((200, 100), (1000, 800)),
        ];
        let factors = [1.0, 2.0, 0.5, 1.37, 10.0, 0.01];
        let points = [
            Point::new(0.0, 0.0),
            Point::new(1.0, 1.0),
            Point::new(500.0, 400.0),
            Point::new(999.0, 799.0),
            Point::new(123.456, 654.321),
            Point::new(-50.0, -20.0),
            Point::new(2500.0, 1900.0),
        ];
        for (image_size, viewport) in configs {
            let mut cam = Camera2D::new(image_size, viewport);
            for factor in factors {
                cam.zoom_at(Point::new(400.0, 300.0), factor);
                for p in points {
                    // 屏幕 -> 图片 -> 屏幕
                    let round = cam.image_to_screen(cam.screen_to_image(p));
                    assert_point_close(round, p);
                    assert_invariants(&cam);
                }
                for p in points {
                    // 图片 -> 屏幕 -> 图片
                    let image_p = Point::new(p.x * 0.37 + 3.0, p.y * 0.61 + 7.0);
                    let round = cam.screen_to_image(cam.image_to_screen(image_p));
                    assert_point_close(round, image_p);
                    assert_invariants(&cam);
                }
                assert!(cam.zoom() >= MIN_ZOOM && cam.zoom() <= MAX_ZOOM);
            }
        }
    }

    #[test]
    fn high_dpi_is_irrelevant_camera_uses_physical_pixels() {
        // 相机只接收物理像素：同一图片、同一“逻辑视口”在 100%/125%/150%/200% DPI 下
        // 传入各 DPI 对应的物理像素视口，Fit 倍率严格按 DPI 成比例，1:1 恒为 1 图片像素 = 1 物理像素。
        let image_size = (4000u32, 3000u32);
        for dpi in [1.0f64, 1.25, 1.5, 2.0] {
            let vw = (1000.0 * dpi) as u32;
            let vh = (800.0 * dpi) as u32;
            let mut cam = Camera2D::new(image_size, (vw, vh));
            // Fit 按物理视口计算，与 DPI 成线性关系（没有额外的 DPI 逻辑）
            assert_close(cam.zoom(), 0.25 * dpi);
            assert_invariants(&cam);

            // 1:1：无论 DPI 多少，zoom 恒为 1.0
            let center_screen = Point::new(vw as f64 * 0.5, vh as f64 * 0.5);
            cam.actual_size_now(center_screen);
            assert_eq!(cam.zoom(), 1.0);
            assert_close(cam.zoom_percent(), 100.0);

            // 1 图片像素的屏幕跨度恒为 1 物理像素
            let a = cam.image_to_screen(Point::new(1234.0, 2345.0));
            let b = cam.image_to_screen(Point::new(1235.0, 2346.0));
            assert_close(b.x - a.x, 1.0);
            assert_close(b.y - a.y, 1.0);

            // 1 物理像素的屏幕位移恒对应 1 图片像素
            let c = cam.screen_to_image(Point::new(300.0, 200.0));
            let d = cam.screen_to_image(Point::new(301.0, 201.0));
            assert_close(d.x - c.x, 1.0);
            assert_close(d.y - c.y, 1.0);

            // 视口中心始终映射到 center
            let mapped = cam.image_to_screen(cam.center());
            assert_close(mapped.x, vw as f64 * 0.5);
            assert_close(mapped.y, vh as f64 * 0.5);
            assert_invariants(&cam);
        }
    }

    #[test]
    fn tiny_one_pixel_image() {
        let mut cam = Camera2D::new((1, 1), (1000, 800));
        // 小图可放大，但受 MAX_ZOOM 限制：fit 的原始值为 min(1000, 800) = 800，被钳到 64
        assert_eq!(cam.fit_zoom(), MAX_ZOOM);
        assert_eq!(cam.zoom(), 64.0);
        assert_eq!(cam.center(), Point::new(0.5, 0.5));
        assert!(cam.is_at_fit());
        assert_invariants(&cam);
        // 1x1 图片的像素中心落在视口中心
        assert_eq!(
            cam.image_to_screen(Point::new(0.5, 0.5)),
            Point::new(500.0, 400.0)
        );

        cam.actual_size_now(Point::new(500.0, 400.0));
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.zoom_percent(), 100.0);
        assert_eq!(cam.center(), Point::new(0.5, 0.5));
        // 图片占据以视口中心为中心的 1 物理像素
        assert_eq!(
            cam.image_to_screen(Point::new(0.0, 0.0)),
            Point::new(499.5, 399.5)
        );
        assert_eq!(
            cam.image_to_screen(Point::new(1.0, 1.0)),
            Point::new(500.5, 400.5)
        );
        assert_invariants(&cam);

        // 缩小到 1%：始终居中，拖拽无效
        cam.zoom_at(Point::new(500.0, 400.0), 0.01);
        assert_eq!(cam.zoom(), MIN_ZOOM);
        assert_eq!(cam.center(), Point::new(0.5, 0.5));
        cam.pan_by(Point::new(100.0, 100.0));
        assert_eq!(cam.center(), Point::new(0.5, 0.5));
        assert_invariants(&cam);

        // 动画回 Fit 并精确结束
        cam.animate_to_fit();
        assert!(cam.is_animating());
        assert!(!cam.tick(Duration::from_millis(120)));
        assert_eq!(cam.zoom(), 64.0);
        assert_eq!(cam.center(), Point::new(0.5, 0.5));
        assert!(cam.is_at_fit());
    }

    #[test]
    fn huge_image_fit_reaches_below_min_zoom_and_edges_are_reachable() {
        // M5b：超大图（1,000,000 px 正方形）的 Fit = 0.00108 低于 MIN_ZOOM；
        // min_zoom 动态下探到 Fit，Fit 能完整显示整张图，而不是被钳到 1%。
        let mut cam = Camera2D::new((1_000_000, 1_000_000), (1920, 1080));
        let fit = 1080.0 / 1_000_000.0;
        assert_close(cam.fit_zoom(), fit);
        assert_close(cam.zoom(), fit);
        assert_close(cam.min_zoom(), fit);
        assert_eq!(cam.center(), Point::new(500_000.0, 500_000.0));
        assert!(cam.is_at_fit());
        assert_invariants(&cam);

        // Fit 下整张图完整落在视口内：1080x1080 居中，四边都不超出。
        let tl = cam.image_to_screen(Point::new(0.0, 0.0));
        let br = cam.image_to_screen(Point::new(1_000_000.0, 1_000_000.0));
        assert_point_close(tl, Point::new(420.0, 0.0));
        assert_point_close(br, Point::new(1500.0, 1080.0));
        // 图片小于视口时拖拽无效（始终居中）。
        cam.pan_by(Point::new(100.0, 100.0));
        assert_eq!(cam.center(), Point::new(500_000.0, 500_000.0));
        assert_invariants(&cam);

        // 放大到约 1:10（zoom = 0.108）后图片远大于视口，可以拖到边缘。
        cam.zoom_at(Point::new(960.0, 540.0), 100.0);
        let zoom = fit * 100.0;
        assert_close(cam.zoom(), zoom);
        assert_invariants(&cam);
        cam.pan_by(Point::new(100_000.0, 100_000.0));
        assert_point_close(
            cam.center(),
            Point::new(1920.0 / (2.0 * zoom), 1080.0 / (2.0 * zoom)),
        );
        assert_point_close(
            cam.image_to_screen(Point::new(0.0, 0.0)),
            Point::new(0.0, 0.0),
        );
        assert_invariants(&cam);
        cam.pan_by(Point::new(-1_000_000.0, -1_000_000.0));
        assert_point_close(
            cam.center(),
            Point::new(
                1_000_000.0 - 1920.0 / (2.0 * zoom),
                1_000_000.0 - 1080.0 / (2.0 * zoom),
            ),
        );
        assert_point_close(
            cam.image_to_screen(Point::new(1_000_000.0, 1_000_000.0)),
            Point::new(1920.0, 1080.0),
        );
        assert_invariants(&cam);

        // 缩小到动态下限：回到完整 Fit，不能低于它。
        cam.zoom_at(Point::new(960.0, 540.0), 1e-12);
        assert_close(cam.zoom(), fit);
        assert!(cam.is_at_fit());
        assert_invariants(&cam);

        // 放大到 MAX_ZOOM 仍满足钳制。
        cam.zoom_at(Point::new(960.0, 540.0), 100_000.0);
        assert_eq!(cam.zoom(), MAX_ZOOM);
        assert!(cam.center().x.is_finite() && cam.center().y.is_finite());
        assert_invariants(&cam);
    }

    #[test]
    fn normal_images_keep_the_1_percent_minimum_zoom() {
        // 普通图片 Fit 高于 1%：min_zoom 仍为 MIN_ZOOM，行为与 M1–M5a 一致。
        let mut cam = standard_camera();
        assert_eq!(cam.min_zoom(), MIN_ZOOM);
        cam.zoom_at(Point::new(500.0, 400.0), 1e-12);
        assert_eq!(cam.zoom(), MIN_ZOOM);
        assert_invariants(&cam);
        // 1% 下 4000x3000 显示为 40x30，居中且拖拽无效。
        assert_eq!(cam.center(), Point::new(2000.0, 1500.0));
        // 长边 100,000 px 但 Fit = 1920/100000 = 0.0192 > 1%：仍用 1%。
        let wide = Camera2D::new((100_000, 500), (1920, 1080));
        assert_close(wide.min_zoom(), MIN_ZOOM);
        assert_close(wide.fit_zoom(), 0.0192);
        // 长边 300,000 px：Fit = 0.0064 < 1%，动态下探。
        let panorama = Camera2D::new((300_000, 500), (1920, 1080));
        assert_close(panorama.min_zoom(), 0.0064);
        assert_close(panorama.fit_zoom(), 0.0064);
    }

    #[test]
    fn extreme_and_degenerate_sizes_stay_finite() {
        // u32::MAX 尺寸
        let mut cam = Camera2D::new((u32::MAX, u32::MAX), (1920, 1080));
        // Fit 约 2.5e-7，低于 1%；动态下限取 Fit 本身，仍为有限正数。
        assert!(cam.fit_zoom() > 0.0 && cam.fit_zoom() < MIN_ZOOM);
        assert_close(cam.zoom(), cam.fit_zoom());
        assert_close(cam.min_zoom(), cam.fit_zoom());
        assert_point_close(cam.center(), Point::new(2_147_483_647.5, 2_147_483_647.5));
        assert_invariants(&cam);
        cam.zoom_at(Point::new(0.0, 0.0), 1e12);
        assert_eq!(cam.zoom(), MAX_ZOOM);
        assert_invariants(&cam);
        cam.pan_by(Point::new(1e12, -1e12));
        assert_invariants(&cam);
        assert!(cam.center().x.is_finite() && cam.center().y.is_finite());

        // 0 尺寸图片：不 panic、不产生 NaN（fit 按 1x1 处理，center 以 0 为中心）
        let mut cam = Camera2D::new((0, 0), (1000, 800));
        assert!(cam.zoom().is_finite());
        assert!(cam.center().x.is_finite() && cam.center().y.is_finite());
        assert_eq!(cam.fit_zoom(), MAX_ZOOM);
        assert_eq!(cam.center(), Point::new(0.0, 0.0));
        cam.actual_size_now(Point::new(100.0, 100.0));
        assert_eq!(cam.zoom(), 1.0);
        assert!(cam.center().x.is_finite() && cam.center().y.is_finite());
        cam.zoom_at(Point::new(10.0, 10.0), 2.0);
        assert_invariants(&cam);

        // 0 尺寸视口：不 panic，zoom 钳到 MIN_ZOOM
        let mut cam = Camera2D::new((4000, 3000), (0, 0));
        assert_eq!(cam.fit_zoom(), MIN_ZOOM);
        assert_eq!(cam.zoom(), MIN_ZOOM);
        assert!(cam.center().x.is_finite() && cam.center().y.is_finite());
        assert_invariants(&cam);
        cam.actual_size_now(Point::new(0.0, 0.0));
        assert_eq!(cam.zoom(), 1.0);
        assert!(cam.center().x.is_finite() && cam.center().y.is_finite());
        assert_invariants(&cam);
    }

    // ------------------------------------------------------------------
    // M3：非破坏性视图变换（R / L / H / V）
    // ------------------------------------------------------------------

    #[test]
    fn view_transform_display_size_swaps_for_quarter_turns() {
        let t = ViewTransform::IDENTITY;
        assert_eq!(t.rotation(), 0);
        assert!(!t.flipped());
        assert_eq!(t, ViewTransform::default());
        assert_eq!(t.display_size((4000, 3000)), (4000, 3000));
        assert_eq!(t.display_size((100, 20)), (100, 20));

        let cw1 = t.rotate_clockwise();
        assert_eq!(cw1.rotation(), 1);
        assert_eq!(cw1.display_size((100, 20)), (20, 100));
        assert_eq!(cw1.display_size((4000, 3000)), (3000, 4000));
        let cw2 = cw1.rotate_clockwise();
        assert_eq!(cw2.rotation(), 2);
        assert_eq!(cw2.display_size((100, 20)), (100, 20));
        let cw3 = cw2.rotate_clockwise();
        assert_eq!(cw3.rotation(), 3);
        assert_eq!(cw3.display_size((100, 20)), (20, 100));
        assert_eq!(cw3.rotate_clockwise(), ViewTransform::IDENTITY);

        // 镜像不改变显示尺寸
        assert_eq!(t.flip_horizontal().display_size((100, 20)), (100, 20));
        assert_eq!(cw1.flip_horizontal().display_size((100, 20)), (20, 100));
        assert_eq!(cw2.flip_vertical().display_size((100, 20)), (100, 20));

        // 相机的 display_size 跟随 transform；image_size / viewport 不变
        let mut cam = Camera2D::new((100, 20), (200, 100));
        assert_eq!(cam.display_size(), (100, 20));
        cam.rotate_clockwise();
        assert_eq!(cam.display_size(), (20, 100));
        assert_eq!(cam.image_size(), (100, 20));
        assert_eq!(cam.viewport(), (200, 100));
        cam.flip_horizontal();
        assert_eq!(cam.display_size(), (20, 100));
        cam.flip_vertical(); // rotation 1 + 2 = 3，仍为奇数档
        assert_eq!(cam.display_size(), (20, 100));
        cam.rotate_clockwise(); // 3 + 1 = 0（回到恒等）
        assert_eq!(cam.display_size(), (100, 20));
        assert_eq!(cam.transform(), ViewTransform::IDENTITY);
    }

    #[test]
    fn view_transform_rotation_state_transitions() {
        // 未镜像：R = rotation + 1，L = rotation + 3
        let mut t = ViewTransform::IDENTITY;
        for expected in 1..=4u8 {
            t = t.rotate_clockwise();
            assert_eq!(t.rotation(), expected % 4);
            assert!(!t.flipped());
        }
        assert_eq!(t, ViewTransform::IDENTITY);
        for expected in [3u8, 2, 1, 0] {
            t = t.rotate_counter_clockwise();
            assert_eq!(t.rotation(), expected);
            assert!(!t.flipped());
        }

        // 已镜像：R = canonical rotation - 1（+3），L = canonical rotation + 1
        let mut f = ViewTransform::IDENTITY.flip_horizontal();
        assert!(f.flipped());
        assert_eq!(f.rotation(), 0);
        for expected in [3u8, 2, 1, 0] {
            f = f.rotate_clockwise();
            assert_eq!(f.rotation(), expected);
            assert!(f.flipped());
        }
        for expected in [1u8, 2, 3, 0] {
            f = f.rotate_counter_clockwise();
            assert_eq!(f.rotation(), expected);
            assert!(f.flipped());
        }

        // 四档 R / L 回到自身；R 与 L 互逆；H、V 自逆
        for r in 0..4u8 {
            let mut base = ViewTransform::IDENTITY;
            for _ in 0..r {
                base = base.rotate_clockwise();
            }
            for flipped in [false, true] {
                let t = if flipped {
                    base.flip_horizontal()
                } else {
                    base
                };
                let mut cw4 = t;
                let mut ccw4 = t;
                for _ in 0..4 {
                    cw4 = cw4.rotate_clockwise();
                    ccw4 = ccw4.rotate_counter_clockwise();
                }
                assert_eq!(cw4, t);
                assert_eq!(ccw4, t);
                assert_eq!(t.rotate_clockwise().rotate_counter_clockwise(), t);
                assert_eq!(t.rotate_counter_clockwise().rotate_clockwise(), t);
                assert_eq!(t.flip_horizontal().flip_horizontal(), t);
                assert_eq!(t.flip_vertical().flip_vertical(), t);
            }
        }
    }

    #[test]
    fn view_transform_visual_direction_including_flipped() {
        // 视觉方向：把“旧显示坐标下的内容”按视觉操作搬到新显示坐标。
        // CW: (x, y) -> (H_old - y, x)；CCW: (x, y) -> (y, W_old - x)；
        // H: (x, y) -> (W_old - x, y)；V: (x, y) -> (x, H_old - y)。
        let image_size = (4u32, 2u32);
        let source_points = [
            Point::new(0.0, 0.0),
            Point::new(4.0, 0.0),
            Point::new(4.0, 2.0),
            Point::new(0.0, 2.0),
            Point::new(1.0, 0.5),
            Point::new(3.0, 1.5),
        ];
        for r in 0..4u8 {
            for flip in [false, true] {
                let mut t = ViewTransform::IDENTITY;
                for _ in 0..r {
                    t = t.rotate_clockwise();
                }
                if flip {
                    t = t.flip_horizontal();
                }
                assert_eq!(t.rotation(), r);
                assert_eq!(t.flipped(), flip);
                let (w_old, h_old) = t.display_size(image_size);
                let (w_old, h_old) = (w_old as f64, h_old as f64);

                // canonical 状态转换
                let cw = t.rotate_clockwise();
                assert_eq!(cw.flipped(), flip);
                assert_eq!(cw.rotation(), if flip { (r + 3) % 4 } else { (r + 1) % 4 });
                let ccw = t.rotate_counter_clockwise();
                assert_eq!(ccw.flipped(), flip);
                assert_eq!(ccw.rotation(), if flip { (r + 1) % 4 } else { (r + 3) % 4 });
                let h = t.flip_horizontal();
                assert_eq!(h.flipped(), !flip);
                assert_eq!(h.rotation(), r);
                let v = t.flip_vertical();
                assert_eq!(v.flipped(), !flip);
                assert_eq!(v.rotation(), (r + 2) % 4);

                // 视觉方向（含 flipped 状态）
                for s in source_points {
                    let p_old = t.image_to_display(s, image_size);
                    assert_point_close(
                        cw.image_to_display(s, image_size),
                        Point::new(h_old - p_old.y, p_old.x),
                    );
                    assert_point_close(
                        ccw.image_to_display(s, image_size),
                        Point::new(p_old.y, w_old - p_old.x),
                    );
                    assert_point_close(
                        h.image_to_display(s, image_size),
                        Point::new(w_old - p_old.x, p_old.y),
                    );
                    assert_point_close(
                        v.image_to_display(s, image_size),
                        Point::new(p_old.x, h_old - p_old.y),
                    );
                }
            }
        }
    }

    #[test]
    fn view_transform_display_to_image_roundtrip_and_corners() {
        // 规范示例：4x2 源图，R=1 时源 (0,0) 映射到显示 (2,0)
        let r1 = ViewTransform::IDENTITY.rotate_clockwise();
        assert_eq!(r1.display_size((4, 2)), (2, 4));
        assert_eq!(
            r1.image_to_display(Point::new(0.0, 0.0), (4, 2)),
            Point::new(2.0, 0.0)
        );
        assert_eq!(
            r1.display_to_image(Point::new(2.0, 0.0), (2, 4)),
            Point::new(0.0, 0.0)
        );
        // R=1 下其余角点：源右上/右下/左下 → 显示 (2,2)/(0,2)/(0,0)
        assert_eq!(
            r1.image_to_display(Point::new(4.0, 0.0), (4, 2)),
            Point::new(2.0, 4.0)
        );
        assert_eq!(
            r1.image_to_display(Point::new(4.0, 2.0), (4, 2)),
            Point::new(0.0, 4.0)
        );
        assert_eq!(
            r1.image_to_display(Point::new(0.0, 2.0), (4, 2)),
            Point::new(0.0, 0.0)
        );

        // 4 档 rotation + flip 的角点映射（4x2 源图）
        let corners = [
            Point::new(0.0, 0.0),
            Point::new(4.0, 0.0),
            Point::new(4.0, 2.0),
            Point::new(0.0, 2.0),
        ];
        // expected[r]：源图 左上/右上/右下/左下 在 rotation=r（无 flip）下的显示角点
        let expected: [[Point; 4]; 4] = [
            [
                Point::new(0.0, 0.0),
                Point::new(4.0, 0.0),
                Point::new(4.0, 2.0),
                Point::new(0.0, 2.0),
            ],
            [
                Point::new(2.0, 0.0),
                Point::new(2.0, 4.0),
                Point::new(0.0, 4.0),
                Point::new(0.0, 0.0),
            ],
            [
                Point::new(4.0, 2.0),
                Point::new(0.0, 2.0),
                Point::new(0.0, 0.0),
                Point::new(4.0, 0.0),
            ],
            [
                Point::new(0.0, 4.0),
                Point::new(0.0, 0.0),
                Point::new(2.0, 0.0),
                Point::new(2.0, 4.0),
            ],
        ];
        for (r, exp) in expected.iter().enumerate() {
            let mut t = ViewTransform::IDENTITY;
            for _ in 0..r {
                t = t.rotate_clockwise();
            }
            assert_eq!(t.rotation(), r as u8);
            assert!(!t.flipped());
            let (dw, dh) = t.display_size((4, 2));
            for (corner, exp_corner) in corners.iter().zip(exp.iter()) {
                assert_eq!(
                    t.image_to_display(*corner, (4, 2)),
                    *exp_corner,
                    "r={r} {corner:?}"
                );
                assert_eq!(
                    t.display_to_image(*exp_corner, (dw, dh)),
                    *corner,
                    "r={r} inverse {exp_corner:?}"
                );
            }
            // flip_h：显示 x 取反（W_disp - x）
            let f = t.flip_horizontal();
            assert!(f.flipped());
            assert_eq!(f.rotation(), t.rotation());
            for (corner, exp_corner) in corners.iter().zip(exp.iter()) {
                let exp_flipped = Point::new(dw as f64 - exp_corner.x, exp_corner.y);
                assert_eq!(
                    f.image_to_display(*corner, (4, 2)),
                    exp_flipped,
                    "flip r={r} {corner:?}"
                );
                assert_eq!(
                    f.display_to_image(exp_flipped, (dw, dh)),
                    *corner,
                    "flip r={r} inverse"
                );
            }
        }

        // 多尺寸、多变换下的往返与范围
        for image_size in [(4u32, 2u32), (7, 3), (100, 20), (1, 1)] {
            for r in 0..4u8 {
                for flip in [false, true] {
                    let mut t = ViewTransform::IDENTITY;
                    for _ in 0..r {
                        t = t.rotate_clockwise();
                    }
                    if flip {
                        t = t.flip_horizontal();
                    }
                    let display_size = t.display_size(image_size);
                    let expected_size = if r % 2 == 1 {
                        (image_size.1, image_size.0)
                    } else {
                        image_size
                    };
                    assert_eq!(display_size, expected_size);
                    let (sw, sh) = (image_size.0 as f64, image_size.1 as f64);
                    let (dw, dh) = (display_size.0 as f64, display_size.1 as f64);
                    for p in [
                        Point::new(0.0, 0.0),
                        Point::new(sw, sh),
                        Point::new(sw * 0.5, sh * 0.5),
                        Point::new(sw * 0.25, sh * 0.75),
                    ] {
                        let d = t.image_to_display(p, image_size);
                        assert!(
                            d.x >= -1e-9 && d.x <= dw + 1e-9,
                            "r={r} flip={flip} {p:?} -> {d:?}"
                        );
                        assert!(
                            d.y >= -1e-9 && d.y <= dh + 1e-9,
                            "r={r} flip={flip} {p:?} -> {d:?}"
                        );
                        assert_point_close(t.display_to_image(d, display_size), p);
                    }
                    for d in [
                        Point::new(0.0, 0.0),
                        Point::new(dw, dh),
                        Point::new(dw * 0.3, dh * 0.6),
                    ] {
                        let p = t.display_to_image(d, display_size);
                        assert!(
                            p.x >= -1e-9 && p.x <= sw + 1e-9,
                            "r={r} flip={flip} {d:?} -> {p:?}"
                        );
                        assert!(
                            p.y >= -1e-9 && p.y <= sh + 1e-9,
                            "r={r} flip={flip} {d:?} -> {p:?}"
                        );
                        assert_point_close(t.image_to_display(p, image_size), d);
                    }
                }
            }
        }
    }

    #[test]
    fn fit_mode_rotation_refits_asymmetric_image() {
        // 100x20 源图 + 200x100 视口：Fit 时 zoom = min(200/100, 100/20) = 2.0，center (50, 10)
        let mut cam = Camera2D::new((100, 20), (200, 100));
        assert_eq!(cam.display_size(), (100, 20));
        assert_eq!(cam.zoom(), 2.0);
        assert_eq!(cam.center(), Point::new(50.0, 10.0));
        assert!(cam.is_at_fit());

        // R：显示 20x100，fit = min(200/20, 100/100) = 1.0，center (10, 50)
        cam.rotate_clockwise();
        assert_eq!(cam.transform().rotation(), 1);
        assert_eq!(cam.display_size(), (20, 100));
        assert_eq!(cam.image_size(), (100, 20));
        assert_eq!(cam.viewport(), (200, 100));
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.center(), Point::new(10.0, 50.0));
        assert!(cam.is_at_fit());
        assert_point_close(
            cam.image_to_screen(Point::new(10.0, 50.0)),
            Point::new(100.0, 50.0),
        );
        assert_invariants(&cam);

        // 再 R：显示 100x20，fit 回到 2.0，center (50, 10)
        cam.rotate_clockwise();
        assert_eq!(cam.transform().rotation(), 2);
        assert_eq!(cam.display_size(), (100, 20));
        assert_eq!(cam.zoom(), 2.0);
        assert_eq!(cam.center(), Point::new(50.0, 10.0));
        assert!(cam.is_at_fit());
        assert_invariants(&cam);

        // L：回到 r=1 的 Fit 状态
        cam.rotate_counter_clockwise();
        assert_eq!(cam.transform().rotation(), 1);
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.center(), Point::new(10.0, 50.0));
        assert!(cam.is_at_fit());

        // H：镜像不改变显示尺寸与 Fit
        cam.flip_horizontal();
        assert!(cam.transform().flipped());
        assert_eq!(cam.transform().rotation(), 1);
        assert_eq!(cam.display_size(), (20, 100));
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.center(), Point::new(10.0, 50.0));
        assert!(cam.is_at_fit());
        assert_invariants(&cam);

        // flipped 状态下 R：canonical rotation 减 1（1 -> 0），显示 100x20 → fit 2.0
        cam.rotate_clockwise();
        assert_eq!(cam.transform().rotation(), 0);
        assert!(cam.transform().flipped());
        assert_eq!(cam.display_size(), (100, 20));
        assert_eq!(cam.zoom(), 2.0);
        assert_eq!(cam.center(), Point::new(50.0, 10.0));
        assert!(cam.is_at_fit());
        assert_invariants(&cam);

        // flipped 状态下 L：canonical rotation 加 1（0 -> 1），显示 20x100 → fit 1.0
        cam.rotate_counter_clockwise();
        assert_eq!(cam.transform().rotation(), 1);
        assert!(cam.transform().flipped());
        assert_eq!(cam.display_size(), (20, 100));
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.center(), Point::new(10.0, 50.0));
        assert!(cam.is_at_fit());

        // V：rotation 1 + 2 = 3 且 flip 取反 → 显示仍为 20x100，fit 1.0
        cam.flip_vertical();
        assert_eq!(cam.transform().rotation(), 3);
        assert!(!cam.transform().flipped());
        assert_eq!(cam.display_size(), (20, 100));
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.center(), Point::new(10.0, 50.0));
        assert!(cam.is_at_fit());
        assert_invariants(&cam);

        // 再 R：rotation 3 + 1 = 0 → 恒等，显示 100x20，fit 2.0
        cam.rotate_clockwise();
        assert_eq!(cam.transform(), ViewTransform::IDENTITY);
        assert_eq!(cam.display_size(), (100, 20));
        assert_eq!(cam.zoom(), 2.0);
        assert_eq!(cam.center(), Point::new(50.0, 10.0));
        assert!(cam.is_at_fit());
        assert_invariants(&cam);
    }

    #[test]
    fn manual_zoom_rotation_maps_center_and_clamps() {
        // 手动缩放 + 拖拽后（非 Fit）旋转：保持 zoom，center 按视觉操作映射，再钳制
        let mut cam = standard_camera();
        cam.zoom_at(Point::new(500.0, 400.0), 2.0); // zoom 0.5, center (2000, 1500)
        cam.pan_by(Point::new(100.0, 60.0)); // center (1800, 1380)
        assert_eq!(cam.zoom(), 0.5);
        assert_point_close(cam.center(), Point::new(1800.0, 1380.0));
        assert!(!cam.is_at_fit());

        cam.rotate_clockwise();
        assert_eq!(cam.transform().rotation(), 1);
        assert!(!cam.transform().flipped());
        assert_eq!(cam.zoom(), 0.5);
        assert_eq!(cam.display_size(), (3000, 4000));
        // CW: (H_old - y, x) = (3000 - 1380, 1800) = (1620, 1800)，在新边界内
        assert_point_close(cam.center(), Point::new(1620.0, 1800.0));
        assert!(!cam.is_at_fit());
        assert_invariants(&cam);

        cam.rotate_clockwise(); // r=2，显示 4000x3000
        assert_eq!(cam.transform().rotation(), 2);
        // (4000 - 1800, 1620) = (2200, 1620)
        assert_point_close(cam.center(), Point::new(2200.0, 1620.0));
        assert_invariants(&cam);

        // 视觉序列 R, R, H, V 回到恒等变换与原 center
        cam.flip_horizontal();
        assert_eq!(cam.transform().rotation(), 2);
        assert!(cam.transform().flipped());
        // H: (W_old - x, y) = (4000 - 2200, 1620)
        assert_point_close(cam.center(), Point::new(1800.0, 1620.0));
        assert_invariants(&cam);
        cam.flip_vertical();
        assert_eq!(cam.transform(), ViewTransform::IDENTITY);
        // V: (x, H_old - y) = (1800, 3000 - 1620)
        assert_point_close(cam.center(), Point::new(1800.0, 1380.0));
        assert_eq!(cam.zoom(), 0.5);
        assert_invariants(&cam);

        // 映射后越界 → 按新显示尺寸钳制
        let mut cam = standard_camera();
        cam.zoom_at(Point::new(500.0, 400.0), 2.0); // zoom 0.5, center (2000, 1500)
        cam.pan_by(Point::new(100000.0, 100000.0)); // 拖到左上最小边界 (1000, 800)
        assert_point_close(cam.center(), Point::new(1000.0, 800.0));
        cam.rotate_clockwise();
        assert_eq!(cam.zoom(), 0.5);
        // CW 映射 = (3000 - 800, 1000) = (2200, 1000)；新显示 3000x4000 下 x ∈ [1000, 2000]
        // → x 钳制为 2000，y = 1000 保持
        assert_point_close(cam.center(), Point::new(2000.0, 1000.0));
        assert_invariants(&cam);
    }

    #[test]
    fn one_to_one_anchor_and_bounds_under_transform() {
        let mut cam = standard_camera();
        cam.rotate_clockwise(); // 显示 3000x4000，Fit = min(1000/3000, 800/4000) = 0.2
        assert_eq!(cam.zoom(), 0.2);
        assert_eq!(cam.center(), Point::new(1500.0, 2000.0));
        assert!(cam.is_at_fit());
        // 显示中心 (1500, 2000) 对应源图像中心 (2000, 1500)
        let center_source = cam
            .transform()
            .display_to_image(cam.center(), cam.display_size());
        assert_point_close(center_source, Point::new(2000.0, 1500.0));

        // 1:1 锚点缩放：锚点下显示坐标与源图像坐标都不变
        let anchor = Point::new(400.0, 300.0);
        let display_before = cam.screen_to_image(anchor);
        assert_point_close(display_before, Point::new(1000.0, 1500.0));
        let source_before = screen_to_source(&cam, anchor);
        assert_point_close(source_before, Point::new(1500.0, 2000.0));
        cam.actual_size_now(anchor);
        assert_eq!(cam.zoom(), 1.0);
        // 目标 center = 锚点显示坐标 (1000, 1500) + (视口中心 - 锚点) = (1100, 1600)
        assert_eq!(cam.center(), Point::new(1100.0, 1600.0));
        assert_point_close(cam.screen_to_image(anchor), display_before);
        assert_point_close(screen_to_source(&cam, anchor), source_before);
        // 1:1 下 1 显示像素 = 1 物理像素（方向仍是显示轴）
        assert_eq!(
            cam.image_to_screen(Point::new(1100.0, 1600.0)),
            Point::new(500.0, 400.0)
        );
        assert_eq!(
            cam.image_to_screen(Point::new(1101.0, 1600.0)),
            Point::new(501.0, 400.0)
        );
        assert_eq!(
            cam.image_to_screen(Point::new(1100.0, 1601.0)),
            Point::new(500.0, 401.0)
        );
        assert_invariants(&cam);

        // 1:1 边界钳制：锚点在视口左上角，center 被钳到显示边界 (500, 400)
        let mut cam = standard_camera();
        cam.rotate_clockwise();
        cam.actual_size_now(Point::new(0.0, 0.0));
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.center(), Point::new(500.0, 400.0));
        assert_point_close(
            cam.image_to_screen(Point::new(0.0, 0.0)),
            Point::new(0.0, 0.0),
        );
        assert_invariants(&cam);

        // 缩放锚点（r=1，Fit 0.2 → 0.5）：锚点下显示坐标保持
        let mut cam = standard_camera();
        cam.rotate_clockwise();
        let anchor = Point::new(400.0, 300.0);
        let display_before = cam.screen_to_image(anchor);
        assert_point_close(display_before, Point::new(1000.0, 1500.0));
        cam.zoom_at(anchor, 2.5);
        assert_eq!(cam.zoom(), 0.5);
        assert_point_close(cam.screen_to_image(anchor), display_before);
        assert_point_close(cam.center(), Point::new(1200.0, 1700.0));
        assert_invariants(&cam);
    }

    #[test]
    fn pan_zoom_and_viewport_use_display_geometry_under_transform() {
        let mut cam = standard_camera();
        cam.rotate_clockwise(); // 显示 3000x4000，Fit = 0.2，center (1500, 2000)
        assert_eq!(cam.display_size(), (3000, 4000));
        assert_eq!(cam.zoom(), 0.2);

        // 1:1，锚点为视口中心 → center 不变
        cam.actual_size_now(Point::new(500.0, 400.0));
        assert_eq!(cam.zoom(), 1.0);
        assert_eq!(cam.center(), Point::new(1500.0, 2000.0));

        // 拖拽方向与 1:1 边界均基于显示尺寸 3000x4000
        cam.pan_by(Point::new(100.0, 50.0));
        assert_point_close(cam.center(), Point::new(1400.0, 1950.0));
        cam.pan_by(Point::new(100000.0, 100000.0));
        assert_point_close(cam.center(), Point::new(500.0, 400.0));
        assert_point_close(
            cam.image_to_screen(Point::new(0.0, 0.0)),
            Point::new(0.0, 0.0),
        );
        cam.pan_by(Point::new(-100000.0, -100000.0));
        assert_point_close(cam.center(), Point::new(2500.0, 3600.0));
        assert_point_close(
            cam.image_to_screen(Point::new(3000.0, 4000.0)),
            Point::new(1000.0, 800.0),
        );
        assert_invariants(&cam);

        // 缩放基于显示尺寸：fit_zoom = 0.2；以视口中心缩放时 center 不变
        cam.zoom_at(Point::new(500.0, 400.0), 2.0);
        assert_eq!(cam.zoom(), 2.0);
        assert_eq!(cam.center(), Point::new(2500.0, 3600.0));
        assert_close(cam.fit_zoom(), 0.2);
        assert!(!cam.is_at_fit());
        assert_invariants(&cam);

        // 视口变化：按显示尺寸 3000x4000 钳制（zoom 2.0）
        cam.set_viewport((1000, 2000));
        assert_eq!(cam.viewport(), (1000, 2000));
        assert_eq!(cam.zoom(), 2.0);
        assert_eq!(cam.center(), Point::new(2500.0, 3500.0));
        assert_invariants(&cam);
    }

    #[test]
    fn animation_targets_use_display_size_under_transform() {
        let mut cam = standard_camera();
        cam.rotate_clockwise(); // Fit 0.2，center (1500, 2000)
        let anchor = Point::new(400.0, 300.0);
        let display_before = cam.screen_to_image(anchor);
        assert_point_close(display_before, Point::new(1000.0, 1500.0));

        cam.animate_to_actual(anchor);
        assert!(cam.is_animating());
        assert!(!cam.tick(Duration::from_millis(120)));
        assert_eq!(cam.zoom(), 1.0);
        // 目标：center = (1000 + (500 - 400), 1500 + (400 - 300)) = (1100, 1600)
        assert_eq!(cam.center(), Point::new(1100.0, 1600.0));
        assert_point_close(cam.screen_to_image(anchor), display_before);
        assert_invariants(&cam);

        // 1:1 → Fit：目标 zoom = 0.2（显示尺寸 3000x4000），center = 显示中心
        cam.animate_to_fit();
        assert!(cam.is_animating());
        assert!(!cam.tick(Duration::from_millis(120)));
        assert_eq!(cam.zoom(), 0.2);
        assert_eq!(cam.center(), Point::new(1500.0, 2000.0));
        assert!(cam.is_at_fit());
        assert_invariants(&cam);
    }

    #[test]
    fn transform_operations_cancel_animation() {
        // 动画中途变换：取消动画，保持当前 zoom，映射 center 并按新显示尺寸钳制
        let mut cam = standard_camera();
        cam.zoom_at(Point::new(500.0, 400.0), 2.0); // zoom 0.5, center (2000, 1500)
        cam.pan_by(Point::new(100.0, 60.0)); // center (1800, 1380)
        cam.animate_to_fit();
        assert!(cam.is_animating());
        assert!(cam.tick(Duration::from_millis(20)));
        let eased = (1.0 - 2f64.powf(-10.0 / 6.0)) / (1.0 - 2f64.powf(-10.0));
        let z = 0.5 * 0.5f64.powf(eased);
        let c = Point::new(1800.0 + 200.0 * eased, 1380.0 + 120.0 * eased);
        assert_close(cam.zoom(), z);
        assert_point_close(cam.center(), c);
        assert!(!cam.is_at_fit());

        cam.rotate_clockwise();
        assert!(!cam.is_animating());
        assert_eq!(cam.zoom(), z);
        assert_eq!(cam.transform().rotation(), 1);
        assert_eq!(cam.display_size(), (3000, 4000));
        // 映射后的 x = 3000 - c.y ≈ 1537.7；新显示宽 3000*z ≈ 932.5 < 视口宽 1000，
        // 因此横向居中为 1500；纵向映射值 c.x 在新边界内，保持不变。
        assert!(3000.0 * z < 1000.0);
        assert!((3000.0 - c.y - 1500.0).abs() > 1.0);
        assert_point_close(cam.center(), Point::new(1500.0, c.x));
        assert_invariants(&cam);
        let after = cam.center();
        assert!(!cam.tick(Duration::from_millis(500)));
        assert_eq!(cam.zoom(), z);
        assert_eq!(cam.center(), after);

        // 从 Fit 发起动画后立即变换：变换前 is_at_fit() 为真 → 保持 Fit（取消动画并重新适配）
        let mut cam = standard_camera();
        cam.animate_to_actual(Point::new(300.0, 200.0));
        assert!(cam.is_animating());
        cam.rotate_clockwise();
        assert!(!cam.is_animating());
        assert!(cam.is_at_fit());
        assert_eq!(cam.transform().rotation(), 1);
        // 4000x3000 旋转后显示 3000x4000：fit = min(1000/3000, 800/4000) = 0.2
        assert_close(cam.zoom(), 0.2);
        assert_eq!(cam.center(), Point::new(1500.0, 2000.0));
        assert_invariants(&cam);

        // 每种变换操作都取消动画（H / V / L）
        for op in 0..3 {
            let mut cam = standard_camera();
            cam.zoom_at(Point::new(500.0, 400.0), 2.0);
            cam.pan_by(Point::new(100.0, 60.0));
            cam.animate_to_fit();
            assert!(cam.tick(Duration::from_millis(30)));
            assert!(cam.is_animating());
            match op {
                0 => cam.flip_horizontal(),
                1 => cam.flip_vertical(),
                _ => cam.rotate_counter_clockwise(),
            }
            assert!(!cam.is_animating(), "操作 {op} 未取消动画");
            let c = cam.center();
            assert!(!cam.tick(Duration::from_millis(500)));
            assert_eq!(cam.center(), c);
            assert_invariants(&cam);
        }
    }

    #[test]
    fn transformed_coordinates_roundtrip_and_source_mapping() {
        // 任意变换下：屏幕 ↔ 显示 ↔ 源图像 往返一致；源角点映射到显示矩形四角。
        for r in 0..4u8 {
            for flip in [false, true] {
                let mut cam = standard_camera();
                for _ in 0..r {
                    cam.rotate_clockwise();
                }
                if flip {
                    cam.flip_horizontal();
                }
                assert_eq!(cam.transform().rotation(), r);
                assert_eq!(cam.transform().flipped(), flip);
                let (dw, dh) = cam.display_size();
                let expected_display = if r % 2 == 1 {
                    (3000, 4000)
                } else {
                    (4000, 3000)
                };
                assert_eq!((dw, dh), expected_display);

                // 放大并平移，确保非 Fit 状态
                cam.zoom_at(Point::new(320.0, 210.0), 2.5);
                cam.pan_by(Point::new(37.0, -23.0));
                assert!(!cam.is_at_fit());
                assert_invariants(&cam);

                for screen in [
                    Point::new(0.0, 0.0),
                    Point::new(123.0, 456.0),
                    Point::new(999.0, 799.0),
                    Point::new(500.0, 400.0),
                    Point::new(37.5, 612.25),
                ] {
                    let display = cam.screen_to_image(screen);
                    assert_point_close(cam.image_to_screen(display), screen);
                    let source = screen_to_source(&cam, screen);
                    assert_point_close(source_to_screen(&cam, source), screen);
                    let display_again = cam.transform().image_to_display(source, cam.image_size());
                    assert_point_close(display_again, display);
                    assert_point_close(
                        cam.transform()
                            .display_to_image(display, cam.display_size()),
                        source,
                    );
                }

                // 源图 4 个角点在显示坐标中必须是显示矩形的 4 个角
                let source_corners = [
                    Point::new(0.0, 0.0),
                    Point::new(4000.0, 0.0),
                    Point::new(4000.0, 3000.0),
                    Point::new(0.0, 3000.0),
                ];
                for corner in source_corners {
                    let display = cam.transform().image_to_display(corner, cam.image_size());
                    let on_x = display.x.abs() < 1e-9 || (display.x - dw as f64).abs() < 1e-9;
                    let on_y = display.y.abs() < 1e-9 || (display.y - dh as f64).abs() < 1e-9;
                    assert!(
                        on_x && on_y,
                        "源角点 {corner:?} 未映射到显示角点：{display:?}"
                    );
                    assert_point_close(
                        source_to_screen(&cam, corner),
                        cam.image_to_screen(display),
                    );
                }
            }
        }
    }
}
