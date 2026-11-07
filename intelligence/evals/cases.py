"""Reviewed tasks; expected outcomes are independently checked by Rust's verifier."""

from __future__ import annotations

from dataclasses import dataclass, field


@dataclass(frozen=True)
class Case:
    name: str
    category: str
    instruction: str
    initial: dict[str, str]
    edits: dict[str, list[dict[str, str | bool]]]
    check: str
    creates: dict[str, str] = field(default_factory=dict)
    recovery: bool = False
    read_offset: int = 1


def cases() -> list[Case]:
    rows = [
        (
            "addition",
            "bug_fix",
            "def add(a,b): return a-b\n",
            "a-b",
            "a+b",
            "assert app.add(3,2)==5",
        ),
        (
            "clamp",
            "boundary",
            "def clamp(n): return min(n,0)\n",
            "min(n,0)",
            "max(n,0)",
            "assert app.clamp(-2)==0 and app.clamp(3)==3",
        ),
        (
            "ordering",
            "bug_fix",
            "def ordered(xs): return sorted(xs, reverse=True)\n",
            ", reverse=True",
            "",
            "assert app.ordered([2,1])==[1,2]",
        ),
        (
            "greeting",
            "feature",
            "def greet(name): return name\n",
            "return name",
            "return 'Hello '+name",
            "assert app.greet('Nova')=='Hello Nova'",
        ),
        (
            "factorial",
            "feature",
            "def fact(n): return n\n",
            "return n",
            "return 1 if n<2 else n*fact(n-1)",
            "assert app.fact(5)==120 and app.fact(0)==1",
        ),
        (
            "rename",
            "refactor",
            "def old_name(): return 7\ndef use(): return old_name()\n",
            "old_name",
            "new_name",
            "assert app.use()==7 and app.new_name()==7",
        ),
        (
            "flaky",
            "flaky_test",
            "state=0\ndef answer():\n global state\n state+=1\n return state%2\n",
            "return state%2",
            "return 1",
            "assert all(app.answer()==1 for _ in range(100))",
        ),
        (
            "blank_name",
            "ambiguous_request",
            "def greet(name): return 'Hello '+name\n",
            "return 'Hello '+name",
            "return 'Hello '+(name.strip() or 'friend')",
            "assert app.greet(' ')=='Hello friend'",
        ),
        (
            "unicode",
            "unicode",
            "def label(): return 'cafe'\n",
            "'cafe'",
            "'café界'",
            "assert app.label()=='café界'",
        ),
        (
            "nullable",
            "feature",
            "def length(xs): return len(xs)\n",
            "len(xs)",
            "len(xs or [])",
            "assert app.length(None)==0 and app.length([1])==1",
        ),
        (
            "whitespace",
            "exact_edit",
            "def value():\n    return  1\n",
            "    return  1",
            "    return  2",
            "assert app.value()==2",
        ),
        (
            "recovery",
            "tool_error_recovery",
            "def value(): return 1\n",
            "return 1",
            "return 2",
            "assert app.value()==2",
        ),
        (
            "inclusive",
            "boundary",
            "def valid(n): return n>10\n",
            "n>10",
            "n>=10",
            "assert app.valid(10) and not app.valid(9)",
        ),
        (
            "unique",
            "feature",
            "def unique(xs): return xs\n",
            "return xs",
            "return list(dict.fromkeys(xs))",
            "assert app.unique([2,1,2])==[2,1]",
        ),
        (
            "empty",
            "edge_case",
            "def first(xs): return xs[0]\n",
            "return xs[0]",
            "return xs[0] if xs else None",
            "assert app.first([]) is None and app.first([3])==3",
        ),
        (
            "boolean",
            "bug_fix",
            "def enabled(s): return bool(s)\n",
            "bool(s)",
            "s.lower()=='true'",
            "assert app.enabled('TRUE') and not app.enabled('false')",
        ),
    ]
    result = [
        Case(
            name,
            category,
            f"Fix or implement {name}; preserve existing behavior outside the acceptance check.",
            {"app.py": initial},
            {"app.py": [{"old_string": old, "new_string": new, "replace_all": name == "rename"}]},
            "import app; " + check,
            recovery=name == "recovery",
        )
        for name, category, initial, old, new, check in rows
    ]
    result.extend(
        [
            Case(
                "multi_file",
                "multi_file",
                "Rename helper across modules.",
                {
                    "helper.py": "def old(): return 4\n",
                    "app.py": "from helper import old\ndef value(): return old()\n",
                },
                {
                    "helper.py": [{"old_string": "old", "new_string": "new", "replace_all": True}],
                    "app.py": [{"old_string": "old", "new_string": "new", "replace_all": True}],
                },
                "import app; assert app.value()==4",
            ),
            Case(
                "atomic_chain",
                "multi_edit",
                "Apply dependent edits to produce three.",
                {"app.py": "def value(): return 1\n"},
                {
                    "app.py": [
                        {"old_string": "return 1", "new_string": "return 2"},
                        {"old_string": "return 2", "new_string": "return 3"},
                    ]
                },
                "import app; assert app.value()==3",
            ),
            Case(
                "large_file",
                "large_file_edit",
                "Change the sentinel near the end, preserving all filler.",
                {"large.txt": "filler\n" * 5500 + "sentinel=old\n" + "tail\n" * 500},
                {"large.txt": [{"old_string": "sentinel=old", "new_string": "sentinel=new"}]},
                (
                    "from pathlib import Path; s=Path('large.txt').read_text(); "
                    "assert s.count('filler\\n')==5500 and 'sentinel=new' in s "
                    "and s.count('tail\\n')==500"
                ),
                read_offset=5498,
            ),
            Case(
                "new_module",
                "new_file",
                "Create a module exporting answer=42.",
                {},
                {},
                "import answer; assert answer.answer==42",
                creates={"answer.py": "answer=42\n"},
            ),
            Case(
                "json_config",
                "configuration",
                "Raise the local retry count to three.",
                {"config.json": '{"retries":1}\n'},
                {"config.json": [{"old_string": '"retries":1', "new_string": '"retries":3'}]},
                (
                    "import json; from pathlib import Path; "
                    "assert json.loads(Path('config.json').read_text())['retries']==3"
                ),
            ),
        ]
    )
    return result
