# SPDX-License-Identifier: AGPL-3.0-only

import argparse
import copy
import sys
import xml.etree.ElementTree as ElementTree
from pathlib import Path

SVG_NAMESPACE = "http://www.w3.org/2000/svg"
SVG_TAG = f"{{{SVG_NAMESPACE}}}svg"
SYMBOL_TAG = f"{{{SVG_NAMESPACE}}}symbol"
METADATA_TAG = f"{{{SVG_NAMESPACE}}}metadata"
LUCIDE_VIEW_BOX = "0 0 24 24"


class SpriteError(Exception):
    pass


def read_icon_root(icon_path: Path) -> ElementTree.Element:
    root = ElementTree.parse(icon_path).getroot()
    if root.tag != SVG_TAG:
        raise SpriteError(f"{icon_path}: root element is {root.tag}, expected {SVG_TAG}")
    view_box = root.get("viewBox")
    if view_box != LUCIDE_VIEW_BOX:
        raise SpriteError(f"{icon_path}: viewBox is {view_box!r}, expected {LUCIDE_VIEW_BOX!r}")
    return root


def read_license(lucide_source: Path) -> str:
    with (lucide_source / "LICENSE").open(encoding="utf-8", newline="") as license_file:
        return license_file.read()


def build_sprite(icons_dir: Path, icon_names: list[str], license_text: str) -> ElementTree.Element:
    missing = [name for name in icon_names if not (icons_dir / f"{name}.svg").is_file()]
    if missing:
        raise SpriteError(f"Lucide icons not found in {icons_dir}: {', '.join(missing)}")

    sprite = ElementTree.Element(SVG_TAG, {"style": "display:none"})
    ElementTree.SubElement(sprite, METADATA_TAG).text = license_text
    for name in icon_names:
        icon_root = read_icon_root(icons_dir / f"{name}.svg")
        symbol = ElementTree.SubElement(
            sprite, SYMBOL_TAG, {"id": name, "viewBox": LUCIDE_VIEW_BOX}
        )
        symbol.extend(copy.deepcopy(shape) for shape in icon_root)
    ElementTree.indent(sprite)
    return sprite


def serialize_sprite(sprite: ElementTree.Element, license_text: str) -> str:
    ElementTree.register_namespace("", SVG_NAMESPACE)
    document = ElementTree.tostring(sprite, encoding="unicode") + "\n"
    if ElementTree.fromstring(document).findtext(METADATA_TAG) != license_text:
        raise SpriteError("Lucide LICENSE text does not survive XML serialization unchanged")
    return document


def main() -> int:
    parser = argparse.ArgumentParser(description="Build an SVG symbol sprite from Lucide icons")
    parser.add_argument("--lucide-source", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("icon_names", nargs="+")
    arguments = parser.parse_args()

    icon_names = sorted(set(arguments.icon_names))
    try:
        license_text = read_license(arguments.lucide_source)
        sprite = build_sprite(arguments.lucide_source / "icons", icon_names, license_text)
        document = serialize_sprite(sprite, license_text)
    except SpriteError as error:
        print(error, file=sys.stderr)
        return 1

    arguments.output.write_text(document, encoding="utf-8", newline="")
    return 0


if __name__ == "__main__":
    sys.exit(main())
