"""
Guard for the canonical agent skills in the versioned repository tree: every
skills/<name>/ directory must be a self-contained, installable unit — the
installer copies it into .agents/skills/ verbatim, so whatever the canonical
copy carries is what the agent will load after install.

Deliberately independent of .agents/: that directory is machine-local agent
state this repository deliberately does not track, so the test exercises only
the versioned canonical tree. Pure file reading; no network.
"""

import os
import pathlib
import re

import pytest

REPO = pathlib.Path(__file__).resolve().parent.parent
SKILLS_DIR = REPO / "skills"


def _frontmatter(skill_md: str) -> dict:
    """Parse the leading --- delimited YAML block. No yaml dep: the contract
    only needs two simple top-level scalar/multiline-quoted fields."""
    assert skill_md.startswith("---\n"), "SKILL.md must open with a frontmatter block"
    end = skill_md.find("\n---\n", 4)
    assert end != -1, "SKILL.md frontmatter block must be closed by a --- line"
    block = skill_md[4:end]
    fields = {}
    # Top-level lines only: a field starts at a non-space/non-tab character, so
    # nested mappings (e.g. `metadata:` with indented children) do not match.
    for line in block.splitlines():
        if not line or line[0] in " \t\n#":
            continue
        match = re.match(r"([\w-]+):\s*(.+)$", line)
        if match:
            fields.setdefault(match.group(1), match.group(2).strip())
    return fields


@pytest.mark.skipif(
    not SKILLS_DIR.is_dir(), reason="skills/ was removed from the repository"
)
def test_every_canonical_skill_has_a_valid_frontmatter():
    skill_files = sorted(SKILLS_DIR.glob("*/SKILL.md"))
    assert skill_files, "the repository must ship at least one canonical skill"
    for skill_md in skill_files:
        text = skill_md.read_text(encoding="utf-8")
        fields = _frontmatter(text)
        name = fields.get("name", "").strip().strip('"')
        description = fields.get("description", "").strip().strip('"')
        assert name, f"{skill_md}: frontmatter 'name' is missing or empty"
        assert description, f"{skill_md}: frontmatter 'description' is missing or empty"
        assert name == skill_md.parent.name, (
            f"{skill_md}: frontmatter name {name!r} does not match its directory"
        )


@pytest.mark.skipif(
    not SKILLS_DIR.is_dir(), reason="skills/ was removed from the repository"
)
def test_every_referenced_doc_exists_in_the_canonical_tree():
    """Each references/*.md named by a SKILL.md must exist beside it — install.sh
    copies the tree verbatim, so a dangling reference is a dangling reference
    after install too."""
    for skill_md in sorted(SKILLS_DIR.glob("*/SKILL.md")):
        text = skill_md.read_text(encoding="utf-8")
        mentioned = re.findall(r"references/[\w./-]+\.md", text)
        files_on_disk = {str(p.relative_to(skill_md.parent)) for p in skill_md.parent.glob("references/*.md")}
        assert mentioned, f"{skill_md}: the skill ships references/ but mentions none"
        for rel in mentioned:
            assert (skill_md.parent / rel).is_file(), (
                f"{skill_md}: referenced {rel} does not exist in the canonical tree"
            )
        dangling = files_on_disk - set(mentioned)
        assert not dangling, (
            f"{skill_md}: files in references/ never mentioned by the skill: {sorted(dangling)}"
        )


if __name__ == "__main__":
    pytest.main([__file__])
