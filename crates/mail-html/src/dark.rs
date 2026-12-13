//! 深色主题下的 HTML 正文配色。
//!
//! 绝大多数邮件按白底设计。深色主题下按邮件本身的情况三选一（思路与 Apple Mail、Outlook 一致）：
//!
//! - [`BodyScheme::Native`]：邮件自带 `@media (prefers-color-scheme: dark)` 样式 →
//!   以深色方案排版，交给它自己的深色设计；
//! - [`BodyScheme::Adapted`]：只用白色 / 浅色背景的普通邮件（含纯文本转来的 HTML）→
//!   在 OKLab 里反转明度、保留色相，转成深底浅字，纸色取阅读区底色，与面板融为一体；
//! - [`BodyScheme::Original`]：用了彩色 / 深色背景或背景图的设计型邮件 → 反转会走样，保持白纸原样。
//!
//! 改写只动颜色：`style` 属性、`<style>` 样式表里与颜色有关的声明，以及 `bgcolor` 属性。
//! `url(...)`、渐变等函数原样保留，图片不做任何处理。

use blitz_dom::{BaseDocument, NodeData, NodeId, QualName};

/// 正文所在界面的外观。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Appearance {
    /// 浅色主题：邮件照原样排在白纸上。
    Light,
    /// 深色主题。`canvas` 是阅读区底色（sRGB）：转成深色的正文用它做纸色，与面板融为一体。
    Dark { canvas: [u8; 3] },
}

/// 一封正文实际采用的配色。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyScheme {
    /// 原样：白纸 + 邮件自己的颜色（浅色主题，或深色主题下的设计型邮件）。
    Original,
    /// 邮件自带深色样式，以深色方案排版。
    Native,
    /// 普通邮件，已反转明度转成深底浅字。
    Adapted,
}

/// 低于这个 OKLab 明度的背景色视为“设计过的”彩色 / 深色背景，整封邮件保持原样。
const LIGHT_BACKGROUND_MIN_L: f32 = 0.85;
/// 文字明度下限：比它暗的文字反转到 [`TEXT_MIN_L`, `TEXT_MAX_L`] 区间。
const TEXT_MIN_L: f32 = 0.72;
/// 纯黑文字反转后的明度（不用纯白，长时间阅读不刺眼）。
const TEXT_MAX_L: f32 = 0.92;

// ---------------------------------------------------------------------------
// 判定与改写
// ---------------------------------------------------------------------------

/// 判定一封已解析的邮件在深色主题下该怎么呈现。
pub(crate) fn classify(doc: &BaseDocument) -> BodyScheme {
    let mut native = false;
    let mut designed = false;
    doc.visit(|_, node| {
        let Some(element) = node.element_data() else {
            return;
        };
        if &*element.name.local == "style" {
            let css = node.text_content();
            native |= has_dark_media_query(&css);
            designed |= has_designed_background(&css, true);
        }
        for attr in element.attrs() {
            match &*attr.name.local {
                "style" => designed |= has_designed_background(&attr.value, false),
                "bgcolor" => {
                    designed |= parse_legacy_color(&attr.value).is_some_and(is_designed_background)
                }
                // 旧式 `background="图片地址"`。
                "background" => designed |= !attr.value.trim().is_empty(),
                _ => {}
            }
        }
    });
    if native {
        BodyScheme::Native
    } else if designed {
        BodyScheme::Original
    } else {
        BodyScheme::Adapted
    }
}

/// 把普通邮件改写成深底浅字：重写颜色相关的样式声明与 `bgcolor`。
pub(crate) fn adapt(doc: &mut BaseDocument, palette: &Palette) {
    let mut attr_edits: Vec<(NodeId, QualName, String)> = Vec::new();
    let mut text_edits: Vec<(NodeId, String)> = Vec::new();
    {
        let doc: &BaseDocument = doc;
        doc.visit(|id, node| {
            let Some(element) = node.element_data() else {
                return;
            };
            if &*element.name.local == "style" {
                for &child in &node.children {
                    if let Some(NodeData::Text(text)) = doc.get_node(child).map(|n| &n.data)
                        && let Some(css) = rewrite_css(&text.content, true, palette)
                    {
                        text_edits.push((child, css));
                    }
                }
            }
            for attr in element.attrs() {
                let rewritten = match &*attr.name.local {
                    "style" => rewrite_css(&attr.value, false, palette),
                    "bgcolor" => parse_legacy_color(&attr.value)
                        .map(|c| format_color(palette.map(Role::Background, c))),
                    _ => None,
                };
                if let Some(value) = rewritten {
                    attr_edits.push((id, attr.name.clone(), value));
                }
            }
        });
    }
    let mut mutator = doc.mutate();
    for (id, name, value) in attr_edits {
        mutator.set_attribute(id, name, &value);
    }
    for (id, css) in text_edits {
        mutator.set_node_text(id, &css);
    }
}

