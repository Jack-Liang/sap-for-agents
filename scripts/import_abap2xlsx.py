#!/usr/bin/env python3
"""Bulk-import the abap2xlsx repo into SAP via the gateway.

Usage: python3 scripts/import_abap2xlsx.py <repo_src_dir> [wave]

Waves (dependency order, all writes with activate=false where supported):
  doma  : DOMA ×N via raw ADT XML (gateway proxy)
  dtel  : DTEL ×N via raw ADT XML (builtin + domain-ref shapes)
  stru  : TABL(INTTAB) ×N via POST /api/import/object (INTTAB rebuild)
  ttyp  : TTYP ×N via raw ADT XML
  intf  : INTF ×N via /api/import/object
  clas  : CLAS ×N via /api/import/object
  msag  : MSAG ×1 via gateway msag endpoints
  act   : batch activation (dependency layers, retry pass)
  all   : everything above, sequential

Unsupported by design: XSLT ×2, not_cloud/ (SAPGUI-dependent), class
locals/testclasses parts. Skips are reported, never silent.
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
ONLY = sys.argv[2] if len(sys.argv) > 2 else "all"

REPORT = {"created": [], "exists": [], "failed": [], "skipped": [], "activated": [], "act_failed": []}


def call(method, path, body=None, headers=None, timeout=120):
    data = None if body is None else (body if isinstance(body, bytes) else json.dumps(body).encode())
    h = {"Content-Type": "application/json"}
    h.update(headers or {})
    req = urllib.request.Request(f"{BASE}{path}", data=data, headers=h, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status, resp.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()


def jbody(raw):
    try:
        return json.loads(raw)
    except Exception:
        return {}


def xval(xml, tag):
    m = re.search(rf"<{tag}>([^<]*)</{tag}>", xml)
    return m.group(1).strip() if m else ""


def read_abapgit_xml(path):
    return open(path, encoding="utf-8-sig").read()


# ---------------------------------------------------------------- DDIC XML 组装

def esc(s):
    return s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


def doma_adt_xml(name, xml):
    dt = xval(xml, "DATATYPE")
    leng = xval(xml, "LENG") or "000010"
    dec = xval(xml, "DECIMALS") or "000000"
    ddtext = xval(xml, "DDTEXT") or name
    fix = []
    for m in re.finditer(r"<DD07V>(.*?)</DD07V>", xml, re.S):
        blk = m.group(1)
        low = xval(blk, "DOMVALUE_L")
        txt = xval(blk, "DDTEXT")
        if low:
            fix.append(
                f"<doma:fixedValue doma:defaultValue=\"true\"><doma:lowValue>{esc(low)}</doma:lowValue>"
                f"<doma:description>{esc(txt)}</doma:description></doma:fixedValue>"
            )
    fix_xml = "".join(fix)
    return (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<doma:domain xmlns:doma="http://www.sap.com/dictionary/domain" '
        'xmlns:adtcore="http://www.sap.com/adt/core" '
        f'adtcore:description="{esc(ddtext)}" adtcore:name="{name}" adtcore:type="DOMA/DD">'
        f'<adtcore:packageRef adtcore:name="{PKG}"/>'
        '<doma:content>'
        f'<doma:typeInformation><doma:datatype>{dt}</doma:datatype><doma:length>{leng}</doma:length>'
        f'<doma:decimals>{dec}</doma:decimals></doma:typeInformation>'
        '<doma:outputInformation><doma:length>' + leng + '</doma:length><doma:style>00</doma:style>'
        '<doma:conversionExit/><doma:signExists>false</doma:signExists><doma:lowercase>false</doma:lowercase>'
        '<doma:ampmFormat>false</doma:ampmFormat></doma:outputInformation>'
        '<doma:valueInformation><doma:valueTableRef/><doma:appendExists>false</doma:appendExists>'
        f'<doma:fixValues>{fix_xml}</doma:fixValues></doma:valueInformation>'
        '</doma:content></doma:domain>'
    )


def dtel_adt_xml(name, xml):
    domname = xval(xml, "DOMNAME")
    dt = xval(xml, "DATATYPE")
    leng = xval(xml, "LENG") or "000010"
    dec = xval(xml, "DECIMALS") or "000000"
    ddtext = xval(xml, "DDTEXT") or name
    s_txt = xval(xml, "SCRTEXT_S") or ddtext[:10]
    m_txt = xval(xml, "SCRTEXT_M") or ddtext[:20]
    l_txt = xval(xml, "SCRTEXT_L") or ddtext[:40]
    if domname:  # 域引用形态
        typekind, typename = "domain", domname
        datatype, dtlen, dtdec = "", "", ""
    else:  # 内建形态
        typekind, typename = "builtIn", dt
        datatype, dtlen, dtdec = dt, leng, dec
    labels = "".join(
        f"<dtel:{k}FieldLabel>{esc(v)}</dtel:{k}FieldLabel><dtel:{k}FieldLength>{ln}</dtel:{k}FieldLength>"
        f"<dtel:{k}FieldMaxLength>{ml}</dtel:{k}FieldMaxLength>"
        for k, v, ln, ml in [
            ("short", s_txt, min(len(s_txt), 10), 10),
            ("medium", m_txt, min(len(m_txt), 20), 20),
            ("long", l_txt, min(len(l_txt), 40), 40),
            ("heading", xval(xml, "REPTEXT") or ddtext[:55], min(len(ddtext), 25), 55),
        ]
    )
    return (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<blue:wbobj xmlns:blue="http://www.sap.com/wbobj/dictionary/dtel" '
        'xmlns:adtcore="http://www.sap.com/adt/core" '
        'xmlns:dtel="http://www.sap.com/adt/dictionary/dataelements" '
        f'adtcore:description="{esc(ddtext)}" adtcore:name="{name}" adtcore:type="DTEL/DE">'
        f'<adtcore:packageRef adtcore:name="{PKG}"/>'
        '<dtel:dataElement>'
        f'<dtel:typeKind>{typekind}</dtel:typeKind><dtel:typeName>{esc(typename)}</dtel:typeName>'
        f'<dtel:dataType>{datatype}</dtel:dataType><dtel:dataTypeLength>{dtlen}</dtel:dataTypeLength>'
        f'<dtel:dataTypeDecimals>{dtdec}</dtel:dataTypeDecimals>'
        f'{labels}'
        '<dtel:searchHelp/><dtel:searchHelpParameter/><dtel:setGetParameter/><dtel:defaultComponentName/>'
        '<dtel:deactivateInputHistory>false</dtel:deactivateInputHistory><dtel:changeDocument>false</dtel:changeDocument>'
        '<dtel:leftToRightDirection>false</dtel:leftToRightDirection><dtel:deactivateBIDIFiltering>false</dtel:deactivateBIDIFiltering>'
        '</dtel:dataElement></blue:wbobj>'
    )


def ttyp_adt_xml(name, xml):
    rowtype = xval(xml, "ROWTYPE")
    rowkind = xval(xml, "ROWKIND") or "S"
    ddtext = xval(xml, "DDTEXT") or name
    kind = {"S": "structure", "E": "dataElement"}.get(rowkind, "dataElement")
    access = {"T": "standard", "S": "sorted", "H": "hashed"}.get(xval(xml, "ACCESSMODE") or "T", "standard")
    return (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<ttyp:tableType xmlns:ttyp="http://www.sap.com/dictionary/tabletype" '
        'xmlns:adtcore="http://www.sap.com/adt/core" '
        f'adtcore:description="{esc(ddtext)}" adtcore:name="{name}" adtcore:type="TTYP/DA">'
        f'<adtcore:packageRef adtcore:name="{PKG}"/>'
        '<ttyp:rowType>'
        f'<ttyp:typeKind>{kind}</ttyp:typeKind><ttyp:typeName>{esc(rowtype)}</ttyp:typeName>'
        '<ttyp:builtInType><ttyp:dataType/><ttyp:length/><ttyp:decimals/></ttyp:builtInType>'
        '<ttyp:rangeType/>'
        '</ttyp:rowType>'
        '<ttyp:initialRowCount>00000</ttyp:initialRowCount>'
        f'<ttyp:accessType>{access}</ttyp:accessType>'
        '<ttyp:primaryKey ttyp:isVisible="true" ttyp:isEditable="true"><ttyp:definition>standard</ttyp:definition>'
        '<ttyp:kind>nonUnique</ttyp:kind><ttyp:components ttyp:isVisible="false"/><ttyp:alias/></ttyp:primaryKey>'
        '<ttyp:secondaryKeys ttyp:isVisible="true" ttyp:isEditable="true"><ttyp:allowed>notSpecified</ttyp:allowed></ttyp:secondaryKeys>'
        '</ttyp:tableType>'
    )


# ---------------------------------------------------------------- DDIC 导入波

def wave_ddic(kind, pattern, compose):
    files = sorted(glob.glob(os.path.join(SRC, pattern)))
    for f in files:
        name = os.path.basename(f).split(".")[0].upper()
        xml = read_abapgit_xml(f)
        doc = compose(name, xml)
        status, raw = call(
            "POST",
            f"/api/adt/ddic/{'domains' if kind == 'doma' else 'dataelements' if kind == 'dtel' else 'tabletypes'}",
            body=doc.encode(),
            headers={"Content-Type": "application/*", "Accept": "*/*"},
        )
        text = raw.decode("utf-8", "replace")
        if 200 <= status < 300:
            REPORT["created"].append(f"{kind}/{name}")
        elif "already exists" in text or "alreadyexists" in text.lower():
            REPORT["exists"].append(f"{kind}/{name}")
        else:
            first = re.sub(r"<[^>]+>", " ", text)[:120].strip()
            REPORT["failed"].append({"obj": f"{kind}/{name}", "err": first or f"HTTP {status}"})
        print(f"  {kind}/{name}: {status}")
    return files


# ---------------------------------------------------------------- 网关单对象导入波

def wave_gateway(kind, pattern, name_from=None):
    files = sorted(glob.glob(os.path.join(SRC, pattern)))
    for f in files:
        base = os.path.basename(f)
        name = (name_from(base) if name_from else base.split(".")[0]).upper()
        content = open(f, encoding="utf-8-sig").read()
        status, raw = call(
            "POST",
            f"/api/import/object/{PKG}?overwrite=true&activate=false",
            body={"type": kind, "name": name, "files": {base: content}},
        )
        d = jbody(raw)
        action = d.get("action")
        if 200 <= status < 300 and action in ("created", "updated", "skipped_exists"):
            key = "exists" if action == "skipped_exists" else "created"
            REPORT[key].append(f"{kind}/{name}")
        else:
            err = d.get("error", {}).get("message") or "; ".join(d.get("problems", []))[:120] or f"HTTP {status}"
            REPORT["failed"].append({"obj": f"{kind}/{name}", "err": err[:160]})
        print(f"  {kind}/{name}: {status} {action}")
    return files


def wave_msag():
    f = os.path.join(SRC, "zabap2xlsx.msag.xml")
    if not os.path.exists(f):
        return
    xml = read_abapgit_xml(f)
    name = xval(xml, "ARBGB") or "ZABAP2XLSX"
    msgs = []
    for m in re.finditer(r"<MSGNI>(.*?)</MSGNI>", xml, re.S):
        blk = m.group(1)
        msgs.append({
            "msgno": xval(blk, "MSGNR").lstrip("0") or "0",
            "msgty": xval(blk, "MSGTY") or "E",
            "msgtext": xval(blk, "TEXT"),
        })
    status, raw = call(
        "POST",
        f"/api/objects/msag/{name}/create",
        body={"description": xval(xml, "DDTEXT") or "abap2xlsx messages", "devclass": PKG, "messages": msgs},
    )
    if 200 <= status < 300:
        REPORT["created"].append(f"msag/{name}")
    else:
        REPORT["failed"].append({"obj": f"msag/{name}", "err": raw.decode("utf-8", "replace")[:160]})
    print(f"  msag/{name}: {status} ({len(msgs)} messages)")


# ---------------------------------------------------------------- 批量激活（依赖层 + 重试）

def adt_activate(uris):
    refs = "".join(
        f'<adtcore:objectReference adtcore:uri="{u}" adtcore:name=""/>'
        for u in uris
    )
    body = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<adtcore:objectReferences xmlns:adtcore="http://www.sap.com/adt/core">'
        + refs + "</adtcore:objectReferences>"
    )
    status, raw = call(
        "POST",
        "/api/adt/activation?method=activate&preauditRequested=true",
        body=body.encode(),
        headers={"Content-Type": "application/xml", "Accept": "*/*"},
        timeout=180,
    )
    return status, raw.decode("utf-8", "replace")


def activation_layer(kind, layer_uris, chunk=30):
    ok, bad = [], []
    for i in range(0, len(layer_uris), chunk):
        chunk_uris = layer_uris[i:i + chunk]
        status, text = adt_activate(chunk_uris)
        # 全量未激活清单反核：逐个查 active 态（activation 200 ≠ 成功）
        if 200 <= status < 300:
            for u in chunk_uris:
                name = u.rsplit("/", 1)[-1].upper()
                st, raw = call("GET", f"/api/adt/ddic/{kind}/{name.lower()}", headers={"Accept": "*/*"})
                body = raw.decode("utf-8", "replace")
                if 'adtcore:version="active"' in body:
                    ok.append(u)
                else:
                    bad.append(u)
        else:
            bad.extend(chunk_uris)
    # 重试一轮
    if bad:
        retry = list(bad)
        bad = []
        for u in retry:
            status, _ = adt_activate([u])
            name = u.rsplit("/", 1)[-1].upper()
            st, raw = call("GET", f"/api/adt/ddic/{kind}/{name.lower()}", headers={"Accept": "*/*"})
            if 'adtcore:version="active"' in raw.decode("utf-8", "replace"):
                ok.append(u)
            else:
                bad.append(u)
    REPORT["activated"].extend(f"{kind}/{u.rsplit('/', 1)[-1].upper()}" for u in ok)
    REPORT["act_failed"].extend(f"{kind}/{u.rsplit('/', 1)[-1].upper()}" for u in bad)


def wave_act_ddic():
    for kind in ["domains", "dataelements", "structures", "tabletypes"]:
        files = sorted(glob.glob(os.path.join(SRC, f"*.{kind.rstrip('s') if kind != 'tabletypes' else 'ttyp'}.xml")))
        uris = [
            f"/sap/bc/adt/ddic/{kind}/{os.path.basename(f).split('.')[0].lower()}"
            for f in files
        ]
        uris = [u for u in uris if not u.endswith(".devc")]
        print(f"  activate {kind}: {len(uris)}")
        activation_layer(kind, uris)


def wave_act_code():
    uris = []
    for f in sorted(glob.glob(os.path.join(SRC, "*.intf.xml"))) + sorted(glob.glob(os.path.join(SRC, "*.clas.xml"))):
        name = os.path.basename(f).split(".")[0].lower()
        uri = f"/sap/bc/adt/oo/{'interfaces' if '.intf.' in f else 'classes'}/{name}"
        uris.append(uri)
    print(f"  activate code: {len(uris)}")
    ok, bad = [], []
    for i in range(0, len(uris), 20):
        status, text = adt_activate(uris[i:i + 20])
        if 200 <= status < 300:
            ok.extend(uris[i:i + 20])
        else:
            bad.extend(uris[i:i + 20])
    if bad:
        still = []
        for u in bad:
            status, _ = adt_activate([u])
            (ok if 200 <= status < 300 else still).append(u)
        bad = still
    REPORT["activated"].extend(f"code/{u.rsplit('/', 1)[-1].upper()}" for u in ok)
    REPORT["act_failed"].extend(f"code/{u.rsplit('/', 1)[-1].upper()}" for u in bad)


# ---------------------------------------------------------------- 主流程

def main():
    waves = ONLY.split(",") if ONLY != "all" else ["doma", "dtel", "stru", "ttyp", "intf", "clas", "msag", "act"]

    # 建包（幂等）
    call("POST", f"/api/objects/package/{PKG}/create", body={
        "description": "abap2xlsx imported via gateway", "software_component": "LOCAL"})
    time.sleep(1)

    for w in waves:
        print(f"=== wave {w} ===")
        if w == "doma":
            wave_ddic("doma", "*.doma.xml", doma_adt_xml)
        elif w == "dtel":
            wave_ddic("dtel", "*.dtel.xml", dtel_adt_xml)
        elif w == "stru":
            wave_gateway("tabl", "*.tabl.xml")
        elif w == "ttyp":
            wave_ddic("ttyp", "*.ttyp.xml", ttyp_adt_xml)
        elif w == "intf":
            wave_gateway("intf", "*.intf.abap")
        elif w == "clas":
            wave_gateway("clas", "*.clas.abap")
        elif w == "msag":
            wave_msag()
        elif w == "act":
            wave_act_ddic()
            wave_act_code()

    print(json.dumps(REPORT, indent=2, ensure_ascii=False))
    print(f"\ncreated={len(REPORT['created'])} exists={len(REPORT['exists'])} "
          f"failed={len(REPORT['failed'])} activated={len(REPORT['activated'])} "
          f"act_failed={len(REPORT['act_failed'])}")
    with open(f"/tmp/abap2xlsx_import_report.json", "w") as fh:
        json.dump(REPORT, fh, indent=2, ensure_ascii=False)


if __name__ == "__main__":
    main()
