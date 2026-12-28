//! The daemon handshake, pidfile and MCP server identify the running binary.
//! The working project and its package.json may belong to a different product.

use std::sync::LazyLock;

pub const UNKNOWN_VERSION: &str = "0.0.0-unknown";

pub static CODE_GRAPH_PACKAGE_VERSION: LazyLock<String> =
    LazyLock::new(|| env!("CARGO_PKG_VERSION").to_owned());

pub fn code_graph_package_version() -> &'static str {
    CODE_GRAPH_PACKAGE_VERSION.as_str()
}
