//! Registry v1 reader: admission, model selectors and exact pricing.
//!
//! The complete public document is retained independently of execution support.
//! No registry contents execute code or resolve ambient credentials here, and
//! the reader performs no I/O. Catalog synchronization belongs to `dist-helper`.

pub mod document;
pub mod json;
pub mod pricing;
pub mod selector;
