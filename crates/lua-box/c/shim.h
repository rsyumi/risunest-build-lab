#ifndef LUA_BOX_SHIM_H_
#define LUA_BOX_SHIM_H_
#include "guest.h"
#include "guard.h"

struct lua_box;
struct w2c_env { lua_box_guard guard; struct lua_box* own; };
struct w2c_wasi__snapshot__preview1 { struct lua_box* own; };

typedef struct lua_box {
  w2c_guest guest;
  struct w2c_env env;
  struct w2c_wasi__snapshot__preview1 wasi;
  void* host;
} lua_box;

/* The ends of the stack of this thread. */
void lua_box_thread(uintptr_t* low, uintptr_t* high);
#endif
