//! Tray icons drawn in code: 32x32 RGBA, 4x4 supersampled, one design per tray state (docs/05 section 2):
//! the app icon without its red recording dot (idle, D82), red dot with a soft 1.2 s pulse (recording), amber pause
//! bars, blue arrow with a progress ring (uploading), grey crossed-out cloud with the queue count (offline), red
//! warning triangle.

use audio_pipeline::ipc::TrayState;

use crate::tray_state::TrayView;

/// Icon edge in pixels (Windows scales it to the tray size of the current DPI).
pub const ICON_SIZE: u32 = 32;
/// Frames of the recording pulse.
pub const PULSE_FRAMES: usize = 8;
/// Frame interval: 8 frames per 1.2 s, below the 15 fps cap of docs/05 section 8.
pub const PULSE_FRAME_MS: u64 = 150;

const REC: [u8; 3] = [0xdc, 0x26, 0x26];
const REC_PULSE: [u8; 3] = [0xfb, 0x2c, 0x36];
const AMBER: [u8; 3] = [0xf5, 0x9e, 0x0b];
const BLUE: [u8; 3] = [0x00, 0x66, 0xcc];
const GREY: [u8; 3] = [0x6b, 0x72, 0x80];
const TRACK: [u8; 3] = [0xcb, 0xd5, 0xe1];
const WHITE: [u8; 3] = [0xff, 0xff, 0xff];
const BADGE: [u8; 3] = [0x37, 0x41, 0x51];
const SUPERSAMPLE: usize = 4;

/// 3x5 bitmap digits 0-9 and `+` (rows top to bottom, bit 2 = left column).
const GLYPHS: [[u8; 5]; 11] = [
    [0b111, 0b101, 0b101, 0b101, 0b111],
    [0b010, 0b110, 0b010, 0b010, 0b111],
    [0b111, 0b001, 0b111, 0b100, 0b111],
    [0b111, 0b001, 0b111, 0b001, 0b111],
    [0b101, 0b101, 0b111, 0b001, 0b001],
    [0b111, 0b100, 0b111, 0b001, 0b111],
    [0b111, 0b100, 0b111, 0b101, 0b111],
    [0b111, 0b001, 0b001, 0b001, 0b001],
    [0b111, 0b101, 0b111, 0b101, 0b111],
    [0b111, 0b101, 0b111, 0b001, 0b111],
    [0b000, 0b010, 0b111, 0b010, 0b000],
];

/// Premultiplied RGBA canvas in 0..1.
struct Canvas {
    size: usize,
    px: Vec<[f32; 4]>,
}

impl Canvas {
    fn new(size: usize) -> Self {
        Self { size, px: vec![[0.0; 4]; size * size] }
    }

    /// Coverage of `inside` over one pixel (fraction of supersamples).
    fn coverage(px: usize, py: usize, inside: &impl Fn(f32, f32) -> bool) -> f32 {
        let mut hits = 0u32;
        for sy in 0..SUPERSAMPLE {
            for sx in 0..SUPERSAMPLE {
                let x = px as f32 + (sx as f32 + 0.5) / SUPERSAMPLE as f32;
                let y = py as f32 + (sy as f32 + 0.5) / SUPERSAMPLE as f32;
                if inside(x, y) {
                    hits += 1;
                }
            }
        }
        hits as f32 / (SUPERSAMPLE * SUPERSAMPLE) as f32
    }

    /// Paint `color` at opacity `alpha` where `inside(x, y)` holds (pixel units, y down).
    fn fill(&mut self, color: [u8; 3], alpha: f32, inside: impl Fn(f32, f32) -> bool) {
        for py in 0..self.size {
            for px in 0..self.size {
                let a = alpha * Self::coverage(px, py, &inside);
                if a <= 0.0 {
                    continue;
                }
                let dst = &mut self.px[py * self.size + px];
                for (c, value) in color.iter().enumerate() {
                    dst[c] = f32::from(*value) / 255.0 * a + dst[c] * (1.0 - a);
                }
                dst[3] = a + dst[3] * (1.0 - a);
            }
        }
    }

