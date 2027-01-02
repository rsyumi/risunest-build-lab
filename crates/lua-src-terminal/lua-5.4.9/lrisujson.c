/*
** The JSON library of the scripts, for ordinary input.
** See Copyright Notice in lua.h
*/

#define lrisujson_c
#define LUA_LIB

#include "lprefix.h"


#include <math.h>
#include <stdio.h>
#include <string.h>

#include "lua.h"

#include "lauxlib.h"
#include "lualib.h"
#include "lrisu.h"


/*
** The library is 'json.lua' of rxi, which the app hands to the engine as a
** source. 'lua_risu_json' puts a function of this file before its recursion.
** That function answers input of which each step of the library is known. It
** gives up on everything else, and then the library works on the same input
** from the start, with its errors and with what a script has replaced.
**
** Nothing here changes what a script can see, and the only code of a script
** that can run meanwhile are finalizers. While a table is walked through there
** is nothing that starts a collection with them: the text grows without, and
** the names to look up are ready. What 'decode' has made so far is out of
** their reach.
*/


/* Deeper values are left to the library. */
#define MAXDEPTH	100

/* Bytes of a text that are read between two checkpoints. */
#define STRIDE		256

/* Space up to this size stays for the next text of a 'decode'. */
#define KEPT		(64 * 1024)


/*
** {======================================================
** What the library looks up
** =======================================================
*/

/* the input that makes the library look something up */
#define LOADING		1  /* when it is loaded: it keeps these */
#define ANYVALUE	2  /* encode */
#define ATABLE		4
#define ASTRING		8
#define ACONTROL	16
#define ANUMBER		32
#define ANYTEXT		64  /* decode */
#define ESCAPED		128
#define HEXADECIMAL	256
#define NUMERAL		512

/* where it looks: global, in a global table, or as a method of a string */
#define GLOBAL	0
#define TABLE	1
#define STRING	2
#define MATH	3
#define METHOD	4

static const struct {
  short input;
  short where;
  const char *name;
} lookups[] = {
  {LOADING, GLOBAL, "select"},
  {LOADING, GLOBAL, "tostring"},
  {LOADING | ATABLE, GLOBAL, "pairs"},
  {ANYVALUE, GLOBAL, "type"},
  {ATABLE, GLOBAL, "rawget"},
  {ATABLE, GLOBAL, "next"},
  {ATABLE, GLOBAL, "ipairs"},
  {HEXADECIMAL | NUMERAL, GLOBAL, "tonumber"},
  {ATABLE, TABLE, "insert"},
  {ATABLE | ESCAPED, TABLE, "concat"},
  {ASTRING, METHOD, "gsub"},
  {ACONTROL | ANYTEXT, METHOD, "byte"},
  {ANYTEXT, METHOD, "sub"},
  {ANYTEXT, METHOD, "find"},
  {HEXADECIMAL, METHOD, "match"},
  {HEXADECIMAL, STRING, "char"},
  {ACONTROL | ANUMBER, STRING, "format"},
  {ANUMBER, MATH, "huge"},
  {HEXADECIMAL, MATH, "floor"}
};

static const char *const places[] = {"table", "string", "math", "__index"};

#define NPLACES		((int)(sizeof(places) / sizeof(places[0])))
#define NLOOKUPS	((int)(sizeof(lookups) / sizeof(lookups[0])))

/*
** The functions of this file have these upvalues: the names of the places,
** the names of the lookups, and what was found when the state was made.
*/
#define placename(i)	(i)
#define lookupname(i)	(NPLACES + 1 + (i))
#define firstfound(i)	(NPLACES + NLOOKUPS + 1 + (i))
#define NKEPT		(NPLACES + 2 * NLOOKUPS)


/*
** Pushes what the library finds for lookup 'i', or nil if there is nothing
** without a metamethod. The place of the lookup before it is below that, and
** is replaced by the one of this lookup. With 'up' the names are upvalues,
** otherwise they are at the start of the stack.
*/
#define keptat(i)	(up ? lua_upvalueindex(i) : (i))

