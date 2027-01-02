#!/bin/bash
# broken-rules.sh PROTOCOL.ZIG: walks every state the page rules can reach, then does so on copies of them with one rule broken in each: every one must be caught.
set -euo pipefail; rules=$(realpath "$1"); dir=$(mktemp -d); trap 'rm -rf "$dir"' EXIT; cd "$dir"; cp "$rules" protocol.zig
zig test -O ReleaseSafe protocol.zig 2>&1 | grep -E "states|passed|failed"
python3 - <<'P'
import os, re, subprocess, sys
from concurrent.futures import ThreadPoolExecutor
rules = open("protocol.zig").read()
broken = [
    ("a reader keeps its copy while another writes", ".unmap = if (next.here == page.here) .nothing else if (right == .write) .everything else .writes,", ".unmap = .nothing,"),
    ("home may still read what it gave to be written", "next.here = if (right == .write) .none else .read;\n    if (right == .write) next.walked = false;", "next.here = .read;\n    if (right == .write) next.walked = false;"),
    ("the lender gives a page it wrote back without its bytes", ".write => going(page, !page.changed),", ".write => going(page, true),"),
    ("a walker's marks do not go along", "return if (page.walked) .marks else .nothing;", "return if (page.walked) .nothing else .nothing;"),
    ("a changed page goes home before it settled", "if (page.here == .write and settling != .never and (page.changed or settling == .now)) {", "if (page.here == .write and settling == .now) {"),
    ("a page goes home in the middle of a settlement", "if (page.here == .write and settling != .never and (page.changed or settling == .now)) {", "if (page.here == .write and settling != .never and page.changed) {"),
    ("a page is given back while an answer is on its way", "if (page.here == .none or page.asked != .none or (settles and page.changed) or page.cut or page.owed) return null;", "if (page.here == .none or (settles and page.changed) or page.cut or page.owed) return null;"),
    ("home answers while it waits itself", "if (page.asked != .none) {\n                next.parked = true;\n                return .{ .page = next, .park = true };\n            }", ""),
    ("a page left open counts as unchanged", "next.changed = next.open;", "next.changed = false;"),
    ("a page home waits for stays open", "next.open = becomes == .open and !page.owed;", "next.open = becomes == .open;"),
    ("a page of a settlement stays writable", "return .{ .unmap = .writes, .page = next };", "return .{ .unmap = .nothing, .page = next };"),
    ("a page of a settlement is written before it is copied", "var step = copy(page) orelse Step{ .page = page };", "var step = Step{ .page = page };"),
    ("an answer does not wait for the settlement it is of", ".left, .back => message.right != .write,", ".left, .back => false,"),
    ("a page is looked at while it can still be written", "return .{ .unmap = .writes, .page = page };\n}", "return .{ .unmap = .nothing, .page = page };\n}"),
    ("a page about to go home is written once more", "return if (page.leaves and wanted == .write) .{ .page = page } else null;", "return null;"),
    ("home gives a page that another lender has", "pub fn isFree(page: Page, right: Right) bool {\n    return page.here.covers(right);", "pub fn isFree(page: Page, right: Right) bool {\n    _ = page;\n    _ = right;\n    return true;"),
    ("home gives a page to be written that another lender reads", "pub fn isFree(page: Page, right: Right) bool {\n    return page.here.covers(right);", "pub fn isFree(page: Page, right: Right) bool {\n    _ = right;\n    return page.here.covers(.read);"),
    ("marks that came from one lender are no news to another", "if (marks and theirs.there != .none) other.home = @bitCast(letWalk(theirs));", "_ = marks;"),
    ("an ask that waited for another lender is not looked at again", "while (other.parked.length != 0) try other.late_home.push(other.parked.remove(0));", ""),
]
def walk(numbered):
    number, (name, rule, instead) = numbered
    if rules.count(rule) != 1:
        return False, f"NOT FOUND {name}"
    os.makedirs(f"{number}")
    open(f"{number}/protocol.zig", "w").write(rules.replace(rule, instead))
    # The walks the rule is about: of home and one lender, or of home and two.
    about = ["with two lenders"] if "lender" in name and "another" in name else ["two hosts can reach", "gives pages back", "go on alone from every"]
    filters = [word for walk in about for word in ("--test-filter", walk)]
    run = subprocess.run(["zig", "test", "-O", "ReleaseSafe", *filters, f"{number}/protocol.zig"], capture_output=True, text=True)
    # Caught is what fails the walk itself, by one of its own checks: not a copy that does not compile.
    why = re.findall(r"FAIL \((\w+)\)", run.stderr + run.stdout)
    return bool(why), ("caught  " + name + " | " + why[0]) if why else "MISSED  " + name
with ThreadPoolExecutor(int(os.environ.get("JOBS", "4"))) as pool:
    found = list(pool.map(walk, enumerate(broken)))
print(*(line for _, line in found), sep="\n")
sys.exit(not all(caught for caught, _ in found))
P
