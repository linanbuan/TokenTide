//! Paint on demand into a short-lived premultiplied BGRA surface.
use super::*;
use crate::stats::{date, AGENTS};
use chrono::{Days, Local};

pub unsafe fn icon(instance: HINSTANCE) -> HICON {
    let mut bits = [0u32; 32 * 32];
    for y in 0..32i32 {
        for x in 0..32i32 {
            let i = ((31 - y) * 32 + x) as usize;
            if (x - 16).pow(2) + (y - 16).pow(2) < 245 {
                bits[i] = 0xff087b78;
            }
            for (a, h) in [(7, 10), (14, 18), (21, 14)] {
                if (a..a + 4).contains(&x) && (24 - h..24).contains(&y) {
                    bits[i] = 0xffe5fff5;
                }
            }
        }
    }
    CreateIcon(
        instance,
        32,
        32,
        1,
        32,
        [0; 128].as_ptr(),
        bits.as_ptr().cast(),
    )
}

struct Palette {
    bg: u32,
    fg: u32,
    sub: u32,
    accent: u32,
    tint: u32,
    line: u32,
    warning: u32,
}
const LIGHT: Palette = Palette {
    bg: 0xf5fafb,
    fg: 0x122639,
    sub: 0x526678,
    accent: 0x007769,
    tint: 0xd8f2ec,
    line: 0xd3e1e5,
    warning: 0xb26112,
};
const DARK: Palette = Palette {
    bg: 0x080e1c,
    fg: 0xe7eefc,
    sub: 0xa2afc6,
    accent: 0x50d6ff,
    tint: 0x17334c,
    line: 0x34435a,
    warning: 0xffb154,
};
fn bgr(v: u32) -> u32 {
    v.swap_bytes() >> 8
}
struct Canvas {
    dc: HDC,
    dpi: i32,
    p: Palette,
    wallpaper: bool,
}
impl Canvas {
    fn scale(&self, v: i32) -> i32 {
        px(v, self.dpi)
    }
    fn rect(&self, x: i32, y: i32, w: i32, h: i32) -> RECT {
        RECT {
            left: self.scale(x),
            top: self.scale(y),
            right: self.scale(x + w),
            bottom: self.scale(y + h),
        }
    }
    fn block(&self, x: i32, y: i32, w: i32, h: i32, r: i32, color: u32) {
        unsafe {
            let b = CreateSolidBrush(bgr(color));
            let rect = self.rect(x, y, w, h);
            if r == 0 {
                FillRect(self.dc, &rect, b);
            } else {
                let old = SelectObject(self.dc, b);
                let pen = SelectObject(self.dc, GetStockObject(NULL_PEN));
                let d = self.scale(r * 2);
                RoundRect(self.dc, rect.left, rect.top, rect.right, rect.bottom, d, d);
                SelectObject(self.dc, pen);
                SelectObject(self.dc, old);
            }
            DeleteObject(b);
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn label(&self, text: &str, x: i32, y: i32, w: i32, h: i32, size: i32, color: u32, align: u32) {
        unsafe {
            let face = if text.is_ascii() {
                "Segoe UI"
            } else {
                "Microsoft YaHei UI"
            };
            let weight = if size < 0 || self.wallpaper { 600 } else { 400 };
            let f = CreateFontW(
                -self.scale(size.abs()),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                0,
                0,
                ANTIALIASED_QUALITY as u32,
                0,
                wide(face).as_ptr(),
            );
            let old = SelectObject(self.dc, f);
            SetTextColor(self.dc, bgr(color));
            let mut rect = self.rect(x, y, w, h);
            let text = wide(text);
            DrawTextW(
                self.dc,
                text.as_ptr(),
                -1,
                &mut rect,
                DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS | align,
            );
            SelectObject(self.dc, old);
            DeleteObject(f);
        }
    }
    fn dot(&self, x: i32, y: i32, color: u32) {
        self.block(x, y, 9, 9, 5, color);
    }
    fn indicator(&self, s: &State) -> u32 {
        let data = &s.data;
        if data.volatile || data.sources.iter().any(|v| v.failed != 0) {
            self.p.warning
        } else if data.updated.is_empty() {
            self.p.sub
        } else if (self.wallpaper && s.pref.light_ink) || (!self.wallpaper && s.dark) {
            0x51ffbb
        } else {
            0x00644d
        }
    }
    fn header_dots(&self, s: &State, mut draw: impl FnMut(i32, i32, i32, u32)) {
        draw(20, 21, 9, self.indicator(s));
        if !s.open {
            for i in 0..3 {
                draw(281 + i * 7, 23, 4, self.p.sub);
            }
        }
    }
    fn head(&self, s: &State) {
        let p = &self.p;
        let data = &s.data;
        let waiting = data.updated.is_empty();
        let status = if data.volatile {
            "账本异常"
        } else if waiting {
            "正在索引"
        } else {
            &data.updated
        };
        if !self.wallpaper {
            self.header_dots(s, |x, y, d, color| {
                self.block(x, y, d, d, (d + 1) / 2, color)
            });
        }
        self.label(
            if s.open { "用量明细" } else { "Token Tide" },
            37,
            11,
            118,
            28,
            -14,
            p.fg,
            0,
        );
        if s.open {
            self.label(status, 318, 11, 99, 28, 13, p.sub, DT_RIGHT);
            self.block(442, 11, 53, 29, 9, p.tint);
            self.label("收起", 442, 11, 52, 28, -12, p.accent, DT_CENTER);
        } else {
            self.label(status, 157, 11, 109, 28, 13, p.sub, DT_RIGHT);
        }
    }
    fn card(&self, s: &State) {
        let p = &self.p;
        let [today, month, all] = s.data.totals;
        let count = |v: u64| {
            if s.data.updated.is_empty() {
                "—".to_owned()
            } else {
                number(v)
            }
        };
        let big = count(today.total);
        let size = match big.len() {
            0..=10 if self.wallpaper => 40,
            0..=10 => 45,
            11..=13 => 38,
            14..=16 => 31,
            _ => 23,
        };
        self.label(&big, 10, 35, 300, 58, -size, p.accent, DT_CENTER);
        self.label("今日 Token 用量", 10, 90, 300, 22, 14, p.sub, DT_CENTER);
        self.label("缓存命中率", 12, 124, 128, 23, 14, p.sub, DT_CENTER);
        self.label("本月累计", 142, 124, 166, 23, 14, p.sub, DT_CENTER);
        self.label(&today.rate(), 12, 145, 128, 29, -20, p.warning, DT_CENTER);
        let monthly = count(month.total);
        let size = match monthly.len() {
            0..=11 => 20,
            12..=14 => 18,
            _ => 14,
        };
        self.label(&monthly, 142, 145, 166, 29, -size, p.warning, DT_CENTER);
        self.label(
            &format!("历史总计   {}", count(all.total)),
            12,
            181,
            296,
            27,
            14,
            p.sub,
            DT_CENTER,
        );
    }
    fn week(&self, s: &State) {
        let p = &self.p;
        self.label("近 7 日用量", 21, 269, 180, 22, -13, p.fg, 0);
        let today = Local::now().date_naive();
        let days: [_; 7] = std::array::from_fn(|i| today - Days::new(6 - i as u64));
        let usage = days.map(|d| s.data.daily.get(&date(d)).map_or(0, |u| u.total));
        let high = usage.iter().copied().max().unwrap_or(0).max(1);
        for (i, d) in days.iter().enumerate() {
            let x = 20 + 68 * i as i32;
            let h = (usage[i] as f64 / high as f64 * 58.).round() as i32;
            self.block(x + 6, 357, 56, 1, 0, p.line);
            if h > 0 {
                self.block(
                    x + 9,
                    358 - h,
                    50,
                    h,
                    3,
                    if i == 6 {
                        p.accent
                    } else {
                        if s.dark {
                            0x3a887f
                        } else {
                            0x8fcdc1
                        }
                    },
                );
            }
            self.label(
                &d.format("%m/%d").to_string(),
                x,
                359,
                68,
                23,
                12,
                p.sub,
                DT_CENTER,
            );
        }
    }
    fn panel(&self, s: &State) {
        let p = &self.p;
        for (i, title) in ["总览", "分日", "Agent", "模型", "数据源"]
            .iter()
            .enumerate()
        {
            let x = 16 + 96 * i as i32;
            let active = s.tab == i;
            if active {
                self.block(x, 54, 95, 34, 9, p.tint)
            }
            self.label(
                title,
                x,
                54,
                95,
                33,
                -14,
                if active { p.accent } else { p.sub },
                DT_CENTER,
            );
        }
        if s.tab == 4 {
            self.label("本地记录", 21, 99, 140, 30, -13, p.sub, 0);
            self.label("历史用量", 346, 99, 146, 30, 13, p.sub, DT_RIGHT);
            for (i, src) in s.data.sources.iter().enumerate() {
                let y = 132 + 46 * i as i32;
                self.block(20, y, 474, 1, 0, p.line);
                self.dot(
                    21,
                    y + 18,
                    if src.failed > 0 {
                        p.warning
                    } else if src.usage.total > 0 {
                        p.accent
                    } else {
                        p.sub
                    },
                );
                self.label(AGENTS[i], 38, y, 104, 46, -14, p.fg, 0);
                let status = if src.retained > 0 && src.skipped > 0 {
                    format!("留存 {} 份 · 跳过 {} 条", src.retained, src.skipped)
                } else {
                    src.status()
                };
                self.label(&status, 145, y, 209, 46, 13, p.sub, 0);
                self.label(
                    &if src.usage.total == 0 {
                        "—".to_owned()
                    } else {
                        number(src.usage.total)
                    },
                    351,
                    y,
                    141,
                    46,
                    -14,
                    p.fg,
                    DT_RIGHT,
                );
            }
            self.label(
                "已入账的用量会保留，删除原会话不会清空历史。",
                21,
                326,
                473,
                29,
                13,
                p.accent,
                0,
            );
            self.label(
                "跳过无精确用量或不兼容的记录，不做估算。",
                21,
                356,
                473,
                25,
                12,
                p.sub,
                0,
            );
        } else {
            if matches!(s.tab, 2 | 3) {
                for (i, title) in ["今日", "本月", "历史"].iter().enumerate() {
                    let x = 312 + 61 * i as i32;
                    if s.period == i {
                        self.block(x, 99, 60, 29, 8, p.tint)
                    }
                    self.label(
                        title,
                        x,
                        99,
                        60,
                        29,
                        13,
                        if s.period == i { p.accent } else { p.sub },
                        DT_CENTER,
                    );
                }
            }
            let rows = s.items();
            let title = match s.tab {
                0 => "用量与缓存",
                1 => "每日用量 · 按日期倒序",
                3 => "按用量排序 · 点击行查看完整信息",
                _ => "按用量排序",
            };
            self.label(title, 20, 99, 275, 28, -13, p.fg, 0);
            let models = s.tab == 3;
            self.label(
                ["周期", "日期", "Agent", "模型"][s.tab],
                21,
                130,
                158,
                28,
                12,
                p.sub,
                0,
            );
            if models {
                self.label("所属 Agent", 217, 130, 91, 28, 12, p.sub, 0);
                self.label("Token 用量", 306, 130, 107, 28, 12, p.sub, DT_RIGHT);
            } else {
                self.label("Token 用量", 165, 130, 122, 28, 12, p.sub, DT_RIGHT);
                self.label("命中 Token", 289, 130, 121, 28, 12, p.sub, DT_RIGHT);
            }
            self.label("命中率", 411, 130, 82, 28, 12, p.sub, DT_RIGHT);
            for (i, (name, u, agent)) in rows.iter().skip(s.scroll).take(ROWS).enumerate() {
                let y = 158 + i as i32 * 32;
                self.block(20, y, 474, 1, 0, p.line);
                self.label(name, 21, y, if models { 191 } else { 148 }, 32, 13, p.fg, 0);
                if models {
                    self.label(agent, 217, y, 90, 32, 13, p.sub, 0);
                    self.label(&number(u.total), 307, y, 106, 32, -13, p.fg, DT_RIGHT);
                } else {
                    self.label(&number(u.total), 170, y, 117, 32, -14, p.fg, DT_RIGHT);
                    self.label(&u.cached(), 290, y, 120, 32, 14, p.fg, DT_RIGHT);
                }
                self.label(&u.rate(), 414, y, 79, 32, -14, p.accent, DT_RIGHT);
            }
            if rows.is_empty() {
                self.label("此时段暂无精确用量", 20, 200, 474, 70, 15, p.sub, DT_CENTER)
            }
            if s.tab == 0 {
                self.week(s)
            }
            if rows.len() > ROWS {
                self.label(
                    &format!(
                        "{}–{} / {}",
                        s.scroll + 1,
                        (s.scroll + ROWS).min(rows.len()),
                        rows.len()
                    ),
                    270,
                    394,
                    126,
                    32,
                    12,
                    p.sub,
                    DT_RIGHT,
                );
                for (x, t) in [(406, "‹"), (454, "›")] {
                    self.block(x, 394, 40, 32, 8, p.tint);
                    self.label(t, x, 391, 40, 34, 21, p.accent, DT_CENTER)
                }
            }
        }
        let (msg, col) = if s.data.volatile {
            ("账本异常，暂未更新", p.warning)
        } else if s.tab == 4 {
            ("仅本机统计 · 不保存对话正文", p.sub)
        } else if s.data.warning() && s.tab == 0 {
            ("部分记录未计入，详见「数据源」", p.warning)
        } else {
            ("* 仅统计有缓存字段的输入", p.sub)
        };
        self.label(msg, 21, 393, 261, 32, 12, col, 0);
    }
}

// Recover GDI grayscale coverage on the contrasting matte. Each output pixel
// depends only on its own coverage, never on neighboring strokes.
fn wallpaper_ink(pixels: &mut [u32], width: usize, light_ink: bool, pass: bool) {
    let height = pixels.len() / width;
    let matte = if light_ink { 0 } else { 0x00ffffff };
    for (y, row) in pixels.chunks_exact_mut(width).enumerate() {
        let draggable = !pass && y >= 8 && y + 8 < height;
        for (x, p) in row.iter_mut().enumerate() {
            let ink = (*p ^ matte) & 0x00ffffff;
            if ink == 0 {
                // A zero-alpha pixel passes clicks through the layered window.
                *p = u32::from(draggable && x >= 8 && x + 8 < width) << 24;
                continue;
            }
            let alpha = (ink & 255).max((ink >> 8) & 255).max(ink >> 16);
            let rgb = if light_ink {
                ink
            } else {
                alpha * 0x010101 - ink
            };
            *p = (alpha << 24) | rgb;
        }
    }
}

// Snap each dot to a square of physical pixels. Only the outermost pixel
// needs partial coverage, independent of the display scale.
fn wallpaper_dot(pixels: &mut [u32], width: usize, left: i32, top: i32, d: i32, color: u32) {
    let radius = d as f32 * 0.5;
    let height = pixels.len() / width;
    for y in top.max(0)..(top + d).min(height as i32) {
        for x in left.max(0)..(left + d).min(width as i32) {
            let dx = (x - left) as f32 + 0.5 - radius;
            let dy = (y - top) as f32 + 0.5 - radius;
            let coverage = (radius + 0.5 - (dx * dx + dy * dy).sqrt()).clamp(0.0, 1.0);
            let a = (coverage * 255.0).round() as u32;
            if a != 0 {
                let channel = |n: u32| ((((color >> n) & 255) * a + 127) / 255) << n;
                pixels[y as usize * width + x as usize] =
                    (a << 24) | channel(16) | channel(8) | channel(0);
            }
        }
    }
}

pub unsafe fn draw(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let screen = BeginPaint(hwnd, &mut ps);
    let mut r = RECT::default();
    GetClientRect(hwnd, &mut r);
    let (w, h) = (r.right, r.bottom);
    let dc = CreateCompatibleDC(screen);
    let mut info = BITMAPINFO::default();
    info.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w,
        biHeight: -h,
        biPlanes: 1,
        biBitCount: 32,
        ..zeroed()
    };
    let mut bits = null_mut();
    let surface = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
    if !surface.is_null() {
        let old = SelectObject(dc, surface);
        SetBkMode(dc, TRANSPARENT as i32);
        let wallpaper = state(|s| s.layered && !s.open && s.pref.wallpaper());
        state(|s| {
            let mut palette = if s.dark { DARK } else { LIGHT };
            if wallpaper {
                if s.pref.light_ink {
                    palette.bg = 0;
                    palette.fg = 0xffffff;
                    palette.sub = 0xf4f6ff;
                    palette.accent = 0xedf5ff;
                    palette.warning = 0xc5e9ff;
                } else {
                    palette.bg = 0xffffff;
                    palette.fg = 0x000e23;
                    palette.sub = 0x000e23;
                    palette.accent = 0x001c46;
                    palette.warning = 0x002f44;
                }
            }
            let c = Canvas {
                dc,
                dpi: s.dpi,
                p: palette,
                wallpaper,
            };
            let bg = c.p.bg;
            let len = (w * h) as usize;
            std::slice::from_raw_parts_mut(bits.cast::<u32>(), len).fill(bg);
            c.head(s);
            if s.open {
                c.panel(s)
            } else {
                c.card(s)
            }
            GdiFlush();
            if wallpaper {
                let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), len);
                wallpaper_ink(pixels, w as usize, s.pref.light_ink, s.pref.pass);
                c.header_dots(s, |x, y, d, color| {
                    wallpaper_dot(
                        pixels,
                        w as usize,
                        c.scale(x),
                        c.scale(y),
                        c.scale(d),
                        color,
                    );
                });
                return;
            }
            let tint = if s.glass || s.layered {
                let a = if s.glass {
                    188
                } else if s.open {
                    238
                } else {
                    s.pref.opacity.clamp(40, 100) as u32 * 255 / 100
                };
                let scale = |n: u32| ((bg >> n) & 255) * a / 255;
                (a << 24) | (scale(16) << 16) | (scale(8) << 8) | scale(0)
            } else {
                bg | 0xff000000
            };
            for pixel in std::slice::from_raw_parts_mut(bits.cast::<u32>(), len) {
                *pixel = if *pixel == bg {
                    tint
                } else {
                    *pixel | 0xff000000
                };
            }
        });
        if state(|s| s.layered) {
            let (dpi, dark) = state(|s| (s.dpi, s.dark));
            let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (w * h) as usize);
            if !wallpaper {
                round_frame(
                    pixels,
                    w,
                    h,
                    px(16, dpi),
                    if dark { 0xff32435f } else { 0xffbfd1da },
                );
            }
            #[cfg(test)]
            FRAME.with(|frame| *frame.borrow_mut() = pixels.to_vec());
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let presented = UpdateLayeredWindow(
                hwnd,
                null_mut(),
                null(),
                &SIZE { cx: w, cy: h },
                dc,
                &POINT::default(),
                0,
                &blend,
                ULW_ALPHA,
            );
            if presented == 0 {
                // Keep the text readable if layered composition is unavailable.
                let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
                SetWindowLongPtrW(
                    hwnd,
                    GWL_EXSTYLE,
                    (style & !(WS_EX_LAYERED | WS_EX_TRANSPARENT)) as isize,
                );
                state(|s| {
                    s.layered = false;
                    s.pref.pass = false;
                });
                InvalidateRect(hwnd, null(), 0);
            }
        } else {
            BitBlt(screen, 0, 0, w, h, dc, 0, 0, SRCCOPY);
        }
        SelectObject(dc, old);
        DeleteObject(surface);
    }
    DeleteDC(dc);
    EndPaint(hwnd, &ps);
}