static void lookup (lua_State *L, int i, int *place, int up) {
  int where = lookups[i].where;
  if (where != *place) {
    *place = where;
    lua_pop(L, 1);
    if (where != METHOD)
      lua_pushglobaltable(L);
    else if (!lua_getmetatable(L, keptat(placename(METHOD))))
      lua_pushnil(L);
    if (where != GLOBAL && lua_istable(L, -1)) {
      lua_pushvalue(L, keptat(placename(where)));
      lua_rawget(L, -2);
      lua_remove(L, -2);
    }
  }
  if (lua_istable(L, -1)) {
    lua_pushvalue(L, keptat(lookupname(i)));
    lua_rawget(L, -2);
  }
  else
    lua_pushnil(L);
}


/*
** Whether everything that 'input' makes the library look up is what it was
** when the state was made.
*/
static int original (lua_State *L, int *seen, int input) {
  int i, place = -1, same = 1;
  if (*seen & input) return 1;
  lua_pushnil(L);
  for (i = 0; same && i < NLOOKUPS; i++) {
    if (lookups[i].input & input) {
      lookup(L, i, &place, 1);
      same = lua_rawequal(L, -1, lua_upvalueindex(firstfound(i)));
      lua_pop(L, 1);
    }
  }
  lua_pop(L, 1);
  *seen |= input;
  return same;
}

/* }====================================================== */


/* the byte 'b' eight times */
#define EIGHT(b)	(~(lua_Unsigned)0 / 255 * (b))

/* in its highest bits, whether one of the bytes of 'w' is less than 'n' */
#define HASLESS(w,n)	(((w) - EIGHT(n)) & ~(w))


/*
** The first byte from 's' on that stands escaped in JSON, or 'e'.
*/
static const char *plain (lua_State *L, const char *s, const char *e) {
  while (s < e) {
    const char *stride = (e - s > STRIDE) ? s + STRIDE : e;
    lua_risu_checkpoint(L);
    for (; stride - s >= 8; s += 8) {
      lua_Unsigned w;
      memcpy(&w, s, 8);
      if ((HASLESS(w, 32) | HASLESS(w ^ EIGHT('"'), 1) |
           HASLESS(w ^ EIGHT('\\'), 1)) & EIGHT(128))
        break;
    }
    for (; s < stride; s++) {
      if ((unsigned char)*s < 32 || *s == '"' || *s == '\\') return s;
    }
  }
  return e;
}


/*
** {======================================================
** Encode
** =======================================================
*/

/* how the work on a value ends */
#define DONE	0
#define ODD	1  /* the library has to do it */
#define FULL	2  /* the text needs a box */

#define must(e)	{ int end = (e); if (end != DONE) return end; }


typedef struct Encoder {
  lua_State *L;
  int seen;  /* see 'original' */
  int box;  /* stack index of the box of 'b', or 0 */
  const void *path[MAXDEPTH];  /* the tables around the value */
  luaL_Buffer b;
} Encoder;


/*
** Space for 'n' more bytes, or NULL if that takes a box and there is none.
** The functions for buffers look for the box on the top of the stack.
*/
static char *space (Encoder *E, size_t n) {
  luaL_Buffer *b = &E->b;
  if (b->size - b->n < n) {
    if (!E->box) return NULL;
    lua_pushvalue(E->L, E->box);
    luaL_prepbuffsize(b, n);
    lua_pop(E->L, 1);
  }
  return luaL_buffaddr(b) + luaL_bufflen(b);
}


static int put (Encoder *E, const char *s, size_t n) {
  char *to = space(E, n);
  if (to == NULL) return FULL;
  memcpy(to, s, n);
  luaL_addsize(&E->b, n);
  return DONE;
}


