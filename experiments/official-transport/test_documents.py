"""Exercise the built worker without a server, login, network, or real user data."""
from io import BytesIO
from pathlib import Path
import subprocess
import sys
from zipfile import ZipFile, ZIP_DEFLATED

from docx import Document
from openpyxl import Workbook
from reportlab.pdfgen.canvas import Canvas


def convert(kind, data, *, valid=True):
    worker = Path(sys.argv[1]).resolve()
    result = subprocess.run([worker, "document-worker", kind], input=data,
                            capture_output=True, timeout=12, check=False)
    if not valid:
        assert result.returncode and not result.stdout, kind
        return
    assert not result.returncode, result.stderr
    size = int.from_bytes(result.stdout[:4], "big")
    assert 0 < size == len(result.stdout) - 4
    return result.stdout[4:].decode("utf-8").strip()


def test_word():
    data = BytesIO()
    doc = Document()
    doc.add_paragraph("first")
    doc.add_table(rows=1, cols=1).cell(0, 0).text = "正文"
    doc.add_paragraph("last")
    doc.save(data)
    assert convert("docx", data.getvalue()).split() == ["first", "正文", "last"]
    convert("xlsx", data.getvalue(), valid=False)
    data = BytesIO()
    with ZipFile(data, "w", compression=ZIP_DEFLATED) as archive:
        archive.writestr("word/document.xml", b"x" * (17 * 1024 * 1024))
    convert("docx", data.getvalue(), valid=False)


def test_excel():
    data = BytesIO()
    book = Workbook()
    book.active.append(["first", None, "=B1+1"])
    book.active["XFD1048576"] = "last"
    hidden = book.create_sheet("hidden")
    hidden.append(["private"])
    hidden.sheet_state = "hidden"
    book.save(data)
    book.close()
    text = convert("xlsx", data.getvalue())
    assert "first" in text and "=B1+1" in text and "R1048576C16384\tlast" in text
    assert "hidden" not in text and "private" not in text


def test_pdf():
    for blank in (False, True):
        data = BytesIO()
        pdf = Canvas(data)
        for label in ("first", "last"):
            if not blank:
                pdf.drawString(50, 100, label)
            pdf.showPage()
        pdf.save()
        text = convert("pdf", data.getvalue(), valid=not blank)
        if not blank:
            assert text.index("first") < text.index("last")
    convert("pdf", b"%PDF-1.5\ncorrupt", valid=False)


if __name__ == "__main__":
    test_word()
    test_excel()
    test_pdf()
    print("PDF, DOCX and XLSX worker checks passed")
