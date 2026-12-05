Sample outputs of the helper, for the Rust adapters.

- `heap.json`: `DlaDotnetTools heap` on a `dotnet-dump collect --type Heap` dump of `apps/holder`
  (static `Holder.Items`, key `static:Holder.Items`). Runtime 8.0 on Linux.
- `alloc.json`: `DlaDotnetTools alloc --pdb-dir <holder build dir> --top 6` on a trace of `apps/holder`
  (`DOTNET_EventPipeConfig=Microsoft-Windows-DotNETRuntime:0x1:5`). The absolute source path prefix
  was replaced by the repository-relative `harness/dotnet/tests/`; nothing else was edited.