static int putescape (Encoder *E, unsigned char c) {
  char s[6] = {'\\', 0, '0', '0', 0, 0};
  switch (c) {
    case '"': case '\\': s[1] = (char)c; break;
    case '\b': s[1] = 'b'; break;
    case '\f': s[1] = 'f'; break;
    case '\n': s[1] = 'n'; break;
    case '\r': s[1] = 'r'; break;
    case '\t': s[1] = 't'; break;
    default:
      if (!original(E->L, &E->seen, ACONTROL)) return ODD;
      s[1] = 'u';
      s[4] = (char)('0' + (c >> 4));
      s[5] = "0123456789abcdef"[c & 15];
      return put(E, s, 6);
  }
  return put(E, s, 2);
}


static int putstring (Encoder *E, int idx) {
  size_t n;
  const char *s = lua_tolstring(E->L, idx, &n);
  const char *e = s + n;
  if (!original(E->L, &E->seen, ASTRING)) return ODD;
  if (space(E, n + 2) == NULL) return FULL;  /* most often the only growth */
  luaL_addchar(&E->b, '"');
  for (;;) {
    const char *stop = plain(E->L, s, e);
    must(put(E, s, (size_t)(stop - s)));
    if (stop == e) break;
    must(putescape(E, (unsigned char)*stop));
    s = stop + 1;
  }
  return put(E, "\"", 1);
}


/*
** "%.14g" of the number as a float. Whole numbers of up to 14 digits are the
** same in decimal, but for -0.0.
*/
static int putnumber (Encoder *E) {
  char s[64];
  lua_Integer i;
  lua_Number n = lua_tonumber(E->L, -1);
  if (!original(E->L, &E->seen, ANUMBER) || !(n > -HUGE_VAL && n < HUGE_VAL))
    return ODD;
  if (n > -1e14 && n < 1e14 && lua_numbertointeger(n, &i) &&
      (lua_Number)i == n && (i != 0 || lua_isinteger(E->L, -1))) {
    size_t at = sizeof(s);
    lua_Unsigned u = (i < 0) ? 0u - (lua_Unsigned)i : (lua_Unsigned)i;
    do { s[--at] = (char)('0' + (int)(u % 10)); } while ((u /= 10) != 0);
    if (i < 0) s[--at] = '-';
    return put(E, s + at, sizeof(s) - at);
  }
  return put(E, s, (size_t)l_sprintf(s, sizeof(s), "%.14g",
                                     (LUAI_UACNUMBER)n));
}


static int puttable (Encoder *E, int depth);

/* the value on the top of the stack */
static int putvalue (Encoder *E, int depth) {
  lua_risu_checkpoint(E->L);
  switch (lua_type(E->L, -1)) {
    case LUA_TNIL: return put(E, "null", 4);
    case LUA_TBOOLEAN:
      return lua_toboolean(E->L, -1) ? put(E, "true", 4) : put(E, "false", 5);
    case LUA_TNUMBER: return putnumber(E);
    case LUA_TSTRING: return putstring(E, -1);
    case LUA_TTABLE: return (depth < MAXDEPTH) ? puttable(E, depth) : ODD;
    default: return ODD;
  }
}


/* Whether the keys of the table at 't' are 1 to n and nothing else. */
static int isarray (lua_State *L, int t) {
  lua_Integer count = 0, last = 0;
  lua_pushnil(L);
  while (lua_next(L, t)) {
    lua_Integer i;
    lua_risu_checkpoint(L);
    lua_pop(L, 1);
    if (!lua_isinteger(L, -1) || (i = lua_tointeger(L, -1)) < 1) return 0;
    if (i > last) last = i;
    count++;
  }
  return count == last;
}


