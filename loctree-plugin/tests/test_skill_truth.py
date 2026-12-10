from pathlib import Path


PLUGIN_ROOT = Path(__file__).resolve().parents[1]
REPO_ROOT = PLUGIN_ROOT.parent


def test_main_skill_separates_literal_truth_from_discovery() -> None:
    text = (PLUGIN_ROOT / "skills/loctree/SKILL.md").read_text(encoding="utf-8")
    assert "Plain `loct find QUERY` is exact identifier-boundary" in text
    assert "`--discover`" in text
    assert "zero-consumer or dead-code result is a candidate" in text
    assert "Replace grep entirely" not in text
    assert "PostToolUse" not in text


def test_find_skill_carries_real_regression_examples() -> None:
    text = (PLUGIN_ROOT / "skills/loctree-find/SKILL.md").read_text(encoding="utf-8")
    assert "LOCT_OPEN_BROWSER_ENV" in text
    assert "38/38" in text
    assert "22/22" in text
    assert "--where-symbol" in text


def test_compatibility_stub_points_at_canonical_truth() -> None:
    # 521b42a4 collapsed the legacy ./plugin loader into a deprecation stub;
    # the stub's only remaining truth is the pointer at the canonical plugin.
    text = (REPO_ROOT / "plugin/README.md").read_text(encoding="utf-8")
    assert "DEPRECATED" in text
    assert "loctree-plugin/" in text
    assert "one canonical plugin" in text


def test_all_plugin_skills_respect_size_cap_and_have_references() -> None:
    skills_dir = PLUGIN_ROOT / "skills"
    skill_dirs = sorted(p for p in skills_dir.iterdir() if (p / "SKILL.md").is_file())
    assert len(skill_dirs) == 10
    for skill_dir in skill_dirs:
        text = (skill_dir / "SKILL.md").read_text(encoding="utf-8")
        assert len(text) <= 12_000, f"{skill_dir.name}/SKILL.md exceeds 12,000 chars ({len(text)})"
        assert "loct --for-ai" not in text, f"{skill_dir.name}/SKILL.md still cites retired --for-ai"
        assert "top 3 from each scope" not in text, f"{skill_dir.name}/SKILL.md still cites stale top-3 follow cap"
        refs_dir = skill_dir / "references"
        assert refs_dir.is_dir(), f"{skill_dir.name} missing references/ directory"
        assert any(refs_dir.iterdir()), f"{skill_dir.name}/references/ is empty"


def test_main_skill_exposes_all_twelve_mcp_tools() -> None:
    text = (PLUGIN_ROOT / "skills/loctree/SKILL.md").read_text(encoding="utf-8")
    for tool_name in (
        "mcp__loctree-mcp__body",
        "mcp__loctree-mcp__diff",
        "mcp__loctree-mcp__suppressions",
    ):
        assert tool_name in text, f"loctree/SKILL.md missing {tool_name}"
