//! .NET tool formats: the `dotnet-gcdump report` type table and the one spelling of CLR
//! type names the rest of DLA compares.

mod gcdump;
mod names;

pub use gcdump::{has_gcdump_header, parse_gcdump_report};
pub use names::normalize_type_name;
