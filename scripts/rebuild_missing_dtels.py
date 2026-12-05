#!/usr/bin/env python3
"""Rebuild missing builtin DTELs as domain-ref data elements (with the mandatory
dataType triple), single-activate each, then activate ZEXCEL_PANE and audit.

Lesson encoded: the ADT dtel:dataElement document ALWAYS requires
dataType/dataTypeLength/dataTypeDecimals — even for typeKind=domain.
"""
import glob
import html
import os
import re
import sys
import time
import urllib.error
import urllib.request

BASE = os.environ.get("SFA_BASE", "http://127.0.0.1:3000")
PKG = os.environ.get("SFA_PKG", "ZABAP2XLSX")
SRC = sys.argv[1] if len(sys.argv) > 1 else "/tmp/abap2xlsx/src"


def call(method, path, body=None, ct='application/*', headers=None, timeout=120):
    h = {'Accept': '*/*'}
    if headers:
        h.update(headers)
    elif body is not None:
        h['Content-Type'] = ct
    rq = urllib.request.Request(f'{BASE}{path}', data=body.encode() if isinstance(body, str) else body,
                                headers=h, method=method)
    try:
        with urllib.request.urlopen(rq, timeout=timeout) as r:
            return r.status, r.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode()


def esc(s):
    return s.replace('&', '&amp;').replace('<', '&lt;').replace('>', '&gt;')


def xv(xml, tag):
    m = re.search(rf'<{tag}>([^<]*)</{tag}>', xml)
    return m.group(1).strip() if m else ''


def audit():
    files = (sorted(glob.glob(os.path.join(SRC, '*.dtel.xml')))
             + sorted(glob.glob(os.path.join(SRC, '*.tabl.xml')))
             + sorted(glob.glob(os.path.join(SRC, '*.doma.xml')))
             + sorted(glob.glob(os.path.join(SRC, '*.ttyp.xml'))))
    missing, inactive = {}, {}
    for f in files:
        b = os.path.basename(f)
        name = b.split('.')[0]
        kind = ('structures' if '.tabl.' in b else
                'dataelements' if '.dtel.' in b else
                'domains' if '.doma.' in b else 'tabletypes')
        st, doc = call('GET', f'/api/adt/ddic/{kind}/{name.lower()}')
        if st == 404:
            missing[f'{kind}/{name}'] = f
        elif 'adtcore:version="active"' not in doc:
            inactive[f'{kind}/{name}'] = f
    return missing, inactive


def ensure_companion(dom, dt, leng, dec):
    st, _ = call('GET', f'/api/adt/ddic/domains/{dom.lower()}')
    if 200 <= st < 300:
        return
    doc = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<doma:domain xmlns:doma="http://www.sap.com/dictionary/domain" '
        'xmlns:adtcore="http://www.sap.com/adt/core" '
        'adtcore:description="companion domain for abap2xlsx builtin type" '
        f'adtcore:name="{dom}" adtcore:type="DOMA/DD">'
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
    call('POST', '/api/adt/ddic/domains', body=doc)
    activate_one('domains', dom)


def activate_one(kind, name):
    uri = f'/sap/bc/adt/ddic/{kind}/{name.lower()}'
    body = ('<?xml version="1.0" encoding="UTF-8"?><adtcore:objectReferences '
            'xmlns:adtcore="http://www.sap.com/adt/core">'
            f'<adtcore:objectReference adtcore:uri="{uri}"/></adtcore:objectReferences>')
    call('POST', '/api/adt/activation?method=activate&preauditRequested=true', body=body,
         headers={'Content-Type': 'application/xml'}, timeout=120)
    st, doc = call('GET', uri)
    return 'adtcore:version="active"' in doc