    /// Make the canvas transparent where `inside` holds (gaps between overlapping shapes).
    fn erase(&mut self, inside: impl Fn(f32, f32) -> bool) {
        for py in 0..self.size {
            for px in 0..self.size {
                let keep = 1.0 - Self::coverage(px, py, &inside);
                if keep < 1.0 {
                    for channel in &mut self.px[py * self.size + px] {
                        *channel *= keep;
                    }
                }
            }
        }
    }

    fn into_rgba(self) -> Vec<u8> {
        let to_byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        let mut out = Vec::with_capacity(self.px.len() * 4);
        for [r, g, b, a] in self.px {
            if a <= 0.0 {
                out.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                out.extend_from_slice(&[to_byte(r / a), to_byte(g / a), to_byte(b / a), to_byte(a)]);
            }
        }
        out
    }
}

fn circle(cx: f32, cy: f32, r: f32) -> impl Fn(f32, f32) -> bool {
    move |x, y| (x - cx).powi(2) + (y - cy).powi(2) <= r * r
}

/// Annulus `r0..r1` from `start` degrees clockwise (screen coordinates) over `sweep` degrees.
fn ring_arc(cx: f32, cy: f32, r0: f32, r1: f32, start: f32, sweep: f32) -> impl Fn(f32, f32) -> bool {
    move |x, y| {
        let d2 = (x - cx).powi(2) + (y - cy).powi(2);
        if d2 < r0 * r0 || d2 > r1 * r1 {
            return false;
        }
        if sweep >= 360.0 {
            return true;
        }
        let angle = (y - cy).atan2(x - cx).to_degrees();
        (angle - start).rem_euclid(360.0) <= sweep
    }
}

