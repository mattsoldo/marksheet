#!/usr/bin/env python3
"""Generate or verify the complete independent Marksheet projection corpus."""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

from marksheet_projection import dump_projection, project_bytes


ROOT = Path(__file__).resolve().parents[2]
OUTPUT = ROOT / "tests" / "conformance" / "projections"
MANIFEST = OUTPUT / "manifest.json"
# Keep this list narrow and explicit: it is the public parity contract between
# the independently implemented Python consumer and the Rust reference test.
CORPUS_ROOTS = (
    "tests/conformance/valid",
    "tests/conformance/invalid",
    "tests/roundtrip",
    "tests/extensions",
    "tests/conversion/sources",
)
MANIFEST_SCHEMA = "marksheet.conformance-projection-manifest@1"
# The independent structural parser deliberately uses an empty, host-owned
# registry. This makes MS3101/MS3102/MS3103 availability deterministic without
# smuggling extension implementation behavior into the projection corpus.
AVAILABLE_EXTENSIONS: tuple[str, ...] = ()
SOURCE_SUFFIXES = (".ms", ".csv")


def discover_sources() -> list[Path]:
    """Discover every Marksheet source in the declared parity roots."""

    sources: list[Path] = []
    for relative_root in CORPUS_ROOTS:
        root = ROOT / relative_root
        if not root.is_dir():
            raise ValueError(f"missing corpus root: {relative_root}")
        sources.extend(
            path
            for suffix in SOURCE_SUFFIXES
            for path in root.rglob(f"*{suffix}")
            if path.is_file()
        )
    sources.sort(key=lambda path: path.relative_to(ROOT).as_posix())
    return sources


def _stem_collisions(sources: list[Path]) -> dict[str, list[Path]]:
    collisions: dict[str, list[Path]] = {}
    for source in sources:
        collisions.setdefault(source.stem, []).append(source)
    return collisions


def _projection_names(sources: list[Path]) -> dict[Path, str]:
    """Return direct-child JSON names without losing a colliding extension."""

    names: dict[Path, str] = {}
    for stem, group in _stem_collisions(sources).items():
        if len(group) == 1:
            names[group[0]] = f"{stem}.json"
            continue
        candidates = {source: f"{stem}{source.suffix}.json" for source in group}
        if len(set(candidates.values())) == len(candidates):
            names.update(candidates)
            continue
        # Same-stem, same-extension sources in different corpus directories
        # are unusual but remain valid. Include their root-relative path after
        # the extension rather than rejecting an otherwise useful fixture.
        for source in group:
            relative = source.relative_to(ROOT).as_posix().replace("/", "__")
            names[source] = f"{relative}.json"
    return names


def projection_name(source: Path, sources: list[Path] | None = None) -> str:
    """Return the deterministic checked projection filename for one source."""

    corpus = discover_sources() if sources is None else sources
    return _projection_names(corpus)[source]


def fixture_id(source: Path, sources: list[Path]) -> str:
    """Keep legacy IDs until an extension pair requires disambiguation."""

    relative = source.relative_to(ROOT)
    if len(_stem_collisions(sources)[source.stem]) == 1:
        return relative.with_suffix("").as_posix()
    return relative.as_posix()


def manifest_text(sources: list[Path]) -> str:
    payload = {
        "schema": MANIFEST_SCHEMA,
        "available_extensions": list(AVAILABLE_EXTENSIONS),
        "fixtures": [
            {
                "id": fixture_id(source, sources),
                "source": source.relative_to(ROOT).as_posix(),
                "projection": projection_name(source, sources),
            }
            for source in sources
        ],
    }
    return json.dumps(payload, ensure_ascii=False, indent=2, sort_keys=True) + "\n"


def expected_outputs() -> dict[Path, str]:
    sources = discover_sources()
    outputs = {
        OUTPUT
        / projection_name(source, sources): dump_projection(project_bytes(source.read_bytes(), AVAILABLE_EXTENSIONS))
        for source in sources
    }
    outputs[MANIFEST] = manifest_text(sources)
    return outputs


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="fail when checked-in output is stale or incomplete")
    args = parser.parse_args(argv)
    try:
        expected = expected_outputs()
    except ValueError as error:
        print(f"invalid projection corpus: {error}", file=sys.stderr)
        return 1
    OUTPUT.mkdir(parents=True, exist_ok=True)
    if not args.check:
        for target, text in expected.items():
            target.write_text(text, encoding="utf-8", newline="\n")
        return 0

    actual = set(OUTPUT.glob("*.json"))
    expected_paths = set(expected)
    stale = [
        target
        for target in sorted(expected_paths, key=lambda path: path.name)
        if not target.is_file() or target.read_text(encoding="utf-8") != expected[target]
    ]
    unexpected = sorted(actual - expected_paths, key=lambda path: path.name)
    for target in stale:
        print(f"stale projection: {target.relative_to(ROOT)}", file=sys.stderr)
    for target in unexpected:
        print(f"unexpected projection: {target.relative_to(ROOT)}", file=sys.stderr)
    return int(bool(stale or unexpected))


if __name__ == "__main__":
    raise SystemExit(main())
