#!/usr/bin/env python3
"""The third-party notices a flare binary ships with (NOTICE; the release
workflow's tarballs and the Dockerfile's image).

    python3 scripts/notices.py <target-triple> <out-file>

Cargo and rustc run in the cli/ beside the scripts/ holding this file,
whatever the current directory, so its rust-toolchain.toml pin applies: `cargo fetch --locked` brings the sources
(a no-op when they are cached), then `cargo metadata --locked --offline`
reads the locked graph for one target. It walks the dependencies the binary
links (normal ones, and the build dependencies named `*-src` that compile
bundled C into it, such as SQLCipher's) and writes each package's licence
files, its manifest's `license-file` included.

Every package must satisfy one branch of its SPDX expression in full: each
term of that branch is matched by a licence file's text, or has standard
terms printed here (Apache-2.0 points to LICENSE beside the binary, MIT is
printed with the manifest's authors, MPL-2.0 names where the source and the
licence are), or asks for no notice (public domain dedications). Anything
else stops it, so a new dependency cannot ship without its notice. So does a
graph whose bundled SQLCipher lacks Zetetic's BSD notice. Last comes the
Rust standard library's copyright inventory from the toolchain that builds
the binary (share/doc/rust/COPYRIGHT-library.html), as text.
"""

import hashlib
import html.parser
import json
import os
import re
import subprocess
import sys

LICENCE_FILE = re.compile(
    r"^(licen[cs]e|copying|notice|copyright|unlicense)([-._].*)?$", re.I
)
MIT = """Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
"""
# What identifies a licence's text, on lowercased, whitespace-collapsed text:
# every pattern of an entry must match.
SIGNATURES = {
    "Apache-2.0": [r"apache license,? version 2\.0"],
    "MIT": [r"permission is hereby granted, free of charge"],
    "BSD-2-Clause": [r"redistribution and use in source and binary forms"],
    "BSD-3-Clause": [r"redistribution and use in source and binary forms",
                     r"endorse or promote products derived"],
    "ISC": [r"permission to use, copy, modify, and(/or)? distribute this software",
            r"copyright notice and this permission notice appear in all copies"],
    "Unicode-3.0": [r"unicode license v3"],
    "MPL-2.0": [r"mozilla public license,? (version|v\.?) ?2\.0"],
    "Zlib": [r"altered source versions must be plainly marked"],
    "BSL-1.0": [r"boost software license - version 1\.0"],
    "CDLA-Permissive-2.0": [r"community data license agreement - permissive - version 2\.0"],
}
# Terms that ask nothing of a binary's notices.
NO_NOTICE = {
    "blessing": "SQLite's blessing: a public domain dedication, no notice required.",
    "WTFPL": "WTFPL: no notice required.",
    "Unlicense": "The Unlicense: a public domain dedication, no notice required.",
    "CC0-1.0": "CC0 1.0: a public domain dedication, no notice required.",
    "0BSD": "0BSD: no notice required.",
}
SQLCIPHER = [r"zetetic llc", *SIGNATURES["BSD-3-Clause"]]


def cli_dir():
    """The nearest cli/ with a Cargo.toml above this file: the repository's."""
    here = os.path.dirname(os.path.abspath(__file__))
    while not os.path.isfile(os.path.join(here, "cli", "Cargo.toml")):
        if os.path.dirname(here) == here:
            sys.exit("notices.py: no cli/Cargo.toml above this file")
        here = os.path.dirname(here)
    return os.path.join(here, "cli")


def cargo(*args):
    return subprocess.run(["cargo", *args], cwd=cli_dir(), check=True,
                          stdout=subprocess.PIPE, text=True).stdout


def metadata(target):
    cargo("fetch", "--locked")
    return json.loads(cargo("metadata", "--locked", "--offline", "--format-version", "1",
                            "--filter-platform", target))


def linked(meta):
    """The packages the binary contains."""
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    roots = set(meta["workspace_members"])
    seen, todo = set(), list(roots)
    while todo:
        at = todo.pop()
        if at in seen:
            continue
        seen.add(at)
        for dep in nodes[at]["deps"]:
            kinds = {k["kind"] for k in dep["dep_kinds"]}
            bundles = "build" in kinds and packages[dep["pkg"]]["name"].endswith("-src")
            if None in kinds or bundles:
                todo.append(dep["pkg"])
    # Flare's own path crates are under LICENSE; any other path crate is not.
    return [packages[i] for i in sorted(seen - roots)
            if packages[i]["source"] is not None
            or not packages[i]["name"].startswith("flare")]