fn rounded_rect(x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> impl Fn(f32, f32) -> bool {
    move |x, y| {
        if x < x0 || x > x1 || y < y0 || y > y1 {
            return false;
        }
        let nx = x.max(x0 + r).min(x1 - r);
        let ny = y.max(y0 + r).min(y1 - r);
        (x - nx).powi(2) + (y - ny).powi(2) <= r * r
    }
}

/// Thick line from `a` to `b` with half width `hw`.
fn segment(ax: f32, ay: f32, bx: f32, by: f32, hw: f32) -> impl Fn(f32, f32) -> bool {
    move |x, y| {
        let (dx, dy) = (bx - ax, by - ay);
        let len2 = dx * dx + dy * dy;
        let t = if len2 > 0.0 { (((x - ax) * dx + (y - ay) * dy) / len2).clamp(0.0, 1.0) } else { 0.0 };
        let (px, py) = (ax + t * dx, ay + t * dy);
        (x - px).powi(2) + (y - py).powi(2) <= hw * hw
    }
}

fn triangle(a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> impl Fn(f32, f32) -> bool {
    move |x, y| {
        let side = |p: (f32, f32), q: (f32, f32)| (q.0 - p.0) * (y - p.1) - (q.1 - p.1) * (x - p.0);
        let (d1, d2, d3) = (side(a, b), side(b, c), side(c, a));
        let has_neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
        let has_pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
        !(has_neg && has_pos)
    }
}

/// Glyph cells of a digit (0-9) or `+` (10) at `(ox, oy)` with square cells of `cell` pixels.
fn glyph(index: usize, ox: f32, oy: f32, cell: f32) -> impl Fn(f32, f32) -> bool {
    let rows = GLYPHS[index.min(GLYPHS.len() - 1)];
    move |x, y| {
        if x < ox || y < oy {
            return false;
        }
        let col = ((x - ox) / cell) as usize;
        let row = ((y - oy) / cell) as usize;
        row < 5 && col < 3 && rows[row] & (0b100 >> col) != 0
    }
}

/// Idle: the app icon (`icons/icon.png`: blue rounded square, white microphone) without its red recording dot, so
/// the tray shows which app it is and a bare microphone glyph is not mistaken for the Windows "microphone in use"
/// indicator (D82).
fn app_icon(canvas: &mut Canvas) {
    canvas.fill(BLUE, 1.0, rounded_rect(1.0, 1.0, 31.0, 31.0, 7.0));
    canvas.fill(WHITE, 1.0, rounded_rect(12.6, 5.5, 19.4, 17.5, 3.4));
    canvas.fill(WHITE, 1.0, ring_arc(16.0, 12.8, 6.0, 7.8, 0.0, 180.0));
    canvas.fill(WHITE, 1.0, rounded_rect(15.1, 20.2, 16.9, 24.0, 0.4));
    canvas.fill(WHITE, 1.0, rounded_rect(11.0, 23.6, 21.0, 25.8, 1.1));
}

fn recording_dot(canvas: &mut Canvas, frame: Option<usize>) {
    match frame {
        Some(f) => {
            let phase = (f % PULSE_FRAMES) as f32 / PULSE_FRAMES as f32;
            canvas.fill(REC_PULSE, 0.55 * (1.0 - phase), circle(16.0, 16.0, 9.0 + 6.0 * phase));
            canvas.fill(REC, 1.0, circle(16.0, 16.0, 9.0));
        }
        None => canvas.fill(REC, 1.0, circle(16.0, 16.0, 10.0)),
    }
}

fn pause_bars(canvas: &mut Canvas) {
    canvas.fill(AMBER, 1.0, rounded_rect(8.0, 6.0, 13.5, 26.0, 1.8));
    canvas.fill(AMBER, 1.0, rounded_rect(18.5, 6.0, 24.0, 26.0, 1.8));
}

fn upload_arrow(canvas: &mut Canvas, percent: u8) {
    canvas.fill(TRACK, 1.0, ring_arc(16.0, 16.0, 12.6, 15.6, 0.0, 360.0));
    let sweep = f32::from(percent.min(100)) * 3.6;
    if sweep > 0.0 {
        canvas.fill(BLUE, 1.0, ring_arc(16.0, 16.0, 12.6, 15.6, -90.0, sweep));
    }
    canvas.fill(BLUE, 1.0, triangle((16.0, 6.5), (9.0, 15.0), (23.0, 15.0)));
    canvas.fill(BLUE, 1.0, rounded_rect(14.2, 13.5, 17.8, 24.5, 0.8));
}

fn offline_cloud(canvas: &mut Canvas, queued: usize) {
    let cloud = |x: f32, y: f32| {
        circle(11.0, 17.0, 5.5)(x, y)
            || circle(17.5, 12.5, 7.0)(x, y)
            || circle(23.5, 17.5, 5.0)(x, y)
            || rounded_rect(5.5, 16.0, 28.5, 22.5, 3.2)(x, y)
    };
    canvas.fill(GREY, 1.0, cloud);
    canvas.erase(segment(5.0, 27.0, 27.0, 5.0, 3.0));
    canvas.fill(GREY, 1.0, segment(5.0, 27.0, 27.0, 5.0, 1.4));
    if queued > 0 {
        let index = if queued > 9 { 10 } else { queued };
        canvas.erase(circle(25.0, 25.0, 8.0));
        canvas.fill(BADGE, 1.0, circle(25.0, 25.0, 6.6));
        canvas.fill(WHITE, 1.0, glyph(index, 22.0, 20.0, 2.0));
    }
}

fn warning_triangle(canvas: &mut Canvas) {
    canvas.fill(REC, 1.0, triangle((16.0, 3.0), (2.0, 28.5), (30.0, 28.5)));
    canvas.fill(WHITE, 1.0, rounded_rect(14.6, 10.5, 17.4, 20.5, 1.2));
    canvas.fill(WHITE, 1.0, circle(16.0, 24.3, 1.8));
}

/// RGBA pixels (`ICON_SIZE` squared, row-major) for a tray view; `pulse_frame` animates the recording dot
/// (`None` = static, also used when Windows animations are off).
pub fn render(view: &TrayView, pulse_frame: Option<usize>) -> Vec<u8> {
    let mut canvas = Canvas::new(ICON_SIZE as usize);
    match view.state {
        TrayState::Idle => app_icon(&mut canvas),
        TrayState::Recording => recording_dot(&mut canvas, pulse_frame),
        TrayState::Paused => pause_bars(&mut canvas),
        TrayState::Uploading => upload_arrow(&mut canvas, view.upload_percent.unwrap_or(0)),
        TrayState::Offline => offline_cloud(&mut canvas, view.queued),
        TrayState::Error => warning_triangle(&mut canvas),
    }
    canvas.into_rgba()
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_pipeline::ipc::Phase;

    fn view(state: TrayState) -> TrayView {
        TrayView {
            state,
            phase: Phase::Idle,
            elapsed_ms: 0,
            source_label: None,
            source_kind: None,
            upload_percent: Some(42),
            queued: 3,
            problem: None,
        }
    }

    fn alpha_at(rgba: &[u8], x: usize, y: usize) -> u8 {
        rgba[(y * ICON_SIZE as usize + x) * 4 + 3]
    }

    #[test]
    fn every_state_renders_a_distinct_icon() {
        let states = [TrayState::Idle, TrayState::Recording, TrayState::Paused, TrayState::Uploading, TrayState::Offline, TrayState::Error];
        let icons: Vec<Vec<u8>> = states.iter().map(|s| render(&view(*s), None)).collect();
        for (state, icon) in states.iter().zip(&icons) {
            assert_eq!(icon.len(), (ICON_SIZE * ICON_SIZE * 4) as usize);
            let opaque = icon.chunks(4).filter(|p| p[3] > 200).count();
            assert!(opaque > 60, "{state:?} icon is almost empty ({opaque} opaque pixels)");
            assert_eq!(alpha_at(icon, 0, 0), 0, "{state:?} icon corner must be transparent");
        }
        for (i, a) in icons.iter().enumerate() {
            for (j, b) in icons.iter().enumerate().skip(i + 1) {
                assert_ne!(a, b, "{:?} and {:?} look the same", states[i], states[j]);
            }
        }
        let center = render(&view(TrayState::Recording), None);
        let p = (16 * ICON_SIZE as usize + 16) * 4;
        assert_eq!(&center[p..p + 4], &[0xdc, 0x26, 0x26, 0xff], "the recording dot is --rec red");
    }

    #[test]
    fn the_idle_icon_is_the_app_icon_without_the_recording_dot() {
        let icon = render(&view(TrayState::Idle), None);
        let px = |x: usize, y: usize| {
            let p = (y * ICON_SIZE as usize + x) * 4;
            [icon[p], icon[p + 1], icon[p + 2], icon[p + 3]]
        };
        assert_eq!(px(4, 28), [BLUE[0], BLUE[1], BLUE[2], 0xff], "blue square of the app icon");
        assert_eq!(px(26, 6), [BLUE[0], BLUE[1], BLUE[2], 0xff], "no red dot in the top-right corner");
        assert_eq!(px(16, 10), [0xff, 0xff, 0xff, 0xff], "white microphone capsule");
        assert_eq!(px(16, 24), [0xff, 0xff, 0xff, 0xff], "white microphone base");
        let reddish = icon.chunks(4).filter(|p| p[3] > 0 && p[0] > 0xa0 && p[1] < 0x60 && p[2] < 0x60).count();
        assert_eq!(reddish, 0, "the idle icon must not look like a recording");
        assert_eq!(alpha_at(&icon, 0, 0), 0, "rounded corner stays transparent");
    }

    #[test]
    fn the_pulse_animates_and_the_queue_count_shows() {
        let frames: Vec<Vec<u8>> = (0..PULSE_FRAMES).map(|f| render(&view(TrayState::Recording), Some(f))).collect();
        assert_ne!(frames[0], frames[PULSE_FRAMES / 2]);
        assert_eq!(frames[0], render(&view(TrayState::Recording), Some(PULSE_FRAMES)));
        let mut one = view(TrayState::Offline);
        one.queued = 1;
        assert_ne!(render(&one, None), render(&view(TrayState::Offline), None));
        let mut many = view(TrayState::Offline);
        many.queued = 25;
        assert_eq!(render(&many, None).len(), (ICON_SIZE * ICON_SIZE * 4) as usize);
    }
}
