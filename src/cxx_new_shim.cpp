#include <dlfcn.h>
#include <new>
#include <stddef.h>
#include <stdlib.h>

extern "C" {
__attribute__((visibility("hidden"))) void* __rimalloc_cxx_malloc(size_t size) noexcept;
__attribute__((visibility("hidden"))) void* __rimalloc_cxx_malloc_aligned(
    size_t size, size_t alignment) noexcept;
}

// The C++ runtime is looked up when an allocation fails instead of being linked, so the library
// does not load libstdc++ into processes that are not C++. A C++ program already has it loaded;
// elsewhere there is no handler to call and nothing to catch the exception, so failure aborts.
static std::new_handler rimalloc_cxx_get_new_handler() {
  using get_new_handler_fn = std::new_handler (*)();
  auto get = reinterpret_cast<get_new_handler_fn>(dlsym(RTLD_DEFAULT, "_ZSt15get_new_handlerv"));
  return get != nullptr ? get() : nullptr;
}

[[noreturn]] static void rimalloc_cxx_throw_bad_alloc() {
  using throw_fn = void (*)();
  auto raise = reinterpret_cast<throw_fn>(dlsym(RTLD_DEFAULT, "_ZSt17__throw_bad_allocv"));
  if (raise != nullptr) raise();  // std::__throw_bad_alloc(): throws std::bad_alloc
  abort();
}

static void* rimalloc_cxx_new_impl(size_t size) {
  for (;;) {
    void* p = __rimalloc_cxx_malloc(size);
    if (p != nullptr) return p;
    std::new_handler handler = rimalloc_cxx_get_new_handler();
    if (handler == nullptr) rimalloc_cxx_throw_bad_alloc();
    handler();
  }
}

extern "C" __attribute__((visibility("hidden"))) void* __rimalloc_cxx_new_slow(size_t size) {
  return rimalloc_cxx_new_impl(size);
}

static bool rimalloc_valid_cxx_alignment(size_t align) noexcept {
  return align != 0 && (align & (align - 1)) == 0;
}

static void* rimalloc_cxx_new_nothrow_impl(size_t size) noexcept {
  for (;;) {
    void* p = __rimalloc_cxx_malloc(size);
    if (p != nullptr) return p;
    std::new_handler handler = rimalloc_cxx_get_new_handler();
    if (handler == nullptr) return nullptr;
    handler();
  }
}

static void* rimalloc_cxx_new_aligned_impl(size_t size, std::align_val_t alignment) {
  const size_t align = static_cast<size_t>(alignment);
  if (!rimalloc_valid_cxx_alignment(align)) rimalloc_cxx_throw_bad_alloc();
  for (;;) {
    void* p = __rimalloc_cxx_malloc_aligned(size, align);
    if (p != nullptr) return p;
    std::new_handler handler = rimalloc_cxx_get_new_handler();
    if (handler == nullptr) rimalloc_cxx_throw_bad_alloc();
    handler();
  }
}

static void* rimalloc_cxx_new_aligned_nothrow_impl(
    size_t size, std::align_val_t alignment) noexcept {
  const size_t align = static_cast<size_t>(alignment);
  if (!rimalloc_valid_cxx_alignment(align)) return nullptr;
  for (;;) {
    void* p = __rimalloc_cxx_malloc_aligned(size, align);
    if (p != nullptr) return p;
    std::new_handler handler = rimalloc_cxx_get_new_handler();
    if (handler == nullptr) return nullptr;
    handler();
  }
}

#if !defined(MI_CXX_USE_FAST_NEW)
void* operator new(size_t size) {
  return rimalloc_cxx_new_impl(size);
}

void* operator new[](size_t size) {
  return rimalloc_cxx_new_impl(size);
}
#endif

void* operator new(size_t size, const std::nothrow_t&) noexcept {
  return rimalloc_cxx_new_nothrow_impl(size);
}

void* operator new[](size_t size, const std::nothrow_t&) noexcept {
  return rimalloc_cxx_new_nothrow_impl(size);
}

void* operator new(size_t size, std::align_val_t alignment) {
  return rimalloc_cxx_new_aligned_impl(size, alignment);
}

void* operator new[](size_t size, std::align_val_t alignment) {
  return rimalloc_cxx_new_aligned_impl(size, alignment);
}

void* operator new(size_t size, std::align_val_t alignment, const std::nothrow_t&) noexcept {
  return rimalloc_cxx_new_aligned_nothrow_impl(size, alignment);
}

void* operator new[](size_t size, std::align_val_t alignment, const std::nothrow_t&) noexcept {
  return rimalloc_cxx_new_aligned_nothrow_impl(size, alignment);
}
