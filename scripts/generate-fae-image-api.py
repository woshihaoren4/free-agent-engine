#!/usr/bin/env python3
"""Export the stable Rustdoc public API to the fae-image crate reference."""

import json
import re
import subprocess
from dataclasses import dataclass, field
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import unquote, urlsplit


ROOT = Path(__file__).resolve().parents[1]
OUTPUT = ROOT / "crates/fae-image/API.md"
VOID = set("area base br col embed hr img input link meta param source track wbr".split())
ITEMS = {"constant", "enum", "fn", "macro", "static", "struct", "trait", "type", "union"}
MEMBERS = ("associatedconstant.", "associatedtype.", "method.", "structfield.", "tymethod.", "variant.")


@dataclass
class Node:
    tag: str
    attrs: dict = field(default_factory=dict)
    children: list = field(default_factory=list)

    def has_class(self, name):
        return name in self.attrs.get("class", "").split()

    def nodes(self):
        for child in self.children:
            if isinstance(child, Node):
                yield child

    def walk(self):
        yield self
        for child in self.nodes():
            yield from child.walk()

    def find(self, predicate):
        return next((node for node in self.walk() if predicate(node)), None)

    def text(self):
        return "".join(part.text() if isinstance(part, Node) else part for part in self.children)


class RustdocPage(HTMLParser):
    def __init__(self, html):
        super().__init__()
        self.main = None
        self.stack = []
        self.feed(html)
        self.close()

    def handle_starttag(self, tag, attrs):
        if not self.stack and tag != "main":
            return
        node = Node(tag, dict(attrs))
        if self.stack:
            self.stack[-1].children.append(node)
        else:
            self.main = node
        if tag not in VOID:
            self.stack.append(node)

    def handle_endtag(self, tag):
        for i in range(len(self.stack) - 1, -1, -1):
            if self.stack[i].tag == tag:
                del self.stack[i:]
                break

    def handle_data(self, data):
        if self.stack:
            self.stack[-1].children.append(data)


def fenced(code, language="rust"):
    runs = re.findall(r"`+", code)
    fence = "`" * max(3, max(map(len, runs), default=0) + 1)
    return f"{fence}{language}\n{code.strip()}\n{fence}"


def markdown(node):
    if isinstance(node, str):
        return node
    if node.tag == "button" or node.has_class("anchor") or node.has_class("tooltip"):
        return ""
    if node.tag == "pre":
        language = "rust" if node.has_class("rust") else "text"
        return "\n\n" + fenced(node.text(), language) + "\n\n"
    if node.tag in {"ul", "ol"}:
        items = [markdown(child).strip() for child in node.nodes() if child.tag == "li"]
        return "\n\n" + "\n".join(
            ("- " if node.tag == "ul" else f"{i}. ") + item.replace("\n", "\n  ")
            for i, item in enumerate(items, 1)
        ) + "\n\n"
    text = "".join(map(markdown, node.children))
    if node.tag == "p":
        return "\n\n" + " ".join(text.split()) + "\n\n"
    if node.tag == "code":
        return f"`` {text} ``" if "`" in text else f"`{text}`"
    if node.tag in {"em", "strong"}:
        mark = "*" if node.tag == "em" else "**"
        return f"{mark}{text}{mark}"
    if node.tag == "a":
        href = node.attrs.get("href", "")
        if urlsplit(href).scheme in {"http", "https"} and text.strip():
            return f"[{text}]({href})"
    if re.fullmatch(r"h[1-6]", node.tag):
        return f"\n\n**{text.strip()}**\n\n"
    return "\n" if node.tag == "br" else text


def public_items(page, directory):
    for table in page.walk():
        if table.tag != "dl" or not table.has_class("item-table") or table.has_class("reexports"):
            continue
        for entry in table.nodes():
            if entry.tag != "dt":
                continue
            for link in entry.nodes():
                if link.tag != "a":
                    continue
                kind = next((kind for kind in ITEMS | {"mod"} if link.has_class(kind)), None)
                if kind:
                    href = urlsplit(link.attrs["href"])
                    if not (href.scheme or href.netloc or href.fragment):
                        yield kind, (directory / unquote(href.path)).resolve(), link.text()


