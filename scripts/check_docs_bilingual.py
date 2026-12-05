#!/usr/bin/env python3
"""双语文档一致性检查（CI 用，零依赖，Python 3.8+）。

对比每对文档（EN / zh-CN）的两个跨语言不变量：

1. **端点集合一致**——提取两份文档里的 API 路径引用，占位符归一化
   （`{system}` 与 `{系统名}` 视为同一占位符）后集合必须相等。
   这是本项目真实的漂移形态：一个版本给 EN 加了端点说明、ZH 忘了（或反之）。
2. **标题结构一致**——跳过 fenced code（bash 注释里的 `#` 不是标题）后，
   两份文档的标题层级序列必须逐项相同。翻译标题文本自然不同，但结构
   （各级数量与顺序）应当一一对应。

用法：`python3 scripts/check_docs_bilingual.py`（在仓库根目录运行）。
漂移时逐条打印差异并以非零码退出。
"""

import collections
import difflib
import pathlib
import re
import sys

# (英文文档, 中文文档) 对；相对仓库根
DOC_PAIRS = [
    ("README.md", "README.zh-CN.md"),
    ("AGENTS.md", "AGENTS.zh-CN.md"),
]

ENDPOINT_RE = (
    r"`(/(?:api|mcp|oauth)[^`\s]*)`",           # 反引号引用的路径
    r"\b(?:GET|POST|PUT|DELETE|PATCH|ANY)\s+(/[\w{}/.*\-]+)",  # 表格/示例里的方法+路径
)


def extract_endpoints(text: str) -> set:
    eps: set = set()
    for pat in ENDPOINT_RE:
        eps |= set(re.findall(pat, text))
    norm = set()
    for e in eps:
        e = e.split("?")[0].rstrip("/")
        e = re.sub(r"\{[^}]*\}", "{}", e)  # 占位符归一化：{system} == {系统名}
        norm.add(e)
    return norm


def extract_headings(text: str) -> list:
    """标题提取，跳过 fenced code（``` 围栏内的 `#` 是注释不是标题）。"""
    out = []
    fence = False
    for line in text.splitlines():
        if line.lstrip().startswith("```"):
            fence = not fence
            continue
        if fence:
            continue
        m = re.match(r"^(#+) ", line)
        if m:
            out.append(len(m.group(1)))
    return out


def main() -> int:
    root = pathlib.Path(__file__).resolve().parent.parent
    failures = 0
    for en_name, zh_name in DOC_PAIRS:
        en = (root / en_name).read_text(encoding="utf-8")
        zh = (root / zh_name).read_text(encoding="utf-8")

        ee, zz = extract_endpoints(en), extract_endpoints(zh)
        for e in sorted(ee - zz):
            print(f"[漂移] {en_name} 有而 {zh_name} 缺的端点: {e}")
            failures += 1
        for e in sorted(zz - ee):
            print(f"[漂移] {zh_name} 有而 {en_name} 缺的端点: {e}")
            failures += 1

        he, hz = extract_headings(en), extract_headings(zh)
        if len(he) != len(hz):
            print(
                f"[漂移] {en_name} 标题数 {len(he)} != {zh_name} 标题数 {len(hz)}"
            )
            failures += 1
        elif he != hz:
            print(f"[漂移] {en_name}/{zh_name} 标题层级序列不一致：")
            for tag, i1, i2, j1, j2 in difflib.SequenceMatcher(
                None, he, hz
            ).get_opcodes():
                if tag != "equal":
                    print(
                        f"  {tag}: {en_name}[{i1}:{i2}]={he[i1:i2]}"
                        f" {zh_name}[{j1}:{j2}]={hz[j1:j2]}"
                    )
            failures += 1

    if failures:
        print(f"\n双语文档一致性检查失败：{failures} 处漂移。"
              "修改一侧时请同步另一侧（结构对结构、端点对端点）。")
        return 1
    print(f"双语文档一致性检查通过：{len(DOC_PAIRS)} 对文档，"
          "端点集合与标题结构一致。")
    return 0


if __name__ == "__main__":
    sys.exit(main())
