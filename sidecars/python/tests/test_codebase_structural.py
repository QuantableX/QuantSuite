"""Structural symbol extraction on deeply nested sources (no recursion limit)."""
import os
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "codebase_index"))
import cli
import db
from db import open_db
import structural
import utils
from structural import extract_symbols, extract_symbols_treesitter


def else_if_chain(branches: int) -> str:
    """A settings setter like the src\\Settings.cpp that failed to index."""
    lines = ["#include <string>", "", "void Settings::set(const std::string& key, int v) {"]
    lines.append('  if (key == "k0") a0 = v;')
    lines += [f'  else if (key == "k{i}") a{i} = v;' for i in range(1, branches)]
    lines.append("}")
    return "\n".join(lines) + "\n"


def stream_chain(operands: int) -> str:
    chain = " << ".join(f'"v{i}"' for i in range(operands))
    return f"void Settings::save(std::ostream& out) {{\n  out << {chain};\n}}\n"


def tree_depth(content: str, language: str) -> int:
    tree = structural._get_parser(language).parse(content.encode("utf-8"))
    deepest, stack = 0, [(tree.root_node, 0)]
    while stack:
        node, depth = stack.pop()
        deepest = max(deepest, depth)
        stack.extend((child, depth + 1) for child in node.children)
    return deepest


