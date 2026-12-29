"""用合成的 Cargo 工作区和程序检查第三方许可证声明的生成与核对。需要锁定的 Rust 工具链，不联网。"""

import hashlib
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / "packaging/licenses"), str(ROOT / "packaging/runtime")]
import fetch
import notices

MIT = """Copyright (c) 2026 Example

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.
"""
BSD = """// Copyright (c) 2010 Somebody Else. All rights reserved.
//
// Redistribution and use in source and binary forms, with or without
// modification, are permitted provided that the following conditions are met:
//
// 2. Redistributions in binary form must reproduce the above copyright
//    notice, this list of conditions and the following disclaimer.

pub fn borrowed() {}
"""
DEPENDENCIES = """
[workspace]

[dependencies]
linked = { path = "../linked" }
derive = { path = "../derive" }

[build-dependencies]
builder = { path = "../builder" }

[dev-dependencies]
checker = { path = "../checker" }
"""


COPIED = ("VERSION", *notices.LOCKS, "hosts/Cargo.toml", "packaging/runtime/lock.json",
          "core/resources/rules/database.json")


class CloudflaredTests(unittest.TestCase):
    def test_source_setup_requests_the_locked_native_go_archive(self):
        go = fetch.LOCK["go"]
        cache = Path("cache")
        for system, machine, arch in (("linux", "x86_64", "amd64"), ("linux", "aarch64", "arm64"),
                                      ("darwin", "arm64", "arm64")):
            with self.subTest(system=system, machine=machine):
                archive = f"{go['version']}.{system}-{arch}.tar.gz"
                with mock.patch.object(fetch, "sys", platform=system), \
                        mock.patch.object(fetch.platform, "machine", return_value=machine), \
                        mock.patch.object(fetch, "cached") as cached, mock.patch.object(fetch.subprocess, "run"):
                    with fetch.cloudflared_source(cache):
                        cached.assert_any_call(cache / go["version"] / archive, go["sha256"][archive], False, mock.ANY)


class NoticeTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name).resolve()
        for name in COPIED:
            (self.root / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / name, self.root / name)
        shutil.copytree(ROOT / "packaging/licenses", self.root / "packaging/licenses")
        for name in ("linked", "derive", "builder", "checker"):
            self.crate(name)
        with (self.root / "derive/Cargo.toml").open("a") as manifest:
            manifest.write("[lib]\nproc-macro = true\n")
        self.crate("app", extra=DEPENDENCIES)
        subprocess.run(["cargo", "generate-lockfile", "--offline", "--quiet"], cwd=self.root / "app", check=True)

        self.package = self.root / "package"
        for name in ("bin", "Resources"):
            (self.package / name).mkdir(parents=True)
        _, registered, _ = notices.registered("cloudflared.txt")
        self.modules = sorted(name for name in registered if name.startswith("github.com/"))[:3]
        self.go = next(name for name in registered if name.startswith("Go ")).replace("Go ", "go")
        self.program("bin/app", "linked-1.0.0")
        self.connector(self.modules)
        patch = mock.patch.multiple(
            notices, ROOT=self.root, HERE=self.root / "packaging/licenses", LOCKS=(*notices.LOCKS, "app/Cargo.lock"),
            PROGRAMS={sys.platform: {"bin/app": ("app", "app"), "bin/cloudflared": None}})
        patch.start()
        self.addCleanup(patch.stop)

    def crate(self, name, license='license = "MIT"', text=MIT, source="", extra="", file="LICENSE"):
        directory = self.root / name
        shutil.rmtree(directory, ignore_errors=True)
        for path, content in (("src/lib.rs", source), (file, text)):
            if content is not None:
                (directory / path).parent.mkdir(parents=True, exist_ok=True)
                (directory / path).write_bytes(content if isinstance(content, bytes) else content.encode())
        (directory / "Cargo.toml").write_text(
            f'[package]\nname = "{name}"\nversion = "1.0.0"\nedition = "2024"\n{license}\n{extra}')
        notices.crate.cache_clear()

    def program(self, name, *crates):
        """源码路径与真实 Rust 程序里的写法相同。"""
        paths = [f"/registry/src/index.crates.io-0123456789abcdef/{crate}/src/lib.rs" for crate in crates]
        (self.package / name).write_bytes(b"\0".join(path.encode() for path in paths))

    def connector(self, modules):
        listing = "mod\tgithub.com/cloudflare/cloudflared\t(devel)\t\n"
        listing += "".join("dep\t{}\t{}\th1:sum=\n".format(*module.split()) for module in modules)
        (self.package / "bin/cloudflared").write_bytes(b"".join([
            b"\xff Go buildinf:\x08\x02".ljust(32, b"\0"), bytes([len(self.go)]), self.go.encode(),
            notices.GO_MODULES[0], listing.encode(), notices.GO_MODULES[1],
        ]))

    def review(self, component, license, texts):
        title, components, registered = notices.registered("reviewed.txt")
        components[component], registered[component] = license, texts
        (notices.HERE / "reviewed.txt").write_text(notices.render({title: components}, registered), encoding="utf-8")

    def declaration(self):
        notices.write(self.package)
        content = notices.document(self.package).read_text(encoding="utf-8")
        return notices.listed(content), content

    def rejects(self, action, reason):
        with self.assertRaises(SystemExit) as failure:
            action(self.package)
        self.assertIn(reason, str(failure.exception))

    def test_declares_exactly_the_linked_components_with_their_text(self):
        sections, content = self.declaration()
        self.assertEqual(sections["bin/app"], {"linked 1.0.0": "MIT"})
        self.assertIn(f">>> linked 1.0.0 | LICENSE\n\n{MIT}", content)
        self.assertLess(set(self.modules), set(sections["bin/cloudflared"]))

    def test_terms_that_only_appear_in_source_comments_are_declared(self):
        self.crate("linked", source=BSD)
        sections, content = self.declaration()
        self.assertEqual(sections["bin/app"], {"linked 1.0.0": "MIT AND BSD-2-Clause"})
        self.assertIn("Copyright (c) 2010 Somebody Else. All rights reserved.", content)

    def test_texts_are_found_under_unusual_names_and_encodings(self):
        for file, text in ((".licenses/Example-MIT", MIT), ("THIRD_PARTY_NOTICES.txt", MIT),
                           ("MIT-LICENSE", MIT.replace("(c)", "©").encode("latin-1"))):
            with self.subTest(file):
                self.crate("linked", file=file, text=text)
                self.assertIn(f">>> linked 1.0.0 | {file}\n", self.declaration()[1])

    def test_empty_file_does_not_claim_the_text_that_follows(self):
        (self.root / "linked/NOTICE").write_text("\n")
        self.assertNotIn("linked 1.0.0 | NOTICE", self.declaration()[1])

    def test_similar_licenses_in_separate_files_are_told_apart(self):
        endorsement = "Neither name may be used to endorse or promote products derived from this software.\n"
        for first, second in ((BSD, BSD + endorsement), (BSD + endorsement, BSD)):
            self.crate("linked", license='license = "BSD-2-Clause AND BSD-3-Clause"', text=first)
            (self.root / "linked/LICENSE.other").write_text(second)
            notices.write(self.package)

    def test_dependency_without_usable_license_information_stops_the_build(self):
        _, _, rules = notices.registered("rules.txt")
        for case in (
            {"license": "", "text": None},
            {"text": None},
            {"text": ""},
            {"text": "Licensed under the MIT license, see https://opensource.org/licenses/MIT"},
            {"license": 'license = "MIT AND BSD-3-Clause"'},
            {"license": 'license = "MIT and BSD-3-Clause"'},
            {"license": 'license = "MPL-2.0"', "text": "Mozilla Public License Version 2.0"},
            # 规则数据已登记的许可证不能因此用于链接进程序的代码。
            {"license": 'license = "GPL-3.0"', "text": rules["Loyalsoldier/v2ray-rules-dat"]["LICENSE"]},
            {"license": 'license = "CC-BY-SA-4.0"', "text": rules["Loyalsoldier/geoip"]["LICENSE"]},
            # 宽松许可证之外另有限制，或者注释写明适用另一种许可证而没有附原文。
            {"text": MIT + "\nThe Software shall be used for Good, not Evil.\n"},
            {"source": "// Licensed under the Apache License, Version 2.0 (the \"License\");\n"},
            {"source": "// SPDX-License-Identifier: BSD-3-Clause\n"},
            {"source": "/* Copyright (c) 2010 Somebody Else.\n * Released under the GNU General Public License. */\n"},
        ):
            with self.subTest(case):
                self.crate("linked", **case)
                self.rejects(notices.write, "linked 1.0.0")

    def test_standalone_source_terms_cannot_be_filtered_out(self):
        for clause in ("Subject to the Commons Clause.", "The Software shall be used for Good, not Evil.",
                       "NONCOMMERCIAL", "All advertising materials"):
            for prefix in ("", "// Copyright 2020 Example\nfn example() {}\n"):
                with self.subTest(clause=clause, prefix=prefix):
                    self.crate("linked", source=f"{prefix}// {clause}\n")
                    self.rejects(notices.write, "linked 1.0.0: 原文提到")

    def test_trailing_comments_are_checked_including_continuations(self):
        for source in ("pub fn borrowed() {} // Subject to the Commons Clause.",
                       "pub fn example() {} /* definitions /* generated */ Subject to the Commons Clause. */",
                       'const URL: &str = "https://example.org"; // Subject to the Commons\n    // Clause.\n'):
            with self.subTest(source):
                self.crate("linked", source=source)
                self.rejects(notices.write, "linked 1.0.0: 原文提到 commons clause")

    def test_only_real_comments_contribute_source_notices(self):
        for suffix, code, mark in (
            ("rs", "pub fn borrowed() {}", "//"),
            ("rs", '/* /* /* omitted */ */ */ const SAMPLE: &str = "// Subject to the Commons Clause.";', "//"),
            ("rs", r'''const QUOTE: char = '"'; const SAMPLE: &str = "\" // Subject to the Commons Clause.";''', "//"),
            ("rs", 'const SAMPLE: &str = r#"\n" // Copyright 2010 Example\n/* Subject to the Commons Clause. */\n"#;', "//"),
            ("cpp", 'auto sample = R"tag(" // Subject to the Commons Clause.)tag";', "//"),
            ("go", 'var sample = `// Subject to the Commons Clause.`', "//"),
            ("S", '.ascii "# Subject to the Commons Clause."', "#"),
            ("asm", "db '; Subject to the Commons Clause.'", ";"),
        ):
            with self.subTest(suffix=suffix, code=code):
                self.crate("linked")
                (self.root / f"linked/example.{suffix}").write_text(f"{code} {mark} Copyright 2011 Example\n")
                _, content = self.declaration()
                inline = content.partition(">>> linked 1.0.0 | 源码注释\n\n")[2].partition("\n\n")[0]
                self.assertEqual(inline, "Copyright 2011 Example")

    def test_abbreviated_terms_in_text_and_comments_are_checked(self):
        for term in ("GPL", "GPL-2.0-only", "GPLv2", "GPLv3", "LGPL-2.1", "AGPLv3", "MPL", "MPL-2.0"):
            statement = f"Licensed under {term}.\n"
            for case in ({"source": "// " + statement}, {"text": MIT + statement}):
                with self.subTest(term=term, source="source" in case):
                    self.crate("linked", **case)
                    self.rejects(notices.write, "linked 1.0.0: 原文提到")

    def test_known_references_do_not_hide_an_additional_term(self):
        _, _, rust = notices.registered("rust.txt")
        llvm = next(text for files in rust.values() for text in files.values()
                    if "LLVM Exceptions to the Apache 2.0 License" in text)
        self.crate("linked", text=MIT + llvm + "\nLicensed under GPLv2.\n")
        self.rejects(notices.write, "linked 1.0.0: 原文提到 gplv2")

    def test_one_usable_alternative_is_enough(self):
        for license in ("MIT OR MPL-2.0", "MPL-2.0/MIT", "(MPL-2.0 AND ISC) OR MIT"):
            with self.subTest(license):
                self.crate("linked", license=f'license = "{license}"')
                notices.write(self.package)

    def test_title_and_link_do_not_replace_the_license_text(self):
        _, _, rust = notices.registered("rust.txt")
        apache = next(files["LICENSE-APACHE"] for files in rust.values() if "LICENSE-APACHE" in files)
        for license, title in (
            ("BSL-1.0", "Boost Software License - Version 1.0"),
            ("CDLA-Permissive-2.0", "# Community Data License Agreement - Permissive - Version 2.0"),
            ("Apache-2.0 WITH LLVM-exception", f"{apache}\n\nLLVM Exceptions to the Apache 2.0 License"),
            ("Unicode-3.0", "UNICODE LICENSE V3"),
            ("Unlicense", "This is free and unencumbered software released into the public domain."),
        ):
            with self.subTest(license):
                self.crate("linked", license=f'license = "{license}"', text=f"{title}\nhttps://example.org/LICENSE\n")
                self.rejects(notices.write, f"linked 1.0.0: 缺少 {license} 的原文")

    def test_rule_data_also_requires_more_than_a_title_and_link(self):
        for license, title in (
            ("CC-BY-SA-4.0", "Attribution-ShareAlike 4.0 International"),
            ("GPL-3.0", "GNU GENERAL PUBLIC LICENSE\nVersion 3, 29 June 2007"),
            ("LGPL-2.1", "GNU LESSER GENERAL PUBLIC LICENSE\nVersion 2.1, February 1999"),
            ("WTFPL", "DO WHAT THE FUCK YOU WANT TO PUBLIC LICENSE"),
        ):
            with self.subTest(license):
                rules = notices.render({"规则库": {"example/list": license}},
                                       {"example/list": {"LICENSE": f"{title}\nhttps://example.org/LICENSE\n"}})
                (notices.HERE / "rules.txt").write_text(rules, encoding="utf-8")
                self.rejects(notices.write, f"rules.txt: example/list 缺少 {license} 的原文")

    def test_reviewed_text_applies_to_one_version_only(self):
        self.crate("linked", text=None)
        self.review("linked 1.0.0", "MIT", {"https://example.org/LICENSE": MIT})
        self.assertIn(">>> linked 1.0.0 | https://example.org/LICENSE\n", self.declaration()[1])
        shutil.copyfile(ROOT / "packaging/licenses/reviewed.txt", notices.HERE / "reviewed.txt")
        self.review("linked 0.9.0", "MIT", {"https://example.org/LICENSE": MIT})
        self.rejects(notices.write, "linked 0.9.0 已不再使用")
        # 另一个工作区还在用旧版本时，新版本也不能悄悄沿用自动识别的结果。
        with (self.root / notices.LOCKS[0]).open("a") as lock:
            lock.write('\n[[package]]\nname = "linked"\nversion = "0.9.0"\n')
        self.rejects(notices.write, "核对 linked 1.0.0 后更新")

    def test_unregistered_connector_module_stops_the_build(self):
        self.connector([*self.modules, "example.org/added v1.0.0"])
        self.rejects(notices.write, "example.org/added v1.0.0")

    def test_missing_or_damaged_declaration_is_found(self):
        self.rejects(notices.check, "缺少第三方许可证声明")
        _, content = self.declaration()
        notices.document(self.package).write_text(content.replace(MIT, ""), encoding="utf-8")
        self.rejects(notices.check, "不完整")

    def test_published_body_digest_matches_the_packaged_bytes(self):
        notices.write(self.package)
        document = notices.document(self.package).read_bytes()
        header, body = document.split(b"\n\n[", 1)
        expected = hashlib.sha256(b"[" + body).hexdigest()
        self.assertEqual(header.decode().splitlines()[-1], f"以下内容 sha256:{expected}")

    def test_edited_header_is_rejected_even_with_both_digests_intact(self):
        _, content = self.declaration()
        version = (self.root / "VERSION").read_text().strip()
        target = content.split("（", 1)[1].split("）", 1)[0]
        source = next(line for line in content.splitlines() if "/releases/tag/" in line)
        for original, replacement in ((version, "0.0.0-test"), (target, "other-target"), (source, "")):
            with self.subTest(original=original):
                edited = content.replace(original, replacement, 1)
                self.assertNotEqual(edited, content)
                notices.document(self.package).write_text(edited, encoding="utf-8")
                self.rejects(notices.check, "被改动过")

    def test_declaration_that_does_not_match_the_programs_is_found(self):
        notices.write(self.package)
        self.program("bin/app", "linked-1.0.0", "added-0.1.0")
        self.rejects(notices.check, "added 0.1.0")
        self.program("bin/app", "linked-1.1.0")
        self.rejects(notices.check, "linked 1.1.0")
        self.program("bin/app")
        self.rejects(notices.check, "读不出任何第三方组件")
        self.program("bin/app", "linked-1.0.0")
        self.program("bin/extra", "linked-1.0.0")
        self.rejects(notices.check, "bin/extra")
        (self.package / "bin/extra").unlink()
        for modules in (self.modules[1:], [*self.modules, "example.org/added v1.0.0"]):
            self.connector(modules)
            self.rejects(notices.check, "bin/cloudflared")

    def test_declaration_older_than_its_inputs_is_found(self):
        for name in (*COPIED, "packaging/licenses/reviewed.txt", "packaging/licenses/rules.txt"):
            with self.subTest(name):
                notices.write(self.package)
                with (self.root / name).open("a") as file:
                    file.write("\n")
                self.rejects(notices.check, "不符，需要重新构建")


if __name__ == "__main__":
    unittest.main()
