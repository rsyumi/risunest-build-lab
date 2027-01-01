"""usage: compare.py <lines of variants.sh time>... Each variant against `base` of the same round, for each task and engine.
The middle of the changes over the rounds, and the lowest and the highest in brackets."""
import json, sys
from statistics import median
TASKS = ["arithmetic", "html", "json_case", "calls", "states", "full_chat", "one_chat", "big_value", "objects", "promises", "matches", "nothing", "start"]
for path in sys.argv[1:]:
    runs, order = {}, []
    for line in open(path):
        line = json.loads(line)
        if line["run"] not in order: order.append(line["run"])
        for key, value in line.items():
            if key in ("native_ms", "wall_ms", "native_load_close_ms", "wall_load_close_ms") and (line["name"] != "start" or "close" in key):
                runs.setdefault((key.split("_")[0], line["name"]), {}).setdefault(line["run"], []).append(value)
        if line.get("same") is False or line.get("ok") is False: print("NOT GOOD", json.dumps(line)[:300])
    base = order[0]
    for engine in ("native", "wall"):
        print(f"\n{path} {engine}, ms of {base}, then the change in %")
        print("| task | " + base + " | " + " | ".join(order[1:]) + " |"); print("|" + " --- |" * (len(order) + 1))
        for task in TASKS:
            own = runs.get((engine, task))
            if not own: continue
            cells = [f"{median(own[base]):.3g}"]
            for variant in order[1:]:
                changes = sorted((value / before - 1) * 100 for value, before in zip(own.get(variant, []), own[base]))
                cells.append(f"{median(changes):+.0f} [{changes[0]:+.0f} {changes[-1]:+.0f}]" if changes else "-")
            print(f"| {task} | " + " | ".join(cells) + " |")
