#!/usr/bin/env python3
"""Finish abap2xlsx activation: companion domains for builtin DTELs + single activations.

The A4H ADT dtel resource only accepts typeKind=domain (builtin normalized to an
empty domain ref -> "No domain or data type was defined"). Strategy:
  layer0: ensure a companion DOMA per distinct builtin shape (ZEXCEL_D_<type>_<leng>)
  layer1: single-activate all our DOMAs
  layer2: builtin DTELs -> DELETE + recreate as domain-ref -> single-activate
  layer3: domain-ref DTELs single-activate
  layer4: structures single-activate
  layer5: recount inactive (ZEXCEL*/ZABAP2XLSX*)
"""
import glob
import html
import os
import re
import sys
import time
import urllib.request

BASE = os.environ.get("SFA_BASE", "http://127.0.0.1:3000")
PKG = os.environ.get("SFA_PKG", "ZABAP2XLSX")
SRC = sys.argv[1] if len(sys.argv) > 1 else "/tmp/abap2xlsx/src"


def call(method, path, body=None, headers=None, timeout=120):
    h = {"Accept": "*/*"}
    if body is not None:
        h["Content-Type"] = headers.get("Content-Type", "application/*") if headers else "application/*"
    h.update(headers or {})
    rq = urllib.request.Request(f"{BASE}{path}", data=body.encode() if isinstance(body, str) else body,
                                headers=h, method=method)
    try:
        with urllib.request.urlopen(rq, timeout=timeout) as r:
            return r.status, r.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode()


def xval(xml, tag):
    m = re.search(rf"<{tag}>([^<]*)</{tag}>", xml)
    return m.group(1).strip() if m else ""


def esc(s):
    return s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


def inactive_uris():
    st, xml = call("GET", "/api/adt/activation/inactiveobjects", timeout=60)
    return dict(re.findall(r'adtcore:uri="(/sap/bc/adt/[^"]*)"[^>]*adtcore:name="(Z(?:EXCEL|ABAP2XLSX)[^"]*)"', xml))


def activate_one(kind, name):
    uri = f"/sap/bc/adt/ddic/{kind}/{name.lower()}"
    body = ('<?xml version="1.0" encoding="UTF-8"?><adtcore:objectReferences '
            'xmlns:adtcore="http://www.sap.com/adt/core">'
            f'<adtcore:objectReference adtcore:uri="{uri}"/></adtcore:objectReferences>')
    call("POST", "/api/adt/activation?method=activate&preauditRequested=true", body=body,
         headers={"Content-Type": "application/xml"}, timeout=120)
    st, doc = call("GET", uri)
    return 'adtcore:version="active"' in doc


# ---------------------------------------------------------------- layer0: 伴生域

def builtin_shapes():
    shapes = {}
    for f in sorted(glob.glob(os.path.join(SRC, "*.dtel.xml"))):
        xml = read = open(f, encoding="utf-8-sig").read()
        if xval(xml, "DOMNAME"):
            continue
        dt = xval(xml, "DATATYPE")
        leng = xval(xml, "LENG") or "0"
        dec = xval(xml, "DECIMALS") or "0"
        dom = f"ZEXCEL_D_{dt}_{int(leng)}" + (f"_{int(dec)}" if int(dec) else "")
        dom = dom[:30]
        shapes.setdefault(dom, {"datatype": dt, "leng": int(leng), "dec": int(dec)})
    return shapes


def doma_adt_xml(name, dt, leng, dec):
    return (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<doma:domain xmlns:doma="http://www.sap.com/dictionary/domain" '
        'xmlns:adtcore="http://www.sap.com/adt/core" '
        f'adtcore:description="companion domain for abap2xlsx builtin type" adtcore:name="{name}" '
        'adtcore:type="DOMA/DD">'
        f'<adtcore:packageRef adtcore:name="{PKG}"/>'
        '<doma:content>'
        f'<doma:typeInformation><doma:datatype>{dt}</doma:datatype><doma:length>{leng:06d}</doma:length>'
        f'<doma:decimals>{dec:06d}</doma:decimals></doma:typeInformation>'
        f'<doma:outputInformation><doma:length>{leng:06d}</doma:length><doma:style>00</doma:style>'
        '<doma:conversionExit/><doma:signExists>false</doma:signExists><doma:lowercase>false</doma:lowercase>'
        '<doma:ampmFormat>false</doma:ampmFormat></doma:outputInformation>'
        '<doma:valueInformation><doma:valueTableRef/><doma:appendExists>false</doma:appendExists>'
        '<doma:fixValues/></doma:valueInformation>'
        '</doma:content></doma:domain>'
    )


