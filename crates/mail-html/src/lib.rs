//! 用 [Blitz](https://github.com/DioxusLabs/blitz) 在 CPU 上渲染 HTML 邮件正文。
//!
//! - 解析、样式（Stylo）、布局（Taffy + Parley）都由 Blitz 完成，不执行任何脚本。
//! - 光栅化用 `anyrender_vello_cpu`，不建 GPU 上下文，输出 RGBA 像素，界面层
//!   （CPUI 的 `Frame::pixels`）直接贴图。
//! - 子资源只走 [`Resources`]：`cid:` 与 `data:` 直接给，远程资源默认拦截。
//!
//! 本 crate 不依赖任何界面库。

mod resources;
mod text;
mod view;

pub use resources::{RemoteFetcher, Resources};
pub use text::plain_text_to_html;
pub use view::{HtmlView, LinkHit, Pixels};
