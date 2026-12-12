//! 应用图标：蓝底圆角方块上一个白色信封，未读时右上角加红点。程序里画出来，不带图片文件。

use cpui::Bitmap;

const BLUE: [u8; 4] = [37, 99, 235, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];
const RED: [u8; 4] = [239, 68, 68, 255];

/// `size` × `size` 的图标。`dot` 为真时右上角带红点（托盘里表示有未读）。
pub fn app_icon(size: u32, dot: bool) -> Bitmap {
    let s = size as f32;
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            rgba.extend_from_slice(&pixel(x as f32 + 0.5, y as f32 + 0.5, s, dot));
        }
    }
    Bitmap::from_rgba(size, size, rgba).expect("图标尺寸与像素数一致")
}

fn pixel(x: f32, y: f32, s: f32, dot: bool) -> [u8; 4] {
    if dot {
        let (cx, cy, r) = (0.78 * s, 0.22 * s, 0.2 * s);
        if (x - cx).powi(2) + (y - cy).powi(2) <= r * r {
            return RED;
        }
    }
    if !in_rounded_square(x, y, s, 0.22 * s) {
        return [0, 0, 0, 0];
    }
    let (left, top, right, bottom) = (0.2 * s, 0.3 * s, 0.8 * s, 0.7 * s);
    if x < left || x > right || y < top || y > bottom {
        return BLUE;
    }
    // 信封口的 V 字。
    let tip = (0.5 * s, 0.54 * s);
    let width = 0.05 * s;
    if distance_to_segment((x, y), (left, top), tip) < width
        || distance_to_segment((x, y), (right, top), tip) < width
    {
        return BLUE;
    }
    WHITE
}

fn in_rounded_square(x: f32, y: f32, s: f32, r: f32) -> bool {
    let cx = x.clamp(r, s - r);
    let cy = y.clamp(r, s - r);
    (x - cx).powi(2) + (y - cy).powi(2) <= r * r
}

fn distance_to_segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (abx, aby) = (b.0 - a.0, b.1 - a.1);
    let t = (((p.0 - a.0) * abx + (p.1 - a.1) * aby) / (abx * abx + aby * aby)).clamp(0.0, 1.0);
    let (qx, qy) = (a.0 + t * abx, a.1 + t * aby);
    ((p.0 - qx).powi(2) + (p.1 - qy).powi(2)).sqrt()
}
