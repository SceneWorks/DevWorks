"""Exercise the canonical Ubuntu runtime-name policy without launching any image."""
from pathlib import Path
import runpy
import unittest


helper = runpy.run_path(str(Path(__file__).resolve().parents[3] /
                            "crates/devworks-adapters/src/build_trial/linux_helper.py"))


class RuntimeLibraries(unittest.TestCase):
    def test_libc_needed_interpreter_and_ordinary_library(self):
        destination = helper["library_destination"]
        interpreter = helper["ELF_LOADER"]
        self.assertEqual(Path(destination("libc.so.6", interpreter)).name, "libc.so.6")
        self.assertEqual(Path(destination("ld-linux-x86-64.so.2", interpreter)).name,
                         "ld-linux-x86-64.so.2")
        for name, selected in [("ld-linux-x86-64.so.2", None), ("ld-linux-other.so.2", interpreter),
                               ("ld-linux-x86-64.so.3", interpreter), ("../libc.so.6", interpreter)]:
            with self.subTest(name=name, selected=selected), self.assertRaises(ValueError):
                destination(name, selected)
