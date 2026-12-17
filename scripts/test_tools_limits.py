"""Helper-tool loops keep their exact limits (#260): `python scripts/test_tools_limits.py`.

The heavy dependencies (pypdfium2, numpy, onnxruntime, tokenizers, PIL) are replaced by stubs, so this runs on a bare Python.
"""
import importlib.util
import sys
import unittest
from pathlib import Path
from unittest import mock

TOOLS = Path(__file__).resolve().parents[1] / "tools"
STUBS = ("pypdfium2", "pypdfium2.raw", "PIL", "numpy", "onnxruntime", "tokenizers")


def load(name):
    with mock.patch.dict(sys.modules, {m: mock.MagicMock() for m in STUBS}):
        spec = importlib.util.spec_from_file_location(name, TOOLS / f"{name}.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
    return module


embed = load("embed")
extract = load("extract")


class EmbedBound(unittest.TestCase):
    def test_matches_the_exact_byte_check(self):
        limit = embed.MAX_TEXT_BYTES
        cases = ["", "a" * limit, "a" * (limit + 1), "é" * (limit // 2), "é" * (limit // 2 + 1),
                 "€" * (limit // 3), "€" * (limit // 3 + 1), "😀" * (limit // 4), "😀" * (limit // 4 + 1),
                 "a" * (limit // 4) + "😀"]
        for text in cases:
            self.assertEqual(embed.too_long(text), len(text.encode()) > limit, f"{len(text)} chars")

    def test_short_text_is_not_encoded(self):
        class Spy(str):
            def encode(self, *a, **k):
                raise AssertionError("encode called on a text that cannot exceed the bound")
        self.assertFalse(embed.too_long(Spy("a" * (embed.MAX_TEXT_BYTES // 4))))


class FakePage:
    def __init__(self, text):
        self.text = text

    def get_textpage(self):
        return mock.Mock(
            count_chars=lambda: len(self.text),
            get_text_range=lambda index=0, count=-1: self.text[index : index + count] if count >= 0 else self.text[index:],
        )

    def get_size(self):
        return (10, 10)

    def close(self):
        pass


class FakeDoc:
    def __init__(self, texts):
        self.pages = [FakePage(t) for t in texts]

    def __len__(self):
        return len(self.pages)

    def __getitem__(self, n):
        return self.pages[n]

    def close(self):
        pass


def run_extract(texts):
    pdfium = mock.MagicMock()
    pdfium.PdfDocument.return_value = FakeDoc(texts)
    stubs = {m: mock.MagicMock() for m in STUBS}
    stubs["pypdfium2"] = pdfium
    with mock.patch.dict(sys.modules, stubs), \
            mock.patch.object(extract, "_inspect_page_objects", return_value=(False, 0.0, False)), \
            mock.patch.object(extract, "page_needs_ocr", return_value=False), \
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

    def test_embed_rejects_non_list_texts(self):
        import io
        emb = embed.Embedder.__new__(embed.Embedder)
        emb.m = {"query_prefix": "", "passage_prefix": "", "max_length": 128, "dimension": 384}
        with self.assertRaisesRegex(ValueError, "texts must be a list"):
            emb.encode({"texts": "not-a-list", "kind": "query"})

        fake_emb = mock.MagicMock()
        fake_emb.model_sha256 = "00" * 32
        with mock.patch.object(embed, "Embedder", return_value=fake_emb), \
             mock.patch.object(embed.sys, "stdin", io.StringIO('{"texts": "abc", "kind": "query"}\n')), \
             mock.patch("builtins.print") as m_print:
            embed.serve("unused")
        last_out = m_print.call_args_list[-1].args[0]
        self.assertIn("error", last_out)


if __name__ == "__main__":
    unittest.main()
