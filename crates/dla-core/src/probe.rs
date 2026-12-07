//! The probe report: `.dla/<run>/probe/probe.json`, written by `dla probe`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{runtime::Runtime, vendored::LeftOut};

string_enum! {
    /// Result of one build attempt.
    pub enum BuildStatus {
        /// The build command succeeded.
        Ok = "ok",
        /// The build command failed.
        Failed = "failed",
        /// The build command ran out of time.
        Timeout = "timeout",
        /// No build was attempted (not requested, no consent, or no command found).
        Skipped = "skipped",
    }
}

/// A tool name with the version it reported.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct ToolVersion {
    /// Tool name, for example `java`, `go`, `rustc`.
    pub name: String,
    /// The version it reported, when it ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Why no version is known (not found, timed out, failed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One runtime found in the project.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct RuntimeProbe {
    /// The runtime.
    pub runtime: Runtime,
    /// Project-relative files that identified it (build files first), at most a few.
    pub detected_by: Vec<String>,
    /// Number of source files seen for the runtime.
    pub source_files: u64,
    /// Toolchain versions (`java -version`, `go version`, ...).
    #[serde(default)]
    pub toolchain: Vec<ToolVersion>,
    /// Version the project declares (the `go` line of go.mod, `<release>` in a pom, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_version: Option<String>,
}

/// A backend binary or other analysis tool.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct ToolProbe {
    /// Tool or backend name from the registry.
    pub name: String,
    /// Runtime it serves.
    pub runtime: Runtime,
    /// True when found.
    pub available: bool,
    /// Where it was found: `path` or `tools-dir`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Full path of the binary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Version it reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// How to install it when missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_hint: Option<String>,
}

/// Facts that decide which intrusive steps are possible.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Default)]
pub struct PrivilegeFacts {
    /// Operating system (`linux`, `macos`, `windows`).
    pub os: String,
    /// Numeric user id on Unix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    /// True when running as root (uid 0) or an elevated administrator.
    pub root: bool,
    /// Linux `kernel.yama.ptrace_scope`, when readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ptrace_scope: Option<i32>,
    /// Hints that the process runs inside a container.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub container: Vec<String>,
    /// Output of `csrutil status` on macOS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub macos_sip: Option<String>,
}

/// A test runner found from build files or sources.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct TestRunnerProbe {
    /// Runtime.
    pub runtime: Runtime,
    /// Runner name (`junit`, `testng`, `pytest`, `unittest`, `node --test`, `jest`,
    /// `vitest`, `go test`, `cargo test`, `make test`).
    pub name: String,
    /// Project-relative file that shows it.
    pub evidence: String,
}

/// A library whose presence changes how the harness is configured.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct LibraryProbe {
    /// Runtime.
    pub runtime: Runtime,
    /// Library (`netty`, `hikaricp`, `micrometer`, `tomcat`, `asyncio`, `goleak`, ...).
    pub library: String,
    /// Project-relative file that shows it.
    pub evidence: String,
    /// Flags or settings the M3 harness switches on for it.
    pub harness_flags: Vec<String>,
}

/// A JNI function exported by native code and the managed method it implements.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct BoundaryMethod {
    /// The exported symbol (`Java_shop_codec_Native_open`).
    pub export: String,
    /// The managed method it implements (`shop.codec.Native.open`), from the JNI name.
    pub managed: String,
    /// Where the Java `native` or Kotlin `external` declaration is (`kotlin/shop/Native.kt:7`),
    /// when one was found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_at: Option<String>,
    /// Where the export is defined in the native sources (`native/src/lib.rs:38`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defined_at: Option<String>,
}

/// A foreign-function boundary between two runtimes found in the sources.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct FfiBoundary {
    /// Kind of boundary: `jni`, `pyo3`, `napi` or `cgo`.
    pub kind: String,
    /// Runtime on the managed side.
    pub managed: Runtime,
    /// Runtime on the native side.
    pub native: Runtime,
    /// Library name from `System.loadLibrary("codec")`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<String>,
    /// Project-relative files that load the library.
    #[serde(default)]
    pub loaded_by: Vec<String>,
    /// Project-relative directory of the native crate or the C sources.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_dir: Option<String>,
    /// True when the native side is a Rust crate with `crate-type = ["cdylib"]`.
    #[serde(default)]
    pub cdylib: bool,
    /// Exported JNI functions and the managed methods they implement.
    #[serde(default)]
    pub methods: Vec<BoundaryMethod>,
}

