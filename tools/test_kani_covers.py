"""tools/verify.sh fails a Kani run through tools/kani-covers.awk when a cover is
not satisfied. These tests pin that check to Kani 0.68's terse summary lines."""

import re
import subprocess
import unittest
from pathlib import Path

TOOLS = Path(__file__).resolve().parent
ROOT = TOOLS.parent
SCRIPT = TOOLS / "kani-covers.awk"


def covers_pass(output: str, unfiltered: int = 0) -> bool:
    result = subprocess.run(
        ["awk", "-v", f"unfiltered={unfiltered}", "-f", str(SCRIPT)],
        input=output,
        capture_output=True,
        text=True,
        check=False,
    )
    return result.returncode == 0


class KaniCovers(unittest.TestCase):
    def test_every_satisfied_cover_passes(self):
        self.assertTrue(
            covers_pass(
                " ** 2 of 2 cover properties satisfied\n"
                " ** 1 of 1 cover properties satisfied\n"
            )
        )

    def test_an_unsatisfied_cover_fails(self):
        self.assertFalse(covers_pass(" ** 1 of 2 cover properties satisfied\n"))

    def test_unreachable_covers_fail(self):
        # Contradictory assumptions make every cover unreachable.
        self.assertFalse(
            covers_pass(" ** 0 of 2 cover properties satisfied (2 unreachable)\n")
        )
        self.assertFalse(
            covers_pass(" ** 2 of 3 cover properties satisfied (1 unreachable)\n")
        )

    def test_one_bad_harness_fails_the_run(self):
        self.assertFalse(
            covers_pass(
                " ** 1 of 1 cover properties satisfied\n"
                " ** 0 of 1 cover properties satisfied\n"
            )
        )

    def test_unparsed_summaries_fail(self):
        self.assertFalse(covers_pass(" ** some of all cover properties satisfied\n"))

    def test_an_unfiltered_run_needs_a_summary(self):
        self.assertFalse(covers_pass("VERIFICATION:- SUCCESSFUL\n"))
        self.assertTrue(covers_pass("VERIFICATION:- SUCCESSFUL\n", unfiltered=2))


def proof_modules() -> set[str]:
    """Module paths (e.g. `audio::mp4::proofs`) of every `mod proofs` in src."""
    modules = set()
    for path in (ROOT / "src").rglob("*.rs"):
        if re.search(r"^\s*(pub(\(\w+\))?\s+)?mod proofs\b", path.read_text(), re.MULTILINE):
            rel = path.relative_to(ROOT / "src").with_suffix("")
            parts = [p for p in rel.parts if p not in ("lib", "mod")]
            modules.add("::".join(parts + ["proofs"]))
    return modules


def shard_filters() -> list[str]:
    workflow = (ROOT / ".github" / "workflows" / "verify.yml").read_text()
    code = "\n".join(line for line in workflow.splitlines() if not line.lstrip().startswith("#"))
    return re.findall(r"--harness (\S+)", code)


class CiShards(unittest.TestCase):
    """The release-gate CI runs Kani in shards with hand-written harness
    filters; every proof module must be in exactly one of them."""

    def test_every_proof_module_runs_in_exactly_one_shard(self):
        filters = shard_filters()
        self.assertTrue(filters)
        for module in sorted(proof_modules()):
            matching = [f for f in filters if module == f or module.startswith(f + "::")]
            self.assertEqual(len(matching), 1, f"{module} is in shards {matching}")

    def test_every_harness_is_in_a_proof_module(self):
        # Shards select `mod proofs` modules; a harness elsewhere would run in none.
        for path in (ROOT / "src").rglob("*.rs"):
            text = path.read_text()
            if "#[kani::proof]" in text:
                self.assertRegex(
                    text, r"(?m)^mod proofs \{", f"{path} has harnesses outside `mod proofs`"
                )

    def test_every_shard_filter_names_a_proof_module(self):
        modules = proof_modules()
        for f in shard_filters():
            self.assertIn(f, modules, f"{f} names no `mod proofs`")


if __name__ == "__main__":
    unittest.main()