/// 深色呈现（[`BodyScheme::Native`] / [`BodyScheme::Adapted`]）时叠在邮件默认样式之后的 UA 样式：
/// 纸色、默认文字、链接与引用块的颜色。邮件自己的样式仍然优先。
pub(crate) fn dark_user_agent_css(palette: &Palette) -> String {
    let hex = |role, rgb: u32| format_color(palette.map(role, Rgba::from_hex(rgb)));
    format!(
        "html {{ background: {canvas}; color: {text}; }}\n\
         a:link, a:visited {{ color: {link}; }}\n\
         blockquote {{ border-left-color: {quote_border}; color: {quote_text}; }}\n\
         hr {{ color: {rule}; }}\n",
        canvas = format_color(palette.canvas_rgba()),
        text = hex(Role::Text, 0x1f2328),
        link = hex(Role::Text, 0x0969da),
        quote_border = hex(Role::Border, 0xd0d7de),
        quote_text = hex(Role::Text, 0x57606a),
        rule = hex(Role::Border, 0xd0d7de),
    )
}

/// 样式里是否有 `prefers-color-scheme: dark` 媒体查询。
fn has_dark_media_query(css: &str) -> bool {
    let lower = css.to_ascii_lowercase();
    lower.match_indices("prefers-color-scheme").any(|(at, _)| {
        let rest = &lower[at..];
        let close = rest.find(')').unwrap_or(rest.len());
        rest[..close].contains("dark")
    })
}

/// 样式里是否有背景图、渐变，或明度低于 [`LIGHT_BACKGROUND_MIN_L`] 的背景色。
fn has_designed_background(css: &str, sheet: bool) -> bool {
    let mut designed = false;
    rewrite_declarations(css, sheet, |prop, value| {
        if role_of(prop) == Some(Role::Background) {
            let lower = value.to_ascii_lowercase();
            if lower.contains("url(") || lower.contains("gradient(") || lower.contains("image-set(")
            {
                designed = true;
            }
            rewrite_colors(value, |color| {
                designed |= is_designed_background(color);
                None
            });
        }
        None
    });
    designed
}

fn is_designed_background(color: Rgba) -> bool {
    color.a > 0.1 && color.to_oklab().l < LIGHT_BACKGROUND_MIN_L
}

/// 改写一段 CSS 里与颜色有关的声明；没有任何改动时返回 `None`。
fn rewrite_css(css: &str, sheet: bool, palette: &Palette) -> Option<String> {
    rewrite_declarations(css, sheet, |prop, value| {
        let role = role_of(prop)?;
        rewrite_colors(value, |color| Some(palette.map(role, color)))
    })
}

/// 颜色在页面上的作用，决定反转方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    Text,
    Background,
    Border,
}