def member_docs(page):
    for parent in page.walk():
        children = list(parent.nodes())
        for i, child in enumerate(children):
            item = child
            if child.tag == "summary":
                item = child.find(lambda n: n.attrs.get("id", "").startswith(MEMBERS))
                if item is None:
                    continue
            item_id = item.attrs.get("id", "")
            if not item_id.startswith(MEMBERS) or item.has_class("trait-impl"):
                continue
            if i + 1 < len(children) and children[i + 1].has_class("docblock"):
                yield item_id, markdown(children[i + 1]).strip()


def render_api(doc_root):
    sections = [
        "# `fae-image` Rust API",
        "<!-- Generated from Rustdoc by scripts/generate-fae-image-api.py. Do not edit. -->",
        "Paths use the `fae_image` crate name. Public declarations, inherent methods "
        "and documented members come from Rustdoc. Blanket and derived trait implementations are omitted.",
    ]
    seen = set()
    count = 0

    def add(heading, path, name, kind):
        nonlocal count
        if path in seen or not path.is_relative_to(doc_root):
            return
        seen.add(path)
        page = RustdocPage(path.read_text(encoding="utf-8")).main
        if page is None:
            raise ValueError(f"Rustdoc main content missing: {path}")
        sections.append(f"{heading} `{name}`")
        signature = page.find(lambda node: node.has_class("item-decl"))
        if kind != "mod":
            if signature is None:
                raise ValueError(f"Rustdoc declaration missing: {path}")
            sections.append(fenced(signature.text()))
            count += 1
        doc = page.find(lambda node: node.has_class("top-doc"))
        if doc is not None:
            block = doc.find(lambda node: node.has_class("docblock"))
            if block is not None:
                sections.append(markdown(block).strip())

        if kind == "mod":
            reexports = page.find(lambda node: node.tag == "dl" and node.has_class("reexports"))
            if reexports is not None:
                declarations = [n.text().strip() for n in reexports.nodes() if n.tag == "dt"]
                if declarations:
                    sections.extend(("**Re-exports**", fenced("\n".join(declarations))))
            children = sorted(public_items(page, path.parent), key=lambda x: (x[0] == "mod", x[0] != "fn", x[2]))
            for child_kind, child_path, child_name in children:
                child_heading = "##" if child_kind == "mod" else "###"
                add(child_heading, child_path, f"{name}::{child_name}", child_kind)
            return

        if kind == "type":
            return
        docs = dict(member_docs(page))
        for node in page.walk():
            item_id = node.attrs.get("id", "")
            if node.has_class("trait-impl") or not item_id.startswith(MEMBERS):
                continue
            name_parts = item_id.split(".")[1:]
            if item_id.startswith("variant.") and len(name_parts) == 3 and name_parts[1] == "field":
                del name_parts[1]  # `variant.Variant.field.name` is a Rustdoc anchor.
            if item_id.startswith(("method.", "tymethod.", "associatedconstant.", "associatedtype.")):
                declaration = node.find(lambda child: child.has_class("code-header"))
                if declaration is None:
                    continue
                sections.extend((f"#### `{name}::{name_parts[0]}`", fenced(declaration.text())))
            elif item_id in docs:
                sections.append(f"**`{name}::{'.'.join(name_parts)}`**")
            else:
                continue
            if item_id in docs:
                sections.append(docs[item_id])

    add("##", doc_root / "index.html", "fae_image", "mod")
    if not count:
        raise ValueError("No public API declarations found in Rustdoc")
    return "\n\n".join(filter(None, sections)) + "\n"


def main():
    metadata = subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--format-version", "1", "--locked"], cwd=ROOT, text=True
    )
    target_dir = Path(json.loads(metadata)["target_directory"])
    subprocess.run(["cargo", "doc", "-p", "fae-image", "--no-deps", "--locked"], cwd=ROOT, check=True)
    document = render_api((target_dir / "doc/fae_image").resolve())
    OUTPUT.parent.mkdir(parents=True, exist_ok=True)
    OUTPUT.write_text(document, encoding="utf-8")
    print(f"Generated {OUTPUT.relative_to(ROOT)}")


if __name__ == "__main__":
    main()
