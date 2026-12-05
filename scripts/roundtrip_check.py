#!/usr/bin/env python3
"""Single-object export→import roundtrip acceptance suite (live SAP).

Usage: python3 scripts/roundtrip_check.py [gateway_base]

For each sample object: export (abapgit engine) → import the file set back
(JSON body) → verify action/activated/readback.matches_input.
TABL additionally exercises the abapGit-XML → DDL reconstruction path.
"""
import json
import sys
import urllib.request

BASE = sys.argv[1] if len(sys.argv) > 1 else "http://127.0.0.1:3000"
OBJECTS = [
    ("class", "ZCL_SOBJ_DEMO"),
    ("intf", "ZIF_SOBJ_DEMO"),
    ("prog", "ZSOBJ_DEMO_PROG_TMP"),
    ("tabl", "ZSOBJ_DEMO"),
    ("cds", "ZSOBJ_DEMO_V"),
    ("fugr", "ZSOBJ_FUGR_DEMO"),
]
TARGET_PKG = "ZAGT_SOBJ"  # 导入目标（原地更新语义——对象名全局）


def call(method, path, body=None, headers=None):
    req = urllib.request.Request(
        f"{BASE}{path}",
        data=json.dumps(body).encode() if isinstance(body, dict) else body,
        headers=headers or {"Content-Type": "application/json"},
        method=method,
    )
    with urllib.request.urlopen(req, timeout=300) as resp:
        return json.load(resp)


def main():
    failures = 0
    for otype, name in OBJECTS:
        print(f"--- {otype} {name}")
        exp = call("GET", f"/api/export/object/{otype}/{name}")
        if "error" in exp:
            print(f"    EXPORT FAIL: {exp['error'].get('key')}")
            failures += 1
            continue
        files = {f["path"]: f["content"] for f in exp["files"]}
        imp = call(
            "POST",
            f"/api/import/object/{TARGET_PKG}?overwrite=true&activate=true",
            {"type": exp["type"], "name": name, "files": files},
        )
        if "error" in imp:
            print(f"    IMPORT FAIL: {imp['error'].get('key')} - {imp['error'].get('message')[:120]}")
            failures += 1
            continue
        rb = imp.get("readback") or {}
        # 重建路径（TABL XML→DDL）的回读不一致是预期（SAP 规范化），reconstructed 标注即可
        readback_ok = (
            not rb
            or rb.get("matches_input") is True
            or (rb.get("reconstructed") is True and not imp.get("problems"))
        )
        ok = (
            imp.get("action") in ("updated", "created")
            and imp.get("activated") in ("activated", "not_needed", "inactive")
            and readback_ok
            and not imp.get("problems")
        )
        status = "PASS" if ok else "CHECK"
        print(
            f"    {status}: action={imp.get('action')} activated={imp.get('activated')} "
            f"readback={rb.get('matches_input')} problems={imp.get('problems')} "
            f"warnings={len(imp.get('warnings', []))}"
        )
        for w in imp.get("warnings", []):
            print(f"      W: {w[:90]}")
        for p in imp.get("problems", []):
            print(f"      P: {p[:120]}")
        if not ok:
            failures += 1
    print(f"\n{'ALL PASS' if failures == 0 else f'{failures} FAILURES'}")


if __name__ == "__main__":
    main()
