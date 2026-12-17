#!/usr/bin/env python3
"""Compare `nav_symbol_resolve` with the calls a compiler finds.

    measure.py <ragpilot> <work-dir> <project>… [-v]

For every definition in the project, the files listed in `called_by` (and, for
the last column, `possible_callers`) are checked against truth/<project>.json:

  precision     listed files that really call this definition
  recall        files that call it and are listed
  with possible recall when `possible_callers` is counted as well

"unique" are names defined once in the project, "shared" those defined more
than once — the ones a name match alone cannot tell apart. -v prints examples
of wrong and missed callers.
"""
import collections, json, os, subprocess, sys

args = [a for a in sys.argv[1:] if a != "-v"]
verbose = "-v" in sys.argv
binary, work = (os.path.realpath(a) for a in args[:2])


class Server:
    def __init__(self, root):
        self.id = 0
        self.process = subprocess.Popen(
            [binary, "--mcp-server", "--root", root], cwd=root, text=True,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        self.request("initialize", {"protocolVersion": "2024-11-05", "capabilities": {},
                                    "clientInfo": {"name": "measure", "version": "1"}})

    def request(self, method, params):
        self.id += 1
        self.process.stdin.write(json.dumps(
            {"jsonrpc": "2.0", "id": self.id, "method": method, "params": params}) + "\n")
        self.process.stdin.flush()
        while True:
            reply = json.loads(self.process.stdout.readline())
            if reply.get("id") == self.id:
                return reply

    def resolve(self, name):
        text = self.request("tools/call", {"name": "nav_symbol_resolve", "arguments": {"symbol": name}})
        text = text["result"]["content"][0]["text"]
        return json.loads(text) if text.startswith("[") else []


def percent(part, whole):
    return f"{100 * part / whole:5.1f}%" if whole else "    —"


print(f"{'':12}{'':8}{'precision':>10}{'recall':>9}{'with possible':>15}")
for project in args[2:]:
    definitions = json.load(open(f"{work}/truth/{project}.json"))
    # Files the compiler did not load (other platforms, disabled features).
    loaded = f"{work}/truth/{project}.json.files"
    loaded = set(json.load(open(loaded))) if os.path.exists(loaded) else None
    server = Server(f"{work}/repos/{project}")
    defined = collections.Counter(d["name"] for d in definitions)
    answers, examples, not_found = {}, [], 0
    totals = {k: collections.Counter() for k in ("all", "unique", "shared")}
    for d in definitions:
        if d["name"] not in answers:
            answers[d["name"]] = server.resolve(d["name"])
        entries = [e for e in answers[d["name"]] if e["path"] == d["path"] and e["symbol"] == d["name"]]
        entry = next((e for e in entries if e["start_line"] == d["line"]), entries[0] if entries else None)
        not_found += entry is None
        certain = {c["path"] for c in (entry or {}).get("called_by", [])}
        possible = {c["path"] for c in (entry or {}).get("possible_callers", [])}
        if loaded is not None:
            certain, possible = certain & loaded, possible & loaded
        real = {c["path"] for c in d["calls"]}
        for group in ("all", "unique" if defined[d["name"]] == 1 else "shared"):
            totals[group].update(right=len(certain & real), listed=len(certain), real=len(real),
                                 reachable=len((certain | possible) & real))
        where = f"{d['path']}:{d['line']} {d['name']}"
        examples += [f"  wrong   {where} <- {p}" for p in sorted(certain - real)]
        examples += [f"  missed  {where} <- {p}" for p in sorted(real - certain - possible)]
    server.process.kill()
    for group, t in totals.items():
        print(f"{project if group == 'all' else '':12}{group:8}{percent(t['right'], t['listed']):>10}"
              f"{percent(t['right'], t['real']):>9}{percent(t['reachable'], t['real']):>15}")
    if not_found:
        print(f"{'':12}{not_found} definitions are not in the index (excluded directories, unusual syntax)")
    if verbose:
        print("\n".join(examples))
