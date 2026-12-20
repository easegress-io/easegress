(component
  (core module $module
    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      i32.const 1024)
    (func (export "transform") (param $pointer i32) (param $length i32) (result i32)
      i32.const 0
      local.get $pointer
      i32.store
      i32.const 4
      local.get $length
      i32.store
      i32.const 0))
  (core instance $instance (instantiate $module))
  (alias core export $instance "memory" (core memory $memory))
  (alias core export $instance "realloc" (core func $realloc))
  (alias core export $instance "transform" (core func $transform))
  (func (export "transform") (param "input" string) (result string)
    (canon lift (core func $transform)
      (memory $memory)
      (realloc $realloc))))