def licence_files(pkg):
    """The package's licence files: its manifest's `license-file`, its root,
    and for a `*-src` package the bundled sources' own files two levels down."""
    top = os.path.dirname(pkg["manifest_path"])
    depth = 2 if pkg["name"].endswith("-src") else 0
    found = []
    if pkg.get("license_file"):
        found.append(os.path.normpath(os.path.join(top, pkg["license_file"])))
    for here, dirs, files in os.walk(top):
        level = 0 if here == top else os.path.relpath(here, top).count(os.sep) + 1
        dirs[:] = sorted(d for d in dirs if d not in ("target", "tests")) if level < depth else []
        found += [p for p in (os.path.join(here, f) for f in sorted(files) if LICENCE_FILE.match(f))
                  if p not in found]
    return found


def branches(expr):
    """An SPDX expression as the alternatives it allows: each a list of the
    terms that must all hold (`X WITH exception` counts as X; Cargo's old
    `/` is OR). None when it does not parse."""
    tokens = re.findall(r"\(|\)|/|[A-Za-z0-9.+:-]+", expr or "")
    at = 0

    def peek():
        return tokens[at] if at < len(tokens) else None

    def take():
        nonlocal at
        at += 1
        return tokens[at - 1]

    def either():
        out = both()
        while peek() is not None and (peek() == "/" or peek().upper() == "OR"):
            take()
            out = out + both()
        return out

    def both():
        out = atom()
        while peek() is not None and peek().upper() == "AND":
            take()
            right = atom()
            out = [a + b for a in out for b in right]
        return out

    def atom():
        tok = take() if peek() is not None else None
        if tok == "(":
            out = either()
            if take() != ")":
                raise ValueError(expr)
            return out
        if tok is None or tok in (")", "/") or tok.upper() in ("AND", "OR", "WITH"):
            raise ValueError(expr)
        if peek() is not None and peek().upper() == "WITH":
            take(), take()
        return [[tok.rstrip("+")]]

    try:
        out = either()
    except (ValueError, IndexError):
        return None
    return out if at == len(tokens) and out else None


def flat(text):
    return re.sub(r"\s+", " ", text.lower())


def matches(text, patterns):
    return all(re.search(p, text) for p in patterns)


def classify(text):
    """The licences one text is: a text matching a licence and a more
    specific one (BSD-3-Clause's patterns include BSD-2-Clause's) is only
    the more specific."""
    hits = {t for t, pats in SIGNATURES.items() if matches(text, pats)}
    return {t for t in hits
            if not any(o != t and set(SIGNATURES[t]) < set(SIGNATURES[o]) for o in hits)}


def standard(term, pkg):
    """Standard terms printed for a term no file covers, or None."""
    if term == "Apache-2.0":
        return "Licensed under the Apache License 2.0; its text is in LICENSE beside this file.\n"
    if term == "MIT":
        authors = ", ".join(pkg["authors"]) or f"the {pkg['name']} authors"
        return f"Copyright (c) {authors}\n\n{MIT}"
    if term == "MPL-2.0":
        return ("Licensed under the Mozilla Public License 2.0 (https://mozilla.org/MPL/2.0/).\n"
                f"Source: https://crates.io/crates/{pkg['name']}/{pkg['version']}\n")
    return NO_NOTICE.get(term)


def choose(pkg, texts, declared=""):
    """The branch the notices satisfy and the standard terms it needs, or
    (None, the terms nothing covers in the nearest branch). `declared` is the
    text of the manifest's `license-file`."""
    if pkg["license"] is None:
        # A licence given only as a file is that file, and it must say something.
        if not pkg.get("license_file"):
            return None, ["no licence field"]
        return ([], []) if declared.strip() else (None, [f"a blank {pkg['license_file']}"])
    alternatives = branches(pkg["license"])
    if alternatives is None:
        return None, [f"unparsable licence {pkg['license']!r}"]
    found = set().union(*(classify(x) for x in texts))
    by_files = [b for b in alternatives if set(b) <= found]
    if by_files:
        return by_files[0], []
    best = None
    for branch in alternatives:
        extra = [t for t in branch if t not in found]
        unmet = [t for t in extra if standard(t, pkg) is None]
        if not unmet:
            return branch, [standard(t, pkg) for t in extra]
        if best is None or len(unmet) < len(best):
            best = unmet
    return None, best


def bundles_sqlcipher_notice(packages, texts_of):
    """Whether a bundled SQLCipher package carries Zetetic's BSD notice."""
    return any(matches(t, SQLCIPHER) for p in packages if p["name"] == "sqlcipher-src"
               for t in texts_of[p["id"]])


