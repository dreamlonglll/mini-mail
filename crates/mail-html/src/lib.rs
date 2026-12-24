//! 用 [Blitz](https://github.com/DioxusLabs/blitz) 在 CPU 上渲染 HTML 邮件正文。
//!
//! - 解析、样式（Stylo）、布局（Taffy + Parley）都由 Blitz 完成，不执行任何脚本。
//! - 光栅化用 `anyrender_vello_cpu`，不建 GPU 上下文，输出 RGBA 像素，界面层
//!   （CPUI 的 `Frame::pixels`）直接贴图。
//! - 子资源只走 [`Resources`]：`cid:` 与 `data:` 直接给，远程资源默认拦截。
//! - 嵌套太深的 HTML、特制的样式表和 SVG 会让 Blitz 栈溢出或长时间卡住，[`HtmlView::new`] 直接拒绝，
//!   由调用方改用后备视图；外链的样式表和图片超限时只丢掉这一个。
//! - 深色主题下按邮件内容选配色（[`BodyScheme`]）：自带深色样式的交给它，普通邮件反转成深底浅字，
//!   设计型邮件保持白纸。
//!
//! 本 crate 不依赖任何界面库。

mod dark;
mod nesting;
mod resources;
mod stylesheet;
mod svg;
mod text;
mod view;

pub use dark::{Appearance, BodyScheme};
pub use resources::{RemoteFetcher, Resources};
pub use text::plain_text_to_html;
pub use view::{FindMatch, HtmlView, LinkArea, LinkHit, Pixels};
