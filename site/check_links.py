#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Check local links, fragments, and resource loads in the built site.

The site is static, so every path can be resolved on disk. External anchors
(links a reader can follow) are allowed, but external resources (stylesheets,
scripts, images, fonts, frames) are rejected: the site must not make a network
request to render. CSS url() and @import targets are checked as well.

Python 3 standard library only. Run `python3 site/check_links.py --self-test`
to exercise the checker against the committed positive and negative fixtures.
"""

from __future__ import annotations

import argparse
import html.parser
import os
import re
import sys
import urllib.parse
from dataclasses import dataclass
from pathlib import Path

SCHEMES = {"http", "https", "mailto", "tel"}
HTML_SUFFIXES = {".html", ".htm"}
RESOURCE_TAGS = {
    "audio": ("src",),
    "embed": ("src",),
    "iframe": ("src",),
    "img": ("src", "srcset"),
    "link": ("href",),
    "object": ("data",),
    "script": ("src",),
    "source": ("src", "srcset"),
    "track": ("src",),
    "use": ("href", "xlink:href"),
    "video": ("src", "poster"),
}
CSS_URL = re.compile(r"url\(\s*(['\"]?)(.*?)\1\s*\)", re.IGNORECASE)
CSS_IMPORT = re.compile(
    r"@import\s+(?:url\(\s*)?(['\"])(?P<quoted>.*?)\1\s*\)?", re.IGNORECASE
)


@dataclass(frozen=True)
class Ref:
    kind: str  # "anchor" or "resource"
    value: str
    tag: str


class Collector(html.parser.HTMLParser):
    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.refs: list[Ref] = []
        self.ids: set[str] = set()

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        values = {key.lower(): value or "" for key, value in attrs}
        for name in ("id",):
            if values.get(name):
                self.ids.add(values[name])
        if tag == "a" and values.get("name"):
            self.ids.add(values["name"])
        if tag in ("a", "area"):
            href = values.get("href", "")
            if href:
                self.refs.append(Ref("anchor", href, tag))
        for attr in RESOURCE_TAGS.get(tag, ()):
            value = values.get(attr, "")
            if not value:
                continue
            if attr == "srcset":
                for candidate in value.split(","):
                    url = candidate.strip().split()
                    if url:
                        self.refs.append(Ref("resource", url[0], tag))
            else:
                self.refs.append(Ref("resource", value, tag))


def read_html(path: Path, cache: dict[Path, Collector]) -> Collector:
    if path not in cache:
        parser = Collector()
        parser.feed(path.read_text(encoding="utf-8", errors="replace"))
        parser.close()
        cache[path] = parser
    return cache[path]


def split_url(value: str) -> urllib.parse.SplitResult:
    return urllib.parse.urlsplit(value)


def is_external(parsed: urllib.parse.SplitResult) -> bool:
    return bool(parsed.scheme or parsed.netloc)


def resolve_local(root: Path, source: Path, raw_path: str) -> Path | None:
    if not raw_path:
        return source
    if raw_path.startswith("/"):
        candidate = root / raw_path.lstrip("/")
    else:
        candidate = source.parent / raw_path
    normalized = Path(os.path.normpath(candidate))
    try:
        resolved = normalized.resolve()
    except OSError:
        return None
    root_resolved = root.resolve()
    if resolved != root_resolved and root_resolved not in resolved.parents:
        return None
    return resolved


def link_target(root: Path, source: Path, raw_path: str) -> Path | None:
    target = resolve_local(root, source, raw_path)
    if target is None:
        return None
    if target.is_dir():
        index = target / "index.html"
        return index if index.is_file() else None
    if target.is_file():
        return target
    # A clean URL without a suffix may still be a generated HTML page.
    if not target.suffix:
        html_target = target.with_suffix(".html")
        if html_target.is_file():
            return html_target
    return None


def check_html(root: Path, page: Path, cache: dict[Path, Collector]) -> list[str]:
    errors: list[str] = []
    parser = read_html(page, cache)
    relative = page.relative_to(root).as_posix()
    for ref in parser.refs:
        value = ref.value.strip()
        if not value:
            continue
        parsed = split_url(value)
        if is_external(parsed):
            if ref.kind == "resource":
                errors.append(
                    f"{relative}: external resource is not allowed: {value} ({ref.tag})"
                )
            elif parsed.scheme and parsed.scheme.lower() not in SCHEMES:
                errors.append(
                    f"{relative}: unsupported link scheme: {value} ({ref.tag})"
                )
            continue
        if parsed.scheme and parsed.scheme.lower() not in SCHEMES:
            errors.append(f"{relative}: unsupported scheme: {value} ({ref.tag})")
            continue
        raw_path = urllib.parse.unquote(parsed.path)
        target = link_target(root, page, raw_path)
        if target is None:
            errors.append(f"{relative}: missing local target: {value}")
            continue
        if parsed.fragment and target.suffix.lower() in HTML_SUFFIXES:
            fragment = urllib.parse.unquote(parsed.fragment)
            target_ids = read_html(target, cache).ids
            if fragment not in target_ids:
                errors.append(
                    f"{relative}: missing fragment #{fragment} in "
                    f"{target.relative_to(root).as_posix()}"
                )
    return errors


def check_css(root: Path, css: Path) -> list[str]:
    errors: list[str] = []
    relative = css.relative_to(root).as_posix()
    text = css.read_text(encoding="utf-8", errors="replace")
    refs = [match.group(2).strip() for match in CSS_URL.finditer(text)]
    refs.extend(match.group("quoted").strip() for match in CSS_IMPORT.finditer(text))
    for value in refs:
        if not value or value.startswith(("#", "data:")):
            continue
        parsed = split_url(value)
        if is_external(parsed):
            errors.append(f"{relative}: external CSS resource is not allowed: {value}")
            continue
        if parsed.scheme and parsed.scheme.lower() not in SCHEMES:
            errors.append(f"{relative}: unsupported CSS scheme: {value}")
            continue
        target = link_target(root, css, urllib.parse.unquote(parsed.path))
        if target is None:
            errors.append(f"{relative}: missing CSS target: {value}")
    return errors


def check_site(root: Path) -> tuple[int, int, list[str]]:
    if not root.is_dir():
        return 0, 0, [f"site root is not a directory: {root}"]
    cache: dict[Path, Collector] = {}
    pages = sorted(root.rglob("*.html"))
    styles = sorted(root.rglob("*.css"))
    errors: list[str] = []
    count = 0
    for page in pages:
        count += len(read_html(page, cache).refs)
        errors.extend(check_html(root, page, cache))
    for css in styles:
        errors.extend(check_css(root, css))
    return len(pages), count, errors


def run_self_test() -> int:
    fixtures = Path(__file__).resolve().parent / "tests" / "links"
    failures: list[str] = []

    good_pages, good_links, good_errors = check_site(fixtures / "good")
    if good_errors:
        failures.append("positive fixture reported errors: " + "; ".join(good_errors))
    if good_pages != 3 or good_links < 3:
        failures.append(
            f"positive fixture was not fully inspected: {good_pages} pages, "
            f"{good_links} HTML refs"
        )

    bad_pages, bad_links, bad_errors = check_site(fixtures / "bad")
    if bad_pages != 2 or bad_links < 3:
        failures.append(
            f"negative fixture was not fully inspected: {bad_pages} pages, "
            f"{bad_links} HTML refs"
        )
    joined = "\n".join(bad_errors)
    for expected in ("missing.html", "missing fragment #absent", "external resource"):
        if expected not in joined:
            failures.append(f"negative fixture did not report {expected!r}")

    if failures:
        print("link checker self-test: FAIL", file=sys.stderr)
        for failure in failures:
            print(f"  {failure}", file=sys.stderr)
        return 1
    print(
        "link checker self-test: ok "
        f"(positive {good_pages} pages, negative {bad_pages} pages, "
        f"{len(bad_errors)} expected failures)"
    )
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", nargs="?", help="built site directory to check")
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="check the committed positive and negative fixtures",
    )
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test()
    if not args.root:
        parser.error("ROOT is required unless --self-test is used")

    root = Path(args.root).resolve()
    pages, links, errors = check_site(root)
    if errors:
        print(f"link check: FAIL ({len(errors)} error(s))", file=sys.stderr)
        for error in errors:
            print(f"  {error}", file=sys.stderr)
        return 1
    print(
        f"link check: ok ({pages} HTML pages, {links} HTML references, "
        f"{len(list(root.rglob('*.css')))} CSS files)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