static int puttable (Encoder *E, int depth) {
  lua_State *L = E->L;
  int i, t = lua_gettop(L);
  if (!original(L, &E->seen, ATABLE) || lua_getmetatable(L, t) ||
      !lua_checkstack(L, LUA_MINSTACK))
    return ODD;
  E->path[depth] = lua_topointer(L, t);
  for (i = 0; i < depth; i++) {
    if (E->path[i] == E->path[depth]) return ODD;  /* a circle */
  }
  lua_risu_pollnow(L);  /* 'lua_next' can pass many empty places */
  if (lua_rawgeti(L, t, 1) != LUA_TNIL) {
    lua_Integer n;
    lua_pop(L, 1);
    if (!isarray(L, t)) return ODD;
    /* The library asks for the length, and reads the place behind the last
       item. Either can move the border that Lua finds later, when the table
       has holes. */
    (void)lua_rawlen(L, t);
    for (n = 1; lua_rawgeti(L, t, n) != LUA_TNIL; n++) {
      must(put(E, (n == 1) ? "[" : ",", 1));
      must(putvalue(E, depth + 1));
      lua_pop(L, 1);
    }
    lua_pop(L, 1);
    return put(E, "]", 1);
  }
  else {  /* the nil is the key before the first one */
    int count = 0;
    while (lua_next(L, t)) {
      if (lua_type(L, -2) != LUA_TSTRING) return ODD;
      must(put(E, (count++ == 0) ? "{" : ",", 1));
      must(putstring(E, -2));
      must(put(E, ":", 1));
      must(putvalue(E, depth + 1));
      lua_pop(L, 1);
    }
    return (count == 0) ? put(E, "[]", 2) : put(E, "}", 1);
  }
}


/*
** Pushes a text with nothing to escape between quotes, without the copy that
** a box takes.
*/
static int lonetext (lua_State *L) {
  size_t n;
  const char *s;
  if (lua_type(L, 1) != LUA_TSTRING) return 0;
  s = lua_tolstring(L, 1, &n);
  if (plain(L, s, s + n) != s + n) return 0;
  lua_pushliteral(L, "\"");
  lua_pushvalue(L, 1);
  lua_pushvalue(L, 2);
  lua_concat(L, 3);
  return 1;
}


/*
** encode (value): true and the text, or nothing.
*/
static int encode (lua_State *L) {
  Encoder E;
  int end;
  E.L = L;
  E.seen = 0;
  E.box = 0;
  lua_settop(L, 1);
  if (!original(L, &E.seen, ANYVALUE)) return 0;
  luaL_buffinit(L, &E.b);
  lua_pushvalue(L, 1);
  end = putvalue(&E, 0);
  if (end == FULL) {  /* again, with a box below the walk */
    lua_settop(L, 1);
    if (lonetext(L)) {
      lua_pushboolean(L, 1);
      lua_insert(L, -2);
      return 2;
    }
    luaL_buffinitsize(L, &E.b, 4 * LUAL_BUFFERSIZE);
    E.box = 2;
    E.seen = 0;  /* a finalizer may have run */
    if (!original(L, &E.seen, ANYVALUE)) return 0;
    lua_pushvalue(L, 1);
    end = putvalue(&E, 0);
  }
  if (end != DONE) return 0;
  lua_settop(L, 2);
  luaL_pushresult(&E.b);
  lua_pushboolean(L, 1);
  lua_insert(L, -2);
  return 2;
}

/* }====================================================== */


/*
** {======================================================
** Decode
** =======================================================
*/

/*
** The stack holds the text at 1, the value of 'space' at 2, and above them
** what has been read. The functions return 0 to give up.
*/
typedef struct Decoder {
  lua_State *L;
  int seen;  /* see 'original' */
  const char *s;  /* the next byte */
  const char *e;  /* the end of the text */
  char *space;  /* for texts with escapes */
  size_t size;
  char own[LUAL_BUFFERSIZE];
} Decoder;


#define isspacechar(c)	((c) == ' ' || (c) == '\n' || (c) == '\r' || (c) == '\t')

static int isdelimiter (const Decoder *D, const char *s) {
  return s == D->e || isspacechar(*s) || *s == ',' || *s == ']' || *s == '}';
}