def rebuild_dtel(f):
    xml = open(f, encoding='utf-8-sig').read()
    name = os.path.basename(f).split('.')[0].upper()
    dt = xv(xml, 'DATATYPE')
    leng = int(xv(xml, 'LENG') or 0)
    dec = int(xv(xml, 'DECIMALS') or 0)
    domname = xv(xml, 'DOMNAME')
    dom = domname or f"ZEXCEL_D_{dt}_{leng}" + (f"_{dec}" if dec else "")
    dom = dom[:30]
    if not domname:
        ensure_companion(dom, dt, leng, dec)
    ddtext = xv(xml, 'DDTEXT') or name
    s = html.unescape(xv(xml, 'SCRTEXT_S') or ddtext[:10])[:10]
    m = html.unescape(xv(xml, 'SCRTEXT_M') or ddtext[:20])[:20]
    l = html.unescape(xv(xml, 'SCRTEXT_L') or ddtext[:40])[:40]
    hd = html.unescape(xv(xml, 'REPTEXT') or ddtext[:55])[:55]
    labels = ''.join(
        f'<dtel:{k}FieldLabel>{esc(v)}</dtel:{k}FieldLabel><dtel:{k}FieldLength>{min(len(v), ml)}</dtel:{k}FieldLength>'
        f'<dtel:{k}FieldMaxLength>{ml}</dtel:{k}FieldMaxLength>'
        for k, v, ml in [('short', s, 10), ('medium', m, 20), ('long', l, 40), ('heading', hd, 55)]
    )
    doc = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<blue:wbobj xmlns:blue="http://www.sap.com/wbobj/dictionary/dtel" '
        'xmlns:adtcore="http://www.sap.com/adt/core" '
        'xmlns:dtel="http://www.sap.com/adt/dictionary/dataelements" '
        f'adtcore:description="{esc(ddtext)}" adtcore:name="{name}" adtcore:type="DTEL/DE">'
        f'<adtcore:packageRef adtcore:name="{PKG}"/>'
        '<dtel:dataElement>'
        f'<dtel:typeKind>domain</dtel:typeKind><dtel:typeName>{esc(dom)}</dtel:typeName>'
        f'<dtel:dataType>{esc(dt)}</dtel:dataType><dtel:dataTypeLength>{leng:06d}</dtel:dataTypeLength>'
        f'<dtel:dataTypeDecimals>{dec:06d}</dtel:dataTypeDecimals>'
        f'{labels}'
        '<dtel:searchHelp/><dtel:searchHelpParameter/><dtel:setGetParameter/><dtel:defaultComponentName/>'
        '<dtel:deactivateInputHistory>false</dtel:deactivateInputHistory><dtel:changeDocument>false</dtel:changeDocument>'
        '<dtel:leftToRightDirection>false</dtel:leftToRightDirection><dtel:deactivateBIDIFiltering>false</dtel:deactivateBIDIFiltering>'
        '</dtel:dataElement></blue:wbobj>'
    )
    st, _ = call('POST', '/api/adt/ddic/dataelements', body=doc)
    if not (200 <= st < 300):
        return f'{name}: POST {st}'
    ok = activate_one('dataelements', name)
    return f'{name}: rebuilt+active={ok}'


def main():
    missing, inactive = audit()
    dtel_missing = {k: v for k, v in missing.items() if k.startswith('dataelements/')}
    print(f'audit: missing={len(missing)} (dtel {len(dtel_missing)}) inactive={len(inactive)}')
    from collections import Counter
    by_kind = Counter(k.split("/")[0] for k in missing)
    print('  missing by kind:', dict(by_kind))

    for key, f in sorted(dtel_missing.items()):
        print(' ', rebuild_dtel(f))
        time.sleep(0.3)

    # 结构补激活(依赖的 DTEL 已齐)
    for key, f in sorted({k: v for k, v in inactive.items() if k.startswith('structures/')}.items()):
        name = key.split('/')[1]
        ok = activate_one('structures', name)
        print(f'  structure/{name}: active={ok}')

    missing, inactive = audit()
    print(f'\n最终 audit: missing={len(missing)} inactive={len(inactive)}')
    for k in sorted(missing)[:10]:
        print('  missing:', k)
    for k in sorted(inactive)[:10]:
        print('  inactive:', k)


if __name__ == '__main__':
    main()