#[cfg(test)]
thread_local! {pub(super) static FRAME: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };}

#[test]
fn wallpaper_edges_are_local() {
    // An isolated half-covered stroke must not light up neighboring pixels.
    for light in [true, false] {
        let mut surface = [if light { 0 } else { 0xffffff }; 25];
        surface[12] = if light { 0x808080 } else { 0x7f7f7f };
        wallpaper_ink(&mut surface, 5, light, true);
        assert_eq!(surface[12], if light { 0x80808080 } else { 0x80000000 });
        assert_eq!(surface.iter().filter(|&&p| p != 0).count(), 1);
    }
    // The 4-DIP menu dot occupies six physical pixels at 150% scaling.
    let mut dot = [0u32; 64];
    wallpaper_dot(&mut dot, 8, 1, 1, px(4, 144), 0xffffff);
    assert_eq!(dot[3 * 8 + 3], 0xffffffff);
    assert!(dot.iter().any(|&p| (1..255).contains(&(p >> 24))));
    for (i, &p) in dot.iter().enumerate() {
        let (x, y) = (i % 8, i / 8);
        if x == 0 || x == 7 || y == 0 || y == 7 {
            assert_eq!(p, 0);
        }
        assert_eq!(p, dot[(7 - y) * 8 + x]);
        assert_eq!(p, dot[x * 8 + y]);
    }
}

// The transparent corners are also excluded from Win32 hit testing.
fn round_frame(pixels: &mut [u32], w: i32, h: i32, r: i32, border: u32) {
    for y in 0..h {
        let edge = y.min(h - 1 - y);
        if edge >= r {
            pixels[(y * w) as usize] = border;
            pixels[(y * w + w - 1) as usize] = border;
            continue;
        }
        for x in 0..w {
            let dx = (r - 1 - x.min(w - 1 - x)).max(0);
            let dy = r - 1 - edge;
            let d = dx * dx + dy * dy;
            let k = (y * w + x) as usize;
            if d >= r * r {
                pixels[k] = 0
            } else if d >= (r - 1) * (r - 1) {
                pixels[k] = border
            }
        }
    }
}
