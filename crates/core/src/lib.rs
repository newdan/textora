//! Textora 文本内核，提供 Unicode 导航、搜索、高亮与文件读写。
//!
//! [`buffer::TextBuffer`] 管理正文、光标、选区和撤销历史。

pub use document::{DocView, DocViewMut};

pub mod buffer;
#[allow(unused)]
pub mod disk_revision;
pub mod document;
pub mod file;
pub mod helpers;
pub mod highlight;
pub mod simd;
pub mod text;
pub mod types;
pub mod unicode;
