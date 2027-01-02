/* Private terminal extension. See Copyright Notice in lua.h. */
#ifndef lrisu_h
#define lrisu_h
#include "lstate.h"
/* Runs before every instruction, and for every character that the lexer or a
** pattern reads, so only the countdown is inline. A retired state keeps its
** countdown at 1, which makes each of its checkpoints due. */
#define luaR_checkpoint(L) \
  (l_unlikely(--G(L)->risu_countdown == 0) ? luaR_due(L) : (void)0)
#define lua_risu_checkpoint(L)	luaR_checkpoint(L)

LUAI_FUNC void luaR_due (lua_State *L);
LUAI_FUNC void luaR_cleanup (lua_State *L, const TValue *value);
LUAI_FUNC int luaR_checkc (lua_State *L, StkId func, lua_CFunction f);
#endif
