// Leaf module via directory (streaming/mod.rs). This is the target for
// facade + cross-module `use crate::...::streaming::Item` consumer edges.
pub struct StreamItem;

pub fn make_stream() -> StreamItem {
    StreamItem
}
