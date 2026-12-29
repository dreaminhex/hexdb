import unittest

import check


def report(*found, packages=({},)):
    return {"Results": [{"Class": "os-pkgs", "Packages": list(packages), "Vulnerabilities": list(found)}]}


class CheckTests(unittest.TestCase):
    def test_only_serious_findings_count(self):
        fixed = {"Severity": "HIGH", "FixedVersion": "2"}
        unfixed = {"Severity": "CRITICAL"}
        self.assertEqual(check.serious(report(fixed, unfixed, {"Severity": "MEDIUM", "FixedVersion": "2"})), ([fixed], [unfixed]))
        self.assertEqual(check.serious({"Results": [{"Class": "os-pkgs", "Packages": [{}]}]}), ([], []))

    def test_a_report_without_packages_is_refused(self):
        for empty in ({}, {"Results": None}, report(packages=())):
            with self.assertRaises(ValueError):
                check.serious(empty)


if __name__ == "__main__":
    unittest.main()