/* The next byte that is no space, or 0. A zero byte is odd anywhere. */
static int nextchar (Decoder *D) {
  for (; D->s < D->e; D->s++) {
    if (!isspacechar(*D->s)) return (unsigned char)*D->s;
    lua_risu_checkpoint(D->L);
  }
  return 0;
}


/* A longer word is given up by what reads on behind this one. */
static int literal (Decoder *D, const char *word, size_t n) {
  if ((size_t)(D->e - D->s) < n || memcmp(D->s, word, n) != 0) return 0;
  D->s += n;
  return 1;
}


/*
** 'tonumber' of all up to the next delimiter. Short integers are read here. Of
** 64 bytes or more only the first 63 are read. What follows is then no
** delimiter, and what reads on gives up.
*/
static int numeral (Decoder *D) {
  char s[64];
  const char *first = D->s + (*D->s == '-');
  const char *p = first;
  const char *limit = (D->e - D->s >= (ptrdiff_t)sizeof(s))
                      ? D->s + sizeof(s) - 1 : D->e;
  lua_Unsigned a = 0;
  if (!original(D->L, &D->seen, NUMERAL)) return 0;
  for (; p < limit && *p >= '0' && *p <= '9'; p++)
    a = a * 10 + (lua_Unsigned)(*p - '0');
  if (p > first && p - first <= 18 && isdelimiter(D, p))
    lua_pushinteger(D->L, (lua_Integer)((first > D->s) ? 0u - a : a));
  else {
    size_t n;
    while (p < limit && !isdelimiter(D, p)) p++;
    n = (size_t)(p - D->s);
    memcpy(s, D->s, n);
    s[n] = '\0';
    if (lua_stringtonumber(D->L, s) != n + 1) return 0;
  }
  D->s = p;
  return 1;
}


/* The value of the four hexadecimal digits at 's', or -1. */
static long hexadecimal (const char *s, const char *e) {
  long n = 0;
  int i;
  if (e - s < 4) return -1;
  for (i = 0; i < 4; i++) {
    char c = s[i];
    int digit;
    if (c >= '0' && c <= '9') digit = c - '0';
    else if (c >= 'a' && c <= 'f') digit = c - 'a' + 10;
    else if (c >= 'A' && c <= 'F') digit = c - 'A' + 10;
    else return -1;
    n = n * 16 + digit;
  }
  return n;
}


/*
** Writes the character of a '\u', whose digits begin at '*s'. Half of a pair
** becomes three bytes. Before an escape that is not its other half the
** library reads both as a pair all the same, which is left to it.
*/
static char *character (const char **s, const char *e, char *to) {
  long n = hexadecimal(*s, e);
  if (n < 0) return NULL;
  *s += 4;
  if (n >= 0xD800 && n <= 0xDBFF && e - *s >= 2 && (*s)[0] == '\\' &&
      (*s)[1] == 'u') {
    long low = hexadecimal(*s + 2, e);
    if (low >= 0) {
      if (low < 0xDC00 || low > 0xDFFF) return NULL;
      n = (n - 0xD800) * 0x400 + (low - 0xDC00) + 0x10000;
      *s += 6;
    }
  }
  if (n <= 0x7F)
    *to++ = (char)n;
  else {
    if (n <= 0x7FF)
      *to++ = (char)(n / 64 + 192);
    else {
      if (n <= 0xFFFF)
        *to++ = (char)(n / 4096 + 224);
      else {
        *to++ = (char)(n / 262144 + 240);
        *to++ = (char)(n / 4096 % 64 + 128);
      }
      *to++ = (char)(n / 64 % 64 + 128);
    }
    *to++ = (char)(n % 64 + 128);
  }
  return to;
}


/*
** Makes 'space' at least 'n' bytes long.
*/
static void reserve (Decoder *D, size_t n) {
  if (n > D->size) {
    size_t size = (n < KEPT && D->size < KEPT / 2) ? D->size * 2 : n;
    if (size < n) size = n;
    D->space = (char *)lua_newuserdatauv(D->L, size, 0);
    D->size = size;
    lua_replace(D->L, 2);
  }
}


