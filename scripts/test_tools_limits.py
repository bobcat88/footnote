"""Helper-tool loops keep their exact limits (#260): `python scripts/test_tools_limits.py`.

The heavy dependencies (pypdfium2, numpy, onnxruntime, PIL) are replaced by stubs, so this runs on a bare Python.
"""
import importlib.util
import json
import subprocess
import sys
import unittest
from pathlib import Path
from unittest import mock

TOOLS = Path(__file__).resolve().parents[1] / "tools"
STUBS = ("pypdfium2", "pypdfium2.raw", "PIL", "numpy", "onnxruntime")


def load(name):
    with mock.patch.dict(sys.modules, {m: mock.MagicMock() for m in STUBS}):
        spec = importlib.util.spec_from_file_location(name, TOOLS / f"{name}.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
    return module


extract = load("extract")


class FakePage:
    def __init__(self, text, size=(10, 10)):
        self.text = text
        self.size = size
        self.render = mock.Mock()

    def get_textpage(self):
        return mock.Mock(
            count_chars=lambda: len(self.text),
            get_text_range=lambda index=0, count=-1: self.text[index : index + count] if count >= 0 else self.text[index:],
        )

    def get_size(self):
        return self.size

    def close(self):
        pass


class FakeDoc:
    def __init__(self, texts, size=(10, 10)):
        self.pages = [FakePage(t, size=size) for t in texts]

    def __len__(self):
        return len(self.pages)

    def __getitem__(self, n):
        return self.pages[n]

    def close(self):
        pass


def run_extract(texts, *, size=(10, 10), needs_ocr=False, doc_out=None):
    pdfium = mock.MagicMock()
    doc = FakeDoc(texts, size=size)
    if doc_out is not None:
        doc_out.append(doc)
    pdfium.PdfDocument.return_value = doc
    stubs = {m: mock.MagicMock() for m in STUBS}
    stubs["pypdfium2"] = pdfium
    with mock.patch.dict(sys.modules, stubs), \
            mock.patch.object(extract, "_inspect_page_objects", return_value=(needs_ocr, 1.0 if needs_ocr else 0.0, needs_ocr)), \
            mock.patch.object(extract, "page_needs_ocr", return_value=needs_ocr), \
            mock.patch.object(extract.importlib.metadata, "version", return_value="0"):
        return extract.extract(Path("x.pdf"))


class ExtractLimit(unittest.TestCase):
    def test_total_at_the_limit_passes(self):
        half = extract.MAX_CHARS // 2
        result = run_extract(["a" * half, "b" * half])
        self.assertEqual(sum(len(p["text"]) for p in result["pages"]), extract.MAX_CHARS)

    def test_one_char_over_the_limit_is_refused(self):
        half = extract.MAX_CHARS // 2
        with self.assertRaisesRegex(ValueError, "extracted text limit exceeded"):
            run_extract(["a" * half, "b" * half, "c"])

    def test_symlink_input_is_refused(self):
        p = mock.Mock(spec=Path)
        p.is_symlink.return_value = True
        with self.assertRaisesRegex(ValueError, "symlink"):
            extract.extract(p)

    def test_form_xobject_visit_budget_caps_dag_bomb(self):
        pdfium_c = mock.MagicMock()
        pdfium_c.FPDF_PAGEOBJ_FORM = 5
        pdfium_c.FPDF_PAGEOBJ_IMAGE = 3
        pdfium_c.FPDF_PAGEOBJ_TEXT = 1
        pdfium_c.FPDFPage_CountObjects.return_value = 1
        pdfium_c.FPDFPage_GetObject.return_value = "root_form"
        pdfium_c.FPDFPageObj_GetType.return_value = 5
        pdfium_c.FPDFPageObj_GetMatrix.return_value = 0
        pdfium_c.FPDFFormObj_CountObjects.return_value = 4
        pdfium_c.FPDFFormObj_GetObject.return_value = "child_form"
        with mock.patch.object(extract.ctypes, "byref", side_effect=lambda x: x):
            extract._inspect_page_objects(pdfium_c, "page", 1000.0)
        self.assertLessEqual(pdfium_c.FPDFPageObj_GetType.call_count, extract.MAX_FORM_VISITS)

    def test_thin_sliver_page_pixel_bounds_block_render(self):
        docs = []
        with self.assertRaisesRegex(ValueError, "image pixel limit exceeded"):
            run_extract([""], size=(1e-6, 1e9), needs_ocr=True, doc_out=docs)
        self.assertEqual(len(docs), 1)
        docs[0].pages[0].render.assert_not_called()

    def test_flat_page_object_count_caps_get_object_calls(self):
        pdfium_c = mock.MagicMock()
        pdfium_c.FPDF_PAGEOBJ_FORM = 5
        pdfium_c.FPDF_PAGEOBJ_IMAGE = 3
        pdfium_c.FPDF_PAGEOBJ_TEXT = 1
        pdfium_c.FPDFPage_CountObjects.return_value = 100_000
        pdfium_c.FPDFPage_GetObject.return_value = "text_obj"
        pdfium_c.FPDFPageObj_GetType.return_value = 1
        with mock.patch.object(extract.ctypes, "byref", side_effect=lambda x: x):
            extract._inspect_page_objects(pdfium_c, "page", 1000.0)
        self.assertLessEqual(pdfium_c.FPDFPage_GetObject.call_count, extract.MAX_FORM_VISITS)

    def test_flat_form_object_count_caps_get_object_calls(self):
        pdfium_c = mock.MagicMock()
        pdfium_c.FPDF_PAGEOBJ_FORM = 5
        pdfium_c.FPDF_PAGEOBJ_IMAGE = 3
        pdfium_c.FPDF_PAGEOBJ_TEXT = 1
        pdfium_c.FPDFPage_CountObjects.return_value = 1
        pdfium_c.FPDFPage_GetObject.return_value = "root_form"
        pdfium_c.FPDFPageObj_GetMatrix.return_value = 0
        pdfium_c.FPDFFormObj_CountObjects.return_value = 100_000
        pdfium_c.FPDFFormObj_GetObject.return_value = "text_child"
        pdfium_c.FPDFPageObj_GetType.side_effect = lambda obj: 5 if obj == "root_form" else 1
        with mock.patch.object(extract.ctypes, "byref", side_effect=lambda x: x):
            extract._inspect_page_objects(pdfium_c, "page", 1000.0)
        self.assertLessEqual(pdfium_c.FPDFFormObj_GetObject.call_count, extract.MAX_FORM_VISITS)


class ExtractEntryPoint(unittest.TestCase):
    """The one-shot entry point must report a missing module in its JSON answer: the engine reads the error class to retry the
    document later instead of marking it failed for good (#749). Without it the script dies with a traceback (#769)."""

    def run_main(self, missing):
        runner = (
            "import runpy, sys\n"
            f"for name in {missing!r}:\n"
            "    sys.modules[name] = None\n"
            "sys.argv = ['extract.py', 'missing.pdf']\n"
            f"runpy.run_path({str(TOOLS / 'extract.py')!r}, run_name='__main__')\n"
        )
        return subprocess.run([sys.executable, "-I", "-c", runner], capture_output=True, text=True, timeout=60)

    def test_missing_module_is_reported_not_raised(self):
        proc = self.run_main(["pypdfium2", "pypdfium2.raw"])
        self.assertEqual(proc.returncode, 0, proc.stderr)
        answer = json.loads(proc.stdout)
        self.assertEqual((answer["status"], answer["error"]), ("failed", "ModuleNotFoundError"))


if __name__ == "__main__":
    unittest.main()
