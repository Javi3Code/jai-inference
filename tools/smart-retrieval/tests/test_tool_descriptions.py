import re
import pathlib
import pytest

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
PI_INDEX_PATH = REPO_ROOT / "pi/smart-retrieval/index.ts"
MCP_PATH = REPO_ROOT / "tools/smart_retrieval_mcp.py"

def get_ts_tool_info(path: pathlib.Path):
    content = path.read_text()
    
    def extract_constant(const_name: str) -> str:
        match = re.search(rf'{const_name}\s*=\s*"([^"]+)"', content)
        if not match:
            raise ValueError(f"Could not find constant {const_name} in TS")
        return match.group(1)

    return {
        "smart_search": {
            "description": extract_constant("SMART_SEARCH_DESCRIPTION"),
            "promptSnippet": extract_constant("SMART_SEARCH_PROMPT_SNIPPET")
        },
        "find_related": {
            "description": extract_constant("FIND_RELATED_DESCRIPTION"),
            "promptSnippet": extract_constant("FIND_RELATED_PROMPT_SNIPPET")
        }
    }

def get_python_tool_info(path: pathlib.Path):
    content = path.read_text()
    
    def extract_constant(const_name: str) -> str:
        match = re.search(rf'{const_name}\s*=\s*"([^"]+)"', content)
        if not match:
            raise ValueError(f"Could not find constant {const_name} in Python")
        return match.group(1)

    return {
        "smart_search": {
            "description": extract_constant("SMART_SEARCH_DESCRIPTION")
        },
        "find_related": {
            "description": extract_constant("FIND_RELATED_DESCRIPTION")
        }
    }

def test_tool_descriptions():
    ts_info = get_ts_tool_info(PI_INDEX_PATH)
    py_info = get_python_tool_info(MCP_PATH)

    # (a) native smart_search description == MCP smart_search description
    assert ts_info["smart_search"]["description"] == py_info["smart_search"]["description"], \
        f"smart_search mismatch\nTS: {ts_info['smart_search']['description']}\nPY: {py_info['smart_search']['description']}"

    # (b) same for find_related
    assert ts_info["find_related"]["description"] == py_info["find_related"]["description"], \
        f"find_related mismatch\nTS: {ts_info['find_related']['description']}\nPY: {py_info['find_related']['description']}"

    # (c) each description contains its trigger markers
    # smart_search: "after mem_search", "3+ chars", "max 8", "no stemming",
    # and the Engram-pool note must stay conditional, never absolute
    ss_desc = ts_info["smart_search"]["description"]
    assert "after mem_search" in ss_desc
    assert "3+ chars" in ss_desc
    assert "max 8" in ss_desc
    assert "no stemming" in ss_desc
    assert "Omit keyword_results to let it read Engram's candidate pool read-only" in ss_desc
    assert "unless that is disabled in settings" in ss_desc

    # find_related: "nothing to compare against", "no semantic provider",
    # "no candidates", "a failed Engram read or provider call", and the
    # "not proof" caveat
    fr_desc = ts_info["find_related"]["description"]
    assert "With a semantic provider available" in fr_desc
    assert "nothing to compare against" in fr_desc
    assert "no semantic provider" in fr_desc
    assert "no candidates" in fr_desc
    assert "a failed Engram read or provider call" in fr_desc
    assert "not proof that nothing related exists" in fr_desc

    # (d) both promptSnippets carry their trigger words
    # smart_search: "when keyword search is too broad"
    # find_related: "after reading" and "before saving"
    assert "when keyword search is too broad" in ts_info["smart_search"]["promptSnippet"]
    assert "after reading" in ts_info["find_related"]["promptSnippet"]
    assert "before saving" in ts_info["find_related"]["promptSnippet"]

if __name__ == "__main__":
    pytest.main([__file__])