/*
** A text between quotes. What stands escaped is never longer than its escape.
*/
static int quoted (Decoder *D) {
  lua_State *L = D->L;
  const char *s = D->s + 1;
  const char *stop = plain(L, s, D->e);
  const char *e = stop;
  char *to;
  while (e < D->e && *e == '\\') {
    if (D->e - e < 2) return 0;
    e = plain(L, e + 2, D->e);
  }
  if (e == D->e || *e != '"') return 0;
  D->s = e + 1;
  if (stop == e) {
    lua_pushlstring(L, s, (size_t)(e - s));
    return 1;
  }
  if (!original(L, &D->seen, ESCAPED)) return 0;
  reserve(D, (size_t)(e - s));
  to = D->space;
  for (;;) {
    memcpy(to, s, (size_t)(stop - s));
    to += stop - s;
    if (stop == e) break;
    lua_risu_checkpoint(L);
    s = stop + 2;
    switch (stop[1]) {
      case '"': case '\\': case '/': *to++ = stop[1]; break;
      case 'b': *to++ = '\b'; break;
      case 'f': *to++ = '\f'; break;
      case 'n': *to++ = '\n'; break;
      case 'r': *to++ = '\r'; break;
      case 't': *to++ = '\t'; break;
      case 'u':
        if (!original(L, &D->seen, HEXADECIMAL)) return 0;
        to = character(&s, e, to);
        if (to != NULL) break;
        return 0;
      default: return 0;
    }
    stop = plain(L, s, e);
  }
  lua_pushlstring(L, D->space, (size_t)(to - D->space));
  if (D->size > KEPT) {  /* garbage from here on */
    lua_pushnil(L);
    lua_replace(L, 2);
    D->space = D->own;
    D->size = sizeof(D->own);
  }
  return 1;
}


static int value (Decoder *D, int depth);

/*
** Tables grow here as they do in the library: the order of 'pairs' and the
** length of an array with holes depend on it.
*/
static int array (Decoder *D, int depth) {
  lua_Integer n = 0;
  lua_newtable(D->L);
  D->s++;
  for (;;) {
    int c = nextchar(D);
    if (c == ']') break;
    if (!value(D, depth + 1)) return 0;
    lua_rawseti(D->L, -2, ++n);
    c = nextchar(D);
    if (c == ']') break;
    if (c != ',') return 0;
    D->s++;
  }
  D->s++;
  return 1;
}


static int object (Decoder *D, int depth) {
  lua_newtable(D->L);
  D->s++;
  for (;;) {
    int c = nextchar(D);
    if (c == '}') break;
    if (c != '"' || !quoted(D) || nextchar(D) != ':') return 0;
    D->s++;
    nextchar(D);
    if (!value(D, depth + 1)) return 0;
    lua_rawset(D->L, -3);
    c = nextchar(D);
    if (c == '}') break;
    if (c != ',') return 0;
    D->s++;
  }
  D->s++;
  return 1;
}


/* Pushes the value that begins at the next byte. */
static int value (Decoder *D, int depth) {
  lua_State *L = D->L;
  lua_risu_checkpoint(L);
  if (D->s == D->e) return 0;
  switch (*D->s) {
    case '"': return quoted(D);
    case '[': case '{':
      if (depth == MAXDEPTH || !lua_checkstack(L, LUA_MINSTACK)) return 0;
      return (*D->s == '[') ? array(D, depth) : object(D, depth);
    case 't':
      lua_pushboolean(L, 1);
      return literal(D, "true", 4);
    case 'f':
      lua_pushboolean(L, 0);
      return literal(D, "false", 5);
    case 'n':
      lua_pushnil(L);
      return literal(D, "null", 4);
    case '-': case '0': case '1': case '2': case '3': case '4':
    case '5': case '6': case '7': case '8': case '9':
      return numeral(D);
    default: return 0;
  }
}


