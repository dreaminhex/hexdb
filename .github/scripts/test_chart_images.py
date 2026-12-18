import unittest
from unittest.mock import patch
import chart_images as gate


class ChartTests(unittest.TestCase):
    def test_inventory(self):
        self.assertEqual(list(gate.images([{"containers":[{"image":"a"}], "initContainers":[{"image":"b"}]}])), ["a","b"])

    def test_required_index(self):
        with patch("subprocess.check_output", return_value="Digest: sha256:short"):
            with self.assertRaises(ValueError):
                gate.digest("sample")

    def test_scanner_archs(self):
        self.assertEqual(gate.scanner_archs({"clamav": {}}), ("amd64", "arm64"))
        self.assertEqual(gate.scanner_archs({"clamav": {"nodeSelector": {"kubernetes.io/arch": "amd64"}}}), ("amd64",))
        with self.assertRaises(ValueError):
            gate.scanner_archs({"clamav": {"nodeSelector": {"kubernetes.io/arch": "s390x"}}})

    def test_policy(self):
        report = {"Metadata":{"ImageConfig":{"architecture":"arm64"}}, "Results":[{"Class":"os-pkgs","Packages":[{}]}]}
        gate.check_report(report, "arm64")
        with self.assertRaises(ValueError):
            gate.check_report(report, "amd64")
        for severity in ["HIGH","CRITICAL"]:
            report["Results"][0]["Secrets"] = [{"Severity":severity}]
            with self.assertRaises(ValueError):
                gate.check_report(report, "arm64")
        report["Results"] = [{"Class":"os-pkgs","Packages":[]}]
        with self.assertRaises(ValueError):
            gate.check_report(report, "arm64")


if __name__ == "__main__":
    unittest.main()
