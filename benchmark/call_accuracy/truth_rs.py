"""truth_rs.py <project> <out.json> — every function and the calls that reach it,
according to rust-analyzer (read from the SCIP index it writes)."""
import json, os, re, subprocess, sys, tempfile

root = os.path.realpath(sys.argv[1])
work = tempfile.mkdtemp()
scip = os.path.join(work, "index.scip")
config = os.path.join(work, "config.json")
json.dump({"cargo": {"features": "all"}}, open(config, "w"))
subprocess.run(["rust-analyzer", "scip", root, "--output", scip, "--config-path", config], cwd=root, check=True,
               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def varint(b, i):
    value = shift = 0
    while True:
        value |= (b[i] & 127) << shift
        shift += 7
        i += 1
        if b[i - 1] < 128:
            return value, i


def fields(b):
    """(field number, value) pairs of a protobuf message."""
    i = 0
    while i < len(b):
        key, i = varint(b, i)
        if key & 7 == 0:
            value, i = varint(b, i)
        else:
            size, i = varint(b, i)
            value, i = b[i:i + size], i + size
        yield key >> 3, value


definitions, calls, seen = {}, [], []
call = re.compile(rb"\s*(::\s*<(?:[^<>()]|<[^<>]*>|\([^()]*\))*>)?\s*\(")
for number, document in fields(open(scip, "rb").read()):
    if number != 2:
        continue
    document = list(fields(document))
    path = next(v for n, v in document if n == 1).decode()
    if not os.path.exists(f"{root}/{path}"):
        continue
    seen.append(path)
    source = open(f"{root}/{path}", "rb").read()
    starts = [0] + [m.end() for m in re.finditer(b"\n", source)]
    for number, occurrence in document:
        if number != 2:
            continue
        span, symbol, roles = [], "", 0
        for n, v in fields(occurrence):
            if n == 1:
                i = 0
                while i < len(v):
                    x, i = varint(v, i)
                    span.append(x)
            elif n == 2:
                symbol = v.decode()
            elif n == 3:
                roles = v
        start = starts[span[0]] + span[1]
        end = starts[span[-2] if len(span) == 4 else span[0]] + span[-1]
        name, line = source[start:end].decode(errors="replace"), span[0] + 1
        if roles & 1:
            if re.search(rb"\bfn\s+$", source[max(0, start - 20):start]):
                parts = re.findall(r"`[^`]*`|\w+", symbol.split(" ")[-1])
                definitions[(path, line, name)] = {"name": name, "container": parts[-2] if len(parts) > 1 else "",
                                                   "path": path, "line": line, "symbol": symbol, "calls": []}
        elif call.match(source, end):
            calls.append((symbol, {"path": path, "line": line, "name": name}))

by_symbol = {}
for d in definitions.values():
    key = d.pop("symbol")
    by_symbol.setdefault((d["path"], key) if key.startswith("local ") else key, []).append(d)
for symbol, site in calls:
    found = by_symbol.get((site["path"], symbol) if symbol.startswith("local ") else symbol, [])
    # Test files are crates of their own whose symbols are named alike.
    for d in [d for d in found if d["path"] == site["path"]] or found:
        d["calls"].append(site)
out = list(definitions.values())
json.dump(out, open(sys.argv[2], "w"))
# Calls in files rust-analyzer did not load say nothing about accuracy.
json.dump(seen, open(sys.argv[2] + ".files", "w"))
print(os.path.basename(root), "definitions", len(out), "called", sum(bool(d["calls"]) for d in out),
      "calls", sum(len(d["calls"]) for d in out))
