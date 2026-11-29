import unittest
import numpy as np
from darc_bounds import delta, report


class BoundsTest(unittest.TestCase):
    def test_marginal_quantile_not_quantile_of_differences(self):
        x = np.array([[0, 100], [100, 0], [100, 100]])
        self.assertEqual(delta(x)[2], 0)
        self.assertGreater(np.percentile(x[:, 1] - x[:, 0], 90), 0)

    def test_paired_shift_and_strict_gate(self):
        groups = [np.array([[0, 100], [1000, 1100]]),
                  np.array([[2000, 2100], [4000, 4100]])]
        r = report(groups, 128)
        np.testing.assert_allclose(list(r["lower05"].values()), 100)
        self.assertFalse(r["gates"]["P95"])
        self.assertFalse(r["all_four"])


if __name__ == "__main__":
    unittest.main()
