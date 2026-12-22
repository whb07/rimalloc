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
//
// The `noexcept` operators below call the new-handler, so the compiler attaches the C++
// personality routine to them. That reference is weak for the same reason: a process that is not
// C++ has nothing to resolve it with and no exception that could reach it.
// Clang also calls the two functions that end the process when a handler throws out of a `noexcept`
// operator.
__asm__(".weak __gxx_personality_v0");
__asm__(".weak __cxa_begin_catch");
__asm__(".weak _ZSt9terminatev");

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

static bool rimalloc_valid_cxx_alignment(size_t align) noexcept {
  return align != 0 && (align & (align - 1)) == 0;
}

template <typename Alloc>
static void* rimalloc_cxx_try_alloc(Alloc alloc) {
  for (;;) {
    if (void* p = alloc(); p != nullptr) return p;
    std::new_handler handler = rimalloc_cxx_get_new_handler();
    if (handler == nullptr) return nullptr;
    handler();
  }
}

static void* rimalloc_cxx_try_new(size_t size) {
  return rimalloc_cxx_try_alloc([size] { return __rimalloc_cxx_malloc(size); });
}

static void* rimalloc_cxx_new_impl(size_t size) {
  void* p = rimalloc_cxx_try_new(size);
  if (p == nullptr) rimalloc_cxx_throw_bad_alloc();
  return p;
}

extern "C" __attribute__((visibility("hidden"))) void* __rimalloc_cxx_new_slow(size_t size) {
  return rimalloc_cxx_new_impl(size);
}

static void* rimalloc_cxx_try_new_aligned(size_t size, std::align_val_t alignment) {
  const size_t align = static_cast<size_t>(alignment);
  if (!rimalloc_valid_cxx_alignment(align)) return nullptr;
  return rimalloc_cxx_try_alloc(
      [size, align] { return __rimalloc_cxx_malloc_aligned(size, align); });
}

static void* rimalloc_cxx_new_aligned_impl(size_t size, std::align_val_t alignment) {
  void* p = rimalloc_cxx_try_new_aligned(size, alignment);
  if (p == nullptr) rimalloc_cxx_throw_bad_alloc();
  return p;
}

#if !defined(RIMALLOC_CXX_USE_FAST_NEW)
void* operator new(size_t size) {
  return rimalloc_cxx_new_impl(size);
}

void* operator new[](size_t size) {
  return rimalloc_cxx_new_impl(size);
}
#endif

void* operator new(size_t size, const std::nothrow_t&) noexcept {
  return rimalloc_cxx_try_new(size);
}

void* operator new[](size_t size, const std::nothrow_t&) noexcept {
  return rimalloc_cxx_try_new(size);
}

void* operator new(size_t size, std::align_val_t alignment) {
  return rimalloc_cxx_new_aligned_impl(size, alignment);
}

void* operator new[](size_t size, std::align_val_t alignment) {
  return rimalloc_cxx_new_aligned_impl(size, alignment);
}

void* operator new(size_t size, std::align_val_t alignment, const std::nothrow_t&) noexcept {
  return rimalloc_cxx_try_new_aligned(size, alignment);
}

void* operator new[](size_t size, std::align_val_t alignment, const std::nothrow_t&) noexcept {
  return rimalloc_cxx_try_new_aligned(size, alignment);
}
