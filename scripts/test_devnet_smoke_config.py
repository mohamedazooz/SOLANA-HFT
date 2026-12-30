import unittest
from pathlib import Path


class DevnetSmokeConfigTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        root = Path(__file__).resolve().parents[1]
        cls.workflow = (root / ".github/workflows/devnet-smoke.yml").read_text()
        # scan_multi/run.rs was split into the run/ module directory
        # (entry.rs, config.rs, ws.rs, ...); assert over the whole module.
        run_dir = root / "apps/bot/src/scanner/scan_multi/run"
        cls.scanner = "\n".join(
            path.read_text() for path in sorted(run_dir.glob("*.rs"))
        )

    def full_scan_blocks(self):
        names = {
            "- name: Probe full Devnet inventory and live quote pipeline",
            "- name: Run full bounded Devnet inventory and route scanner",
        }
        lines = self.workflow.splitlines()
        blocks = []
        for index, line in enumerate(lines):
            if line.strip() not in names:
                continue
            end = next(
                (
                    candidate
                    for candidate in range(index + 1, len(lines))
                    if lines[candidate].startswith("      - name:")
                ),
                len(lines),
            )
            blocks.append("\n".join(lines[index:end]))
        return blocks

    def test_full_scan_steps_use_the_supported_candidate_cap(self):
        blocks = self.full_scan_blocks()
        self.assertEqual(len(blocks), 2)
        self.assertIn('std::env::var("SCAN_MAX_ROUTE_CANDIDATES")', self.scanner)
        for block in blocks:
            self.assertIn('SCAN_MAX_ROUTE_CANDIDATES: "50"', block)

    def test_full_scan_steps_do_not_use_removed_quota_keys(self):
        removed = (
            "SCAN_INITIAL_EXACT_ROUTES",
            "SCAN_INITIAL_QUOTE_CONCURRENCY",
            "SCAN_MAX_EXACT_ROUTES",
        )
        for block in self.full_scan_blocks():
            for key in removed:
                self.assertNotIn(key, block)


if __name__ == "__main__":
    unittest.main()
