(module
  (import "kubecraft" "log" (func $log (param i32 i32 i32)))
  (memory (export "memory") 1)
  (data (i32.const 1024) "[{\"id\":\"hello\",\"title\":\"Hello from Wasm\",\"description\":\"Example command from a WebAssembly extension\"}]")
  (data (i32.const 3000) "hello from extension")
  (data (i32.const 2048) "{\"nodes\":[{\"kind\":\"heading\",\"text\":\"Hello from Kubecraft Wasm\"},{\"kind\":\"text\",\"text\":\"This view was rendered from a WebAssembly extension running in the Wasmi host.\"},{\"kind\":\"badge\",\"text\":\"wasm\"},{\"kind\":\"table\",\"columns\":[{\"title\":\"Pod\"},{\"title\":\"Namespace\"},{\"title\":\"State\"}],\"rows\":[[\"api-1\",\"shop\",\"Running\"],[\"worker-0\",\"batch\",\"Pending\"]]},{\"kind\":\"button\",\"id\":\"refresh\",\"text\":\"Reload view\"}]}")
  (func (export "kubecraft_alloc") (param i32) (result i32)
    i32.const 8192)
  (func (export "kubecraft_commands") (result i64)
    i64.const 442381632512)
  (func (export "kubecraft_render") (param i32 i32) (result i64)
    i32.const 1 i32.const 3000 i32.const 20 call $log
    i64.const 1743756724224))
