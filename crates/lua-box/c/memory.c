/* The memory of an engine. It grows inside reserved addresses, and moves to a larger reservation when they are full.
   The generated code reads the address again wherever the memory may have grown: keep-address.mjs sees to that.
   What the host or the system refuses here is an allocation that fails inside the engine. Only the table of functions,
   about 20 KB at the start of an engine, comes from the runtime of wasm2c, which ends the process without it. */
#include "wasm-rt.h"
#include "memory.h"
#include <string.h>
#ifdef _WIN32
#if !defined(_WIN32_WINNT) || _WIN32_WINNT < 0x0603
#undef _WIN32_WINNT
/* For DiscardVirtualMemory. */
#define _WIN32_WINNT 0x0603
#endif
#include <windows.h>
static void* reserve(size_t bytes) { return VirtualAlloc(NULL, bytes, MEM_RESERVE, PAGE_NOACCESS); }
static bool commit(uint8_t* at, size_t bytes) { return !bytes || VirtualAlloc(at, bytes, MEM_COMMIT, PAGE_READWRITE); }
static void release(void* at, size_t bytes) { (void)bytes; VirtualFree(at, 0, MEM_RELEASE); }
static size_t page(void) { SYSTEM_INFO info; GetSystemInfo(&info); return info.dwPageSize; }
/* The pages stay committed, so that a later write cannot fail. */
static size_t discard(void* at, size_t bytes) { return DiscardVirtualMemory(at, bytes) == ERROR_SUCCESS ? bytes : 0; }
#else
#include <sys/mman.h>
#include <unistd.h>
static void* reserve(size_t bytes) { void* at = mmap(NULL, bytes, PROT_NONE, MAP_PRIVATE | MAP_ANON, -1, 0); return at == MAP_FAILED ? NULL : at; }
static bool commit(uint8_t* at, size_t bytes) { return !bytes || !mprotect(at, bytes, PROT_READ | PROT_WRITE); }
static void release(void* at, size_t bytes) { munmap(at, bytes); }
static size_t page(void) { return (size_t)sysconf(_SC_PAGESIZE); }
#ifdef __APPLE__
/* An advice leaves the pages on the account of the process. New ones in their place do not. */
static size_t discard(void* at, size_t bytes) {
  return mmap(at, bytes, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON | MAP_FIXED, -1, 0) == at ? bytes : LUA_BOX_LOST;
}
#else
static size_t discard(void* at, size_t bytes) { return madvise(at, bytes, MADV_DONTNEED) ? 0 : bytes; }
#endif
#endif

/* The addresses that belong to a size. Few engines leave the first step. */
static size_t room(size_t bytes) {
  size_t step = (size_t)32 << 20;
  while (step < bytes) step *= 3;
  return step;
}

/* Addresses with `bytes` of memory at their start, or NULL. */
static uint8_t* block(size_t bytes) {
  uint8_t* data = reserve(room(bytes));
  if (data && !commit(data, bytes)) { release(data, room(bytes)); data = NULL; }
  return data;
}

#ifdef LUA_BOX_MOVING_MEMORY
/* For tests. Every growth moves the memory. The old addresses stay taken without access, so that any use of them ends the
   process. */
#include <stdlib.h>
static bool stays(size_t old, size_t bytes) { (void)old; (void)bytes; return false; }
static void leave(void* at, size_t bytes) {
#ifdef _WIN32
  if (!VirtualFree(at, bytes, MEM_DECOMMIT)) abort();
#else
  if (mmap(at, bytes, PROT_NONE, MAP_PRIVATE | MAP_ANON | MAP_FIXED, -1, 0) == MAP_FAILED) abort();
#endif
}
#else
static bool stays(size_t old, size_t bytes) { return room(bytes) == room(old); }
static void leave(void* at, size_t bytes) { release(at, bytes); }
#endif

void wasm_rt_allocate_memory(wasm_rt_memory_t* memory, uint64_t pages, uint64_t most, bool is64, uint32_t page) {
  size_t bytes = (size_t)(pages * page);
  *memory = (wasm_rt_memory_t){ .page_size = page, .max_pages = most, .is64 = is64 };
  if (!lua_box_admit(memory, bytes)) wasm_rt_trap(WASM_RT_TRAP_OOB);
  memory->data = block(bytes);
  if (!memory->data) { lua_box_refund(memory, bytes, true); wasm_rt_trap(WASM_RT_TRAP_OOB); }
  memory->pages = pages;
  memory->size = bytes;
}

/* Both the old and the new memory are there while it moves. The account has the new one only. */
static bool grow(wasm_rt_memory_t* memory, size_t old, size_t bytes) {
  if (stays(old, bytes)) return commit(memory->data + old, bytes - old);
  uint8_t* data = block(bytes);
  if (!data) return false;
  memcpy(data, memory->data, old);
  leave(memory->data, room(old));
  memory->data = data;
  return true;
}

uint64_t wasm_rt_grow_memory(wasm_rt_memory_t* memory, uint64_t more) {
  uint64_t before = memory->pages;
  if (more > memory->max_pages - before) return UINT64_MAX;
  size_t old = (size_t)memory->size, added = (size_t)(more * memory->page_size);
  if (!lua_box_admit(memory, added)) return UINT64_MAX;
  if (!grow(memory, old, old + added)) { lua_box_refund(memory, added, true); return UINT64_MAX; }
  memory->pages = before + more;
  memory->size = old + added;
  return before;
}

size_t lua_box_discard(wasm_rt_memory_t* memory, size_t start, size_t count) {
  size_t whole = page(), from = (start + whole - 1) / whole * whole, to = (start + count) / whole * whole;
  return to > from ? discard(memory->data + from, to - from) : 0;
}

void wasm_rt_free_memory(wasm_rt_memory_t* memory) {
  if (!memory->data) return;
  release(memory->data, room((size_t)memory->size));
  lua_box_refund(memory, (size_t)memory->size, false);
  memory->data = NULL;
  memory->size = memory->pages = 0;
}
