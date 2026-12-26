#!/usr/bin/env python3
"""Validate Kestrel Obsidian Vault integrity (JSON configs, Canvas, wikilinks, paths)."""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
VAULT = ROOT / "vault"
WIKILINK_RE = re.compile(r"\[\[([^\]|#]+)(?:#[^\]|]+)?(?:\|[^\]]+)?\]\]")
PATH_FM_RE = re.compile(r"^path:\s*(.+?)\s*$", re.MULTILINE)


def main() -> int:
    errors: list[str] = []

    if not VAULT.is_dir():
        print(f"ERROR: Vault directory missing: {VAULT}", file=sys.stderr)
        return 1

    # 1. Validate .obsidian JSON configs
    obsidian_dir = VAULT / ".obsidian"
    json_files = sorted(obsidian_dir.glob("*.json")) if obsidian_dir.is_dir() else []
    if not json_files:
        errors.append("Missing .obsidian/*.json configuration files")
    for jf in json_files:
        try:
            json.loads(jf.read_text(encoding="utf-8"))
        except Exception as exc:
            errors.append(f"Invalid JSON in {jf.relative_to(ROOT)}: {exc}")

    # 2. Index all markdown notes and canvas files
    all_md = sorted(VAULT.rglob("*.md"))
    all_canvas = sorted(VAULT.rglob("*.canvas"))

    known_targets: set[str] = set()
    rel_paths: set[str] = set()
    for p in all_md:
        rel = p.relative_to(VAULT).as_posix()
        rel_paths.add(rel)
        known_targets.add(p.stem)
        known_targets.add(rel)
        known_targets.add(rel[:-3])
    for p in all_canvas:
        rel = p.relative_to(VAULT).as_posix()
        rel_paths.add(rel)
        known_targets.add(p.name)
        known_targets.add(p.stem)
        known_targets.add(rel)

    # 3. Validate Canvas JSON + file references
    canvas_edges = 0
    for cf in all_canvas:
        try:
            data = json.loads(cf.read_text(encoding="utf-8"))
        except Exception as exc:
            errors.append(f"Invalid Canvas JSON in {cf.relative_to(ROOT)}: {exc}")
            continue
        nodes = data.get("nodes", [])
        edges = data.get("edges", [])
        canvas_edges += len(edges)
        node_ids = {n.get("id") for n in nodes}
        for n in nodes:
            if n.get("type") == "file":
                target = n.get("file", "")
                if not (VAULT / target).exists():
                    errors.append(
                        f"Broken Canvas file node in {cf.relative_to(ROOT)}: {target}"
                    )
        for e in edges:
            if e.get("fromNode") not in node_ids or e.get("toNode") not in node_ids:
                errors.append(
                    f"Broken Canvas edge in {cf.relative_to(ROOT)}: {e.get('id')}"
                )

    # 4. Validate all [[wikilinks]] and frontmatter `path:` entries
    total_links = 0
    incoming: dict[str, int] = {p.stem: 0 for p in all_md}
    for md in all_md:
        text = md.read_text(encoding="utf-8")
        # Strip fenced code blocks before checking wikilinks
        cleaned = re.sub(r"```.*?```", "", text, flags=re.DOTALL)
        # Also ignore inline code spans like `[[wikilink]]`
        cleaned = re.sub(r"`[^`]+`", "", cleaned)
        for m in WIKILINK_RE.finditer(cleaned):
            target = m.group(1).strip()
            total_links += 1
            if target not in known_targets:
                errors.append(
                    f"Broken wikilink [[{target}]] in {md.relative_to(ROOT)}"
                )
            else:
                stem = Path(target).stem
                if stem in incoming:
                    incoming[stem] += 1

        # Verify frontmatter `path:` exists in repo (skip templates)
        if "Templates/" not in md.relative_to(VAULT).as_posix():
            fm_match = re.match(r"^---\n(.*?)\n---", text, flags=re.DOTALL)
            if fm_match:
                pm = PATH_FM_RE.search(fm_match.group(1))
                if pm:
                    repo_rel = pm.group(1).strip().strip('"').strip("'")
                    if not (ROOT / repo_rel).exists():
                        errors.append(
                            f"Missing repo path '{repo_rel}' referenced in {md.relative_to(ROOT)}"
                        )

    # Check orphans (excluding MOC root & Templates)
    orphans = [
        p.relative_to(VAULT).as_posix()
        for p in all_md
        if incoming.get(p.stem, 0) == 0
        and p.stem != "MOC-Kestrel-Brain"
        and "Templates/" not in p.relative_to(VAULT).as_posix()
    ]
    for o in orphans:
        errors.append(f"Orphan note (0 incoming wikilinks): {o}")

    if errors:
        print("VAULT VERIFICATION FAILED:", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    print(
        f"VAULT OK: {len(all_md)} notes, {len(all_canvas)} canvas ({canvas_edges} edges), "
        f"{len(json_files)} .obsidian configs, {total_links} verified wikilinks, 0 broken, 0 orphans."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
