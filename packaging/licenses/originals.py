"""从组件源码里收集许可证、版权和声明原文，并识别其中的许可证。"""

import os
from pathlib import Path
import re


# 许可证标识 → 识别全文的特征，写成 plain() 处理后的样子。只写“见某某链接”的文件不算原文。
# 组件只能选用表外的许可证时构建失败：条款要由人核对，确认可以接受后再登记。
LICENSES = {
    "0BSD": ["for any purpose with or without fee is hereby granted. the software is provided"],
    "Apache-2.0": ["apache license version 2.0 january 2004", "grant of patent license"],
    "BSD-2-Clause": ["redistributions in binary form must reproduce the above copyright"],
    "BSD-3-Clause": ["redistributions in binary form must reproduce the above copyright",
                     "endorse or promote products derived from"],
    "BSL-1.0": ["boost software license - version 1.0",
                "to use reproduce display distribute execute and transmit the software"],
    "CDLA-Permissive-2.0": ["community data license agreement - permissive - version 2.0",
                            "a data recipient may use modify and share the data"],
    "ISC": ["for any purpose with or without fee is hereby granted provided that the above copyright notice"],
    "LLVM-exception": ["llvm exceptions to the apache 2.0 license",
                       "you may redistribute such embedded portions in such object form"],
    "MIT": ["permission is hereby granted free of charge to any person obtaining a copy",
            "the above copyright notice and this permission notice"],
    "MIT-0": ["to whom the software is furnished to do so. the software is provided"],
    "Unicode-3.0": ["unicode license v3", "to deal in the data files or software without restriction"],
    "Unlicense": ["this is free and unencumbered software released into the public domain",
                  "anyone is free to copy modify publish use compile sell or distribute this software"],
    "Zlib": ["altered source versions must be plainly marked as such"],
}
# 目前只用于编入内核的规则数据。链接进程序的组件改用其中任何一种，同样要先核对。
DATA_LICENSES = {
    **LICENSES,
    "CC-BY-SA-4.0": ["attribution-sharealike 4.0 international", "produce reproduce and share adapted material"],
    "GPL-3.0": ["gnu general public license version 3 29 june 2007",
                "you may convey a covered work in object code form"],
    "LGPL-2.1": ["gnu lesser general public license version 2.1 february 1999",
                 "you may modify your copy or copies of the library"],
    # 这份协议没有允许转载，声明里只写名称和地址。
    "LicenseRef-GeoLite-EULA": ["geolite end user license agreement"],
    "WTFPL": ["do what the fuck you want to public license", "you just do what the fuck you want to."],
}
# 出现这些字样的组件必须先人工核对。它们可能是 copyleft，也可能在宽松许可证上附加了限制。
RESTRICTIONS = re.compile(
    r"\b(?:[al]?gpl|mpl)(?:v?\d+)?\b|"
    "general public license|mozilla public license|eclipse public license|common development and distribution"
    "|server side public license|business source license|commons clause|noncommercial"
    "|good not evil|all advertising materials")
NOTICE = re.compile(r"licen[cs]e|copying|copyright|notice|patents", re.I)
# zstd 可在 BSD 与 GPL-2.0 之间任选，zstd-sys 声明采用 BSD，不附带另一份。
UNUSED = {"zstd/COPYING"}
ZSTD_CHOICE = ("this source code is licensed under both the bsd-style license "
               "(found in the license file in the root directory of this source tree) "
               "and the gplv2 (found in the copying file in the root directory of this source tree).")
SKIPPED = {"test", "tests", "benches", "examples", "fuzz", "target"}
MARKERS = re.compile(r"(?m)^[ \t]*(?://[/!]?|/\*+!?|\*+/?|[#;>])+[ \t]?|[ \t]*\*+/[ \t]*$")
# 要求随副本保留全文的授权语句。
GRANTS = re.compile("permission is hereby granted|permission to use copy modify|notice is preserved"
                    "|redistribution and use in source and binary|altered source versions")
COPYRIGHT = re.compile(
    r"\bcopyright\b[ \t]*(?:\(c\)|©|\d{4}|by\b)|©[ \t]*\d{4}"
    r"|^\W*copyright[ \t]+(?!(?:notice|and|holder|file|owner|law|is|in|of)\b)\w", re.I)


def comment_tokens(mark, *raw, nested=False):
    # 一次匹配完整的字面量或注释，避免把字符串中的注释符、注释中的引号当作起点。
    # 首行可以在代码之后，续行必须只含注释。
    line = rf"(?:{mark})[^\n]*"
    block = r"/\*" if nested else r"/\*.*?\*/"
    comment = rf"(?P<comment>{block}|{line}(?:\n[ \t]*{line})*)"
    return re.compile("|".join((*raw, r'"(?:\\.|[^"\\])*"', r"'(?:\\.|[^'\\\n])'", comment)), re.S)


COMMENTS = {
    ".rs": comment_tokens("//", r'r(?P<hashes>#*)".*?"(?P=hashes)', nested=True),
    ".go": comment_tokens("//", r"`[^`]*`"),
    **dict.fromkeys((".c", ".cc", ".cpp", ".h", ".inc", ".inl"),
                    comment_tokens("//", r'R"(?P<tag>[^\s()\\]{0,16})\(.*?\)(?P=tag)"')),
    **dict.fromkeys((".S", ".s"), comment_tokens("//|#")),
    ".asm": comment_tokens(";", r"'[^'\n]*'", r"`(?:\\.|[^`\\])*`"),
}


def decode(data):
    try:
        return data.decode("utf-8").replace("\r\n", "\n")
    except UnicodeDecodeError:
        return data.decode("latin-1").replace("\r\n", "\n")


