//! Runtime (worker) names.

string_enum! {
    /// A language runtime DLA investigates. The wire spelling is also the default
    /// worker key in `coverage.json` and the value of `--lang`.
    pub enum Runtime {
        /// Java, Kotlin and other JVM languages.
        Jvm = "jvm",
        /// Go.
        Go = "go",
        /// Rust.
        Rust = "rust",
        /// Node.js (JavaScript and TypeScript).
        Node = "node",
        /// Python.
        Python = "python",
        /// C and C++.
        Native = "native",
        /// C# on .NET.
        Dotnet = "dotnet",
    }
}

/// Text every temporary dotnet stub carries, so an unfinished path is visible in its
/// output. No finished path returns it.
pub const DOTNET_PENDING_MARKER: &str = "[DOTNET-PENDING]";

impl Runtime {
    /// The accepted `--lang` spellings, joined for help and error text.
    pub fn choices() -> String {
        Self::ALL
            .iter()
            .map(|r| r.as_str())
            .collect::<Vec<_>>()
            .join("|")
    }
}