def dtel_domain_ref_xml(name, xml, dom):
    ddtext = xval(xml, "DDTEXT") or name
    s_txt = xval(xml, "SCRTEXT_S") or ddtext[:10]
    m_txt = xval(xml, "SCRTEXT_M") or ddtext[:20]
    l_txt = xval(xml, "SCRTEXT_L") or ddtext[:40]
    labels = "".join(
        f"<dtel:{k}FieldLabel>{esc(v)}</dtel:{k}FieldLabel><dtel:{k}FieldLength>{min(len(v), ml)}</dtel:{k}FieldLength>"
        f"<dtel:{k}FieldMaxLength>{ml}</dtel:{k}FieldMaxLength>"
        for k, v, ml in [("short", s_txt, 10), ("medium", m_txt, 20), ("long", l_txt, 40),
                         ("heading", xval(xml, "REPTEXT") or ddtext[:55], 55)]
    )
    return (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<blue:wbobj xmlns:blue="http://www.sap.com/wbobj/dictionary/dtel" '
        'xmlns:adtcore="http://www.sap.com/adt/core" '
        'xmlns:dtel="http://www.sap.com/adt/dictionary/dataelements" '
        f'adtcore:description="{esc(ddtext)}" adtcore:name="{name}" adtcore:type="DTEL/DE">'
        f'<adtcore:packageRef adtcore:name="{PKG}"/>'
        '<dtel:dataElement>'
        f'<dtel:typeKind>domain</dtel:typeKind><dtel:typeName>{dom}</dtel:typeName>'
        f'{labels}'
        '<dtel:searchHelp/><dtel:searchHelpParameter/><dtel:setGetParameter/><dtel:defaultComponentName/>'
        '<dtel:deactivateInputHistory>false</dtel:deactivateInputHistory><dtel:changeDocument>false</dtel:changeDocument>'
        '<dtel:leftToRightDirection>false</dtel:leftToRightDirection><dtel:deactivateBIDIFiltering>false</dtel:deactivateBIDIFiltering>'
        '</dtel:dataElement></blue:wbobj>'
    )


def layer0_companion_domains(shapes):
    for dom, sh in sorted(shapes.items()):
        st, doc = call("GET", f"/api/adt/ddic/domains/{dom.lower()}")
        if 200 <= st < 300:
            print(f"  doma/{dom}: exists")
            continue
        st, _ = call("POST", "/api/adt/ddic/domains", body=doma_adt_xml(dom, sh["datatype"], sh["leng"], sh["dec"]))
        ok = activate_one("domains", dom)
        print(f"  doma/{dom}: create {st}, active={ok}")


def layer2_fix_builtin_dtels(shapes):
    for f in sorted(glob.glob(os.path.join(SRC, "*.dtel.xml"))):
        xml = open(f, encoding="utf-8-sig").read()
        if xval(xml, "DOMNAME"):
            continue  # 域引用形态,无需修
        name = os.path.basename(f).split(".")[0].upper()
        dt = xval(xml, "DATATYPE")
        leng = int(xval(xml, "LENG") or 0)
        dec = int(xval(xml, "DECIMALS") or 0)
        dom = f"ZEXCEL_D_{dt}_{leng}" + (f"_{dec}" if dec else "")
        dom = dom[:30]
        # 已 active 的跳过
        st, doc = call("GET", f"/api/adt/ddic/dataelements/{name.lower()}")
        if 200 <= st < 300 and 'adtcore:version="active"' in doc:
            continue
        # DELETE 坏文档(无锁直删,DDIC 对象无锁形态) → 重建为域引用
        call("DELETE", f"/api/adt/ddic/dataelements/{name.lower()}")
        st, _ = call("POST", "/api/adt/ddic/dataelements", body=dtel_domain_ref_xml(name, xml, dom))
        ok = activate_one("dataelements", name)
        print(f"  dtel/{name}: rebuild {st}, active={ok}")


def single_activate_layer(kind, pattern, name_from=None):
    files = sorted(glob.glob(os.path.join(SRC, pattern)))
    for f in files:
        name = (name_from(f) if name_from else os.path.basename(f).split(".")[0]).upper()
        st, doc = call("GET", f"/api/adt/ddic/{kind}/{name.lower()}")
        if 200 <= st < 300 and 'adtcore:version="active"' in doc:
            continue
        ok = activate_one(kind, name)
        print(f"  {kind}/{name}: active={ok}")


def main():
    shapes = builtin_shapes()
    print(f"layer0: 伴生域 {len(shapes)} 个形状")
    layer0_companion_domains(shapes)
    print("layer1: 单发激活 DOMA ×7")
    single_activate_layer("domains", "*.doma.xml")
    print("layer2: 重建 builtin DTEL 为域引用并激活")
    layer2_fix_builtin_dtels(shapes)
    print("layer3: 单发激活 域引用 DTEL")
    single_activate_layer("dataelements", "*.dtel.xml")
    print("layer4: 单发激活 结构 ×54")
    single_activate_layer("structures", "*.tabl.xml")
    left = inactive_uris()
    print(f"\n最终未激活: {len(left)}")
    for u, n in sorted(left.items(), key=lambda x: x[1])[:20]:
        print("  ", n)


if __name__ == "__main__":
    main()
