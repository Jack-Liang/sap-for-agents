#!/usr/bin/env python3
"""Capture abapGit serializer fixtures via the gateway classrun bridge.

Usage: python3 scripts/capture_abapgit_fixtures.py <gateway_base> <outdir> [TYPE NAME ...]

Default objects: the ZAGT_SOBJ sample set (+ one large class as stress case).
Protocol mirrors src/export_object.rs: boundary lines + per-file base64(xstring),
byte count for verification. Errors surface as ERR=<text> lines.
"""
import base64
import json
import os
import sys
import urllib.request

TEMPLATE = """DATA ls_item TYPE zif_abapgit_definitions=>ty_item.
ls_item-obj_type = '{obj_type}'.
ls_item-obj_name = '{obj_name}'.
TRY.
  DATA(ls_res) = zcl_abapgit_objects=>serialize( is_item = ls_item io_i18n_params = zcl_abapgit_i18n_params=>new( ) ).
  LOOP AT ls_res-files INTO DATA(ls_file).
    out->write( '===BEGIN_FILE===' ).
    out->write( |PATH={ ls_file-path }| ).
    out->write( |NAME={ ls_file-filename }| ).
    out->write( |BYTES={ xstrlen( ls_file-data ) }| ).
    out->write( cl_web_http_utility=>encode_x_base64( ls_file-data ) ).
    out->write( '===END_FILE===' ).
  ENDLOOP.
CATCH zcx_abapgit_exception INTO DATA(lx).
  out->write( |ERR={ lx->get_text( ) }| ).
ENDTRY."""

DEFAULT_OBJECTS = [
    ("CLAS", "ZCL_SOBJ_DEMO"),
    ("INTF", "ZIF_SOBJ_DEMO"),
    ("PROG", "ZSOBJ_DEMO_PROG_TMP"),
    ("TABL", "ZSOBJ_DEMO"),
    ("DDLS", "ZSOBJ_DEMO_V"),
    ("FUGR", "ZSOBJ_FUGR_DEMO"),
    ("CLAS", "ZCL_ABAPGIT_OBJECTS"),
]


def run_classrun(base, obj_type, obj_name):
    source = TEMPLATE.replace("{obj_type}", obj_type).replace("{obj_name}", obj_name)
    body = json.dumps({"source": source}).encode()
    req = urllib.request.Request(
        f"{base}/api/abap/run",
        data=body,
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=120) as resp:
        outcome = json.load(resp)
    if not outcome.get("ok"):
        return None, outcome
    return outcome.get("output") or "", outcome


def parse_blocks(output):
    import re

    files = []
    err = None
    for block in re.finditer(
        r"===BEGIN_FILE===\nPATH=(.*?)\nNAME=(.*?)\nBYTES=(\d+)\n([A-Za-z0-9+/=]+)\n===END_FILE===",
        output,
        re.S,
    ):
        path, name, declared, b64 = block.groups()
        raw = base64.b64decode(b64)
        assert len(raw) == int(declared), f"{path}{name}: byte mismatch {len(raw)} != {declared}"
        files.append((path, name, raw))
    m = re.search(r"^ERR=(.*)$", output, re.M)
    if m:
        err = m.group(1)
    return files, err


def main():
    base = sys.argv[1] if len(sys.argv) > 1 else "http://127.0.0.1:3000"
    outdir = sys.argv[2] if len(sys.argv) > 2 else "tests/fixtures/abapgit"
    objects = []
    rest = sys.argv[3:]
    if rest:
        for i in range(0, len(rest), 2):
            objects.append((rest[i].upper(), rest[i + 1]))
    else:
        objects = DEFAULT_OBJECTS

    os.makedirs(outdir, exist_ok=True)
    index = []
    for obj_type, obj_name in objects:
        print(f"--- {obj_type} {obj_name}")
        output, outcome = run_classrun(base, obj_type, obj_name)
        if output is None:
            print(f"    RUN FAILED: {json.dumps(outcome)[:300]}")
            continue
        files, err = parse_blocks(output)
        if err:
            print(f"    abapGit error: {err}")
            continue
        if not files:
            print(f"    no files parsed; raw head: {output[:200]!r}")
            continue
        for path, name, raw in files:
            fp = os.path.join(outdir, name)
            with open(fp, "wb") as fh:
                fh.write(raw)
            print(f"    {path}{name} ({len(raw)} bytes)")
            index.append({"type": obj_type, "name": obj_name, "path": path, "file": name, "bytes": len(raw)})
    with open(os.path.join(outdir, "fixtures.json"), "w") as fh:
        json.dump({"captured_via": "zcl_abapgit_objects=>serialize", "objects": index}, fh, indent=2)
    print(f"index: {len(index)} files -> {outdir}/fixtures.json")


if __name__ == "__main__":
    main()