class _Text(html.parser.HTMLParser):
    """HTML as plain text: <pre> verbatim, other runs of whitespace as one
    space, a line break around each block, nothing from <head>."""
    BLOCKS = {"p", "div", "h1", "h2", "h3", "li", "ul", "pre", "details", "summary", "br"}

    def __init__(self):
        super().__init__()
        self.out, self.pre, self.head = [], 0, 0

    def handle_starttag(self, tag, attrs):
        if tag in self.BLOCKS:
            self.out.append("\n")
        self.pre += tag == "pre"
        self.head += tag == "head"

    def handle_endtag(self, tag):
        self.pre -= tag == "pre"
        self.head -= tag == "head"
        if tag in self.BLOCKS:
            self.out.append("\n")

    def handle_data(self, data):
        if self.head:
            return
        if self.pre:
            self.out.append(data)
            return
        text = re.sub(r"\s+", " ", data)
        if not self.out or self.out[-1].endswith("\n"):
            text = text.lstrip()
        self.out.append(text)


def html_text(markup):
    parser = _Text()
    parser.feed(markup)
    parser.close()
    lines = [line.rstrip() for line in "".join(parser.out).splitlines()]
    return re.sub(r"\n{3,}", "\n\n", "\n".join(lines)).strip() + "\n"


def rust_std():
    """The building toolchain's version and its standard library inventory.
    Where cli/rust-toolchain.toml exists (not in the image's build context,
    whose base image is that toolchain), rustc must be its channel."""
    def rustc(*args):
        return subprocess.run(["rustc", *args], cwd=cli_dir(), check=True,
                              stdout=subprocess.PIPE, text=True).stdout.strip()
    version = rustc("-V")
    pin = os.path.join(cli_dir(), "rust-toolchain.toml")
    if os.path.exists(pin):
        with open(pin, encoding="utf-8") as f:
            channel = re.search(r'^channel\s*=\s*"([^"]+)"', f.read(), re.M)
        if channel is None or not version.startswith(f"rustc {channel.group(1)} "):
            sys.exit(f"{version} is not the toolchain cli/rust-toolchain.toml pins")
    path = os.path.join(rustc("--print", "sysroot"), "share", "doc", "rust", "COPYRIGHT-library.html")
    with open(path, encoding="utf-8") as f:
        return version, html_text(f.read())


def render(target, packages, std):
    """The notices, and what stops them from shipping."""
    out = [f"Third-party software in this build of the flare CLI ({target}).",
           "Generated by scripts/notices.py from cli/Cargo.lock.", ""]
    shown, problems, texts_of = {}, [], {}
    for pkg in packages:
        head = f"{pkg['name']} {pkg['version']} ({pkg['license'] or 'no licence field'})"
        out.append(f"== {head}")
        bodies = []
        for path in licence_files(pkg):
            try:
                with open(path, encoding="utf-8", errors="replace") as f:
                    bodies.append((path, f.read().strip() + "\n"))
            except OSError as err:
                problems.append(f"{head}: cannot read {path}: {err.strerror}")
        texts_of[pkg["id"]] = [flat(b) for _, b in bodies]
        named = licence_files(pkg)[0] if pkg.get("license_file") else None
        declared = next((b for p, b in bodies if p == named), "")
        branch, extra = choose(pkg, texts_of[pkg["id"]], declared)
        if branch is None:
            problems.append(f"{head}: nothing covers {', '.join(extra)}")
        for path, body in bodies:
            digest = hashlib.sha256(body.encode()).hexdigest()
            name = os.path.relpath(path, os.path.dirname(pkg["manifest_path"]))
            if digest in shown:
                out += [f"-- {name}: the same text as {shown[digest]}", ""]
            else:
                shown[digest] = f"{pkg['name']} {pkg['version']} {name}"
                out += [f"-- {name}", body]
        if branch is not None:
            out += extra + ([""] if extra else [])
    if not bundles_sqlcipher_notice(packages, texts_of):
        problems.append("sqlcipher-src: Zetetic's BSD notice for the bundled SQLCipher is missing")
    version, inventory = std
    out += [f"== The Rust standard library ({version})",
            "-- share/doc/rust/COPYRIGHT-library.html", inventory]
    return "\n".join(out), problems


def main(argv):
    if len(argv) != 2:
        sys.exit("usage: notices.py <target-triple> <out-file>")
    text, problems = render(argv[0], linked(metadata(argv[0])), rust_std())
    if problems:
        sys.exit("the notices are incomplete:\n  " + "\n  ".join(problems))
    with open(argv[1], "w", encoding="utf-8") as f:
        f.write(text)


if __name__ == "__main__":
    main(sys.argv[1:])
