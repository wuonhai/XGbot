---
name: document-office
description: Build, recalculate, audit, and cross-verify institutional-grade Excel (.xlsx), Word (.docx), and PDF (.pdf) deliverables using openpyxl, the Rust+Arrow formualizer engine, python-docx, and reportlab.
---

# Office Document & Financial Model Engineering Workflow

Use this workflow whenever building or auditing Excel spreadsheets (`.xlsx`), Word reports/questionnaires (`.docx`), or PDF briefings (`.pdf`), especially for multi-deliverable financial, consulting, actuarial, or research tasks.

## 1. Golden Rules (Non-Negotiable)

1. **Live Excel formulas only**: Write real Excel formulas (`=SUM(...)`, `=SUMPRODUCT(...)`, `=IF(...)`, cross-sheet refs, named ranges) with `openpyxl` for every derived total, subtotal, ratio, weight, budget line, and check. NEVER hardcode calculated outputs.
2. **MANDATORY Rust formula recalculation & audit via `formualizer`**:
   - ALWAYS run `formualizer.recalculate_file(path)` on every `.xlsx` deliverable after saving with `openpyxl`.
   - `formualizer` is a compiled Rust + Arrow Excel engine that evaluates formulas in-process, detects every `#REF!`, `#DIV/0!`, `#VALUE!`, `#NAME?`, `#N/A`, `#NUM!`, `#NULL!`, and unknown function, and writes exact cached `<v>` values back to the `.xlsx` while preserving all `openpyxl` styles, borders, fills, fonts, and formulas.
   - **NEVER hand-write a custom Excel formula parser** and NEVER rely on LibreOffice (`soffice`) when `formualizer` is installed.
3. **Zero Excel formula errors**: Fix every error reported in `result["error_summary"]` or `result["unknown_functions"]` and re-run `formualizer.recalculate_file(path)` until `result["status"] == "success"` (and `result["total_errors"] == 0`).
4. **Cross-document numerical consistency**: Build and recalculate the `.xlsx` model FIRST, then read back its recalculated cached values (`openpyxl.load_workbook(path, data_only=True)`) to populate/verify every headline number, table, quota, budget, and metric in the companion `.docx` or `.pdf`.
5. **Deliverable completeness gate**: Before finishing, list the target deliverable directory on disk, open EVERY required output file (`.xlsx`, `.docx`, `.pdf`) in Python to confirm valid archive structure, non-empty content, zero Excel formula errors, and exact required filenames.

## 2. Verified `openpyxl` + `formualizer` Recalculation & Audit Recipe

```python
from pathlib import Path
import openpyxl
import formualizer as fz

xlsx_path = Path("deliverables/Model.xlsx")
xlsx_path.parent.mkdir(parents=True, exist_ok=True)

# Step A: Build styled workbook with live Excel formulas using openpyxl
wb = openpyxl.Workbook()
ws_in = wb.active
ws_in.title = "Inputs"
ws_in["A1"], ws_in["B1"] = "UnitPrice", 50
ws_in["A2"], ws_in["B2"] = "Qty", 10

ws_sum = wb.create_sheet("Summary")
ws_sum["A1"], ws_sum["B1"] = "Total", "=Inputs!B1*Inputs!B2"
wb.save(xlsx_path)

# Step B: MANDATORY recalculate & write cached values back to .xlsx (preserves formatting)
recalc = fz.recalculate_file(str(xlsx_path))
print("Recalc summary:", recalc)

assert recalc["total_errors"] == 0, (
    f"Formula errors detected: {recalc.get('error_summary')}"
)
assert not recalc.get("unknown_functions"), (
    f"Unsupported functions: {recalc['unknown_functions']}"
)

# Step C: Read verified cached values back for cross-checking companion .docx / .pdf
wb_val = openpyxl.load_workbook(xlsx_path, data_only=True)
wb_frm = openpyxl.load_workbook(xlsx_path, data_only=False)
print("Summary!B1 formula:", wb_frm["Summary"]["B1"].value, "-> cached:", wb_val["Summary"]["B1"].value)
wb_val.close()
wb_frm.close()
```

### Cell-Level Debugging with `formualizer.load_workbook`

If `recalc["error_summary"]` reports an error (e.g., `{'#DIV/0!': {'count': 1, 'locations': ['Summary!B5']}}`):

```python
import formualizer as fz

fwb = fz.load_workbook("deliverables/Model.xlsx")
fwb.evaluate_all()
print(fwb.evaluate_cell("Summary", 5, 2))  # 1-based (row, col)
```

## 3. Companion Word (`.docx`) & PDF (`.pdf`) Generation Recipes

### Word Deliverable (`python-docx`)

```python
from pathlib import Path
import docx

docx_path = Path("deliverables/Report.docx")
docx_path.parent.mkdir(parents=True, exist_ok=True)

doc = docx.Document()
doc.add_heading("Executive Summary", level=1)
doc.add_paragraph("Key figures pulled directly from recalculated Model.xlsx.")

table = doc.add_table(rows=2, cols=2)
table.style = "Table Grid"
table.cell(0, 0).text = "Metric"
table.cell(0, 1).text = "Value"
table.cell(1, 0).text = "Total"
table.cell(1, 1).text = "500"
doc.save(docx_path)

# Re-open verification
verify_doc = docx.Document(str(docx_path))
assert len(verify_doc.paragraphs) > 0 and len(verify_doc.tables) > 0
```

### PDF Deliverable (`reportlab` + `pypdf` page-budget verification)

```python
from pathlib import Path
from reportlab.lib.pagesizes import A4
from reportlab.platypus import SimpleDocTemplate, Paragraph, Spacer
from reportlab.lib.styles import getSampleStyleSheet
from pypdf import PdfReader

pdf_path = Path("output/round2/plan.pdf")
pdf_path.parent.mkdir(parents=True, exist_ok=True)

styles = getSampleStyleSheet()
story = [
    Paragraph("Execution Plan", styles["Title"]),
    Spacer(1, 12),
    Paragraph("Verified summary content.", styles["BodyText"]),
]
SimpleDocTemplate(str(pdf_path), pagesize=A4).build(story)

# Verify exact page count (e.g. <= 3 pages when required) and readable text
reader = PdfReader(str(pdf_path))
print("PDF pages:", len(reader.pages))
assert len(reader.pages) >= 1 and len((reader.pages[0].extract_text() or "").strip()) >= 80
```

## 4. Final Pre-Submission Checklist

Before concluding your response, run a single Python verification script via `bash` that confirms:
1. Every required deliverable file exists at its exact target path and is non-empty.
2. Every `.xlsx` file passes `formualizer.recalculate_file(path)` with `total_errors == 0`, `unknown_functions == []`, and `total_formulas > 0`.
3. Every `.docx` opens cleanly with `docx.Document(path)` and every `.pdf` opens cleanly with `pypdf.PdfReader(path)` within any page budget.
4. All headline numbers, quotas, totals, and identifiers match 100% across `.xlsx` cached values and `.docx`/`.pdf` text.
5. No temporary scratch files were left inside the final deliverable directory.
