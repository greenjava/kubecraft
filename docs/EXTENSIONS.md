# Kubecraft extensions

Kubecraft runs WebAssembly extensions in an embedded Wasmi host. An extension is a
folder under `<config>/extensions/` (Linux: `~/.config/kubecraft/extensions/`,
override with `KUBECRAFT_EXTENSIONS_DIR`) containing:

- `extension.toml` — manifest (id, name, version, `api_version = 1`, capabilities);
- `extension.wasm` — WebAssembly module (or `extension.wat` text during development).

Load or reload extensions from the **Extensions** page of the sidebar. Invalid
extensions are listed under "Extension errors" and skipped.

## Host ABI (v1)

Modules are core WebAssembly modules run with fuel metering (2,000,000 fuel per call).
They may optionally import these host functions from module `kubecraft`:

| Import | Signature | Meaning |
| --- | --- | --- |
| `read` | `(kind_ptr, kind_len, out_ptr, out_cap) -> i32` | Read the prefetched JSON array of raw objects for a resource plural such as `pods`. Returns bytes written, or `-1` capability denied, `-2` no snapshot, `-3` invalid pointer/UTF-8, `-4` output buffer too small. |
| `log` | `(level, ptr, len)` | Append a log line (levels 0..3 = debug/info/warn/error); captured lines are shown under the rendered view. |

Before rendering a command, the host reads the extension's `capabilities.read` list,
fetches the allowed resource kinds from the current cluster (wildcard `*` fetches every
supported built-in kind) and passes the snapshots to the render call. `read` checks the
manifest capability on every call; kinds not requested are denied. Pod log and exec
capabilities are validated in the manifest but not yet exposed as imports.

Required exports:

| Export | Signature | Meaning |
| --- | --- | --- |
| `memory` | memory | Linear memory used for JSON exchange |
| `kubecraft_alloc` | `(len: i32) -> i32` | Reserve `len` bytes and return a pointer for the request |
| `kubecraft_commands` | `() -> i64` | Packed pointer/length of a JSON command list |
| `kubecraft_render` | `(ptr: i32, len: i32) -> i64` | Given a JSON request, return packed JSON view |

A packed value is `ptr | (len << 32)` as an `i64` (unsigned 32-bit halves).
Outputs are capped at 1 MiB and requests at 64 KiB.

`kubecraft_commands` returns either an array or `{"commands": [...]}`:

```json
[{"id": "hello", "title": "Hello from Wasm", "description": "Optional text"}]
```

`kubecraft_render` receives:

```json
{"command": "hello", "action": "refresh"}
```

`action` is `null` for the initial render and holds the clicked button id afterwards.
The response is an array or `{"nodes": [...]}` of declarative nodes, rendered by the host
with the active theme:

```json
{"nodes": [
  {"kind": "heading", "text": "Title"},
  {"kind": "text", "text": "Paragraph"},
  {"kind": "badge", "text": "wasm"},
  {"kind": "table",
   "columns": [{"title": "Pod"}, {"title": "State"}],
   "rows": [["api-1", "Running"]]},
  {"kind": "button", "id": "refresh", "text": "Reload"}
]}
```

## Example

Copy `examples/hello-extension/` into `<config>/extensions/hello-extension/`, open the
Extensions page and click **Reload extensions**, then **Run** next to "Hello from Wasm".
The example is written in WAT (`extension.wat`) to keep the repository free of binary
artifacts; Rust extensions can target `wasm32-unknown-unknown` with `cdylib` and the
same exports.
