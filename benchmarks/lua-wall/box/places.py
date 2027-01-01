# The places where the generated code reads the address of the memory again.
import collections, glob, os, random, shutil, sys
READ = " wasm_rt_local_memory_base = (&instance->w2c_memory)->data;"
def places(folder):
    found = []
    for name in sorted(glob.glob(folder + "/guest_*.c")):
        lines = open(name, encoding="utf-8", newline="").read().split("\n")
        for i, line in enumerate(lines):
            if not line.endswith("size;" + READ): continue
            j = i - 1
            while not lines[j].strip() or lines[j].startswith("#") or "segue" in lines[j]: j -= 1
            before = lines[j]
            kind = ("growth" if "wasm_rt_grow_memory(" in before else "indirect call" if "CALL_INDIRECT(" in before else
                "call of the app" if "instance->w2c_env_instance" in before or "instance->w2c_wasi" in before else "call" if "w2c_guest_" in before else "catch")
            found.append((os.path.basename(name), i, kind))
    return found
def change(source, target, edit):
    shutil.rmtree(target, True); shutil.copytree(source, target)
    files = collections.defaultdict(list)
    for number, (name, i, kind) in enumerate(places(source)): files[name].append((number, i))
    for name, lines in files.items():
        text = open(f"{target}/{name}", encoding="utf-8", newline="").read().split("\n")
        for number, i in lines: text[i] = edit(number, text[i])
        open(f"{target}/{name}", "w", encoding="utf-8", newline="").write("\n".join(text))
task, folder = sys.argv[1:3]
if task == "mark":
    change(folder, sys.argv[3], lambda number, line: line.replace(READ, f" MOVED({number})" + READ))
    with open(sys.argv[3] + "/guest-impl.h", "a") as header: header.write("""
#include <stdio.h>
#define MOVED(n) { static volatile char seen; if (!seen && wasm_rt_local_memory_base != (&instance->w2c_memory)->data) { seen = 1; fprintf(stderr, "\\nMOVED " #n "\\n"); } }
""")
elif task == "drop":
    change(folder, sys.argv[3], lambda number, line: line.replace(READ, "") if number == int(sys.argv[4]) else line)
else:
    all_, moved = places(folder), [int(line) for line in open(sys.argv[3])]
    by = collections.defaultdict(list)
    for number in moved: by[all_[number][2]].append(number)
    if task == "count":
        print(f"{len(moved)} of {len(all_)} places saw the memory move")
        for kind, count in collections.Counter(kind for _, _, kind in all_).items(): print(f"  {kind}: {len(by[kind])} of {count}")
    else:
        random.seed(11)
        for kind in sorted(by): print(*random.sample(by[kind], min(int(sys.argv[4]), len(by[kind]))))
