"""scripts/notices.py on packages laid out in a scratch directory: what makes
the notices complete, and what stops them (`make check-scripts`)."""

import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import notices  # noqa: E402

MIT_TEXT = "MIT License\n\nCopyright (c) 2026 Someone\n\n" + notices.MIT
APACHE_TEXT = "Apache License\nVersion 2.0, January 2004\n\nTERMS AND CONDITIONS\n"
SQLCIPHER_TEXT = """Copyright (c) 2025, ZETETIC LLC
All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:
    * Neither the name of the ZETETIC LLC nor the
      names of its contributors may be used to endorse or promote products
      derived from this software without specific prior written permission.
"""
STD = ("rustc 1.91.1 (ed61e7d7e 2025-11-07)",
       notices.html_text("<html><head><title>T</title></head><body><h1>Copyright notices"
                         " for The Rust Standard Library</h1><pre>  kept\n  as is</pre></body></html>"))


class Notices(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)

    def package(self, name, licence, files, license_file=None):
        top = os.path.join(self.dir.name, name)
        for rel, text in files.items():
            os.makedirs(os.path.dirname(os.path.join(top, rel)), exist_ok=True)
            with open(os.path.join(top, rel), "w", encoding="utf-8") as f:
                f.write(text)
        os.makedirs(top, exist_ok=True)
        return {"id": name, "name": name, "version": "1.0.0", "license": licence,
                "license_file": license_file, "authors": ["Ada <ada@example.org>"],
                "manifest_path": os.path.join(top, "Cargo.toml"), "source": "registry"}

    def sqlcipher(self, with_bsd=True):
        files = {"LICENSE": MIT_TEXT}
        if with_bsd:
            files["sqlcipher/LICENSE-sqlcipher"] = SQLCIPHER_TEXT
        return self.package("sqlcipher-src", "MIT AND BSD-3-Clause AND blessing AND WTFPL", files)

    def test_complete_notices_carry_sqlcipher_and_the_std_inventory(self):
        text, problems = notices.render("x86_64-unknown-linux-gnu", [self.sqlcipher()], STD)
        self.assertEqual(problems, [])
        self.assertIn("Copyright (c) 2025, ZETETIC LLC", text)
        self.assertIn("== The Rust standard library (rustc 1.91.1", text)
        # The page's <head> stays out; <pre> keeps its layout.
        self.assertIn("-- share/doc/rust/COPYRIGHT-library.html\n"
                      "Copyright notices for The Rust Standard Library\n", text)
        self.assertIn("  kept\n  as is", text)

    def test_a_missing_sqlcipher_notice_stops_it(self):
        _, problems = notices.render("x86_64-unknown-linux-gnu", [self.sqlcipher(with_bsd=False)], STD)
        self.assertTrue(any("BSD-3-Clause" in p for p in problems), problems)
        self.assertTrue(any("Zetetic" in p for p in problems), problems)

    def test_a_graph_without_sqlcipher_stops_it(self):
        other = self.package("other", "MIT", {"LICENSE": MIT_TEXT})
        _, problems = notices.render("x86_64-unknown-linux-gnu", [other], STD)
        self.assertTrue(any("Zetetic" in p for p in problems), problems)

    def test_every_term_of_an_and_must_be_covered(self):
        ring = self.package("ring", "Apache-2.0 AND ISC", {"LICENSE": APACHE_TEXT})
        _, problems = notices.render("t", [self.sqlcipher(), ring], STD)
        self.assertEqual(problems, ["ring 1.0.0 (Apache-2.0 AND ISC): nothing covers ISC"])

    def test_one_branch_of_an_or_is_enough(self):
        mpl = self.package("mpl", "MPL-2.0 OR LicenseRef-Odd", {})
        dual = self.package("dual", "(LicenseRef-Odd OR MIT) AND Apache-2.0", {"LICENSE": APACHE_TEXT})
        text, problems = notices.render("t", [self.sqlcipher(), mpl, dual], STD)
        self.assertEqual(problems, [])
        self.assertIn("Mozilla Public License 2.0", text)
        self.assertIn("Copyright (c) Ada <ada@example.org>", text)

    def test_a_licence_known_only_by_name_stops_it(self):
        odd = self.package("odd", "LicenseRef-Odd", {"README": "terms"})
        _, problems = notices.render("t", [self.sqlcipher(), odd], STD)
        self.assertEqual(problems, ["odd 1.0.0 (LicenseRef-Odd): nothing covers LicenseRef-Odd"])

    def test_the_manifest_license_file_is_shipped(self):
        own = self.package("own", None, {"legal/TERMS.txt": "Custom terms, keep this."},
                           license_file="legal/TERMS.txt")
        text, problems = notices.render("t", [self.sqlcipher(), own], STD)
        self.assertEqual(problems, [])
        self.assertIn("-- legal/TERMS.txt\nCustom terms, keep this.", text)
        gone = self.package("gone", None, {}, license_file="LICENSE.custom")
        _, problems = notices.render("t", [self.sqlcipher(), gone], STD)
        self.assertEqual(len(problems), 2, problems)
        self.assertIn("cannot read", problems[0])
        blank = self.package("blank", None, {"TERMS": " \n\t\n", "LICENSE": MIT_TEXT},
                             license_file="TERMS")
        _, problems = notices.render("t", [self.sqlcipher(), blank], STD)
        self.assertEqual(problems, ["blank 1.0.0 (no licence field): nothing covers a blank TERMS"])

    def test_a_bsd_3_clause_text_is_not_also_bsd_2_clause(self):
        self.assertEqual(notices.classify(notices.flat(SQLCIPHER_TEXT)), {"BSD-3-Clause"})
        two = self.package("two", "BSD-2-Clause", {"LICENSE": SQLCIPHER_TEXT})
        _, problems = notices.render("t", [self.sqlcipher(), two], STD)
        self.assertEqual(problems, ["two 1.0.0 (BSD-2-Clause): nothing covers BSD-2-Clause"])

    def test_spdx_branches(self):
        self.assertEqual(notices.branches("(MIT OR Apache-2.0) AND Unicode-3.0"),
                         [["MIT", "Unicode-3.0"], ["Apache-2.0", "Unicode-3.0"]])
        self.assertEqual(notices.branches("MIT/Apache-2.0"), [["MIT"], ["Apache-2.0"]])
        self.assertEqual(notices.branches("Apache-2.0 WITH LLVM-exception"), [["Apache-2.0"]])
        for broken in ("", "MIT AND", "(MIT", "MIT)", "OR MIT"):
            self.assertIsNone(notices.branches(broken), broken)


if __name__ == "__main__":
    unittest.main()