@unittest.skipIf(structural._get_parser("cpp") is None, "tree-sitter-cpp is not installed")
class DeepTreeTests(unittest.TestCase):
    def assert_function(self, symbols, prefix):
        functions = [s for s in symbols if s["type"] == "function"]
        self.assertEqual(len(functions), 1, symbols)
        self.assertTrue(functions[0]["content"].startswith(prefix), functions[0]["content"][:80])

    def test_long_else_if_chain_keeps_its_function(self):
        content = else_if_chain(5000)
        self.assertGreater(tree_depth(content, "cpp"), sys.getrecursionlimit())
        symbols = extract_symbols_treesitter(content, "cpp")
        self.assertEqual([s["type"] for s in symbols], ["import", "function"])
        self.assert_function(symbols, "void Settings::set(")

    def test_long_stream_chain_keeps_its_function(self):
        content = stream_chain(5000)
        self.assertGreater(tree_depth(content, "cpp"), sys.getrecursionlimit())
        self.assert_function(extract_symbols_treesitter(content, "cpp"), "void Settings::save(")

    def test_only_top_level_symbols_in_source_order(self):
        content = (
            "import os\n\n"
            "class Store:\n"
            "    def load(self):\n"
            "        return os.getcwd()\n\n"
            "def main():\n"
            "    return Store().load()\n"
        )
        symbols = extract_symbols_treesitter(content, "python")
        self.assertEqual(
            [(s["type"], s["name"]) for s in symbols],
            [("import", "os"), ("class", "Store"), ("function", "main")],
        )

    def test_parser_failure_falls_back_to_regex(self):
        content = "void apply(int v) {\n  value = v;\n}\n"
        with patch.object(structural, "extract_symbols_treesitter", side_effect=RecursionError("deep")):
            symbols = extract_symbols(content, "cpp")
        self.assertEqual([(s["type"], s["name"]) for s in symbols], [("function", "apply")])

    def test_deep_file_indexes_without_error(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            repo = root / "repo"
            (repo / "src").mkdir(parents=True)
            (repo / "src" / "Settings.cpp").write_text(else_if_chain(5000), encoding="utf-8")
            (repo / "main.py").write_text("def main():\n    return 0\n", encoding="utf-8")
            with patch.dict(os.environ, {"QUANTMCP_INDEX_DIR": str(root / "indexes")}):
                result = cli._run_index(SimpleNamespace(
                    path=str(repo), name="deep", mode="structural", filter="everything",
                ))
                conn = open_db(cli.get_db_path("deep"))
                try:
                    rows = conn.execute(
                        "SELECT symbol_type FROM code_fts WHERE file_path LIKE '%Settings.cpp'"
                    ).fetchall()
                    unhashed = conn.execute(
                        "SELECT COUNT(*) FROM files WHERE structural_hash IS NULL"
                    ).fetchone()[0]
                finally:
                    conn.close()

        self.assertEqual(result["status"], "ok", result)
        self.assertEqual((result["errors"], result["files_indexed"]), (0, 2), result)
        self.assertEqual(sorted(r[0] for r in rows), ["function", "import"])
        self.assertEqual(unhashed, 0)


class FakeClock:
    def __init__(self, now):
        self.now = now

    def time(self):
        return self.now


class WalkSearchAndStalenessTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        env = patch.dict(os.environ, {"QUANTMCP_INDEX_DIR": str(self.root / "indexes")})
        env.start()
        self.addCleanup(env.stop)
        self.addCleanup(self.temp.cleanup)

    def write(self, name, text, mtime=500):
        path = self.repo / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
        os.utime(path, (mtime, mtime))
        return path

    def index(self):
        return cli._run_index(SimpleNamespace(
            path=str(self.repo), name="walk", mode="structural", filter="everything",
        ))

    def symbols(self):
        conn = open_db(cli.get_db_path("walk"))
        try:
            return sorted(r[0] for r in conn.execute("SELECT symbol_name FROM code_fts"))
        finally:
            conn.close()

    def test_walk_skips_agent_worktrees(self):
        self.write("main.py", "def main():\n    return 0\n")
        self.write(".qs-worktrees/abc/main.py", "def main():\n    return 1\n")
        files = utils.walk_codebase(str(self.repo))
        self.assertEqual([Path(f).name for f in files], ["main.py"])
        self.assertNotIn(".qs-worktrees", "".join(files))

    def test_search_takes_code_text_literally(self):
        conn = db.init_db(self.root / "fts.db")
        try:
            db.insert_fts(conn, "a.rs", "PtyRegistry", "struct", "rust",
                          'use qs_pty::PtyRegistry; calc(1); "foo-bar" useTranscript.ts')
            conn.commit()
            for query in ["useTranscript.ts", "foo-bar", "qs_pty::PtyRegistry", "calc(",
                          '"foo-bar', "Pty*", "NOT", "a OR"]:
                expected = 0 if query in ("NOT", "a OR") else 1
                self.assertEqual(len(db.search_fts(conn, query)), expected, query)
            self.assertEqual(db.search_fts(conn, "   "), [])
        finally:
            conn.close()
        self.assertEqual(db.fts_match_query('say "hi" pre*'), '"say" """hi""" "pre"*')

    def test_renamed_file_makes_the_index_stale(self):
        self.write("a.py", "def alpha():\n    return 1\n")
        self.write("b.py", "def beta():\n    return 2\n")
        self.assertEqual(self.index()["status"], "ok")
        self.assertIsNone(cli._auto_refresh_if_stale("walk"))

        os.rename(self.repo / "b.py", self.repo / "c.py")  # same count, same mtime
        refreshed = cli._auto_refresh_if_stale("walk")

        self.assertIsNotNone(refreshed)
        conn = open_db(cli.get_db_path("walk"))
        try:
            names = sorted(Path(r[0]).name for r in conn.execute("SELECT file_path FROM files"))
        finally:
            conn.close()
        self.assertEqual(names, ["a.py", "c.py"])

    def test_file_edited_during_a_run_is_refreshed_later(self):
        a = self.write("a.py", "def alpha():\n    return 1\n")
        self.write("b.py", "def beta():\n    return 2\n")
        clock = FakeClock(1000)
        real_hash = cli.compute_file_hash

        def hash_then_edit(path):
            if Path(path).name == "b.py":
                # a.py is already indexed; it changes while the run goes on.
                a.write_text("def gamma():\n    return 3\n", encoding="utf-8")
                os.utime(a, (1500, 1500))
                clock.now = 2000
            return real_hash(path)

        with patch.object(cli, "time", clock), patch.object(cli, "compute_file_hash", hash_then_edit):
            self.assertEqual(self.index()["status"], "ok")
        self.assertEqual(self.symbols(), ["alpha", "beta"])

        self.assertIsNotNone(cli._auto_refresh_if_stale("walk"))
        self.assertEqual(self.symbols(), ["beta", "gamma"])


if __name__ == "__main__":
    unittest.main()
