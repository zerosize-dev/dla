**Full Changelog**: https://github.com/zerosize-dev/dla/compare/v1.0.0-rc.2...v1.0.0-rc.3

**Fixed in this release.** In a sandboxed Claude Code session, `dla install` puts its tools in `<project>/.dla/tools` (the plugin data directory is read-only there). A capture whose tools could not be installed no longer holds the run. DLA's .NET builds no longer query git, which the sandbox blocks. On Linux, a .NET capture in the sandbox needs `sandbox.network.allowAllUnixSockets`; see the README.

**Known open issues.** Both were already in 1.0.0-rc.2 and are recorded in docs/VERIFY.md. Because of them, CI's dynamic acceptance was red on the commits of this release; every test suite passed.
- The `dotnet-price-feed` fixture often fails on Linux and macOS. A heap dump whose stack is scanned conservatively can give the leak's set another name, and on macOS in-run dumps can freeze after `Main` returns.
- `go-buffer-pool` can run a `dla alloc-test` past CI's 900 s limit per command when a noisy column passes the trend gate.