def plain(text):
    """去掉注释符、引用符、逗号和引号，只留单个空格，用于比对。"""
    return " ".join(re.sub(r"[,\"“”']", "", MARKERS.sub("", text)).lower().split())


def identify(texts):
    """原文里实际出现的许可证。"""
    found = set()
    for text in map(plain, texts):
        held = {name for name, marks in DATA_LICENSES.items() if all(mark in text for mark in marks)}
        # 两种 BSD 的条件相同，差别只在有没有不得用于背书的一条。一份文件里可能两种都有。
        terms, endorsement = (text.count(mark) for mark in LICENSES["BSD-3-Clause"])
        found |= held - ({"BSD-2-Clause"} if terms <= endorsement else set())
    return found


def covered(expression, found):
    """SPDX 表达式要求的原文是否齐全：AND 的每一项都要有，OR 有其中一项即可。"""
    tokens = re.findall(r"[()/]|[^\s()/]+", expression)

    def either():
        held = every()
        while tokens and tokens[0] in ("OR", "/"):
            tokens.pop(0)
            held = every() or held
        return held

    def every():
        held = single()
        while tokens and tokens[0] in ("AND", "WITH"):
            tokens.pop(0)
            held = single() and held
        return held

    def single():
        token = tokens.pop(0) if tokens else ""
        if token != "(":
            return token in found
        held = either()
        return bool(tokens) and tokens.pop(0) == ")" and held

    return either() and not tokens


def files(directory):
    for folder, children, names in os.walk(directory):
        children[:] = sorted(set(children) - SKIPPED)
        yield from (Path(folder) / name for name in sorted(names))


def documents(directory):
    """单独成文件的许可证、版权和声明，包括夹带的上游组件自己的那份。"""
    found = {}
    for path in files(directory):
        name = path.relative_to(directory).as_posix()
        if path.suffix not in COMMENTS and name not in UNUSED and NOTICE.search(name):
            text = decode(path.read_bytes())
            if text.strip():
                found[name] = text
    return found


def restricted_terms(words):
    # 已登记的 LLVM-exception 正文两次提到与之组合的其他软件。仅排除这两处引用，
    # 不豁免同一文件中另附的条款。
    if "gplv2" in words and all(mark in words for mark in LICENSES["LLVM-exception"]):
        words = words.replace("with software that is licensed under the gplv2 (combined software)", " ")
        words = words.replace("conflicts with the conditions of the gplv2 you may retroactively", " ")
    return RESTRICTIONS.findall(words)


DELIMITERS = re.compile(r"/\*|\*/")


def comment_blocks(path):
    source = decode(path.read_bytes())
    position = 0
    while match := COMMENTS[path.suffix].search(source, position):
        position = match.end()
        block = match["comment"]
        if block is None:
            continue
        if block == "/*":
            # Rust 块注释允许嵌套。注释内的引号不是字面量，只有成对的分隔符决定结束位置。
            depth = 1
            for delimiter in DELIMITERS.finditer(source, position):
                depth += 1 if delimiter[0] == "/*" else -1
                if depth == 0:
                    position = delimiter.end()
                    break
            else:
                position = len(source)
            block = source[match.start():position]
        yield block


def comments(paths, texts):
    """只写在源码注释里的许可和版权声明。texts 已有的不重复。另返回注释里写明适用的许可证。"""
    known = " ".join(map(plain, texts))
    grants, lines, claims = {}, {}, set()
    for path in paths:
        if path.suffix not in COMMENTS:
            continue
        # 独立的条款可能没有标题或版权行。按注释语法切分后直接使用下方的识别规则。
        for block in comment_blocks(path):
            words, text = plain(block), MARKERS.sub("", block)
            claims.update(re.findall(r"SPDX-License-Identifier:[ \t]*(.*\S)", text))
            if "licensed under the apache license" in words:
                claims.add("Apache-2.0 OR MIT" if "mit license" in words else "Apache-2.0")
            if "governed by a bsd-style license" in words:
                claims.add("BSD-2-Clause OR BSD-3-Clause")
            # 与 UNUSED 的选择一致，只略过指向那份 COPYING 的固定注释。
            terms = words.replace(ZSTD_CHOICE, " ") if "gplv2" in words and "zstd" in path.parts else words
            if GRANTS.search(words) or restricted_terms(terms):
                if words not in known:
                    grants.setdefault(words, "\n".join(line.rstrip() for line in text.strip("\n").split("\n")))
                continue
            for line in map(str.strip, text.split("\n")):
                if COPYRIGHT.search(line) and plain(line) not in known:
                    lines.setdefault(plain(line), line)
    return "\n\n".join([*grants.values(), *(["\n".join(lines.values())] if lines else [])]), claims


def label(license, claims, texts):
    """组件声明的许可证，补上原文里出现、或源码注释写明适用而声明没有包含的。"""
    found = identify(texts)
    parts = [license] if license else []
    parts += sorted(found - set(re.findall(r"[^\s()/]+", license or "")))
    parts += [claim for claim in sorted(claims) if not covered(claim, found)]
    # 只有最外层是 OR 时才需要括号。
    optional = [re.search(r" OR |/", re.sub(r"\([^()]*\)", "", part)) for part in parts]
    return " AND ".join(f"({part})" if len(parts) > 1 and choice else part for part, choice in zip(parts, optional))


def collect(texts, paths, license=None):
    """在 texts 之外补上 paths 的注释里另有的声明，返回组件的许可证和全部原文。"""
    inline, claims = comments(paths, texts.values())
    if inline:
        texts = {**texts, "源码注释": inline}
    return label(license, claims, texts.values()), texts


def restrictions(texts):
    return {match for text in texts for match in restricted_terms(plain(text))}