fn role_of(prop: &str) -> Option<Role> {
    match prop {
        "color" | "-webkit-text-fill-color" | "text-decoration" | "text-decoration-color" => {
            Some(Role::Text)
        }
        "background" | "background-color" | "background-image" => Some(Role::Background),
        p if p.starts_with("border")
            || p.starts_with("outline")
            || p.starts_with("column-rule") =>
        {
            Some(Role::Border)
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 深色调色
// ---------------------------------------------------------------------------

/// 按阅读区底色把邮件颜色映射到深色。
pub(crate) struct Palette {
    canvas: [u8; 3],
    canvas_lab: Lab,
}

impl Palette {
    pub(crate) fn new(canvas: [u8; 3]) -> Palette {
        Palette {
            canvas,
            canvas_lab: Rgba::opaque(canvas).to_oklab(),
        }
    }

    pub(crate) fn canvas(&self) -> [u8; 3] {
        self.canvas
    }

    fn canvas_rgba(&self) -> Rgba {
        Rgba::opaque(self.canvas)
    }

    pub(crate) fn map(&self, role: Role, color: Rgba) -> Rgba {
        if color.a <= 0.0 {
            return color;
        }
        let lab = color.to_oklab();
        let mapped = match role {
            Role::Text => self.text(lab),
            Role::Background => self.background(lab),
            Role::Border => self.border(lab),
        };
        Rgba::from_oklab(mapped, color.a)
    }

    /// 暗文字反转成亮文字（越暗越亮，层次不变）；本来就够亮的保持不变。
    fn text(&self, c: Lab) -> Lab {
        if c.l >= TEXT_MIN_L {
            return c;
        }
        let l = TEXT_MIN_L + (TEXT_MIN_L - c.l) / TEXT_MIN_L * (TEXT_MAX_L - TEXT_MIN_L);
        Lab { l, ..c }
    }

    /// 浅背景沉到纸色附近：纯白正好等于纸色，越接近白越接近纸色；本来就暗的背景保持不变。
    fn background(&self, c: Lab) -> Lab {
        if c.l < 0.5 {
            return c;
        }
        let canvas = self.canvas_lab;
        let k = ((0.5 - canvas.l) / 0.5).max(0.0);
        Lab {
            l: canvas.l + (1.0 - c.l) * k,
            a: canvas.a + c.a * 0.8,
            b: canvas.b + c.b * 0.8,
        }
    }

    /// 浅色细线变成纸色上略亮的细线，深色线变亮，保证在深底上看得见又不刺眼。
    fn border(&self, c: Lab) -> Lab {
        Lab {
            l: (self.canvas_lab.l + 0.12 + (1.0 - c.l) * 0.45).min(0.85),
            a: c.a * 0.9,
            b: c.b * 0.9,
        }
    }
}

// ---------------------------------------------------------------------------
// 颜色
// ---------------------------------------------------------------------------

/// 不预乘的 sRGB 颜色。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Rgba {
    r: u8,
    g: u8,
    b: u8,
    a: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Lab {
    l: f32,
    a: f32,
    b: f32,
}

impl Rgba {
    fn opaque([r, g, b]: [u8; 3]) -> Rgba {
        Rgba { r, g, b, a: 1.0 }
    }

    fn from_hex(rgb: u32) -> Rgba {
        Rgba::opaque([(rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8])
    }

    fn to_oklab(self) -> Lab {
        let r = srgb_to_linear(self.r as f32 / 255.0);
        let g = srgb_to_linear(self.g as f32 / 255.0);
        let b = srgb_to_linear(self.b as f32 / 255.0);
        let l = (0.412_221_46 * r + 0.536_332_55 * g + 0.051_445_995 * b).cbrt();
        let m = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b).cbrt();
        let s = (0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b).cbrt();
        Lab {
            l: 0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s,
            a: 1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
            b: 0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s,
        }
    }

    /// OKLab → sRGB；超出色域时保持明度与色相、逐步降低彩度直到落进色域。
    fn from_oklab(lab: Lab, alpha: f32) -> Rgba {
        let l = lab.l.clamp(0.0, 1.0);
        let mut rgb = oklab_to_linear(Lab { l, ..lab });
        if !in_gamut(rgb) {
            let (mut lo, mut hi) = (0.0_f32, 1.0_f32);
            for _ in 0..16 {
                let mid = (lo + hi) / 2.0;
                let candidate = oklab_to_linear(Lab {
                    l,
                    a: lab.a * mid,
                    b: lab.b * mid,
                });
                if in_gamut(candidate) {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            rgb = oklab_to_linear(Lab {
                l,
                a: lab.a * lo,
                b: lab.b * lo,
            });
        }
        let to_u8 = |v: f32| (linear_to_srgb(v.clamp(0.0, 1.0)) * 255.0).round() as u8;
        Rgba {
            r: to_u8(rgb[0]),
            g: to_u8(rgb[1]),
            b: to_u8(rgb[2]),
            a: alpha,
        }
    }
}

fn oklab_to_linear(lab: Lab) -> [f32; 3] {
    let l = (lab.l + 0.396_337_78 * lab.a + 0.215_803_76 * lab.b).powi(3);
    let m = (lab.l - 0.105_561_346 * lab.a - 0.063_854_17 * lab.b).powi(3);
    let s = (lab.l - 0.089_484_18 * lab.a - 1.291_485_5 * lab.b).powi(3);
    [
        4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_94 * s,
        -1.268_438 * l + 2.609_757_4 * m - 0.341_319_4 * s,
        -0.004_196_086_3 * l - 0.703_418_6 * m + 1.707_614_7 * s,
    ]
}

fn in_gamut(rgb: [f32; 3]) -> bool {
    rgb.iter().all(|v| (-0.0005..=1.0005).contains(v))
}

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.040_45 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(c: f32) -> f32 {
    if c <= 0.003_130_8 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

fn format_color(c: Rgba) -> String {
    if c.a >= 0.999 {
        format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b)
    } else {
        format!(
            "rgba({}, {}, {}, {})",
            c.r,
            c.g,
            c.b,
            (c.a * 1000.0).round() / 1000.0
        )
    }
}

/// `bgcolor` 之类的旧式颜色属性：颜色名、`#rgb` / `#rrggbb`，以及不带 `#` 的六位十六进制。
fn parse_legacy_color(value: &str) -> Option<Rgba> {
    let value = value.trim();
    if let Some(hex) = value.strip_prefix('#') {
        return parse_hex(hex);
    }
    named_color(value).or_else(|| {
        (value.len() == 6 && value.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| parse_hex(value))
            .flatten()
    })
}

fn parse_hex(hex: &str) -> Option<Rgba> {
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let nibble = |i: usize| u8::from_str_radix(&hex[i..=i], 16).ok().map(|v| v * 17);
    let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    match hex.len() {
        3 | 4 => Some(Rgba {
            r: nibble(0)?,
            g: nibble(1)?,
            b: nibble(2)?,
            a: if hex.len() == 4 {
                nibble(3)? as f32 / 255.0
            } else {
                1.0
            },
        }),
        6 | 8 => Some(Rgba {
            r: byte(0)?,
            g: byte(2)?,
            b: byte(4)?,
            a: if hex.len() == 8 {
                byte(6)? as f32 / 255.0
            } else {
                1.0
            },
        }),
        _ => None,
    }
}

/// `rgb()` / `rgba()` / `hsl()` / `hsla()` 的参数（逗号或空格分隔，可带 `/ alpha`）。
fn parse_color_function(name: &str, args: &str) -> Option<Rgba> {
    let parts: Vec<&str> = args
        .split(|c: char| c == ',' || c == '/' || c.is_whitespace())
        .filter(|p| !p.is_empty())
        .collect();
    if !(3..=4).contains(&parts.len()) {
        return None;
    }
    let alpha = match parts.get(3) {
        Some(p) => match p.strip_suffix('%') {
            Some(pct) => pct.parse::<f32>().ok()? / 100.0,
            None => p.parse::<f32>().ok()?,
        }
        .clamp(0.0, 1.0),
        None => 1.0,
    };
    let percent = |p: &str| p.trim_end_matches('%').parse::<f32>().ok();
    match name {
        "rgb" | "rgba" => {
            let channel = |p: &str| -> Option<u8> {
                let v = match p.strip_suffix('%') {
                    Some(pct) => pct.parse::<f32>().ok()? * 2.55,
                    None => p.parse::<f32>().ok()?,
                };
                Some(v.clamp(0.0, 255.0).round() as u8)
            };
            Some(Rgba {
                r: channel(parts[0])?,
                g: channel(parts[1])?,
                b: channel(parts[2])?,
                a: alpha,
            })
        }
        "hsl" | "hsla" => {
            let h = parts[0].trim_end_matches("deg").parse::<f32>().ok()?;
            let s = (percent(parts[1])? / 100.0).clamp(0.0, 1.0);
            let l = (percent(parts[2])? / 100.0).clamp(0.0, 1.0);
            let [r, g, b] = hsl_to_rgb(h, s, l);
            Some(Rgba { r, g, b, a: alpha })
        }
        _ => None,
    }
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> [u8; 3] {
    let h = h.rem_euclid(360.0) / 60.0;
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    let to_u8 = |v: f32| ((v + m).clamp(0.0, 1.0) * 255.0).round() as u8;
    [to_u8(r), to_u8(g), to_u8(b)]
}

fn named_color(name: &str) -> Option<Rgba> {
    NAMED_COLORS
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|&(_, rgb)| Rgba::from_hex(rgb))
}

/// CSS 颜色名，外加 Outlook 邮件常见的系统颜色（按浅色系统主题取值）。
const NAMED_COLORS: &[(&str, u32)] = &[
    ("aliceblue", 0xf0f8ff),
    ("antiquewhite", 0xfaebd7),
    ("aqua", 0x00ffff),
    ("aquamarine", 0x7fffd4),
    ("azure", 0xf0ffff),
    ("beige", 0xf5f5dc),
    ("bisque", 0xffe4c4),
    ("black", 0x000000),
    ("blanchedalmond", 0xffebcd),
    ("blue", 0x0000ff),
    ("blueviolet", 0x8a2be2),
    ("brown", 0xa52a2a),
    ("burlywood", 0xdeb887),
    ("cadetblue", 0x5f9ea0),
    ("chartreuse", 0x7fff00),
    ("chocolate", 0xd2691e),
    ("coral", 0xff7f50),
    ("cornflowerblue", 0x6495ed),
    ("cornsilk", 0xfff8dc),
    ("crimson", 0xdc143c),
    ("cyan", 0x00ffff),
    ("darkblue", 0x00008b),
    ("darkcyan", 0x008b8b),
    ("darkgoldenrod", 0xb8860b),
    ("darkgray", 0xa9a9a9),
    ("darkgreen", 0x006400),
    ("darkgrey", 0xa9a9a9),
    ("darkkhaki", 0xbdb76b),
    ("darkmagenta", 0x8b008b),
    ("darkolivegreen", 0x556b2f),
    ("darkorange", 0xff8c00),
    ("darkorchid", 0x9932cc),
    ("darkred", 0x8b0000),
    ("darksalmon", 0xe9967a),
    ("darkseagreen", 0x8fbc8f),
    ("darkslateblue", 0x483d8b),
    ("darkslategray", 0x2f4f4f),
    ("darkslategrey", 0x2f4f4f),
    ("darkturquoise", 0x00ced1),
    ("darkviolet", 0x9400d3),
    ("deeppink", 0xff1493),
    ("deepskyblue", 0x00bfff),
    ("dimgray", 0x696969),
    ("dimgrey", 0x696969),
    ("dodgerblue", 0x1e90ff),
    ("firebrick", 0xb22222),
    ("floralwhite", 0xfffaf0),
    ("forestgreen", 0x228b22),
    ("fuchsia", 0xff00ff),
    ("gainsboro", 0xdcdcdc),
    ("ghostwhite", 0xf8f8ff),
    ("gold", 0xffd700),
    ("goldenrod", 0xdaa520),
    ("gray", 0x808080),
    ("green", 0x008000),
    ("greenyellow", 0xadff2f),
    ("grey", 0x808080),
    ("honeydew", 0xf0fff0),
    ("hotpink", 0xff69b4),
    ("indianred", 0xcd5c5c),
    ("indigo", 0x4b0082),
    ("ivory", 0xfffff0),
    ("khaki", 0xf0e68c),
    ("lavender", 0xe6e6fa),
    ("lavenderblush", 0xfff0f5),
    ("lawngreen", 0x7cfc00),
    ("lemonchiffon", 0xfffacd),
    ("lightblue", 0xadd8e6),
    ("lightcoral", 0xf08080),
    ("lightcyan", 0xe0ffff),
    ("lightgoldenrodyellow", 0xfafad2),
    ("lightgray", 0xd3d3d3),
    ("lightgreen", 0x90ee90),
    ("lightgrey", 0xd3d3d3),
    ("lightpink", 0xffb6c1),
    ("lightsalmon", 0xffa07a),
    ("lightseagreen", 0x20b2aa),
    ("lightskyblue", 0x87cefa),
    ("lightslategray", 0x778899),
    ("lightslategrey", 0x778899),
    ("lightsteelblue", 0xb0c4de),
    ("lightyellow", 0xffffe0),
    ("lime", 0x00ff00),
    ("limegreen", 0x32cd32),
    ("linen", 0xfaf0e6),
    ("magenta", 0xff00ff),
    ("maroon", 0x800000),
    ("mediumaquamarine", 0x66cdaa),
    ("mediumblue", 0x0000cd),
    ("mediumorchid", 0xba55d3),
    ("mediumpurple", 0x9370db),
    ("mediumseagreen", 0x3cb371),
    ("mediumslateblue", 0x7b68ee),
    ("mediumspringgreen", 0x00fa9a),
    ("mediumturquoise", 0x48d1cc),
    ("mediumvioletred", 0xc71585),
    ("midnightblue", 0x191970),
    ("mintcream", 0xf5fffa),
    ("mistyrose", 0xffe4e1),
    ("moccasin", 0xffe4b5),
    ("navajowhite", 0xffdead),
    ("navy", 0x000080),
    ("oldlace", 0xfdf5e6),
    ("olive", 0x808000),
    ("olivedrab", 0x6b8e23),
    ("orange", 0xffa500),
    ("orangered", 0xff4500),
    ("orchid", 0xda70d6),
    ("palegoldenrod", 0xeee8aa),
    ("palegreen", 0x98fb98),
    ("paleturquoise", 0xafeeee),
    ("palevioletred", 0xdb7093),
    ("papayawhip", 0xffefd5),
    ("peachpuff", 0xffdab9),
    ("peru", 0xcd853f),
    ("pink", 0xffc0cb),
    ("plum", 0xdda0dd),
    ("powderblue", 0xb0e0e6),
    ("purple", 0x800080),
    ("rebeccapurple", 0x663399),
    ("red", 0xff0000),
    ("rosybrown", 0xbc8f8f),
    ("royalblue", 0x4169e1),
    ("saddlebrown", 0x8b4513),
    ("salmon", 0xfa8072),
    ("sandybrown", 0xf4a460),
    ("seagreen", 0x2e8b57),
    ("seashell", 0xfff5ee),
    ("sienna", 0xa0522d),
    ("silver", 0xc0c0c0),
    ("skyblue", 0x87ceeb),
    ("slateblue", 0x6a5acd),
    ("slategray", 0x708090),
    ("slategrey", 0x708090),
    ("snow", 0xfffafa),
    ("springgreen", 0x00ff7f),
    ("steelblue", 0x4682b4),
    ("tan", 0xd2b48c),
    ("teal", 0x008080),
    ("thistle", 0xd8bfd8),
    ("tomato", 0xff6347),
    ("turquoise", 0x40e0d0),
    ("violet", 0xee82ee),
    ("wheat", 0xf5deb3),
    ("white", 0xffffff),
    ("whitesmoke", 0xf5f5f5),
    ("yellow", 0xffff00),
    ("yellowgreen", 0x9acd32),
    // 系统颜色
    ("windowtext", 0x000000),
    ("canvastext", 0x000000),
    ("buttontext", 0x000000),
    ("window", 0xffffff),
    ("canvas", 0xffffff),
    ("buttonface", 0xf0f0f0),
];

// ---------------------------------------------------------------------------
// CSS 扫描（只认结构，不做完整解析）
// ---------------------------------------------------------------------------

/// 逐条找出 CSS 里的声明 `属性: 值`，对颜色相关属性调用 `edit(小写属性名, 值)`；
/// 返回 `Some(新值)` 时替换。`sheet` 为真表示样式表（声明在 `{}` 里），否则是 `style` 属性。
///
/// 有改动时返回改写后的全文，否则返回 `None`。注释、字符串、`<!-- -->` 原样保留。
fn rewrite_declarations(
    css: &str,
    sheet: bool,
    mut edit: impl FnMut(&str, &str) -> Option<String>,
) -> Option<String> {
    let bytes = css.as_bytes();
    let mut out = String::new();
    let mut copied = 0;
    let mut changed = false;
    let mut depth = 0usize;
    // 当前位置是否可能是一条声明的开头（`{`、`;` 之后，或 style 属性的开头）。
    let mut decl_start = !sheet;
    let mut i = 0;
    while i < bytes.len() {
        let rest = &bytes[i..];
        if rest.starts_with(b"/*") {
            i = skip_comment(bytes, i);
            continue;
        }
        if rest.starts_with(b"<!--") {
            i += 4;
            continue;
        }
        if rest.starts_with(b"-->") {
            i += 3;
            continue;
        }
        match bytes[i] {
            b'"' | b'\'' => {
                i = skip_string(bytes, i);
                decl_start = false;
            }
            b'{' => {
                depth += 1;
                decl_start = true;
                i += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                decl_start = true;
                i += 1;
            }
            b';' => {
                decl_start = true;
                i += 1;
            }
            c if c.is_ascii_whitespace() => i += 1,
            c if decl_start && is_ident_start(c) && (!sheet || depth > 0) => {
                decl_start = false;
                let name_end = ident_end(bytes, i);
                let mut j = name_end;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if bytes.get(j) != Some(&b':') {
                    i = name_end;
                    continue;
                }
                let value_start = j + 1;
                let prop = css[i..name_end].to_ascii_lowercase();
                if role_of(&prop).is_none() {
                    // 不是颜色属性（也可能是 `a:hover {` 这样的选择器）：接着往下扫。
                    i = value_start;
                    continue;
                }
                match value_end(bytes, value_start) {
                    Some(end) => {
                        if let Some(value) = edit(&prop, &css[value_start..end]) {
                            out.push_str(&css[copied..value_start]);
                            out.push_str(&value);
                            copied = end;
                            changed = true;
                        }
                        i = end;
                    }
                    // 先遇到 `{`：其实是选择器。
                    None => i = value_start,
                }
            }
            _ => {
                decl_start = false;
                i += 1;
            }
        }
    }
    if !changed {
        return None;
    }
    out.push_str(&css[copied..]);
    Some(out)
}

/// 在一个属性值里找出颜色（`#hex`、颜色名、`rgb()`/`hsl()`），`edit` 返回 `Some` 时替换。
/// `url()`、渐变、`var()` 等其他函数整体原样保留（`url()` 里的 `#片段` 不能当颜色）。
fn rewrite_colors(value: &str, mut edit: impl FnMut(Rgba) -> Option<Rgba>) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = String::new();
    let mut copied = 0;
    let mut changed = false;
    let mut replace = |start: usize, end: usize, color: Option<Rgba>, out: &mut String| {
        if let Some(new) = color.and_then(&mut edit) {
            out.push_str(&value[copied..start]);
            out.push_str(&format_color(new));
            copied = end;
            changed = true;
        }
    };
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => i = skip_string(bytes, i),
            b'#' => {
                let end = (i + 1..bytes.len())
                    .find(|&j| !bytes[j].is_ascii_hexdigit())
                    .unwrap_or(bytes.len());
                let boundary = bytes.get(end).is_none_or(|&b| !is_ident_byte(b));
                if boundary && matches!(end - i - 1, 3 | 4 | 6 | 8) {
                    replace(i, end, parse_hex(&value[i + 1..end]), &mut out);
                }
                i = end.max(i + 1);
            }
            c if is_ident_start(c) => {
                let end = ident_end(bytes, i);
                if bytes.get(end) == Some(&b'(') {
                    let close = matching_paren(bytes, end);
                    let name = value[i..end].to_ascii_lowercase();
                    if matches!(name.as_str(), "rgb" | "rgba" | "hsl" | "hsla") {
                        let inner_end = if bytes.get(close - 1) == Some(&b')') {
                            close - 1
                        } else {
                            close
                        };
                        let color = parse_color_function(&name, &value[end + 1..inner_end]);
                        replace(i, close, color, &mut out);
                    }
                    i = close;
                } else {
                    replace(i, end, named_color(&value[i..end]), &mut out);
                    i = end;
                }
            }
            _ => i += 1,
        }
    }
    if !changed {
        return None;
    }
    out.push_str(&value[copied..]);
    Some(out)
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'-' || b == b'_'
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

fn ident_end(bytes: &[u8], start: usize) -> usize {
    (start..bytes.len())
        .find(|&j| !is_ident_byte(bytes[j]))
        .unwrap_or(bytes.len())
}

/// 跳过从 `start` 处引号开始的字符串，返回结束引号之后的位置。
fn skip_string(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut j = start + 1;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' => j += 2,
            b if b == quote => return j + 1,
            _ => j += 1,
        }
    }
    bytes.len()
}

/// 跳过从 `start` 处开始的 `/* … */`，返回注释之后的位置。
fn skip_comment(bytes: &[u8], start: usize) -> usize {
    bytes[start + 2..]
        .windows(2)
        .position(|w| w == b"*/")
        .map_or(bytes.len(), |p| start + 2 + p + 2)
}

/// 从 `open`（`(` 的位置）开始找配对的 `)`，返回其后的位置。
fn matching_paren(bytes: &[u8], open: usize) -> usize {
    let mut depth = 0usize;
    let mut j = open;
    while j < bytes.len() {
        match bytes[j] {
            b'"' | b'\'' => {
                j = skip_string(bytes, j);
                continue;
            }
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return j + 1;
                }
            }
            _ => {}
        }
        j += 1;
    }
    bytes.len()
}