/*
** decode (text, position): true, the value that begins there, and the
** position behind the text, which ends with that value. Or nothing.
*/
static int decode (lua_State *L) {
  Decoder D;
  size_t n;
  const char *s;
  lua_Integer at = lua_tointeger(L, 2);
  if (lua_type(L, 1) != LUA_TSTRING) return 0;
  s = lua_tolstring(L, 1, &n);
  if (at < 1 || (lua_Unsigned)at > n) return 0;
  D.L = L;
  D.seen = 0;
  D.s = s + (at - 1);
  D.e = s + n;
  D.space = D.own;
  D.size = sizeof(D.own);
  lua_settop(L, 2);
  if (!original(L, &D.seen, ANYTEXT) || !value(&D, 0)) return 0;
  nextchar(&D);
  if (D.s != D.e) return 0;
  lua_pushboolean(L, 1);
  lua_insert(L, -2);
  lua_pushinteger(L, (lua_Integer)n + 1);
  return 3;
}

/* }====================================================== */


/*
** The function that the library calls in place of its own. Its tail call
** leaves no frame behind, and a metamethod under the library can still yield.
*/
static const char before[] =
  "local quick, library = ...\n"
  "local function call (value, position)\n"
  "  local done, result, behind = quick(value, position)\n"
  "  if done then return result, behind end\n"
  "  return library(value, position)\n"
  "end\n"
  "return function () return call end\n";


/*
** Puts the function at 'quick' before the one that 'json[name]' calls by the
** name 'upvalue'. The recursion of that one keeps its own upvalue.
*/
static void putbefore (lua_State *L, const char *name, const char *upvalue,
                       int quick) {
  int i;
  const char *found;
  lua_settop(L, 1);
  lua_pushstring(L, name);
  if (lua_rawget(L, 1) != LUA_TFUNCTION || lua_iscfunction(L, 2)) return;
  for (i = 1; (found = lua_getupvalue(L, 2, i)) != NULL; i++) {
    if (strcmp(found, upvalue) == 0) {
      if (luaL_loadbufferx(L, before, sizeof(before) - 1, "=json", "t"))
        lua_error(L);
      lua_pushvalue(L, quick);
      lua_pushvalue(L, 3);
      lua_call(L, 2, 1);
      lua_upvaluejoin(L, 2, i, -1, 1);
      return;
    }
    lua_pop(L, 1);
  }
}


/*
** prepare (): whether the library can be loaded and prepared.
** prepare (table of the library): prepares its 'encode' and 'decode'.
*/
static int prepare (lua_State *L) {
  int seen = 0;
  if (lua_istable(L, 1)) {
    putbefore(L, "encode", "encode", lua_upvalueindex(NKEPT + 1));
    putbefore(L, "decode", "parse", lua_upvalueindex(NKEPT + 2));
    return 0;
  }
  lua_pushboolean(L, original(L, &seen, LOADING));
  return 1;
}


static void pushkept (lua_State *L) {
  int i;
  for (i = 1; i <= NKEPT; i++) lua_pushvalue(L, i);
}


/*
** Call it before any code of a script runs. It gives the function 'prepare'.
*/
LUAMOD_API int lua_risu_json (lua_State *L) {
  int i, place = -1;
  lua_settop(L, 0);
  luaL_checkstack(L, 2 * NKEPT + LUA_MINSTACK, NULL);
  for (i = 0; i < NPLACES; i++) lua_pushstring(L, places[i]);
  for (i = 0; i < NLOOKUPS; i++) lua_pushstring(L, lookups[i].name);
  lua_pushnil(L);  /* the place */
  for (i = 0; i < NLOOKUPS; i++) {
    lookup(L, i, &place, 0);
    lua_insert(L, -2);
  }
  lua_pop(L, 1);
  pushkept(L);
  lua_pushcclosure(L, encode, NKEPT);
  pushkept(L);
  lua_pushcclosure(L, decode, NKEPT);
  lua_pushcclosure(L, prepare, NKEPT + 2);
  return 1;
}
