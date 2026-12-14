"""Compare the answers same_answers.py wrote: python same_answers_diff.py <base.json> <other.json>..."""
import json, sys
base = json.load(open(sys.argv[1], encoding="utf-8"))
for other in sys.argv[2:]:
    o = json.load(open(other, encoding="utf-8"))
    differ = [k for k in base if k != "budget" and base[k] != o.get(k)]
    empty = [k for k, v in o.items() if isinstance(v, list) and not v]
    print(f"budget {base['budget']} against {o['budget']}: {len(base) - 1} answers, {len(differ)} differ {differ[:6]}; answers with no row: {len(empty)} {empty[:4]}")
