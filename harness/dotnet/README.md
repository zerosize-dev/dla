# .NET harness

Placeholder. The agent, the helper, the driver and the xUnit loop are written step by step; this
file is filled with the environment contract of the .NET harness when they are done.

Layout:

- `agent/`: the `DlaAgent` assembly (start-up hook and measurement code).
- `tools/`: the `DlaDotnetTools` helper that reads dumps and traces.
- `tests/`: xUnit tests of the two projects above (`dotnet test harness/dotnet/tests`).
- `driver/`: the driver project and source templates (`*.tmpl`, not built on their own).
- `loop/xunit2/`: the xUnit v2 loop templates (`*.tmpl`, not built on their own).
