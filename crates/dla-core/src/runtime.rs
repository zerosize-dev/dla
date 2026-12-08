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

/// MSBuild switch added to every `dotnet build` DLA starts. Inside a sandbox the project's
/// `.gitmodules` is an unreadable placeholder, and the SDK's git queries fail the build on it
/// ("Error reading git repository information"). Those queries only add source-control
/// metadata to the output, which DLA never uses.
pub const DOTNET_NO_GIT_QUERIES: &str = "-p:EnableSourceControlManagerQueries=false";
