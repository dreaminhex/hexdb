import datetime as dt
import unittest

import downloads

TODAY = dt.date(2026, 12, 27)


class Report(unittest.TestCase):
    def rows(self, history, daily=None, failed=()):
        return {r[0]: r[1:] for r in downloads.report(history, daily or {}, TODAY, list(failed))["rows"]}

    def test_totals_are_compared_with_the_day_and_week_before(self):
        history = {"2026-12-20": {"docker_hub": 100}, "2026-12-26": {"docker_hub": 150}, "2026-12-27": {"docker_hub": 170, "open_vsx": 9}}
        rows = self.rows(history)
        self.assertEqual(rows["Docker Hub pulls"], [20, 70, 170])
        self.assertEqual(rows["Open VSX"], ["-", "-", 9], "nothing to compare with isn't zero")
        self.assertEqual(rows["VS Code Marketplace"], ["-", "-", "-"])

    def test_a_missed_day_is_a_dash_not_two_days(self):
        rows = self.rows({"2026-12-25": {"docker_hub": 150}, "2026-12-27": {"docker_hub": 170}})
        self.assertEqual(rows["Docker Hub pulls"], ["-", "-", 170])

    def test_daily_sources_use_their_own_days(self):
        daily = {"pypi": {"2026-12-19": 1000, "2026-12-20": 5, "2026-12-26": 7}, "npm": {"2026-12-25": 4}}
        rows = self.rows({"2026-12-27": {"npm": 4}}, daily)
        self.assertEqual(rows["PyPI (without mirrors)"], [7, 12, "-"])
        self.assertEqual(rows["npm"], ["-", 4, 4])

    def test_the_last_row_adds_up_what_is_known(self):
        history = {"2026-12-26": {"docker_hub": 150, "open_vsx": 9}, "2026-12-27": {"docker_hub": 170, "open_vsx": 9, "npm": 30}}
        table = downloads.report(history, {"npm": {"2026-12-26": 4, "2026-12-25": 6}}, TODAY, [])
        self.assertEqual(table["rows"][-1], ["All places", 24, 10, 209])
        self.assertIn("places with a dash aren't in it", table["note"])
        self.assertEqual(self.rows({})["All places"], ["-", "-", "-"], "nothing known isn't zero")

    def test_a_source_that_failed_is_named(self):
        self.assertIn("No answer from NuGet.", downloads.report({}, {}, TODAY, ["NuGet"])["note"])

    def test_only_files_people_install_count(self):
        for name, platform in {
            "hexdb-windows-x64.msi": "github_windows",
            "hexdb-v3.2.2-x86_64-pc-windows-msvc.zip": "github_windows",
            "hexdb-macos-universal.dmg": "github_macos",
            "hexdb-v3.2.2-aarch64-apple-darwin.tar.gz": "github_macos",
            "hexdb_3.2.2-1_arm64.deb": "github_linux",
            "hexdb-v3.2.2-x86_64-unknown-linux-gnu.tar.gz": "github_linux",
            "SHA256SUMS": None, "trivy-full-amd64.json": None, "release.json": None, "hexdb-jdbc-3.2.2.jar": None,
        }.items():
            self.assertEqual(downloads.platform_of(name), platform, name)


if __name__ == "__main__":
    unittest.main()
