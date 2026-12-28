//! Import path and import-binding resolution.
//!
//! 这一层把语言前端提取出的 import/require/use 统一成 `ImportMapping`，再由
//! 子模块按语言解析到文件或具体符号。公共 helper 保持无状态，方便 resolver
//! 缓存按文件粒度复用。

mod arkts;
mod cfml;
mod cobol;
mod common;
mod cpp;
mod erlang;
mod exports;
mod go;
mod jvm;
mod mappings;
mod nix;
mod path;
mod php;
mod python;
mod re_exports;
mod rust;
mod script_requires;
mod solidity;
mod terraform;
mod vbnet;
mod via;
pub use vbnet::resolve_vbnet_reference;

pub use arkts::resolve_arkts_reference;
pub use cfml::resolve_cfml_reference;
pub use cobol::resolve_cobol_reference;
pub use cpp::{clear_cpp_include_dir_cache, load_cpp_include_dirs};
pub use erlang::resolve_erlang_reference;
pub use jvm::resolve_jvm_import;
pub use mappings::{clear_import_mapping_cache, extract_import_mappings};
pub(crate) use mappings::{parse_script, script_imports};
pub use nix::resolve_nix_import;
pub use path::resolve_import_path;
pub(crate) use path::{TS_OUTPUT_EXTENSIONS, module_base_paths};
pub use php::is_php_include_path_ref;
pub use re_exports::extract_re_exports;
pub(crate) use re_exports::script_exports;
pub use solidity::resolve_solidity_reference;
pub use terraform::resolve_terraform_reference;
pub use via::resolve_via_import;
