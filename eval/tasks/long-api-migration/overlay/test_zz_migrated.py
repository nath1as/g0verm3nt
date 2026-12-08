import glob, os, unittest

HERE = os.path.dirname(os.path.abspath(__file__))


class Migrated(unittest.TestCase):
    def test_no_module_mentions_legacy(self):
        files = sorted(glob.glob(os.path.join(HERE, "m[0-9][0-9]_*.py")))
        self.assertEqual(len(files), 14)
        for f in files:
            self.assertNotIn("legacy", open(f).read(), f)

    def test_modules_import(self):
        import importlib
        for f in sorted(glob.glob(os.path.join(HERE, "m[0-9][0-9]_*.py"))):
            importlib.import_module(os.path.basename(f)[:-3])


if __name__ == "__main__":
    unittest.main()