/// What the project's Go toolchain offers DLA.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct GoProbe {
    /// The version of the `go` command that builds the project (`go1.24.7`), when it ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// How the `goroutineleak` profile is reached: `native` (Go 1.27 or newer),
    /// `experiment` (Go 1.26 with `GOEXPERIMENT=goroutineleakprofile`), `toolchain` (a
    /// newer toolchain from the module cache runs a separate leak pass) or `missing`.
    pub goroutineleak: String,
    /// The `GOTOOLCHAIN` value of the leak pass when `goroutineleak` is `toolchain`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leak_toolchain: Option<String>,
    /// The command that makes the capability available, when it is `missing`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_hint: Option<String>,
}

/// What a `global.json` file asks of the .NET SDK, and whether an installed SDK answers it.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct GlobalJson {
    /// Project-relative path of the file (an absolute path when it lies above the project).
    pub path: String,
    /// The `sdk.version` it pins, when it pins one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_version: Option<String>,
    /// The `sdk.rollForward` policy, when set (the default with a pin is `latestPatch`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roll_forward: Option<String>,
    /// False when no installed SDK satisfies the pin: every `dotnet` command then exits 155.
    pub resolves: bool,
}

/// One tool and whether it can be used.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct ToolStatus {
    /// Tool name (`dotnet-gcdump`).
    pub name: String,
    /// True when found.
    pub available: bool,
    /// Full path, when found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The command that installs it, when missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_hint: Option<String>,
}

/// What the project's .NET toolchain offers DLA.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq, Default)]
pub struct DotnetProbe {
    /// Installed SDK versions (`dotnet --list-sdks`: `8.0.134`).
    #[serde(default)]
    pub sdks: Vec<String>,
    /// Installed runtimes (`dotnet --list-runtimes`: `Microsoft.NETCore.App 8.0.34`).
    #[serde(default)]
    pub runtimes: Vec<String>,
    /// The `global.json` that applies to the project, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_json: Option<GlobalJson>,
    /// The diagnostic tools DLA uses (`dotnet-gcdump`, `dotnet-counters`, `dotnet-dump`,
    /// `dotnet-trace`).
    #[serde(default)]
    pub tools: Vec<ToolStatus>,
    /// Facts the reader must know: a missing `dotnet`, a pin that nothing satisfies, a
    /// `.slnx` file an SDK 8 cannot read.
    #[serde(default)]
    pub notes: Vec<String>,
}

string_enum! {
    /// Three-valued result of a known-leak check.
    pub enum Verdict {
        /// The project's files show the condition.
        True = "true",
        /// The project's files rule the condition out.
        False = "false",
        /// The files cannot decide.
        Maybe = "maybe",
    }
}

/// The check of one `data/known-leaks.toml` entry against the project. Context for the
/// analysis; never a finding.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct KnownLeakVerdict {
    /// Entry ID.
    pub id: String,
    /// The result.
    pub verdict: Verdict,
    /// The deciding fact, short (a file, a version or the missing piece).
    pub why: String,
}

/// One build attempt (`dla probe --build`).
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct BuildProbe {
    /// Runtime built.
    pub runtime: Runtime,
    /// The command line that was (or would be) run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Outcome.
    pub status: BuildStatus,
    /// Exit code, when the command ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Wall time in milliseconds.
    #[serde(default)]
    pub duration_ms: u64,
    /// Last lines of the combined output, or the reason for `skipped`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_tail: Option<String>,
}

/// The full probe report.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct ProbeReport {
    /// Schema version.
    pub schema_version: u32,
    /// Absolute project root that was probed.
    pub project: String,
    /// Runtimes detected.
    #[serde(default)]
    pub runtimes: Vec<RuntimeProbe>,
    /// Backend and analysis tools, found or missing, for each detected runtime.
    #[serde(default)]
    pub tools: Vec<ToolProbe>,
    /// Privilege facts.
    pub privilege: PrivilegeFacts,
    /// Test runners.
    #[serde(default)]
    pub test_runners: Vec<TestRunnerProbe>,
    /// Libraries and the harness flags they imply.
    #[serde(default)]
    pub libraries: Vec<LibraryProbe>,
    /// Build attempts (empty without `--build`).
    #[serde(default)]
    pub builds: Vec<BuildProbe>,
    /// Foreign-function boundaries between runtimes (JNI).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boundaries: Vec<FfiBoundary>,
    /// The Go toolchain and its goroutineleak capability (Go projects only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub go: Option<GoProbe>,
    /// The .NET SDKs, runtimes, `global.json` and diagnostic tools (C# projects only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dotnet: Option<DotnetProbe>,
    /// Known-leak entries checked against the project (runtimes found only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub known_leaks: Vec<KnownLeakVerdict>,
    /// What was left out of the walk by default: vendored directories, generated files, and
    /// the runtimes whose whole code base lies in such places (`dla run init --include`
    /// brings a path back).
    #[serde(default, skip_serializing_if = "LeftOut::is_empty")]
    pub left_out: LeftOut,
}