/// 声明值的结束位置（`;` 或 `}`，括号与字符串内的不算）；先遇到 `{` 说明这其实是选择器，返回 `None`。
fn value_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut parens = 0usize;
    let mut j = start;
    while j < bytes.len() {
        match bytes[j] {
            b'"' | b'\'' => {
                j = skip_string(bytes, j);
                continue;
            }
            b'/' if bytes.get(j + 1) == Some(&b'*') => {
                j = skip_comment(bytes, j);
                continue;
            }
            b'(' => parens += 1,
            b')' => parens = parens.saturating_sub(1),
            b';' | b'}' if parens == 0 => return Some(j),
            b'{' if parens == 0 => return None,
            _ => {}
        }
        j += 1;
    }
    Some(bytes.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn palette() -> Palette {
        Palette::new([0x1b, 0x1b, 0x1f])
    }

    fn lightness(css_color: &str) -> f32 {
        let color = parse_legacy_color(css_color)
            .or_else(|| {
                let (name, args) = css_color.split_once('(')?;
                parse_color_function(name, args.trim_end_matches(')'))
            })
            .unwrap();
        color.to_oklab().l
    }

    #[test]
    fn oklab_round_trip() {
        for rgb in [0x000000, 0xffffff, 0x2563eb, 0xd0d7de, 0xff8800] {
            let c = Rgba::from_hex(rgb);
            assert_eq!(Rgba::from_oklab(c.to_oklab(), 1.0), c, "{rgb:06x}");
        }
    }

    #[test]
    fn text_turns_light_and_keeps_hierarchy() {
        let p = palette();
        let body = p.map(Role::Text, Rgba::from_hex(0x222222)).to_oklab().l;
        let muted = p.map(Role::Text, Rgba::from_hex(0x888888)).to_oklab().l;
        assert!(body > 0.8, "{body}");
        assert!(body > muted, "正文应比次要文字更亮：{body} vs {muted}");
        // 本来就亮的文字不变。
        assert_eq!(
            p.map(Role::Text, Rgba::from_hex(0xdddddd)),
            Rgba::from_hex(0xdddddd)
        );
    }

    #[test]
    fn white_background_becomes_canvas() {
        let p = palette();
        assert_eq!(
            p.map(Role::Background, Rgba::from_hex(0xffffff)),
            p.canvas_rgba()
        );
        let soft = p
            .map(Role::Background, Rgba::from_hex(0xf6f8fa))
            .to_oklab()
            .l;
        assert!(soft > p.canvas_lab.l && soft < 0.35, "{soft}");
    }

    #[test]
    fn rewrites_inline_style_colors_only() {
        let p = palette();
        let css = "font-family:'Arial #000'; color: #000 !important; background:url(a.png#fff) #FFF; width: 10px";
        let out = rewrite_css(css, false, &p).unwrap();
        assert!(out.contains("'Arial #000'"), "{out}");
        assert!(out.contains("url(a.png#fff)"), "{out}");
        assert!(out.contains("!important"), "{out}");
        assert!(out.contains("width: 10px"), "{out}");
        assert!(!out.contains("color: #000 "), "{out}");
        assert!(
            lightness(
                out.split("color: ")
                    .nth(1)
                    .unwrap()
                    .split(' ')
                    .next()
                    .unwrap()
            ) > 0.8
        );
    }

    #[test]
    fn rewrites_stylesheet_without_touching_selectors() {
        let p = palette();
        let css = "<!-- a:hover { color: rgb(0, 0, 0) } @media (max-width: 600px) { #header .color { border-left: 1px solid #ccc; } } -->";
        let out = rewrite_css(css, true, &p).unwrap();
        assert!(out.contains("a:hover {"), "{out}");
        assert!(out.contains("#header .color {"), "{out}");
        assert!(!out.contains("rgb(0, 0, 0)"), "{out}");
        assert!(!out.contains("#ccc"), "{out}");
        assert!(out.starts_with("<!--") && out.ends_with("-->"));
    }

    #[test]
    fn non_ascii_css_is_safe() {
        let p = palette();
        let css = "font-family: 微软雅黑, \"等线\"; color: windowtext";
        let out = rewrite_css(css, false, &p).unwrap();
        assert!(
            out.starts_with("font-family: 微软雅黑, \"等线\"; color: #"),
            "{out}"
        );
    }

    #[test]
    fn detects_dark_media_and_designed_backgrounds() {
        assert!(has_dark_media_query(
            "@media (prefers-color-scheme: dark) { body { color: #fff } }"
        ));
        assert!(!has_dark_media_query(
            "@media (prefers-color-scheme: light) { }"
        ));
        assert!(has_designed_background("background-color: #0055ff", false));
        assert!(has_designed_background(
            "background: url(hero.jpg) no-repeat",
            false
        ));
        assert!(has_designed_background(
            ".x { background: linear-gradient(#fff, #eee) }",
            true
        ));
        assert!(!has_designed_background(
            "background-color: #f6f8fa; color: #333",
            false
        ));
        assert!(!has_designed_background("background: transparent", false));
    }

    #[test]
    fn legacy_color_attribute() {
        assert_eq!(parse_legacy_color("#FFF"), Some(Rgba::from_hex(0xffffff)));
        assert_eq!(parse_legacy_color("ffffff"), Some(Rgba::from_hex(0xffffff)));
        assert_eq!(
            parse_legacy_color(" White "),
            Some(Rgba::from_hex(0xffffff))
        );
        assert!(parse_legacy_color("not-a-color").is_none());
    }
}
