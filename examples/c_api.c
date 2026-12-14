/*
This crate's default release library is an rlib for Rust consumers with zero
exported C symbols. C consumers build an explicit `rimalloc-capi` artifact or
use `scripts/build-release-artifacts.py`.

Dynamic C ABI example (Linux / macOS):

  rm -rf target/c-api-example
  cargo build -p rimalloc-capi --features c-abi --release \
    --target-dir target/c-api-example
  cc examples/c_api.c \
    -Iinclude \
    target/c-api-example/release/librimalloc.so \
    -Wl,-rpath,"$PWD/target/c-api-example/release" \
    -pthread -ldl -lm \
    -o target/c-api-example/c_api_dynamic
  target/c-api-example/c_api_dynamic

Static C ABI preview example:

  cargo build -p rimalloc-capi --features c-abi --release \
    --target-dir target/c-api-example
  cc examples/c_api.c \
    -Iinclude \
    target/c-api-example/release/librimalloc.a \
    -pthread -ldl -lm \
    -o target/c-api-example/c_api_static
  target/c-api-example/c_api_static
*/

#include <assert.h>
#include <rimalloc.h>
#include <stddef.h>

int main(void) {
  void* p = rimalloc_alloc(64, 0);
  assert(p != NULL);
  assert(rimalloc_owns(p));
  assert(rimalloc_usable_size(p) >= 64);
  rimalloc_free_sized(p, 64, 0);
  return 0;
}
