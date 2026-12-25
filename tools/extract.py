"""Local extraction protocol v1. No networking; models ship in the OCR wheel.
Input is a Rust-owned snapshot, never the live original. stdout is bounded JSON.

PDF text extraction and page rasterization use PDFium through pypdfium2
(Apache-2.0 / BSD-3-Clause). PyMuPDF (AGPL-3.0) is deliberately not imported:
it made every distribution of this tool copyleft.
"""
import ctypes
import importlib.metadata
import json
import math
from pathlib import Path
import sys

MAX_CHARS = 1_000_000
MAX_PAGES = 100
MAX_PIXELS = 20_000_000
MAX_OUTPUT_BYTES = 8_000_000
OCR_MIN_TEXT_CHARS = 80
OCR_IMAGE_AREA_RATIO = 0.25
MAX_FORM_DEPTH = 16
MAX_FORM_VISITS = 10_000
SAFE_IMAGE_FORMATS = ('PNG', 'JPEG', 'WEBP', 'BMP', 'GIF', 'TIFF')
_OCR_ENGINE = None


def _inspect_page_objects(pdfium_c, page, page_area):
    """Return (has_images, max_image_area_ratio, has_non_text_objects) for a PDF page.

    Recurses into Form XObjects (bounded by MAX_FORM_DEPTH) and scales nested
    image areas by the enclosing Form XObject affine determinant so small logos
    inside scaled Form XObjects do not falsely trigger OCR.
    """
    has_images = False
    max_ratio = 0.0
    has_non_text = False
    left = ctypes.c_float()
    bottom = ctypes.c_float()
    right = ctypes.c_float()
    top = ctypes.c_float()
    matrix = pdfium_c.FS_MATRIX()
    visits = 0

    def visit(obj_handle, area_scale, depth):
        nonlocal has_images, max_ratio, has_non_text, visits
        if visits >= MAX_FORM_VISITS:
            return
        visits += 1
        obj_type = pdfium_c.FPDFPageObj_GetType(obj_handle)
        if obj_type == pdfium_c.FPDF_PAGEOBJ_IMAGE:
            has_images = True
            has_non_text = True
            if (
                math.isfinite(page_area)
                and page_area > 0.0
                and pdfium_c.FPDFPageObj_GetBounds(
                    obj_handle,
                    ctypes.byref(left),
                    ctypes.byref(bottom),
                    ctypes.byref(right),
                    ctypes.byref(top),
                )
            ):
                w = abs(float(right.value) - float(left.value))
                h = abs(float(top.value) - float(bottom.value))
                ratio = (w * h * area_scale) / page_area
                if math.isfinite(ratio) and ratio > max_ratio:
                    max_ratio = ratio
        elif obj_type == pdfium_c.FPDF_PAGEOBJ_FORM:
            if depth >= MAX_FORM_DEPTH:
                return
            child_scale = area_scale
            if pdfium_c.FPDFPageObj_GetMatrix(obj_handle, ctypes.byref(matrix)):
                det = abs(
                    float(matrix.a) * float(matrix.d)
                    - float(matrix.b) * float(matrix.c)
                )
                if math.isfinite(det) and det > 0.0:
                    child_scale = area_scale * det
            child_count = pdfium_c.FPDFFormObj_CountObjects(obj_handle)
            for idx in range(max(child_count, 0)):
                if visits >= MAX_FORM_VISITS:
                    break
                child = pdfium_c.FPDFFormObj_GetObject(obj_handle, idx)
                if child:
                    visit(child, child_scale, depth + 1)
        elif obj_type != pdfium_c.FPDF_PAGEOBJ_TEXT:
            has_non_text = True

    top_count = pdfium_c.FPDFPage_CountObjects(page)
    for idx in range(max(top_count, 0)):
        if visits >= MAX_FORM_VISITS:
            break
        obj = pdfium_c.FPDFPage_GetObject(page, idx)
        if obj:
            visit(obj, 1.0, 0)
    return has_images, max_ratio, has_non_text


