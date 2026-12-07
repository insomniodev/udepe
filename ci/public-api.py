"""Lists public items of a crate that name an item of a forbidden crate.

usage: public-api.py <rustdoc json> <crate>...

Reads rustdoc's JSON for one crate, which holds its public items only, and
exits with 1 if any signature, field, trait implementation or re-export
refers to one of the named crates.
"""

import json
import sys


def main() -> int:
    doc = json.load(open(sys.argv[1], encoding="utf-8"))
    forbidden = set(sys.argv[2:])
    crate_of = {int(key): crate["name"] for key, crate in doc["external_crates"].items()}
    leaks = set()

    def walk(node, owner):
        if isinstance(node, dict):
            target = node.get("id")
            # A type path carries "path"; a re-export carries "source".
            if isinstance(target, int) and ("path" in node or "source" in node):
                item = doc["paths"].get(str(target))
                if item and crate_of.get(item["crate_id"]) in forbidden:
                    leaks.add((owner, "::".join(item["path"])))
            for value in node.values():
                walk(value, owner)
        elif isinstance(node, list):
            for value in node:
                walk(value, owner)

    for item in doc["index"].values():
        if item["crate_id"] == 0:
            # Implementations and re-exports have no name; say which they are.
            walk(item["inner"], item.get("name") or next(iter(item["inner"])))
    for owner, path in sorted(leaks):
        print(f"{sys.argv[1]}: {owner} exposes {path}")
    return 1 if leaks else 0


if __name__ == "__main__":
    sys.exit(main())
