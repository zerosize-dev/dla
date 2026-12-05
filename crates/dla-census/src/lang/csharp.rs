//! C# holders.
//!
//! The skeleton only names the symbols the per-language matches need. The census reads no
//! C# holder until the census package fills this file.

use super::Cx;
use crate::parse::tree_sitter::Node;

/// Node kinds that declare a type.
pub const CLASS_KINDS: &[&str] = &[
    "class_declaration",
    "struct_declaration",
    "interface_declaration",
    "record_declaration",
];

/// Node kinds that declare a method or a constructor.
pub const FN_KINDS: &[&str] = &[
    "method_declaration",
    "constructor_declaration",
    "local_function_statement",
];

/// Finds the holders of one C# file. Nothing yet.
pub fn holders(_cx: &mut Cx<'_>, _root: Node<'_>) {}
