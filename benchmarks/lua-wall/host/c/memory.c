/* The memory of an engine. It grows inside reserved addresses, and moves to a larger reservation when they are full.
   Only for WASM_RT_USE_MMAP=0: otherwise the generated code takes the address for fixed.
   Nothing here ends the process: what the system refuses ends the engine or is an allocation that fails inside it. */
#include "wasm-rt.h"
#include <string.h>
#ifdef _WIN32
#include <windows.h>
static void* reserve(size_t bytes) { return VirtualAlloc(NULL, bytes, MEM_RESERVE, PAGE_NOACCESS); }
static bool commit(uint8_t* at, size_t bytes) { return !bytes || VirtualAlloc(at, bytes, MEM_COMMIT, PAGE_READWRITE); }
static void release(void* at, size_t bytes) { (void)bytes; VirtualFree(at, 0, MEM_RELEASE); }
#else
#include <sys/mman.h>
static void* reserve(size_t bytes) { void* at = mmap(NULL, bytes, PROT_NONE, MAP_PRIVATE | MAP_ANON, -1, 0); return at == MAP_FAILED ? NULL : at; }
static bool commit(uint8_t* at, size_t bytes) { return !bytes || !mprotect(at, bytes, PROT_READ | PROT_WRITE); }
static void release(void* at, size_t bytes) { munmap(at, bytes); }
#endif

/* The addresses that belong to a size. Few engines leave the first step. */
static size_t room(size_t bytes) {
  size_t step = (size_t)32 << 20;
  while (step < bytes) step *= 3;
  return step;
}

void wasm_rt_allocate_memory(wasm_rt_memory_t* memory, uint64_t pages, uint64_t most, bool is64, uint32_t page) {
  size_t bytes = (size_t)(pages * page);
  uint8_t* data = reserve(room(bytes));
  if (data && !commit(data, bytes)) { release(data, room(bytes)); data = NULL; }
  *memory = (wasm_rt_memory_t){ .data = data, .page_size = page, .pages = data ? pages : 0, .max_pages = most, .size = data ? bytes : 0, .is64 = is64 };
  if (!data) wasm_rt_trap(WASM_RT_TRAP_OOB);
}

uint64_t wasm_rt_grow_memory(wasm_rt_memory_t* memory, uint64_t more) {
  uint64_t before = memory->pages;
  if (more > memory->max_pages - before) return UINT64_MAX;
  size_t old = (size_t)memory->size, bytes = old + (size_t)(more * memory->page_size);
  if (room(bytes) == room(old)) {
    if (!commit(memory->data + old, bytes - old)) return UINT64_MAX;
  } else {
    uint8_t* data = reserve(room(bytes));
    if (!data) return UINT64_MAX;
    if (!commit(data, bytes)) { release(data, room(bytes)); return UINT64_MAX; }
    memcpy(data, memory->data, old);
    release(memory->data, room(old));
    memory->data = data;
  }
  memory->pages = before + more;
  memory->size = bytes;
  return before;
}

void wasm_rt_free_memory(wasm_rt_memory_t* memory) {
  if (memory->data) release(memory->data, room((size_t)memory->size));
  memory->data = NULL;
}
