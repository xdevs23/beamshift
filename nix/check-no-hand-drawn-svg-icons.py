# SPDX-License-Identifier: AGPL-3.0-only

import argparse
import enum
import re
import sys
from dataclasses import dataclass
from pathlib import Path

ICONS_MODULE = Path("web/src/icons.rs")
NOT_A_GENERIC_ARGUMENT = r"(?<![\w:])"
ELEMENT_END = r"(?=[\s/>]|$)"
DRAWING_ELEMENT = re.compile(
    rf"{NOT_A_GENERIC_ARGUMENT}<(path|rect|circle|ellipse|line|polyline|polygon){ELEMENT_END}",
    re.I | re.M,
)
SVG_DATA_URI = re.compile(r"data:image/svg", re.I)
SVG_ELEMENT = re.compile(rf"{NOT_A_GENERIC_ARGUMENT}<svg{ELEMENT_END}", re.I | re.M)
SPRITE_HREF = r"/assets/lucide-sprite\.svg#"
SPRITE_ONLY_SVG = re.compile(
    rf"<svg{ELEMENT_END}[^<>]*>\s*"
    rf'<use\s+href=(?:"{SPRITE_HREF}[a-z0-9-]+"|format!\("{SPRITE_HREF}\{{name\}}"\))\s*/>'
    r"\s*</svg>",
    re.I,
)


class ViolationKind(enum.Enum):
    SVG_FILE = "SVG file committed to the source tree"
    SVG_DATA_URI = "inline SVG data URI"
    DRAWING_ELEMENT = "hand-drawn SVG shape element"
    SVG_OUTSIDE_ICONS_MODULE = f"<svg> outside crates/{ICONS_MODULE}"
    SVG_WITHOUT_SPRITE = "icon <svg> holding anything besides one <use> of the Lucide sprite"
    ICONS_MODULE_MISSING = "icon module not found"


@dataclass(frozen=True)
class Violation:
    kind: ViolationKind
    path: Path
    line: int


def line_of(text: str, offset: int) -> int:
    return text.count("\n", 0, offset) + 1


def find_pattern(
    pattern: re.Pattern[str], kind: ViolationKind, path: Path, text: str
) -> list[Violation]:
    return [Violation(kind, path, line_of(text, match.start())) for match in pattern.finditer(text)]


def find_svgs_without_sprite(path: Path, text: str) -> list[Violation]:
    return [
        Violation(ViolationKind.SVG_WITHOUT_SPRITE, path, line_of(text, match.start()))
        for match in SVG_ELEMENT.finditer(text)
        if not SPRITE_ONLY_SVG.match(text, match.start())
    ]


def check_file(crates_dir: Path, path: Path) -> list[Violation]:
    relative = path.relative_to(crates_dir)
    if path.suffix.lower() == ".svg":
        return [Violation(ViolationKind.SVG_FILE, relative, 1)]
    text = path.read_bytes().decode("utf-8", errors="replace")
    violations = find_pattern(SVG_DATA_URI, ViolationKind.SVG_DATA_URI, relative, text)
    violations += find_pattern(DRAWING_ELEMENT, ViolationKind.DRAWING_ELEMENT, relative, text)
    if relative == ICONS_MODULE:
        violations += find_svgs_without_sprite(relative, text)
    else:
        violations += find_pattern(
            SVG_ELEMENT, ViolationKind.SVG_OUTSIDE_ICONS_MODULE, relative, text
        )
    return violations


def check_crates(crates_dir: Path) -> list[Violation]:
    violations = []
    if not (crates_dir / ICONS_MODULE).is_file():
        violations.append(Violation(ViolationKind.ICONS_MODULE_MISSING, ICONS_MODULE, 1))
    for path in sorted(crates_dir.rglob("*")):
        if path.is_file():
            violations += check_file(crates_dir, path)
    return violations


def main() -> int:
    parser = argparse.ArgumentParser(description="Reject hand-drawn SVG icons in the crates tree")
    parser.add_argument("crates_dir", type=Path)
    violations = check_crates(parser.parse_args().crates_dir)
    for violation in violations:
        print(f"crates/{violation.path}:{violation.line}: {violation.kind.value}", file=sys.stderr)
    if violations:
        print(
            "Icons must come from the official Lucide sprite generated at build time.",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
