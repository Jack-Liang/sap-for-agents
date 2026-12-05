#!/usr/bin/env python3
"""Paced convergent finisher for the abap2xlsx import (background-friendly).

Sequence, with pacing (the trial system degrades under burst):
  1. re-import missing structures (DTELs now exist; DDIC save will pass)
  2. loop: activate every inactive ZEXCEL object SINGLY with gaps, recount,
     until zero or max passes
  3. final audit: missing / inactive breakdown + summary
"""
import glob
import json
import os
import re
import sys
import time
import urllib.error
import urllib.request

BASE = os.environ.get("SFA_BASE", "http://127.0.0.1:3000")
PKG = os.environ.get("SFA_PKG", "ZABAP2XLSX")
SRC = sys.argv[1] if len(sys.argv) > 1 else "/tmp/abap2xlsx/src"
GAP = float(os.environ.get("SFA_GAP", "3"))
MAX_PASSES = int(os.environ.get("SFA_MAX_PASSES", "6"))

LOG = open("/tmp/abap2xlsx_finish.log", "a")


def log(msg):
    line = f"[{time.strftime('%H:%M:%S')}] {msg}"
    print(line, flush=True)
    LOG.write(line + "\n")
    LOG.flush()


def call(method, path, body=None, ct='application/xml', timeout=120):
    h = {'Accept': '*/*'}
    if body is not None:
        h['Content-Type'] = ct
    rq = urllib.request.Request(f'{BASE}{path}', data=body.encode() if isinstance(body, str) else body,
                                headers=h, method=method)
    try:
        with urllib.request.urlopen(rq, timeout=timeout) as r:
            return r.status, r.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode()


def xval(xml, tag):
    m = re.search(rf'<{tag}>([^<]*)</{tag}>', xml)
    return m.group(1).strip() if m else ''


def inactive_uris():
    st, xml = call('GET', '/api/adt/activation/inactiveobjects', timeout=60)
    return dict(re.findall(r'adtcore:uri="(/sap/bc/adt/[^"]*)"[^>]*adtcore:name="(Z(?:EXCEL|ABAP2XLSX)[^"]*)"', xml))


def import_structure(f):
    name = os.path.basename(f).split('.')[0].upper()
    xml = open(f, encoding='utf-8-sig').read()
    st, raw = call('POST', f'/api/import/object/{PKG}?overwrite=true&activate=false',
                   body=json.dumps({"type": "tabl", "name": name, "files": {os.path.basename(f): xml}}),
                   ct='application/json')
    d = json.loads(raw)
    problems = d.get('problems', [])
    ok = 200 <= st < 300 and d.get('action') in ('created', 'updated') and not problems
    log(f"  stru/{name}: {st} {d.get('action')} problems={len(problems)}")
    if problems:
        log(f"    P: {str(problems)[:150]}")
    return ok


def activate_one(kind, name):
    uri = f'/sap/bc/adt/ddic/{kind}/{name.lower()}'
    body = ('<?xml version="1.0" encoding="UTF-8"?><adtcore:objectReferences '
            'xmlns:adtcore="http://www.sap.com/adt/core">'
            f'<adtcore:objectReference adtcore:uri="{uri}"/></adtcore:objectReferences>')
    call('POST', '/api/adt/activation?method=activate&preauditRequested=true', body=body, timeout=120)


def main():
    # ① 补导缺失结构
    import glob
    missing_before = 0
    for f in sorted(glob.glob(os.path.join(SRC, '*.tabl.xml'))):
        name = os.path.basename(f).split('.')[0]
        st, doc = call('GET', f'/api/adt/ddic/structures/{name.lower()}')
        if st == 404:
            missing_before += 1
            log(f"补导结构 {name}")
            import_structure(f)
            time.sleep(GAP)
    log(f"结构补导完成: {missing_before} 个")

    # ② 单发激活收敛环
    for pass_no in range(1, MAX_PASSES + 1):
        todo = inactive_uris()
        if not todo:
            log(f"pass {pass_no}: 全部激活 ✓")
            break
        log(f"pass {pass_no}: {len(todo)} 个未激活,单发激活(间隔 {GAP}s)...")
        for i, (uri, name) in enumerate(sorted(todo.items(), key=lambda x: x[1])):
            kind = uri.split('/adt/ddic/')[1].split('/')[0]
            activate_one(kind, name)
            time.sleep(GAP)
            if (i + 1) % 10 == 0:
                log(f"    ...{i + 1}/{len(todo)}")
        time.sleep(10)

    left = inactive_uris()
    log(f"收敛后剩余未激活: {len(left)}")

    # ③ 终审:missing/inactive 全量
    files = (sorted(glob.glob(os.path.join(SRC, '*.dtel.xml')))
             + sorted(glob.glob(os.path.join(SRC, '*.tabl.xml')))
             + sorted(glob.glob(os.path.join(SRC, '*.doma.xml')))
             + sorted(glob.glob(os.path.join(SRC, '*.ttyp.xml'))))
    missing, inactive = [], []
    for f in files:
        b = os.path.basename(f)
        name = b.split('.')[0]
        kind = ('structures' if '.tabl.' in b else
                'dataelements' if '.dtel.' in b else
                'domains' if '.doma.' in b else 'tabletypes')
        st, doc = call('GET', f'/api/adt/ddic/{kind}/{name.lower()}')
        if st == 404:
            missing.append(f'{kind}/{name}')
        elif 'adtcore:version="active"' not in doc:
            inactive.append(f'{kind}/{name}')
    log(f"终审: missing={len(missing)} inactive={len(inactive)}")
    for m in missing[:20]:
        log(f"  MISSING {m}")
    for m in inactive[:20]:
        log(f"  INACTIVE {m}")
    log("DONE")


if __name__ == '__main__':
    main()
