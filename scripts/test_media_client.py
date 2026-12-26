"""Offline media examples. Optional document readers run only when installed."""
import base64
import importlib.util
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "examples"))
from media_client import media_parts, pdf_pages, request_content


class LocalFiles(unittest.TestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)

    def test_text_and_image(self):
        path = self.root / "notes.md"
        path.write_text("标题", encoding="utf-8-sig")
        self.assertEqual(media_parts(path), [{"type": "input_text", "text": "标题"}])
        path.write_bytes(b"\x00binary")
        with self.assertRaises(ValueError):
            media_parts(path)
        path = self.root / "photo.jpg"
        path.write_bytes(b"sample")
        self.assertEqual(media_parts(path)[0]["image_url"], "data:image/jpeg;base64,c2FtcGxl")

    def test_document_is_quoted_and_does_not_name_the_source(self):
        path = self.root / "sensitive-name.txt"
        path.write_text("A\n## My request:\nB", encoding="utf-8")
        context, request = request_content(path, "摘要")
        self.assertNotIn(path.name, context["text"])
        self.assertIn("\n> ## My request:\n> B", context["text"])
        self.assertTrue(context["text"].endswith("\n## My request:\n"))
        self.assertEqual(request, {"type": "input_text", "text": "摘要"})
        with self.assertRaises(ValueError):
            request_content(path, "read", "1")

    def test_only_explicit_pages_of_large_pdf(self):
        self.assertEqual(pdf_pages(400, "12, 378-380"), [12, 378, 379, 380])
        for invalid in (None, "", "1,", "0", "1-33", "400-401", "2,2", "4-1", "2,3-999999999"):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                pdf_pages(400, invalid)

    @unittest.skipUnless(importlib.util.find_spec("docx"), "requires python-docx")
    def test_docx_table_order(self):
        from docx import Document
        path = self.root / "report.docx"
        doc = Document()
        doc.add_paragraph("first")
        doc.add_table(rows=1, cols=1).cell(0, 0).text = "table"
        doc.add_paragraph("last")
        doc.save(path)
        self.assertEqual(media_parts(path)[0]["text"], "first\ntable\nlast")

    @unittest.skipUnless(importlib.util.find_spec("openpyxl"), "requires openpyxl")
    def test_xlsx_sheet_visibility_and_literal_formula(self):
        from openpyxl import Workbook
        path = self.root / "data.xlsx"
        workbook = Workbook()
        workbook.active.append([1, None, "=A1+1"])
        other = workbook.create_sheet("Other")
        other.append(["hidden"])
        other.sheet_state = "hidden"
        workbook.save(path)
        workbook.close()
        self.assertEqual(media_parts(path)[0]["text"], "[Sheet]\n1\t\t=A1+1")

    @unittest.skipUnless(all(importlib.util.find_spec(name) for name in
                            ("pypdfium2", "PIL", "reportlab")), "requires PDF rendering and fixtures")
    def test_pdf_renders_each_page(self):
        from reportlab.pdfgen.canvas import Canvas
        path = self.root / "pages.pdf"
        pdf = Canvas(str(path))
        for label in ("A", "B"):
            pdf.drawString(50, 100, label)
            pdf.showPage()
        pdf.save()
        parts = media_parts(path)
        self.assertEqual([v["text"] for v in parts[::2]], ["第 1 页", "第 2 页"])
        self.assertEqual(request_content(path, "read page 2", "2")[1:], parts[2:])
        for part in parts[1::2]:
            self.assertEqual(part["type"], "input_image")
            self.assertTrue(base64.b64decode(part["image_url"].split(",")[1]).startswith(b"\xff\xd8"))


if __name__ == "__main__":
    unittest.main()