def page_needs_ocr(text, has_images, max_image_area_ratio, has_non_text_objects):
    """Escalate a PDF page to RapidOCR only when scans or large raster diagrams need it.

    Matches `crates/library/src/pdf.rs::page_needs_ocr`:
    - Empty text layer with visual content (scans, vector-outlined text): OCR.
    - Page containing images with sparse text (< 80 chars, e.g. watermarked scans)
      or any image covering >= 25% of page area (large diagrams): OCR.
    - Digital pages with >= 80 chars and only small figures/logos (< 25% area),
      or pure text-layer pages with no images: skip OCR.
    """
    trimmed_chars = len(text.strip())
    if trimmed_chars == 0:
        return has_images or has_non_text_objects
    return has_images and (
        trimmed_chars < OCR_MIN_TEXT_CHARS
        or max_image_area_ratio >= OCR_IMAGE_AREA_RATIO
    )


def extract(path):
    global _OCR_ENGINE
    if path.is_symlink():
        raise ValueError('refusing symlink input')
    import pypdfium2 as pdfium
    import pypdfium2.raw as pdfium_c
    from PIL import Image
    import numpy as np
    # Before any parsing or OCR: a missing package is retried on every scan, so it must fail cheaply.
    versions = {n: importlib.metadata.version(n) for n in ['pypdfium2', 'rapidocr-onnxruntime', 'onnxruntime']}
    Image.MAX_IMAGE_PIXELS = MAX_PIXELS
    # A decompression-bomb warning (between 1x and 2x the limit) is an error too, never a silent decode.
    import warnings
    warnings.simplefilter('error', Image.DecompressionBombWarning)
    ocr_used = False
    def ocr(image):
        global _OCR_ENGINE
        nonlocal ocr_used
        if image.width * image.height > MAX_PIXELS:
            raise ValueError('image pixel limit exceeded')
        if _OCR_ENGINE is None:
            from rapidocr_onnxruntime import RapidOCR
            _OCR_ENGINE = RapidOCR(intra_op_num_threads=1, inter_op_num_threads=1)
        ocr_used = True
        result, _ = _OCR_ENGINE(np.asarray(image.convert('RGB')))
        # Stream the rows against the character budget instead of joining an unbounded list first.
        rows, size = [], 0
        for row in result or []:
            if row[2] >= 0.5:
                size += len(row[1]) + 1
                if size > MAX_CHARS:
                    raise ValueError('extracted text limit exceeded')
                rows.append(row[1])
        return '\n'.join(rows)
    pages = []
    total_chars = 0
    if path.suffix.lower() == '.pdf':
        try:
            doc = pdfium.PdfDocument(path)
        except pdfium.PdfiumError as exc:
            # PDFium refuses to load a document that needs a password.
            raise ValueError('encrypted PDF or unreadable PDF') from exc
        try:
            if len(doc) > MAX_PAGES:
                raise ValueError('encrypted PDF or page limit exceeded')
            for n in range(len(doc)):
                page = doc[n]
                try:
                    textpage = page.get_textpage()
                    try:
                        # PDFium emits CRLF; normalise so chunk offsets and
                        # character budgets match the rest of the pipeline.
                        remaining = MAX_CHARS - total_chars
                        char_count = textpage.count_chars()
                        if remaining <= 0 or char_count > remaining:
                            raise ValueError('extracted text limit exceeded')
                        raw_text = textpage.get_text_range(0, char_count) if char_count > 0 else ''
                        text = raw_text.replace('\r\n', '\n').replace('\r', '\n')
                    finally:
                        textpage.close()
                    width, height = page.get_size()
                    width_f, height_f = float(width), float(height)
                    page_area = abs(width_f * height_f)
                    if (
                        not math.isfinite(width_f)
                        or not math.isfinite(height_f)
                        or not math.isfinite(page_area)
                        or page_area <= 0.0
                    ):
                        raise ValueError('invalid PDF page area')
                    has_images, max_ratio, has_non_text = _inspect_page_objects(
                        pdfium_c, page, page_area
                    )
                    if page_needs_ocr(text, has_images, max_ratio, has_non_text):
                        # abs(): a negative or flipped page box must not turn the scale into a complex number.
                        scale = min(2.0, (MAX_PIXELS / max(page_area, 1.0)) ** 0.5 * 0.9)
                        scaled_w = abs(width_f) * scale
                        scaled_h = abs(height_f) * scale
                        # Check the size before PDFium allocates the bitmap, not after.
                        if (
                            not math.isfinite(scale)
                            or scale <= 0.0
                            or not math.isfinite(scaled_w)
                            or not math.isfinite(scaled_h)
                            or not math.isfinite(page_area * scale * scale)
                            or page_area * scale * scale > MAX_PIXELS
                        ):
                            raise ValueError('image pixel limit exceeded')
                        px_w = math.ceil(scaled_w)
                        px_h = math.ceil(scaled_h)
                        if px_w < 1 or px_h < 1 or px_w * px_h > MAX_PIXELS:
                            raise ValueError('image pixel limit exceeded')
                        bitmap = page.render(scale=scale)
                        try:
                            extra = ocr(bitmap.to_pil())
                        finally:
                            bitmap.close()
                        # Keep layer text and OCR as separately marked evidence.
                        if extra.strip():
                            marker = '\n[OCR transcription, may contain errors]\n'
                            if len(text) + len(marker) + len(extra) > remaining:
                                raise ValueError('extracted text limit exceeded')
                            text += marker + extra
                    pages.append({'page': n + 1, 'text': text})
                    total_chars += len(text)
                    if total_chars > MAX_CHARS:
                        raise ValueError('extracted text limit exceeded')
                finally:
                    page.close()
        finally:
            doc.close()
    else:
        with Image.open(path, formats=SAFE_IMAGE_FORMATS) as im:
            if im.width * im.height > MAX_PIXELS:
                raise ValueError('image pixel limit exceeded')
            text = ocr(im)
            if len(text) > MAX_CHARS:
                raise ValueError('extracted text limit exceeded')
            pages = [{'page': 1, 'text': text}]
    return {'status': 'indexed' if any(p['text'].strip() for p in pages) else 'empty',
            'extractor': 'pdfium+rapidocr-v1:' + json.dumps(versions, sort_keys=True) + ';ocr_used=' + str(ocr_used) + ';empty_pages=' + json.dumps([p['page'] for p in pages if not p['text'].strip()]),
            'ocr_used': ocr_used, 'pages': pages}

def _ort_exceptions():
    """Collect onnxruntime pybind11 exception types (no shared OrtException base)."""
    mod = sys.modules.get('onnxruntime.capi.onnxruntime_pybind11_state')
    if mod is None:
        return ()
    return tuple(obj for obj in vars(mod).values() if isinstance(obj, type) and issubclass(obj, Exception))


def _extract_exceptions():
    """Return explicit exception types that extract() may raise.

    ImportError stays in: the engine reads the exception class name from the JSON answer and retries the document later
    instead of marking it failed for good (#749). An uncaught one only kills the script with a traceback.
    """
    types = [
        ImportError,
        OSError,
        ValueError,
        TypeError,
        KeyError,
        RuntimeError,
        LookupError,
        ArithmeticError,
        AttributeError,
        Warning,
        ctypes.ArgumentError,
        importlib.metadata.PackageNotFoundError,
    ]
    types.extend(_ort_exceptions())
    pdfium = sys.modules.get('pypdfium2')
    if pdfium is not None:
        err = getattr(pdfium, 'PdfiumError', None)
        if isinstance(err, type) and issubclass(err, Exception):
            types.append(err)
    pil_image = sys.modules.get('PIL.Image')
    if pil_image is not None:
        for name in ('UnidentifiedImageError', 'DecompressionBombError', 'DecompressionBombWarning'):
            err = getattr(pil_image, name, None)
            if isinstance(err, type) and issubclass(err, Exception):
                types.append(err)
    return tuple(types)


def _encode_json(value):
    """Serialize `value` as UTF-8 JSON within MAX_OUTPUT_BYTES (keeps astral Unicode at 4 bytes/char)."""
    payload = (json.dumps(value, ensure_ascii=False) + '\n').encode('utf-8')
    if len(payload) > MAX_OUTPUT_BYTES:
        raise ValueError('extracted output limit exceeded')
    return payload


def _write_json(payload):
    buf = getattr(sys.stdout, 'buffer', None)
    if buf is not None:
        buf.write(payload)
        buf.flush()
    else:
        sys.stdout.write(payload.decode('utf-8'))
        sys.stdout.flush()


if __name__ == '__main__':
    try:
        payload = _encode_json(extract(Path(sys.argv[1])))
    except _extract_exceptions() as exc:
        payload = _encode_json(
            {'status': 'failed', 'error': type(exc).__name__, 'extractor': 'local-extractor-v1', 'pages': []}
        )
    _write_json(payload)
